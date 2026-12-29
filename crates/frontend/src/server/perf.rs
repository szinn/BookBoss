//! Timing logs for finding out why a page is slow. Off by default; turn them on
//! with `RUST_LOG=info,bb_perf=debug`.

use std::{
    pin::Pin,
    task::{Context, Poll},
    time::{Duration, Instant},
};

use axum::{
    body::{Body, Bytes, HttpBody},
    extract::{MatchedPath, Request},
    http::{Method, StatusCode},
    middleware::Next,
    response::Response,
};
use http_body::{Frame, SizeHint};

/// The log target of all timing messages.
pub(crate) const TARGET: &str = "bb_perf";

/// A duration in milliseconds, to a tenth.
pub(crate) fn ms(duration: Duration) -> f64 {
    (duration.as_secs_f64() * 10_000.0).round() / 10.0
}

/// Logs how long each request takes until the response starts and until its
/// body is sent.
pub(crate) async fn log_request(request: Request, next: Next) -> Response {
    if !tracing::enabled!(target: TARGET, tracing::Level::DEBUG) {
        return next.run(request).await;
    }
    let start = Instant::now();
    let method = request.method().clone();
    let route = route(&request);
    let response = next.run(request).await;
    let log = RequestLog {
        method,
        route,
        status: response.status(),
        start,
        headers: start.elapsed(),
        bytes: 0,
        finished: false,
    };
    response.map(|inner| Body::new(TimedBody { inner, log }))
}

/// The route pattern, or the first part of the path for pages, which Dioxus
/// serves without a pattern. Never the whole path: Kobo paths contain a
/// device's token.
fn route(request: &Request) -> String {
    if let Some(matched) = request.extensions().get::<MatchedPath>() {
        return matched.as_str().to_owned();
    }
    let first = request.uri().path().split('/').nth(1).unwrap_or_default();
    format!("/{first}")
}

/// Logs the request when dropped, so that one the browser cancels is logged
/// too.
struct RequestLog {
    method: Method,
    route: String,
    status: StatusCode,
    start: Instant,
    headers: Duration,
    bytes: usize,
    finished: bool,
}

impl Drop for RequestLog {
    fn drop(&mut self) {
        tracing::debug!(
            target: TARGET,
            method = %self.method,
            route = %self.route,
            status = self.status.as_u16(),
            headers_ms = ms(self.headers),
            total_ms = ms(self.start.elapsed()),
            bytes = self.bytes,
            finished = self.finished,
            "http request"
        );
    }
}

struct TimedBody {
    inner: Body,
    log: RequestLog,
}

impl HttpBody for TimedBody {
    type Data = Bytes;
    type Error = axum::Error;

    fn poll_frame(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Result<Frame<Bytes>, axum::Error>>> {
        let poll = Pin::new(&mut self.inner).poll_frame(cx);
        match &poll {
            Poll::Ready(Some(Ok(frame))) => {
                self.log.bytes += frame.data_ref().map_or(0, Bytes::len);
                // The server may not poll again after the last frame.
                self.log.finished = self.inner.is_end_stream();
            }
            Poll::Ready(None) => self.log.finished = true,
            Poll::Ready(Some(Err(_))) | Poll::Pending => {}
        }
        poll
    }

    fn is_end_stream(&self) -> bool {
        self.inner.is_end_stream()
    }

    fn size_hint(&self) -> SizeHint {
        self.inner.size_hint()
    }
}

#[cfg(test)]
mod tests {
    use axum::{Router, middleware::from_fn, routing::get};
    use tower::ServiceExt;
    use tracing::Level;

    use super::*;
    use crate::server::captured_log::{Log, capture_log_at};

    async fn respond(path: &str) -> Response {
        let router = Router::new()
            .route("/kobo/{sync_token}/sync", get(|| async { "hello" }))
            .fallback(get(|| async { "page" }))
            .layer(from_fn(log_request));
        router.oneshot(Request::get(path).body(Body::empty()).unwrap()).await.unwrap()
    }

    async fn log_of(path: &str) -> (Log, Bytes) {
        let (log, _guard) = capture_log_at(Level::DEBUG);
        let body = axum::body::to_bytes(respond(path).await.into_body(), usize::MAX).await.unwrap();
        (log, body)
    }

    #[tokio::test]
    async fn logs_the_route_and_size_but_not_the_token() {
        let (log, body) = log_of("/kobo/secret/sync").await;
        let log = log.text();

        assert_eq!(body, "hello");
        for text in ["bb_perf", "route=/kobo/{sync_token}/sync", "status=200", "bytes=5", "finished=true"] {
            assert!(log.contains(text), "missing {text}: {log}");
        }
        assert!(!log.contains("secret"), "{log}");
    }

    #[tokio::test]
    async fn logs_only_the_first_part_of_an_unmatched_path() {
        let (log, _) = log_of("/books/secret?code=secret").await;
        let log = log.text();

        assert!(log.contains("route=/books "), "{log}");
        assert!(!log.contains("secret"), "{log}");
    }

    #[tokio::test]
    async fn logs_a_cancelled_response_as_unfinished() {
        let (log, _guard) = capture_log_at(Level::DEBUG);
        drop(respond("/books").await);

        assert!(log.text().contains("finished=false"), "{}", log.text());
    }

    #[tokio::test]
    async fn keeps_the_body_size_known() {
        let (_log, _guard) = capture_log_at(Level::DEBUG);
        assert_eq!(respond("/books").await.into_body().size_hint().exact(), Some(4));
    }

    #[tokio::test]
    async fn is_silent_at_info() {
        let (log, _guard) = capture_log_at(Level::INFO);
        drop(respond("/books").await);

        assert_eq!(log.text(), "");
    }

    #[test]
    fn ms_rounds_to_a_tenth() {
        assert!((ms(Duration::from_micros(12_340)) - 12.3).abs() < f64::EPSILON);
    }
}
