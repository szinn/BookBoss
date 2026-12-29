use std::{io, sync::Arc, time::Instant};

use axum::{
    Extension,
    body::{Body, Bytes},
    extract::{Path, Query},
    http::{HeaderValue, StatusCode, header},
    response::Response,
};
use bb_core::{CoreServices, book::BookToken};
use chrono::{DateTime, TimeDelta, Utc};

use super::{AuthSession, perf};

static BLANK_COVER: &[u8] = include_bytes!("../../assets/BlankCover.png");

#[derive(serde::Deserialize)]
pub(crate) struct CoverQuery {
    /// When true, skip thumbnail and serve the full-size cover directly.
    #[serde(default)]
    pub full: Option<bool>,
    /// The book's `updated_at` in Unix seconds, as the page that links to the
    /// cover knew it. Kept as text so that a bad value is ignored, not refused.
    #[serde(default)]
    pub v: Option<String>,
}

const NOT_CACHED: &str = "no-cache";

/// `private` because covers need a signed-in user.
const CACHED: &str = "private, max-age=31536000, immutable";

/// How long after a book was updated its cover may be cached. An edit saves
/// the book before it writes the new cover file, so a request in between gets
/// the old cover under the new version. It also separates two edits within the
/// same second, which have the same version.
const SETTLE_TIME: TimeDelta = TimeDelta::minutes(5);

/// The `Cache-Control` value for a real cover. Every cover change updates
/// `updated_at`, so a URL with the current version never changes its content.
fn cache_control(version: Option<&str>, updated_at: DateTime<Utc>, now: DateTime<Utc>) -> &'static str {
    let is_current = version.and_then(|v| v.parse::<i64>().ok()) == Some(updated_at.timestamp());
    if is_current && now - updated_at >= SETTLE_TIME { CACHED } else { NOT_CACHED }
}

/// Serves a cover image for a given book token.
///
/// Route: `GET /api/v1/covers/:book_token`
///
/// Requires authentication. Looks up the book's cover filename from the
/// database, reads the file from the library store, and returns it with the
/// appropriate `Content-Type` header. If the book has no cover, serves the
/// built-in blank cover PNG.
///
/// Query parameters:
/// - `full=true` — serve the full-size cover instead of the thumbnail
/// - `v=<updated_at>` — lets the browser cache the cover, see `cache_control`
pub(crate) async fn serve_cover(
    Path(book_token_str): Path<String>,
    Query(query): Query<CoverQuery>,
    auth_session: AuthSession,
    Extension(core_services): Extension<Arc<CoreServices>>,
) -> Response {
    let authenticated = auth_session.current_user.as_ref().is_some_and(|u| !u.username.is_empty());
    if !authenticated {
        return Response::builder().status(StatusCode::UNAUTHORIZED).body(Body::empty()).unwrap();
    }
    let token: BookToken = match book_token_str.parse() {
        Ok(t) => t,
        Err(_) => return Response::builder().status(StatusCode::BAD_REQUEST).body(Body::empty()).unwrap(),
    };

    let start = Instant::now();
    let book = match core_services.book_service.find_book_by_token(token).await {
        Ok(Some(b)) => b,
        Ok(None) => return Response::builder().status(StatusCode::NOT_FOUND).body(Body::empty()).unwrap(),
        Err(e) if e.is_transient() => {
            return Response::builder().status(StatusCode::SERVICE_UNAVAILABLE).body(Body::empty()).unwrap();
        }
        Err(_) => return Response::builder().status(StatusCode::INTERNAL_SERVER_ERROR).body(Body::empty()).unwrap(),
    };
    let lookup = start.elapsed();

    let read_start = Instant::now();
    let cover = if book.has_cover {
        match read_cover(&core_services, token, query.full == Some(true)).await {
            Ok(cover) => cover,
            Err(_) => return Response::builder().status(StatusCode::INTERNAL_SERVER_ERROR).body(Body::empty()).unwrap(),
        }
    } else {
        Cover::Blank
    };
    let read = read_start.elapsed();

    let versioned = cache_control(query.v.as_deref(), book.updated_at, Utc::now());
    let (kind, body, content_type, cache_control) = match cover {
        Cover::Requested(data) => ("requested", Bytes::from(data), "image/jpeg", versioned),
        // Not cached, so that the thumbnail is used once it exists.
        Cover::MissingThumbnail(data) => ("missing_thumbnail", Bytes::from(data), "image/jpeg", NOT_CACHED),
        Cover::Blank => ("blank", Bytes::from_static(BLANK_COVER), "image/png", NOT_CACHED),
    };

    tracing::debug!(
        target: perf::TARGET,
        kind,
        full = query.full == Some(true),
        lookup_ms = perf::ms(lookup),
        read_ms = perf::ms(read),
        bytes = body.len(),
        cache_control,
        "cover"
    );

    Response::builder()
        .status(StatusCode::OK)
        .header(header::CONTENT_TYPE, HeaderValue::from_static(content_type))
        .header(header::CACHE_CONTROL, HeaderValue::from_static(cache_control))
        .body(Body::from(body))
        .unwrap()
}

enum Cover {
    /// The size that was asked for.
    Requested(Vec<u8>),
    /// The full-size cover, because the book has no thumbnail.
    MissingThumbnail(Vec<u8>),
    /// The book has no cover file.
    Blank,
}

async fn read_cover(core_services: &CoreServices, token: BookToken, full: bool) -> io::Result<Cover> {
    if !full && let Some(data) = read_if_exists(&core_services.file_store.thumbnail_path(token)).await? {
        return Ok(Cover::Requested(data));
    }
    Ok(match read_if_exists(&core_services.file_store.cover_path(token)).await? {
        Some(data) if full => Cover::Requested(data),
        Some(data) => Cover::MissingThumbnail(data),
        None => Cover::Blank,
    })
}

async fn read_if_exists(path: &std::path::Path) -> io::Result<Option<Vec<u8>>> {
    match tokio::fs::read(path).await {
        Ok(data) => Ok(Some(data)),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn updated_at() -> DateTime<Utc> {
        DateTime::from_timestamp(1_700_000_000, 0).unwrap()
    }

    fn after(age: TimeDelta, version: Option<&str>) -> &'static str {
        cache_control(version, updated_at(), updated_at() + age)
    }

    #[test]
    fn current_version_is_cached() {
        assert_eq!(after(TimeDelta::days(1), Some("1700000000")), CACHED);
    }

    #[test]
    fn missing_old_or_bad_version_is_not_cached() {
        for version in [None, Some("1699999999"), Some("1700000001"), Some(""), Some("abc")] {
            assert_eq!(after(TimeDelta::days(1), version), NOT_CACHED, "{version:?}");
        }
    }

    #[test]
    fn recently_updated_book_is_not_cached() {
        assert_eq!(after(TimeDelta::zero(), Some("1700000000")), NOT_CACHED);
        assert_eq!(after(SETTLE_TIME - TimeDelta::seconds(1), Some("1700000000")), NOT_CACHED);
        assert_eq!(after(SETTLE_TIME, Some("1700000000")), CACHED);
    }
}
