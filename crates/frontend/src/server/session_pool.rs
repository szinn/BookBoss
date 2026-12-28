use std::{fmt::Debug, sync::Arc};

use axum_session::{DatabaseError, DatabasePool, SessionConfig};
use axum_session_auth::{AuthConfig, HasPermission};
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
pub(crate) fn auth_config() -> AuthConfig<UserId> {
    AuthConfig::default().with_session_id(SESSION_USER_ID_KEY).set_cache(false)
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
        self.core_services
            .auth_service
            .load(id)
            .await
            .map(|opt| opt.map(|s| s.session))
            .map_err(|e| DatabaseError::GenericSelectError(e.to_string()))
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
    use std::{
        io,
        sync::{
            Arc, Mutex,
            atomic::{AtomicBool, Ordering},
        },
    };

    use axum::http::{Method, StatusCode};
    use axum_session::DatabasePool;
    use bb_core::{auth::NewSession, types::Capability, user::User};
    use chrono::{Duration, Utc};
    use serde_json::json;

    use super::{BackendSessionPool, session_user_id};
    use crate::server::test_app::{ANONYMOUS, Browser, TestApp};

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

    /// Signs `user` in, then leaves the session as it would be after a restart
    /// that follows its expiry: the row's date has passed and nothing is in
    /// memory. Returns the browser and the session's ID.
    async fn sign_in_and_expire(app: &TestApp, user: &User) -> (Browser, String) {
        let browser = app.sign_in(user).await;
        let id = app.session_ids().await.remove(0);
        let session = app.services.auth_service.load(&id).await.unwrap().unwrap();
        let expired = NewSession::new(&id, session.session, Utc::now() - Duration::days(1))
            .unwrap()
            .with_user_id(Some(user.id));
        app.services.auth_service.store(expired).await.unwrap();
        app.store.force_memory_remove_session(id.clone()).unwrap();
        (browser, id)
    }

    #[tokio::test]
    async fn expired_session_is_anonymous() {
        let app = TestApp::with_production_session_saving().await;
        let bob = app.add_linked_user("bob", &[]).await;
        let (mut browser, _) = sign_in_and_expire(&app, &bob).await;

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
        let (mut browser, expired_id) = sign_in_and_expire(&app, &bob).await;

        browser.get(&app, &format!("/test/login/{}", bob.id)).await;

        assert_eq!(browser.whoami(&app).await, "bob");
        let ids = app.services.auth_service.delete_by_user_id(bob.id).await.unwrap();
        assert_eq!(ids.len(), 1);
        assert_ne!(ids[0], expired_id);
    }

    /// Collects what is logged while it is the writer of a subscriber.
    #[derive(Clone, Default)]
    struct Log(Arc<Mutex<Vec<u8>>>);

    impl io::Write for Log {
        fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
            self.0.lock().unwrap().write(buf)
        }

        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    /// An error would end `axum_session`'s cleanup loop until the next restart.
    #[tokio::test]
    async fn failed_expiry_cleanup_is_logged_and_reported_as_nothing_deleted() {
        let app = TestApp::with_failing_session_cleanup().await;
        let bob = app.add_linked_user("bob", &[]).await;
        app.sign_in(&bob).await;
        let id = app.session_ids().await.remove(0);
        let pool = BackendSessionPool::new(app.services.clone());

        let log = Log::default();
        let writer = log.clone();
        let subscriber = tracing_subscriber::fmt().with_ansi(false).with_writer(move || writer.clone()).finish();
        let guard = tracing::subscriber::set_default(subscriber);
        let deleted = pool.delete_by_expiry("sessions").await;
        drop(guard);

        assert_eq!(deleted.unwrap(), Vec::<String>::new());
        let log = String::from_utf8(log.0.lock().unwrap().clone()).unwrap();
        assert_eq!(log.lines().count(), 1, "{log}");
        assert!(log.contains("ERROR"), "{log}");
        assert!(log.contains("Couldn't delete expired sessions, will try again later"), "{log}");
        assert!(log.contains("db error"), "{log}");
        assert!(!log.contains(&id), "the log holds a session ID");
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
