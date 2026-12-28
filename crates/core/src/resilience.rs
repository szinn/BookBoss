//! Resilience infrastructure for subsystems.
//!
//! [`ResilienceWrapper`] wraps any [`CheckedSubsystem`]: it runs `check()` with
//! exponential backoff until the subsystem is ready to start, then starts it.
//! If the subsystem exits with a transient error, the wrapper loops back to
//! the check phase and restarts. Permanent errors emit a system message and
//! exit cleanly — the tokio-graceful-shutdown `Toplevel` never sees an `Err`.
//!
//! A system message outlives the process if it reports a permanent failure, or
//! if the server is killed while it shows. At its first passed check the
//! wrapper deletes the ones left from earlier runs.

use std::{sync::Arc, time::Duration};

use tokio_graceful_shutdown::{IntoSubsystem, SubsystemHandle};

use crate::{
    Error,
    message::{MessageSeverity, NewSystemMessage, SystemMessageId, SystemMessageService},
};

const BACKOFF_INITIAL: Duration = Duration::from_secs(5);
const BACKOFF_MAX: Duration = Duration::from_mins(5);

/// Result of a subsystem precondition check.
pub enum CheckResult {
    /// Precondition met — proceed to start the subsystem.
    Ok,
    /// Precondition not yet met due to a transient condition (DB unreachable,
    /// NFS mount gone). The wrapper will retry with exponential backoff.
    Transient(String),
    /// Precondition permanently unmet (misconfiguration, wrong credentials).
    /// The wrapper emits a system message and stops — no further retries.
    Permanent(String),
}

/// A subsystem that declares a startup precondition check.
///
/// `Clone` is required because [`ResilienceWrapper`] re-clones the inner
/// subsystem before each `run()` invocation to support restart. All current
/// subsystems hold only `Arc<>` fields and `Duration`, so `#[derive(Clone)]`
/// is sufficient.
#[async_trait::async_trait]
pub trait CheckedSubsystem: Clone + Send + Sync + 'static {
    /// Check whether this subsystem's preconditions are satisfied.
    ///
    /// Called before each `run()` invocation (including after a transient
    /// restart). Should be fast and non-destructive.
    async fn check(&self) -> CheckResult;

    /// Run the subsystem. Only called after `check()` returns `Ok`.
    async fn run(self, subsys: &mut SubsystemHandle) -> Result<(), Error>;
}

/// Wraps a [`CheckedSubsystem`] with precondition checking and automatic
/// restart on transient failures.
///
/// Never returns `Err` to tokio-graceful-shutdown — all failures are handled
/// internally via system messages and clean exits.
pub struct ResilienceWrapper<S: CheckedSubsystem> {
    name: &'static str,
    inner: S,
    system_message_service: Arc<dyn SystemMessageService>,
}

impl<S: CheckedSubsystem> ResilienceWrapper<S> {
    #[must_use]
    pub fn new(name: &'static str, inner: S, system_message_service: Arc<dyn SystemMessageService>) -> Self {
        Self {
            name,
            inner,
            system_message_service,
        }
    }

    /// The `source_task` of this wrapper's system messages.
    fn source_task(&self) -> String {
        format!("resilience.{}", self.name)
    }

    async fn emit_message(&self, id_slot: &mut Option<SystemMessageId>, severity: MessageSeverity, message: String) {
        if id_slot.is_some() {
            return; // Already have an active message — don't duplicate.
        }
        let msg = NewSystemMessage {
            source_task: self.source_task(),
            severity,
            message,
        };
        match self.system_message_service.add_message(msg).await {
            Ok(m) => *id_slot = Some(m.id),
            Err(e) => tracing::warn!(subsystem = self.name, "failed to emit resilience message: {e}"),
        }
    }

    async fn clear_message(&self, id_slot: &mut Option<SystemMessageId>) {
        if let Some(id) = id_slot.take()
            && let Err(e) = self.system_message_service.delete_message(id).await
        {
            tracing::warn!(subsystem = self.name, "failed to clear resilience message: {e}");
        }
    }

    /// Deletes every system message with this wrapper's source. A failure is
    /// only logged, so that it never keeps the subsystem from starting.
    async fn clear_old_messages(&self) {
        let messages = match self.system_message_service.list_messages().await {
            Ok(messages) => messages,
            Err(e) => {
                tracing::warn!(subsystem = self.name, "failed to list old resilience messages: {e}");
                return;
            }
        };
        let source_task = self.source_task();
        for message in messages.into_iter().filter(|m| m.source_task == source_task) {
            self.clear_message(&mut Some(message.id)).await;
        }
    }
}

impl<S: CheckedSubsystem> IntoSubsystem<Error> for ResilienceWrapper<S> {
    async fn run(self, subsys: &mut SubsystemHandle) -> Result<(), Error> {
        let mut message_id: Option<SystemMessageId> = None;
        let mut old_messages_cleared = false;

        loop {
            // ── Phase 1: precondition check with exponential backoff ────────
            let mut delay = BACKOFF_INITIAL;
            loop {
                tokio::select! {
                    () = subsys.on_shutdown_requested() => {
                        self.clear_message(&mut message_id).await;
                        return Ok(());
                    }
                    result = self.inner.check() => match result {
                        CheckResult::Ok => break,
                        CheckResult::Transient(msg) => {
                            tracing::warn!(subsystem = self.name, "check failed (transient): {msg}, retrying in {delay:?}");
                            self.emit_message(
                                &mut message_id,
                                MessageSeverity::Warning,
                                format!("{} temporarily unavailable: {msg}", self.name),
                            ).await;
                            tokio::time::sleep(delay).await;
                            delay = (delay * 2).min(BACKOFF_MAX);
                        }
                        CheckResult::Permanent(msg) => {
                            tracing::error!(subsystem = self.name, "check failed (permanent): {msg}");
                            self.emit_message(
                                &mut message_id,
                                MessageSeverity::Error,
                                format!("{} failed to start (permanent): {msg}", self.name),
                            ).await;
                            return Ok(()); // Clean exit — no server shutdown.
                        }
                    }
                }
            }

            // ── Phase 2: clear degraded message, run the inner subsystem ────
            self.clear_message(&mut message_id).await;
            if !old_messages_cleared {
                self.clear_old_messages().await;
                old_messages_cleared = true;
            }
            tracing::info!(subsystem = self.name, "check passed, starting subsystem");

            match self.inner.clone().run(subsys).await {
                Ok(()) => {
                    tracing::info!(subsystem = self.name, "subsystem exited cleanly");
                    return Ok(());
                }
                Err(e) if e.is_transient() => {
                    tracing::warn!(subsystem = self.name, "exited with transient error: {e}, restarting");
                    // Loop back to check phase.
                }
                Err(e) => {
                    tracing::error!(subsystem = self.name, "exited with permanent error: {e}");
                    self.emit_message(&mut message_id, MessageSeverity::Error, format!("{} failed permanently: {e}", self.name))
                        .await;
                    return Ok(());
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use std::{collections::VecDeque, sync::Mutex};

    use tokio_graceful_shutdown::{SubsystemBuilder, Toplevel};

    use super::*;
    use crate::message::{SystemMessage, service::MockSystemMessageService};

    fn make_mock_message(id: u64) -> SystemMessage {
        SystemMessage {
            id,
            source_task: "test".into(),
            severity: MessageSeverity::Warning,
            message: "test".into(),
            created_at: chrono::Utc::now(),
        }
    }

    fn message_service_that_records(
        added: &Arc<Mutex<Vec<NewSystemMessage>>>,
        deleted: &Arc<Mutex<Vec<SystemMessageId>>>,
    ) -> Arc<dyn crate::message::SystemMessageService> {
        let mut mock = MockSystemMessageService::new();
        let added_clone = added.clone();
        mock.expect_add_message().returning(move |msg| {
            let id = 1u64;
            added_clone.lock().unwrap().push(msg);
            Box::pin(async move { Ok(make_mock_message(id)) })
        });
        let deleted_clone = deleted.clone();
        mock.expect_delete_message().returning(move |id| {
            deleted_clone.lock().unwrap().push(id);
            Box::pin(async { Ok(()) })
        });
        Arc::new(mock)
    }

    // A CheckedSubsystem that fails `fail_checks` times, then succeeds.
    // run() returns Ok immediately (simulates clean shutdown).
    #[derive(Clone)]
    struct SucceedAfterN {
        checks_remaining: Arc<Mutex<usize>>,
    }

    #[async_trait::async_trait]
    impl CheckedSubsystem for SucceedAfterN {
        async fn check(&self) -> CheckResult {
            let mut n = self.checks_remaining.lock().unwrap();
            if *n > 0 {
                *n -= 1;
                CheckResult::Transient("not ready".into())
            } else {
                CheckResult::Ok
            }
        }

        async fn run(self, subsys: &mut SubsystemHandle) -> Result<(), Error> {
            subsys.on_shutdown_requested().await;
            Ok(())
        }
    }

    #[tokio::test]
    async fn check_loop_retries_transient_then_succeeds() {
        let inner = SucceedAfterN {
            checks_remaining: Arc::new(Mutex::new(2)),
        };
        assert!(matches!(inner.check().await, CheckResult::Transient(_)));
        assert!(matches!(inner.check().await, CheckResult::Transient(_)));
        assert!(matches!(inner.check().await, CheckResult::Ok));
    }

    #[tokio::test]
    async fn emit_message_on_first_failure_then_clear_on_recovery() {
        let added = Arc::new(Mutex::new(vec![]));
        let deleted = Arc::new(Mutex::new(vec![]));
        let svc = message_service_that_records(&added, &deleted);

        let inner = SucceedAfterN {
            checks_remaining: Arc::new(Mutex::new(0)),
        };
        let wrapper = ResilienceWrapper::new("Test", inner, svc);

        let mut id_slot: Option<SystemMessageId> = None;

        // Emit a warning message.
        wrapper.emit_message(&mut id_slot, MessageSeverity::Warning, "unavailable".into()).await;
        assert!(id_slot.is_some());
        assert_eq!(added.lock().unwrap().len(), 1);

        // Second emit call is a no-op (id_slot already set).
        wrapper.emit_message(&mut id_slot, MessageSeverity::Warning, "still unavailable".into()).await;
        assert_eq!(added.lock().unwrap().len(), 1);

        // Clear.
        wrapper.clear_message(&mut id_slot).await;
        assert!(id_slot.is_none());
        assert_eq!(deleted.lock().unwrap().len(), 1);
    }

    /// System messages kept in memory, with failures that a test can turn on.
    #[derive(Default)]
    struct FakeMessages {
        messages: Mutex<Vec<SystemMessage>>,
        last_id: Mutex<SystemMessageId>,
        lists: Mutex<usize>,
        list_fails: bool,
        undeletable: Option<SystemMessageId>,
    }

    impl FakeMessages {
        /// Stores a message under the next free ID.
        fn seed(&self, source_task: &str, message: &str) -> SystemMessage {
            let mut last_id = self.last_id.lock().unwrap();
            *last_id += 1;
            let stored = SystemMessage {
                id: *last_id,
                source_task: source_task.into(),
                severity: MessageSeverity::Error,
                message: message.into(),
                created_at: chrono::Utc::now(),
            };
            self.messages.lock().unwrap().push(stored.clone());
            stored
        }

        /// Each message as (source, text), oldest first.
        fn contents(&self) -> Vec<(String, String)> {
            let messages = self.messages.lock().unwrap();
            messages.iter().map(|m| (m.source_task.clone(), m.message.clone())).collect()
        }
    }

    #[async_trait::async_trait]
    impl SystemMessageService for FakeMessages {
        async fn add_message(&self, msg: NewSystemMessage) -> Result<SystemMessage, Error> {
            Ok(self.seed(&msg.source_task, &msg.message))
        }

        async fn list_messages(&self) -> Result<Vec<SystemMessage>, Error> {
            *self.lists.lock().unwrap() += 1;
            if self.list_fails {
                return Err(Error::Infrastructure("list failed".into()));
            }
            Ok(self.messages.lock().unwrap().clone())
        }

        async fn delete_message(&self, id: SystemMessageId) -> Result<(), Error> {
            if self.undeletable == Some(id) {
                return Err(Error::Infrastructure("delete failed".into()));
            }
            self.messages.lock().unwrap().retain(|m| m.id != id);
            Ok(())
        }

        async fn delete_all_messages(&self) -> Result<(), Error> {
            unimplemented!("the wrapper must not delete all messages")
        }

        async fn delete_older_than(&self, _cutoff: chrono::DateTime<chrono::Utc>) -> Result<u64, Error> {
            unimplemented!("the wrapper must not delete messages by age")
        }
    }

    /// Passes every check. Each start ends with the next of `outcomes`, or
    /// cleanly once they are used up.
    #[derive(Clone, Default)]
    struct Scripted {
        outcomes: Arc<Mutex<VecDeque<Error>>>,
        starts: Arc<Mutex<usize>>,
    }

    impl Scripted {
        fn failing_with(errors: impl IntoIterator<Item = Error>) -> Self {
            Self {
                outcomes: Arc::new(Mutex::new(errors.into_iter().collect())),
                ..Self::default()
            }
        }
    }

    #[async_trait::async_trait]
    impl CheckedSubsystem for Scripted {
        async fn check(&self) -> CheckResult {
            CheckResult::Ok
        }

        async fn run(self, _subsys: &mut SubsystemHandle) -> Result<(), Error> {
            *self.starts.lock().unwrap() += 1;
            self.outcomes.lock().unwrap().pop_front().map_or(Ok(()), Err)
        }
    }

    /// Runs the wrapper, named "Test", in a `Toplevel` until it ends.
    async fn run_wrapper(inner: Scripted, messages: &Arc<FakeMessages>) {
        let wrapper = ResilienceWrapper::new("Test", inner, messages.clone());
        let toplevel = Toplevel::new(async move |s: &mut SubsystemHandle| {
            s.start(SubsystemBuilder::new("test", wrapper.into_subsystem()));
        })
        .handle_shutdown_requests(Duration::from_secs(1));
        tokio::time::timeout(Duration::from_secs(10), toplevel)
            .await
            .expect("the wrapper must end")
            .expect("the wrapper must end without an error");
    }

    fn entry(source_task: &str, message: &str) -> (String, String) {
        (source_task.into(), message.into())
    }

    #[tokio::test(start_paused = true)]
    async fn start_deletes_only_this_subsystems_old_messages() {
        let messages = Arc::new(FakeMessages::default());
        messages.seed("resilience.Test", "old failure");
        messages.seed("resilience.TestTwo", "similar name");
        messages.seed("resilience.Test", "old warning");
        messages.seed("file_integrity", "file missing");
        let inner = Scripted::default();

        run_wrapper(inner.clone(), &messages).await;

        assert_eq!(*inner.starts.lock().unwrap(), 1);
        assert_eq!(
            messages.contents(),
            [entry("resilience.TestTwo", "similar name"), entry("file_integrity", "file missing")]
        );
    }

    #[tokio::test(start_paused = true)]
    async fn a_new_permanent_failure_leaves_only_the_new_message() {
        let messages = Arc::new(FakeMessages::default());
        messages.seed("resilience.Test", "old failure");
        messages.seed("resilience.Test", "older failure");
        let inner = Scripted::failing_with([Error::Infrastructure("broken again".into())]);

        run_wrapper(inner, &messages).await;

        assert_eq!(
            messages.contents(),
            [entry("resilience.Test", "Test failed permanently: Infrastructure error: broken again")]
        );
    }

    #[tokio::test(start_paused = true)]
    async fn the_subsystem_starts_if_listing_fails() {
        let messages = Arc::new(FakeMessages {
            list_fails: true,
            ..FakeMessages::default()
        });
        messages.seed("resilience.Test", "old failure");
        let inner = Scripted::default();

        run_wrapper(inner.clone(), &messages).await;

        assert_eq!(*inner.starts.lock().unwrap(), 1);
        assert_eq!(messages.contents(), [entry("resilience.Test", "old failure")]);
    }

    #[tokio::test(start_paused = true)]
    async fn a_failed_deletion_does_not_stop_the_others_or_the_start() {
        let messages = Arc::new(FakeMessages {
            undeletable: Some(1),
            ..FakeMessages::default()
        });
        messages.seed("resilience.Test", "stuck");
        messages.seed("resilience.Test", "old failure");
        let inner = Scripted::default();

        run_wrapper(inner.clone(), &messages).await;

        assert_eq!(*inner.starts.lock().unwrap(), 1);
        assert_eq!(messages.contents(), [entry("resilience.Test", "stuck")]);
    }

    #[tokio::test(start_paused = true)]
    async fn a_restart_does_not_repeat_the_cleanup() {
        let messages = Arc::new(FakeMessages::default());
        let inner = Scripted::failing_with([crate::RepositoryError::Connection("gone".into()).into()]);

        run_wrapper(inner.clone(), &messages).await;

        assert_eq!(*inner.starts.lock().unwrap(), 2);
        assert_eq!(*messages.lists.lock().unwrap(), 1);
    }

    #[tokio::test]
    async fn is_transient_used_for_restart_decision() {
        use crate::{Error, RepositoryError};
        assert!(Error::RepositoryError(RepositoryError::Connection("x".into())).is_transient());
        assert!(!Error::Infrastructure("x".into()).is_transient());
    }
}
