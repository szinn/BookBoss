use axum_session::SessionStore;
use bb_core::{Error, auth::AuthService, user::UserId};

use crate::server::{AuthSession, BackendSessionPool};

/// Signs a user out of every session except `keep`, given the IDs of session
/// rows that have just been deleted.
///
/// `axum_session` keeps sessions in memory and saves them back to the database
/// after each response, so a session only ends once it is evicted from memory
/// too. A request already in progress can still save its session between the
/// caller's delete and the eviction, so any rows the user has by then are
/// deleted and evicted as well.
///
/// The session `keep` stays in memory, but its row is deleted like the others,
/// so the caller must renew it to have it saved again.
pub(crate) async fn end_user_sessions(
    store: &SessionStore<BackendSessionPool>,
    auth_service: &dyn AuthService,
    user_id: UserId,
    deleted_ids: &[String],
    keep: Option<&str>,
) -> Result<(), Error> {
    evict(store, deleted_ids, keep);
    let late_ids = auth_service.delete_by_user_id(user_id).await;
    if let Ok(late_ids) = &late_ids {
        evict(store, late_ids, keep);
    }
    // A request that read its row before the caller's delete can have put the
    // session back in memory since the first eviction, without saving it yet.
    evict(store, deleted_ids, keep);
    late_ids.map(|_| ())
}

/// Signs a user out after their password has changed, given the IDs of the
/// session rows deleted with that change. With `keep_current`, the session
/// making this request is signed in as the user, under a new ID.
///
/// The password has already changed, so a failure here is only logged.
pub(crate) async fn end_sessions_after_password_change(
    auth_session: &AuthSession,
    auth_service: &dyn AuthService,
    user_id: UserId,
    deleted_ids: &[String],
    keep_current: bool,
) {
    let current_id = auth_session.session.get_session_id();
    let keep = keep_current.then_some(current_id.as_str());
    if let Err(error) = end_user_sessions(auth_session.session.get_store(), auth_service, user_id, deleted_ids, keep).await {
        tracing::error!(user_id, %error, "Failed to finish ending sessions after a password change");
    }
    if keep_current {
        // Renews the session ID, which makes the response save the session.
        auth_session.login_user(user_id);
    }
}

fn evict(store: &SessionStore<BackendSessionPool>, ids: &[String], keep: Option<&str>) {
    for id in ids.iter().filter(|id| Some(id.as_str()) != keep) {
        // The only error is that the session is not in memory, which is fine.
        let _ = store.force_memory_remove_session(id.clone());
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use axum::http::{Method, StatusCode};
    use bb_core::{Error, RepositoryError, auth::service::MockAuthService, types::Capability, user::User};
    use serde_json::json;

    use super::end_user_sessions;
    use crate::server::test_app::{ANONYMOUS, Browser, TestApp};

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
        end_user_sessions(&app.store, app.services.auth_service.as_ref(), bob.id, &[], None)
            .await
            .unwrap();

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
        end_user_sessions(&app.store, &auth_service, bob.id, &deleted_ids, None).await.unwrap();

        assert_eq!(bob_browser.whoami(&app).await, ANONYMOUS);
    }

    #[tokio::test]
    async fn end_user_sessions_never_evicts_the_kept_session() {
        let app = TestApp::new().await;
        let bob = app.add_linked_user("bob", &[]).await;
        let mut kept = app.sign_in(&bob).await;
        let kept_id = app.session_ids().await.remove(0);
        let mut other = app.sign_in(&bob).await;
        let auth_service = app.services.auth_service.as_ref();

        // The kept session's row is found by the second delete too, as when
        // another of its requests has just saved it.
        end_user_sessions(&app.store, auth_service, bob.id, std::slice::from_ref(&kept_id), Some(&kept_id))
            .await
            .unwrap();

        assert_eq!(kept.whoami(&app).await, "bob");
        assert_eq!(other.whoami(&app).await, ANONYMOUS);
    }

    #[tokio::test]
    async fn end_user_sessions_still_evicts_when_the_second_delete_fails() {
        let app = Arc::new(TestApp::new().await);
        let bob = app.add_linked_user("bob", &[]).await;
        let mut bob_browser = app.sign_in(&bob).await;
        let deleted_ids = app.session_ids().await;

        // As above, a request puts the session back in memory between the two
        // evictions, but this time the second delete then fails.
        let mut auth_service = MockAuthService::new();
        auth_service.expect_delete_by_user_id().times(1).returning({
            let (app, browser) = (app.clone(), bob_browser.clone());
            move |user_id| {
                let (app, mut browser) = (app.clone(), browser.clone());
                Box::pin(async move {
                    assert_eq!(browser.whoami(&app).await, "bob");
                    app.services.auth_service.delete_by_user_id(user_id).await?;
                    Err(Error::RepositoryError(RepositoryError::Database("db error".to_owned())))
                })
            }
        });
        let result = end_user_sessions(&app.store, &auth_service, bob.id, &deleted_ids, None).await;

        assert!(result.is_err());
        assert_eq!(bob_browser.whoami(&app).await, ANONYMOUS);
    }

    // ─── Password changes ────────────────────────────────────────────────────

    const NEW_PASSWORD: &str = "Brand-New-Pass1!";

    /// The ways a user can change their own password.
    #[derive(Clone, Copy, Debug)]
    enum OwnChange {
        Settings,
        Profile,
        Forced,
    }

    const OWN_CHANGES: [OwnChange; 3] = [OwnChange::Settings, OwnChange::Profile, OwnChange::Forced];

    impl OwnChange {
        async fn submit(self, browser: &mut Browser, app: &TestApp, user: &User, new_password: &str) {
            let (path, args) = match self {
                Self::Settings => return edit_user(browser, app, user, Some(new_password)).await,
                Self::Profile => (
                    "/api/v1/profile/change-password",
                    json!({ "current": TestApp::PASSWORD, "new_password": new_password }),
                ),
                Self::Forced => (
                    "/api/v1/change_password_and_login",
                    json!({ "username": user.username, "current_password": TestApp::PASSWORD, "new_password": new_password }),
                ),
            };
            let (status, body) = browser.call(app, Method::POST, path, &args).await;
            assert_eq!(status, StatusCode::OK, "{body}");
        }
    }

    /// Saves the Edit User form.
    async fn edit_user(browser: &mut Browser, app: &TestApp, user: &User, password: Option<&str>) {
        let args = json!({
            "token": user.token.to_string(),
            "full_name": "New Name",
            "email": user.email_address.to_string(),
            "password": password,
            "capabilities": user.capabilities.iter().map(Capability::as_str).collect::<Vec<_>>(),
        });
        let (status, body) = browser.call(app, Method::POST, "/api/v1/admin/users/update", &args).await;
        assert_eq!(status, StatusCode::OK, "{body}");
    }

    /// Adds a super admin, who can use every kind of [`OwnChange`]: only super
    /// admins can save the Edit User form for an admin, even for themselves.
    async fn add_pending_super_admin(app: &TestApp) -> User {
        let mut user = app.add_linked_user("alice", &[Capability::SuperAdmin]).await;
        user.change_password_on_login = true;
        app.services.user_service.update_user(user).await.unwrap()
    }

    async fn assert_admin_reset_signs_only_the_target_out(app: &TestApp) {
        let admin = app.add_linked_user("admin", &[Capability::Admin]).await;
        let bob = app.add_linked_user("bob", &[]).await;
        let carol = app.add_linked_user("carol", &[]).await;
        let mut admin_browser = app.sign_in(&admin).await;
        let mut bob_laptop = app.sign_in(&bob).await;
        let mut bob_phone = app.sign_in(&bob).await;
        let mut carol_browser = app.sign_in(&carol).await;

        edit_user(&mut admin_browser, app, &bob, Some(NEW_PASSWORD)).await;

        assert_eq!(bob_laptop.whoami(app).await, ANONYMOUS);
        assert_eq!(bob_phone.whoami(app).await, ANONYMOUS);
        assert_eq!(admin_browser.whoami(app).await, "admin");
        assert_eq!(carol_browser.whoami(app).await, "carol");
        let bob = app.find_user(bob.id).await;
        assert!(bob.check_password(NEW_PASSWORD));
        assert!(bob.change_password_on_login);
    }

    async fn assert_own_change_keeps_only_the_current_session(app: &TestApp, change: OwnChange) {
        let alice = add_pending_super_admin(app).await;
        let mut current = app.sign_in(&alice).await;
        let mut other = app.sign_in(&alice).await;
        let mut old_cookie = current.clone();
        let old_ids = app.session_ids().await;
        assert_eq!(old_ids.len(), 2);

        change.submit(&mut current, app, &alice, NEW_PASSWORD).await;

        let new_ids = app.session_ids().await;
        assert_eq!(new_ids.len(), 1, "{change:?}: the response must save only the current session");
        assert!(!old_ids.contains(&new_ids[0]), "{change:?}: the current session must have a new ID");
        assert_eq!(current.whoami(app).await, "alice", "{change:?}");
        assert_eq!(other.whoami(app).await, ANONYMOUS, "{change:?}");
        assert_eq!(old_cookie.whoami(app).await, ANONYMOUS, "{change:?}");
        let alice = app.find_user(alice.id).await;
        assert!(alice.check_password(NEW_PASSWORD), "{change:?}");
        assert!(!alice.change_password_on_login, "{change:?}");
    }

    #[tokio::test]
    async fn admin_reset_signs_only_the_target_out() {
        assert_admin_reset_signs_only_the_target_out(&TestApp::new().await).await;
    }

    #[tokio::test]
    async fn changing_own_password_in_settings_keeps_only_the_current_session() {
        assert_own_change_keeps_only_the_current_session(&TestApp::new().await, OwnChange::Settings).await;
    }

    #[tokio::test]
    async fn changing_own_password_in_profile_keeps_only_the_current_session() {
        assert_own_change_keeps_only_the_current_session(&TestApp::new().await, OwnChange::Profile).await;
    }

    #[tokio::test]
    async fn forced_password_change_keeps_only_the_current_session() {
        assert_own_change_keeps_only_the_current_session(&TestApp::new().await, OwnChange::Forced).await;
    }

    #[tokio::test]
    async fn password_change_succeeds_when_the_second_delete_fails() {
        assert_admin_reset_signs_only_the_target_out(&TestApp::with_failing_session_cleanup().await).await;
        for change in OWN_CHANGES {
            assert_own_change_keeps_only_the_current_session(&TestApp::with_failing_session_cleanup().await, change).await;
        }
    }

    #[tokio::test]
    async fn changing_own_password_keeps_the_current_session_with_production_session_saving() {
        for change in OWN_CHANGES {
            assert_own_change_keeps_only_the_current_session(&TestApp::with_production_session_saving().await, change).await;
        }
    }

    #[tokio::test]
    async fn reusing_the_temporary_password_does_not_clear_the_forced_change() {
        for change in [OwnChange::Settings, OwnChange::Profile] {
            let app = TestApp::new().await;
            let alice = add_pending_super_admin(&app).await;
            let mut browser = app.sign_in(&alice).await;

            change.submit(&mut browser, &app, &alice, TestApp::PASSWORD).await;

            assert!(app.find_user(alice.id).await.change_password_on_login, "{change:?}");
        }
    }

    #[tokio::test]
    async fn reusing_own_password_does_not_force_a_change() {
        for change in [OwnChange::Settings, OwnChange::Profile] {
            let app = TestApp::new().await;
            let alice = app.add_linked_user("alice", &[Capability::SuperAdmin]).await;
            let mut browser = app.sign_in(&alice).await;

            change.submit(&mut browser, &app, &alice, TestApp::PASSWORD).await;

            assert!(!app.find_user(alice.id).await.change_password_on_login, "{change:?}");
        }
    }

    #[tokio::test]
    async fn editing_a_user_without_a_password_ends_no_sessions() {
        let app = TestApp::new().await;
        let admin = app.add_linked_user("admin", &[Capability::SuperAdmin]).await;
        let bob = app.add_linked_user("bob", &[]).await;
        let mut admin_browser = app.sign_in(&admin).await;
        let mut bob_browser = app.sign_in(&bob).await;
        let mut ids = app.session_ids().await;
        ids.sort();

        for user in [&bob, &admin] {
            for password in [None, Some("")] {
                edit_user(&mut admin_browser, &app, user, password).await;
            }
            let user = app.find_user(user.id).await;
            assert_eq!(user.full_name, "New Name");
            assert!(user.check_password(TestApp::PASSWORD));
            assert!(!user.change_password_on_login);
        }

        let mut ids_after = app.session_ids().await;
        ids_after.sort();
        assert_eq!(ids_after, ids);
        assert_eq!(admin_browser.whoami(&app).await, "admin");
        assert_eq!(bob_browser.whoami(&app).await, "bob");
    }

    // ─── Deleting a user ─────────────────────────────────────────────────────

    async fn delete_user(browser: &mut Browser, app: &TestApp, user: &User) -> (StatusCode, String) {
        let args = json!({ "token": user.token.to_string() });
        browser.call(app, Method::POST, "/api/v1/admin/users/delete", &args).await
    }

    async fn assert_delete_refused(browser: &mut Browser, app: &TestApp, target: &User, message: &str) {
        let (status, body) = delete_user(browser, app, target).await;
        assert_ne!(status, StatusCode::OK, "{body}");
        assert!(body.contains(message), "{body}");
    }

    /// Deletes a user who is signed in twice, and returns them.
    async fn assert_delete_signs_only_the_target_out(app: &TestApp) -> User {
        let admin = app.add_linked_user("admin", &[Capability::Admin]).await;
        let bob = app.add_linked_user("bob", &[]).await;
        let carol = app.add_linked_user("carol", &[]).await;
        let mut bob_laptop = app.sign_in(&bob).await;
        let mut bob_phone = app.sign_in(&bob).await;
        let bob_ids = app.session_ids().await;
        assert_eq!(bob_ids.len(), 2);
        assert!(bob_ids.iter().all(|id| app.is_in_memory(id)));
        let mut admin_browser = app.sign_in(&admin).await;
        let mut carol_browser = app.sign_in(&carol).await;

        let (status, body) = delete_user(&mut admin_browser, app, &bob).await;

        assert_eq!(status, StatusCode::OK, "{body}");
        assert!(app.services.user_service.find_by_id(bob.id).await.unwrap().is_none());
        // A deleted user is anonymous even in a session that was left behind,
        // so check the store itself, before the next requests add to it.
        assert!(!bob_ids.iter().any(|id| app.is_in_memory(id)), "both sessions must be evicted");
        assert_eq!(bob_laptop.whoami(app).await, ANONYMOUS);
        assert_eq!(bob_phone.whoami(app).await, ANONYMOUS);
        assert_eq!(admin_browser.whoami(app).await, "admin");
        assert_eq!(carol_browser.whoami(app).await, "carol");
        bob
    }

    #[tokio::test]
    async fn deleting_a_user_signs_only_them_out() {
        let app = TestApp::new().await;
        let bob = assert_delete_signs_only_the_target_out(&app).await;

        // The requests since the delete must not have saved their sessions
        // again.
        assert!(app.services.auth_service.delete_by_user_id(bob.id).await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn deleting_a_user_succeeds_when_the_second_delete_fails() {
        assert_delete_signs_only_the_target_out(&TestApp::with_failing_session_cleanup().await).await;
    }

    #[tokio::test]
    async fn refused_deletes_leave_the_user_signed_in() {
        let app = TestApp::new().await;
        let owner = app.add_linked_user("owner", &[Capability::SuperAdmin]).await;
        let admin = app.add_linked_user("admin", &[Capability::Admin]).await;
        let mut owner_browser = app.sign_in(&owner).await;
        let mut admin_browser = app.sign_in(&admin).await;

        assert_delete_refused(&mut admin_browser, &app, &owner, "Cannot delete the Super Admin user").await;
        assert_delete_refused(&mut admin_browser, &app, &admin, "You cannot delete your own account").await;
        assert_delete_refused(&mut owner_browser, &app, &owner, "You cannot delete your own account").await;

        assert_eq!(owner_browser.whoami(&app).await, "owner");
        assert_eq!(admin_browser.whoami(&app).await, "admin");
    }
}
