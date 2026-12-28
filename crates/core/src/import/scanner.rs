use std::{
    path::{Path, PathBuf},
    sync::Arc,
    time::Duration,
};

use chrono::Utc;
use tokio::sync::mpsc;
use tokio_graceful_shutdown::{IntoSubsystem, SubsystemBuilder, SubsystemHandle};

use crate::{
    Error,
    format::FormatService,
    import::{
        ImportJobService,
        service::{FileQueueStatus, ImportJobServiceImpl},
    },
    message::{MessageSeverity, NewSystemMessage, SystemMessageService},
    repository::RepositoryService,
    storage::{FileStoreService, move_to_bookdrop_trash},
};

// ── Channel types
// ─────────────────────────────────────────────────────────────

enum ScanCommand {
    ScanOnce,
}

/// Cloneable handle for triggering an on-demand bookdrop scan.
///
/// `trigger()` is non-blocking: if a scan is already queued (channel full),
/// the call is silently dropped — no pile-up of redundant scans.
#[derive(Clone)]
pub(super) struct ScanTrigger {
    tx: mpsc::Sender<ScanCommand>,
}

impl ScanTrigger {
    pub(super) fn trigger(&self) {
        let _ = self.tx.try_send(ScanCommand::ScanOnce);
    }
}

fn create_scan_channel() -> (ScanTrigger, mpsc::Receiver<ScanCommand>) {
    let (tx, rx) = mpsc::channel(1);
    (ScanTrigger { tx }, rx)
}

// ── Helpers ──────────────────────────────────────────────────────────────────

/// Returns the uppercased extension string if `path` has a file extension that
/// belongs to a known e-book format that BookBoss does not currently support
/// for import (MOBI, AZW3, PDF, CBZ). Returns `None` for truly unrecognised
/// extensions so the scanner can distinguish "wrong format" from "not an
/// e-book".
fn unsupported_ebook_extension(path: &std::path::Path) -> Option<&str> {
    match path.extension()?.to_str()? {
        ext @ ("mobi" | "azw3" | "pdf" | "cbz") => Some(ext),
        _ => None,
    }
}

// ── ScanWorker ───────────────────────────────────────────────────────────────

/// Executes bookdrop scans when commanded via the channel.
struct ScanWorker {
    bookdrop_path: PathBuf,
    scan_rx: mpsc::Receiver<ScanCommand>,
    import_job_service: Arc<dyn ImportJobService>,
    file_store: Arc<dyn FileStoreService>,
    format_service: Arc<dyn FormatService>,
    system_message_service: Arc<dyn SystemMessageService>,
}

impl ScanWorker {
    async fn scan_once(&self) {
        let files = match self.file_store.list_files(&self.bookdrop_path).await {
            Ok(f) => f,
            Err(e) => {
                tracing::warn!(path = %self.bookdrop_path.display(), error = %e, "cannot read bookdrop directory");
                return;
            }
        };

        for path in files {
            let Some(file_format) = self.format_service.detect_format(&path) else {
                if let Some(ext) = unsupported_ebook_extension(&path) {
                    let file_name = path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
                    let message = format!(
                        r#""{file_name}" is a {ext} file. Only EPUB files can be imported. Removed from bookdrop."#,
                        ext = ext.to_uppercase()
                    );
                    if let Err(e) = move_to_bookdrop_trash(self.file_store.as_ref(), &path).await {
                        tracing::warn!(path = %path.display(), error = %e, "failed to move unsupported file to trash");
                        continue;
                    }
                    tracing::info!(%message, "unsupported format removed from bookdrop");
                    if let Err(e) = self
                        .system_message_service
                        .add_message(NewSystemMessage {
                            source_task: "bookdrop.scanner".into(),
                            severity: MessageSeverity::Warning,
                            message,
                        })
                        .await
                    {
                        tracing::warn!(error = %e, "failed to post unsupported-format system message");
                    }
                } else {
                    tracing::debug!(path = %path.display(), "skipping unrecognised file extension");
                }
                continue;
            };

            if let Err(e) = self.process_file(&path, file_format).await {
                tracing::warn!(path = %path.display(), error = %e, "failed to process file — skipping");
            }
        }
    }

    async fn process_file(&self, path: &Path, file_format: crate::book::FileFormat) -> Result<(), Error> {
        // An import stores its path as text. A path changed to fit would point
        // to no file, so the import would fail and every scan would queue the
        // file again.
        let Some(file_path) = path.to_str() else {
            tracing::warn!(path = %path.display(), "file name is not valid UTF-8 — skipping");
            return Ok(());
        };

        let hash = bb_utils::hash::hash_file(path)
            .await
            .map_err(|e| Error::Infrastructure(format!("file hashing failed: {e}")))?;

        let file_name = path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
        let detected_at = Utc::now();

        let status = self
            .import_job_service
            .queue_file_if_new(file_path.to_owned(), hash, file_format, detected_at)
            .await?;

        match status {
            FileQueueStatus::DuplicateLibraryFile { title, author } => {
                let message = format!(r#""{file_name}" is already in your library – {author} / {title}. Moved to Trash."#);
                move_to_bookdrop_trash(self.file_store.as_ref(), path).await?;
                tracing::info!(%message, "duplicate bookdrop file trashed");
                if let Err(e) = self
                    .system_message_service
                    .add_message(NewSystemMessage {
                        source_task: "bookdrop.scanner".into(),
                        severity: MessageSeverity::Info,
                        message,
                    })
                    .await
                {
                    tracing::warn!(error = %e, "failed to post duplicate-library system message");
                }
            }
            FileQueueStatus::ActivelyProcessing => {
                // An import of the same content isn't decided yet, and this can
                // be its file, even under a new name. Leave it in place: the
                // import may still need it, and a later scan decides about a
                // renamed file or a second copy.
                tracing::debug!(path = %path.display(), "an import of the same content is not decided yet — skipping");
            }
            FileQueueStatus::DuplicateIncomingQueue => {
                let message = format!(r#""{file_name}" is already in the Incoming Review list. Moved to Trash."#);
                move_to_bookdrop_trash(self.file_store.as_ref(), path).await?;
                tracing::info!(%message, "duplicate bookdrop file trashed");
                if let Err(e) = self
                    .system_message_service
                    .add_message(NewSystemMessage {
                        source_task: "bookdrop.scanner".into(),
                        severity: MessageSeverity::Info,
                        message,
                    })
                    .await
                {
                    tracing::warn!(error = %e, "failed to post duplicate-queue system message");
                }
            }
            FileQueueStatus::Queued => {}
        }

        Ok(())
    }
}

impl IntoSubsystem<Error> for ScanWorker {
    async fn run(mut self, subsys: &mut SubsystemHandle) -> Result<(), Error> {
        tracing::info!(directory = %self.bookdrop_path.display(), "scan worker started");

        loop {
            tokio::select! {
                () = subsys.on_shutdown_requested() => {
                    tracing::info!("ScanWorker shutting down...");
                    break;
                }
                cmd = self.scan_rx.recv() => {
                    match cmd {
                        Some(ScanCommand::ScanOnce) => self.scan_once().await,
                        None => {
                            tracing::warn!("ScanWorker channel closed — shutting down");
                            break;
                        }
                    }
                }
            }
        }

        Ok(())
    }
}

// ── BookdropScanner ──────────────────────────────────────────────────────────

/// Fires a `ScanOnce` command on a fixed timer interval.
///
/// Decoupled from scan execution: the actual scan is performed by `ScanWorker`.
struct BookdropScanner {
    poll_interval: Duration,
    scan_trigger: ScanTrigger,
}

impl IntoSubsystem<Error> for BookdropScanner {
    async fn run(self, subsys: &mut SubsystemHandle) -> Result<(), Error> {
        tracing::info!("bookdrop scanner timer started");

        let mut counter: u32 = 0;

        loop {
            tokio::select! {
                () = subsys.on_shutdown_requested() => {
                    tracing::info!("BookdropScanner shutting down...");
                    break;
                }
                () = async {} => {
                    if counter == 0 {
                        self.scan_trigger.trigger();
                    }
                    counter += 1;
                    #[expect(clippy::cast_possible_truncation, reason = "poll interval in seconds fits in u32; no sane interval exceeds ~136 years")]
                    let poll_secs = self.poll_interval.as_secs() as u32;
                    if counter >= poll_secs {
                        counter = 0;
                    }
                    tokio::time::sleep(Duration::from_secs(1)).await;
                }
            }
        }

        Ok(())
    }
}

// ── BookdropScanSubsystem ────────────────────────────────────────────────────

/// Owns the bookdrop scan wiring: startup recovery, the scan worker, and the
/// periodic trigger timer.
pub(crate) struct BookdropScanSubsystem {
    import_job_service: Arc<dyn ImportJobService>,
    scan_worker: ScanWorker,
    scanner: BookdropScanner,
}

impl IntoSubsystem<Error> for BookdropScanSubsystem {
    async fn run(self, subsys: &mut SubsystemHandle) -> Result<(), Error> {
        self.import_job_service.recover_on_startup().await?;

        subsys.start(SubsystemBuilder::new("ScanWorker", self.scan_worker.into_subsystem()));
        subsys.start(SubsystemBuilder::new("BookdropScanner", self.scanner.into_subsystem()));

        tracing::info!("BookdropScanSubsystem started");

        subsys.on_shutdown_requested().await;
        tracing::info!("BookdropScanSubsystem shutting down...");

        Ok(())
    }
}

/// Creates an [`ImportJobService`] and its paired [`BookdropScanSubsystem`].
///
/// The scan channel and trigger wiring are internal implementation details —
/// callers never see `ScanTrigger` or `ScanReceiver`.
#[must_use]
pub(crate) fn create_bookdrop_scan_subsystem(
    repository_service: Arc<RepositoryService>,
    file_store: Arc<dyn FileStoreService>,
    format_service: Arc<dyn FormatService>,
    system_message_service: Arc<dyn SystemMessageService>,
    bookdrop_path: PathBuf,
    scan_interval: Duration,
) -> (Arc<dyn ImportJobService>, BookdropScanSubsystem) {
    let (trigger, scan_rx) = create_scan_channel();
    let import_job_service: Arc<dyn ImportJobService> = Arc::new(ImportJobServiceImpl::new(
        repository_service,
        Some(trigger.clone()),
        Some(bookdrop_path.clone()),
    ));
    let scan_worker = ScanWorker {
        bookdrop_path,
        scan_rx,
        import_job_service: import_job_service.clone(),
        file_store,
        format_service,
        system_message_service,
    };
    let scanner = BookdropScanner {
        poll_interval: scan_interval,
        scan_trigger: trigger,
    };
    let subsystem = BookdropScanSubsystem {
        import_job_service: import_job_service.clone(),
        scan_worker,
        scanner,
    };
    (import_job_service, subsystem)
}

#[cfg(test)]
mod tests {
    use std::{
        path::PathBuf,
        sync::{Arc, Mutex},
    };

    use tempfile::tempdir;
    use tokio::sync::mpsc;

    use super::{ScanCommand, ScanWorker};
    use crate::{
        Error,
        book::FileFormat,
        format::MockFormatService,
        import::service::{FileQueueStatus, MockImportJobService},
        message::{MessageSeverity, service::MockSystemMessageService},
        storage::MockFileStoreService,
    };

    fn make_worker(import_svc: MockImportJobService, file_store: MockFileStoreService, msg_svc: MockSystemMessageService) -> ScanWorker {
        let (_tx, scan_rx) = mpsc::channel::<ScanCommand>(1);
        ScanWorker {
            bookdrop_path: std::path::PathBuf::from("/tmp"),
            scan_rx,
            import_job_service: Arc::new(import_svc),
            file_store: Arc::new(file_store),
            format_service: Arc::new(MockFormatService::new()),
            system_message_service: Arc::new(msg_svc),
        }
    }

    /// Returns a `MockFileStoreService` that expects exactly one
    /// `copy_to_bookdrop_trash` call and returns `Ok(())`.
    fn expect_one_bookdrop_trash_copy() -> MockFileStoreService {
        let mut store = MockFileStoreService::new();
        store.expect_copy_to_bookdrop_trash().once().returning(|_| Box::pin(async { Ok(()) }));
        store
    }

    fn ok_system_message(id: u64, source_task: String, severity: MessageSeverity, message: String) -> crate::message::SystemMessage {
        crate::message::SystemMessage {
            id,
            source_task,
            severity,
            message,
            created_at: chrono::Utc::now(),
        }
    }

    #[tokio::test]
    async fn test_process_file_duplicate_library_file_moves_to_trash() {
        let dir = tempdir().expect("tempdir");
        let file_path = dir.path().join("dune.epub");
        tokio::fs::write(&file_path, b"fake epub content").await.expect("write file");

        let mut import_svc = MockImportJobService::new();
        import_svc.expect_queue_file_if_new().returning(|_, _, _, _| {
            Box::pin(async {
                Ok(FileQueueStatus::DuplicateLibraryFile {
                    title: "Dune".into(),
                    author: "Frank Herbert".into(),
                })
            })
        });

        let mut msg_svc = MockSystemMessageService::new();
        msg_svc
            .expect_add_message()
            .withf(|msg| {
                msg.severity == MessageSeverity::Info
                    && msg.message.contains("dune.epub")
                    && msg.message.contains("Frank Herbert")
                    && msg.message.contains("Dune")
                    && msg.message.contains("Moved to Trash")
            })
            .once()
            .returning(|msg| Box::pin(async move { Ok(ok_system_message(1, msg.source_task, msg.severity, msg.message)) }));

        let worker = make_worker(import_svc, expect_one_bookdrop_trash_copy(), msg_svc);
        worker.process_file(&file_path, FileFormat::Epub).await.expect("process_file");

        assert!(!file_path.exists(), "duplicate file should have been removed from bookdrop");
    }

    #[tokio::test]
    async fn test_process_file_actively_processing_does_not_remove_file() {
        let dir = tempdir().expect("tempdir");
        let file_path = dir.path().join("in-flight.epub");
        tokio::fs::write(&file_path, b"fake epub content").await.expect("write file");

        let mut import_svc = MockImportJobService::new();
        import_svc
            .expect_queue_file_if_new()
            .returning(|_, _, _, _| Box::pin(async { Ok(FileQueueStatus::ActivelyProcessing) }));

        // No copy_to_bookdrop_trash calls expected
        let worker = make_worker(import_svc, MockFileStoreService::new(), MockSystemMessageService::new());
        worker.process_file(&file_path, FileFormat::Epub).await.expect("process_file");

        assert!(file_path.exists(), "in-flight file must not be deleted");
    }

    #[tokio::test]
    async fn test_process_file_duplicate_incoming_queue_moves_to_trash() {
        let dir = tempdir().expect("tempdir");
        let file_path = dir.path().join("already-queued.epub");
        tokio::fs::write(&file_path, b"fake epub content").await.expect("write file");

        let mut import_svc = MockImportJobService::new();
        import_svc
            .expect_queue_file_if_new()
            .returning(|_, _, _, _| Box::pin(async { Ok(FileQueueStatus::DuplicateIncomingQueue) }));

        let mut msg_svc = MockSystemMessageService::new();
        msg_svc
            .expect_add_message()
            .withf(|msg| {
                msg.severity == MessageSeverity::Info
                    && msg.message.contains("already-queued.epub")
                    && msg.message.contains("Incoming Review")
                    && msg.message.contains("Moved to Trash")
            })
            .once()
            .returning(|msg| Box::pin(async move { Ok(ok_system_message(2, msg.source_task, msg.severity, msg.message)) }));

        let worker = make_worker(import_svc, expect_one_bookdrop_trash_copy(), msg_svc);
        worker.process_file(&file_path, FileFormat::Epub).await.expect("process_file");

        assert!(!file_path.exists(), "duplicate file should have been removed from bookdrop");
    }

    // ── file that cannot be moved to trash
    // ────────────────────────────────────

    /// Returns a `MockFileStoreService` whose trash copy always fails.
    fn failing_bookdrop_trash_copy() -> MockFileStoreService {
        let mut store = MockFileStoreService::new();
        store
            .expect_copy_to_bookdrop_trash()
            .once()
            .returning(|_| Box::pin(async { Err(Error::StorageUnavailable("trash is read-only".into())) }));
        store
    }

    async fn assert_untrashable_duplicate_is_kept(status: FileQueueStatus) {
        let dir = tempdir().expect("tempdir");
        let file_path = dir.path().join("dune.epub");
        tokio::fs::write(&file_path, b"fake epub content").await.expect("write file");

        let mut import_svc = MockImportJobService::new();
        import_svc
            .expect_queue_file_if_new()
            .return_once(move |_, _, _, _| Box::pin(async { Ok(status) }));

        // No add_message calls expected
        let worker = make_worker(import_svc, failing_bookdrop_trash_copy(), MockSystemMessageService::new());
        let result = worker.process_file(&file_path, FileFormat::Epub).await;

        assert!(matches!(result, Err(Error::StorageUnavailable(_))), "unexpected result: {result:?}");
        assert!(file_path.exists(), "file must stay in the bookdrop");
    }

    #[tokio::test]
    async fn test_process_file_duplicate_library_file_kept_when_trash_fails() {
        assert_untrashable_duplicate_is_kept(FileQueueStatus::DuplicateLibraryFile {
            title: "Dune".into(),
            author: "Frank Herbert".into(),
        })
        .await;
    }

    #[tokio::test]
    async fn test_process_file_duplicate_incoming_queue_kept_when_trash_fails() {
        assert_untrashable_duplicate_is_kept(FileQueueStatus::DuplicateIncomingQueue).await;
    }

    /// Returns a worker that finds one `.mobi` file, at `file_path`, when it
    /// scans.
    fn make_unsupported_format_worker(file_path: PathBuf, mut file_store: MockFileStoreService, msg_svc: MockSystemMessageService) -> ScanWorker {
        file_store
            .expect_list_files()
            .once()
            .return_once(move |_| Box::pin(async { Ok(vec![file_path]) }));

        let mut format_svc = MockFormatService::new();
        format_svc.expect_detect_format().returning(|_| None);

        let mut worker = make_worker(MockImportJobService::new(), file_store, msg_svc);
        worker.format_service = Arc::new(format_svc);
        worker
    }

    #[tokio::test]
    async fn test_scan_once_unsupported_format_moves_to_trash() {
        let dir = tempdir().expect("tempdir");
        let file_path = dir.path().join("dune.mobi");
        tokio::fs::write(&file_path, b"fake mobi content").await.expect("write file");

        let mut msg_svc = MockSystemMessageService::new();
        msg_svc
            .expect_add_message()
            .withf(|msg| {
                msg.severity == MessageSeverity::Warning
                    && msg.message == r#""dune.mobi" is a MOBI file. Only EPUB files can be imported. Removed from bookdrop."#
            })
            .once()
            .returning(|msg| Box::pin(async move { Ok(ok_system_message(3, msg.source_task, msg.severity, msg.message)) }));

        let worker = make_unsupported_format_worker(file_path.clone(), expect_one_bookdrop_trash_copy(), msg_svc);
        worker.scan_once().await;

        assert!(!file_path.exists(), "unsupported file should have been removed from bookdrop");
    }

    #[tokio::test]
    async fn test_scan_once_unsupported_format_kept_when_trash_fails() {
        let dir = tempdir().expect("tempdir");
        let file_path = dir.path().join("dune.mobi");
        tokio::fs::write(&file_path, b"fake mobi content").await.expect("write file");

        // No add_message calls expected
        let worker = make_unsupported_format_worker(file_path.clone(), failing_bookdrop_trash_copy(), MockSystemMessageService::new());
        worker.scan_once().await;

        assert!(file_path.exists(), "file must stay in the bookdrop");
    }

    // ── file name that is not valid UTF-8
    // ─────────────────────────────────────

    /// The messages of the scanner's warnings.
    #[derive(Clone, Default)]
    struct Warnings(Arc<Mutex<Vec<String>>>);

    impl tracing::field::Visit for Warnings {
        fn record_debug(&mut self, field: &tracing::field::Field, value: &dyn std::fmt::Debug) {
            if field.name() == "message" {
                self.0.lock().unwrap().push(format!("{value:?}"));
            }
        }
    }

    impl tracing::Subscriber for Warnings {
        fn enabled(&self, metadata: &tracing::Metadata<'_>) -> bool {
            metadata.target() == "bb_core::import::scanner" && *metadata.level() == tracing::Level::WARN
        }

        fn event(&self, event: &tracing::Event<'_>) {
            event.record(&mut self.clone());
        }

        fn new_span(&self, _: &tracing::span::Attributes<'_>) -> tracing::span::Id {
            tracing::span::Id::from_u64(1)
        }

        fn record(&self, _: &tracing::span::Id, _: &tracing::span::Record<'_>) {}

        fn record_follows_from(&self, _: &tracing::span::Id, _: &tracing::span::Id) {}

        fn enter(&self, _: &tracing::span::Id) {}

        fn exit(&self, _: &tracing::span::Id) {}
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn test_scan_once_skips_a_file_name_that_is_not_valid_utf8() {
        use std::{ffi::OsStr, os::unix::ffi::OsStrExt};

        let dir = tempdir().expect("tempdir");
        let file_path = dir.path().join(OsStr::from_bytes(b"dune-\xff.epub"));
        // File systems on macOS reject such a name. The file isn't there then,
        // but the scanner must skip the name before it opens the file.
        let created = std::fs::write(&file_path, b"fake epub content").is_ok();
        let mut file_store = MockFileStoreService::new();
        let listed = file_path.clone();
        file_store.expect_list_files().once().return_once(move |_| Box::pin(async { Ok(vec![listed]) }));
        let mut format_svc = MockFormatService::new();
        format_svc.expect_detect_format().returning(|_| Some(FileFormat::Epub));
        // No queue_file_if_new, copy_to_bookdrop_trash or add_message calls
        // expected
        let mut worker = make_worker(MockImportJobService::new(), file_store, MockSystemMessageService::new());
        worker.format_service = Arc::new(format_svc);
        let warnings = Warnings::default();
        let _guard = tracing::subscriber::set_default(warnings.clone());

        worker.scan_once().await;

        assert_eq!(*warnings.0.lock().unwrap(), ["file name is not valid UTF-8 — skipping"]);
        assert_eq!(file_path.exists(), created, "file must stay in the bookdrop");
    }

    // ── unsupported_ebook_extension
    // ───────────────────────────────────────────

    #[test]
    fn unsupported_extension_recognised() {
        use std::path::Path;

        use super::unsupported_ebook_extension;

        assert_eq!(unsupported_ebook_extension(Path::new("book.mobi")), Some("mobi"));
        assert_eq!(unsupported_ebook_extension(Path::new("book.azw3")), Some("azw3"));
        assert_eq!(unsupported_ebook_extension(Path::new("book.pdf")), Some("pdf"));
        assert_eq!(unsupported_ebook_extension(Path::new("book.cbz")), Some("cbz"));
    }

    #[test]
    fn unsupported_extension_returns_none_for_supported_and_unknown() {
        use std::path::Path;

        use super::unsupported_ebook_extension;

        assert_eq!(unsupported_ebook_extension(Path::new("book.epub")), None);
        assert_eq!(unsupported_ebook_extension(Path::new("book.txt")), None);
        assert_eq!(unsupported_ebook_extension(Path::new("no_extension")), None);
    }
}
