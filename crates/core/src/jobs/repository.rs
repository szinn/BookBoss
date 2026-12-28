use chrono::{DateTime, Utc};
use serde::Serialize;

use crate::{Error, jobs::model::Job, repository::Transaction};

#[async_trait::async_trait]
#[cfg_attr(test, mockall::automock)]
pub trait JobRepository: Send + Sync {
    async fn enqueue_raw(&self, transaction: &dyn Transaction, job_type: &str, payload: serde_json::Value, priority: i16) -> Result<Job, Error>;

    /// Enqueue a job with a future `scheduled_at = now + delay`.
    ///
    /// The worker already filters `scheduled_at <= now` in `claim_next`, so
    /// delayed jobs are invisible until their scheduled time arrives.
    async fn enqueue_delayed(
        &self,
        transaction: &dyn Transaction,
        job_type: &str,
        payload: serde_json::Value,
        priority: i16,
        delay: chrono::Duration,
    ) -> Result<Job, Error>;

    /// Claim the next pending job. Returns the claimed job, or `None` if no
    /// job is due or another server claimed it first. The caller then polls
    /// again in a new transaction.
    async fn claim_next(&self, transaction: &dyn Transaction) -> Result<Option<Job>, Error>;

    /// Mark a job as completed. Returns the updated job, or `None` if no row
    /// has the job's ID and version, because the job was changed elsewhere or
    /// is gone. Nothing is changed then.
    async fn complete(&self, transaction: &dyn Transaction, job: Job) -> Result<Option<Job>, Error>;

    /// Mark a job as failed. If `attempt < max_attempts`, reschedules with
    /// exponential backoff (`30s * 2^attempt`) and resets status to pending.
    /// Otherwise sets status to failed and preserves the error message.
    ///
    /// Returns the updated job, or `None` if no row has the job's ID and
    /// version, as for [`complete`](Self::complete).
    async fn fail(&self, transaction: &dyn Transaction, job: Job, error: String) -> Result<Option<Job>, Error>;

    /// Reset any jobs left in `running` state back to `pending`. Called on
    /// startup to recover from a previous crash. Returns the number of jobs
    /// reset.
    async fn reset_running_to_pending(&self, transaction: &dyn Transaction) -> Result<u64, Error>;

    /// Count jobs of the given type that are currently pending or running.
    async fn count_pending_by_type(&self, transaction: &dyn Transaction, job_type: &str) -> Result<u64, Error>;

    /// Count all jobs that are currently pending or running, regardless of
    /// type.
    async fn count_all_pending(&self, transaction: &dyn Transaction) -> Result<u64, Error>;

    /// Delete completed or failed jobs older than the given cutoff.
    /// Returns the number of jobs deleted.
    async fn delete_old_jobs(&self, transaction: &dyn Transaction, cutoff: DateTime<Utc>) -> Result<u64, Error>;
}

/// Marker trait for typed job payloads. Implement this on your payload struct
/// alongside `JobHandler` in your handler crate.
pub trait Enqueueable: Serialize {
    const JOB_TYPE: &'static str;
    const DEFAULT_PRIORITY: i16;
}

/// Extension methods on any `JobRepository` for typed enqueueing.
///
/// Blanket-implemented for all `JobRepository` impls — no manual work per job
/// type.
#[async_trait::async_trait]
pub trait JobRepositoryExt: JobRepository {
    async fn enqueue<P: Enqueueable + Send + Sync>(&self, transaction: &dyn Transaction, payload: &P) -> Result<Job, Error> {
        let value = serde_json::to_value(payload).map_err(|e| Error::Infrastructure(format!("failed to serialize job payload: {e}")))?;
        self.enqueue_raw(transaction, P::JOB_TYPE, value, P::DEFAULT_PRIORITY).await
    }
}

impl<R: JobRepository + ?Sized> JobRepositoryExt for R {}
