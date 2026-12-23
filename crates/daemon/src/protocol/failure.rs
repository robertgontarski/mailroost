//! Why the daemon could not do what was asked.

use mailroost_core::db::DbError;
use mailroost_core::imap::{ImapError, ImapErrorKind};
use mailroost_core::secret_store::SecretError;
use mailroost_core::sync::SyncError;
use serde::{Deserialize, Serialize};

/// What a caller can act on; the command line has an exit code for each.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FailureKind {
    Other,
    /// What was asked for makes no sense.
    Usage,
    NotFound,
    /// The mail server refused the login.
    Authentication,
    /// The network or the mail server.
    Server,
    /// The database, its key or a stored password.
    Database,
    /// An agent may not do this.
    Refused,
}

/// It has no `Debug`, as a message can name an account.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Failure {
    pub kind: FailureKind,
    /// For a person. It can name an account, and never holds a password or mail content.
    pub message: String,
}

impl Failure {
    pub fn new(kind: FailureKind, message: impl Into<String>) -> Self {
        Self {
            kind,
            message: message.into(),
        }
    }
}

impl From<DbError> for Failure {
    fn from(error: DbError) -> Self {
        Self::new(FailureKind::Database, error.to_string())
    }
}

impl From<SecretError> for Failure {
    fn from(error: SecretError) -> Self {
        Self::new(FailureKind::Database, error.to_string())
    }
}

impl From<ImapError> for Failure {
    fn from(error: ImapError) -> Self {
        Self::new(imap_kind(error), error.to_string())
    }
}

impl From<SyncError> for Failure {
    fn from(error: SyncError) -> Self {
        let kind = match error {
            SyncError::AlreadyRunning | SyncError::Stopped => FailureKind::Other,
            SyncError::Lock(_) | SyncError::Db(_) => FailureKind::Database,
            SyncError::UnknownAccount => FailureKind::NotFound,
            SyncError::Imap(error) => imap_kind(error),
            SyncError::AllMailMissing
            | SyncError::NotGmail
            | SyncError::ServerRefused(_)
            | SyncError::TooManyFailures => FailureKind::Server,
        };
        Self::new(kind, error.to_string())
    }
}

fn imap_kind(error: ImapError) -> FailureKind {
    if error.kind == ImapErrorKind::LoginRefused {
        FailureKind::Authentication
    } else {
        FailureKind::Server
    }
}
