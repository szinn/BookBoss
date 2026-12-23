use std::{sync::Arc, time::Duration as StdDuration};

use async_trait::async_trait;
use bb_core::{
    CoreServices, Error, RepositoryError,
    auth::{ForcedPasswordChange, NewSession, Session, SessionRepository},
    library::Library,
    repository::{RepositoryService, RepositoryServiceBuilder, Transaction, read_only_transaction, transaction},
    shelf::{NewShelf, Shelf, ShelfToken, ShelfType},
    user::{OidcIdentity, User, UserId},
};
use chrono::{Duration, Utc};
use tokio::time::timeout;

use crate::{context::TestContext, fixtures, setup};

/// Deleting a user whose personal library contains a shelf:
///  - removes the library
///  - deletes the shelf (not re-parented, because it belongs to the deleted
///    user)
#[tokio::test]
async fn delete_user_removes_personal_library_and_owned_shelves() {
    let ctx = setup().await;
    let user = fixtures::insert_user(&ctx.repos, "user_with_library").await;

    let (lib, shelf) = insert_library_with_shelf(&ctx, user.id).await;

    // Delete the user — service layer must delete shelves and the library
    // before removing the user row.
    ctx.services.user_service.delete_user(user.id).await.unwrap();

    // The personal library should be gone.
    let found_lib = ctx.services.library_service.find_library_by_token(lib.token).await.unwrap();
    assert!(found_lib.is_none(), "personal library should be deleted with the user");

    // The shelf should also be gone — it belongs to the deleted user.
    let found_shelf = find_shelf(&ctx, shelf.token).await;

    assert!(found_shelf.is_none(), "shelf should be deleted with the user");
}

/// Deleting a user signs them out everywhere, and nobody else.
#[tokio::test]
async fn delete_user_deletes_only_the_targets_sessions() {
    let ctx = setup().await;
    let alice = fixtures::insert_user(&ctx.repos, "gone_alice").await;
    let bob = fixtures::insert_user(&ctx.repos, "gone_bob").await;
    store_session(&ctx, "alice-1", Some(alice.id)).await;
    store_session(&ctx, "alice-2", Some(alice.id)).await;
    store_session(&ctx, "bob-1", Some(bob.id)).await;
    store_session(&ctx, "anonymous", None).await;

    let mut ended = ctx.services.user_service.delete_user(alice.id).await.unwrap();
    ended.sort();

    assert_eq!(ended, ["alice-1", "alice-2"]);
    assert_eq!(remaining_sessions(&ctx).await, ["anonymous", "bob-1"]);
    assert!(ctx.services.user_service.find_by_id(alice.id).await.unwrap().is_none());
}

/// If the sessions cannot be deleted, the whole deletion is rolled back.
#[tokio::test]
async fn delete_user_rolls_back_when_session_delete_fails() {
    let ctx = setup().await;
    let alice = fixtures::insert_user(&ctx.repos, "kept_alice").await;
    let (lib, shelf) = insert_library_with_shelf(&ctx, alice.id).await;
    store_session(&ctx, "alice-1", Some(alice.id)).await;
    let services = services_with_failing_session_delete(&ctx.repos);

    let result = services.user_service.delete_user(alice.id).await;

    assert!(matches!(result, Err(Error::RepositoryError(RepositoryError::Database(_)))));
    assert!(ctx.services.user_service.find_by_id(alice.id).await.unwrap().is_some(), "user should be kept");
    let found_lib = ctx.services.library_service.find_library_by_token(lib.token).await.unwrap();
    assert!(found_lib.is_some(), "library should be kept");
    assert!(find_shelf(&ctx, shelf.token).await.is_some(), "shelf should be kept");
    assert!(ctx.services.auth_service.exists("alice-1").await.unwrap());
}

/// OIDC identity link lifecycle works on every backend: link, find, relink
/// is a no-op, a second user cannot take the same identity, clear.
#[tokio::test]
async fn oidc_identity_link_find_conflict_clear() {
    let ctx = setup().await;
    let alice = fixtures::insert_user(&ctx.repos, "oidc_alice").await;
    let bob = fixtures::insert_user(&ctx.repos, "oidc_bob").await;
    let identity = OidcIdentity {
        issuer: "https://idp.example.com".to_string(),
        subject: "sub-1".to_string(),
    };
    let repo = ctx.repos.user_repository().clone();

    let linked = transaction(&**ctx.repos.repository(), |tx| {
        let (repo, identity) = (repo.clone(), identity.clone());
        Box::pin(async move { repo.link_oidc_identity(tx, alice.id, &identity).await })
    })
    .await
    .unwrap();
    assert!(linked);

    let found = read_only_transaction(&**ctx.repos.repository(), |tx| {
        let (repo, identity) = (repo.clone(), identity.clone());
        Box::pin(async move { repo.find_by_oidc_identity(tx, &identity).await })
    })
    .await
    .unwrap();
    assert_eq!(found.map(|u| u.id), Some(alice.id));

    let relinked = transaction(&**ctx.repos.repository(), |tx| {
        let (repo, identity) = (repo.clone(), identity.clone());
        Box::pin(async move { repo.link_oidc_identity(tx, alice.id, &identity).await })
    })
    .await
    .unwrap();
    assert!(!relinked, "linking an already-linked user must return false");

    let conflict = transaction(&**ctx.repos.repository(), |tx| {
        let (repo, identity) = (repo.clone(), identity.clone());
        Box::pin(async move { repo.link_oidc_identity(tx, bob.id, &identity).await })
    })
    .await;
    assert!(matches!(conflict, Err(Error::RepositoryError(RepositoryError::Constraint(_)))));

    transaction(&**ctx.repos.repository(), |tx| {
        let repo = repo.clone();
        Box::pin(async move { repo.clear_oidc_identity(tx, alice.id).await })
    })
    .await
    .unwrap();
    let found = read_only_transaction(&**ctx.repos.repository(), |tx| {
        let (repo, identity) = (repo.clone(), identity.clone());
        Box::pin(async move { repo.find_by_oidc_identity(tx, &identity).await })
    })
    .await
    .unwrap();
    assert!(found.is_none());
}

/// Clearing a user's SSO link through the assembled services unlinks them and
/// deletes their sessions, and nobody else's.
#[tokio::test]
async fn clear_oidc_identity_deletes_only_the_targets_sessions() {
    let ctx = setup().await;
    let alice = fixtures::insert_user(&ctx.repos, "clear_alice").await;
    let bob = fixtures::insert_user(&ctx.repos, "clear_bob").await;
    link_identity(&ctx, alice.id, "sub-alice").await;
    link_identity(&ctx, bob.id, "sub-bob").await;
    store_session(&ctx, "alice-1", Some(alice.id)).await;
    store_session(&ctx, "alice-2", Some(alice.id)).await;
    store_session(&ctx, "bob-1", Some(bob.id)).await;
    store_session(&ctx, "anonymous", None).await;

    let mut deleted = ctx.services.user_service.clear_oidc_identity(alice.id).await.unwrap();
    deleted.sort();

    assert_eq!(deleted, ["alice-1", "alice-2"]);
    let mut remaining = ctx.services.auth_service.get_ids().await.unwrap();
    remaining.sort();
    assert_eq!(remaining, ["anonymous", "bob-1"]);
    let alice = ctx.services.user_service.find_by_id(alice.id).await.unwrap().unwrap();
    assert_eq!(alice.oidc_identity, None, "the target should be unlinked");
    let bob = ctx.services.user_service.find_by_id(bob.id).await.unwrap().unwrap();
    assert!(bob.oidc_identity.is_some(), "other users stay linked");
}

/// If the sessions cannot be deleted, the unlink is rolled back with them.
#[tokio::test]
async fn clear_oidc_identity_rolls_back_unlink_when_session_delete_fails() {
    let ctx = setup().await;
    let alice = fixtures::insert_user(&ctx.repos, "rollback_alice").await;
    let identity = link_identity(&ctx, alice.id, "sub-rollback").await;
    store_session(&ctx, "alice-1", Some(alice.id)).await;
    let services = services_with_failing_session_delete(&ctx.repos);

    let result = services.user_service.clear_oidc_identity(alice.id).await;

    assert!(matches!(result, Err(Error::RepositoryError(RepositoryError::Database(_)))));
    let alice = ctx.services.user_service.find_by_id(alice.id).await.unwrap().unwrap();
    assert_eq!(alice.oidc_identity, Some(identity), "unlink should be rolled back");
    assert!(ctx.services.auth_service.exists("alice-1").await.unwrap());
}

/// A forced password change works once: the temporary password is spent, and
/// only the target's sessions end.
#[tokio::test]
async fn forced_password_change_succeeds_once_and_ends_only_the_targets_sessions() {
    let ctx = setup().await;
    let alice = force_password_change(&ctx, "forced_alice").await;
    let bob = fixtures::insert_user(&ctx.repos, "forced_bob").await;
    store_session(&ctx, "alice-1", Some(alice.id)).await;
    store_session(&ctx, "alice-2", Some(alice.id)).await;
    store_session(&ctx, "bob-1", Some(bob.id)).await;
    store_session(&ctx, "anonymous", None).await;
    let auth = &ctx.services.auth_service;

    let result = auth
        .complete_forced_password_change("forced_alice", "password123!", "new-password-1!")
        .await
        .unwrap();

    let ForcedPasswordChange::Changed { user, mut ended_session_ids } = result else {
        panic!("expected Changed, got {result:?}");
    };
    ended_session_ids.sort();
    assert_eq!(ended_session_ids, ["alice-1", "alice-2"]);
    assert_eq!(user.version, alice.version + 1);
    assert_eq!(remaining_sessions(&ctx).await, ["anonymous", "bob-1"]);
    let saved = ctx.services.user_service.find_by_id(alice.id).await.unwrap().unwrap();
    assert!(!saved.change_password_on_login);
    assert!(saved.check_password("new-password-1!"));

    let again = auth
        .complete_forced_password_change("forced_alice", "password123!", "new-password-2!")
        .await
        .unwrap();
    assert!(matches!(again, ForcedPasswordChange::Rejected));
}

/// If the sessions cannot be deleted, the forced change is rolled back.
#[tokio::test]
async fn forced_password_change_rolls_back_when_session_delete_fails() {
    let ctx = setup().await;
    let alice = force_password_change(&ctx, "forced_rollback").await;
    store_session(&ctx, "alice-1", Some(alice.id)).await;
    let services = services_with_failing_session_delete(&ctx.repos);

    let result = services
        .auth_service
        .complete_forced_password_change("forced_rollback", "password123!", "new-password-1!")
        .await;

    assert!(matches!(result, Err(Error::RepositoryError(RepositoryError::Database(_)))));
    let saved = ctx.services.user_service.find_by_id(alice.id).await.unwrap().unwrap();
    assert!(saved.change_password_on_login, "flag should be rolled back");
    assert!(saved.check_password("password123!"), "password should be rolled back");
    assert!(ctx.services.auth_service.exists("alice-1").await.unwrap());
}

/// Saving a user and ending their sessions leaves everyone else signed in.
#[tokio::test]
async fn update_user_and_end_sessions_ends_only_the_targets_sessions() {
    let ctx = setup().await;
    let mut alice = fixtures::insert_user(&ctx.repos, "reset_alice").await;
    let bob = fixtures::insert_user(&ctx.repos, "reset_bob").await;
    store_session(&ctx, "alice-1", Some(alice.id)).await;
    store_session(&ctx, "bob-1", Some(bob.id)).await;
    store_session(&ctx, "anonymous", None).await;
    alice.password_hash = User::encrypt_password("new-password-1!").unwrap();
    alice.change_password_on_login = true;

    let ended = ctx.services.user_service.update_user_and_end_sessions(alice.clone()).await.unwrap();

    assert_eq!(ended, ["alice-1"]);
    assert_eq!(remaining_sessions(&ctx).await, ["anonymous", "bob-1"]);
    let saved = ctx.services.user_service.find_by_id(alice.id).await.unwrap().unwrap();
    assert!(saved.change_password_on_login);
    assert!(saved.check_password("new-password-1!"));
}

/// If the sessions cannot be deleted, the save is rolled back with them.
#[tokio::test]
async fn update_user_and_end_sessions_rolls_back_when_session_delete_fails() {
    let ctx = setup().await;
    let mut alice = fixtures::insert_user(&ctx.repos, "reset_rollback").await;
    store_session(&ctx, "alice-1", Some(alice.id)).await;
    let services = services_with_failing_session_delete(&ctx.repos);
    alice.password_hash = User::encrypt_password("new-password-1!").unwrap();
    alice.change_password_on_login = true;

    let result = services.user_service.update_user_and_end_sessions(alice.clone()).await;

    assert!(matches!(result, Err(Error::RepositoryError(RepositoryError::Database(_)))));
    let saved = ctx.services.user_service.find_by_id(alice.id).await.unwrap().unwrap();
    assert!(!saved.change_password_on_login, "flag should be rolled back");
    assert!(saved.check_password("password123!"), "password should be rolled back");
    assert!(ctx.services.auth_service.exists("alice-1").await.unwrap());
}

/// A save made with a version read before another, still uncommitted, save must
/// wait for it and then conflict rather than overwrite it.
#[tokio::test]
async fn update_user_conflicts_with_a_concurrent_uncommitted_update() {
    let ctx = setup().await;
    let stale = fixtures::insert_user(&ctx.repos, "race_alice").await;
    let mut reset = stale.clone();
    reset.password_hash = User::encrypt_password("reset-password-1!").unwrap();
    reset.change_password_on_login = true;
    let mut overwrite = stale;
    overwrite.password_hash = User::encrypt_password("stale-password-1!").unwrap();
    let user_id = overwrite.id;

    let tx = ctx.repos.repository().begin().await.unwrap();
    ctx.repos.user_repository().update_user(&*tx, reset).await.unwrap();

    let services = ctx.services.clone();
    let mut waiting = tokio::spawn(async move { services.user_service.update_user_and_end_sessions(overwrite).await });
    assert!(
        timeout(StdDuration::from_millis(500), &mut waiting).await.is_err(),
        "the second save should wait for the first"
    );
    tx.commit().await.unwrap();
    let result = timeout(StdDuration::from_secs(10), waiting)
        .await
        .expect("the second save should finish once the first commits")
        .unwrap();

    assert!(matches!(result, Err(Error::RepositoryError(RepositoryError::Conflict))), "got {result:?}");
    let saved = ctx.services.user_service.find_by_id(user_id).await.unwrap().unwrap();
    assert!(saved.check_password("reset-password-1!"), "the first save should be kept");
    assert!(saved.change_password_on_login);
}

/// A delete that reads the user before another, still uncommitted, save must
/// wait for it and then conflict.
///
/// Not run on SQLite, which serialises the two transactions: the delete reads
/// the user only after the save has committed.
#[cfg(any(feature = "postgres", feature = "mysql", feature = "mariadb"))]
#[tokio::test]
async fn delete_user_conflicts_with_a_concurrent_uncommitted_update() {
    let ctx = setup().await;
    let mut saved = fixtures::insert_user(&ctx.repos, "race_bob").await;
    saved.password_hash = User::encrypt_password("reset-password-1!").unwrap();
    let user_id = saved.id;

    let tx = ctx.repos.repository().begin().await.unwrap();
    ctx.repos.user_repository().update_user(&*tx, saved).await.unwrap();

    let services = ctx.services.clone();
    let mut waiting = tokio::spawn(async move { services.user_service.delete_user(user_id).await });
    assert!(
        timeout(StdDuration::from_millis(500), &mut waiting).await.is_err(),
        "the delete should wait for the save"
    );
    tx.commit().await.unwrap();
    let result = timeout(StdDuration::from_secs(10), waiting)
        .await
        .expect("the delete should finish once the save commits")
        .unwrap();

    assert!(matches!(result, Err(Error::RepositoryError(RepositoryError::Conflict))), "got {result:?}");
    assert!(
        ctx.services.user_service.find_by_id(user_id).await.unwrap().is_some(),
        "the user should survive"
    );
}

/// A user with password `password123!` who must change it at next login.
async fn force_password_change(ctx: &TestContext, username: &str) -> User {
    let mut user = fixtures::insert_user(&ctx.repos, username).await;
    user.change_password_on_login = true;
    ctx.services.user_service.update_user(user).await.unwrap()
}

/// A personal library for the user, holding one shelf of theirs.
async fn insert_library_with_shelf(ctx: &TestContext, user_id: UserId) -> (Library, Shelf) {
    let lib = fixtures::insert_library(&ctx.services, user_id, "Alice's Library").await;
    let library_id = lib.id;

    // Insert the shelf directly into the personal library (bypassing
    // create_manual_shelf which always places shelves in All Books).
    let shelf_repo = ctx.repos.shelf_repository().clone();
    let shelf = transaction(&**ctx.repos.repository(), |tx| {
        let shelf_repo = shelf_repo.clone();
        Box::pin(async move {
            shelf_repo
                .add_shelf(
                    tx,
                    NewShelf {
                        owner_id: user_id,
                        library_id,
                        name: "My Shelf".to_string(),
                        shelf_type: ShelfType::Manual,
                        device_id: None,
                        filter_criteria: None,
                    },
                )
                .await
        })
    })
    .await
    .unwrap();

    (lib, shelf)
}

async fn find_shelf(ctx: &TestContext, token: ShelfToken) -> Option<Shelf> {
    let shelf_repo = ctx.repos.shelf_repository().clone();
    read_only_transaction(&**ctx.repos.repository(), |tx| {
        let shelf_repo = shelf_repo.clone();
        Box::pin(async move { shelf_repo.find_by_token(tx, token).await })
    })
    .await
    .unwrap()
}

async fn remaining_sessions(ctx: &TestContext) -> Vec<String> {
    let mut ids = ctx.services.auth_service.get_ids().await.unwrap();
    ids.sort();
    ids
}

async fn link_identity(ctx: &TestContext, user_id: UserId, subject: &str) -> OidcIdentity {
    let identity = OidcIdentity {
        issuer: "https://idp.example.com".to_string(),
        subject: subject.to_string(),
    };
    let repo = ctx.repos.user_repository().clone();
    let linked = transaction(&**ctx.repos.repository(), |tx| {
        let (repo, identity) = (repo.clone(), identity.clone());
        Box::pin(async move { repo.link_oidc_identity(tx, user_id, &identity).await })
    })
    .await
    .unwrap();
    assert!(linked);
    identity
}

async fn store_session(ctx: &TestContext, id: &str, user_id: Option<UserId>) {
    let session = NewSession::new(id, "data", Utc::now() + Duration::hours(1)).unwrap().with_user_id(user_id);
    ctx.services.auth_service.store(session).await.unwrap();
}

/// Services over the real adapters, except that deleting a user's sessions
/// fails.
fn services_with_failing_session_delete(repos: &RepositoryService) -> Arc<CoreServices> {
    let repository_service = RepositoryServiceBuilder::default()
        .repository(repos.repository().clone())
        .session_repository(Arc::new(FailingSessionRepository))
        .user_repository(repos.user_repository().clone())
        .user_setting_repository(repos.user_setting_repository().clone())
        .author_repository(repos.author_repository().clone())
        .series_repository(repos.series_repository().clone())
        .publisher_repository(repos.publisher_repository().clone())
        .genre_repository(repos.genre_repository().clone())
        .tag_repository(repos.tag_repository().clone())
        .book_repository(repos.book_repository().clone())
        .import_job_repository(repos.import_job_repository().clone())
        .job_repository(repos.job_repository().clone())
        .collection_repository(repos.collection_repository().clone())
        .library_repository(repos.library_repository().clone())
        .shelf_repository(repos.shelf_repository().clone())
        .user_book_metadata_repository(repos.user_book_metadata_repository().clone())
        .device_repository(repos.device_repository().clone())
        .system_message_repository(repos.system_message_repository().clone())
        .koreader_document_hash_repository(repos.koreader_document_hash_repository().clone())
        .app_setting_repository(repos.app_setting_repository().clone())
        .build()
        .unwrap();
    bb_core::create_services(
        bb_core::test_support::default_external_services_builder()
            .repository_service(Arc::new(repository_service))
            .build()
            .unwrap(),
        "test-encryption-secret",
    )
    .unwrap()
}

/// Only `delete_by_user_id` is reachable from the code under test.
struct FailingSessionRepository;

#[async_trait]
impl SessionRepository for FailingSessionRepository {
    async fn count(&self, _: &dyn Transaction) -> Result<i64, Error> {
        unimplemented!()
    }

    async fn store(&self, _: &dyn Transaction, _: NewSession) -> Result<Session, Error> {
        unimplemented!()
    }

    async fn load(&self, _: &dyn Transaction, _: &str) -> Result<Option<Session>, Error> {
        unimplemented!()
    }

    async fn delete_by_id(&self, _: &dyn Transaction, _: &str) -> Result<(), Error> {
        unimplemented!()
    }

    async fn exists(&self, _: &dyn Transaction, _: &str) -> Result<bool, Error> {
        unimplemented!()
    }

    async fn delete_by_expiry(&self, _: &dyn Transaction) -> Result<Vec<String>, Error> {
        unimplemented!()
    }

    async fn delete_by_user_id(&self, _: &dyn Transaction, _: UserId) -> Result<Vec<String>, Error> {
        Err(Error::RepositoryError(RepositoryError::Database("session delete failed".into())))
    }

    async fn delete_all(&self, _: &dyn Transaction) -> Result<(), Error> {
        unimplemented!()
    }

    async fn get_ids(&self, _: &dyn Transaction) -> Result<Vec<String>, Error> {
        unimplemented!()
    }
}
