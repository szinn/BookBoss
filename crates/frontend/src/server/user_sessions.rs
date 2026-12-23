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
    use std::sync::Arc;

    use bb_core::{auth::service::MockAuthService, types::Capability};

    use super::end_user_sessions;
    use crate::server::test_app::{ANONYMOUS, TestApp};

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
