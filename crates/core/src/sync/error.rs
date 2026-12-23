use std::error::Error;
use std::fmt;
use std::io;

use crate::db::DbError;
use crate::imap::ImapError;

/// Why a run ended early. What was stored before stays, and the next run goes on from there.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SyncError {
    /// Another run holds the lock of this data directory.
    AlreadyRunning,
    Lock(io::ErrorKind),
    UnknownAccount,
    /// The Gmail account does not show the folder with all mail.
    AllMailMissing,
    /// A Gmail account on a server without the Gmail extension.
    NotGmail,
    /// The server said to stop, for instance because a quota is used up.
    ServerRefused(ImapError),
    Imap(ImapError),
    /// Many requests or messages failed in a row.
    TooManyFailures,
    /// The caller ended the run between two batches.
    Stopped,
    Db(DbError),
}

impl fmt::Display for SyncError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::AlreadyRunning => f.write_str("another synchronization is already running"),
            Self::Lock(kind) => write!(f, "cannot lock the data directory: {kind}"),
            Self::UnknownAccount => f.write_str("there is no such account"),
            Self::AllMailMissing => f.write_str(
                "Gmail does not show the folder with all mail; in Gmail open Settings, Labels and \
                 turn on \"Show in IMAP\" for \"All Mail\", then run sync again",
            ),
            Self::NotGmail => {
                f.write_str("the server of this Gmail account does not offer the Gmail extension")
            }
            Self::ServerRefused(error) => write!(
                f,
                "the server asked to stop; what was downloaded is kept, try again later: {error}"
            ),
            Self::Imap(error) => error.fmt(f),
            Self::TooManyFailures => f.write_str(
                "too many failures in a row; what was downloaded is kept, try again later",
            ),
            Self::Db(error) => error.fmt(f),
            Self::Stopped => {
                f.write_str("synchronization was stopped; what was downloaded is kept")
            }
        }
    }
}

impl Error for SyncError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match self {
            Self::ServerRefused(error) | Self::Imap(error) => Some(error),
            Self::Db(error) => Some(error),
            _ => None,
        }
    }
}

impl From<DbError> for SyncError {
    fn from(error: DbError) -> Self {
        Self::Db(error)
    }
}

impl From<rusqlite::Error> for SyncError {
    fn from(error: rusqlite::Error) -> Self {
        Self::Db(error.into())
    }
}
