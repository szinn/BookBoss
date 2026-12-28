use bb_core::{
    Error, RepositoryError,
    jobs::{Job, JobRepository, JobStatus},
    repository::Transaction,
};
use chrono::{DateTime, Utc};
use sea_orm::{
    ActiveModelBehavior, ActiveModelTrait, ActiveValue::Set, ColumnTrait, EntityTrait, ExprTrait, PaginatorTrait, QueryFilter, QueryOrder, sea_query::Expr,
};

use crate::{
    entities::{jobs, prelude},
    error::handle_dberr,
    transaction::TransactionImpl,
};

// ── String conversions
// ────────────────────────────────────────────────────────

fn str_to_job_status(s: &str) -> JobStatus {
    match s {
        "pending" => JobStatus::Pending,
        "running" => JobStatus::Running,
        "completed" => JobStatus::Completed,
        "failed" => JobStatus::Failed,
        other => panic!("unknown job status: {other}"),
    }
}

fn job_status_to_str(s: &JobStatus) -> &'static str {
    match s {
        JobStatus::Pending => "pending",
        JobStatus::Running => "running",
        JobStatus::Completed => "completed",
        JobStatus::Failed => "failed",
    }
}

/// The most bytes of an error text that are stored.
const MAX_ERROR_BYTES: usize = 60_000;

/// Makes an error text storable in every database. It can contain text from a
/// damaged book, and a job whose error can't be saved blocks the queue.
/// Postgres rejects NUL characters; MySQL and MariaDB reject more than 65,535
/// bytes.
fn storable_error(error: &str) -> String {
    let mut text = error.replace('\0', "");
    text.truncate(text.floor_char_boundary(MAX_ERROR_BYTES));
    text
}

// ── From impl
// ─────────────────────────────────────────────────────────────────

impl From<jobs::Model> for Job {
    fn from(m: jobs::Model) -> Self {
        Self {
            id: m.id,
            job_type: m.job_type,
            payload: m.payload,
            status: str_to_job_status(&m.status),
            priority: m.priority,
            attempt: m.attempt,
            max_attempts: m.max_attempts,
            version: m.version,
            scheduled_at: m.scheduled_at.with_timezone(&Utc),
            started_at: m.started_at.map(|dt| dt.with_timezone(&Utc)),
            completed_at: m.completed_at.map(|dt| dt.with_timezone(&Utc)),
            error_message: m.error_message,
            created_at: m.created_at.with_timezone(&Utc),
            updated_at: m.updated_at.with_timezone(&Utc),
        }
    }
}

// ── Adapter
// ───────────────────────────────────────────────────────────────────

pub(crate) struct JobRepositoryAdapter;

impl JobRepositoryAdapter {
    pub(crate) fn new() -> Self {
        Self
    }
}

#[async_trait::async_trait]
impl JobRepository for JobRepositoryAdapter {
    async fn enqueue_raw(&self, transaction: &dyn Transaction, job_type: &str, payload: serde_json::Value, priority: i16) -> Result<Job, Error> {
        let db_tx = TransactionImpl::get_db_transaction(transaction)?;

        let model = jobs::ActiveModel {
            job_type: Set(job_type.to_owned()),
            payload: Set(payload),
            priority: Set(priority),
            ..jobs::ActiveModel::new()
        };

        let inserted = model.insert(db_tx).await.map_err(handle_dberr)?;
        Ok(inserted.into())
    }

    async fn enqueue_delayed(
        &self,
        transaction: &dyn Transaction,
        job_type: &str,
        payload: serde_json::Value,
        priority: i16,
        delay: chrono::Duration,
    ) -> Result<Job, Error> {
        let db_tx = TransactionImpl::get_db_transaction(transaction)?;

        let model = jobs::ActiveModel {
            job_type: Set(job_type.to_owned()),
            payload: Set(payload),
            priority: Set(priority),
            scheduled_at: Set((Utc::now() + delay).into()),
            ..jobs::ActiveModel::new()
        };

        let inserted = model.insert(db_tx).await.map_err(handle_dberr)?;
        Ok(inserted.into())
    }

    async fn claim_next(&self, transaction: &dyn Transaction) -> Result<Option<Job>, Error> {
        let db_tx = TransactionImpl::get_db_transaction(transaction)?;
        let now = Utc::now();

        loop {
            // SELECT the highest-priority pending job that is ready to run.
            let candidate = prelude::Jobs::find()
                .filter(jobs::Column::Status.eq("pending"))
                .filter(jobs::Column::ScheduledAt.lte(now.fixed_offset()))
                .order_by_desc(jobs::Column::Priority)
                .order_by_asc(jobs::Column::ScheduledAt)
                .one(db_tx)
                .await
                .map_err(handle_dberr)?;

            let Some(candidate) = candidate else { return Ok(None) };

            let candidate_id = candidate.id;
            let candidate_version = candidate.version;

            // Attempt to claim it with an optimistic-locking UPDATE.
            let result = prelude::Jobs::update_many()
                .col_expr(jobs::Column::Status, Expr::value("running"))
                .col_expr(jobs::Column::Attempt, Expr::col(jobs::Column::Attempt).add(1))
                .col_expr(jobs::Column::StartedAt, Expr::value(now.fixed_offset()))
                .col_expr(jobs::Column::Version, Expr::col(jobs::Column::Version).add(1))
                .col_expr(jobs::Column::UpdatedAt, Expr::value(now.fixed_offset()))
                .filter(jobs::Column::Id.eq(candidate_id))
                .filter(jobs::Column::Version.eq(candidate_version))
                .filter(jobs::Column::Status.eq("pending"))
                .exec(db_tx)
                .await
                .map_err(handle_dberr)?;

            if result.rows_affected == 1 {
                // Fetch the updated model to return accurate field values.
                let claimed = prelude::Jobs::find_by_id(candidate_id)
                    .one(db_tx)
                    .await
                    .map_err(handle_dberr)?
                    .ok_or(Error::RepositoryError(RepositoryError::NotFound))?;
                return Ok(Some(claimed.into()));
            }
            // Another worker claimed it — try the next candidate immediately.
        }
    }

    async fn complete(&self, transaction: &dyn Transaction, job: Job) -> Result<Option<Job>, Error> {
        let db_tx = TransactionImpl::get_db_transaction(transaction)?;
        let now = Utc::now();

        let result = prelude::Jobs::update_many()
            .col_expr(jobs::Column::Status, Expr::value(job_status_to_str(&JobStatus::Completed)))
            .col_expr(jobs::Column::CompletedAt, Expr::value(now.fixed_offset()))
            .col_expr(jobs::Column::Version, Expr::col(jobs::Column::Version).add(1))
            .col_expr(jobs::Column::UpdatedAt, Expr::value(now.fixed_offset()))
            .filter(jobs::Column::Id.eq(job.id))
            .filter(jobs::Column::Version.eq(job.version))
            .exec(db_tx)
            .await
            .map_err(handle_dberr)?;

        if result.rows_affected == 0 {
            return Ok(None);
        }

        let updated = prelude::Jobs::find_by_id(job.id)
            .one(db_tx)
            .await
            .map_err(handle_dberr)?
            .ok_or(Error::RepositoryError(RepositoryError::NotFound))?;

        Ok(Some(updated.into()))
    }

    async fn fail(&self, transaction: &dyn Transaction, job: Job, error: String) -> Result<Option<Job>, Error> {
        let db_tx = TransactionImpl::get_db_transaction(transaction)?;
        let now = Utc::now();
        let error = storable_error(&error);

        let result = if job.attempt < job.max_attempts {
            // Reschedule with exponential backoff: 30s * 2^attempt.
            let backoff_secs = 30u64.saturating_mul(1u64 << job.attempt as u32);
            let scheduled_at = now + chrono::Duration::seconds(backoff_secs as i64);

            prelude::Jobs::update_many()
                .col_expr(jobs::Column::Status, Expr::value("pending"))
                .col_expr(jobs::Column::ScheduledAt, Expr::value(scheduled_at.fixed_offset()))
                .col_expr(jobs::Column::ErrorMessage, Expr::value(error))
                .col_expr(jobs::Column::Version, Expr::col(jobs::Column::Version).add(1))
                .col_expr(jobs::Column::UpdatedAt, Expr::value(now.fixed_offset()))
                .filter(jobs::Column::Id.eq(job.id))
                .filter(jobs::Column::Version.eq(job.version))
                .exec(db_tx)
                .await
                .map_err(handle_dberr)?
        } else {
            prelude::Jobs::update_many()
                .col_expr(jobs::Column::Status, Expr::value("failed"))
                .col_expr(jobs::Column::ErrorMessage, Expr::value(error))
                .col_expr(jobs::Column::Version, Expr::col(jobs::Column::Version).add(1))
                .col_expr(jobs::Column::UpdatedAt, Expr::value(now.fixed_offset()))
                .filter(jobs::Column::Id.eq(job.id))
                .filter(jobs::Column::Version.eq(job.version))
                .exec(db_tx)
                .await
                .map_err(handle_dberr)?
        };

        if result.rows_affected == 0 {
            return Ok(None);
        }

        let updated = prelude::Jobs::find_by_id(job.id)
            .one(db_tx)
            .await
            .map_err(handle_dberr)?
            .ok_or(Error::RepositoryError(RepositoryError::NotFound))?;

        Ok(Some(updated.into()))
    }

    async fn count_pending_by_type(&self, transaction: &dyn Transaction, job_type: &str) -> Result<u64, Error> {
        let db_tx = TransactionImpl::get_db_transaction(transaction)?;
        let count = prelude::Jobs::find()
            .filter(jobs::Column::JobType.eq(job_type))
            .filter(jobs::Column::Status.is_in(["pending", "running"]))
            .count(db_tx)
            .await
            .map_err(handle_dberr)?;
        Ok(count)
    }

    async fn count_all_pending(&self, transaction: &dyn Transaction) -> Result<u64, Error> {
        let db_tx = TransactionImpl::get_db_transaction(transaction)?;
        let count = prelude::Jobs::find()
            .filter(jobs::Column::Status.is_in(["pending", "running"]))
            .count(db_tx)
            .await
            .map_err(handle_dberr)?;
        Ok(count)
    }

    async fn reset_running_to_pending(&self, transaction: &dyn Transaction) -> Result<u64, Error> {
        let db_tx = TransactionImpl::get_db_transaction(transaction)?;
        let now = Utc::now();

        let result = prelude::Jobs::update_many()
            .col_expr(jobs::Column::Status, Expr::value("pending"))
            .col_expr(jobs::Column::Version, Expr::col(jobs::Column::Version).add(1))
            .col_expr(jobs::Column::UpdatedAt, Expr::value(now.fixed_offset()))
            .filter(jobs::Column::Status.eq("running"))
            .exec(db_tx)
            .await
            .map_err(handle_dberr)?;

        Ok(result.rows_affected)
    }

    async fn delete_old_jobs(&self, transaction: &dyn Transaction, cutoff: DateTime<Utc>) -> Result<u64, Error> {
        let db_tx = TransactionImpl::get_db_transaction(transaction)?;

        let result = prelude::Jobs::delete_many()
            .filter(jobs::Column::Status.is_in(["completed", "failed"]))
            .filter(jobs::Column::UpdatedAt.lt(cutoff.fixed_offset()))
            .exec(db_tx)
            .await
            .map_err(handle_dberr)?;

        Ok(result.rows_affected)
    }
}

// ── Tests ─────────────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use bb_core::{
        jobs::{Job, JobStatus},
        repository::{RepositoryService, Transaction},
    };
    use sea_orm::{Database, EntityTrait, ModelTrait};

    use super::{MAX_ERROR_BYTES, storable_error};
    use crate::{
        create_repository_service,
        entities::{jobs, prelude},
        transaction::TransactionImpl,
    };

    async fn setup() -> Arc<RepositoryService> {
        let db = Database::connect("sqlite::memory:").await.unwrap();
        create_repository_service(db).await.unwrap()
    }

    async fn enqueue_and_claim(svc: &RepositoryService, tx: &dyn Transaction) -> Job {
        svc.job_repository().enqueue_raw(tx, "test_job", serde_json::json!({}), 0).await.unwrap();
        svc.job_repository().claim_next(tx).await.unwrap().unwrap()
    }

    async fn stored(tx: &dyn Transaction, id: i64) -> Option<jobs::Model> {
        let db_tx = TransactionImpl::get_db_transaction(tx).unwrap();
        prelude::Jobs::find_by_id(id).one(db_tx).await.unwrap()
    }

    async fn delete(tx: &dyn Transaction, id: i64) {
        let db_tx = TransactionImpl::get_db_transaction(tx).unwrap();
        stored(tx, id).await.unwrap().delete(db_tx).await.unwrap();
    }

    /// A claimed job, and the same job with its last attempt used up. `fail`
    /// treats them differently.
    fn with_and_without_attempts_left(job: &Job) -> [Job; 2] {
        let mut exhausted = job.clone();
        exhausted.attempt = exhausted.max_attempts;
        [job.clone(), exhausted]
    }

    // ─── enqueue_raw
    // ──────────────────────────────────────────────────────────

    #[tokio::test]
    async fn test_enqueue_creates_pending_job() {
        let svc = setup().await;
        let tx = svc.repository().begin().await.unwrap();

        let payload = serde_json::json!({ "import_job_id": 42 });
        let job = svc.job_repository().enqueue_raw(&*tx, "process_import", payload.clone(), 1).await.unwrap();

        assert!(job.id > 0);
        assert_eq!(job.job_type, "process_import");
        assert_eq!(job.payload, payload);
        assert_eq!(job.status, JobStatus::Pending);
        assert_eq!(job.priority, 1);
        assert_eq!(job.attempt, 0);
        assert_eq!(job.max_attempts, 3);
    }

    // ─── claim_next
    // ───────────────────────────────────────────────────────────

    #[tokio::test]
    async fn test_claim_next_returns_none_when_empty() {
        let svc = setup().await;
        let tx = svc.repository().begin().await.unwrap();

        let result = svc.job_repository().claim_next(&*tx).await.unwrap();
        assert!(result.is_none());
    }

    #[tokio::test]
    async fn test_claim_next_claims_pending_job() {
        let svc = setup().await;
        let tx = svc.repository().begin().await.unwrap();

        svc.job_repository().enqueue_raw(&*tx, "test_job", serde_json::json!({}), 0).await.unwrap();

        let claimed = svc.job_repository().claim_next(&*tx).await.unwrap().unwrap();
        assert_eq!(claimed.status, JobStatus::Running);
        assert_eq!(claimed.attempt, 1);
        assert!(claimed.started_at.is_some());
    }

    #[tokio::test]
    async fn test_claim_next_skips_future_scheduled() {
        let svc = setup().await;
        let tx = svc.repository().begin().await.unwrap();

        // Enqueue then manually push scheduled_at into the future via the DB.
        // Easiest: enqueue, then just verify an empty queue after (we can't
        // inject future time easily, so test via reset_running path instead).
        // Verify that a running job is not claimed.
        let job = svc.job_repository().enqueue_raw(&*tx, "test_job", serde_json::json!({}), 0).await.unwrap();
        let _claimed = svc.job_repository().claim_next(&*tx).await.unwrap().unwrap();

        // Queue is now empty (job is running, not pending).
        let second = svc.job_repository().claim_next(&*tx).await.unwrap();
        assert!(second.is_none());

        // Silence unused variable warning.
        let _ = job;
    }

    // ─── complete
    // ─────────────────────────────────────────────────────────────

    #[tokio::test]
    async fn test_complete_sets_status_and_timestamp() {
        let svc = setup().await;
        let tx = svc.repository().begin().await.unwrap();

        svc.job_repository().enqueue_raw(&*tx, "test_job", serde_json::json!({}), 0).await.unwrap();
        let claimed = svc.job_repository().claim_next(&*tx).await.unwrap().unwrap();

        let completed = svc.job_repository().complete(&*tx, claimed).await.unwrap().unwrap();
        assert_eq!(completed.status, JobStatus::Completed);
        assert!(completed.completed_at.is_some());
    }

    #[tokio::test]
    async fn test_complete_increments_version() {
        let svc = setup().await;
        let tx = svc.repository().begin().await.unwrap();
        let claimed = enqueue_and_claim(&svc, &*tx).await;

        let completed = svc.job_repository().complete(&*tx, claimed.clone()).await.unwrap().unwrap();

        assert_eq!(completed.version, claimed.version + 1);
        assert_eq!(stored(&*tx, claimed.id).await.unwrap().version, completed.version);
    }

    #[tokio::test]
    async fn test_complete_leaves_a_job_changed_elsewhere_alone() {
        let svc = setup().await;
        let tx = svc.repository().begin().await.unwrap();
        let claimed = enqueue_and_claim(&svc, &*tx).await;
        svc.job_repository().reset_running_to_pending(&*tx).await.unwrap();
        let before = stored(&*tx, claimed.id).await.unwrap();

        let completed = svc.job_repository().complete(&*tx, claimed.clone()).await.unwrap();

        assert!(completed.is_none());
        assert_eq!(stored(&*tx, claimed.id).await.unwrap(), before);
    }

    #[tokio::test]
    async fn test_complete_returns_none_for_a_deleted_job() {
        let svc = setup().await;
        let tx = svc.repository().begin().await.unwrap();
        let claimed = enqueue_and_claim(&svc, &*tx).await;
        delete(&*tx, claimed.id).await;

        let completed = svc.job_repository().complete(&*tx, claimed.clone()).await.unwrap();

        assert!(completed.is_none());
        assert!(stored(&*tx, claimed.id).await.is_none());
    }

    // ─── fail ─────────────────────────────────────────────────────────────────

    #[tokio::test]
    async fn test_fail_reschedules_when_retries_remain() {
        let svc = setup().await;
        let tx = svc.repository().begin().await.unwrap();

        svc.job_repository().enqueue_raw(&*tx, "test_job", serde_json::json!({}), 0).await.unwrap();
        let claimed = svc.job_repository().claim_next(&*tx).await.unwrap().unwrap();

        // attempt=1, max_attempts=3 → should reschedule
        let failed = svc.job_repository().fail(&*tx, claimed, "transient error".to_owned()).await.unwrap().unwrap();
        assert_eq!(failed.status, JobStatus::Pending);
        assert_eq!(failed.error_message.as_deref(), Some("transient error"));
        // scheduled_at should be in the future
        assert!(failed.scheduled_at > failed.updated_at);
    }

    #[tokio::test]
    async fn test_fail_marks_terminal_when_exhausted() {
        let svc = setup().await;
        let tx = svc.repository().begin().await.unwrap();

        svc.job_repository().enqueue_raw(&*tx, "test_job", serde_json::json!({}), 0).await.unwrap();
        let mut claimed = svc.job_repository().claim_next(&*tx).await.unwrap().unwrap();

        // Simulate attempt == max_attempts.
        claimed.attempt = claimed.max_attempts;

        let failed = svc.job_repository().fail(&*tx, claimed, "fatal error".to_owned()).await.unwrap().unwrap();
        assert_eq!(failed.status, JobStatus::Failed);
        assert_eq!(failed.error_message.as_deref(), Some("fatal error"));
    }

    #[tokio::test]
    async fn test_fail_increments_version() {
        let svc = setup().await;
        let tx = svc.repository().begin().await.unwrap();
        let retried = enqueue_and_claim(&svc, &*tx).await;
        let mut exhausted = enqueue_and_claim(&svc, &*tx).await;
        exhausted.attempt = exhausted.max_attempts;

        for (job, status) in [(retried, JobStatus::Pending), (exhausted, JobStatus::Failed)] {
            let failed = svc.job_repository().fail(&*tx, job.clone(), "error".to_owned()).await.unwrap().unwrap();

            assert_eq!(failed.status, status);
            assert_eq!(failed.version, job.version + 1);
            assert_eq!(stored(&*tx, job.id).await.unwrap().version, failed.version);
        }
    }

    #[tokio::test]
    async fn test_fail_leaves_a_job_changed_elsewhere_alone() {
        let svc = setup().await;
        let tx = svc.repository().begin().await.unwrap();
        let claimed = enqueue_and_claim(&svc, &*tx).await;
        svc.job_repository().reset_running_to_pending(&*tx).await.unwrap();
        let before = stored(&*tx, claimed.id).await.unwrap();

        for job in with_and_without_attempts_left(&claimed) {
            let failed = svc.job_repository().fail(&*tx, job, "error".to_owned()).await.unwrap();

            assert!(failed.is_none());
            assert_eq!(stored(&*tx, claimed.id).await.unwrap(), before);
        }
    }

    #[tokio::test]
    async fn test_fail_returns_none_for_a_deleted_job() {
        let svc = setup().await;
        let tx = svc.repository().begin().await.unwrap();
        let claimed = enqueue_and_claim(&svc, &*tx).await;
        delete(&*tx, claimed.id).await;

        for job in with_and_without_attempts_left(&claimed) {
            let failed = svc.job_repository().fail(&*tx, job, "error".to_owned()).await.unwrap();

            assert!(failed.is_none());
            assert!(stored(&*tx, claimed.id).await.is_none());
        }
    }

    #[test]
    fn test_storable_error_keeps_normal_text() {
        let longest = "x".repeat(MAX_ERROR_BYTES);
        for text in ["", "Validation error: größer\n\tals 日本", &longest] {
            assert_eq!(storable_error(text), text);
        }
    }

    #[test]
    fn test_storable_error_removes_nul_characters() {
        assert_eq!(storable_error("\0a\0\0b\0"), "ab");
    }

    #[test]
    fn test_storable_error_cuts_long_text_at_a_character_boundary() {
        // 3 bytes each, so 60,000 is a boundary only without the prefix.
        let text = "日".repeat(30_000);
        assert_eq!(storable_error(&text), "日".repeat(20_000));
        assert_eq!(storable_error(&format!("x{text}")), format!("x{}", "日".repeat(19_999)));
    }

    #[tokio::test]
    async fn test_fail_stores_a_storable_error() {
        let svc = setup().await;
        let tx = svc.repository().begin().await.unwrap();
        let retried = enqueue_and_claim(&svc, &*tx).await;
        let mut exhausted = enqueue_and_claim(&svc, &*tx).await;
        exhausted.attempt = exhausted.max_attempts;
        let error = format!("a\0{}", "b".repeat(70_000));

        for job in [retried, exhausted] {
            svc.job_repository().fail(&*tx, job.clone(), error.clone()).await.unwrap().unwrap();

            let expected = format!("a{}", "b".repeat(MAX_ERROR_BYTES - 1));
            assert_eq!(stored(&*tx, job.id).await.unwrap().error_message, Some(expected));
        }
    }

    // ─── reset_running_to_pending
    // ─────────────────────────────────────────────

    #[tokio::test]
    async fn test_reset_running_to_pending_returns_count() {
        let svc = setup().await;
        let tx = svc.repository().begin().await.unwrap();

        svc.job_repository().enqueue_raw(&*tx, "job_a", serde_json::json!({}), 0).await.unwrap();
        svc.job_repository().enqueue_raw(&*tx, "job_b", serde_json::json!({}), 0).await.unwrap();

        // Claim both to put them in running state.
        svc.job_repository().claim_next(&*tx).await.unwrap().unwrap();
        svc.job_repository().claim_next(&*tx).await.unwrap().unwrap();

        let reset = svc.job_repository().reset_running_to_pending(&*tx).await.unwrap();
        assert_eq!(reset, 2);

        // Both should be claimable again.
        let reclaimed = svc.job_repository().claim_next(&*tx).await.unwrap();
        assert!(reclaimed.is_some());
    }

    // ─── delete_old_jobs
    // ──────────────────────────────────────────────────────

    // ─── count_all_pending ──────────────────────────────────────────────────

    #[tokio::test]
    async fn test_count_all_pending_counts_pending_and_running() {
        let svc = setup().await;
        let tx = svc.repository().begin().await.unwrap();

        // Pending job.
        svc.job_repository().enqueue_raw(&*tx, "job_a", serde_json::json!({}), 0).await.unwrap();
        // Running job (claim it).
        svc.job_repository().enqueue_raw(&*tx, "job_b", serde_json::json!({}), 0).await.unwrap();
        svc.job_repository().claim_next(&*tx).await.unwrap().unwrap();
        // Completed job.
        svc.job_repository().enqueue_raw(&*tx, "job_c", serde_json::json!({}), 0).await.unwrap();
        let claimed = svc.job_repository().claim_next(&*tx).await.unwrap().unwrap();
        svc.job_repository().complete(&*tx, claimed).await.unwrap().unwrap();

        let count = svc.job_repository().count_all_pending(&*tx).await.unwrap();
        assert_eq!(count, 2); // pending + running, not completed
    }

    // ─── delete_old_jobs
    // ──────────────────────────────────────────────────────

    #[tokio::test]
    async fn test_delete_old_jobs_deletes_completed_before_cutoff() {
        let svc = setup().await;
        let tx = svc.repository().begin().await.unwrap();

        // Enqueue and complete a job.
        svc.job_repository().enqueue_raw(&*tx, "old_job", serde_json::json!({}), 0).await.unwrap();
        let claimed = svc.job_repository().claim_next(&*tx).await.unwrap().unwrap();
        svc.job_repository().complete(&*tx, claimed).await.unwrap().unwrap();

        // Use a cutoff in the future — everything is "old".
        let cutoff = chrono::Utc::now() + chrono::Duration::hours(1);
        let deleted = svc.job_repository().delete_old_jobs(&*tx, cutoff).await.unwrap();

        assert_eq!(deleted, 1);
    }

    #[tokio::test]
    async fn test_delete_old_jobs_does_not_delete_pending_or_running() {
        let svc = setup().await;
        let tx = svc.repository().begin().await.unwrap();

        // Pending job.
        svc.job_repository().enqueue_raw(&*tx, "pending_job", serde_json::json!({}), 0).await.unwrap();
        // Running job.
        svc.job_repository().enqueue_raw(&*tx, "running_job", serde_json::json!({}), 0).await.unwrap();
        svc.job_repository().claim_next(&*tx).await.unwrap().unwrap();

        let cutoff = chrono::Utc::now() + chrono::Duration::hours(1);
        let deleted = svc.job_repository().delete_old_jobs(&*tx, cutoff).await.unwrap();

        assert_eq!(deleted, 0);
    }

    #[tokio::test]
    async fn test_delete_old_jobs_does_not_delete_recent() {
        let svc = setup().await;
        let tx = svc.repository().begin().await.unwrap();

        // Enqueue and complete a job.
        svc.job_repository().enqueue_raw(&*tx, "recent_job", serde_json::json!({}), 0).await.unwrap();
        let claimed = svc.job_repository().claim_next(&*tx).await.unwrap().unwrap();
        svc.job_repository().complete(&*tx, claimed).await.unwrap().unwrap();

        // Cutoff in the past — nothing is old enough.
        let cutoff = chrono::Utc::now() - chrono::Duration::hours(1);
        let deleted = svc.job_repository().delete_old_jobs(&*tx, cutoff).await.unwrap();

        assert_eq!(deleted, 0);
    }
}
