//! Transparent proxy to `storeapi.kobo.com`.
//!
//! Forwards Kobo device requests to the real Kobo store, passing through
//! request headers and returning response headers. Hop-by-hop headers are
//! stripped from the store response before it is returned to the device.

use std::{sync::LazyLock, time::Duration};

use axum::{
    body::Bytes,
    http::{HeaderMap, HeaderName, HeaderValue, Method, StatusCode},
    response::{IntoResponse, Response},
};

use crate::server::error_chain::error_chain;

pub const KOBO_STORE_URL: &str = "https://storeapi.kobo.com";

/// Headers that must not be forwarded between hops.
/// Note: `content-encoding` is excluded because reqwest auto-decompresses
/// gzip responses and removes that header before we see it.
const HOP_BY_HOP: &[&str] = &["connection", "content-length", "transfer-encoding"];

/// Limit on connecting to the store, including DNS and TLS.
const CONNECT_TIMEOUT: Duration = Duration::from_secs(3);

/// Limit on a whole request, up to the end of the reply body.
const REQUEST_TIMEOUT: Duration = Duration::from_secs(10);

static CLIENT: LazyLock<reqwest::Client> = LazyLock::new(|| store_client(CONNECT_TIMEOUT, REQUEST_TIMEOUT));

fn store_client(connect_timeout: Duration, request_timeout: Duration) -> reqwest::Client {
    let builder = reqwest::Client::builder().connect_timeout(connect_timeout).timeout(request_timeout);
    // Tests talk to local servers, which an environment proxy would get in the
    // way of.
    #[cfg(test)]
    let builder = builder.no_proxy();
    builder.build().expect("failed to build Kobo store proxy client")
}

/// Forward a request to the Kobo store and return `(status, headers, body)`.
///
/// `store_path` is the path (plus optional query string) with the
/// `/kobo/{token}` prefix already stripped — e.g. `"/v1/initialization"`.
///
/// Returns `None` if the request fails or the whole reply does not arrive in
/// time. An error status from the store is a reply like any other.
pub async fn proxy_to_store(store_path: &str, method: Method, req_headers: &HeaderMap, body: Bytes) -> Option<(StatusCode, HeaderMap, Bytes)> {
    forward(&CLIENT, KOBO_STORE_URL, store_path, method, req_headers, body).await
}

/// [`proxy_to_store`] with the client and store address given by the caller.
async fn forward(
    client: &reqwest::Client,
    store_url: &str,
    store_path: &str,
    method: Method,
    req_headers: &HeaderMap,
    body: Bytes,
) -> Option<(StatusCode, HeaderMap, Bytes)> {
    let url = format!("{store_url}{store_path}");

    // Forward all request headers except Host.
    let mut outgoing = reqwest::header::HeaderMap::new();
    for (name, value) in req_headers {
        if name.as_str() == "host" {
            continue;
        }
        if let (Ok(n), Ok(v)) = (
            reqwest::header::HeaderName::from_bytes(name.as_str().as_bytes()),
            reqwest::header::HeaderValue::from_bytes(value.as_bytes()),
        ) {
            outgoing.append(n, v);
        }
    }

    let result = client.request(method, &url).headers(outgoing).body(body).send().await;

    let response = match result {
        Ok(r) => r,
        Err(e) => {
            tracing::warn!(store_url = %url, error = %error_chain(&e), "Kobo store proxy request failed");
            return None;
        }
    };

    let status = StatusCode::from_u16(response.status().as_u16()).unwrap_or(StatusCode::BAD_GATEWAY);

    // Forward response headers, stripping hop-by-hop headers.
    let mut resp_headers = HeaderMap::new();
    for (name, value) in response.headers() {
        if HOP_BY_HOP.contains(&name.as_str()) {
            continue;
        }
        if let (Ok(n), Ok(v)) = (HeaderName::from_bytes(name.as_str().as_bytes()), HeaderValue::from_bytes(value.as_bytes())) {
            resp_headers.append(n, v);
        }
    }

    match response.bytes().await {
        Ok(body) => Some((status, resp_headers, body)),
        Err(e) => {
            tracing::warn!(store_url = %url, error = %error_chain(&e), "failed to read Kobo store response body");
            None
        }
    }
}

/// Convert a proxy result into an axum [`Response`].
///
/// Falls back to `200 {}` if there is no reply from the store (unreachable,
/// failed or too slow) so the Kobo firmware does not enter an error state.
pub fn into_fallback_response(result: Option<(StatusCode, HeaderMap, Bytes)>) -> Response {
    match result {
        Some((status, headers, body)) => (status, headers, body).into_response(),
        None => (StatusCode::OK, Bytes::from_static(b"{}")).into_response(),
    }
}

#[cfg(test)]
mod tests {
    use axum::{Router, body::Body, extract::Request, http::header};
    use tokio::{
        io::{AsyncReadExt, AsyncWriteExt},
        net::TcpListener,
        sync::mpsc,
    };

    use super::*;
    use crate::server::stalled_server::{SilentListener, finishes};

    /// Short enough to be reached well inside the guard in `finishes`.
    const SHORT_TIMEOUT: Duration = Duration::from_secs(1);

    /// Longer than the guard in `finishes`, so it cannot be what ends a test.
    const LONG_TIMEOUT: Duration = Duration::from_secs(30);

    async fn get_from(client: &reqwest::Client, store_url: &str) -> Option<(StatusCode, HeaderMap, Bytes)> {
        forward(client, store_url, "/v1/user/profile", Method::GET, &HeaderMap::new(), Bytes::new()).await
    }

    /// Starts a store that sends the headers and part of the body, then
    /// nothing more. Returns its URL.
    async fn half_reply_store() -> String {
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind store");
        let address = listener.local_addr().expect("store address");
        tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.expect("accept connection");
            let mut request = [0; 1024];
            assert!(stream.read(&mut request).await.expect("read request") > 0);
            stream
                .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 100\r\n\r\npartial")
                .await
                .expect("write reply");
            // Holds the connection open.
            std::future::pending::<()>().await;
        });

        format!("http://{address}")
    }

    #[tokio::test]
    async fn a_store_that_never_replies_gives_no_result() {
        finishes(async {
            let store = SilentListener::start().await;
            let client = store_client(LONG_TIMEOUT, SHORT_TIMEOUT);

            let result = get_from(&client, &format!("http://{}", store.address)).await;

            assert!(result.is_none());
            assert_eq!(store.connections(), 1);
        })
        .await;
    }

    #[tokio::test]
    async fn a_store_that_stalls_partway_through_its_reply_gives_no_result() {
        finishes(async {
            let store_url = half_reply_store().await;
            let client = store_client(LONG_TIMEOUT, SHORT_TIMEOUT);

            let result = get_from(&client, &store_url).await;

            assert!(result.is_none());
        })
        .await;
    }

    #[tokio::test]
    async fn a_stalled_tls_handshake_hits_the_connect_limit() {
        finishes(async {
            let store = SilentListener::start().await;
            let client = store_client(SHORT_TIMEOUT, LONG_TIMEOUT);

            // The TLS handshake is part of connecting, and never completes.
            let error = client.get(format!("https://{}", store.address)).send().await.expect_err("request fails");

            assert!(error.is_timeout(), "{error:?}");
            assert!(error.is_connect(), "{error:?}");
        })
        .await;
    }

    #[tokio::test]
    async fn a_reply_passes_through() {
        finishes(async {
            let (sender, mut requests) = mpsc::unbounded_channel();
            let app = Router::new().fallback(move |request: Request| async move {
                let (parts, body) = request.into_parts();
                let body = axum::body::to_bytes(body, usize::MAX).await.expect("request body");
                sender.send((parts, body)).expect("record request");
                (
                    StatusCode::CREATED,
                    [(header::CONNECTION, "keep-alive"), (HeaderName::from_static("x-kobo-apitoken"), "e30=")],
                    Body::from("store reply"),
                )
            });
            let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind store");
            let address = listener.local_addr().expect("store address");
            tokio::spawn(async move { axum::serve(listener, app).await.expect("serve store") });

            let mut req_headers = HeaderMap::new();
            req_headers.insert(header::HOST, HeaderValue::from_static("bookboss.example"));
            req_headers.insert("x-kobo-userkey", HeaderValue::from_static("user-key"));

            let client = store_client(LONG_TIMEOUT, LONG_TIMEOUT);
            let (status, headers, body) = forward(
                &client,
                &format!("http://{address}"),
                "/v1/library/tags?filter=all",
                Method::POST,
                &req_headers,
                Bytes::from_static(b"device body"),
            )
            .await
            .expect("store replies");

            let (request, request_body) = requests.recv().await.expect("request reaches the store");
            assert_eq!(request.method, Method::POST);
            assert_eq!(request.uri.path_and_query().expect("path").as_str(), "/v1/library/tags?filter=all");
            assert_eq!(request.headers["x-kobo-userkey"], "user-key");
            assert_eq!(request.headers[header::HOST], address.to_string().as_str());
            assert_eq!(request_body, "device body");

            assert_eq!(status, StatusCode::CREATED);
            assert_eq!(headers["x-kobo-apitoken"], "e30=");
            for name in HOP_BY_HOP {
                assert!(!headers.contains_key(*name), "{name} should be removed");
            }
            assert_eq!(body, "store reply");
        })
        .await;
    }

    #[tokio::test]
    async fn no_result_becomes_an_empty_json_object() {
        let response = into_fallback_response(None);

        assert_eq!(response.status(), StatusCode::OK);
        let body = axum::body::to_bytes(response.into_body(), usize::MAX).await.expect("body");
        assert_eq!(body, "{}");
    }
}
