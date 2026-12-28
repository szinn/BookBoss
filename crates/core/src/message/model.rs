use bb_utils::string::storable_error;
use chrono::{DateTime, Utc};

pub type SystemMessageId = u64;

#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub enum MessageSeverity {
    Info,
    Warning,
    Error,
}

#[derive(Debug, Clone)]
pub struct NewSystemMessage {
    pub source_task: String,
    pub severity: MessageSeverity,
    pub message: String,
}

#[derive(Debug, Clone)]
pub struct SystemMessage {
    pub id: SystemMessageId,
    pub source_task: String,
    pub severity: MessageSeverity,
    pub message: String,
    pub created_at: DateTime<Utc>,
}

/// Shortens an error text for a system message to its first 500 characters,
/// and makes it storable in every database, see [`storable_error`].
pub(crate) fn short_error(error: &str) -> String {
    storable_error(&error.chars().take(500).collect::<String>())
}

#[cfg(test)]
mod tests {
    use super::short_error;

    #[test]
    fn short_error_keeps_a_short_text() {
        let longest = "x".repeat(500);
        for text in ["", "Validation error: \"a\"", &longest] {
            assert_eq!(short_error(text), text);
        }
    }

    #[test]
    fn short_error_cuts_by_characters_and_then_escapes() {
        let text = "日".repeat(501);
        assert_eq!(short_error(&text), r"\u{65e5}".repeat(500));
    }
}
