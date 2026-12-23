use chrono::{DateTime, Utc};
use derive_builder::Builder;

use crate::{
    Error,
    user::{User, UserId},
};

#[derive(Debug, Clone, Builder)]
pub struct Session {
    pub id: String,
    pub session: String,
    pub expires_at: DateTime<Utc>,
    #[builder(default = "Utc::now()")]
    pub created_at: DateTime<Utc>,
}

#[derive(Debug, Clone)]
pub struct NewSession {
    pub id: String,
    pub session: String,
    pub expires_at: DateTime<Utc>,
    /// The logged-in user who owns the session; `None` while anonymous.
    pub user_id: Option<UserId>,
}

impl NewSession {
    pub fn new(id: impl Into<String>, session: impl Into<String>, expires_at: DateTime<Utc>) -> Result<Self, Error> {
        Ok(Self {
            id: id.into(),
            session: session.into(),
            expires_at,
            user_id: None,
        })
    }

    #[must_use]
    pub fn with_user_id(mut self, user_id: Option<UserId>) -> Self {
        self.user_id = user_id;
        self
    }
}

/// Result of resolving an OIDC login against BookBoss users.
#[derive(Debug, Clone)]
pub enum OidcLoginOutcome {
    /// Matched by `(iss, sub)`.
    LoggedIn(User),
    /// Matched by email; the identity was stored now.
    Linked(User),
    /// No `(iss, sub)` match and no email match.
    NoSuchUser,
    /// No `(iss, sub)` match and no usable email.
    MissingEmail,
    /// Email matched a user linked to another identity (including a lost race).
    AlreadyLinked(User),
}

/// Result of a forced password change.
#[derive(Debug, Clone)]
#[allow(clippy::large_enum_variant, reason = "short-lived return value; not worth boxing the user")]
pub enum ForcedPasswordChange {
    /// The new password was saved and the user's sessions were deleted.
    /// Callers must also evict `ended_session_ids` from any in-memory session
    /// store.
    Changed { user: User, ended_session_ids: Vec<String> },
    /// The new password equals the current one; nothing was saved.
    Unchanged,
    /// Unknown user, wrong current password, or no change is required. These
    /// are deliberately indistinguishable.
    Rejected,
}
