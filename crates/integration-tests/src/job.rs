use bb_core::{
    jobs::{Job, JobStatus},
    repository::RepositoryService,
};
use chrono::Duration;

use crate::setup;

/// Adds a job and claims it, each in its own transaction as in the server.
async fn insert_running_job(repos: &RepositoryService) -> Job {
    let tx = repos.repository().begin().await.unwrap();
    // Due a minute ago, because MySQL rounds the time to seconds, and a job due
    // now could be due in the future. (MariaDB cuts the fraction off.)
    repos
        .job_repository()
        .enqueue_delayed(&*tx, "test_job", "payload".into(), 0, -Duration::minutes(1))
        .await
        .unwrap();
    tx.commit().await.unwrap();

    claim(repos).await.expect("the new job is due")
}

async fn claim(repos: &RepositoryService) -> Option<Job> {
    let tx = repos.repository().begin().await.unwrap();
    let job = repos.job_repository().claim_next(&*tx).await.unwrap();
    tx.commit().await.unwrap();
    job
}

async fn complete(repos: &RepositoryService, job: Job) -> Option<Job> {
    let tx = repos.repository().begin().await.unwrap();
    let result = repos.job_repository().complete(&*tx, job).await.unwrap();
    tx.commit().await.unwrap();
    result
}

async fn fail(repos: &RepositoryService, job: Job, error: &str) -> Option<Job> {
    let tx = repos.repository().begin().await.unwrap();
    let result = repos.job_repository().fail(&*tx, job, error.to_owned()).await.unwrap();
    tx.commit().await.unwrap();
    result
}

/// Two servers on one database claim at the same time. SQLite allows only one
/// writer at a time, so it can't happen there.
#[cfg(any(feature = "postgres", feature = "mysql", feature = "mariadb"))]
#[tokio::test]
async fn a_claim_that_another_server_won_ends() {
    let ctx = setup().await;
    let jobs = ctx.repos.job_repository();
    let tx = ctx.repos.repository().begin().await.unwrap();
    let mut ids = Vec::new();
    for priority in [1, 0] {
        let job = jobs
            .enqueue_delayed(&*tx, "test_job", "payload".into(), priority, -Duration::minutes(1))
            .await
            .unwrap();
        ids.push(job.id);
    }
    tx.commit().await.unwrap();

    let first = ctx.repos.repository().begin().await.unwrap();
    let second = ctx.repos.repository().begin().await.unwrap();
    // On MySQL and MariaDB this read fixes what `second` sees from here on:
    // both jobs still waiting.
    assert_eq!(jobs.count_all_pending(&*second).await.unwrap(), 2);

    let won = jobs.claim_next(&*first).await.unwrap().expect("a job is due");
    assert_eq!(won.id, ids[0]);
    first.commit().await.unwrap();

    let lost = tokio::time::timeout(std::time::Duration::from_secs(10), jobs.claim_next(&*second))
        .await
        .expect("the second claim ends")
        .unwrap();
    second.commit().await.unwrap();

    // Postgres shows `second` the commit, so it may have the other job already.
    let next = match lost {
        Some(job) => job,
        None => claim(&ctx.repos).await.expect("the other job is still waiting"),
    };
    assert_eq!(next.id, ids[1]);
}

/// Changes the running job as the start of a second server does.
async fn reset(repos: &RepositoryService) {
    let tx = repos.repository().begin().await.unwrap();
    assert_eq!(repos.job_repository().reset_running_to_pending(&*tx).await.unwrap(), 1);
    tx.commit().await.unwrap();
}

/// Checks that nothing changed `job` after [`reset`]: it is still due, and only
/// the reset and this claim incremented its version.
async fn assert_unchanged_since_reset(repos: &RepositoryService, job: &Job) {
    let claimed = claim(repos).await.expect("the job is still due");
    assert_eq!(claimed.id, job.id);
    assert_eq!(claimed.version, job.version + 2);
    assert_eq!(claimed.error_message, None);
}

#[tokio::test]
async fn complete_saves_the_result_of_a_matching_job() {
    let ctx = setup().await;
    let job = insert_running_job(&ctx.repos).await;

    let completed = complete(&ctx.repos, job.clone()).await.expect("ID and version match");

    assert_eq!(completed.id, job.id);
    assert_eq!(completed.status, JobStatus::Completed);
    assert_eq!(completed.version, job.version + 1);
}

#[tokio::test]
async fn fail_saves_the_result_of_a_matching_job() {
    let ctx = setup().await;
    let retried = insert_running_job(&ctx.repos).await;
    let mut exhausted = insert_running_job(&ctx.repos).await;
    exhausted.attempt = exhausted.max_attempts;

    for (job, status) in [(retried, JobStatus::Pending), (exhausted, JobStatus::Failed)] {
        let failed = fail(&ctx.repos, job.clone(), "simulated").await.expect("ID and version match");

        assert_eq!(failed.id, job.id);
        assert_eq!(failed.status, status);
        assert_eq!(failed.error_message.as_deref(), Some("simulated"));
        assert_eq!(failed.version, job.version + 1);
    }
}

/// Postgres rejects NUL characters, MySQL and MariaDB more than 65,535 bytes,
/// and a database without full Unicode support some non-ASCII characters.
#[tokio::test]
async fn fail_saves_an_error_text_that_a_database_would_reject() {
    let ctx = setup().await;
    let job = insert_running_job(&ctx.repos).await;
    let error = format!("bad\0tag {}", "日".repeat(30_000));
    assert!(error.len() > 65_535);

    let failed = fail(&ctx.repos, job, &error).await.expect("ID and version match");

    let stored = failed.error_message.expect("the error is stored");
    assert!(stored.starts_with(r"badtag \u{65e5}"));
    assert!(stored.len() <= 60_000, "{} bytes", stored.len());
}

#[tokio::test]
async fn fail_stores_non_ascii_characters_as_escapes() {
    let ctx = setup().await;
    let job = insert_running_job(&ctx.repos).await;

    let failed = fail(&ctx.repos, job, "größer als 日").await.expect("ID and version match");

    assert_eq!(failed.error_message.as_deref(), Some(r"gr\u{f6}\u{df}er als \u{65e5}"));
}

#[tokio::test]
async fn complete_drops_the_result_of_a_job_with_an_old_version() {
    let ctx = setup().await;
    let job = insert_running_job(&ctx.repos).await;
    reset(&ctx.repos).await;

    assert!(complete(&ctx.repos, job.clone()).await.is_none());

    assert_unchanged_since_reset(&ctx.repos, &job).await;
}

#[tokio::test]
async fn fail_drops_the_result_of_a_job_with_an_old_version() {
    let ctx = setup().await;
    let job = insert_running_job(&ctx.repos).await;
    reset(&ctx.repos).await;
    let mut exhausted = job.clone();
    exhausted.attempt = exhausted.max_attempts;

    assert!(fail(&ctx.repos, job.clone(), "simulated").await.is_none());
    assert!(fail(&ctx.repos, exhausted, "simulated").await.is_none());

    assert_unchanged_since_reset(&ctx.repos, &job).await;
}
