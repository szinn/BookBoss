//! `GET /kobo/{sync_token}/v1/initialization` (also accepts POST)
//!
//! Called by the Kobo device on first connection (and on reconnect).
//!
//! # Protocol
//!
//! We proxy the request to `storeapi.kobo.com/v1/initialization` to get the
//! real `Resources` map (auth URLs, store endpoints, etc.), then overwrite
//! only the entries we serve ourselves (images, library sync, metadata).
//! Everything else — including `device_auth` and `device_refresh` — stays
//! pointing at the real Kobo store. Devices also send sign-in requests through
//! the sync address (`api_endpoint`), where the catch-all passes them on to the
//! store.
//!
//! If the store answers 401 `ExpiredToken`, that reply is passed on unchanged,
//! without the `x-kobo-apitoken` header, so the device can renew its token and
//! initialize again.
//!
//! If there is otherwise no usable reply from the store (unreachable, too slow,
//! another error status or unexpected content) we fall back to the native
//! resource map captured from a real handshake so the device can still sync
//! books.
//!
//! The `x-kobo-apitoken: e30=` header (`e30=` = base64 of `{}`) is required
//! by the Kobo firmware to consider initialization successful.

use axum::{
    Json,
    body::Bytes,
    http::{HeaderMap, HeaderName, HeaderValue, Method, StatusCode},
    response::{IntoResponse, Response},
};
use serde::Deserialize;
use serde_json::{Value, json};

use super::{KoboDevice, proxy};

// ── Request
// ───────────────────────────────────────────────────────────────────

#[derive(Debug, Deserialize, Default)]
#[serde(rename_all = "PascalCase", default)]
pub struct KoboInitRequest {
    pub affiliate_name: Option<String>,
    pub app_version: Option<String>,
    pub device_id: Option<String>,
    pub serial: Option<String>,
    pub user_agent: Option<String>,
}

// ── Handler
// ───────────────────────────────────────────────────────────────────

pub async fn handle(kobo: KoboDevice, method: Method, req_headers: HeaderMap, body: Bytes, base_url: String) -> impl IntoResponse {
    let req: KoboInitRequest = serde_json::from_slice(&body).unwrap_or_default();
    tracing::debug!(
        device_id = kobo.device.id,
        sync_token = %kobo.sync_token,
        affiliate_name = ?req.affiliate_name,
        app_version = ?req.app_version,
        kobo_device_id = ?req.device_id,
        serial = ?req.serial,
        user_agent = ?req.user_agent,
        "kobo initialization request"
    );

    let base = base_url.trim_end_matches('/');
    let t = &kobo.sync_token;

    // 1. Proxy to the real Kobo store.
    let store_result = proxy::proxy_to_store("/v1/initialization", method, &req_headers, body).await;

    // 2. Answer the device.
    respond(store_result, base, t)
}

/// Turn the store's reply, or the lack of one, into the reply to the device.
fn respond(store_result: Option<(StatusCode, HeaderMap, Bytes)>, base: &str, t: &str) -> Response {
    if store_result.as_ref().is_some_and(|(status, _, body)| is_expired_token(*status, body)) {
        tracing::info!("Kobo store token expired; passing the 401 on to the device");
        return proxy::into_fallback_response(store_result);
    }

    let response_json = build_response_json(store_result.as_ref(), base, t);

    // x-kobo-apitoken header is required by the Kobo firmware.
    let mut headers = HeaderMap::new();
    headers.insert(HeaderName::from_static("x-kobo-apitoken"), HeaderValue::from_static("e30="));

    (headers, Json(response_json)).into_response()
}

/// Whether the store is saying that the device's store token has expired.
fn is_expired_token(status: StatusCode, body: &[u8]) -> bool {
    status == StatusCode::UNAUTHORIZED && serde_json::from_slice::<Value>(body).is_ok_and(|json| json["ResponseStatus"]["ErrorCode"] == "ExpiredToken")
}

/// Build the full init response JSON.
///
/// If the store returned a parseable response, patch `Resources` in-place
/// and return the store's full JSON (preserving any extra fields). Otherwise
/// fall back to our own minimal response shape.
fn build_response_json(store_result: Option<&(StatusCode, HeaderMap, Bytes)>, base: &str, t: &str) -> Value {
    if let Some((status, _, store_bytes)) = store_result {
        if !status.is_success() {
            tracing::warn!(%status, "Kobo store init returned error status; using fallback resources");
        } else if let Ok(mut store_json) = serde_json::from_slice::<Value>(store_bytes) {
            if store_json.get("Resources").is_some() {
                patch_resources(&mut store_json, base, t);
                return store_json;
            }
            tracing::warn!("Kobo store init response missing Resources key; using fallback resources");
        } else {
            tracing::warn!("Kobo store init response was not valid JSON; using fallback resources");
        }
    } else {
        tracing::warn!("no reply from Kobo store for initialization; using fallback resources");
    }

    fallback_response(base, t)
}

/// Overwrite the resource entries that BookBoss serves into the store JSON.
///
/// Only the keys we handle are replaced; everything else (device_auth,
/// device_refresh, store URLs, etc.) is left exactly as the store returned it.
fn patch_resources(store_json: &mut Value, base: &str, t: &str) {
    let Some(resources) = store_json.get_mut("Resources").and_then(|r| r.as_object_mut()) else {
        return;
    };
    resources.insert("image_host".into(), json!(base));
    resources.insert(
        "image_url_quality_template".into(),
        json!(format!(
            "{base}/kobo/{t}/v1/image/{{ImageId}}/{{width}}/{{height}}/{{Quality}}/{{IsGreyscale}}/image.jpg"
        )),
    );
    resources.insert(
        "image_url_template".into(),
        json!(format!("{base}/kobo/{t}/v1/image/{{ImageId}}/{{width}}/{{height}}/100/false/image.jpg")),
    );
    resources.insert("library_sync".into(), json!(format!("{base}/kobo/{t}/v1/library/sync")));
    resources.insert("library_metadata".into(), json!(format!("{base}/kobo/{t}/v1/library/{{Ids}}/metadata")));
}

/// Full resource map captured from a real Kobo store initialization response.
/// Used as the base when the store gives no usable reply.
const NATIVE_KOBO_RESOURCES_JSON: &str = include_str!("native_kobo_resources.json");

/// Fallback response when the store gives no usable reply.
///
/// Uses the full native resources as the base (so all standard Kobo store
/// features are present), then patches our own entries on top.
fn fallback_response(base: &str, t: &str) -> Value {
    let mut native: Value = serde_json::from_str(NATIVE_KOBO_RESOURCES_JSON).unwrap_or_else(|_| json!({}));
    patch_resources(&mut native, base, t);
    native
}

#[cfg(test)]
mod tests {
    use axum::http::header;

    use super::*;

    #[test]
    fn no_store_reply_gives_the_bundled_resources_with_our_urls() {
        let response = build_response_json(None, "https://books.example", "MYTOKEN");

        let resources = &response["Resources"];
        let bundled: Value = serde_json::from_str(NATIVE_KOBO_RESOURCES_JSON).expect("bundled resources");
        assert_eq!(resources["device_auth"], bundled["Resources"]["device_auth"]);
        assert!(resources["device_auth"].is_string());
        assert_eq!(resources["image_host"], "https://books.example");
        assert_eq!(resources["library_sync"], "https://books.example/kobo/MYTOKEN/v1/library/sync");
        assert_eq!(resources["library_metadata"], "https://books.example/kobo/MYTOKEN/v1/library/{Ids}/metadata");
    }

    const BASE: &str = "https://books.example";
    const EXPIRED: &str = r#"{"ResponseStatus":{"ErrorCode":"ExpiredToken","Message":"Expired token"}}"#;

    fn store_reply(status: StatusCode, body: &'static str) -> (StatusCode, HeaderMap, Bytes) {
        let mut headers = HeaderMap::new();
        headers.insert(header::CONTENT_TYPE, HeaderValue::from_static("application/json; charset=utf-8"));
        headers.insert(header::WWW_AUTHENTICATE, HeaderValue::from_static("Bearer"));
        (status, headers, Bytes::from_static(body.as_bytes()))
    }

    async fn parts(response: Response) -> (StatusCode, HeaderMap, Bytes) {
        let (parts, body) = response.into_parts();
        let body = axum::body::to_bytes(body, usize::MAX).await.expect("body");
        (parts.status, parts.headers, body)
    }

    /// Checks for a successful initialization with our URLs, and returns the
    /// resources.
    async fn assert_initialized(case: &str, response: Response) -> Value {
        let (status, headers, body) = parts(response).await;
        assert_eq!(status, StatusCode::OK, "{case}");
        assert_eq!(headers.get("x-kobo-apitoken").and_then(|v| v.to_str().ok()), Some("e30="), "{case}");
        let mut json: Value = serde_json::from_slice(&body).expect(case);
        let resources = json["Resources"].take();
        assert_eq!(resources["library_sync"], "https://books.example/kobo/MYTOKEN/v1/library/sync", "{case}");
        resources
    }

    #[tokio::test]
    async fn an_expired_store_token_is_passed_on_to_the_device() {
        let response = respond(Some(store_reply(StatusCode::UNAUTHORIZED, EXPIRED)), BASE, "MYTOKEN");

        let (status, headers, body) = parts(response).await;
        assert_eq!(status, StatusCode::UNAUTHORIZED);
        assert_eq!(headers[header::CONTENT_TYPE], "application/json; charset=utf-8");
        assert_eq!(headers[header::WWW_AUTHENTICATE], "Bearer");
        assert!(!headers.contains_key("x-kobo-apitoken"));
        assert_eq!(body, EXPIRED);
    }

    #[tokio::test]
    async fn other_store_failures_give_the_bundled_resources() {
        let cases = [
            (
                "another 401",
                Some(store_reply(StatusCode::UNAUTHORIZED, r#"{"ResponseStatus":{"ErrorCode":"InvalidToken"}}"#)),
            ),
            ("401 without an error code", Some(store_reply(StatusCode::UNAUTHORIZED, "{}"))),
            ("401 that is not JSON", Some(store_reply(StatusCode::UNAUTHORIZED, "ExpiredToken"))),
            ("403", Some(store_reply(StatusCode::FORBIDDEN, EXPIRED))),
            ("500", Some(store_reply(StatusCode::INTERNAL_SERVER_ERROR, EXPIRED))),
            ("no reply", None),
        ];
        let bundled: Value = serde_json::from_str(NATIVE_KOBO_RESOURCES_JSON).expect("bundled resources");

        for (case, store_result) in cases {
            let resources = assert_initialized(case, respond(store_result, BASE, "MYTOKEN")).await;

            assert_eq!(resources["device_auth"], bundled["Resources"]["device_auth"], "{case}");
        }
    }

    #[tokio::test]
    async fn a_store_reply_is_patched_with_our_urls() {
        let store_result = Some(store_reply(StatusCode::OK, r#"{"Resources":{"device_auth":"https://store.example/auth"}}"#));

        let resources = assert_initialized("200", respond(store_result, BASE, "MYTOKEN")).await;

        assert_eq!(resources["device_auth"], "https://store.example/auth");
        assert_eq!(resources["image_host"], BASE);
    }

    #[test]
    fn resources_library_sync_url() {
        let url = format!("{}/kobo/{}/v1/library/sync", "https://example.com", "MYTOKEN");
        assert_eq!(url, "https://example.com/kobo/MYTOKEN/v1/library/sync");
    }

    #[test]
    fn resources_image_url_template_contains_placeholders() {
        let url = format!(
            "{}/kobo/{}/v1/image/{{ImageId}}/{{width}}/{{height}}/100/false/image.jpg",
            "https://example.com", "MYTOKEN"
        );
        assert!(url.contains("{ImageId}"));
        assert!(url.contains("{width}"));
        assert!(url.contains("{height}"));
    }

    #[test]
    fn resources_library_metadata_url_contains_ids_placeholder() {
        let url = format!("{}/kobo/{}/v1/library/{{Ids}}/metadata", "https://example.com", "MYTOKEN");
        assert!(url.contains("{Ids}"));
    }

    #[test]
    fn base_url_trailing_slash_stripped() {
        let base = "https://example.com/".trim_end_matches('/');
        let url = format!("{base}/kobo/{}/v1/library/sync", "MYTOKEN");
        assert_eq!(url, "https://example.com/kobo/MYTOKEN/v1/library/sync");
    }
}
