use std::error::Error;
use std::fmt;

use crate::db::DbError;
use crate::imap::{DraftError, DraftRefusal, ImapError};
use crate::mime::compose::{ComposeError, NotRebuildable};

/// Why a request was turned down with nothing changed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Refusal {
    NoSuchAccount,
    /// Also a number whose draft was replaced.
    NoSuchMessage,
    NotADraft,
    Attachment,
    NotFullyDownloaded,
    /// The draft on the server is gone or no longer says what was read.
    ChangedOnServer,
    /// Whether the draft on the server is the one that was read cannot be told.
    Uncertain,
    NotRebuildable(NotRebuildable),
    Compose(ComposeError),
    /// The server or its folders do not allow it.
    Server(DraftRefusal),
}

/// Neither variant holds anything of a mail.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DraftsError {
    Refused(Refusal),
    /// The server could not be asked or said no; nothing was changed.
    Server(ImapError),
    /// The new version was sent and could not be confirmed: it may or may not be among the drafts.
    /// An older version was not touched.
    Unconfirmed(ImapError),
    /// The database could not be read; nothing was changed.
    Db(DbError),
}

impl fmt::Display for Refusal {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NoSuchAccount => f.write_str("there is no such account"),
            Self::NoSuchMessage => f.write_str("there is no such message"),
            Self::NotADraft => f.write_str("the message is not a draft in the drafts folder"),
            Self::Attachment => f.write_str("the draft has an attachment"),
            Self::NotFullyDownloaded => f.write_str("the draft is not downloaded in full"),
            Self::ChangedOnServer => f.write_str(
                "the draft changed or was removed on the server; synchronize and read it again",
            ),
            Self::Uncertain => f.write_str(
                "it cannot be told for certain that the draft on the server is the one that was read",
            ),
            Self::NotRebuildable(reason) => reason.fmt(f),
            Self::Compose(error) => error.fmt(f),
            Self::Server(refusal) => refusal.fmt(f),
        }
    }
}

impl fmt::Display for DraftsError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Refused(refusal) => refusal.fmt(f),
            Self::Server(error) => error.fmt(f),
            Self::Unconfirmed(error) => write!(
                f,
                "{error}; whether the draft was saved is not known, so look before trying again"
            ),
            Self::Db(error) => error.fmt(f),
        }
    }
}

impl Error for DraftsError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match self {
            Self::Server(error) | Self::Unconfirmed(error) => Some(error),
            Self::Db(error) => Some(error),
            Self::Refused(_) => None,
        }
    }
}

impl From<Refusal> for DraftsError {
    fn from(refusal: Refusal) -> Self {
        Self::Refused(refusal)
    }
}

impl From<DbError> for DraftsError {
    fn from(error: DbError) -> Self {
        Self::Db(error)
    }
}

// why: used only where nothing was changed yet; a change that was sent is handled where it is sent
impl From<DraftError> for DraftsError {
    fn from(error: DraftError) -> Self {
        match error {
            DraftError::Refused(refusal) => Self::Refused(match refusal {
                DraftRefusal::NoSuchDraft | DraftRefusal::FolderRenumbered => {
                    Refusal::ChangedOnServer
                }
                DraftRefusal::NotADraft => Refusal::NotADraft,
                DraftRefusal::Unverified => Refusal::Uncertain,
                other => Refusal::Server(other),
            }),
            DraftError::Failed(error) | DraftError::Unknown(error) => Self::Server(error),
        }
    }
}
