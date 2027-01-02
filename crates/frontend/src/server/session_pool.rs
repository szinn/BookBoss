use std::{fmt::Debug, sync::Arc};

use axum::{
    Router,
    extract::Request,
    http::StatusCode,
    middleware::{Next, from_fn},
    response::{IntoResponse, Response},
};
use axum_session::{DatabaseError, DatabasePool, Session, SessionConfig, SessionLayer, SessionStore};
use axum_session_auth::{AuthConfig, AuthSessionLayer, HasPermission};
use bb_core::{CoreServices, auth::NewSession, types::Capability, user::UserId};
use chrono::DateTime;
use time::Duration;

use crate::server::AuthUser;

#[derive(Clone)]
pub(crate) struct BackendSessionPool {
    pub(crate) core_services: Arc<CoreServices>,
}

impl BackendSessionPool {
    pub(crate) fn new(core_services: Arc<CoreServices>) -> Self {
        Self { core_services }
    }
}

impl Debug for BackendSessionPool {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("BackendSessionPool").finish()
    }
}

/// Key under which `axum_session_auth` keeps the logged-in user's ID. Set on
/// the `AuthConfig` by `auth_config`, so that `session_user_id` finds it.
const SESSION_USER_ID_KEY: &str = "user_auth_session_id";

/// Marks the empty session that stands in for one that failed to load. Only
/// `load` sets it, and `store` refuses to save it.
const LOAD_FAILED_KEY: &str = "bookboss_load_failed";

/// The response to a request whose session failed to load.
const LOAD_FAILED_MESSAGE: &str = "BookBoss can't reach its database right now. Please try again in a moment.";

/// How long a session lasts after it was last saved. Must stay longer than the
/// 60 minutes `axum_session` keeps an idle session in memory: it checks the
/// expiry of a session in memory only once the session has been idle that long.
const DEFAULT_EXPIRATION_DURATION: Duration = Duration::days(7);

/// The `SessionStore` configuration.
pub(crate) fn session_config() -> SessionConfig {
    SessionConfig::default().with_lifetime(DEFAULT_EXPIRATION_DURATION)
}

/// The `AuthSessionLayer` configuration.
///
/// The user cache is off: it would keep a signed-in user's permissions for six
/// hours, renewed by every request, so that a demoted or deleted user kept
/// their old access while active. It would remember a failed lookup too.
fn auth_config() -> AuthConfig<UserId> {
    AuthConfig::default().with_session_id(SESSION_USER_ID_KEY).set_cache(false)
}

/// Adds the session layers to `router`. A request passes `SessionLayer` first,
/// then `refuse_failed_load`, then `AuthSessionLayer`.
pub(crate) fn with_session_layers(router: Router, store: SessionStore<BackendSessionPool>) -> Router {
    let auth_layer = AuthSessionLayer::<AuthUser, UserId, BackendSessionPool, BackendSessionPool>::new(store.client.clone()).with_config(auth_config());
    // The layer added last runs first.
    router.layer(auth_layer).layer(from_fn(refuse_failed_load)).layer(SessionLayer::new(store))
}

/// Answers 503 if the session failed to load. The stand-in is removed from
/// memory, so `SessionLayer` has nothing to save and the next request loads the
/// session again.
///
/// A session missing from memory is refused too: `SessionLayer` has just put it
/// there, so a parallel request has removed it, usually after a failed load.
/// The handler would see nobody signed in, and signing in would do nothing.
/// Signing out would still work, because it also deletes the stored session.
async fn refuse_failed_load(session: Session<BackendSessionPool>, request: Request, next: Next) -> Response {
    if session.get::<bool>(LOAD_FAILED_KEY).is_some() {
        // The only error is that a parallel request has already removed it.
        let _ = session.get_store().force_memory_remove_session(session.get_session_id());
    } else if session.data_exists() {
        // Checked after the marker, which also reads as absent when the session
        // is missing. The other way round, a session removed in between would
        // pass.
        return next.run(request).await;
    }
    (StatusCode::SERVICE_UNAVAILABLE, LOAD_FAILED_MESSAGE).into_response()
}

/// The serialized empty session that stands in for one that failed to load.
fn failed_load_session() -> String {
    // Each value in `data` is itself a JSON-encoded string.
    serde_json::json!({ "data": { LOAD_FAILED_KEY: "true" }, "longterm": false }).to_string()
}

/// Whether serialized session data is the stand-in for a failed load.
fn is_failed_load(session: &str) -> bool {
    serde_json::from_str::<serde_json::Value>(session).is_ok_and(|session| session["data"].get(LOAD_FAILED_KEY).is_some())
}

/// Reads the logged-in user's ID from serialized session data. Returns `None`
/// for anonymous sessions and for data that cannot be read.
fn session_user_id(session: &str) -> Option<UserId> {
    let session: serde_json::Value = serde_json::from_str(session).ok()?;
    // Each value in `data` is itself a JSON-encoded string.
    let user_id: UserId = serde_json::from_str(session["data"][SESSION_USER_ID_KEY].as_str()?).ok()?;
    // The default ID stands for the anonymous user.
    (user_id != UserId::default()).then_some(user_id)
}

pub(crate) type AuthSession = axum_session_auth::AuthSession<AuthUser, UserId, BackendSessionPool, BackendSessionPool>;

#[async_trait::async_trait]
impl DatabasePool for BackendSessionPool {
    async fn initiate(&self, _table_name: &str) -> Result<(), DatabaseError> {
        Ok(())
    }

    async fn count(&self, _table_name: &str) -> Result<i64, DatabaseError> {
        self.core_services
            .auth_service
            .count()
            .await
            .map_err(|e| DatabaseError::GenericSelectError(e.to_string()))
    }

    async fn store(&self, id: &str, session: &str, expires: i64, _table_name: &str) -> Result<(), DatabaseError> {
        // A parallel request can find the stand-in before it is removed.
        if is_failed_load(session) {
            return Err(DatabaseError::GenericInsertError("the session failed to load".to_owned()));
        }
        let expires_at = DateTime::from_timestamp(expires, 0).ok_or_else(|| DatabaseError::GenericInsertError(format!("invalid timestamp: {expires}")))?;
        let new_session = NewSession::new(id, session, expires_at)
            .map_err(|e| DatabaseError::GenericInsertError(e.to_string()))?
            .with_user_id(session_user_id(session));
        self.core_services
            .auth_service
            .store(new_session)
            .await
            .map(|_| ())
            .map_err(|e| DatabaseError::GenericInsertError(e.to_string()))
    }

    async fn load(&self, id: &str, _table_name: &str) -> Result<Option<String>, DatabaseError> {
        // `axum_session` treats an error like a session that doesn't exist: it
        // would replace the saved session with an empty one.
        match self.core_services.auth_service.load(id).await {
            Ok(session) => Ok(session.map(|s| s.session)),
            Err(e) => {
                tracing::error!(error = %e, "Couldn't load a session");
                Ok(Some(failed_load_session()))
            }
        }
    }

    async fn delete_one_by_id(&self, id: &str, _table_name: &str) -> Result<(), DatabaseError> {
        self.core_services
            .auth_service
            .delete_by_id(id)
            .await
            .map_err(|e| DatabaseError::GenericDeleteError(e.to_string()))
    }

    async fn exists(&self, id: &str, _table_name: &str) -> Result<bool, DatabaseError> {
        self.core_services
            .auth_service
            .exists(id)
            .await
            .map_err(|e| DatabaseError::GenericSelectError(e.to_string()))
    }

    async fn delete_by_expiry(&self, _table_name: &str) -> Result<Vec<String>, DatabaseError> {
        // An error would end `axum_session`'s cleanup loop, and its memory
        // cleanup with it, until the server restarts. The IDs it would get back
        // are only used by its `key-store` feature, which is off.
        match self.core_services.auth_service.delete_by_expiry().await {
            Ok(ids) => Ok(ids),
            Err(e) => {
                tracing::error!(error = %e, "Couldn't delete expired sessions, will try again later");
                Ok(Vec::new())
            }
        }
    }

    async fn delete_all(&self, _table_name: &str) -> Result<(), DatabaseError> {
        self.core_services
            .auth_service
            .delete_all()
            .await
            .map_err(|e| DatabaseError::GenericDeleteError(e.to_string()))
    }

    async fn get_ids(&self, _table_name: &str) -> Result<Vec<String>, DatabaseError> {
        self.core_services
            .auth_service
            .get_ids()
            .await
            .map_err(|e| DatabaseError::GenericSelectError(e.to_string()))
    }

    fn auto_handles_expiry(&self) -> bool {
        false
    }
}

#[async_trait::async_trait]
impl HasPermission<BackendSessionPool> for AuthUser {
    #[allow(clippy::ref_option_ref, reason = "signature required by axum_session_auth::HasPermission trait")]
    async fn has(&self, perm: &str, _pool: &Option<&BackendSessionPool>) -> bool {
        self.permissions.contains(Capability::SuperAdmin.as_str())
            || self.permissions.contains(perm)
            || (perm != Capability::SuperAdmin.as_str() && self.permissions.contains(Capability::Admin.as_str()))
    }
}

#[cfg(test)]
mod tests {
    use std::sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    };

    use axum::{
        Router,
        body::Body,
        extract::Request,
        http::{Method, StatusCode},
        middleware::{Next, from_fn},
        routing::get,
    };
    use axum_session::{DatabasePool, Session, SessionLayer};
    use bb_core::{types::Capability, user::User};
    use chrono::{Duration, Utc};
    use serde_json::json;
    use tokio::task::JoinSet;
    use tower::ServiceExt;

    use super::{BackendSessionPool, refuse_failed_load, session_config, session_user_id};
    use crate::server::{
        captured_log::{capture_log, capture_log_all_threads},
        test_app::{ANONYMOUS, Browser, SessionFaults, TestApp},
    };

    /// Calls the admin user-list server function.
    async fn list_users(browser: &mut Browser, app: &TestApp) -> (StatusCode, String) {
        browser.call(app, Method::POST, "/api/v1/admin/users/list", &json!({})).await
    }

    async fn set_capabilities(app: &TestApp, user: &User, capabilities: &[Capability]) {
        let mut user = app.find_user(user.id).await;
        user.capabilities = capabilities.iter().copied().collect();
        app.services.user_service.update_user(user).await.unwrap();
    }

    #[tokio::test]
    async fn demoted_admin_is_refused_but_still_signed_in() {
        let app = TestApp::new().await;
        let admin = app.add_linked_user("admin", &[Capability::Admin]).await;
        let mut browser = app.sign_in(&admin).await;
        let (status, body) = list_users(&mut browser, &app).await;
        assert_eq!(status, StatusCode::OK, "{body}");

        set_capabilities(&app, &admin, &[]).await;

        let (status, body) = list_users(&mut browser, &app).await;
        assert_ne!(status, StatusCode::OK, "{body}");
        assert!(body.contains("Insufficient permissions"), "{body}");
        assert_eq!(browser.whoami(&app).await, "admin");
    }

    #[tokio::test]
    async fn promoted_user_is_allowed() {
        let app = TestApp::new().await;
        let bob = app.add_linked_user("bob", &[]).await;
        let mut browser = app.sign_in(&bob).await;
        let (status, body) = list_users(&mut browser, &app).await;
        assert_ne!(status, StatusCode::OK, "{body}");

        set_capabilities(&app, &bob, &[Capability::Admin]).await;

        let (status, body) = list_users(&mut browser, &app).await;
        assert_eq!(status, StatusCode::OK, "{body}");
    }

    #[tokio::test]
    async fn user_whose_row_is_gone_is_anonymous() {
        let app = TestApp::new().await;
        let bob = app.add_linked_user("bob", &[]).await;
        let mut browser = app.sign_in(&bob).await;

        app.services.user_service.delete_user(bob.id).await.unwrap();

        assert_eq!(browser.whoami(&app).await, ANONYMOUS);
    }

    #[tokio::test]
    async fn failed_user_lookup_is_not_remembered() {
        let fail_next = Arc::new(AtomicBool::new(false));
        let app = TestApp::with_failing_user_lookup(fail_next.clone()).await;
        let bob = app.add_linked_user("bob", &[]).await;
        let mut browser = app.sign_in(&bob).await;

        fail_next.store(true, Ordering::SeqCst);

        assert_eq!(browser.whoami(&app).await, ANONYMOUS);
        assert_eq!(browser.whoami(&app).await, "bob");
    }

    #[tokio::test]
    async fn expired_session_is_anonymous() {
        let app = TestApp::with_production_session_saving().await;
        let bob = app.add_linked_user("bob", &[]).await;
        let (mut browser, _) = app.sign_in_and_expire(&bob).await;

        assert_eq!(browser.whoami(&app).await, ANONYMOUS);
        assert_eq!(browser.whoami(&app).await, ANONYMOUS);
        assert!(
            app.services.auth_service.delete_by_user_id(bob.id).await.unwrap().is_empty(),
            "the row must no longer belong to the user"
        );
    }

    #[tokio::test]
    async fn signing_in_with_an_expired_session_gives_a_new_id() {
        let app = TestApp::with_production_session_saving().await;
        let bob = app.add_linked_user("bob", &[]).await;
        let (mut browser, expired_id) = app.sign_in_and_expire(&bob).await;

        browser.get(&app, &format!("/test/login/{}", bob.id)).await;

        assert_eq!(browser.whoami(&app).await, "bob");
        let ids = app.services.auth_service.delete_by_user_id(bob.id).await.unwrap();
        assert_eq!(ids.len(), 1);
        assert_ne!(ids[0], expired_id);
    }

    /// An error would end `axum_session`'s cleanup loop until the next restart.
    #[tokio::test]
    async fn failed_expiry_cleanup_is_logged_and_reported_as_nothing_deleted() {
        let app = TestApp::with_failing_session_cleanup().await;
        let bob = app.add_linked_user("bob", &[]).await;
        app.sign_in(&bob).await;
        let id = app.session_ids().await.remove(0);
        let pool = BackendSessionPool::new(app.services.clone());

        let (log, guard) = capture_log();
        let deleted = pool.delete_by_expiry("sessions").await;
        drop(guard);

        assert_eq!(deleted.unwrap(), Vec::<String>::new());
        let log = log.text();
        assert_eq!(log.lines().count(), 1, "{log}");
        assert!(log.contains("ERROR"), "{log}");
        assert!(log.contains("Couldn't delete expired sessions, will try again later"), "{log}");
        assert!(log.contains("db error"), "{log}");
        assert!(!log.contains(&id), "the log holds a session ID");
    }

    const UNAVAILABLE: &str = "BookBoss can't reach its database right now. Please try again in a moment.";

    /// Signs `user` in, then leaves the session as it would be after a restart:
    /// saved, but not in memory. Returns the browser, the session's ID and its
    /// saved data.
    async fn sign_in_and_restart(app: &TestApp, user: &User) -> (Browser, String, String) {
        let browser = app.sign_in(user).await;
        let id = app.session_ids().await.remove(0);
        app.store.force_memory_remove_session(id.clone()).unwrap();
        let saved = app.services.auth_service.load(&id).await.unwrap().unwrap().session;
        assert_eq!(session_user_id(&saved), Some(user.id));
        (browser, id, saved)
    }

    /// Asserts that `id` is the only saved session and that it holds `saved`.
    async fn assert_saved_session(app: &TestApp, id: &str, saved: &str) {
        assert!(app.session_ids().await == [id], "there must be one saved session, with the same ID");
        assert_eq!(app.services.auth_service.load(id).await.unwrap().unwrap().session, saved);
    }

    async fn assert_unavailable(browser: &mut Browser, app: &TestApp, path: &str) {
        let (status, body) = browser.try_get(app, path).await;
        assert_eq!((status, body.as_str()), (StatusCode::SERVICE_UNAVAILABLE, UNAVAILABLE));
    }

    #[tokio::test]
    async fn failed_load_answers_503_and_keeps_the_session() {
        let faults = Arc::new(SessionFaults::default());
        let app = TestApp::with_session_faults(session_config(), faults.clone()).await;
        let bob = app.add_linked_user("bob", &[]).await;
        let (mut browser, id, saved) = sign_in_and_restart(&app, &bob).await;

        faults.loads.store(1, Ordering::SeqCst);

        assert_unavailable(&mut browser, &app, "/test/whoami").await;
        assert!(!app.is_in_memory(&id));
        assert_saved_session(&app, &id, &saved).await;
        assert_eq!(browser.whoami(&app).await, "bob");
        assert_saved_session(&app, &id, &saved).await;
    }

    /// `axum_session` saves a session again once 10 seconds have passed since
    /// it last tried to. It reads the system clock, which a test can't move, so
    /// this shortens the interval instead.
    #[tokio::test]
    async fn failed_load_and_save_keep_the_session_when_the_next_save_is_due() {
        let faults = Arc::new(SessionFaults::default());
        let config = session_config().with_db_update_interval(time::Duration::ZERO);
        let app = TestApp::with_session_faults(config, faults.clone()).await;
        let bob = app.add_linked_user("bob", &[]).await;
        let (mut browser, id, saved) = sign_in_and_restart(&app, &bob).await;

        faults.loads.store(1, Ordering::SeqCst);
        faults.saves.store(true, Ordering::SeqCst);
        let first = browser.try_get(&app, "/test/whoami").await;
        faults.saves.store(false, Ordering::SeqCst);
        let second = browser.try_get(&app, "/test/whoami").await;

        assert_saved_session(&app, &id, &saved).await;
        assert_eq!(first, (StatusCode::SERVICE_UNAVAILABLE, UNAVAILABLE.to_owned()));
        assert_eq!(second, (StatusCode::OK, "bob".to_owned()));
    }

    #[tokio::test]
    async fn signing_in_during_a_failed_load_answers_503_and_keeps_the_session() {
        let faults = Arc::new(SessionFaults::default());
        let app = TestApp::with_session_faults(session_config(), faults.clone()).await;
        let bob = app.add_linked_user("bob", &[]).await;
        let alice = app.add_linked_user("alice", &[]).await;
        let (mut browser, id, saved) = sign_in_and_restart(&app, &bob).await;

        faults.loads.store(1, Ordering::SeqCst);

        assert_unavailable(&mut browser, &app, &format!("/test/login/{}", alice.id)).await;
        assert_saved_session(&app, &id, &saved).await;
        assert_eq!(browser.whoami(&app).await, "bob");
    }

    /// Which requests overlap differs from round to round, but no order may
    /// change the saved session.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn parallel_requests_with_failed_loads_keep_the_session() {
        const ROUNDS: usize = 50;
        const REQUESTS: usize = 12;

        let faults = Arc::new(SessionFaults::default());
        let app = Arc::new(TestApp::with_session_faults(session_config(), faults.clone()).await);
        let bob = app.add_linked_user("bob", &[]).await;
        let (browser, id, saved) = sign_in_and_restart(&app, &bob).await;

        for _ in 0..ROUNDS {
            faults.loads.store(3, Ordering::SeqCst);
            let mut requests = JoinSet::new();
            for _ in 0..REQUESTS {
                let (app, mut browser) = (app.clone(), browser.clone());
                requests.spawn(async move { browser.try_get(&app, "/test/whoami").await });
            }
            requests.join_all().await;
            faults.loads.store(0, Ordering::SeqCst);

            assert_saved_session(&app, &id, &saved).await;
            assert_eq!(browser.clone().whoami(&app).await, "bob");
            app.store.force_memory_remove_session(id.clone()).unwrap();
        }
    }

    /// A parallel request can find the stand-in for a session that failed to
    /// load, and try to save it.
    #[tokio::test]
    async fn stand_in_for_a_failed_load_is_never_saved() {
        let faults = Arc::new(SessionFaults::default());
        let app = TestApp::with_session_faults(session_config(), faults.clone()).await;
        let bob = app.add_linked_user("bob", &[]).await;
        let (_, id, saved) = sign_in_and_restart(&app, &bob).await;
        let pool = BackendSessionPool::new(app.services.clone());

        faults.loads.store(1, Ordering::SeqCst);
        let stand_in = pool.load(&id, "sessions").await.unwrap().unwrap();

        let expires = (Utc::now() + Duration::days(1)).timestamp();
        assert!(pool.store(&id, &stand_in, expires, "sessions").await.is_err());
        assert_saved_session(&app, &id, &saved).await;
    }

    /// When two loads fail together, one request can remove the stand-in that
    /// both share before the other looks at it.
    #[tokio::test]
    async fn session_missing_from_memory_answers_503_without_running_the_handler() {
        async fn evict(session: Session<BackendSessionPool>, request: Request, next: Next) -> axum::response::Response {
            session.get_store().force_memory_remove_session(session.get_session_id()).unwrap();
            next.run(request).await
        }

        let app = TestApp::with_production_session_saving().await;
        let handler_ran = Arc::new(AtomicBool::new(false));
        let ran = handler_ran.clone();
        let router = Router::new()
            .route("/", get(move || async move { ran.store(true, Ordering::SeqCst) }))
            .layer(from_fn(refuse_failed_load))
            .layer(from_fn(evict))
            .layer(SessionLayer::new(app.store.clone()));

        let response = router.oneshot(Request::get("/").body(Body::empty()).unwrap()).await.unwrap();

        let status = response.status();
        let body = axum::body::to_bytes(response.into_body(), usize::MAX).await.unwrap();
        assert_eq!((status, str::from_utf8(&body).unwrap()), (StatusCode::SERVICE_UNAVAILABLE, UNAVAILABLE));
        assert!(!handler_ran.load(Ordering::SeqCst));
    }

    #[tokio::test]
    async fn failed_load_is_logged_once_without_the_session_id() {
        let faults = Arc::new(SessionFaults::default());
        let app = TestApp::with_session_faults(session_config(), faults.clone()).await;
        let bob = app.add_linked_user("bob", &[]).await;
        let (mut browser, id, _) = sign_in_and_restart(&app, &bob).await;

        faults.loads.store(1, Ordering::SeqCst);
        let (log, guard) = capture_log();
        browser.try_get(&app, "/test/whoami").await;
        drop(guard);

        let log = log.text();
        assert!(!log.contains(&id), "the log holds a session ID");
        let errors: Vec<&str> = log.lines().filter(|line| line.contains("ERROR")).collect();
        assert_eq!(errors.len(), 1, "{log}");
        assert!(errors[0].contains("Couldn't load a session"), "{log}");
        assert!(errors[0].contains("db error"), "{log}");
    }

    #[tokio::test]
    async fn request_without_a_session_works_while_loads_fail() {
        let faults = Arc::new(SessionFaults::default());
        let app = TestApp::with_session_faults(session_config(), faults.clone()).await;
        let bob = app.add_linked_user("bob", &[]).await;

        faults.loads.store(usize::MAX, Ordering::SeqCst);

        assert_eq!(Browser::default().whoami(&app).await, ANONYMOUS);
        app.sign_in(&bob).await;
    }

    async fn sign_out(browser: &mut Browser, app: &TestApp) -> (StatusCode, String) {
        browser.call(app, Method::PUT, "/api/v1/logout", &json!({})).await
    }

    /// Asserts that the session in `old`'s cookie is no longer saved, and that
    /// the cookie is anonymous, also once nothing is left in memory.
    async fn assert_ended(app: &TestApp, old: &Browser) {
        let id = old.session_id().to_owned();
        // Checked before any request, which could save over the session.
        assert!(!app.session_ids().await.contains(&id), "the session is still saved");
        assert_eq!(old.clone().whoami(app).await, ANONYMOUS);
        // The error only says that it wasn't in memory.
        let _ = app.store.force_memory_remove_session(id);
        assert_eq!(old.clone().whoami(app).await, ANONYMOUS);
    }

    /// An app that saves on every response, so that any session left in memory
    /// is certain to come back, with Bob signed in.
    async fn signed_in_with_faults() -> (TestApp, Arc<SessionFaults>, Browser) {
        let faults = Arc::new(SessionFaults::default());
        let app = TestApp::with_session_faults(session_config().with_always_save(true), faults.clone()).await;
        let bob = app.add_linked_user("bob", &[]).await;
        let browser = app.sign_in(&bob).await;
        (app, faults, browser)
    }

    #[tokio::test]
    async fn signing_out_gives_a_new_cookie_and_ends_the_old_session() {
        let (app, _, mut browser) = signed_in_with_faults().await;
        let old = browser.clone();

        let (status, body) = sign_out(&mut browser, &app).await;

        assert_eq!(status, StatusCode::OK, "{body}");
        assert!(browser.session_id() != old.session_id(), "the session ID must change");
        assert_ended(&app, &old).await;
        assert_eq!(browser.whoami(&app).await, ANONYMOUS);
    }

    #[tokio::test]
    async fn signing_out_ends_a_session_that_is_gone_from_memory() {
        let (app, _, mut browser) = signed_in_with_faults().await;
        let old = browser.clone();
        app.lose_next_session.store(true, Ordering::SeqCst);

        let (status, body) = sign_out(&mut browser, &app).await;

        assert_eq!(status, StatusCode::OK, "{body}");
        assert_ended(&app, &old).await;
    }

    #[tokio::test]
    async fn failing_to_end_a_session_that_is_gone_from_memory_is_an_error() {
        let (app, faults, mut browser) = signed_in_with_faults().await;
        let old = browser.clone();
        faults.deletes.store(true, Ordering::SeqCst);
        app.lose_next_session.store(true, Ordering::SeqCst);
        let log = capture_log_all_threads();

        let (status, body) = sign_out(&mut browser, &app).await;

        assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR, "{body}");
        assert!(!body.contains(old.session_id()), "the response holds a session ID");
        let log = log.text();
        assert!(!log.contains(old.session_id()), "the log holds a session ID");
        let errors: Vec<&str> = log.lines().filter(|line| line.contains("ERROR")).collect();
        assert_eq!(errors.len(), 1, "{log}");
        assert!(errors[0].contains("Couldn't delete the stored session of a user who signed out"), "{log}");
        assert!(errors[0].contains("db error"), "{log}");
        // Still signed in, so trying again must work.
        faults.deletes.store(false, Ordering::SeqCst);
        assert_eq!(browser.whoami(&app).await, "bob");
        let (status, body) = sign_out(&mut browser, &app).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_ended(&app, &old).await;
    }

    /// Here `SessionLayer` also tries to delete the session, after `logout` has
    /// returned its error.
    #[tokio::test]
    async fn failing_to_end_a_session_in_memory_is_an_error_and_can_be_repeated() {
        let (app, faults, mut browser) = signed_in_with_faults().await;
        let old = browser.clone();
        faults.deletes.store(true, Ordering::SeqCst);

        let (status, body) = sign_out(&mut browser, &app).await;

        assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR, "{body}");
        assert!(!body.contains(old.session_id()), "the response holds a session ID");
        faults.deletes.store(false, Ordering::SeqCst);
        let (status, body) = sign_out(&mut browser, &app).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_ended(&app, &old).await;
    }

    #[test]
    fn session_user_id_reads_signed_in_user() {
        assert_eq!(
            session_user_id(r#"{"data":{"other":"\"x\"","user_auth_session_id":"42"},"longterm":false}"#),
            Some(42)
        );
    }

    #[test]
    fn session_user_id_is_none_when_anonymous() {
        assert_eq!(session_user_id(r#"{"data":{},"longterm":false}"#), None);
        // ID 0 is how `AuthConfig` and `AuthUser` represent the anonymous user.
        assert_eq!(session_user_id(r#"{"data":{"user_auth_session_id":"0"},"longterm":false}"#), None);
    }

    #[test]
    fn session_user_id_is_none_when_unreadable() {
        assert_eq!(session_user_id(""), None);
        assert_eq!(session_user_id("not json"), None);
        assert_eq!(session_user_id(r#"{"longterm":false}"#), None);
        assert_eq!(session_user_id(r#"{"data":{"user_auth_session_id":"\"alice\""}}"#), None);
        assert_eq!(session_user_id(r#"{"data":{"user_auth_session_id":""}}"#), None);
    }
}
