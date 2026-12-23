//! OIDC SSO authentication handlers.
//!
//! Implements the OAuth2 authorization code flow with PKCE for SSO login.
//! See `.insights/shared/specs/BB-13-spec-sso-oidc-auth.md` for the design.
//!
//! # In-flight state storage
//!
//! The OIDC flow needs to round-trip three values across the IdP redirect:
//! the CSRF state, the nonce, and the PKCE verifier. We store these in an
//! in-memory map keyed by the CSRF state value (which is also the value the
//! IdP echoes back in the callback URL). This avoids any dependency on the
//! axum session cookie surviving the third-party IdP redirect — cookie
//! behavior across redirects is browser-dependent and proxy-fragile.
//!
//! Entries expire after `STATE_ENTRY_TTL` and are cleaned up opportunistically
//! when new entries are inserted.

use std::{
    collections::HashMap,
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

use axum::{
    Extension, Router,
    extract::Query,
    response::{IntoResponse, Redirect},
    routing::get,
};
use openidconnect::{
    AuthenticationFlow, AuthorizationCode, ClientId, ClientSecret, CsrfToken, DiscoveryError, EndpointMaybeSet, EndpointNotSet, EndpointSet, IssuerUrl, Nonce,
    PkceCodeChallenge, PkceCodeVerifier, RedirectUrl, Scope, TokenResponse,
    core::{CoreClient, CoreProviderMetadata, CoreResponseType},
};
use serde::Deserialize;
use tokio::sync::Mutex as AsyncMutex;

use crate::OidcConfig;

/// OIDC in-flight state entries expire 5 minutes after creation. Authorization
/// code flow round-trips are typically a few seconds; 5 minutes is generous.
const STATE_ENTRY_TTL: Duration = Duration::from_mins(5);

/// Limit on connecting to the provider, including DNS and TLS.
const CONNECT_TIMEOUT: Duration = Duration::from_secs(3);

/// Limit on a whole request to the provider, from connecting to the end of the
/// response body.
const REQUEST_TIMEOUT: Duration = Duration::from_secs(10);

/// Limit on all of discovery, including its retry and the key fetch. Login page
/// loads wait for discovery, so this is shorter than its requests' limits
/// combined.
const DISCOVERY_TIMEOUT: Duration = Duration::from_secs(5);

/// Builds the HTTP client for requests to the provider.
fn oidc_http_client(connect_timeout: Duration, request_timeout: Duration) -> Result<openidconnect::reqwest::Client, openidconnect::reqwest::Error> {
    let builder = openidconnect::reqwest::ClientBuilder::new()
        .redirect(openidconnect::reqwest::redirect::Policy::none())
        .connect_timeout(connect_timeout)
        .timeout(request_timeout);

    // Tests only talk to local servers, which a proxy from the environment
    // would make unreachable.
    #[cfg(test)]
    let builder = builder.no_proxy();

    builder.build()
}

/// Walks an error's source chain and concatenates each layer's `Display`.
/// `openidconnect`'s and `reqwest`'s errors expose useful detail (DNS,
/// TLS, connection refused, etc.) only in their source chain — the
/// top-level message is often a generic "Request failed".
fn error_chain(err: &(dyn std::error::Error + 'static)) -> String {
    let mut msg = err.to_string();
    let mut source = err.source();
    while let Some(s) = source {
        msg.push_str(": ");
        msg.push_str(&s.to_string());
        source = s.source();
    }
    msg
}

/// Query parameters returned by the IdP on the callback redirect.
#[derive(Debug, Deserialize)]
pub(crate) struct CallbackQuery {
    pub code: Option<String>,
    pub state: Option<String>,
    /// Set when the IdP returns an error response per RFC 6749 §4.1.2.1.
    pub error: Option<String>,
    /// Optional human-readable description accompanying `error`. Logged for
    /// operator visibility; never surfaced to the user.
    pub error_description: Option<String>,
}

/// Errors that can occur during OIDC client initialization at startup.
#[derive(Debug, thiserror::Error)]
pub(crate) enum OidcInitError {
    #[error("invalid OIDC discovery URL: {0}")]
    InvalidDiscoveryUrl(String),
    #[error("invalid base URL for OIDC redirect: {0}")]
    InvalidRedirectUrl(String),
    #[error("OIDC discovery failed: {0}")]
    DiscoveryFailed(String),
    #[error("OIDC HTTP client init failed: {0}")]
    HttpClientFailed(String),
}

/// Type alias for the configured `CoreClient` state produced after OIDC
/// discovery: auth URL is always set, token URL is optional (per spec),
/// all other endpoint URLs are absent at the oauth2 layer.
type DiscoveredCoreClient = CoreClient<
    EndpointSet,      // HasAuthUrl
    EndpointNotSet,   // HasDeviceAuthUrl
    EndpointNotSet,   // HasIntrospectionUrl
    EndpointNotSet,   // HasRevocationUrl
    EndpointMaybeSet, // HasTokenUrl
    EndpointMaybeSet, // HasUserInfoUrl
>;

/// In-flight OIDC state stored server-side and looked up by CSRF state value.
#[derive(Debug)]
struct StateEntry {
    nonce: String,
    pkce_verifier: String,
    created_at: Instant,
}

/// A configured OIDC client ready to handle the start/callback flow.
pub(crate) struct OidcClient {
    pub(crate) client: DiscoveredCoreClient,
    /// In-flight OIDC state keyed by CSRF state value. Populated in
    /// [`start_handler`] and consumed in [`callback_handler`].
    state_store: Mutex<HashMap<String, StateEntry>>,
}

impl OidcClient {
    /// Performs OIDC discovery and constructs a configured client.
    ///
    /// `discovery_url` is the full URL (typically ending in
    /// `/.well-known/openid-configuration`). The `openidconnect` crate's
    /// `discover_async` method takes an issuer URL — so we strip the
    /// well-known suffix to derive the issuer.
    ///
    /// `base_url` is the BookBoss frontend base URL (from
    /// `FrontendConfig::base_url`); used to construct the redirect URI.
    ///
    /// Discovery fails if it takes longer than `discovery_timeout` in total.
    async fn new(config: &OidcConfig, base_url: &str, discovery_timeout: Duration) -> Result<Self, OidcInitError> {
        const WELL_KNOWN_SUFFIX: &str = "/.well-known/openid-configuration";

        // The three Option fields below are guaranteed Some by
        // `OidcConfig::is_sso_available()`, which the frontend subsystem
        // checks before calling this constructor. The `ok_or_else` guards are
        // defensive only — they should never trigger in practice.
        let discovery_url = config
            .discovery_url
            .as_deref()
            .ok_or_else(|| OidcInitError::InvalidDiscoveryUrl("missing discovery_url".to_string()))?;
        let client_id = config
            .client_id
            .as_deref()
            .ok_or_else(|| OidcInitError::InvalidDiscoveryUrl("missing client_id".to_string()))?;
        let client_secret = config
            .client_secret
            .as_deref()
            .ok_or_else(|| OidcInitError::InvalidDiscoveryUrl("missing client_secret".to_string()))?;

        let issuer_str = discovery_url.strip_suffix(WELL_KNOWN_SUFFIX).unwrap_or(discovery_url);
        let issuer = IssuerUrl::new(issuer_str.to_string()).map_err(|e| OidcInitError::InvalidDiscoveryUrl(e.to_string()))?;

        let redirect =
            RedirectUrl::new(format!("{}/auth/oidc/callback", base_url.trim_end_matches('/'))).map_err(|e| OidcInitError::InvalidRedirectUrl(e.to_string()))?;

        let http_client = oidc_http_client(CONNECT_TIMEOUT, REQUEST_TIMEOUT).map_err(|e| OidcInitError::HttpClientFailed(e.to_string()))?;

        let provider_metadata = tokio::time::timeout(discovery_timeout, discover_provider(issuer, &http_client))
            .await
            .map_err(|_| OidcInitError::DiscoveryFailed(format!("timed out after {discovery_timeout:?}")))??;

        let client = CoreClient::from_provider_metadata(
            provider_metadata,
            ClientId::new(client_id.to_string()),
            Some(ClientSecret::new(client_secret.to_string())),
        )
        .set_redirect_uri(redirect);

        Ok(Self {
            client,
            state_store: Mutex::new(HashMap::new()),
        })
    }

    /// Stores the in-flight state for an OIDC flow keyed by the CSRF state
    /// value. Also opportunistically purges expired entries.
    fn store_state(&self, state: String, nonce: String, pkce_verifier: String) {
        let now = Instant::now();
        let mut store = self.state_store.lock().expect("state_store mutex poisoned");
        store.retain(|_, entry| now.duration_since(entry.created_at) < STATE_ENTRY_TTL);
        store.insert(
            state,
            StateEntry {
                nonce,
                pkce_verifier,
                created_at: now,
            },
        );
    }

    /// Removes and returns the in-flight state for a given CSRF state value.
    /// Returns `None` if the entry is missing or expired (also removed when
    /// expired).
    fn take_state(&self, state: &str) -> Option<StateEntry> {
        let now = Instant::now();
        let mut store = self.state_store.lock().expect("state_store mutex poisoned");
        let entry = store.remove(state)?;
        if now.duration_since(entry.created_at) > STATE_ENTRY_TTL {
            None
        } else {
            Some(entry)
        }
    }
}

/// Fetches the provider's metadata and signing keys.
///
/// The provider's issuer must match the requested one exactly, but deriving it
/// from the discovery URL loses any trailing slash (Authentik's issuers have
/// one). So on an issuer mismatch, discovery is retried once with the slash
/// toggled. Either way the returned issuer is the provider's own string.
async fn discover_provider(issuer: IssuerUrl, http_client: &openidconnect::reqwest::Client) -> Result<CoreProviderMetadata, OidcInitError> {
    let first_error = match CoreProviderMetadata::discover_async(issuer.clone(), http_client).await {
        Ok(metadata) => return Ok(metadata),
        Err(e @ DiscoveryError::Validation(_)) => error_chain(&e),
        // Both forms fetch the same URL, so only a mismatch can be fixed by
        // retrying.
        Err(e) => return Err(OidcInitError::DiscoveryFailed(error_chain(&e))),
    };

    let toggled = match issuer.strip_suffix('/') {
        Some(stripped) => stripped.to_string(),
        None => format!("{}/", issuer.as_str()),
    };
    let toggled = IssuerUrl::new(toggled).map_err(|e| OidcInitError::InvalidDiscoveryUrl(e.to_string()))?;

    CoreProviderMetadata::discover_async(toggled.clone(), http_client).await.map_err(|e| {
        OidcInitError::DiscoveryFailed(format!(
            "issuer `{}`: {first_error}; retry with issuer `{}`: {}",
            issuer.as_str(),
            toggled.as_str(),
            error_chain(&e)
        ))
    })
}

/// How long a failed discovery attempt is cached before the next request is
/// allowed to retry it. Keeps repeated login-page loads during an IdP outage
/// from hammering the IdP with a discovery request each time.
const RETRY_COOLDOWN: Duration = Duration::from_secs(30);

/// Whether `OidcClientCell::ensure_client` should attempt discovery again,
/// given the timestamp of the last failure (`None` if there hasn't been
/// one) and the current time. Pulled out as a pure function so the cooldown
/// logic is testable without performing real discovery.
fn should_attempt(failed_since: Option<Instant>, now: Instant) -> bool {
    match failed_since {
        None => true,
        Some(since) => now.duration_since(since) >= RETRY_COOLDOWN,
    }
}

#[derive(Default)]
struct CellState {
    client: Option<Arc<OidcClient>>,
    failed_since: Option<Instant>,
}

/// Lazily-initialized, self-healing OIDC client. Discovery is attempted the
/// first time SSO is needed (login page render or the "sign in with SSO"
/// button) rather than once at boot, so a transient IdP outage at startup no
/// longer permanently disables SSO for the process's lifetime. A successful
/// client is cached forever; a failed attempt is cached only for
/// [`RETRY_COOLDOWN`].
pub(crate) struct OidcClientCell {
    config: OidcConfig,
    base_url: String,
    /// [`DISCOVERY_TIMEOUT`], except in tests.
    discovery_timeout: Duration,
    state: AsyncMutex<CellState>,
}

impl OidcClientCell {
    pub(crate) fn new(config: OidcConfig, base_url: String) -> Self {
        Self {
            config,
            base_url,
            discovery_timeout: DISCOVERY_TIMEOUT,
            state: AsyncMutex::new(CellState::default()),
        }
    }

    pub(crate) fn config(&self) -> &OidcConfig {
        &self.config
    }

    /// Returns the cached client, or attempts discovery if there is none yet
    /// (or the last attempt failed and the cooldown has elapsed). Holding
    /// the lock across the discovery `.await` serializes concurrent callers
    /// onto a single in-flight discovery attempt instead of each starting
    /// their own.
    pub(crate) async fn ensure_client(&self) -> Option<Arc<OidcClient>> {
        let mut state = self.state.lock().await;
        if let Some(client) = &state.client {
            return Some(client.clone());
        }
        if !should_attempt(state.failed_since, Instant::now()) {
            return None;
        }

        match OidcClient::new(&self.config, &self.base_url, self.discovery_timeout).await {
            Ok(client) => {
                let client = Arc::new(client);
                state.client = Some(client.clone());
                state.failed_since = None;
                Some(client)
            }
            Err(e) => {
                tracing::error!(error = %e, "OIDC client init failed; SSO temporarily unavailable");
                state.failed_since = Some(Instant::now());
                None
            }
        }
    }
}

/// Returns an axum router with the OIDC start and callback routes.
pub(crate) fn oidc_router() -> Router {
    Router::new()
        .route("/auth/oidc/start", get(start_handler))
        .route("/auth/oidc/callback", get(callback_handler))
}

/// Initiates the OIDC authorization code flow. Generates state, nonce, and a
/// PKCE verifier, stores them in the server-side state store keyed by the
/// state value, and redirects to the IdP authorization endpoint.
async fn start_handler(Extension(cell): Extension<Arc<OidcClientCell>>) -> axum::response::Response {
    tracing::info!("OIDC start: handler entered");
    let Some(client) = cell.ensure_client().await else {
        return failure_redirect();
    };
    let (pkce_challenge, pkce_verifier) = PkceCodeChallenge::new_random_sha256();

    let (auth_url, csrf_token, nonce) = client
        .client
        .authorize_url(
            AuthenticationFlow::<CoreResponseType>::AuthorizationCode,
            CsrfToken::new_random,
            Nonce::new_random,
        )
        .add_scope(Scope::new("openid".to_string()))
        .add_scope(Scope::new("email".to_string()))
        .set_pkce_challenge(pkce_challenge)
        .url();

    client.store_state(csrf_token.secret().clone(), nonce.secret().clone(), pkce_verifier.secret().clone());

    Redirect::to(auth_url.as_str()).into_response()
}

/// Handles the OIDC callback. Validates state via lookup in the in-flight
/// state store, exchanges code for tokens, validates the ID token, matches
/// the `(iss, sub)` identity against a BookBoss user (linking an unlinked
/// account by email on first SSO login), and creates a session on success.
/// All failures redirect to `/?login_failed=1` after logging the cause.
#[allow(
    clippy::too_many_lines,
    reason = "OIDC validation flow is sequential — splitting hides the security-sensitive ordering"
)]
async fn callback_handler(
    Extension(cell): Extension<Arc<OidcClientCell>>,
    Extension(core_services): Extension<Arc<bb_core::CoreServices>>,
    auth_session: super::AuthSession,
    Query(query): Query<CallbackQuery>,
) -> axum::response::Response {
    tracing::info!("OIDC callback: received");

    let Some(client) = cell.ensure_client().await else {
        tracing::error!("OIDC callback: client unavailable");
        return failure_redirect();
    };

    // ── Extract state and look up the in-flight entry ─────────────────────
    // The lookup IS the CSRF defense: only state values we generated and
    // stored will succeed. Take-and-remove also prevents replay.
    let Some(state) = query.state.as_deref() else {
        tracing::error!("OIDC callback: missing state parameter");
        return failure_redirect();
    };
    let Some(entry) = client.take_state(state) else {
        tracing::error!("OIDC callback: state not found in store (expired, replayed, or CSRF attempt)");
        return failure_redirect();
    };
    tracing::info!("OIDC callback: state validated");

    // ── Handle IdP-side error response ────────────────────────────────────
    if let Some(err) = query.error.as_deref() {
        tracing::error!(
            error = %err,
            error_description = query.error_description.as_deref().unwrap_or("(none)"),
            "OIDC callback: IdP returned error"
        );
        return failure_redirect();
    }

    // ── Validate code presence ────────────────────────────────────────────
    let Some(code) = query.code.as_deref() else {
        tracing::error!("OIDC callback: missing code parameter");
        return failure_redirect();
    };

    // ── Build HTTP client for token exchange ──────────────────────────────
    let http_client = match oidc_http_client(CONNECT_TIMEOUT, REQUEST_TIMEOUT) {
        Ok(c) => c,
        Err(e) => {
            tracing::error!(error = %e, "OIDC callback: failed to build HTTP client");
            return failure_redirect();
        }
    };

    // ── Exchange code for tokens ──────────────────────────────────────────
    // exchange_code() returns Result<CodeTokenRequest, ConfigurationError> on
    // CoreClient with EndpointMaybeSet token URL (our DiscoveredCoreClient
    // type).
    let pkce_verifier = PkceCodeVerifier::new(entry.pkce_verifier);
    let token_request = match client.client.exchange_code(AuthorizationCode::new(code.to_string())) {
        Ok(req) => req,
        Err(e) => {
            tracing::error!(error = %e, "OIDC callback: token endpoint not configured");
            return failure_redirect();
        }
    };
    let token_response = match token_request.set_pkce_verifier(pkce_verifier).request_async(&http_client).await {
        Ok(resp) => resp,
        Err(e) => {
            tracing::error!(error = %error_chain(&e), "OIDC callback: code exchange failed");
            return failure_redirect();
        }
    };
    tracing::info!("OIDC callback: token exchange succeeded");

    // ── Validate ID token ─────────────────────────────────────────────────
    // TokenResponse::id_token() is provided by the openidconnect crate's
    // trait impl on StandardTokenResponse<IdTokenFields<...>, ...>.
    // The verifier checks: signature (JWKS), audience, issuer, expiry, and
    // nonce.
    let Some(id_token) = token_response.id_token() else {
        tracing::error!("OIDC callback: ID token missing from token response");
        return failure_redirect();
    };

    let id_token_verifier = client.client.id_token_verifier();
    let nonce = Nonce::new(entry.nonce);
    let claims = match id_token.claims(&id_token_verifier, &nonce) {
        Ok(c) => c,
        Err(e) => {
            tracing::error!(error = %error_chain(&e), "OIDC callback: ID token validation failed");
            return failure_redirect();
        }
    };
    tracing::info!(
        sub = %claims.subject().as_str(),
        iss = %claims.issuer().as_str(),
        "OIDC callback: ID token validated"
    );

    // ── Resolve BookBoss user by (iss, sub) ───────────────────────────────
    // The email claim is used only to link an unlinked account on first SSO
    // login. `email_verified` is deliberately ignored because IdPs report it
    // inconsistently (Kanidm always `true`, authentik >= 2025.10 defaults to
    // `false`).
    let identity = bb_core::user::OidcIdentity {
        issuer: claims.issuer().as_str().to_owned(),
        subject: claims.subject().as_str().to_owned(),
    };
    let email = claims.email().and_then(|claim| match bb_core::types::EmailAddress::new(claim.as_str()) {
        Ok(e) => Some(e),
        Err(e) => {
            tracing::warn!(error = %e, email_claim = %claim.as_str(), "OIDC callback: email claim is malformed — ignoring");
            None
        }
    });

    let iss = identity.issuer.clone();
    let sub = identity.subject.clone();
    let email_for_log = email.clone();
    match core_services.auth_service.resolve_oidc_login(identity, email).await {
        Ok(bb_core::auth::OidcLoginOutcome::LoggedIn(user)) => {
            auth_session.login_user(user.id);
            tracing::info!(username = %user.username, "OIDC callback: login succeeded");
            Redirect::to("/").into_response()
        }
        Ok(bb_core::auth::OidcLoginOutcome::Linked(user)) => {
            auth_session.login_user(user.id);
            tracing::info!(username = %user.username, iss = %iss, sub = %sub, "OIDC callback: linked SSO identity to user");
            Redirect::to("/").into_response()
        }
        Ok(bb_core::auth::OidcLoginOutcome::NoSuchUser) => {
            tracing::error!(
                email = ?email_for_log,
                iss = %iss,
                sub = %sub,
                "OIDC callback: no BookBoss user with this email — check that a BookBoss user has this exact email_address (case-sensitive)"
            );
            failure_redirect()
        }
        Ok(bb_core::auth::OidcLoginOutcome::MissingEmail) => {
            tracing::error!(
                iss = %iss,
                sub = %sub,
                "OIDC callback: not linked and no usable email claim — need `email` scope"
            );
            failure_redirect()
        }
        Ok(bb_core::auth::OidcLoginOutcome::AlreadyLinked(user)) => {
            tracing::warn!(
                username = %user.username,
                iss = %iss,
                sub = %sub,
                "OIDC callback: account is linked to a different SSO identity; an admin can clear it in Settings → Users"
            );
            failure_redirect()
        }
        Err(bb_core::Error::RepositoryError(bb_core::RepositoryError::Constraint(_))) => {
            tracing::warn!(%iss, %sub, "OIDC callback: SSO identity is already linked to another BookBoss account");
            failure_redirect()
        }
        Err(e) => {
            tracing::error!(error = %e, "OIDC callback: user lookup failed");
            failure_redirect()
        }
    }
}

fn failure_redirect() -> axum::response::Response {
    Redirect::to("/?login_failed=1").into_response()
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicUsize, Ordering};

    use axum::{Json, http::StatusCode, routing::MethodRouter};

    use super::*;

    /// A discovery endpoint and key set served on its own local port.
    struct FakeProvider {
        /// `http://127.0.0.1:<port>`, without a trailing slash.
        base: String,
        discovery_requests: Arc<AtomicUsize>,
        key_requests: Arc<AtomicUsize>,
    }

    impl FakeProvider {
        /// `issuer_path` is appended to the base URL to form the issuer in the
        /// discovery document. The statuses are those of the two endpoints.
        async fn start(issuer_path: &str, discovery_status: StatusCode, keys_status: StatusCode) -> Self {
            let keys = get(move || async move { (keys_status, Json(serde_json::json!({ "keys": [] }))) });
            Self::start_with_keys(issuer_path, discovery_status, keys).await
        }

        async fn start_with_keys(issuer_path: &str, discovery_status: StatusCode, keys: MethodRouter) -> Self {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.expect("bind test server");
            let base = format!("http://{}", listener.local_addr().expect("test server address"));
            let document = serde_json::json!({
                "issuer": format!("{base}{issuer_path}"),
                "authorization_endpoint": format!("{base}/authorize"),
                "jwks_uri": format!("{base}/keys"),
                "response_types_supported": ["code"],
                "subject_types_supported": ["public"],
                "id_token_signing_alg_values_supported": ["RS256"],
            });
            let discovery_requests = Arc::new(AtomicUsize::new(0));
            let counter = discovery_requests.clone();
            let key_requests = Arc::new(AtomicUsize::new(0));
            let key_counter = key_requests.clone();
            let keys = keys.layer(axum::middleware::map_request(move |request: axum::extract::Request| {
                key_counter.fetch_add(1, Ordering::SeqCst);
                std::future::ready(request)
            }));
            let router = Router::new()
                .route(
                    "/.well-known/openid-configuration",
                    get(move || async move {
                        counter.fetch_add(1, Ordering::SeqCst);
                        (discovery_status, Json(document))
                    }),
                )
                .route("/keys", keys);
            tokio::spawn(async move { axum::serve(listener, router).await.expect("serve test provider") });

            Self {
                base,
                discovery_requests,
                key_requests,
            }
        }

        async fn healthy(issuer_path: &str) -> Self {
            Self::start(issuer_path, StatusCode::OK, StatusCode::OK).await
        }

        async fn discover(&self, configured_path: &str) -> Result<CoreProviderMetadata, OidcInitError> {
            let issuer = IssuerUrl::new(format!("{}{configured_path}", self.base)).expect("issuer URL");
            let http_client = oidc_http_client(CONNECT_TIMEOUT, REQUEST_TIMEOUT).expect("HTTP client");
            discover_provider(issuer, &http_client).await
        }

        fn discovery_requests(&self) -> usize {
            self.discovery_requests.load(Ordering::SeqCst)
        }

        fn key_requests(&self) -> usize {
            self.key_requests.load(Ordering::SeqCst)
        }
    }

    /// Accepts connections and keeps them open without ever replying.
    struct SilentListener {
        /// `127.0.0.1:<port>`
        address: String,
        connections: Arc<AtomicUsize>,
    }

    impl SilentListener {
        async fn start() -> Self {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.expect("bind silent listener");
            let address = listener.local_addr().expect("silent listener address").to_string();
            let connections = Arc::new(AtomicUsize::new(0));
            let counter = connections.clone();
            tokio::spawn(async move {
                let mut open = Vec::new();
                loop {
                    let (stream, _) = listener.accept().await.expect("accept connection");
                    counter.fetch_add(1, Ordering::SeqCst);
                    open.push(stream);
                }
            });

            Self { address, connections }
        }

        /// A cell configured to discover from this listener.
        fn cell(&self) -> OidcClientCell {
            OidcClientCell {
                discovery_timeout: SHORT_TIMEOUT,
                ..OidcClientCell::new(config_for(&format!("http://{}", self.address)), "http://localhost:8080".to_string())
            }
        }

        fn connections(&self) -> usize {
            self.connections.load(Ordering::SeqCst)
        }
    }

    /// A limit for requests that are expected to stall.
    const SHORT_TIMEOUT: Duration = Duration::from_millis(200);

    fn config_for(provider_base: &str) -> OidcConfig {
        OidcConfig {
            discovery_url: Some(format!("{provider_base}/.well-known/openid-configuration")),
            client_id: Some("bookboss".to_string()),
            client_secret: Some("secret".to_string()),
            button_label: None,
        }
    }

    /// Fails the test, rather than hanging it, if `future` never finishes.
    async fn finishes<F: Future>(future: F) -> F::Output {
        tokio::time::timeout(Duration::from_secs(5), future).await.expect("finishes within 5 seconds")
    }

    // ─── discover_provider ───────────────────────────────────────────────────

    #[tokio::test]
    async fn discovery_adds_the_slash_the_provider_issuer_has() {
        let provider = FakeProvider::healthy("/").await;

        let metadata = provider.discover("").await.expect("discovery succeeds");

        assert_eq!(metadata.issuer().as_str(), format!("{}/", provider.base));
    }

    #[tokio::test]
    async fn discovery_drops_the_slash_the_provider_issuer_lacks() {
        let provider = FakeProvider::healthy("").await;

        let metadata = provider.discover("/").await.expect("discovery succeeds");

        assert_eq!(metadata.issuer().as_str(), provider.base);
    }

    #[tokio::test]
    async fn discovery_with_an_exact_issuer_makes_one_request() {
        let provider = FakeProvider::healthy("").await;

        provider.discover("").await.expect("discovery succeeds");

        assert_eq!(provider.discovery_requests(), 1);
    }

    #[tokio::test]
    async fn discovery_does_not_retry_a_server_error() {
        let provider = FakeProvider::start("", StatusCode::INTERNAL_SERVER_ERROR, StatusCode::OK).await;

        provider.discover("").await.expect_err("discovery fails");
        assert_eq!(provider.discovery_requests(), 1);
    }

    #[tokio::test]
    async fn discovery_reports_both_errors_for_an_unrelated_issuer() {
        let provider = FakeProvider::healthy("/other").await;
        let base = &provider.base;

        let message = provider.discover("").await.expect_err("discovery fails").to_string();

        assert_eq!(provider.discovery_requests(), 2);
        assert!(message.contains(&format!("(expected `{base}`)")), "{message}");
        assert!(message.contains(&format!("(expected `{base}/`)")), "{message}");
    }

    #[tokio::test]
    async fn discovery_reports_the_key_fetch_failure_of_the_retry() {
        let provider = FakeProvider::start("/", StatusCode::OK, StatusCode::INTERNAL_SERVER_ERROR).await;
        let base = &provider.base;

        let message = provider.discover("").await.expect_err("discovery fails").to_string();

        assert!(message.contains(&format!("(expected `{base}`)")), "{message}");
        // Discovery returned 200, so the 500 is the key set's.
        let retry_failure = format!("retry with issuer `{base}/`: Server returned invalid response: HTTP status code 500");
        assert!(message.contains(&retry_failure), "{message}");
    }

    // ─── Timeouts ────────────────────────────────────────────────────────────

    #[tokio::test]
    async fn ensure_client_records_a_failure_when_the_provider_never_answers() {
        finishes(async {
            let provider = SilentListener::start().await;
            let cell = provider.cell();

            assert!(cell.ensure_client().await.is_none());

            assert!(cell.state.lock().await.failed_since.is_some());
            assert_eq!(provider.connections(), 1);
        })
        .await;
    }

    #[tokio::test]
    async fn concurrent_callers_share_one_stalled_discovery() {
        finishes(async {
            let provider = SilentListener::start().await;
            let cell = provider.cell();

            let clients = <[_; 5]>::from(tokio::join!(
                cell.ensure_client(),
                cell.ensure_client(),
                cell.ensure_client(),
                cell.ensure_client(),
                cell.ensure_client(),
            ));

            assert!(clients.iter().all(Option::is_none));
            assert_eq!(provider.connections(), 1);
        })
        .await;
    }

    #[tokio::test]
    async fn a_call_straight_after_a_timeout_does_not_reconnect() {
        finishes(async {
            let provider = SilentListener::start().await;
            let cell = provider.cell();
            assert!(cell.ensure_client().await.is_none());

            assert!(cell.ensure_client().await.is_none());

            assert_eq!(provider.connections(), 1);
        })
        .await;
    }

    #[tokio::test]
    async fn discovery_timeout_covers_the_slash_retry_and_key_fetch() {
        finishes(async {
            let provider = FakeProvider::start_with_keys("/", StatusCode::OK, get(std::future::pending::<StatusCode>)).await;
            // Leaves plenty of time to reach the key fetch.
            let timeout = Duration::from_secs(1);

            let result = OidcClient::new(&config_for(&provider.base), "http://localhost:8080", timeout).await;

            let message = result.err().expect("discovery fails").to_string();
            assert_eq!(message, "OIDC discovery failed: timed out after 1s");
            assert_eq!(provider.discovery_requests(), 2);
            assert_eq!(provider.key_requests(), 1);
        })
        .await;
    }

    #[tokio::test]
    async fn http_client_limits_the_whole_request() {
        finishes(async {
            let provider = SilentListener::start().await;
            let http_client = oidc_http_client(REQUEST_TIMEOUT, SHORT_TIMEOUT).expect("HTTP client");

            let error = http_client.get(format!("http://{}", provider.address)).send().await.expect_err("request fails");

            assert!(error.is_timeout(), "{error:?}");
        })
        .await;
    }

    #[tokio::test]
    async fn http_client_limits_connecting() {
        finishes(async {
            let provider = SilentListener::start().await;
            let http_client = oidc_http_client(SHORT_TIMEOUT, REQUEST_TIMEOUT).expect("HTTP client");

            // The TLS handshake is part of connecting, and never completes.
            let error = http_client
                .get(format!("https://{}", provider.address))
                .send()
                .await
                .expect_err("request fails");

            assert!(error.is_timeout() && error.is_connect(), "{error:?}");
        })
        .await;
    }

    // ─── OidcClientCell ──────────────────────────────────────────────────────

    #[test]
    fn should_attempt_with_no_prior_failure() {
        assert!(should_attempt(None, Instant::now()));
    }

    #[test]
    fn should_attempt_false_within_cooldown() {
        let since = Instant::now();
        assert!(!should_attempt(Some(since), since + Duration::from_secs(1)));
    }

    #[test]
    fn should_attempt_true_after_cooldown_elapses() {
        let since = Instant::now();
        assert!(should_attempt(Some(since), since + RETRY_COOLDOWN));
    }

    #[tokio::test]
    async fn ensure_client_returns_none_on_invalid_discovery_url() {
        let config = OidcConfig {
            discovery_url: Some("not a valid url".to_string()),
            client_id: Some("bookboss".to_string()),
            client_secret: Some("secret".to_string()),
            button_label: None,
        };
        let cell = OidcClientCell::new(config, "http://localhost:8080".to_string());

        assert!(cell.ensure_client().await.is_none());
    }
}
