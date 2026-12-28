//! Test-only OIDC provider.

use std::{
    collections::HashMap,
    sync::{
        Arc, Mutex,
        atomic::{AtomicUsize, Ordering},
    },
};

use axum::{
    Form, Json, Router,
    http::StatusCode,
    response::{IntoResponse, Response},
    routing::{MethodRouter, get, post},
};
use chrono::{Duration, Utc};
use openidconnect::{
    Audience, EmptyAdditionalClaims, EndUserEmail, IssuerUrl, Nonce, StandardClaims, SubjectIdentifier,
    core::{CoreHmacKey, CoreIdToken, CoreIdTokenClaims, CoreJwsSigningAlgorithm},
    url::Url,
};

use crate::OidcConfig;

const CLIENT_ID: &str = "bookboss";
const CLIENT_SECRET: &str = "secret";

/// The configuration for a provider at `provider_base`.
pub(crate) fn config_for(provider_base: &str) -> OidcConfig {
    OidcConfig {
        discovery_url: Some(format!("{provider_base}/.well-known/openid-configuration")),
        client_id: Some(CLIENT_ID.to_string()),
        client_secret: Some(CLIENT_SECRET.to_string()),
        button_label: None,
    }
}

/// A sign-in at the provider whose code has not been exchanged yet.
struct Grant {
    username: String,
    nonce: String,
}

/// A provider served on its own local port.
pub(crate) struct FakeProvider {
    /// `http://127.0.0.1:<port>`, without a trailing slash.
    pub(crate) base: String,
    discovery_requests: Arc<AtomicUsize>,
    key_requests: Arc<AtomicUsize>,
    token_requests: Arc<AtomicUsize>,
    /// Keyed by code.
    grants: Arc<Mutex<HashMap<String, Grant>>>,
}

impl FakeProvider {
    /// `issuer_path` is appended to the base URL to form the issuer in the
    /// discovery document. The statuses are those of the discovery and key
    /// endpoints.
    pub(crate) async fn start(issuer_path: &str, discovery_status: StatusCode, keys_status: StatusCode) -> Self {
        let keys = get(move || async move { (keys_status, Json(serde_json::json!({ "keys": [] }))) });
        Self::start_with_keys(issuer_path, discovery_status, keys).await
    }

    pub(crate) async fn start_with_keys(issuer_path: &str, discovery_status: StatusCode, keys: MethodRouter) -> Self {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.expect("bind test server");
        let base = format!("http://{}", listener.local_addr().expect("test server address"));
        let issuer = format!("{base}{issuer_path}");
        let document = serde_json::json!({
            "issuer": issuer,
            "authorization_endpoint": format!("{base}/authorize"),
            "token_endpoint": format!("{base}/token"),
            "jwks_uri": format!("{base}/keys"),
            "response_types_supported": ["code"],
            "subject_types_supported": ["public"],
            "id_token_signing_alg_values_supported": ["RS256", "HS256"],
        });
        let discovery_requests = Arc::new(AtomicUsize::new(0));
        let counter = discovery_requests.clone();
        let key_requests = Arc::new(AtomicUsize::new(0));
        let key_counter = key_requests.clone();
        let keys = keys.layer(axum::middleware::map_request(move |request: axum::extract::Request| {
            key_counter.fetch_add(1, Ordering::SeqCst);
            std::future::ready(request)
        }));
        let token_requests = Arc::new(AtomicUsize::new(0));
        let token_counter = token_requests.clone();
        let grants = Arc::new(Mutex::new(HashMap::<String, Grant>::new()));
        let open_grants = grants.clone();
        let router = Router::new()
            .route(
                "/.well-known/openid-configuration",
                get(move || async move {
                    counter.fetch_add(1, Ordering::SeqCst);
                    (discovery_status, Json(document))
                }),
            )
            .route("/keys", keys)
            .route(
                "/token",
                post(move |Form(form): Form<HashMap<String, String>>| async move {
                    token_counter.fetch_add(1, Ordering::SeqCst);
                    let grant = form.get("code").and_then(|code| open_grants.lock().unwrap().remove(code));
                    token_response(issuer, grant)
                }),
            );
        tokio::spawn(async move { axum::serve(listener, router).await.expect("serve test provider") });

        Self {
            base,
            discovery_requests,
            key_requests,
            token_requests,
            grants,
        }
    }

    pub(crate) async fn healthy(issuer_path: &str) -> Self {
        Self::start(issuer_path, StatusCode::OK, StatusCode::OK).await
    }

    /// Signs `username` in at the provider, as someone sent to `authorize_url`
    /// would. Returns the path and query of the callback the provider sends
    /// them to.
    pub(crate) fn authorize(&self, authorize_url: &str, username: &str) -> String {
        let query = self.authorize_query(authorize_url);
        let nonce = query["nonce"].clone();
        let code = format!("code-{nonce}");
        let grant = Grant {
            username: username.to_owned(),
            nonce,
        };
        self.grants.lock().unwrap().insert(code.clone(), grant);
        callback(&query, "code", &code)
    }

    /// Refuses the sign-in started with `authorize_url`. Returns the path and
    /// query of the callback, like `authorize`.
    pub(crate) fn deny(&self, authorize_url: &str) -> String {
        callback(&self.authorize_query(authorize_url), "error", "access_denied")
    }

    fn authorize_query(&self, authorize_url: &str) -> HashMap<String, String> {
        assert!(authorize_url.starts_with(&format!("{}/authorize?", self.base)), "{authorize_url}");
        Url::parse(authorize_url).unwrap().query_pairs().into_owned().collect()
    }

    pub(crate) fn discovery_requests(&self) -> usize {
        self.discovery_requests.load(Ordering::SeqCst)
    }

    pub(crate) fn key_requests(&self) -> usize {
        self.key_requests.load(Ordering::SeqCst)
    }

    pub(crate) fn token_requests(&self) -> usize {
        self.token_requests.load(Ordering::SeqCst)
    }
}

/// The path and query of the callback for a request to the authorization
/// endpoint, with `name=value` as the provider's answer.
fn callback(authorize_query: &HashMap<String, String>, name: &str, value: &str) -> String {
    let mut url = Url::parse(&authorize_query["redirect_uri"]).unwrap();
    url.query_pairs_mut().append_pair(name, value).append_pair("state", &authorize_query["state"]);
    format!("{}?{}", url.path(), url.query().unwrap())
}

/// The token endpoint's answer. The user's email is `<username>@example.com`.
fn token_response(issuer: String, grant: Option<Grant>) -> Response {
    let Some(Grant { username, nonce }) = grant else {
        return (StatusCode::BAD_REQUEST, Json(serde_json::json!({ "error": "invalid_grant" }))).into_response();
    };
    let email = EndUserEmail::new(format!("{username}@example.com"));
    let claims = CoreIdTokenClaims::new(
        IssuerUrl::new(issuer).unwrap(),
        vec![Audience::new(CLIENT_ID.to_owned())],
        Utc::now() + Duration::minutes(5),
        Utc::now(),
        StandardClaims::new(SubjectIdentifier::new(username)).set_email(Some(email)),
        EmptyAdditionalClaims {},
    )
    .set_nonce(Some(Nonce::new(nonce)));
    let id_token = CoreIdToken::new(claims, &CoreHmacKey::new(CLIENT_SECRET), CoreJwsSigningAlgorithm::HmacSha256, None, None).unwrap();
    Json(serde_json::json!({ "access_token": "access", "token_type": "Bearer", "id_token": id_token })).into_response()
}
