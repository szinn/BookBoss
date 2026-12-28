use std::{sync::Arc, time::Duration};

use tokio_graceful_shutdown::{IntoSubsystem, SubsystemHandle};

use crate::{
    Error,
    event::EventService,
    jobs::{Job, JobRepository, JobService},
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

    /// Saves a job's result. Tries at least once, and after any error waits and
    /// tries again until shutdown is requested. The result is dropped if the
    /// job was changed elsewhere. Returns `false` if shutdown ended the tries.
    async fn save_result(&self, subsys: &SubsystemHandle, job: &Job, result: &JobResult) -> bool {
        let action = match result {
            JobResult::Completed => "complete",
            JobResult::Failed { .. } => "fail",
        };
        loop {
            match self.try_save_result(job.clone(), result.clone()).await {
                Ok(Some(_)) => return true,
                // Or an earlier try worked although it reported an error, for
                // example because the reply to its commit was lost.
                Ok(None) => {
                    tracing::warn!(job_type = job.job_type, job_id = job.id, "job was changed elsewhere; its result was dropped");
                    return true;
                }
                Err(e) => self.pause_after_error(subsys, action, &e).await,
            }
            if subsys.is_shutdown_requested() {
                return false;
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
}

impl IntoSubsystem<Error> for JobWorker {
    async fn run(self, subsys: &mut SubsystemHandle) -> Result<(), Error> {
        // Crash recovery: reset any jobs left running from a previous crash.
        // Uses ? intentionally — if DB is unreachable at startup, the error
        // propagates to the keepalive loop, which triggers the wrapper's check.
        let reset = transaction(&*self.repository, |tx| {
            let job_repo = self.job_repo.clone();
            Box::pin(async move { job_repo.reset_running_to_pending(tx).await })
        })
        .await?;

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
                                Err(e) if e.is_transient() => {
                                    tracing::warn!("database error in job worker (claim_next), trying again in {:?}: {e}", self.retry_pause);
                                    tokio::time::sleep(self.retry_pause).await;
                                    continue;
                                }
                                Err(e) => return Err(e),
                            }
                        };

                        match job {
                            None => {}
                            Some(job) => {
                                job_processed = true;
                                let job_type = job.job_type.clone();
                                let payload = job.payload.clone();

                                let result = match self.job_service.dispatch(&job_type, payload).await {
                                    Ok(()) => JobResult::Completed,
                                    Err(e) => {
                                        tracing::error!(job_type, error = %e, "job handler failed");
                                        JobResult::Failed { message: e.to_string() }
                                    }
                                };
                                if !self.save_result(subsys, &job, &result).await {
                                    continue;
                                }
                                // Also if the result was dropped, because the
                                // queue has changed.
                                self.event_service.notify_jobs_changed();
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

    use tokio::{sync::Notify, time::Instant};
    use tokio_graceful_shutdown::{IntoSubsystem, SubsystemBuilder, SubsystemHandle, Toplevel};
    use tracing::Level;

    use super::JobWorker;
    use crate::{
        Error, RepositoryError,
        event::{AppEvent, create_event_service},
        jobs::{Job, JobStatus, repository::MockJobRepository, service::MockJobService},
        repository::testing::make_mock_repo,
    };

    #[test]
    fn transient_connection_error_is_transient() {
        let e = Error::RepositoryError(RepositoryError::Connection("gone".into()));
        assert!(e.is_transient(), "connection error must be transient");
    }

    #[test]
    fn infrastructure_error_is_not_transient() {
        let e = Error::Infrastructure("bad query".into());
        assert!(!e.is_transient(), "infrastructure error must not be transient");
    }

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
        /// When the first try to save has returned.
        AfterFirstSave,
    }

    /// A call to save a result: the function, and the error text it got.
    type SaveCall = (&'static str, Option<String>);

    struct Outcome {
        saves: Vec<SaveCall>,
        claims: usize,
        logs: Vec<String>,
        jobs_changed_events: usize,
        elapsed: Duration,
    }

    /// Runs one job, whose handler must be called once and returns `result`.
    /// Each try to save returns the next of `saves`. Needs paused time.
    async fn run_job(result: Result<(), Error>, saves: Vec<Save>, shutdown: Shutdown) -> Outcome {
        let logs = Logs::default();
        let _guard = tracing::subscriber::set_default(logs.clone());

        let mut service = MockJobService::new();
        service
            .expect_dispatch()
            .times(1)
            .returning(move |_, _| Box::pin(std::future::ready(result.clone())));

        let done = Arc::new(Notify::new());
        let calls = Arc::new(Mutex::new(vec![]));
        let saves = Arc::new(Mutex::new(VecDeque::from(saves)));
        let save = {
            let (done, calls) = (done.clone(), calls.clone());
            move |function: &'static str, job: Job, error: Option<String>| {
                calls.lock().unwrap().push((function, error));
                if shutdown == Shutdown::AfterFirstSave {
                    done.notify_one();
                }
                let result = match saves.lock().unwrap().pop_front().expect("saved too often") {
                    Save::Works => Ok(Some(job)),
                    Save::NoMatch => Ok(None),
                    Save::Fails(error) => Err(error),
                };
                Box::pin(std::future::ready(result))
            }
        };

        let claims = Arc::new(Mutex::new(0));
        let mut jobs = MockJobRepository::new();
        jobs.expect_reset_running_to_pending().returning(|_| Box::pin(std::future::ready(Ok(0))));
        let (claimed, counted) = (done.clone(), claims.clone());
        let mut job = Some(claimed_job());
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
        jobs.expect_fail().returning(move |_, job, error| save("fail", job, Some(error)));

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
        let elapsed = started.elapsed();

        let mut jobs_changed_events = 0;
        while let Ok(event) = received.try_recv() {
            assert!(matches!(event, AppEvent::JobsChanged));
            jobs_changed_events += 1;
        }
        let saves = calls.lock().unwrap().clone();
        let claims = *claims.lock().unwrap();
        Outcome {
            saves,
            claims,
            logs: logs.about_saving(),
            jobs_changed_events,
            elapsed,
        }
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
        let errors: Vec<Error> = vec![
            RepositoryError::Busy("locked".into()).into(),
            RepositoryError::Connection("gone".into()).into(),
            RepositoryError::Database("disk full".into()).into(),
            RepositoryError::ReadOnly.into(),
            RepositoryError::Constraint("broken".into()).into(),
            RepositoryError::Conflict.into(),
            RepositoryError::NotFound.into(),
            RepositoryError::QueryCanceled.into(),
            Error::Infrastructure("other".into()),
        ];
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

            let outcome = run_job(result, saves, Shutdown::AfterFirstSave).await;

            assert_eq!(outcome.saves, [save]);
            assert_eq!(outcome.claims, 1, "no other job may be claimed");
            assert_eq!(outcome.jobs_changed_events, 0);
            assert!(outcome.elapsed < Duration::from_secs(1), "{:?}", outcome.elapsed);
        }
    }
}
