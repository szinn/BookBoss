use std::{path::PathBuf, sync::Arc};

use super::{ImportJob, ImportJobId, ImportStatus, ProcessImportPayload, import_message};
use crate::{
    CoreServices, Error, RepositoryError,
    jobs::JobHandler,
    message::{MessageSeverity, short_error},
    repository::transaction,
    storage::{ImportedFile, trash_imported_file},
};

/// Handles `process_import` jobs by fetching the `ImportJob` and running it
/// through the acquisition pipeline.
///
/// `PipelineService::process_job` is responsible for all status transitions
/// and DB writes of an attempt. The handler only ends an import whose last
/// attempt failed.
pub(crate) struct ProcessImportHandler {
    core: Arc<CoreServices>,
}

impl ProcessImportHandler {
    pub(crate) fn new(core: Arc<CoreServices>) -> Self {
        Self { core }
    }

    /// Stores the final status and error text, unless the import was finished
    /// elsewhere in the meantime.
    async fn end_import(&self, id: ImportJobId, status: ImportStatus, error: &str) -> Result<(), Error> {
        let imports = self.core.repository_service.import_job_repository().clone();
        let error = error.to_owned();
        transaction(&**self.core.repository_service.repository(), |tx| {
            Box::pin(async move {
                if let Some(import) = imports.find_by_id(tx, id).await?
                    && is_unfinished(&import)
                {
                    let ended = ImportJob {
                        status,
                        error_message: Some(error),
                        ..import
                    };
                    imports.update_job(tx, ended).await?;
                }
                Ok(())
            })
        })
        .await
    }
}

fn is_unfinished(import: &ImportJob) -> bool {
    matches!(import.status, ImportStatus::Pending | ImportStatus::Extracting | ImportStatus::Identifying)
}

impl JobHandler for ProcessImportHandler {
    const JOB_TYPE: &'static str = "process_import";
    const DISPLAY_NAME: &'static str = "Process Import";
    type Payload = ProcessImportPayload;

    async fn handle(&self, payload: ProcessImportPayload) -> Result<(), Error> {
        let job = self
            .core
            .import_job_service
            .find_by_id(payload.import_job_id)
            .await?
            .ok_or(Error::RepositoryError(RepositoryError::NotFound))?;

        self.core.pipeline_service.process_job(job).await?;

        Ok(())
    }

    /// Moves the file to the trash, marks the import as `Error` and tells the
    /// user.
    async fn on_failed(&self, payload: ProcessImportPayload, error: &str) -> Result<(), Error> {
        let Some(import) = self.core.import_job_service.find_by_id(payload.import_job_id).await? else {
            return Ok(());
        };
        if !is_unfinished(&import) {
            return Ok(());
        }

        // Move the file first: if the import were `Error` while its file is
        // still in the bookdrop, any scan would queue it again. This doesn't
        // rule out a second import: a scan that hashed the file before the move
        // can queue it once the import is `Error`. That import ends as `Error`
        // too, because its file is gone.
        let path = PathBuf::from(&import.file_path);
        let file = trash_imported_file(self.core.file_store.as_ref(), &path, &import.file_hash).await;

        // A file that couldn't be moved must not be queued again and again, so
        // its import stays `Pending`.
        let status = match file {
            ImportedFile::Trashed | ImportedFile::Gone => ImportStatus::Error,
            ImportedFile::NotMoved => ImportStatus::Pending,
        };
        // Go on after an error: the user must know where the file went.
        if let Err(e) = self.end_import(import.id, status, error).await {
            tracing::error!(import_job_id = import.id, error = %e, "failed to update an import that failed for good");
        }

        let outcome = match file {
            ImportedFile::Trashed => " Moved to Trash.",
            ImportedFile::Gone => "",
            ImportedFile::NotMoved => " It could not be moved to Trash, so it is still in the bookdrop and will be tried again later.",
        };
        let text = format!("could not be imported: {}.{outcome}", short_error(error));
        self.core
            .system_message_service
            .add_message(import_message(&path, MessageSeverity::Error, &text))
            .await?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use std::{
        path::{Path, PathBuf},
        sync::{Arc, Mutex},
        time::Duration,
    };

    use tempfile::TempDir;
    use tokio::time::Instant;
    use tokio_graceful_shutdown::{IntoSubsystem, SubsystemBuilder, SubsystemHandle, Toplevel};

    use super::ProcessImportHandler;
    use crate::{
        CoreServices, Error, ExternalServicesBuilder, RepositoryError,
        book::{Book, BookFile, BookStatus, FileFormat, repository::book::MockBookRepository},
        create_services,
        format::MockFormatService,
        import::{ImportJob, ImportJobToken, ImportStatus, NewImportJob, ProcessImportPayload, repository::import_job::MockImportJobRepository},
        jobs::{Enqueueable, Job, JobHandler, JobServiceExt, JobStatus, JobWorker, repository::MockJobRepository},
        message::{MessageSeverity, SystemMessage, repository::MockSystemMessageRepository},
        pipeline::ExtractedMetadata,
        repository::testing::default_repository_service_builder,
        storage::MockFileStoreService,
    };

    #[test]
    fn payload_serde_roundtrip() {
        let payload = ProcessImportPayload { import_job_id: 42 };
        let json = serde_json::to_value(&payload).unwrap();
        let back: ProcessImportPayload = serde_json::from_value(json).unwrap();
        assert_eq!(back.import_job_id, 42);
    }

    #[test]
    fn payload_job_type_and_priority() {
        assert_eq!(ProcessImportPayload::JOB_TYPE, "process_import");
        assert_eq!(ProcessImportPayload::DEFAULT_PRIORITY, crate::jobs::PRIORITY_USER);
    }

    // ─── A server with in-memory tables ──────────────────────────────────────

    const FILE_NAME: &str = "dune.epub";
    const CONTENT: &[u8] = b"content";

    struct QueuedJob {
        job: Job,
        due: Instant,
    }

    /// What the mocks of a [`TestServer`] store, and what they do.
    #[derive(Default)]
    struct State {
        imports: Vec<ImportJob>,
        jobs: Vec<QueuedJob>,
        messages: Vec<(String, MessageSeverity, String)>,
        /// How many times the scanner listed the bookdrop.
        scans: usize,
        /// The hash and content of each file stored in `Originals/`.
        originals: Vec<(String, Vec<u8>)>,
        /// How many times metadata was extracted.
        extractions: usize,
        /// The import's status when its file was copied to the trash.
        status_at_trash_copy: Option<ImportStatus>,
        /// How many of the first extractions fail.
        failing_extractions: usize,
        /// Changing an import to this status fails.
        failing_status: Option<ImportStatus>,
        trash_is_read_only: bool,
    }

    type SharedState = Arc<Mutex<State>>;

    /// The core services on real directories, but with repositories that keep
    /// their records in memory. They follow the rules of the database adapters.
    /// The pauses between a job's attempts use tokio's clock, so that they pass
    /// at once if it is paused.
    struct TestServer {
        state: SharedState,
        core: Arc<CoreServices>,
        bookdrop: TempDir,
        trash: TempDir,
    }

    impl TestServer {
        fn new(state: State) -> Self {
            let state = Arc::new(Mutex::new(state));
            let bookdrop = tempfile::tempdir().unwrap();
            let trash = tempfile::tempdir().unwrap();

            let mut messages = MockSystemMessageRepository::new();
            let shared = state.clone();
            messages.expect_add_message().returning(move |_, msg| {
                let added = (msg.source_task.clone(), msg.severity, msg.message.clone());
                shared.lock().unwrap().messages.push(added);
                let message = SystemMessage {
                    id: 1,
                    source_task: msg.source_task,
                    severity: msg.severity,
                    message: msg.message,
                    created_at: chrono::Utc::now(),
                };
                Box::pin(std::future::ready(Ok(message)))
            });

            let repository_service = default_repository_service_builder()
                .import_job_repository(Arc::new(import_repository(&state)))
                .job_repository(Arc::new(job_repository(&state)))
                .book_repository(Arc::new(book_repository()))
                .system_message_repository(Arc::new(messages))
                .build()
                .expect("all fields provided");
            let external = ExternalServicesBuilder::default()
                .repository_service(Arc::new(repository_service))
                .file_store(Arc::new(file_store(&state, trash.path().to_owned())))
                .format_service(Arc::new(format_service(&state)))
                .bookdrop_path(bookdrop.path().to_owned())
                .scan_interval(Duration::from_secs(5))
                .build()
                .expect("all fields provided");
            let core = create_services(external, "test-encryption-secret").unwrap();

            Self { state, core, bookdrop, trash }
        }

        fn file(&self) -> PathBuf {
            self.bookdrop.path().join(FILE_NAME)
        }

        fn trashed_file(&self) -> PathBuf {
            self.trash.path().join(FILE_NAME)
        }

        fn trashed_names(&self) -> Vec<String> {
            let entries = std::fs::read_dir(self.trash.path()).unwrap();
            entries.map(|entry| entry.unwrap().file_name().into_string().unwrap()).collect()
        }

        fn write_file(&self, content: &[u8]) {
            std::fs::write(self.file(), content).unwrap();
        }

        /// Runs the scanner and the job worker for 10 minutes, in which a job
        /// can use all its attempts. Needs paused time.
        async fn run(&self) {
            self.core.job_service.register(ProcessImportHandler::new(self.core.clone()));
            let scan = self.core.take_bookdrop_scan_subsystem().expect("runs once");
            let repositories = &self.core.repository_service;
            let worker = JobWorker::new(
                self.core.job_service.clone(),
                repositories.repository().clone(),
                repositories.job_repository().clone(),
                Duration::from_secs(5),
                Duration::from_secs(10),
                self.core.event_service.clone(),
            );
            Toplevel::new(async move |s: &mut SubsystemHandle| {
                s.start(SubsystemBuilder::new("scan", scan.into_subsystem()));
                s.start(SubsystemBuilder::new("worker", worker.into_subsystem()));
                tokio::time::sleep(Duration::from_mins(10)).await;
                s.request_shutdown();
            })
            // The scanner's timer chooses at random between shutdown and one
            // more second of waiting, so it can need several seconds to end.
            .handle_shutdown_requests(Duration::from_mins(1))
            .await
            .expect("the subsystems must end without an error");

            let scans = self.state.lock().unwrap().scans;
            assert!(scans > 100, "the scanner must run all the time, but scanned {scans} times");
        }

        /// Adds an import of the file with [`CONTENT`].
        fn add_import(&self, status: ImportStatus) {
            let import = new_import(NewImportJob {
                file_path: self.file().to_string_lossy().into_owned(),
                file_hash: bb_utils::hash::hash_bytes(CONTENT),
                file_format: FileFormat::Epub,
                detected_at: chrono::Utc::now(),
            });
            self.state.lock().unwrap().imports.push(ImportJob { status, ..import });
        }

        /// Adds an import of the file with [`CONTENT`], then tells the handler
        /// that its job failed for good.
        async fn fail_for_good(&self, status: ImportStatus, error: &str) {
            self.add_import(status);
            let handler = ProcessImportHandler::new(self.core.clone());

            handler.on_failed(ProcessImportPayload { import_job_id: 1 }, error).await.unwrap();
        }

        /// The status and error text of the only import.
        fn import(&self) -> (ImportStatus, Option<String>) {
            let state = self.state.lock().unwrap();
            assert_eq!(state.imports.len(), 1);
            (state.imports[0].status.clone(), state.imports[0].error_message.clone())
        }

        fn assert_only_message(&self, expected: &str) {
            let expected = ("import.process".to_owned(), MessageSeverity::Error, expected.to_owned());
            assert_eq!(self.state.lock().unwrap().messages, [expected]);
        }

        /// The status and the number of attempts of the only job.
        fn job(&self) -> (JobStatus, i16) {
            let state = self.state.lock().unwrap();
            assert_eq!(state.jobs.len(), 1);
            (state.jobs[0].job.status.clone(), state.jobs[0].job.attempt)
        }
    }

    fn new_import(new: NewImportJob) -> ImportJob {
        let now = chrono::Utc::now();
        ImportJob {
            id: 1,
            version: 0,
            token: ImportJobToken::new(1),
            file_path: new.file_path,
            file_hash: new.file_hash,
            file_format: new.file_format,
            detected_at: new.detected_at,
            status: ImportStatus::Pending,
            candidate_book_id: None,
            metadata_source: None,
            error_message: None,
            reviewed_by: None,
            reviewed_at: None,
            created_at: now,
            updated_at: now,
        }
    }

    fn import_repository(state: &SharedState) -> MockImportJobRepository {
        let mut imports = MockImportJobRepository::new();
        imports.expect_reset_in_progress_to_pending().returning(|_| Box::pin(std::future::ready(Ok(0))));
        imports.expect_list_by_status().returning(|_, _, _, _| Box::pin(std::future::ready(Ok(vec![]))));

        let shared = state.clone();
        imports.expect_add_job().returning(move |_, new| {
            let mut state = shared.lock().unwrap();
            let id = state.imports.len() as u64 + 1;
            let import = ImportJob {
                id,
                token: ImportJobToken::new(id),
                ..new_import(new)
            };
            state.imports.push(import.clone());
            Box::pin(std::future::ready(Ok(import)))
        });

        let shared = state.clone();
        imports.expect_find_by_id().returning(move |_, id| {
            let found = shared.lock().unwrap().imports.iter().find(|i| i.id == id).cloned();
            Box::pin(std::future::ready(Ok(found)))
        });

        let shared = state.clone();
        imports.expect_find_active_by_hash().returning(move |_, hash| {
            let active = [
                ImportStatus::Pending,
                ImportStatus::Extracting,
                ImportStatus::Identifying,
                ImportStatus::NeedsReview,
            ];
            let state = shared.lock().unwrap();
            let found = state.imports.iter().find(|i| i.file_hash == hash && active.contains(&i.status)).cloned();
            Box::pin(std::future::ready(Ok(found)))
        });

        let shared = state.clone();
        imports.expect_update_job().returning(move |_, mut import| {
            let mut state = shared.lock().unwrap();
            let result = if state.failing_status.as_ref() == Some(&import.status) {
                Err(RepositoryError::Database("disk full".into()).into())
            } else {
                let stored = state.imports.iter_mut().find(|i| i.id == import.id).expect("the import exists");
                if stored.version == import.version {
                    import.version += 1;
                    stored.clone_from(&import);
                    Ok(import)
                } else {
                    Err(RepositoryError::Conflict.into())
                }
            };
            Box::pin(std::future::ready(result))
        });
        imports
    }

    fn job_repository(state: &SharedState) -> MockJobRepository {
        let mut jobs = MockJobRepository::new();
        jobs.expect_reset_running_to_pending().returning(|_| Box::pin(std::future::ready(Ok(0))));

        let shared = state.clone();
        jobs.expect_enqueue_raw().returning(move |_, job_type, payload, priority| {
            let mut state = shared.lock().unwrap();
            let now = chrono::Utc::now();
            let job = Job {
                id: state.jobs.len() as i64 + 1,
                job_type: job_type.to_owned(),
                payload,
                status: JobStatus::Pending,
                priority,
                attempt: 0,
                max_attempts: 3,
                version: 1,
                scheduled_at: now,
                started_at: None,
                completed_at: None,
                error_message: None,
                created_at: now,
                updated_at: now,
            };
            state.jobs.push(QueuedJob {
                job: job.clone(),
                due: Instant::now(),
            });
            Box::pin(std::future::ready(Ok(job)))
        });

        let shared = state.clone();
        jobs.expect_claim_next().returning(move |_| {
            let mut state = shared.lock().unwrap();
            let next = state.jobs.iter_mut().find(|q| q.job.status == JobStatus::Pending && q.due <= Instant::now());
            let claimed = next.map(|queued| {
                queued.job.status = JobStatus::Running;
                queued.job.attempt += 1;
                queued.job.clone()
            });
            Box::pin(std::future::ready(Ok(claimed)))
        });

        let shared = state.clone();
        jobs.expect_complete().returning(move |_, job| {
            let mut state = shared.lock().unwrap();
            let queued = state.jobs.iter_mut().find(|q| q.job.id == job.id).expect("the job exists");
            queued.job.status = JobStatus::Completed;
            Box::pin(std::future::ready(Ok(Some(queued.job.clone()))))
        });

        let shared = state.clone();
        jobs.expect_fail().returning(move |_, job, _| {
            let mut state = shared.lock().unwrap();
            let queued = state.jobs.iter_mut().find(|q| q.job.id == job.id).expect("the job exists");
            if job.attempt < job.max_attempts {
                queued.job.status = JobStatus::Pending;
                queued.due = Instant::now() + Duration::from_secs(30 << job.attempt);
            } else {
                queued.job.status = JobStatus::Failed;
            }
            Box::pin(std::future::ready(Ok(Some(queued.job.clone()))))
        });
        jobs
    }

    fn book_repository() -> MockBookRepository {
        let mut books = MockBookRepository::new();
        books.expect_find_file_by_hash().returning(|_, _| Box::pin(std::future::ready(Ok(None))));
        books
            .expect_add_book()
            .returning(|_, new| Box::pin(std::future::ready(Ok(Book::fake(1, new.title, BookStatus::Incoming)))));
        books
            .expect_add_book_file()
            .returning(|_, _, _, _, _, _, _| Box::pin(std::future::ready(Ok(BookFile::fake(1, "epub")))));
        books
    }

    fn file_store(state: &SharedState, trash: PathBuf) -> MockFileStoreService {
        let mut store = MockFileStoreService::new();
        let shared = state.clone();
        store.expect_list_files().returning(move |dir| {
            shared.lock().unwrap().scans += 1;
            let files = std::fs::read_dir(dir).unwrap().map(|entry| entry.unwrap().path()).collect();
            Box::pin(std::future::ready(Ok(files)))
        });
        store.expect_source_file_exists().returning(|path| Box::pin(std::future::ready(path.exists())));
        let shared = state.clone();
        store.expect_store_original_file().returning(move |hash, name, source| {
            let original = (hash.to_owned(), std::fs::read(source).unwrap());
            shared.lock().unwrap().originals.push(original);
            Box::pin(std::future::ready(Ok(format!("Originals/{name}"))))
        });
        store.expect_store_book_file().returning(|_, _, _, source| {
            std::fs::remove_file(source).unwrap();
            Box::pin(std::future::ready(Ok("book.epub".to_owned())))
        });
        store.expect_metadata_path().returning(|_| PathBuf::from("metadata.opf"));

        let shared = state.clone();
        store.expect_copy_to_bookdrop_trash().returning(move |source: &Path| {
            let mut state = shared.lock().unwrap();
            state.status_at_trash_copy = state.imports.first().map(|i| i.status.clone());
            let result = if state.trash_is_read_only {
                Err(Error::StorageUnavailable("trash is read-only".into()))
            } else {
                std::fs::copy(source, trash.join(source.file_name().unwrap())).unwrap();
                Ok(())
            };
            Box::pin(std::future::ready(result))
        });
        store
    }

    fn format_service(state: &SharedState) -> MockFormatService {
        let mut formats = MockFormatService::new();
        formats.expect_detect_format().returning(|_| Some(FileFormat::Epub));
        formats.expect_write_sidecar().returning(|_, _| Box::pin(std::future::ready(Ok(()))));
        let shared = state.clone();
        formats.expect_extract_metadata().returning(move |_| {
            let mut state = shared.lock().unwrap();
            state.extractions += 1;
            let result = if state.extractions <= state.failing_extractions {
                Err(Error::Validation("not a zip file".into()))
            } else {
                Ok((FileFormat::Epub, ExtractedMetadata::default()))
            };
            Box::pin(std::future::ready(result))
        });
        formats
    }

    // ─── Imports with the scanner and the worker running ─────────────────────

    #[tokio::test(start_paused = true)]
    async fn a_damaged_file_is_imported_once_tried_three_times_reported_and_trashed() {
        let server = TestServer::new(State {
            failing_extractions: usize::MAX,
            ..State::default()
        });
        server.write_file(CONTENT);

        server.run().await;

        assert_eq!(server.import(), (ImportStatus::Error, Some("Validation error: not a zip file".to_owned())));
        assert_eq!(server.job(), (JobStatus::Failed, 3));
        assert_eq!(server.state.lock().unwrap().extractions, 3);
        server.assert_only_message(r#""dune.epub" could not be imported: Validation error: not a zip file. Moved to Trash."#);
        assert!(!server.file().exists());
        assert_eq!(std::fs::read(server.trashed_file()).unwrap(), CONTENT);
        // If it were `Error` already, a scan could queue the file again.
        assert_eq!(server.state.lock().unwrap().status_at_trash_copy, Some(ImportStatus::Pending));
    }

    #[tokio::test(start_paused = true)]
    async fn an_import_that_always_fails_before_extracting_is_reported_and_trashed() {
        let server = TestServer::new(State {
            failing_status: Some(ImportStatus::Extracting),
            ..State::default()
        });
        server.write_file(CONTENT);

        server.run().await;

        assert_eq!(server.import(), (ImportStatus::Error, Some("Database error: disk full".to_owned())));
        assert_eq!(server.job(), (JobStatus::Failed, 3));
        assert_eq!(server.state.lock().unwrap().extractions, 0);
        server.assert_only_message(r#""dune.epub" could not be imported: Database error: disk full. Moved to Trash."#);
        assert!(!server.file().exists());
        assert!(server.trashed_file().exists());
    }

    #[tokio::test(start_paused = true)]
    async fn an_import_whose_error_goes_away_can_be_reviewed() {
        let server = TestServer::new(State {
            failing_extractions: 1,
            ..State::default()
        });
        server.write_file(CONTENT);

        server.run().await;

        assert_eq!(server.import(), (ImportStatus::NeedsReview, None), "the error text must be cleared");
        assert_eq!(server.job(), (JobStatus::Completed, 2));
        assert_eq!(server.state.lock().unwrap().messages, []);
        assert!(!server.trashed_file().exists());
    }

    /// The new content must not be imported under the hash of the old one.
    #[tokio::test(start_paused = true)]
    async fn a_file_replaced_before_a_retry_gets_its_own_import() {
        // The first attempt of each import fails.
        let server = TestServer::new(State {
            failing_extractions: 2,
            ..State::default()
        });
        server.write_file(CONTENT);
        let new_content = b"new content";
        let replace_file = async {
            // The second attempt starts after 60 seconds.
            tokio::time::sleep(Duration::from_secs(30)).await;
            server.write_file(new_content);
        };

        tokio::join!(server.run(), replace_file);

        let state = server.state.lock().unwrap();
        let new_hash = bb_utils::hash::hash_bytes(new_content);
        let imports: Vec<_> = state.imports.iter().map(|i| (i.file_hash.clone(), i.status.clone())).collect();
        let expected = [
            (bb_utils::hash::hash_bytes(CONTENT), ImportStatus::Error),
            (new_hash.clone(), ImportStatus::NeedsReview),
        ];
        assert_eq!(imports, expected);
        let error = state.imports[0].error_message.as_deref().unwrap();
        assert!(error.starts_with("file was replaced after it was queued: "), "{error}");
        assert_eq!(state.originals, [(new_hash, new_content.to_vec())]);
        assert_eq!(state.messages, []);
    }

    /// The file is still in the bookdrop, so it must not be called a duplicate
    /// of the import that waits for its second attempt.
    #[tokio::test(start_paused = true)]
    async fn a_file_renamed_before_a_retry_gets_its_own_import() {
        // Only the first attempt under the old name fails.
        let server = TestServer::new(State {
            failing_extractions: 1,
            ..State::default()
        });
        server.write_file(CONTENT);
        let new_path = server.bookdrop.path().join("renamed.epub");
        let rename_file = async {
            // The second attempt starts after 60 seconds.
            tokio::time::sleep(Duration::from_secs(30)).await;
            std::fs::rename(server.file(), &new_path).unwrap();
        };

        tokio::join!(server.run(), rename_file);

        let state = server.state.lock().unwrap();
        let imports: Vec<_> = state.imports.iter().map(|i| (PathBuf::from(&i.file_path), i.status.clone())).collect();
        let expected = [(server.file(), ImportStatus::Error), (new_path, ImportStatus::NeedsReview)];
        assert_eq!(imports, expected);
        assert_eq!(state.messages, []);
        assert_eq!(server.trashed_names(), [""; 0]);
    }

    /// Startup recovery and the health check can both queue the same import.
    #[tokio::test(start_paused = true)]
    async fn a_damaged_import_with_two_jobs_is_reported_and_trashed_once() {
        let server = TestServer::new(State {
            failing_extractions: usize::MAX,
            ..State::default()
        });
        server.write_file(CONTENT);
        server.add_import(ImportStatus::Pending);
        for _ in 0..2 {
            server.core.job_service.enqueue(&ProcessImportPayload { import_job_id: 1 }).await.unwrap();
        }

        server.run().await;

        assert_eq!(server.import(), (ImportStatus::Error, Some("Validation error: not a zip file".to_owned())));
        let jobs: Vec<_> = server
            .state
            .lock()
            .unwrap()
            .jobs
            .iter()
            .map(|q| (q.job.status.clone(), q.job.attempt))
            .collect();
        let expected = [(JobStatus::Failed, 3), (JobStatus::Completed, 3)];
        assert_eq!(jobs, expected, "the second job must be claimed a third time, and skip the failed import");
        server.assert_only_message(r#""dune.epub" could not be imported: Validation error: not a zip file. Moved to Trash."#);
        assert!(!server.file().exists());
        assert_eq!(server.trashed_names(), [FILE_NAME]);
    }

    // ─── on_failed ───────────────────────────────────────────────────────────

    const UNFINISHED: [ImportStatus; 3] = [ImportStatus::Pending, ImportStatus::Extracting, ImportStatus::Identifying];

    const NOT_MOVED: &str =
        r#""dune.epub" could not be imported: simulated. It could not be moved to Trash, so it is still in the bookdrop and will be tried again later."#;

    #[tokio::test]
    async fn an_unfinished_import_fails_and_its_file_is_trashed() {
        for status in UNFINISHED {
            let server = TestServer::new(State::default());
            server.write_file(CONTENT);

            server.fail_for_good(status, "simulated").await;

            assert_eq!(server.import(), (ImportStatus::Error, Some("simulated".to_owned())));
            server.assert_only_message(r#""dune.epub" could not be imported: simulated. Moved to Trash."#);
            assert!(!server.file().exists());
            assert!(server.trashed_file().exists());
        }
    }

    #[tokio::test]
    async fn a_finished_import_is_left_alone() {
        for status in [ImportStatus::NeedsReview, ImportStatus::Approved, ImportStatus::Rejected, ImportStatus::Error] {
            let server = TestServer::new(State::default());
            server.write_file(CONTENT);

            server.fail_for_good(status.clone(), "simulated").await;

            assert_eq!(server.import(), (status, None));
            assert_eq!(server.state.lock().unwrap().messages, []);
            assert!(server.file().exists());
        }
    }

    #[tokio::test]
    async fn an_import_that_was_deleted_is_ignored() {
        let server = TestServer::new(State::default());
        let handler = ProcessImportHandler::new(server.core.clone());

        handler.on_failed(ProcessImportPayload { import_job_id: 1 }, "simulated").await.unwrap();

        assert_eq!(server.state.lock().unwrap().messages, []);
    }

    #[tokio::test]
    async fn an_import_is_pending_if_its_file_cannot_be_trashed() {
        for status in UNFINISHED {
            let server = TestServer::new(State {
                trash_is_read_only: true,
                ..State::default()
            });
            server.write_file(CONTENT);

            server.fail_for_good(status, "simulated").await;

            assert_eq!(server.import(), (ImportStatus::Pending, Some("simulated".to_owned())));
            server.assert_only_message(NOT_MOVED);
            assert!(server.file().exists());
        }
    }

    #[tokio::test]
    async fn a_file_whose_hash_cannot_be_read_counts_as_not_moved() {
        let server = TestServer::new(State::default());
        // A directory can be opened but not read, whoever runs the test.
        std::fs::create_dir(server.file()).unwrap();

        server.fail_for_good(ImportStatus::Pending, "simulated").await;

        assert_eq!(server.import(), (ImportStatus::Pending, Some("simulated".to_owned())));
        server.assert_only_message(NOT_MOVED);
    }

    #[tokio::test]
    async fn a_replaced_file_stays_in_the_bookdrop() {
        let server = TestServer::new(State::default());
        server.write_file(b"other content");

        server.fail_for_good(ImportStatus::Pending, "simulated").await;

        assert_eq!(server.import(), (ImportStatus::Error, Some("simulated".to_owned())));
        server.assert_only_message(r#""dune.epub" could not be imported: simulated."#);
        assert!(server.file().exists());
        assert!(!server.trashed_file().exists());
    }

    #[tokio::test]
    async fn a_missing_file_is_not_reported_as_trashed() {
        let server = TestServer::new(State::default());

        server.fail_for_good(ImportStatus::Pending, "simulated").await;

        assert_eq!(server.import(), (ImportStatus::Error, Some("simulated".to_owned())));
        server.assert_only_message(r#""dune.epub" could not be imported: simulated."#);
    }

    #[tokio::test]
    async fn a_trashed_file_is_reported_even_if_the_import_cannot_be_changed() {
        let server = TestServer::new(State {
            failing_status: Some(ImportStatus::Error),
            ..State::default()
        });
        server.write_file(CONTENT);

        server.fail_for_good(ImportStatus::Pending, "simulated").await;

        assert_eq!(server.import(), (ImportStatus::Pending, None));
        server.assert_only_message(r#""dune.epub" could not be imported: simulated. Moved to Trash."#);
        assert!(server.trashed_file().exists());
    }

    #[tokio::test]
    async fn a_long_error_is_cut_in_the_message_only() {
        let server = TestServer::new(State::default());
        let error = "ö".repeat(501);

        server.fail_for_good(ImportStatus::Pending, &error).await;

        assert_eq!(server.import().1, Some(error));
        let cut = r"\u{f6}".repeat(500);
        server.assert_only_message(&format!(r#""dune.epub" could not be imported: {cut}."#));
    }
}
