use std::{sync::Arc, time::Duration};

use chrono::{DateTime, Utc};

use crate::{
    Error, RepositoryError,
    auth::{ForcedPasswordChange, NewSession, OidcLoginOutcome, Session},
    repository::RepositoryService,
    types::EmailAddress,
    user::{OidcIdentity, User, UserId},
    with_read_only_transaction, with_transaction,
};

#[allow(unused_lifetimes)] // async_trait macro generates hidden lifetime parameters
#[async_trait::async_trait]
#[cfg_attr(any(test, feature = "test-support"), mockall::automock)]
pub trait AuthService: Send + Sync {
    async fn count(&self) -> Result<i64, Error>;
    async fn store(&self, session: NewSession) -> Result<Session, Error>;
    async fn load(&self, id: &str) -> Result<Option<Session>, Error>;
    async fn delete_by_id(&self, id: &str) -> Result<(), Error>;
    async fn exists(&self, id: &str) -> Result<bool, Error>;
    async fn delete_by_expiry(&self) -> Result<Vec<String>, Error>;
    /// Deletes all of a user's sessions, returning their IDs. Callers must
    /// also evict those IDs from any in-memory session store.
    async fn delete_by_user_id(&self, user_id: UserId) -> Result<Vec<String>, Error>;
    async fn delete_all(&self) -> Result<(), Error>;
    async fn get_ids(&self) -> Result<Vec<String>, Error>;
    async fn is_valid_login(&self, username: &str, password: &str) -> Result<Option<User>, Error>;
    /// Completes a password change required at login, authorised by the current
    /// (temporary) password. Saves the new password, clears the requirement and
    /// deletes the user's sessions in one transaction. The new password's
    /// strength is not checked here: callers must validate it first.
    async fn complete_forced_password_change(&self, username: &str, current_password: &str, new_password: &str) -> Result<ForcedPasswordChange, Error>;
    /// Resolves an OIDC login to a BookBoss user. A user already linked to
    /// `identity` is logged in regardless of `email`. Otherwise the user whose
    /// email matches is linked on first use, provided they are not already
    /// linked to a different identity.
    async fn resolve_oidc_login(&self, identity: OidcIdentity, email: Option<EmailAddress>) -> Result<OidcLoginOutcome, Error>;
}

/// Delay when the user isn't found to normalise response time and prevent
/// username enumeration via timing attacks.
async fn delay_for_unknown_user() {
    tokio::time::sleep(Duration::from_millis(100)).await;
}

/// A session is no longer valid from the instant it expires.
fn is_expired(session: &Session, now: DateTime<Utc>) -> bool {
    session.expires_at <= now
}

pub(crate) struct AuthServiceImpl {
    repository_service: Arc<RepositoryService>,
}

impl AuthServiceImpl {
    pub(crate) fn new(repository_service: Arc<RepositoryService>) -> Self {
        Self { repository_service }
    }
}

#[async_trait::async_trait]
impl AuthService for AuthServiceImpl {
    async fn count(&self) -> Result<i64, Error> {
        with_transaction!(self, session_repository, |tx| session_repository.count(tx).await)
    }

    async fn store(&self, session: NewSession) -> Result<Session, Error> {
        with_transaction!(self, session_repository, |tx| session_repository.store(tx, session).await)
    }

    async fn load(&self, id: &str) -> Result<Option<Session>, Error> {
        let id = id.to_owned();
        let session = with_transaction!(self, session_repository, |tx| session_repository.load(tx, &id).await)?;
        Ok(session.filter(|session| !is_expired(session, Utc::now())))
    }

    async fn delete_by_id(&self, id: &str) -> Result<(), Error> {
        let id = id.to_owned();
        with_transaction!(self, session_repository, |tx| session_repository.delete_by_id(tx, &id).await)
    }

    async fn exists(&self, id: &str) -> Result<bool, Error> {
        let id = id.to_owned();
        with_transaction!(self, session_repository, |tx| session_repository.exists(tx, &id).await)
    }

    async fn delete_by_expiry(&self) -> Result<Vec<String>, Error> {
        with_transaction!(self, session_repository, |tx| session_repository.delete_by_expiry(tx).await)
    }

    async fn delete_by_user_id(&self, user_id: UserId) -> Result<Vec<String>, Error> {
        with_transaction!(self, session_repository, |tx| session_repository.delete_by_user_id(tx, user_id).await)
    }

    async fn delete_all(&self) -> Result<(), Error> {
        with_transaction!(self, session_repository, |tx| session_repository.delete_all(tx).await)
    }

    async fn get_ids(&self) -> Result<Vec<String>, Error> {
        with_transaction!(self, session_repository, |tx| session_repository.get_ids(tx).await)
    }

    async fn resolve_oidc_login(&self, identity: OidcIdentity, email: Option<EmailAddress>) -> Result<OidcLoginOutcome, Error> {
        with_transaction!(self, user_repository, |tx| {
            if let Some(user) = user_repository.find_by_oidc_identity(tx, &identity).await? {
                return Ok(OidcLoginOutcome::LoggedIn(user));
            }
            let Some(email) = email else {
                return Ok(OidcLoginOutcome::MissingEmail);
            };
            let Some(user) = user_repository.find_by_email(tx, &email).await? else {
                return Ok(OidcLoginOutcome::NoSuchUser);
            };
            if user.oidc_identity.is_some() {
                return Ok(OidcLoginOutcome::AlreadyLinked(user));
            }
            if !user_repository.link_oidc_identity(tx, user.id, &identity).await? {
                // A concurrent login may have linked this same identity to this
                // same user.
                return match user_repository.find_by_oidc_identity(tx, &identity).await? {
                    Some(linked) if linked.id == user.id => Ok(OidcLoginOutcome::LoggedIn(linked)),
                    _ => Ok(OidcLoginOutcome::AlreadyLinked(user)),
                };
            }
            // Re-read so the returned user carries the bumped `version`.
            let linked = user_repository
                .find_by_id(tx, user.id)
                .await?
                .ok_or(Error::RepositoryError(RepositoryError::NotFound))?;
            Ok(OidcLoginOutcome::Linked(linked))
        })
    }

    async fn is_valid_login(&self, username: &str, password: &str) -> Result<Option<User>, Error> {
        let username = username.to_owned();
        let password = password.to_owned();
        let user = with_read_only_transaction!(self, user_repository, |tx| user_repository.find_by_username(tx, &username).await)?;
        match user {
            Some(user) if user.check_password(&password) => Ok(Some(user)),
            Some(_) => Ok(None),
            None => {
                delay_for_unknown_user().await;
                Ok(None)
            }
        }
    }

    async fn complete_forced_password_change(&self, username: &str, current_password: &str, new_password: &str) -> Result<ForcedPasswordChange, Error> {
        let username = username.to_owned();
        let user = with_read_only_transaction!(self, user_repository, |tx| user_repository.find_by_username(tx, &username).await)?;
        let Some(mut user) = user else {
            delay_for_unknown_user().await;
            return Ok(ForcedPasswordChange::Rejected);
        };
        if !user.check_password(current_password) || !user.change_password_on_login {
            return Ok(ForcedPasswordChange::Rejected);
        }
        if new_password == current_password {
            return Ok(ForcedPasswordChange::Unchanged);
        }

        // Hashing is slow, so do it before opening the write transaction. The
        // version check in `update_user` rejects the save if the user changed
        // (e.g. an admin reset) since it was read.
        user.password_hash = User::encrypt_password(new_password)?;
        user.change_password_on_login = false;

        with_transaction!(self, user_repository, session_repository, |tx| {
            let user = user_repository.update_user(tx, user).await?;
            let ended_session_ids = session_repository.delete_by_user_id(tx, user.id).await?;
            Ok(ForcedPasswordChange::Changed { user, ended_session_ids })
        })
    }
}

#[cfg(test)]
mod tests {
    use std::{collections::HashSet, sync::Arc};

    use chrono::Utc;

    use super::{AuthService, AuthServiceImpl, is_expired};
    use crate::{
        Error, RepositoryError,
        auth::{ForcedPasswordChange, NewSession, OidcLoginOutcome, Session, SessionBuilder, repository::MockSessionRepository},
        user::{OidcIdentity, User, repository::user::MockUserRepository},
    };

    // ─── Helpers ─────────────────────────────────────────────────────────────

    fn create_service(session_mock: MockSessionRepository) -> AuthServiceImpl {
        let repository_service = Arc::new(
            crate::repository::testing::default_repository_service_builder()
                .session_repository(Arc::new(session_mock))
                .build()
                .expect("all fields provided"),
        );
        AuthServiceImpl::new(repository_service)
    }

    fn create_login_service(user_mock: MockUserRepository) -> AuthServiceImpl {
        let repository_service = Arc::new(
            crate::repository::testing::default_repository_service_builder()
                .user_repository(Arc::new(user_mock))
                .build()
                .expect("all fields provided"),
        );
        AuthServiceImpl::new(repository_service)
    }

    fn fake_session(id: &str) -> Session {
        SessionBuilder::default()
            .id(id.to_owned())
            .session("data".to_owned())
            .expires_at(Utc::now() + chrono::Duration::hours(1))
            .build()
            .expect("valid session")
    }

    // ─── count ───────────────────────────────────────────────────────────────

    #[tokio::test]
    async fn test_count_returns_value() {
        let mut session_repo = MockSessionRepository::new();
        session_repo.expect_count().returning(|_| Box::pin(async { Ok(3) }));
        let svc = create_service(session_repo);

        let result = svc.count().await;

        assert!(result.is_ok());
        assert_eq!(result.unwrap(), 3);
    }

    #[tokio::test]
    async fn test_count_propagates_error() {
        let mut session_repo = MockSessionRepository::new();
        session_repo
            .expect_count()
            .returning(|_| Box::pin(async { Err(Error::RepositoryError(RepositoryError::Database("db error".into()))) }));
        let svc = create_service(session_repo);

        let result = svc.count().await;

        assert!(matches!(result, Err(Error::RepositoryError(RepositoryError::Database(_)))));
    }

    // ─── store ───────────────────────────────────────────────────────────────

    #[tokio::test]
    async fn test_store_success() {
        let session = fake_session("sess-1");
        let mut session_repo = MockSessionRepository::new();
        session_repo.expect_store().returning(move |_, _| {
            let session = session.clone();
            Box::pin(async move { Ok(session) })
        });
        let svc = create_service(session_repo);

        let new_session = NewSession::new("sess-1", "data", Utc::now() + chrono::Duration::hours(1)).unwrap();
        let result = svc.store(new_session).await;

        assert!(result.is_ok());
        assert_eq!(result.unwrap().id, "sess-1");
    }

    #[tokio::test]
    async fn test_store_propagates_constraint_error() {
        let mut session_repo = MockSessionRepository::new();
        session_repo
            .expect_store()
            .returning(|_, _| Box::pin(async { Err(Error::RepositoryError(RepositoryError::Constraint("duplicate id".into()))) }));
        let svc = create_service(session_repo);

        let new_session = NewSession::new("sess-1", "data", Utc::now()).unwrap();
        let result = svc.store(new_session).await;

        assert!(matches!(result, Err(Error::RepositoryError(RepositoryError::Constraint(_)))));
    }

    // ─── load ────────────────────────────────────────────────────────────────

    #[tokio::test]
    async fn test_load_found() {
        let session = fake_session("sess-1");
        let mut session_repo = MockSessionRepository::new();
        session_repo.expect_load().returning(move |_, _| {
            let session = session.clone();
            Box::pin(async move { Ok(Some(session)) })
        });
        let svc = create_service(session_repo);

        let result = svc.load("sess-1").await;

        assert!(result.is_ok());
        assert_eq!(result.unwrap().unwrap().id, "sess-1");
    }

    #[tokio::test]
    async fn test_load_not_found() {
        let mut session_repo = MockSessionRepository::new();
        session_repo.expect_load().returning(|_, _| Box::pin(async { Ok(None) }));
        let svc = create_service(session_repo);

        let result = svc.load("missing").await;

        assert!(result.is_ok());
        assert!(result.unwrap().is_none());
    }

    async fn load_expiring_at(expires_at: chrono::DateTime<Utc>) -> Option<Session> {
        let mut session = fake_session("sess-1");
        session.expires_at = expires_at;
        let mut session_repo = MockSessionRepository::new();
        session_repo.expect_load().returning(move |_, _| {
            let session = session.clone();
            Box::pin(async move { Ok(Some(session)) })
        });
        create_service(session_repo).load("sess-1").await.unwrap()
    }

    #[tokio::test]
    async fn test_load_refuses_an_expired_session() {
        assert!(load_expiring_at(Utc::now() - chrono::Duration::seconds(1)).await.is_none());
    }

    #[tokio::test]
    async fn test_load_refuses_a_session_expiring_now() {
        // `load` reads the clock later, so this is never still valid.
        assert!(load_expiring_at(Utc::now()).await.is_none());
    }

    #[test]
    fn test_is_expired_from_the_instant_of_expiry() {
        let session = fake_session("sess-1");
        let tick = chrono::Duration::nanoseconds(1);

        assert!(!is_expired(&session, session.expires_at - tick));
        assert!(is_expired(&session, session.expires_at));
        assert!(is_expired(&session, session.expires_at + tick));
    }

    // ─── delete_by_id ────────────────────────────────────────────────────────

    #[tokio::test]
    async fn test_delete_by_id_success() {
        let mut session_repo = MockSessionRepository::new();
        session_repo.expect_delete_by_id().returning(|_, _| Box::pin(async { Ok(()) }));
        let svc = create_service(session_repo);

        let result = svc.delete_by_id("sess-1").await;

        result.unwrap();
    }

    #[tokio::test]
    async fn test_delete_by_id_propagates_error() {
        let mut session_repo = MockSessionRepository::new();
        session_repo
            .expect_delete_by_id()
            .returning(|_, _| Box::pin(async { Err(Error::RepositoryError(RepositoryError::NotFound)) }));
        let svc = create_service(session_repo);

        let result = svc.delete_by_id("missing").await;

        assert!(matches!(result, Err(Error::RepositoryError(RepositoryError::NotFound))));
    }

    // ─── exists ──────────────────────────────────────────────────────────────

    #[tokio::test]
    async fn test_exists_true() {
        let mut session_repo = MockSessionRepository::new();
        session_repo.expect_exists().returning(|_, _| Box::pin(async { Ok(true) }));
        let svc = create_service(session_repo);

        let result = svc.exists("sess-1").await;

        assert!(result.is_ok());
        assert!(result.unwrap());
    }

    #[tokio::test]
    async fn test_exists_false() {
        let mut session_repo = MockSessionRepository::new();
        session_repo.expect_exists().returning(|_, _| Box::pin(async { Ok(false) }));
        let svc = create_service(session_repo);

        let result = svc.exists("missing").await;

        assert!(result.is_ok());
        assert!(!result.unwrap());
    }

    // ─── delete_by_expiry ────────────────────────────────────────────────────

    #[tokio::test]
    async fn test_delete_by_expiry_returns_deleted_ids() {
        let ids = vec!["sess-1".to_owned(), "sess-2".to_owned()];
        let mut session_repo = MockSessionRepository::new();
        session_repo.expect_delete_by_expiry().returning(move |_| {
            let ids = ids.clone();
            Box::pin(async move { Ok(ids) })
        });
        let svc = create_service(session_repo);

        let result = svc.delete_by_expiry().await;

        assert!(result.is_ok());
        let deleted = result.unwrap();
        assert_eq!(deleted.len(), 2);
        assert_eq!(deleted[0], "sess-1");
        assert_eq!(deleted[1], "sess-2");
    }

    #[tokio::test]
    async fn test_delete_by_expiry_empty_when_none_expired() {
        let mut session_repo = MockSessionRepository::new();
        session_repo.expect_delete_by_expiry().returning(|_| Box::pin(async { Ok(vec![]) }));
        let svc = create_service(session_repo);

        let result = svc.delete_by_expiry().await;

        assert!(result.is_ok());
        assert!(result.unwrap().is_empty());
    }

    // ─── delete_by_user_id ───────────────────────────────────────────────────

    #[tokio::test]
    async fn test_delete_by_user_id_returns_deleted_ids() {
        let mut session_repo = MockSessionRepository::new();
        session_repo
            .expect_delete_by_user_id()
            .withf(|_, id| *id == 7)
            .times(1)
            .returning(|_, _| Box::pin(async { Ok(vec!["sess-1".to_owned()]) }));
        let svc = create_service(session_repo);

        let deleted = svc.delete_by_user_id(7).await.unwrap();

        assert_eq!(deleted, ["sess-1"]);
    }

    #[tokio::test]
    async fn test_delete_by_user_id_propagates_error() {
        let mut session_repo = MockSessionRepository::new();
        session_repo
            .expect_delete_by_user_id()
            .returning(|_, _| Box::pin(async { Err(Error::RepositoryError(RepositoryError::Database("db error".into()))) }));
        let svc = create_service(session_repo);

        let result = svc.delete_by_user_id(7).await;

        assert!(matches!(result, Err(Error::RepositoryError(RepositoryError::Database(_)))));
    }

    // ─── delete_all ──────────────────────────────────────────────────────────

    #[tokio::test]
    async fn test_delete_all_success() {
        let mut session_repo = MockSessionRepository::new();
        session_repo.expect_delete_all().returning(|_| Box::pin(async { Ok(()) }));
        let svc = create_service(session_repo);

        let result = svc.delete_all().await;

        result.unwrap();
    }

    #[tokio::test]
    async fn test_delete_all_propagates_error() {
        let mut session_repo = MockSessionRepository::new();
        session_repo
            .expect_delete_all()
            .returning(|_| Box::pin(async { Err(Error::RepositoryError(RepositoryError::Database("db error".into()))) }));
        let svc = create_service(session_repo);

        let result = svc.delete_all().await;

        assert!(matches!(result, Err(Error::RepositoryError(RepositoryError::Database(_)))));
    }

    // ─── get_ids ─────────────────────────────────────────────────────────────

    #[tokio::test]
    async fn test_get_ids_returns_all() {
        let ids = vec!["sess-1".to_owned(), "sess-2".to_owned(), "sess-3".to_owned()];
        let mut session_repo = MockSessionRepository::new();
        session_repo.expect_get_ids().returning(move |_| {
            let ids = ids.clone();
            Box::pin(async move { Ok(ids) })
        });
        let svc = create_service(session_repo);

        let result = svc.get_ids().await;

        assert!(result.is_ok());
        let list = result.unwrap();
        assert_eq!(list.len(), 3);
        assert_eq!(list[0], "sess-1");
    }

    #[tokio::test]
    async fn test_get_ids_empty() {
        let mut session_repo = MockSessionRepository::new();
        session_repo.expect_get_ids().returning(|_| Box::pin(async { Ok(vec![]) }));
        let svc = create_service(session_repo);

        let result = svc.get_ids().await;

        assert!(result.is_ok());
        assert!(result.unwrap().is_empty());
    }

    // ─── is_valid_login ──────────────────────────────────────────────────────

    #[tokio::test]
    async fn test_is_valid_login_success() {
        let hash = crate::user::User::encrypt_password("correct-password").unwrap();
        let user = crate::user::User::fake(1, "alice", hash, "alice@example.com", HashSet::new());
        let mut user_repo = MockUserRepository::new();
        user_repo.expect_find_by_username().returning(move |_, _| {
            let user = user.clone();
            Box::pin(async move { Ok(Some(user)) })
        });
        let svc = create_login_service(user_repo);

        let result = svc.is_valid_login("alice", "correct-password").await;

        assert!(result.is_ok());
        let found = result.unwrap().unwrap();
        assert_eq!(found.id, 1);
        assert_eq!(found.username, "alice");
    }

    #[tokio::test]
    async fn test_is_valid_login_case_insensitive_username() {
        let hash = crate::user::User::encrypt_password("correct-password").unwrap();
        let user = crate::user::User::fake(1, "alice", hash, "alice@example.com", HashSet::new());
        let mut user_repo = MockUserRepository::new();
        user_repo.expect_find_by_username().returning(move |_, _| {
            let user = user.clone();
            Box::pin(async move { Ok(Some(user)) })
        });
        let svc = create_login_service(user_repo);

        // Login with "Alice" should resolve to the "alice" user
        let result = svc.is_valid_login("Alice", "correct-password").await;

        assert!(result.is_ok());
        let found = result.unwrap().unwrap();
        assert_eq!(found.username, "alice");
    }

    #[tokio::test]
    async fn test_is_valid_login_wrong_password() {
        let hash = crate::user::User::encrypt_password("correct-password").unwrap();
        let user = crate::user::User::fake(1, "alice", hash, "alice@example.com", HashSet::new());
        let mut user_repo = MockUserRepository::new();
        user_repo.expect_find_by_username().returning(move |_, _| {
            let user = user.clone();
            Box::pin(async move { Ok(Some(user)) })
        });
        let svc = create_login_service(user_repo);

        let result = svc.is_valid_login("alice", "wrong-password").await;

        assert!(result.is_ok());
        assert!(result.unwrap().is_none());
    }

    #[tokio::test]
    async fn test_is_valid_login_user_not_found() {
        let mut user_repo = MockUserRepository::new();
        user_repo.expect_find_by_username().returning(|_, _| Box::pin(async { Ok(None) }));
        let svc = create_login_service(user_repo);

        let result = svc.is_valid_login("nobody", "password").await;

        assert!(result.is_ok());
        assert!(result.unwrap().is_none());
    }

    #[tokio::test]
    async fn test_is_valid_login_propagates_error() {
        let mut user_repo = MockUserRepository::new();
        user_repo
            .expect_find_by_username()
            .returning(|_, _| Box::pin(async { Err(Error::RepositoryError(RepositoryError::Database("db error".into()))) }));
        let svc = create_login_service(user_repo);

        let result = svc.is_valid_login("alice", "password").await;

        assert!(matches!(result, Err(Error::RepositoryError(RepositoryError::Database(_)))));
    }

    // ─── resolve_oidc_login ──────────────────────────────────────────────────

    fn oidc_identity(sub: &str) -> OidcIdentity {
        OidcIdentity {
            issuer: "https://idp.example.com".into(),
            subject: sub.into(),
        }
    }

    fn email(s: &str) -> crate::types::EmailAddress {
        crate::types::EmailAddress::new(s).unwrap()
    }

    #[tokio::test]
    async fn test_resolve_oidc_login_linked_user_ignores_email() {
        let mut user = crate::user::User::fake(1, "alice", "hash", "alice@example.com", HashSet::new());
        user.oidc_identity = Some(oidc_identity("sub-1"));
        let mut repo = MockUserRepository::new();
        repo.expect_find_by_oidc_identity().times(1).returning(move |_, _| {
            let user = user.clone();
            Box::pin(async move { Ok(Some(user)) })
        });
        repo.expect_find_by_email().times(0);
        repo.expect_link_oidc_identity().times(0);
        let svc = create_login_service(repo);

        let result = svc
            .resolve_oidc_login(oidc_identity("sub-1"), Some(email("changed@example.com")))
            .await
            .unwrap();

        assert!(matches!(result, OidcLoginOutcome::LoggedIn(u) if u.id == 1));
    }

    #[tokio::test]
    async fn test_resolve_oidc_login_linked_user_without_email() {
        let user = crate::user::User::fake(1, "alice", "hash", "alice@example.com", HashSet::new());
        let mut repo = MockUserRepository::new();
        repo.expect_find_by_oidc_identity().returning(move |_, _| {
            let user = user.clone();
            Box::pin(async move { Ok(Some(user)) })
        });
        let svc = create_login_service(repo);

        let result = svc.resolve_oidc_login(oidc_identity("sub-1"), None).await.unwrap();

        assert!(matches!(result, OidcLoginOutcome::LoggedIn(_)));
    }

    #[tokio::test]
    async fn test_resolve_oidc_login_links_unlinked_user() {
        let user = crate::user::User::fake(1, "alice", "hash", "alice@example.com", HashSet::new());
        let mut repo = MockUserRepository::new();
        repo.expect_find_by_oidc_identity().returning(|_, _| Box::pin(async { Ok(None) }));
        repo.expect_find_by_email().returning(move |_, _| {
            let user = user.clone();
            Box::pin(async move { Ok(Some(user)) })
        });
        let expected = oidc_identity("sub-1");
        repo.expect_link_oidc_identity()
            .withf(move |_, id, identity| *id == 1 && *identity == expected)
            .times(1)
            .returning(|_, _, _| Box::pin(async { Ok(true) }));
        // The link bumps `version`, so the service must return the re-read row.
        let mut linked = crate::user::User::fake(1, "alice", "hash", "alice@example.com", HashSet::new());
        linked.version = 2;
        linked.oidc_identity = Some(oidc_identity("sub-1"));
        repo.expect_find_by_id().withf(|_, id| *id == 1).times(1).returning(move |_, _| {
            let linked = linked.clone();
            Box::pin(async move { Ok(Some(linked)) })
        });
        let svc = create_login_service(repo);

        let result = svc.resolve_oidc_login(oidc_identity("sub-1"), Some(email("alice@example.com"))).await.unwrap();

        match result {
            OidcLoginOutcome::Linked(u) => {
                assert_eq!(u.oidc_identity, Some(oidc_identity("sub-1")));
                assert_eq!(u.version, 2);
            }
            other => panic!("expected Linked, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn test_resolve_oidc_login_rejects_user_linked_elsewhere() {
        let mut user = crate::user::User::fake(1, "alice", "hash", "alice@example.com", HashSet::new());
        user.oidc_identity = Some(oidc_identity("other"));
        let mut repo = MockUserRepository::new();
        repo.expect_find_by_oidc_identity().returning(|_, _| Box::pin(async { Ok(None) }));
        repo.expect_find_by_email().returning(move |_, _| {
            let user = user.clone();
            Box::pin(async move { Ok(Some(user)) })
        });
        repo.expect_link_oidc_identity().times(0);
        let svc = create_login_service(repo);

        let result = svc.resolve_oidc_login(oidc_identity("sub-1"), Some(email("alice@example.com"))).await.unwrap();

        assert!(matches!(result, OidcLoginOutcome::AlreadyLinked(_)));
    }

    #[tokio::test]
    async fn test_resolve_oidc_login_same_identity_lost_race_logs_in() {
        let user = crate::user::User::fake(1, "alice", "hash", "alice@example.com", HashSet::new());
        let mut linked = user.clone();
        linked.oidc_identity = Some(oidc_identity("sub-1"));
        let mut repo = MockUserRepository::new();
        let mut seq = mockall::Sequence::new();
        repo.expect_find_by_oidc_identity()
            .times(1)
            .in_sequence(&mut seq)
            .returning(|_, _| Box::pin(async { Ok(None) }));
        repo.expect_find_by_email().returning(move |_, _| {
            let user = user.clone();
            Box::pin(async move { Ok(Some(user)) })
        });
        repo.expect_link_oidc_identity().returning(|_, _, _| Box::pin(async { Ok(false) }));
        repo.expect_find_by_oidc_identity().times(1).in_sequence(&mut seq).returning(move |_, _| {
            let linked = linked.clone();
            Box::pin(async move { Ok(Some(linked)) })
        });
        let svc = create_login_service(repo);

        let result = svc.resolve_oidc_login(oidc_identity("sub-1"), Some(email("alice@example.com"))).await.unwrap();

        assert!(matches!(result, OidcLoginOutcome::LoggedIn(u) if u.oidc_identity == Some(oidc_identity("sub-1"))));
    }

    #[tokio::test]
    async fn test_resolve_oidc_login_lost_link_race_rejected() {
        let user = crate::user::User::fake(1, "alice", "hash", "alice@example.com", HashSet::new());
        let mut repo = MockUserRepository::new();
        repo.expect_find_by_oidc_identity().returning(|_, _| Box::pin(async { Ok(None) }));
        repo.expect_find_by_email().returning(move |_, _| {
            let user = user.clone();
            Box::pin(async move { Ok(Some(user)) })
        });
        repo.expect_link_oidc_identity().returning(|_, _, _| Box::pin(async { Ok(false) }));
        let svc = create_login_service(repo);

        let result = svc.resolve_oidc_login(oidc_identity("sub-1"), Some(email("alice@example.com"))).await.unwrap();

        assert!(matches!(result, OidcLoginOutcome::AlreadyLinked(_)));
    }

    #[tokio::test]
    async fn test_resolve_oidc_login_no_such_user() {
        let mut repo = MockUserRepository::new();
        repo.expect_find_by_oidc_identity().returning(|_, _| Box::pin(async { Ok(None) }));
        repo.expect_find_by_email().returning(|_, _| Box::pin(async { Ok(None) }));
        let svc = create_login_service(repo);

        let result = svc.resolve_oidc_login(oidc_identity("sub-1"), Some(email("ghost@example.com"))).await.unwrap();

        assert!(matches!(result, OidcLoginOutcome::NoSuchUser));
    }

    #[tokio::test]
    async fn test_resolve_oidc_login_missing_email() {
        let mut repo = MockUserRepository::new();
        repo.expect_find_by_oidc_identity().returning(|_, _| Box::pin(async { Ok(None) }));
        repo.expect_find_by_email().times(0);
        let svc = create_login_service(repo);

        let result = svc.resolve_oidc_login(oidc_identity("sub-1"), None).await.unwrap();

        assert!(matches!(result, OidcLoginOutcome::MissingEmail));
    }

    #[tokio::test]
    async fn test_resolve_oidc_login_propagates_link_constraint_error() {
        let user = crate::user::User::fake(1, "alice", "hash", "alice@example.com", HashSet::new());
        let mut repo = MockUserRepository::new();
        repo.expect_find_by_oidc_identity().returning(|_, _| Box::pin(async { Ok(None) }));
        repo.expect_find_by_email().returning(move |_, _| {
            let user = user.clone();
            Box::pin(async move { Ok(Some(user)) })
        });
        repo.expect_link_oidc_identity()
            .returning(|_, _, _| Box::pin(async { Err(Error::RepositoryError(RepositoryError::Constraint("dup".into()))) }));
        let svc = create_login_service(repo);

        let result = svc.resolve_oidc_login(oidc_identity("sub-1"), Some(email("alice@example.com"))).await;

        assert!(matches!(result, Err(Error::RepositoryError(RepositoryError::Constraint(_)))));
    }

    // ─── complete_forced_password_change ─────────────────────────────────────

    fn forced_user(change_password_on_login: bool) -> User {
        let hash = User::encrypt_password("temp-password").unwrap();
        let mut user = User::fake(7, "alice", hash, "alice@example.com", HashSet::new());
        user.version = 3;
        user.change_password_on_login = change_password_on_login;
        user
    }

    fn user_repo_finding(found: Option<User>) -> MockUserRepository {
        let mut repo = MockUserRepository::new();
        repo.expect_find_by_username()
            .withf(|_, username| username == "alice")
            .times(1)
            .returning(move |_, _| {
                let found = found.clone();
                Box::pin(async move { Ok(found) })
            });
        repo
    }

    fn create_forced_change_service(user_mock: MockUserRepository, session_mock: MockSessionRepository) -> AuthServiceImpl {
        let repository_service = Arc::new(
            crate::repository::testing::default_repository_service_builder()
                .user_repository(Arc::new(user_mock))
                .session_repository(Arc::new(session_mock))
                .build()
                .expect("all fields provided"),
        );
        AuthServiceImpl::new(repository_service)
    }

    /// Runs the change against mocks that fail the test if anything is saved or
    /// any session is deleted.
    async fn forced_change_without_writes(found: Option<User>, current: &str, new: &str) -> ForcedPasswordChange {
        let mut user_repo = user_repo_finding(found);
        user_repo.expect_update_user().times(0);
        let mut session_repo = MockSessionRepository::new();
        session_repo.expect_delete_by_user_id().times(0);
        let svc = create_forced_change_service(user_repo, session_repo);

        svc.complete_forced_password_change("alice", current, new).await.unwrap()
    }

    #[tokio::test]
    async fn test_forced_password_change_saves_password_and_ends_sessions() {
        let mut user_repo = user_repo_finding(Some(forced_user(true)));
        user_repo
            .expect_update_user()
            .withf(|_, user| user.id == 7 && user.version == 3 && !user.change_password_on_login && user.check_password("new-password"))
            .times(1)
            .returning(|_, mut user| {
                user.version += 1;
                Box::pin(async move { Ok(user) })
            });
        let mut session_repo = MockSessionRepository::new();
        session_repo
            .expect_delete_by_user_id()
            .withf(|_, id| *id == 7)
            .times(1)
            .returning(|_, _| Box::pin(async { Ok(vec!["sess-1".to_owned(), "sess-2".to_owned()]) }));
        let svc = create_forced_change_service(user_repo, session_repo);

        let result = svc.complete_forced_password_change("alice", "temp-password", "new-password").await.unwrap();

        match result {
            ForcedPasswordChange::Changed { user, ended_session_ids } => {
                assert_eq!(user.version, 4);
                assert!(!user.change_password_on_login);
                assert_eq!(ended_session_ids, ["sess-1", "sess-2"]);
            }
            other => panic!("expected Changed, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn test_forced_password_change_rejects_unknown_user() {
        let result = forced_change_without_writes(None, "temp-password", "new-password").await;

        assert!(matches!(result, ForcedPasswordChange::Rejected));
    }

    #[tokio::test]
    async fn test_forced_password_change_rejects_wrong_password() {
        // Also when the new password equals the wrong one: that must not read
        // as `Unchanged`.
        let result = forced_change_without_writes(Some(forced_user(true)), "wrong", "wrong").await;

        assert!(matches!(result, ForcedPasswordChange::Rejected));
    }

    #[tokio::test]
    async fn test_forced_password_change_rejects_user_without_the_flag() {
        let result = forced_change_without_writes(Some(forced_user(false)), "temp-password", "new-password").await;

        assert!(matches!(result, ForcedPasswordChange::Rejected));
    }

    #[tokio::test]
    async fn test_forced_password_change_reports_an_unchanged_password() {
        let result = forced_change_without_writes(Some(forced_user(true)), "temp-password", "temp-password").await;

        assert!(matches!(result, ForcedPasswordChange::Unchanged));
    }

    #[tokio::test]
    async fn test_forced_password_change_returns_version_conflict() {
        let mut user_repo = user_repo_finding(Some(forced_user(true)));
        user_repo
            .expect_update_user()
            .returning(|_, _| Box::pin(async { Err(Error::RepositoryError(RepositoryError::Conflict)) }));
        let mut session_repo = MockSessionRepository::new();
        session_repo.expect_delete_by_user_id().times(0);
        let svc = create_forced_change_service(user_repo, session_repo);

        let result = svc.complete_forced_password_change("alice", "temp-password", "new-password").await;

        assert!(matches!(result, Err(Error::RepositoryError(RepositoryError::Conflict))));
    }

    #[tokio::test]
    async fn test_forced_password_change_returns_session_delete_error() {
        let mut user_repo = user_repo_finding(Some(forced_user(true)));
        user_repo.expect_update_user().returning(|_, user| Box::pin(async move { Ok(user) }));
        let mut session_repo = MockSessionRepository::new();
        session_repo
            .expect_delete_by_user_id()
            .returning(|_, _| Box::pin(async { Err(Error::RepositoryError(RepositoryError::Database("db error".into()))) }));
        let svc = create_forced_change_service(user_repo, session_repo);

        let result = svc.complete_forced_password_change("alice", "temp-password", "new-password").await;

        assert!(matches!(result, Err(Error::RepositoryError(RepositoryError::Database(_)))));
    }
}
