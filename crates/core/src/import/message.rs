use std::path::Path;

use crate::message::{MessageSeverity, NewSystemMessage};

/// Builds a system message about the import of the file at `path`: the file's
/// name in quotes, followed by `text`.
pub(crate) fn import_message(path: &Path, severity: MessageSeverity, text: &str) -> NewSystemMessage {
    let file_name = path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
    NewSystemMessage {
        source_task: "import.process".into(),
        severity,
        message: format!(r#""{file_name}" {text}"#),
    }
}
