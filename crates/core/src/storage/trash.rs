use std::{io::ErrorKind, path::Path};

use bb_utils::hash::{HashError, hash_file};

use crate::{Error, storage::FileStoreService};

/// What [`trash_imported_file`] did with a file.
#[derive(Clone, Copy)]
pub(crate) enum ImportedFile {
    Trashed,
    /// It was replaced or removed since the import was queued, so there was
    /// nothing to move.
    Gone,
    /// It should be in the trash, but is still in the bookdrop.
    NotMoved,
}

/// Moves a bookdrop file to `Trash/Bookdrop/`: copies it there, then deletes
/// the original.
///
/// # Errors
///
/// Returns an error if the file is still at `path`: either the copy failed, and
/// the original was not touched, or the original could not be deleted.
pub(crate) async fn move_to_bookdrop_trash(file_store: &dyn FileStoreService, path: &Path) -> Result<(), Error> {
    file_store.copy_to_bookdrop_trash(path).await?;
    tokio::fs::remove_file(path)
        .await
        .map_err(|e| Error::Infrastructure(format!("failed to remove bookdrop file after trash copy: {e}")))
}

/// Moves the bookdrop file of an import to the trash, unless another file has
/// taken its place. A file that takes its place between hashing and deleting is
/// trashed or deleted too; this short window is accepted.
pub(crate) async fn trash_imported_file(file_store: &dyn FileStoreService, path: &Path, expected_hash: &str) -> ImportedFile {
    match hash_file(path).await {
        Ok(hash) if hash == expected_hash => {}
        Ok(_) => return ImportedFile::Gone,
        Err(HashError::Io(e)) if e.kind() == ErrorKind::NotFound => return ImportedFile::Gone,
        Err(e) => {
            tracing::warn!(path = %path.display(), error = %e, "cannot read the bookdrop file of an import");
            return ImportedFile::NotMoved;
        }
    }
    match move_to_bookdrop_trash(file_store, path).await {
        Ok(()) => ImportedFile::Trashed,
        Err(e) => {
            tracing::warn!(path = %path.display(), error = %e, "failed to move the bookdrop file of an import to trash");
            ImportedFile::NotMoved
        }
    }
}

#[cfg(test)]
mod tests {
    use tempfile::tempdir;

    use super::move_to_bookdrop_trash;
    use crate::{Error, storage::MockFileStoreService};

    fn store_with_working_copy() -> MockFileStoreService {
        let mut store = MockFileStoreService::new();
        store.expect_copy_to_bookdrop_trash().once().returning(|_| Box::pin(async { Ok(()) }));
        store
    }

    #[tokio::test]
    async fn removes_the_original_after_the_copy() {
        let dir = tempdir().expect("tempdir");
        let file_path = dir.path().join("dune.epub");
        tokio::fs::write(&file_path, b"content").await.expect("write file");

        move_to_bookdrop_trash(&store_with_working_copy(), &file_path).await.expect("move");

        assert!(!file_path.exists());
    }

    #[tokio::test]
    async fn keeps_the_original_when_the_copy_fails() {
        let dir = tempdir().expect("tempdir");
        let file_path = dir.path().join("dune.epub");
        tokio::fs::write(&file_path, b"content").await.expect("write file");
        let mut store = MockFileStoreService::new();
        store
            .expect_copy_to_bookdrop_trash()
            .once()
            .returning(|_| Box::pin(async { Err(Error::StorageUnavailable("trash is read-only".into())) }));

        let result = move_to_bookdrop_trash(&store, &file_path).await;

        assert!(matches!(result, Err(Error::StorageUnavailable(_))), "unexpected result: {result:?}");
        assert!(file_path.exists());
    }

    #[tokio::test]
    async fn fails_when_the_original_cannot_be_removed() {
        let dir = tempdir().expect("tempdir");
        // `remove_file` refuses a directory, whoever runs the test.
        let path = dir.path().join("dune.epub");
        tokio::fs::create_dir(&path).await.expect("create dir");

        let result = move_to_bookdrop_trash(&store_with_working_copy(), &path).await;

        assert!(matches!(result, Err(Error::Infrastructure(_))), "unexpected result: {result:?}");
    }
}
