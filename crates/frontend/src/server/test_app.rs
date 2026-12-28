//! Test-only app that drives the real server functions through the real session
//! layers.

use std::{
    collections::HashSet,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
};

use axum::{
    Extension, Router,
    body::Body,
    extract::Path,
    http::{Method, Request, StatusCode, header},
    response::Response,
    routing::get,
};
use axum_session::{SessionConfig, SessionLayer, SessionStore};
use axum_session_auth::AuthSessionLayer;
use bb_core::{
    CoreServices, Error, RepositoryError,
    auth::{AuthService, ForcedPasswordChange, NewSession, OidcLoginOutcome, Session},
    types::{Capability, EmailAddress},
    user::{NewUser, OidcIdentity, User, UserId, UserService, UserToken},
};
use dioxus::server::DioxusRouterExt;
use tokio::sync::Notify;
use tower::ServiceExt;

use crate::server::{
    AuthSession, AuthUser, BackendSessionPool,
    session_pool::{auth_config, session_config},
};

/// What `Browser::whoami` returns when nobody is signed in.
pub(crate) const ANONYMOUS: &str = "";

/// Lets a test hold a request open inside its handler.
#[derive(Default)]
pub(crate) struct Gate {
    pub(crate) entered: Notify,
    pub(crate) release: Notify,
}

/// The real server functions and session layers over in-memory SQLite.
pub(crate) struct TestApp {
    router: Router,
    pub(crate) store: SessionStore<BackendSessionPool>,
    pub(crate) services: Arc<CoreServices>,
    pub(crate) gate: Arc<Gate>,
}

impl TestApp {
    /// The password of users added with `add_linked_user`.
    pub(crate) const PASSWORD: &str = "Passw0rd!";

    pub(crate) async fn new() -> Self {
        Self::with_services(|_| {}).await
    }

    /// An app that saves sessions only when production would. The others save
    /// on every response, so that any session left in memory is certain to come
    /// back.
    pub(crate) async fn with_production_session_saving() -> Self {
        Self::build(session_config(), |_| {}).await
    }

    /// An app where `AuthService::delete_by_user_id` and `delete_by_expiry`
    /// always fail. Password changes and user deletion delete sessions in their
    /// own transaction first, so for them only the later `delete_by_user_id`
    /// cleanup is affected. Expiry cleanup has no such earlier delete, so it
    /// removes nothing.
    pub(crate) async fn with_failing_session_cleanup() -> Self {
        Self::with_services(|services| services.auth_service = Arc::new(FailingSessionCleanup(services.auth_service.clone()))).await
    }

    /// An app where the next `UserService::find_by_id` after `fail_next` is set
    /// fails.
    pub(crate) async fn with_failing_user_lookup(fail_next: Arc<AtomicBool>) -> Self {
        Self::with_services(|services| {
            let inner = services.user_service.clone();
            services.user_service = Arc::new(FailingUserLookup { inner, fail_next });
        })
        .await
    }

    async fn with_services(wrap: impl FnOnce(&mut CoreServices)) -> Self {
        Self::build(session_config().with_always_save(true), wrap).await
    }

    async fn build(config: SessionConfig, wrap: impl FnOnce(&mut CoreServices)) -> Self {
        let db = sea_orm::Database::connect("sqlite::memory:").await.unwrap();
        let repository_service = bb_database::create_repository_service(db).await.unwrap();
        let external = bb_core::test_support::default_external_services_builder()
            .repository_service(repository_service)
            .build()
            .unwrap();
        let mut services = bb_core::create_services(external, "test-encryption-secret").unwrap();
        let core_services = Arc::get_mut(&mut services).expect("services are not shared yet");
        wrap(core_services);
        let pool = BackendSessionPool::new(services.clone());
        let store = SessionStore::new(Some(pool.clone()), config).await.unwrap();
        let gate = Arc::new(Gate::default());

        let router = Router::new()
            .register_server_functions()
            .route("/test/login/{id}", get(login))
            .route("/test/whoami", get(whoami))
            .route("/test/held", get(held))
            .with_state(dioxus_server::FullstackState::headless())
            .layer(Extension(services.clone()))
            .layer(Extension(gate.clone()))
            .layer(AuthSessionLayer::<AuthUser, UserId, BackendSessionPool, BackendSessionPool>::new(Some(pool)).with_config(auth_config()))
            .layer(SessionLayer::new(store.clone()));

        Self { router, store, services, gate }
    }

    /// Adds a user who is linked to an SSO identity.
    pub(crate) async fn add_linked_user(&self, username: &str, capabilities: &[Capability]) -> User {
        let email = format!("{username}@example.com");
        let capabilities: HashSet<Capability> = capabilities.iter().copied().collect();
        let user = NewUser::new(username, Self::PASSWORD, &email, capabilities, username, false).unwrap();
        let user = self.services.user_service.add_user(user).await.unwrap();
        let identity = OidcIdentity {
            issuer: "https://idp.example.com".to_owned(),
            subject: username.to_owned(),
        };
        let email = EmailAddress::new(email).unwrap();
        self.services.auth_service.resolve_oidc_login(identity, Some(email)).await.unwrap();
        self.find_user(user.id).await
    }

    /// Adds a user who must change their password when they next log in.
    pub(crate) async fn add_pending_user(&self, username: &str, temporary_password: &str) -> User {
        let email = format!("{username}@example.com");
        let user = NewUser::new(username, temporary_password, &email, HashSet::new(), username, true).unwrap();
        self.services.user_service.add_user(user).await.unwrap()
    }

    pub(crate) async fn find_user(&self, id: UserId) -> User {
        self.services.user_service.find_by_id(id).await.unwrap().unwrap()
    }

    /// Logs in from a new browser, and makes a further request so that the
    /// signed-in session is loaded in memory.
    pub(crate) async fn sign_in(&self, user: &User) -> Browser {
        let mut browser = Browser::default();
        browser.get(self, &format!("/test/login/{}", user.id)).await;
        assert_eq!(browser.whoami(self).await, user.username);
        browser
    }

    pub(crate) async fn session_ids(&self) -> Vec<String> {
        self.services.auth_service.get_ids().await.unwrap()
    }

    /// Whether a session is in the in-memory store.
    pub(crate) fn is_in_memory(&self, session_id: &str) -> bool {
        self.store.verify(session_id.to_owned()).is_ok()
    }
}

/// Passes everything on to the real service, except `delete_by_user_id`
/// and `delete_by_expiry`.
struct FailingSessionCleanup(Arc<dyn AuthService>);

#[async_trait::async_trait]
impl AuthService for FailingSessionCleanup {
    async fn count(&self) -> Result<i64, Error> {
        self.0.count().await
    }

    async fn store(&self, session: NewSession) -> Result<Session, Error> {
        self.0.store(session).await
    }

    async fn load(&self, id: &str) -> Result<Option<Session>, Error> {
        self.0.load(id).await
    }

    async fn delete_by_id(&self, id: &str) -> Result<(), Error> {
        self.0.delete_by_id(id).await
    }

    async fn exists(&self, id: &str) -> Result<bool, Error> {
        self.0.exists(id).await
    }

    async fn delete_by_expiry(&self) -> Result<Vec<String>, Error> {
        Err(Error::RepositoryError(RepositoryError::Database("db error".to_owned())))
    }

    async fn delete_by_user_id(&self, _user_id: UserId) -> Result<Vec<String>, Error> {
        Err(Error::RepositoryError(RepositoryError::Database("db error".to_owned())))
    }

    async fn delete_all(&self) -> Result<(), Error> {
        self.0.delete_all().await
    }

    async fn get_ids(&self) -> Result<Vec<String>, Error> {
        self.0.get_ids().await
    }

    async fn is_valid_login(&self, username: &str, password: &str) -> Result<Option<User>, Error> {
        self.0.is_valid_login(username, password).await
    }

    async fn complete_forced_password_change(&self, username: &str, current_password: &str, new_password: &str) -> Result<ForcedPasswordChange, Error> {
        self.0.complete_forced_password_change(username, current_password, new_password).await
    }

    async fn resolve_oidc_login(&self, identity: OidcIdentity, email: Option<EmailAddress>) -> Result<OidcLoginOutcome, Error> {
        self.0.resolve_oidc_login(identity, email).await
    }
}

/// Passes everything on to the real service, except that `find_by_id` fails
/// once each time `fail_next` is set.
struct FailingUserLookup {
    inner: Arc<dyn UserService>,
    fail_next: Arc<AtomicBool>,
}

#[async_trait::async_trait]
impl UserService for FailingUserLookup {
    async fn add_user(&self, user: NewUser) -> Result<User, Error> {
        self.inner.add_user(user).await
    }

    async fn update_user(&self, user: User) -> Result<User, Error> {
        self.inner.update_user(user).await
    }

    async fn update_user_and_end_sessions(&self, user: User) -> Result<Vec<String>, Error> {
        self.inner.update_user_and_end_sessions(user).await
    }

    async fn list_users(&self, start_id: Option<UserId>, page_size: Option<u64>) -> Result<Vec<User>, Error> {
        self.inner.list_users(start_id, page_size).await
    }

    async fn delete_user(&self, id: UserId) -> Result<Vec<String>, Error> {
        self.inner.delete_user(id).await
    }

    async fn find_by_id(&self, id: UserId) -> Result<Option<User>, Error> {
        if self.fail_next.swap(false, Ordering::SeqCst) {
            return Err(Error::RepositoryError(RepositoryError::Database("db error".to_owned())));
        }
        self.inner.find_by_id(id).await
    }

    async fn find_by_token(&self, token: UserToken) -> Result<Option<User>, Error> {
        self.inner.find_by_token(token).await
    }

    async fn find_by_username(&self, username: &str) -> Result<Option<User>, Error> {
        self.inner.find_by_username(username).await
    }

    async fn clear_oidc_identity(&self, id: UserId) -> Result<Vec<String>, Error> {
        self.inner.clear_oidc_identity(id).await
    }
}

async fn login(Extension(auth_session): Extension<AuthSession>, Path(id): Path<UserId>) {
    auth_session.login_user(id);
}

async fn whoami(Extension(auth_session): Extension<AuthSession>) -> String {
    auth_session.current_user.map(|u| u.username).unwrap_or_default()
}

async fn held(Extension(gate): Extension<Arc<Gate>>) {
    gate.entered.notify_one();
    gate.release.notified().await;
}

/// A client that keeps its cookies between requests.
#[derive(Clone, Default)]
pub(crate) struct Browser {
    cookies: Vec<(String, String)>,
}

impl Browser {
    /// Sends a request that must succeed, and returns the response body.
    async fn send(&mut self, app: &TestApp, request: axum::http::request::Builder, body: Body) -> String {
        let (status, body) = self.try_send(app, request, body).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        body
    }

    async fn try_send(&mut self, app: &TestApp, request: axum::http::request::Builder, body: Body) -> (StatusCode, String) {
        let cookies: Vec<String> = self.cookies.iter().map(|(name, value)| format!("{name}={value}")).collect();
        let request: Request<Body> = request.header(header::COOKIE, cookies.join("; ")).body(body).unwrap();
        let response: Response = app.router.clone().oneshot(request).await.unwrap();
        for cookie in response.headers().get_all(header::SET_COOKIE) {
            let (name, value) = cookie.to_str().unwrap().split(';').next().unwrap().split_once('=').unwrap();
            self.cookies.retain(|(n, _)| n != name);
            self.cookies.push((name.to_owned(), value.to_owned()));
        }
        let status = response.status();
        let body = axum::body::to_bytes(response.into_body(), usize::MAX).await.unwrap();
        (status, String::from_utf8(body.to_vec()).unwrap())
    }

    pub(crate) async fn get(&mut self, app: &TestApp, path: &str) -> String {
        self.send(app, Request::get(path), Body::empty()).await
    }

    pub(crate) async fn whoami(&mut self, app: &TestApp) -> String {
        self.get(app, "/test/whoami").await
    }

    /// Calls a server function with a JSON body.
    pub(crate) async fn call(&mut self, app: &TestApp, method: Method, path: &str, args: &serde_json::Value) -> (StatusCode, String) {
        let request = Request::builder().method(method).uri(path).header(header::CONTENT_TYPE, "application/json");
        self.try_send(app, request, Body::from(args.to_string())).await
    }

    /// Calls the `admin_clear_user_sso` server function.
    pub(crate) async fn clear_sso(&mut self, app: &TestApp, target: &User) -> bool {
        let request = Request::post("/api/v1/admin/users/clear-sso").header(header::CONTENT_TYPE, "application/json");
        let body = format!(r#"{{"token":"{}"}}"#, UserToken::new(target.id));
        self.send(app, request, Body::from(body)).await.parse().unwrap()
    }
}
