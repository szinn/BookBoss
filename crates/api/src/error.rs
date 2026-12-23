//! API-level error types for infrastructure concerns.

use std::time::Duration;

use bb_core::Error as CoreError;

/// Infrastructure errors specific to the API layer.
#[derive(Debug, thiserror::Error)]
pub enum ApiError {
    #[error("Network error: {0}")]
    Network(String),

    #[error("gRPC client error: {0}")]
    GrpcClient(String),

    #[error("gRPC client error: {action} after {limit:?}")]
    Timeout { action: String, limit: Duration },

    #[error("Failed to parse address: {0}")]
    AddressParse(String),
}

impl From<ApiError> for CoreError {
    fn from(err: ApiError) -> Self {
        Self::Infrastructure(err.to_string())
    }
}

/// The error's message followed by those of its causes, which `Display` alone
/// often leaves out.
pub(crate) fn error_chain(error: &(dyn std::error::Error + 'static)) -> String {
    with_causes(error.to_string(), error.source())
}

/// Like [`error_chain`], for a gRPC status. Its `Display` already dumps the
/// source as debug output, so this starts from the code and message instead.
pub(crate) fn status_chain(status: &tonic::Status) -> String {
    let summary = match status.message() {
        "" => status.code().to_string(),
        message => format!("{}: {message}", status.code()),
    };

    with_causes(summary, std::error::Error::source(status))
}

/// Appends each cause's message to `chain`, skipping any it already quotes.
fn with_causes(mut chain: String, mut source: Option<&(dyn std::error::Error + 'static)>) -> String {
    while let Some(cause) = source {
        let text = cause.to_string();
        if !chain.contains(&text) {
            chain.push_str(": ");
            chain.push_str(&text);
        }
        source = cause.source();
    }

    chain
}

#[cfg(test)]
mod tests {
    use super::{error_chain, status_chain};

    #[derive(Debug, thiserror::Error)]
    #[error("{message}")]
    struct Layer {
        message: &'static str,
        #[source]
        cause: Option<Box<Self>>,
    }

    fn layers(messages: &[&'static str]) -> Layer {
        let (first, rest) = messages.split_first().unwrap();

        Layer {
            message: first,
            cause: (!rest.is_empty()).then(|| Box::new(layers(rest))),
        }
    }

    #[test]
    fn chain_lists_every_cause() {
        let error = layers(&["transport error", "tcp connect error", "Connection refused"]);

        assert_eq!(error_chain(&error), "transport error: tcp connect error: Connection refused");
    }

    #[test]
    fn chain_skips_a_cause_already_quoted() {
        let error = layers(&["request failed", "bad certificate: expired", "expired"]);

        assert_eq!(error_chain(&error), "request failed: bad certificate: expired");
    }

    #[test]
    fn chain_skips_a_cause_quoted_further_up() {
        let error = layers(&["operation was canceled", "transport error", "operation was canceled", "connection closed"]);

        assert_eq!(error_chain(&error), "operation was canceled: transport error: connection closed");
    }

    #[test]
    fn status_keeps_the_server_code_and_message() {
        let status = tonic::Status::not_found("no such thing");

        assert_eq!(status_chain(&status), "Some requested entity was not found: no such thing");
    }

    #[test]
    fn status_lists_each_cause_once() {
        let cause = layers(&["transport error", "http2 error", "connection reset"]);
        let status = tonic::Status::from_error(Box::new(cause));

        assert_eq!(status_chain(&status), "Unknown error: transport error: http2 error: connection reset");
    }
}
