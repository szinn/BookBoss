use std::{fmt::Debug, sync::Arc};

use axum_session::{DatabaseError, DatabasePool};
use axum_session_auth::HasPermission;
use bb_core::{CoreServices, auth::NewSession, types::Capability, user::UserId};
use chrono::DateTime;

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

/// Key under which `axum_session_auth` keeps the logged-in user's ID. Must be
/// set on the `AuthConfig`, so that `session_user_id` finds it.
pub(crate) const SESSION_USER_ID_KEY: &str = "user_auth_session_id";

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
        self.core_services
            .auth_service
            .delete_by_expiry()
            .await
            .map_err(|e| DatabaseError::GenericDeleteError(e.to_string()))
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
    use super::session_user_id;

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
