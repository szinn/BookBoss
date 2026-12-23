use axum_session::SessionStore;
use bb_core::{Error, auth::AuthService, user::UserId};

use crate::server::BackendSessionPool;

/// Signs a user out of every session, given the IDs of session rows that have
/// just been deleted.
///
/// `axum_session` keeps sessions in memory and saves them back to the database
/// after each response, so a session only ends once it is evicted from memory
/// too. A request already in progress can still save its session between the
/// caller's delete and the eviction, so any rows the user has by then are
/// deleted and evicted as well.
pub(crate) async fn end_user_sessions(
    store: &SessionStore<BackendSessionPool>,
    auth_service: &dyn AuthService,
    user_id: UserId,
    deleted_ids: &[String],
) -> Result<(), Error> {
    evict(store, deleted_ids);
    let late_ids = auth_service.delete_by_user_id(user_id).await?;
    evict(store, &late_ids);
    // A request that read its row before the caller's delete can have put the
    // session back in memory since the first eviction, without saving it yet.
    evict(store, deleted_ids);
    Ok(())
}

fn evict(store: &SessionStore<BackendSessionPool>, ids: &[String]) {
    for id in ids {
        // The only error is that the session is not in memory, which is fine.
        let _ = store.force_memory_remove_session(id.clone());
    }
}

#[cfg(test)]
mod tests {
    use std::{collections::HashSet, sync::Arc};

    use axum::{
        Extension, Router,
        body::Body,
        extract::Path,
        http::{Request, StatusCode, header},
        response::Response,
        routing::get,
    };
    use axum_session::{SessionConfig, SessionLayer, SessionStore};
    use axum_session_auth::{AuthConfig, AuthSessionLayer};
    use bb_core::{
        CoreServices,
        auth::service::MockAuthService,
        types::{Capability, EmailAddress},
        user::{NewUser, OidcIdentity, User, UserId, UserToken},
    };
    use dioxus::server::DioxusRouterExt;
    use tokio::sync::Notify;
    use tower::ServiceExt;

    use super::end_user_sessions;
    use crate::server::{AuthSession, AuthUser, BackendSessionPool, session_pool::SESSION_USER_ID_KEY};

    const ANONYMOUS: &str = "";

    /// Lets a test hold a request open inside its handler.
    #[derive(Default)]
    struct Gate {
        entered: Notify,
        release: Notify,
    }

    /// The real server functions and session layers over in-memory SQLite.
    struct TestApp {
        router: Router,
        store: SessionStore<BackendSessionPool>,
        services: Arc<CoreServices>,
        gate: Arc<Gate>,
    }

    impl TestApp {
        async fn new() -> Self {
            let db = sea_orm::Database::connect("sqlite::memory:").await.unwrap();
            let repository_service = bb_database::create_repository_service(db).await.unwrap();
            let external = bb_core::test_support::default_external_services_builder()
                .repository_service(repository_service)
                .build()
                .unwrap();
            let services = bb_core::create_services(external, "test-encryption-secret").unwrap();
            let pool = BackendSessionPool::new(services.clone());
            // Save on every response, rather than only on some, so that any
            // session left in memory is certain to come back.
            let config = SessionConfig::default().with_always_save(true);
            let store = SessionStore::new(Some(pool.clone()), config).await.unwrap();
            let gate = Arc::new(Gate::default());

            let auth_config = AuthConfig::default().with_session_id(SESSION_USER_ID_KEY);

            let router = Router::new()
                .register_server_functions()
                .route("/test/login/{id}", get(login))
                .route("/test/whoami", get(whoami))
                .route("/test/held", get(held))
                .with_state(dioxus_server::FullstackState::headless())
                .layer(Extension(services.clone()))
                .layer(Extension(gate.clone()))
                .layer(AuthSessionLayer::<AuthUser, UserId, BackendSessionPool, BackendSessionPool>::new(Some(pool)).with_config(auth_config))
                .layer(SessionLayer::new(store.clone()));

            Self { router, store, services, gate }
        }

        /// Adds a user who is linked to an SSO identity.
        async fn add_linked_user(&self, username: &str, capabilities: &[Capability]) -> User {
            let email = format!("{username}@example.com");
            let capabilities: HashSet<Capability> = capabilities.iter().copied().collect();
            let user = NewUser::new(username, "Passw0rd!", &email, capabilities, username, false).unwrap();
            let user = self.services.user_service.add_user(user).await.unwrap();
            let identity = OidcIdentity {
                issuer: "https://idp.example.com".to_owned(),
                subject: username.to_owned(),
            };
            let email = EmailAddress::new(email).unwrap();
            self.services.auth_service.resolve_oidc_login(identity, Some(email)).await.unwrap();
            self.find_user(user.id).await
        }

        async fn find_user(&self, id: UserId) -> User {
            self.services.user_service.find_by_id(id).await.unwrap().unwrap()
        }

        /// Logs in from a new browser, and makes a further request so that the
        /// signed-in session is loaded in memory.
        async fn sign_in(&self, user: &User) -> Browser {
            let mut browser = Browser::default();
            browser.get(self, &format!("/test/login/{}", user.id)).await;
            assert_eq!(browser.whoami(self).await, user.username);
            browser
        }

        async fn session_ids(&self) -> Vec<String> {
            self.services.auth_service.get_ids().await.unwrap()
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
    struct Browser {
        cookies: Vec<(String, String)>,
    }

    impl Browser {
        async fn send(&mut self, app: &TestApp, request: axum::http::request::Builder, body: Body) -> String {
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
            let body = String::from_utf8(body.to_vec()).unwrap();
            assert_eq!(status, StatusCode::OK, "{body}");
            body
        }

        async fn get(&mut self, app: &TestApp, path: &str) -> String {
            self.send(app, Request::get(path), Body::empty()).await
        }

        async fn whoami(&mut self, app: &TestApp) -> String {
            self.get(app, "/test/whoami").await
        }

        /// Calls the `admin_clear_user_sso` server function.
        async fn clear_sso(&mut self, app: &TestApp, target: &User) -> bool {
            let request = Request::post("/api/v1/admin/users/clear-sso").header(header::CONTENT_TYPE, "application/json");
            let body = format!(r#"{{"token":"{}"}}"#, UserToken::new(target.id));
            self.send(app, request, Body::from(body)).await.parse().unwrap()
        }
    }

    #[tokio::test]
    async fn clearing_another_users_link_signs_only_them_out() {
        let app = TestApp::new().await;
        let admin = app.add_linked_user("admin", &[Capability::Admin]).await;
        let bob = app.add_linked_user("bob", &[]).await;
        let carol = app.add_linked_user("carol", &[]).await;
        let mut admin_browser = app.sign_in(&admin).await;
        let mut bob_laptop = app.sign_in(&bob).await;
        let mut bob_phone = app.sign_in(&bob).await;
        let mut carol_browser = app.sign_in(&carol).await;

        assert!(!admin_browser.clear_sso(&app, &bob).await, "not the admin's own link");

        assert_eq!(bob_laptop.whoami(&app).await, ANONYMOUS);
        assert_eq!(bob_phone.whoami(&app).await, ANONYMOUS);
        assert_eq!(admin_browser.whoami(&app).await, "admin");
        assert_eq!(carol_browser.whoami(&app).await, "carol");
        assert!(app.find_user(bob.id).await.oidc_identity.is_none());
        assert!(app.find_user(carol.id).await.oidc_identity.is_some());
    }

    #[tokio::test]
    async fn clearing_own_link_ends_every_own_session() {
        let app = TestApp::new().await;
        let admin = app.add_linked_user("admin", &[Capability::Admin]).await;
        let mut current = app.sign_in(&admin).await;
        let mut other = app.sign_in(&admin).await;
        assert_eq!(app.session_ids().await.len(), 2);

        assert!(current.clear_sso(&app, &admin).await, "the admin's own link");

        assert!(app.session_ids().await.is_empty(), "the response must not save the session again");
        assert_eq!(current.whoami(&app).await, ANONYMOUS);
        assert_eq!(other.whoami(&app).await, ANONYMOUS);
        assert!(app.services.auth_service.delete_by_user_id(admin.id).await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn request_in_progress_cannot_restore_its_session() {
        let app = TestApp::new().await;
        let admin = app.add_linked_user("admin", &[Capability::Admin]).await;
        let bob = app.add_linked_user("bob", &[]).await;
        let mut admin_browser = app.sign_in(&admin).await;
        let mut bob_browser = app.sign_in(&bob).await;

        let mut bob_held = bob_browser.clone();
        tokio::join!(bob_held.get(&app, "/test/held"), async {
            app.gate.entered.notified().await;
            admin_browser.clear_sso(&app, &bob).await;
            app.gate.release.notify_one();
        });

        assert!(app.services.auth_service.delete_by_user_id(bob.id).await.unwrap().is_empty());
        assert_eq!(bob_browser.whoami(&app).await, ANONYMOUS);
    }

    #[tokio::test]
    async fn end_user_sessions_ends_sessions_saved_after_the_callers_delete() {
        let app = TestApp::new().await;
        let bob = app.add_linked_user("bob", &[]).await;
        let mut bob_browser = app.sign_in(&bob).await;

        // The caller's delete missed this session, so its ID is not passed in.
        end_user_sessions(&app.store, app.services.auth_service.as_ref(), bob.id, &[]).await.unwrap();

        assert!(app.session_ids().await.is_empty());
        assert_eq!(bob_browser.whoami(&app).await, ANONYMOUS);
    }

    #[tokio::test]
    async fn end_user_sessions_evicts_a_session_reloaded_after_the_first_eviction() {
        let app = Arc::new(TestApp::new().await);
        let bob = app.add_linked_user("bob", &[]).await;
        let mut bob_browser = app.sign_in(&bob).await;
        let deleted_ids = app.session_ids().await;

        // Between the two evictions, put the session back in memory with no row
        // behind it, as a request that read the row before the caller's delete
        // and has not saved yet would. The second delete then finds nothing.
        let mut auth_service = MockAuthService::new();
        auth_service.expect_delete_by_user_id().times(1).returning({
            let (app, browser) = (app.clone(), bob_browser.clone());
            move |user_id| {
                let (app, mut browser) = (app.clone(), browser.clone());
                Box::pin(async move {
                    assert_eq!(browser.whoami(&app).await, "bob");
                    app.services.auth_service.delete_by_user_id(user_id).await?;
                    Ok(vec![])
                })
            }
        });
        end_user_sessions(&app.store, &auth_service, bob.id, &deleted_ids).await.unwrap();

        assert_eq!(bob_browser.whoami(&app).await, ANONYMOUS);
    }
}
