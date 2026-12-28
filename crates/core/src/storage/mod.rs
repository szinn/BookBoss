pub mod model;
pub mod store;
mod trash;

pub use model::{BookSidecar, SidecarAuthor, SidecarFile, SidecarIdentifier, SidecarSeries};
pub use store::FileStoreService;
#[cfg(any(test, feature = "test-support"))]
pub use store::MockFileStoreService;
pub(crate) use trash::{ImportedFile, move_to_bookdrop_trash, trash_imported_file};
