use bb_core::{
    Error, RepositoryError,
    repository::Transaction,
    types::EmailAddress,
    user::{NewUser, OidcIdentity, User, UserId, UserRepository, UserToken},
};
use chrono::Utc;
use sea_orm::{ActiveModelTrait, ActiveValue::Set, ColumnTrait, EntityTrait, ExprTrait, ModelTrait, QueryFilter, QueryOrder, QuerySelect, sea_query::Expr};

use crate::{
    entities::{prelude, users},
    error::handle_dberr,
    transaction::TransactionImpl,
};

impl From<users::Model> for User {
    fn from(model: users::Model) -> Self {
        let token = UserToken::new(model.id as u64);
        let email_address = EmailAddress::new(model.email_address).expect("database email should be valid");
        let capabilities = serde_json::from_str(&model.capabilities).unwrap_or_default();
        let oidc_identity = match (model.oidc_issuer, model.oidc_subject) {
            (Some(issuer), Some(subject)) => Some(OidcIdentity { issuer, subject }),
            _ => None,
        };

        Self {
            id: model.id as u64,
            version: model.version as u64,
            token,
            username: model.username,
            full_name: model.full_name,
            password_hash: model.password_hash,
            email_address,
            capabilities,
            change_password_on_login: model.change_password_on_login,
            oidc_identity,
            created_at: model.created_at.with_timezone(&Utc),
            updated_at: model.updated_at.with_timezone(&Utc),
        }
    }
}

pub(crate) struct UserRepositoryAdapter;

impl UserRepositoryAdapter {
    pub(crate) fn new() -> Self {
        Self
    }
}

#[async_trait::async_trait]
impl UserRepository for UserRepositoryAdapter {
    async fn add_user(&self, transaction: &dyn Transaction, user: NewUser) -> Result<User, Error> {
        let transaction = TransactionImpl::get_db_transaction(transaction)?;

        let token = UserToken::generate();
        let now = Utc::now();
        let capabilities = serde_json::to_string(&user.capabilities).map_err(|e| Error::Infrastructure(e.to_string()))?;

        let model = users::ActiveModel {
            id: Set(token.id() as i64),
            token: Set(token.to_string()),
            username: Set(user.username),
            full_name: Set(user.full_name),
            password_hash: Set(user.password_hash),
            email_address: Set(user.email_address.into_inner()),
            capabilities: Set(capabilities),
            change_password_on_login: Set(user.change_password_on_login),
            oidc_issuer: Set(None),
            oidc_subject: Set(None),
            version: Set(0),
            created_at: Set(now.into()),
            updated_at: Set(now.into()),
        };

        let model = model.insert(transaction).await.map_err(handle_dberr)?;

        Ok(model.into())
    }

    async fn update_user(&self, transaction: &dyn Transaction, user: User) -> Result<User, Error> {
        if user.id == 0 {
            return Err(Error::InvalidId(user.id));
        }
        let transaction = TransactionImpl::get_db_transaction(transaction)?;

        // Lock the row so the version check and the write are atomic: a
        // concurrent writer waits here and then sees the new version. SQLite
        // has no row locks (no clause is emitted) and serialises writers
        // itself.
        let existing = prelude::Users::find_by_id(user.id as i64)
            .lock_exclusive()
            .one(transaction)
            .await
            .map_err(handle_dberr)?
            .ok_or(Error::RepositoryError(RepositoryError::NotFound))?;

        if existing.version != user.version as i64 {
            return Err(Error::RepositoryError(RepositoryError::Conflict));
        }

        let mut updater: users::ActiveModel = existing.clone().into();

        if existing.username != user.username {
            updater.username = Set(user.username);
        }
        if existing.full_name != user.full_name {
            updater.full_name = Set(user.full_name);
        }
        if existing.password_hash != user.password_hash {
            updater.password_hash = Set(user.password_hash);
        }
        if existing.email_address != user.email_address.as_str() {
            updater.email_address = Set(user.email_address.into_inner());
        }
        let new_caps = serde_json::to_string(&user.capabilities).map_err(|e| Error::Infrastructure(e.to_string()))?;
        if existing.capabilities != new_caps {
            updater.capabilities = Set(new_caps);
        }
        if existing.change_password_on_login != user.change_password_on_login {
            updater.change_password_on_login = Set(user.change_password_on_login);
        }

        let result = updater.update(transaction).await.map_err(handle_dberr)?;

        Ok(result.into())
    }

    async fn delete_user(&self, transaction: &dyn Transaction, user: User) -> Result<User, Error> {
        if user.id == 0 {
            return Err(Error::InvalidId(user.id));
        }
        let transaction = TransactionImpl::get_db_transaction(transaction)?;

        // Lock the row so the version check and the delete are atomic, as in
        // `update_user`.
        let existing = prelude::Users::find_by_id(user.id as i64)
            .lock_exclusive()
            .one(transaction)
            .await
            .map_err(handle_dberr)?;

        let Some(existing) = existing else {
            return Err(Error::RepositoryError(RepositoryError::NotFound));
        };

        if existing.version != user.version as i64 {
            return Err(Error::RepositoryError(RepositoryError::Conflict));
        }

        let user: User = existing.clone().into();
        existing.delete(transaction).await.map_err(handle_dberr)?;

        Ok(user)
    }

    async fn list_users(&self, transaction: &dyn Transaction, start_id: Option<UserId>, page_size: Option<u64>) -> Result<Vec<User>, Error> {
        if let Some(page_size) = page_size
            && page_size < 1
        {
            return Err(Error::InvalidPageSize(page_size));
        }

        let transaction = TransactionImpl::get_db_transaction(transaction)?;

        let mut query = prelude::Users::find().order_by_asc(users::Column::Id);

        if let Some(start_id) = start_id {
            query = query.filter(users::Column::Id.gte(start_id as i64));
        }

        if let Some(page_size) = page_size {
            query = query.limit(page_size);
        }

        let users = query.all(transaction).await.map_err(handle_dberr)?;

        Ok(users.into_iter().map(Into::into).collect())
    }

    async fn find_by_id(&self, transaction: &dyn Transaction, id: UserId) -> Result<Option<User>, Error> {
        if id == 0 {
            return Err(Error::InvalidId(id));
        }
        let transaction = TransactionImpl::get_db_transaction(transaction)?;

        Ok(prelude::Users::find_by_id(id as i64)
            .one(transaction)
            .await
            .map_err(handle_dberr)?
            .map(Into::into))
    }

    async fn find_by_username(&self, transaction: &dyn Transaction, username: &str) -> Result<Option<User>, Error> {
        let transaction = TransactionImpl::get_db_transaction(transaction)?;

        Ok(prelude::Users::find()
            .filter(super::lower_name_eq(users::Column::Username, username))
            .one(transaction)
            .await
            .map_err(handle_dberr)?
            .map(Into::into))
    }

    async fn find_by_email(&self, transaction: &dyn Transaction, email: &EmailAddress) -> Result<Option<User>, Error> {
        let transaction = TransactionImpl::get_db_transaction(transaction)?;

        Ok(prelude::Users::find()
            .filter(users::Column::EmailAddress.eq(email.as_str()))
            .one(transaction)
            .await
            .map_err(handle_dberr)?
            .map(Into::into))
    }

    async fn find_by_oidc_identity(&self, transaction: &dyn Transaction, identity: &OidcIdentity) -> Result<Option<User>, Error> {
        let transaction = TransactionImpl::get_db_transaction(transaction)?;

        Ok(prelude::Users::find()
            .filter(users::Column::OidcIssuer.eq(identity.issuer.as_str()))
            .filter(users::Column::OidcSubject.eq(identity.subject.as_str()))
            .one(transaction)
            .await
            .map_err(handle_dberr)?
            .map(Into::into))
    }

    async fn link_oidc_identity(&self, transaction: &dyn Transaction, id: UserId, identity: &OidcIdentity) -> Result<bool, Error> {
        if id == 0 {
            return Err(Error::InvalidId(id));
        }
        let transaction = TransactionImpl::get_db_transaction(transaction)?;

        // Single conditional UPDATE so an existing link is never overwritten.
        // `update_many` bypasses `before_save`, so bump `version` and set
        // `updated_at` explicitly.
        let result = prelude::Users::update_many()
            .col_expr(users::Column::OidcIssuer, Expr::value(identity.issuer.as_str()))
            .col_expr(users::Column::OidcSubject, Expr::value(identity.subject.as_str()))
            .col_expr(users::Column::Version, Expr::col(users::Column::Version).add(1))
            .col_expr(users::Column::UpdatedAt, Expr::value(Utc::now().fixed_offset()))
            .filter(users::Column::Id.eq(id as i64))
            .filter(users::Column::OidcSubject.is_null())
            .exec(transaction)
            .await
            .map_err(handle_dberr)?;

        Ok(result.rows_affected == 1)
    }

    async fn clear_oidc_identity(&self, transaction: &dyn Transaction, id: UserId) -> Result<(), Error> {
        if id == 0 {
            return Err(Error::InvalidId(id));
        }
        let transaction = TransactionImpl::get_db_transaction(transaction)?;

        // rows_affected is not inspected: MySQL reports 0 for no-op updates.
        // `update_many` bypasses `before_save`, so bump `version` and set
        // `updated_at` explicitly.
        prelude::Users::update_many()
            .col_expr(users::Column::OidcIssuer, Expr::value(Option::<String>::None))
            .col_expr(users::Column::OidcSubject, Expr::value(Option::<String>::None))
            .col_expr(users::Column::Version, Expr::col(users::Column::Version).add(1))
            .col_expr(users::Column::UpdatedAt, Expr::value(Utc::now().fixed_offset()))
            .filter(users::Column::Id.eq(id as i64))
            .exec(transaction)
            .await
            .map_err(handle_dberr)?;

        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use std::{collections::HashSet, sync::Arc};

    use bb_core::{
        Error, RepositoryError,
        repository::RepositoryService,
        types::Capability,
        user::{NewUser, OidcIdentity, User},
    };
    use sea_orm::Database;

    use crate::create_repository_service;

    async fn setup() -> Arc<RepositoryService> {
        let db = Database::connect("sqlite::memory:").await.unwrap();

        create_repository_service(db).await.unwrap()
    }

    // ─── add_user ────────────────────────────────────────────────────────────

    #[tokio::test]
    async fn test_add_user_success() {
        let svc = setup().await;
        let tx = svc.repository().begin().await.unwrap();

        let new_user = NewUser::new("alice", "hash", "alice@example.com", HashSet::new(), "Alice", false).unwrap();
        let result = svc.user_repository().add_user(&*tx, new_user).await;

        assert!(result.is_ok());
        let user = result.unwrap();
        assert_ne!(user.id, 0);
        assert_eq!(user.username, "alice");
        assert_eq!(user.email_address.as_str(), "alice@example.com");
        assert!(user.capabilities.is_empty());
    }

    #[tokio::test]
    async fn test_add_user_duplicate_username_fails() {
        let svc = setup().await;
        let tx = svc.repository().begin().await.unwrap();

        svc.user_repository()
            .add_user(
                &*tx,
                NewUser::new("alice", "hash", "alice@example.com", HashSet::new(), "Alice", false).unwrap(),
            )
            .await
            .unwrap();

        let result = svc
            .user_repository()
            .add_user(
                &*tx,
                NewUser::new("alice", "hash2", "alice2@example.com", HashSet::new(), "Alice", false).unwrap(),
            )
            .await;

        assert!(matches!(result, Err(Error::RepositoryError(RepositoryError::Constraint(_)))));
    }

    #[tokio::test]
    async fn test_add_user_duplicate_email_fails() {
        let svc = setup().await;
        let tx = svc.repository().begin().await.unwrap();

        svc.user_repository()
            .add_user(
                &*tx,
                NewUser::new("alice", "hash", "shared@example.com", HashSet::new(), "Alice", false).unwrap(),
            )
            .await
            .unwrap();

        let result = svc
            .user_repository()
            .add_user(&*tx, NewUser::new("bob", "hash2", "shared@example.com", HashSet::new(), "Bob", false).unwrap())
            .await;

        assert!(matches!(result, Err(Error::RepositoryError(RepositoryError::Constraint(_)))));
    }

    #[tokio::test]
    async fn test_add_user_capabilities_round_trip() {
        let svc = setup().await;
        let tx = svc.repository().begin().await.unwrap();

        let caps = HashSet::from([Capability::Admin, Capability::EditBook]);
        let user = svc
            .user_repository()
            .add_user(&*tx, NewUser::new("alice", "hash", "alice@example.com", caps.clone(), "Alice", false).unwrap())
            .await
            .unwrap();

        let found = svc.user_repository().find_by_id(&*tx, user.id).await.unwrap().unwrap();
        assert_eq!(found.capabilities, caps);
    }

    #[tokio::test]
    async fn test_add_user_token_id_consistency() {
        let svc = setup().await;
        let tx = svc.repository().begin().await.unwrap();

        let user = svc
            .user_repository()
            .add_user(
                &*tx,
                NewUser::new("alice", "hash", "alice@example.com", HashSet::new(), "Alice", false).unwrap(),
            )
            .await
            .unwrap();

        assert_eq!(user.token.id(), user.id);
    }

    // ─── find_by_id ──────────────────────────────────────────────────────────

    #[tokio::test]
    async fn test_find_by_id_found() {
        let svc = setup().await;
        let tx = svc.repository().begin().await.unwrap();

        let inserted = svc
            .user_repository()
            .add_user(
                &*tx,
                NewUser::new("alice", "hash", "alice@example.com", HashSet::new(), "Alice", false).unwrap(),
            )
            .await
            .unwrap();

        let result = svc.user_repository().find_by_id(&*tx, inserted.id).await;

        assert!(result.is_ok());
        let user = result.unwrap().unwrap();
        assert_eq!(user.id, inserted.id);
        assert_eq!(user.username, "alice");
    }

    #[tokio::test]
    async fn test_find_by_id_not_found() {
        let svc = setup().await;
        let tx = svc.repository().begin().await.unwrap();

        let result = svc.user_repository().find_by_id(&*tx, 999).await;

        assert!(result.is_ok());
        assert!(result.unwrap().is_none());
    }

    #[tokio::test]
    async fn test_find_by_id_zero_returns_error() {
        let svc = setup().await;
        let tx = svc.repository().begin().await.unwrap();

        let result = svc.user_repository().find_by_id(&*tx, 0).await;

        assert!(matches!(result, Err(Error::InvalidId(0))));
    }

    // ─── find_by_username ────────────────────────────────────────────────────

    #[tokio::test]
    async fn test_find_by_username_found() {
        let svc = setup().await;
        let tx = svc.repository().begin().await.unwrap();

        svc.user_repository()
            .add_user(
                &*tx,
                NewUser::new("alice", "hash", "alice@example.com", HashSet::new(), "Alice", false).unwrap(),
            )
            .await
            .unwrap();

        let result = svc.user_repository().find_by_username(&*tx, "alice").await;

        assert!(result.is_ok());
        let user = result.unwrap().unwrap();
        assert_eq!(user.username, "alice");
        assert_eq!(user.email_address.as_str(), "alice@example.com");
    }

    #[tokio::test]
    async fn test_find_by_username_case_insensitive_stored_lower() {
        let svc = setup().await;
        let tx = svc.repository().begin().await.unwrap();

        svc.user_repository()
            .add_user(
                &*tx,
                NewUser::new("alice", "hash", "alice@example.com", HashSet::new(), "Alice", false).unwrap(),
            )
            .await
            .unwrap();

        // Username stored as "alice", login attempt with "Alice"
        let result = svc.user_repository().find_by_username(&*tx, "Alice").await;

        assert!(result.is_ok());
        let user = result.unwrap().unwrap();
        assert_eq!(user.username, "alice");
    }

    #[tokio::test]
    async fn test_find_by_username_case_insensitive_stored_mixed() {
        let svc = setup().await;
        let tx = svc.repository().begin().await.unwrap();

        svc.user_repository()
            .add_user(
                &*tx,
                NewUser::new("Scotte", "hash", "scotte@example.com", HashSet::new(), "Scotte Zinn", false).unwrap(),
            )
            .await
            .unwrap();

        // Username stored as "Scotte", login attempt with "scotte"
        let result = svc.user_repository().find_by_username(&*tx, "scotte").await;

        assert!(result.is_ok());
        let user = result.unwrap().unwrap();
        assert_eq!(user.username, "Scotte");
    }

    #[tokio::test]
    async fn test_find_by_username_not_found() {
        let svc = setup().await;
        let tx = svc.repository().begin().await.unwrap();

        let result = svc.user_repository().find_by_username(&*tx, "nobody").await;

        assert!(result.is_ok());
        assert!(result.unwrap().is_none());
    }

    // ─── find_by_email ───────────────────────────────────────────────────────

    #[tokio::test]
    async fn test_find_by_email_found() {
        let svc = setup().await;
        let tx = svc.repository().begin().await.unwrap();

        svc.user_repository()
            .add_user(
                &*tx,
                NewUser::new("alice", "hash", "alice@example.com", HashSet::new(), "Alice", false).unwrap(),
            )
            .await
            .unwrap();

        let email = bb_core::types::EmailAddress::new("alice@example.com").unwrap();
        let result = svc.user_repository().find_by_email(&*tx, &email).await;

        assert!(result.is_ok());
        let user = result.unwrap().unwrap();
        assert_eq!(user.username, "alice");
        assert_eq!(user.email_address.as_str(), "alice@example.com");
    }

    #[tokio::test]
    async fn test_find_by_email_not_found() {
        let svc = setup().await;
        let tx = svc.repository().begin().await.unwrap();

        let email = bb_core::types::EmailAddress::new("nobody@example.com").unwrap();
        let result = svc.user_repository().find_by_email(&*tx, &email).await;

        assert!(result.is_ok());
        assert!(result.unwrap().is_none());
    }

    // ─── OIDC identity ───────────────────────────────────────────────────────

    fn oidc(issuer: &str, subject: &str) -> OidcIdentity {
        OidcIdentity {
            issuer: issuer.to_string(),
            subject: subject.to_string(),
        }
    }

    async fn add(svc: &RepositoryService, tx: &dyn bb_core::repository::Transaction, name: &str) -> User {
        svc.user_repository()
            .add_user(
                tx,
                NewUser::new(name, "hash", format!("{name}@example.com"), HashSet::new(), name, false).unwrap(),
            )
            .await
            .unwrap()
    }

    #[tokio::test]
    async fn test_add_user_has_no_oidc_identity() {
        let svc = setup().await;
        let tx = svc.repository().begin().await.unwrap();

        let user = add(&svc, &*tx, "alice").await;

        assert_eq!(user.oidc_identity, None);
    }

    #[tokio::test]
    async fn test_find_by_oidc_identity_found() {
        let svc = setup().await;
        let tx = svc.repository().begin().await.unwrap();
        let alice = add(&svc, &*tx, "alice").await;
        let identity = oidc("https://idp.example", "abc");
        svc.user_repository().link_oidc_identity(&*tx, alice.id, &identity).await.unwrap();

        let found = svc.user_repository().find_by_oidc_identity(&*tx, &identity).await.unwrap().unwrap();

        assert_eq!(found.username, "alice");
        assert_eq!(found.oidc_identity, Some(identity));
    }

    #[tokio::test]
    async fn test_find_by_oidc_identity_not_found() {
        let svc = setup().await;
        let tx = svc.repository().begin().await.unwrap();
        let alice = add(&svc, &*tx, "alice").await;
        svc.user_repository()
            .link_oidc_identity(&*tx, alice.id, &oidc("https://idp.example", "abc"))
            .await
            .unwrap();

        let other_sub = svc
            .user_repository()
            .find_by_oidc_identity(&*tx, &oidc("https://idp.example", "other"))
            .await
            .unwrap();
        let other_iss = svc
            .user_repository()
            .find_by_oidc_identity(&*tx, &oidc("https://other.example", "abc"))
            .await
            .unwrap();

        assert!(other_sub.is_none());
        assert!(other_iss.is_none());
    }

    #[tokio::test]
    async fn test_link_oidc_identity_links_unlinked_user() {
        let svc = setup().await;
        let tx = svc.repository().begin().await.unwrap();
        let alice = add(&svc, &*tx, "alice").await;
        let identity = oidc("https://idp.example", "abc");

        let linked = svc.user_repository().link_oidc_identity(&*tx, alice.id, &identity).await.unwrap();

        assert!(linked);
        let reread = svc.user_repository().find_by_id(&*tx, alice.id).await.unwrap().unwrap();
        assert_eq!(reread.oidc_identity, Some(identity));
    }

    #[tokio::test]
    async fn test_link_oidc_identity_does_not_overwrite_existing() {
        let svc = setup().await;
        let tx = svc.repository().begin().await.unwrap();
        let alice = add(&svc, &*tx, "alice").await;
        let first = oidc("https://idp.example", "abc");

        assert!(svc.user_repository().link_oidc_identity(&*tx, alice.id, &first).await.unwrap());
        let second = svc
            .user_repository()
            .link_oidc_identity(&*tx, alice.id, &oidc("https://idp.example", "xyz"))
            .await
            .unwrap();

        assert!(!second);
        let reread = svc.user_repository().find_by_id(&*tx, alice.id).await.unwrap().unwrap();
        assert_eq!(reread.oidc_identity, Some(first));
    }

    #[tokio::test]
    async fn test_link_same_identity_to_second_user_fails() {
        let svc = setup().await;
        let tx = svc.repository().begin().await.unwrap();
        let alice = add(&svc, &*tx, "alice").await;
        let bob = add(&svc, &*tx, "bob").await;
        let identity = oidc("https://idp.example", "abc");
        svc.user_repository().link_oidc_identity(&*tx, alice.id, &identity).await.unwrap();

        let result = svc.user_repository().link_oidc_identity(&*tx, bob.id, &identity).await;

        assert!(matches!(result, Err(Error::RepositoryError(RepositoryError::Constraint(_)))));
    }

    #[tokio::test]
    async fn test_clear_oidc_identity() {
        let svc = setup().await;
        let tx = svc.repository().begin().await.unwrap();
        let alice = add(&svc, &*tx, "alice").await;
        svc.user_repository()
            .link_oidc_identity(&*tx, alice.id, &oidc("https://idp.example", "abc"))
            .await
            .unwrap();

        svc.user_repository().clear_oidc_identity(&*tx, alice.id).await.unwrap();

        let reread = svc.user_repository().find_by_id(&*tx, alice.id).await.unwrap().unwrap();
        assert_eq!(reread.oidc_identity, None);
        let relinked = svc
            .user_repository()
            .link_oidc_identity(&*tx, alice.id, &oidc("https://idp.example", "new"))
            .await
            .unwrap();
        assert!(relinked);
    }

    #[tokio::test]
    async fn test_update_user_preserves_oidc_identity() {
        let svc = setup().await;
        let tx = svc.repository().begin().await.unwrap();
        let alice = add(&svc, &*tx, "alice").await;
        let identity = oidc("https://idp.example", "abc");
        svc.user_repository().link_oidc_identity(&*tx, alice.id, &identity).await.unwrap();

        let mut user = svc.user_repository().find_by_id(&*tx, alice.id).await.unwrap().unwrap();
        user.full_name = "Alice Changed".to_string();
        user.email_address = bb_core::types::EmailAddress::new("changed@example.com").unwrap();
        user.oidc_identity = None;
        svc.user_repository().update_user(&*tx, user).await.unwrap();

        let reread = svc.user_repository().find_by_id(&*tx, alice.id).await.unwrap().unwrap();
        assert_eq!(reread.full_name, "Alice Changed");
        assert_eq!(reread.oidc_identity, Some(identity));
    }

    #[tokio::test]
    async fn test_link_oidc_identity_bumps_version() {
        let svc = setup().await;
        let tx = svc.repository().begin().await.unwrap();
        let alice = add(&svc, &*tx, "alice").await;

        svc.user_repository()
            .link_oidc_identity(&*tx, alice.id, &oidc("https://idp.example", "abc"))
            .await
            .unwrap();

        let reread = svc.user_repository().find_by_id(&*tx, alice.id).await.unwrap().unwrap();
        assert_eq!(reread.version, alice.version + 1);
    }

    #[tokio::test]
    async fn test_link_oidc_identity_no_op_does_not_bump_version() {
        let svc = setup().await;
        let tx = svc.repository().begin().await.unwrap();
        let alice = add(&svc, &*tx, "alice").await;
        svc.user_repository()
            .link_oidc_identity(&*tx, alice.id, &oidc("https://idp.example", "abc"))
            .await
            .unwrap();
        let linked = svc.user_repository().find_by_id(&*tx, alice.id).await.unwrap().unwrap();

        let relinked = svc
            .user_repository()
            .link_oidc_identity(&*tx, alice.id, &oidc("https://idp.example", "xyz"))
            .await
            .unwrap();

        assert!(!relinked);
        let reread = svc.user_repository().find_by_id(&*tx, alice.id).await.unwrap().unwrap();
        assert_eq!(reread.version, linked.version);
    }

    #[tokio::test]
    async fn test_clear_oidc_identity_bumps_version() {
        let svc = setup().await;
        let tx = svc.repository().begin().await.unwrap();
        let alice = add(&svc, &*tx, "alice").await;
        svc.user_repository()
            .link_oidc_identity(&*tx, alice.id, &oidc("https://idp.example", "abc"))
            .await
            .unwrap();
        let linked = svc.user_repository().find_by_id(&*tx, alice.id).await.unwrap().unwrap();

        svc.user_repository().clear_oidc_identity(&*tx, alice.id).await.unwrap();

        let reread = svc.user_repository().find_by_id(&*tx, alice.id).await.unwrap().unwrap();
        assert_eq!(reread.version, linked.version + 1);
    }

    #[tokio::test]
    async fn test_update_user_with_version_from_before_link_conflicts() {
        let svc = setup().await;
        let tx = svc.repository().begin().await.unwrap();
        let mut stale = add(&svc, &*tx, "alice").await;
        svc.user_repository()
            .link_oidc_identity(&*tx, stale.id, &oidc("https://idp.example", "abc"))
            .await
            .unwrap();

        stale.full_name = "Alice Changed".to_string();
        let result = svc.user_repository().update_user(&*tx, stale).await;

        assert!(matches!(result, Err(Error::RepositoryError(RepositoryError::Conflict))));
    }

    // ─── list_users ──────────────────────────────────────────────────────────

    #[tokio::test]
    async fn test_list_users_returns_all() {
        let svc = setup().await;
        let tx = svc.repository().begin().await.unwrap();

        svc.user_repository()
            .add_user(&*tx, NewUser::new("alice", "h1", "alice@example.com", HashSet::new(), "Alice", false).unwrap())
            .await
            .unwrap();
        svc.user_repository()
            .add_user(&*tx, NewUser::new("bob", "h2", "bob@example.com", HashSet::new(), "Bob", false).unwrap())
            .await
            .unwrap();

        let result = svc.user_repository().list_users(&*tx, None, None).await;

        assert!(result.is_ok());
        assert_eq!(result.unwrap().len(), 2);
    }

    #[tokio::test]
    async fn test_list_users_empty() {
        let svc = setup().await;
        let tx = svc.repository().begin().await.unwrap();

        let result = svc.user_repository().list_users(&*tx, None, None).await;

        assert!(result.is_ok());
        assert!(result.unwrap().is_empty());
    }

    #[tokio::test]
    async fn test_list_users_page_size_zero_returns_error() {
        let svc = setup().await;
        let tx = svc.repository().begin().await.unwrap();

        let result = svc.user_repository().list_users(&*tx, None, Some(0)).await;

        assert!(matches!(result, Err(Error::InvalidPageSize(0))));
    }

    #[tokio::test]
    async fn test_list_users_start_id_filters() {
        let svc = setup().await;
        let tx = svc.repository().begin().await.unwrap();

        svc.user_repository()
            .add_user(&*tx, NewUser::new("alice", "h1", "alice@example.com", HashSet::new(), "Alice", false).unwrap())
            .await
            .unwrap();
        svc.user_repository()
            .add_user(&*tx, NewUser::new("bob", "h2", "bob@example.com", HashSet::new(), "Bob", false).unwrap())
            .await
            .unwrap();

        // IDs are random; get the sorted list first, then use the second id as
        // start_id.
        let all = svc.user_repository().list_users(&*tx, None, None).await.unwrap();
        assert_eq!(all.len(), 2);

        let result = svc.user_repository().list_users(&*tx, Some(all[1].id), None).await.unwrap();

        assert_eq!(result.len(), 1);
        assert_eq!(result[0].id, all[1].id);
    }

    // ─── update_user ─────────────────────────────────────────────────────────

    #[tokio::test]
    async fn test_update_user_success() {
        let svc = setup().await;
        let tx = svc.repository().begin().await.unwrap();

        let mut user = svc
            .user_repository()
            .add_user(
                &*tx,
                NewUser::new("alice", "hash", "alice@example.com", HashSet::new(), "Alice", false).unwrap(),
            )
            .await
            .unwrap();

        user.username = "alice-updated".to_string();
        let result = svc.user_repository().update_user(&*tx, user).await;

        assert!(result.is_ok());
        assert_eq!(result.unwrap().username, "alice-updated");
    }

    #[tokio::test]
    async fn test_update_user_increments_version() {
        let svc = setup().await;
        let tx = svc.repository().begin().await.unwrap();

        let mut user = svc
            .user_repository()
            .add_user(
                &*tx,
                NewUser::new("alice", "hash", "alice@example.com", HashSet::new(), "Alice", false).unwrap(),
            )
            .await
            .unwrap();

        let version_before = user.version;
        user.username = "alice-updated".to_string();
        let updated = svc.user_repository().update_user(&*tx, user).await.unwrap();

        assert_eq!(updated.version, version_before + 1);
    }

    #[tokio::test]
    async fn test_update_user_not_found() {
        let svc = setup().await;
        let tx = svc.repository().begin().await.unwrap();

        let user = User::fake(999, "ghost", "hash", "ghost@example.com", HashSet::new());
        let result = svc.user_repository().update_user(&*tx, user).await;

        assert!(matches!(result, Err(Error::RepositoryError(RepositoryError::NotFound))));
    }

    #[tokio::test]
    async fn test_update_user_version_conflict() {
        let svc = setup().await;
        let tx = svc.repository().begin().await.unwrap();

        let mut user = svc
            .user_repository()
            .add_user(
                &*tx,
                NewUser::new("alice", "hash", "alice@example.com", HashSet::new(), "Alice", false).unwrap(),
            )
            .await
            .unwrap();

        user.version = 99;
        user.username = "alice-updated".to_string();
        let result = svc.user_repository().update_user(&*tx, user).await;

        assert!(matches!(result, Err(Error::RepositoryError(RepositoryError::Conflict))));
    }

    #[tokio::test]
    async fn test_update_user_zero_id_returns_error() {
        let svc = setup().await;
        let tx = svc.repository().begin().await.unwrap();

        let user = User::fake(0, "invalid", "hash", "invalid@example.com", HashSet::new());
        let result = svc.user_repository().update_user(&*tx, user).await;

        assert!(matches!(result, Err(Error::InvalidId(0))));
    }

    // ─── delete_user ─────────────────────────────────────────────────────────

    #[tokio::test]
    async fn test_delete_user_success() {
        let svc = setup().await;
        let tx = svc.repository().begin().await.unwrap();

        let user = svc
            .user_repository()
            .add_user(
                &*tx,
                NewUser::new("alice", "hash", "alice@example.com", HashSet::new(), "Alice", false).unwrap(),
            )
            .await
            .unwrap();
        let id = user.id;

        let result = svc.user_repository().delete_user(&*tx, user).await;

        assert!(result.is_ok());
        assert_eq!(result.unwrap().id, id);
        assert!(svc.user_repository().find_by_id(&*tx, id).await.unwrap().is_none());
    }

    #[tokio::test]
    async fn test_delete_user_not_found() {
        let svc = setup().await;
        let tx = svc.repository().begin().await.unwrap();

        let user = User::fake(999, "ghost", "hash", "ghost@example.com", HashSet::new());
        let result = svc.user_repository().delete_user(&*tx, user).await;

        assert!(matches!(result, Err(Error::RepositoryError(RepositoryError::NotFound))));
    }

    #[tokio::test]
    async fn test_delete_user_version_conflict() {
        let svc = setup().await;
        let tx = svc.repository().begin().await.unwrap();

        let mut user = svc
            .user_repository()
            .add_user(
                &*tx,
                NewUser::new("alice", "hash", "alice@example.com", HashSet::new(), "Alice", false).unwrap(),
            )
            .await
            .unwrap();

        user.version = 99;
        let result = svc.user_repository().delete_user(&*tx, user).await;

        assert!(matches!(result, Err(Error::RepositoryError(RepositoryError::Conflict))));
    }

    #[tokio::test]
    async fn test_delete_user_zero_id_returns_error() {
        let svc = setup().await;
        let tx = svc.repository().begin().await.unwrap();

        let user = User::fake(0, "invalid", "hash", "invalid@example.com", HashSet::new());
        let result = svc.user_repository().delete_user(&*tx, user).await;

        assert!(matches!(result, Err(Error::InvalidId(0))));
    }
}
