/// Walks an error's source chain and concatenates each layer's `Display`.
/// HTTP client errors (`reqwest`, `openidconnect`) expose useful detail (DNS,
/// TLS, connection refused, etc.) only in their source chain — the top-level
/// message is often generic.
pub(crate) fn error_chain(err: &(dyn std::error::Error + 'static)) -> String {
    let mut msg = err.to_string();
    let mut source = err.source();
    while let Some(s) = source {
        msg.push_str(": ");
        msg.push_str(&s.to_string());
        source = s.source();
    }
    msg
}
