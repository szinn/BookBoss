use std::{sync::Arc, time::Duration};

use tokio_graceful_shutdown::{IntoSubsystem, SubsystemHandle};

use crate::{
    Error,
    catch_panic::catch_panic,
    event::EventService,
    jobs::{Job, JobRepository, JobService, JobStatus},
    repository::{Repository, transaction},
};

pub struct JobWorker {
    job_service: Arc<dyn JobService>,
    repository: Arc<dyn Repository>,
    job_repo: Arc<dyn JobRepository>,
    poll_interval: Duration,
    retry_pause: Duration,
    event_service: Arc<dyn EventService>,
}

impl JobWorker {
    pub fn new(
        job_service: Arc<dyn JobService>,
        repository: Arc<dyn Repository>,
        job_repo: Arc<dyn JobRepository>,
        poll_interval: Duration,
        retry_pause: Duration,
        event_service: Arc<dyn EventService>,
    ) -> Self {
        Self {
            job_service,
            repository,
            job_repo,
            poll_interval,
            retry_pause,
            event_service,
        }
    }
}

/// How a job ended, as it is saved.
#[derive(Clone)]
enum JobResult {
    Completed,
    Failed { message: String },
}

/// How saving a job's result ended.
enum SaveOutcome {
    /// It was saved. Contains the job as it is now.
    Saved(Job),
    /// The job was changed elsewhere, so the result was dropped.
    Dropped,
    /// Shutdown ended the tries.
    ShutDown,
}

impl JobWorker {
    /// Waits before a database action is tried again. Ends at once when
    /// shutdown is requested.
    async fn pause_after_error(&self, subsys: &SubsystemHandle, action: &str, error: &Error) {
        tracing::warn!("database error in job worker ({action}), trying again in {:?}: {error}", self.retry_pause);
        tokio::select! {
            () = subsys.on_shutdown_requested() => {}
            () = tokio::time::sleep(self.retry_pause) => {}
        }
    }

    /// Makes the jobs that a crash left running pending again, and returns how
    /// many there were. After any error waits and tries again. Returns `None`
    /// if shutdown ended the tries.
    async fn reset_running_jobs(&self, subsys: &SubsystemHandle) -> Option<u64> {
        loop {
            let job_repo = self.job_repo.clone();
            let reset = transaction(&*self.repository, |tx| Box::pin(async move { job_repo.reset_running_to_pending(tx).await })).await;
            match reset {
                Ok(reset) => return Some(reset),
                Err(e) => self.pause_after_error(subsys, "reset_running_to_pending", &e).await,
            }
            if subsys.is_shutdown_requested() {
                return None;
            }
        }
    }

    /// Saves a job's result. Tries at least once, and after any error waits and
    /// tries again until shutdown is requested. The result is dropped if the
    /// job was changed elsewhere.
    async fn save_result(&self, subsys: &SubsystemHandle, job: &Job, result: &JobResult) -> SaveOutcome {
        let action = match result {
            JobResult::Completed => "complete",
            JobResult::Failed { .. } => "fail",
        };
        loop {
            match self.try_save_result(job.clone(), result.clone()).await {
                Ok(Some(saved)) => return SaveOutcome::Saved(saved),
                // Or an earlier try worked although it reported an error, for
                // example because the reply to its commit was lost.
                Ok(None) => {
                    tracing::warn!(job_type = job.job_type, job_id = job.id, "job was changed elsewhere; its result was dropped");
                    return SaveOutcome::Dropped;
                }
                Err(e) => self.pause_after_error(subsys, action, &e).await,
            }
            if subsys.is_shutdown_requested() {
                return SaveOutcome::ShutDown;
            }
        }
    }

    async fn try_save_result(&self, job: Job, result: JobResult) -> Result<Option<Job>, Error> {
        let job_repo = self.job_repo.clone();
        transaction(&*self.repository, |tx| {
            Box::pin(async move {
                match result {
                    JobResult::Completed => job_repo.complete(tx, job).await,
                    JobResult::Failed { message } => job_repo.fail(tx, job, message).await,
                }
            })
        })
        .await
    }

    /// Tells the handler that a job has failed for good. The job's result is
    /// saved already, so an error or a panic here is only logged.
    async fn tell_handler(&self, job: Job, message: &str) {
        let told = catch_panic(async { self.job_service.dispatch_failed(&job.job_type, job.payload, message).await }).await;
        if let Err(e) = told {
            tracing::error!(job_type = job.job_type, job_id = job.id, error = %e, "could not handle that a job failed for good");
        }
    }
}

impl IntoSubsystem<Error> for JobWorker {
    async fn run(self, subsys: &mut SubsystemHandle) -> Result<(), Error> {
        // Crash recovery, which must work before the first claim.
        let Some(reset) = self.reset_running_jobs(subsys).await else {
            return Ok(());
        };

        if reset > 0 {
            tracing::warn!("reset {} running jobs to pending after startup", reset);
            self.event_service.notify_jobs_changed();
        }

        let mut counter: u32 = 0;
        loop {
            tokio::select! {
                // Look for shutdown first: the other branch is always ready, and
                // could be picked again and again.
                biased;
                () = subsys.on_shutdown_requested() => {
                    tracing::info!("JobWorker shutting down...");
                    break;
                }
                () = async {} => {
                    let mut job_processed = false;
                    if counter == 0 {
                        // Claim the next pending job.
                        let job = {
                            let job_repo = self.job_repo.clone();
                            match transaction(&*self.repository, |tx| {
                                Box::pin(async move { job_repo.claim_next(tx).await })
                            })
                            .await
                            {
                                Ok(j) => j,
                                Err(e) => {
                                    self.pause_after_error(subsys, "claim_next", &e).await;
                                    continue;
                                }
                            }
                        };

                        match job {
                            None => {}
                            Some(job) => {
                                job_processed = true;
                                let job_type = job.job_type.clone();
                                let payload = job.payload.clone();

                                // Dispatch inside the block, so that a panic
                                // before its future exists is caught too.
                                let handled = catch_panic(async { self.job_service.dispatch(&job_type, payload).await }).await;
                                let result = match handled {
                                    Ok(()) => JobResult::Completed,
                                    Err(e) => {
                                        // The rule by which the repository's `fail`
                                        // lets a job run again.
                                        if job.attempt < job.max_attempts {
                                            tracing::warn!(job_type, error = %e, "job handler failed");
                                        } else {
                                            tracing::error!(job_type, error = %e, "job handler failed");
                                        }
                                        JobResult::Failed { message: e.to_string() }
                                    }
                                };
                                let outcome = self.save_result(subsys, &job, &result).await;
                                if matches!(outcome, SaveOutcome::ShutDown) {
                                    continue;
                                }
                                // Also if the result was dropped, because the
                                // queue has changed.
                                self.event_service.notify_jobs_changed();

                                if let (SaveOutcome::Saved(saved), JobResult::Failed { message }) = (outcome, result)
                                    && saved.status == JobStatus::Failed
                                {
                                    self.tell_handler(saved, &message).await;
                                }
                            }
                        } // end match job
                    } // end if counter == 0

                    if !job_processed {
                        counter += 1;
                        #[expect(clippy::cast_possible_truncation, reason = "poll interval in seconds fits in u32; no sane interval exceeds ~136 years")]
                        let poll_secs = self.poll_interval.as_secs() as u32;
                        if counter >= poll_secs {
                            counter = 0;
                        }
                    }
                    tokio::time::sleep(Duration::from_secs(1)).await;
                }
            }
        }

        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use std::{
        collections::VecDeque,
        sync::{Arc, Mutex},
        time::Duration,
    };

    use tokio::{
        sync::{Notify, broadcast::Receiver},
        time::Instant,
    };
    use tokio_graceful_shutdown::{IntoSubsystem, SubsystemBuilder, SubsystemHandle, Toplevel};
    use tracing::Level;

    use super::JobWorker;
    use crate::{
        Error, RepositoryError,
        event::{AppEvent, create_event_service},
        jobs::{Job, JobHandler, JobService, JobServiceExt, JobStatus, create_job_service, repository::MockJobRepository, service::MockJobService},
        repository::testing::{default_repository_service_builder, make_mock_repo},
    };

    // ─── Saving a job's result ───────────────────────────────────────────────

    const RETRY_PAUSE: Duration = Duration::from_secs(10);

    /// The warnings and errors of this module, each with its fields.
    #[derive(Clone, Default)]
    struct Logs(Arc<Mutex<Vec<String>>>);

    impl Logs {
        /// The lines about saving, which are all but those about failed
        /// handlers.
        fn about_saving(&self) -> Vec<String> {
            let lines = self.0.lock().unwrap();
            lines.iter().filter(|line| !line.contains("job handler failed")).cloned().collect()
        }
    }

    struct Line(String);

    impl tracing::field::Visit for Line {
        fn record_debug(&mut self, field: &tracing::field::Field, value: &dyn std::fmt::Debug) {
            if field.name() == "message" {
                self.0.insert_str(0, &format!("{value:?}"));
            } else {
                self.0 = format!("{} {field}={value:?}", self.0);
            }
        }
    }

    impl tracing::Subscriber for Logs {
        fn enabled(&self, metadata: &tracing::Metadata<'_>) -> bool {
            metadata.target().starts_with("bb_core::jobs::worker") && *metadata.level() <= Level::WARN
        }

        fn event(&self, event: &tracing::Event<'_>) {
            let mut line = Line(String::new());
            event.record(&mut line);
            self.0.lock().unwrap().push(format!("{} {}", event.metadata().level(), line.0));
        }

        fn new_span(&self, _: &tracing::span::Attributes<'_>) -> tracing::span::Id {
            tracing::span::Id::from_u64(1)
        }

        fn record(&self, _: &tracing::span::Id, _: &tracing::span::Record<'_>) {}

        fn record_follows_from(&self, _: &tracing::span::Id, _: &tracing::span::Id) {}

        fn enter(&self, _: &tracing::span::Id) {}

        fn exit(&self, _: &tracing::span::Id) {}
    }

    fn claimed_job() -> Job {
        let now = chrono::Utc::now();
        Job {
            id: 1,
            job_type: "test_job".to_owned(),
            payload: serde_json::json!({}),
            status: JobStatus::Running,
            priority: 0,
            attempt: 1,
            max_attempts: 3,
            version: 2,
            scheduled_at: now,
            started_at: Some(now),
            completed_at: None,
            error_message: None,
            created_at: now,
            updated_at: now,
        }
    }

    /// What a try to save the result returns.
    #[derive(Clone)]
    enum Save {
        Works,
        NoMatch,
        Fails(Error),
    }

    impl Save {
        fn fails(error: RepositoryError) -> Self {
            Self::Fails(error.into())
        }
    }

    /// When the server is shut down.
    #[derive(Clone, Copy, PartialEq)]
    enum Shutdown {
        /// When the worker looks for the next job.
        AtNextClaim,
        /// When a database call has first returned an error.
        AfterFirstError,
    }

    /// A call to save a result: the function, and the error text it got.
    type SaveCall = (&'static str, Option<String>);

    struct Outcome {
        saves: Vec<SaveCall>,
        claims: usize,
        logs: Vec<String>,
        /// The error texts with which the handler was told that the job failed
        /// for good.
        failed_for_good: Vec<String>,
        jobs_changed_events: usize,
        elapsed: Duration,
    }

    /// Runs the first attempt of a job, see [`run_attempt`].
    async fn run_job(result: Result<(), Error>, saves: Vec<Save>, shutdown: Shutdown) -> Outcome {
        run_attempt(1, result, saves, shutdown).await
    }

    /// The job as the repository's `fail` returns it.
    fn failed_job(job: Job) -> Job {
        let status = if job.attempt < job.max_attempts {
            JobStatus::Pending
        } else {
            JobStatus::Failed
        };
        Job { status, ..job }
    }

    /// Runs one attempt of three of a job, whose handler must be called once
    /// and returns `result`. Each try to save returns the next of `saves`.
    /// Needs paused time.
    async fn run_attempt(attempt: i16, result: Result<(), Error>, saves: Vec<Save>, shutdown: Shutdown) -> Outcome {
        let logs = Logs::default();
        let _guard = tracing::subscriber::set_default(logs.clone());

        let mut service = MockJobService::new();
        service
            .expect_dispatch()
            .times(1)
            .returning(move |_, _| Box::pin(std::future::ready(result.clone())));
        let failed_for_good = Arc::new(Mutex::new(vec![]));
        let told = failed_for_good.clone();
        service.expect_dispatch_failed().returning(move |job_type, _, error| {
            assert_eq!(job_type, "test_job");
            told.lock().unwrap().push(error.to_owned());
            Box::pin(std::future::ready(Ok(())))
        });

        let done = Arc::new(Notify::new());
        let calls = Arc::new(Mutex::new(vec![]));
        let saves = Arc::new(Mutex::new(VecDeque::from(saves)));
        let save = {
            let (done, calls) = (done.clone(), calls.clone());
            move |function: &'static str, job: Job, error: Option<String>| {
                calls.lock().unwrap().push((function, error));
                let result = match saves.lock().unwrap().pop_front().expect("saved too often") {
                    Save::Works => Ok(Some(job)),
                    Save::NoMatch => Ok(None),
                    Save::Fails(error) => Err(error),
                };
                if result.is_err() && shutdown == Shutdown::AfterFirstError {
                    done.notify_one();
                }
                Box::pin(std::future::ready(result))
            }
        };

        let claims = Arc::new(Mutex::new(0));
        let mut jobs = MockJobRepository::new();
        jobs.expect_reset_running_to_pending().returning(|_| Box::pin(std::future::ready(Ok(0))));
        let (claimed, counted) = (done.clone(), claims.clone());
        let mut job = Some(Job { attempt, ..claimed_job() });
        jobs.expect_claim_next().returning(move |_| {
            *counted.lock().unwrap() += 1;
            let job = job.take();
            if job.is_none() {
                claimed.notify_one();
            }
            Box::pin(std::future::ready(Ok(job)))
        });
        let complete = save.clone();
        jobs.expect_complete().returning(move |_, job| complete("complete", job, None));
        jobs.expect_fail().returning(move |_, job, error| save("fail", failed_job(job), Some(error)));

        let events = create_event_service(16);
        let mut received = events.subscribe();
        let worker = JobWorker::new(
            Arc::new(service),
            Arc::new(make_mock_repo()),
            Arc::new(jobs),
            Duration::from_secs(5),
            RETRY_PAUSE,
            events,
        );

        let elapsed = run_until_shutdown(worker, done).await;
        let jobs_changed_events = count_jobs_changed(&mut received);
        let saves = calls.lock().unwrap().clone();
        let claims = *claims.lock().unwrap();
        let failed_for_good = failed_for_good.lock().unwrap().clone();
        Outcome {
            saves,
            claims,
            logs: logs.about_saving(),
            failed_for_good,
            jobs_changed_events,
            elapsed,
        }
    }

    /// Runs `worker` until `done` is notified, then shuts it down. Returns how
    /// long that took.
    async fn run_until_shutdown(worker: JobWorker, done: Arc<Notify>) -> Duration {
        let started = Instant::now();
        Toplevel::new(async move |s: &mut SubsystemHandle| {
            s.start(SubsystemBuilder::new("worker", worker.into_subsystem()));
            tokio::select! {
                () = done.notified() => s.request_shutdown(),
                () = s.on_shutdown_requested() => {}
            }
        })
        .handle_shutdown_requests(Duration::from_secs(3))
        .await
        .expect("the worker must end without an error");
        started.elapsed()
    }

    fn count_jobs_changed(received: &mut Receiver<AppEvent>) -> usize {
        let mut count = 0;
        while let Ok(event) = received.try_recv() {
            assert!(matches!(event, AppEvent::JobsChanged));
            count += 1;
        }
        count
    }

    /// One error of each kind that the database can return.
    fn every_error() -> Vec<Error> {
        vec![
            RepositoryError::Busy("locked".into()).into(),
            RepositoryError::Connection("gone".into()).into(),
            RepositoryError::Database("disk full".into()).into(),
            RepositoryError::ReadOnly.into(),
            RepositoryError::Constraint("broken".into()).into(),
            RepositoryError::Conflict.into(),
            RepositoryError::NotFound.into(),
            RepositoryError::QueryCanceled.into(),
            Error::Infrastructure("other".into()),
        ]
    }

    /// Each way a job can end, with the call that saves it.
    fn results() -> [(Result<(), Error>, SaveCall); 2] {
        let error = Error::Infrastructure("simulated".into());
        let message = error.to_string();
        [(Ok(()), ("complete", None)), (Err(error), ("fail", Some(message)))]
    }

    fn paused(function: &str, error: &str) -> String {
        format!("WARN database error in job worker ({function}), trying again in 10s: {error}")
    }

    const DROPPED: &str = "WARN job was changed elsewhere; its result was dropped job_type=\"test_job\" job_id=1";

    #[tokio::test(start_paused = true)]
    async fn a_result_is_saved_once_if_that_works() {
        for (result, save) in results() {
            let outcome = run_job(result, vec![Save::Works], Shutdown::AtNextClaim).await;

            assert_eq!(outcome.saves, [save]);
            assert_eq!(outcome.logs, [""; 0]);
            assert_eq!(outcome.jobs_changed_events, 1);
        }
    }

    #[tokio::test(start_paused = true)]
    async fn a_result_is_saved_again_after_any_error() {
        let errors = every_error();
        for (result, save) in results() {
            let expected: Vec<_> = errors.iter().map(|e| paused(save.0, &e.to_string())).collect();
            let saves = errors.iter().cloned().map(Save::Fails).chain([Save::Works]).collect();

            let outcome = run_job(result, saves, Shutdown::AtNextClaim).await;

            assert_eq!(outcome.saves, vec![save; errors.len() + 1]);
            assert_eq!(outcome.logs, expected);
            assert_eq!(outcome.jobs_changed_events, 1);
            assert!(outcome.elapsed >= RETRY_PAUSE * 9, "{:?}", outcome.elapsed);
        }
    }

    #[tokio::test(start_paused = true)]
    async fn the_result_of_a_job_changed_elsewhere_is_dropped() {
        for (result, save) in results() {
            let outcome = run_job(result, vec![Save::NoMatch], Shutdown::AtNextClaim).await;

            assert_eq!(outcome.saves, [save]);
            assert_eq!(outcome.logs, [DROPPED]);
            assert_eq!(outcome.jobs_changed_events, 1);
        }
    }

    /// The first try may have worked, for example if only its reply was lost.
    #[tokio::test(start_paused = true)]
    async fn the_worker_goes_on_if_a_job_no_longer_matches_after_an_error() {
        for (result, save) in results() {
            let saves = vec![Save::fails(RepositoryError::Connection("no reply".into())), Save::NoMatch];

            let outcome = run_job(result, saves, Shutdown::AtNextClaim).await;

            let expected = [paused(save.0, "Connection Error: no reply"), DROPPED.to_owned()];
            assert_eq!(outcome.saves, vec![save; 2]);
            assert_eq!(outcome.logs, expected);
            assert_eq!(outcome.jobs_changed_events, 1);
        }
    }

    #[tokio::test(start_paused = true)]
    async fn shutdown_ends_the_wait_to_save_again_at_once() {
        for (result, save) in results() {
            let saves = vec![Save::fails(RepositoryError::Busy("locked".into()))];

            let outcome = run_job(result, saves, Shutdown::AfterFirstError).await;

            assert_eq!(outcome.saves, [save]);
            assert_eq!(outcome.claims, 1, "no other job may be claimed");
            assert_eq!(outcome.jobs_changed_events, 0);
            assert!(outcome.elapsed < Duration::from_secs(1), "{:?}", outcome.elapsed);
        }
    }

    // ─── A job that fails for good ───────────────────────────────────────────

    #[tokio::test(start_paused = true)]
    async fn the_handler_is_told_once_when_the_last_failed_attempt_is_saved() {
        let saves_after_an_error = vec![Save::fails(RepositoryError::Busy("locked".into())), Save::Works];
        for saves in [vec![Save::Works], saves_after_an_error] {
            let failure = Err(Error::Infrastructure("simulated".into()));

            let outcome = run_attempt(3, failure, saves, Shutdown::AtNextClaim).await;

            assert_eq!(outcome.failed_for_good, ["Infrastructure error: simulated"]);
            assert_eq!(outcome.jobs_changed_events, 1);
        }
    }

    #[tokio::test(start_paused = true)]
    async fn the_handler_is_not_told_if_the_job_did_not_fail_for_good() {
        let failure = || Err(Error::Infrastructure("simulated".into()));
        let busy = || Save::fails(RepositoryError::Busy("locked".into()));
        for (case, attempt, result, save, shutdown) in [
            ("first attempt", 1, failure(), Save::Works, Shutdown::AtNextClaim),
            ("second attempt", 2, failure(), Save::Works, Shutdown::AtNextClaim),
            ("success", 3, Ok(()), Save::Works, Shutdown::AtNextClaim),
            ("changed elsewhere", 3, failure(), Save::NoMatch, Shutdown::AtNextClaim),
            ("not saved before shutdown", 3, failure(), busy(), Shutdown::AfterFirstError),
        ] {
            let outcome = run_attempt(attempt, result, vec![save], shutdown).await;

            assert_eq!(outcome.failed_for_good, [""; 0], "{case}");
        }
    }

    /// Fails each job, and then does in `on_failed` what the payload says.
    struct FailingHandler;

    impl JobHandler for FailingHandler {
        const JOB_TYPE: &'static str = "test_job";
        const DISPLAY_NAME: &'static str = "Failing";
        type Payload = String;

        fn handle(&self, _: String) -> impl Future<Output = Result<(), Error>> + Send {
            std::future::ready(Err(Error::Validation("simulated".into())))
        }

        // Not an async fn, which can't panic before its future exists.
        fn on_failed(&self, payload: String, _: &str) -> impl Future<Output = Result<(), Error>> + Send {
            assert!(payload != "panic", "in on_failed");
            std::future::ready(Err(Error::Validation("in on_failed".into())))
        }
    }

    #[tokio::test(start_paused = true)]
    async fn a_failure_to_tell_the_handler_is_logged_and_the_next_job_runs() {
        for (payload, attempt_error, expected) in [
            ("error".into(), "Validation error: simulated", "Validation error: in on_failed"),
            (
                "panic".into(),
                "Validation error: simulated",
                "Infrastructure error: the job crashed: in on_failed",
            ),
            (
                serde_json::json!(7),
                "Infrastructure error: job payload deserialize failed: invalid type: integer `7`, expected a string",
                "Infrastructure error: job payload deserialize failed: invalid type: integer `7`, expected a string",
            ),
        ] {
            let logs = Logs::default();
            let _guard = tracing::subscriber::set_default(logs.clone());
            let service = create_job_service(Arc::new(default_repository_service_builder().build().expect("all fields provided")));
            service.register(FailingHandler);
            let last_attempt = Job {
                payload,
                attempt: 3,
                ..claimed_job()
            };
            let next = Job {
                id: 2,
                payload: "error".into(),
                ..claimed_job()
            };

            let saves = run_queue(service, [last_attempt, next]).await;

            let next_error = "Validation error: simulated".to_owned();
            assert_eq!(saves, [(1, 3, Some(attempt_error.to_owned())), (2, 1, Some(next_error))]);
            let line = format!("ERROR could not handle that a job failed for good job_type=\"test_job\" job_id=1 error={expected}");
            assert_eq!(logs.about_saving(), [line]);
        }
    }

    // ─── A job that panics ───────────────────────────────────────────────────

    /// Panics if its payload says so, before it returns its future.
    struct CrashingHandler;

    impl JobHandler for CrashingHandler {
        const JOB_TYPE: &'static str = "test_job";
        const DISPLAY_NAME: &'static str = "Crashing";
        type Payload = serde_json::Value;

        // Not an async fn, which can't panic before its future exists.
        fn handle(&self, payload: serde_json::Value) -> impl Future<Output = Result<(), Error>> + Send {
            assert!(payload["crash"] != true, "simulated");
            std::future::ready(Ok(()))
        }
    }

    /// A job that panics is a failed attempt like any other, so the repository
    /// gives up on it at its last attempt and the queue goes on.
    #[tokio::test(start_paused = true)]
    async fn a_job_that_panics_fails_each_attempt_and_the_next_job_runs() {
        let service = create_job_service(Arc::new(default_repository_service_builder().build().expect("all fields provided")));
        service.register(CrashingHandler);

        let crashing = |attempt| Job {
            payload: serde_json::json!({ "crash": true }),
            attempt,
            ..claimed_job()
        };
        let next = Job { id: 2, ..claimed_job() };

        let saves = run_queue(service, [crashing(1), crashing(2), crashing(3), next]).await;

        let crash = Some("Infrastructure error: the job crashed: simulated".to_owned());
        assert_eq!(saves, [(1, 1, crash.clone()), (1, 2, crash.clone()), (1, 3, crash), (2, 1, None)]);
    }

    /// The job's id and attempt, and the error text if it failed.
    type SavedAttempt = (i64, i16, Option<String>);

    /// Runs a worker until it has claimed every job of `queue`, and returns
    /// what it saved. Needs paused time.
    async fn run_queue(service: Arc<dyn JobService>, queue: impl IntoIterator<Item = Job>) -> Vec<SavedAttempt> {
        let mut queue: VecDeque<_> = queue.into_iter().collect();
        let done = Arc::new(Notify::new());
        let saves = Arc::new(Mutex::new(vec![]));
        let mut jobs = MockJobRepository::new();
        jobs.expect_reset_running_to_pending().returning(|_| Box::pin(std::future::ready(Ok(0))));
        let claimed = done.clone();
        jobs.expect_claim_next().returning(move |_| {
            let job = queue.pop_front();
            if job.is_none() {
                claimed.notify_one();
            }
            Box::pin(std::future::ready(Ok(job)))
        });
        let failed = saves.clone();
        jobs.expect_fail().returning(move |_, job, error| {
            failed.lock().unwrap().push((job.id, job.attempt, Some(error)));
            Box::pin(std::future::ready(Ok(Some(failed_job(job)))))
        });
        let completed = saves.clone();
        jobs.expect_complete().returning(move |_, job| {
            completed.lock().unwrap().push((job.id, job.attempt, None));
            Box::pin(std::future::ready(Ok(Some(job))))
        });

        let worker = JobWorker::new(
            service,
            Arc::new(make_mock_repo()),
            Arc::new(jobs),
            Duration::from_secs(5),
            RETRY_PAUSE,
            create_event_service(16),
        );

        run_until_shutdown(worker, done).await;
        saves.lock().unwrap().clone()
    }

    /// The level says whether the job will run again. A panic is logged like
    /// any other failure.
    #[tokio::test(start_paused = true)]
    async fn a_failed_attempt_is_a_warning_if_the_job_runs_again_and_an_error_if_not() {
        type Fail = fn() -> Result<(), Error>;
        let cases: [(Fail, &str); 2] = [
            (|| Err(Error::Infrastructure("simulated".into())), "Infrastructure error: simulated"),
            (|| panic!("simulated"), "Infrastructure error: the job crashed: simulated"),
        ];
        for (fail, message) in cases {
            let logs = Logs::default();
            let _guard = tracing::subscriber::set_default(logs.clone());
            let mut service = MockJobService::new();
            service.expect_dispatch().returning(move |_, _| Box::pin(async move { fail() }));
            service.expect_dispatch_failed().returning(|_, _, _| Box::pin(std::future::ready(Ok(()))));

            run_queue(Arc::new(service), [1, 2, 3].map(|attempt| Job { attempt, ..claimed_job() })).await;

            let line = |level| format!("{level} job handler failed job_type=\"test_job\" error={message}");
            assert_eq!(*logs.0.lock().unwrap(), [line("WARN"), line("WARN"), line("ERROR")]);
        }
    }

    // ─── Starting and claiming ───────────────────────────────────────────────

    struct Started {
        /// The resets and claims, in the order they were made.
        calls: Vec<&'static str>,
        logs: Vec<String>,
        jobs_changed_events: usize,
        elapsed: Duration,
    }

    /// Runs a worker with an empty queue. The reset and the claim each fail
    /// with their errors in turn and then work. The reset finds one running
    /// job. Needs paused time.
    async fn start_worker(reset_errors: Vec<Error>, claim_errors: Vec<Error>, shutdown: Shutdown) -> Started {
        let logs = Logs::default();
        let _guard = tracing::subscriber::set_default(logs.clone());

        let done = Arc::new(Notify::new());
        let calls = Arc::new(Mutex::new(vec![]));
        let mut jobs = MockJobRepository::new();

        let (failed, made) = (done.clone(), calls.clone());
        let mut errors = VecDeque::from(reset_errors);
        jobs.expect_reset_running_to_pending().returning(move |_| {
            made.lock().unwrap().push("reset");
            let result = errors.pop_front().map_or(Ok(1), Err);
            if result.is_err() && shutdown == Shutdown::AfterFirstError {
                failed.notify_one();
            }
            Box::pin(std::future::ready(result))
        });

        let (claimed, made) = (done.clone(), calls.clone());
        let mut errors = VecDeque::from(claim_errors);
        jobs.expect_claim_next().returning(move |_| {
            made.lock().unwrap().push("claim");
            let result = errors.pop_front().map_or(Ok(None), Err);
            if result.is_ok() || shutdown == Shutdown::AfterFirstError {
                claimed.notify_one();
            }
            Box::pin(std::future::ready(result))
        });

        let events = create_event_service(16);
        let mut received = events.subscribe();
        let worker = JobWorker::new(
            Arc::new(MockJobService::new()),
            Arc::new(make_mock_repo()),
            Arc::new(jobs),
            Duration::from_secs(5),
            RETRY_PAUSE,
            events,
        );

        let elapsed = run_until_shutdown(worker, done).await;
        let calls = calls.lock().unwrap().clone();
        let logs = logs.0.lock().unwrap().clone();
        Started {
            calls,
            logs,
            jobs_changed_events: count_jobs_changed(&mut received),
            elapsed,
        }
    }

    const RESET_ONE: &str = "WARN reset 1 running jobs to pending after startup";

    /// Nothing may be claimed before the reset has worked, or the jobs left
    /// running by a crash would stay stuck.
    #[tokio::test(start_paused = true)]
    async fn the_reset_is_tried_again_after_any_error() {
        let errors = every_error();
        let mut expected: Vec<_> = errors.iter().map(|e| paused("reset_running_to_pending", &e.to_string())).collect();
        expected.push(RESET_ONE.to_owned());

        let started = start_worker(errors, vec![], Shutdown::AtNextClaim).await;

        assert_eq!(started.calls, [vec!["reset"; 10], vec!["claim"]].concat());
        assert_eq!(started.logs, expected);
        assert_eq!(started.jobs_changed_events, 1);
        assert!(started.elapsed >= RETRY_PAUSE * 9, "{:?}", started.elapsed);
    }

    #[tokio::test(start_paused = true)]
    async fn claiming_is_tried_again_after_any_error() {
        let errors = every_error();
        let mut expected = vec![RESET_ONE.to_owned()];
        expected.extend(errors.iter().map(|e| paused("claim_next", &e.to_string())));

        let started = start_worker(vec![], errors, Shutdown::AtNextClaim).await;

        assert_eq!(started.calls, [vec!["reset"], vec!["claim"; 10]].concat());
        assert_eq!(started.logs, expected);
        assert!(started.elapsed >= RETRY_PAUSE * 9, "{:?}", started.elapsed);
    }

    #[tokio::test(start_paused = true)]
    async fn shutdown_ends_the_wait_to_reset_again_at_once() {
        let errors = vec![RepositoryError::ReadOnly.into()];

        let started = start_worker(errors, vec![], Shutdown::AfterFirstError).await;

        assert_eq!(started.calls, ["reset"], "no job may be claimed");
        assert_eq!(started.jobs_changed_events, 0);
        assert!(started.elapsed < Duration::from_secs(1), "{:?}", started.elapsed);
    }

    #[tokio::test(start_paused = true)]
    async fn shutdown_ends_the_wait_to_claim_again_at_once() {
        let errors = vec![RepositoryError::Busy("locked".into()).into()];

        let started = start_worker(vec![], errors, Shutdown::AfterFirstError).await;

        assert_eq!(started.calls, ["reset", "claim"]);
        assert!(started.elapsed < Duration::from_secs(1), "{:?}", started.elapsed);
    }
}
