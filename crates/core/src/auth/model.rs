use chrono::{DateTime, Utc};
use derive_builder::Builder;

use crate::{Error, user::User};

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
}

impl NewSession {
    pub fn new(id: impl Into<String>, session: impl Into<String>, expires_at: DateTime<Utc>) -> Result<Self, Error> {
        Ok(Self {
            id: id.into(),
            session: session.into(),
            expires_at,
        })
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
