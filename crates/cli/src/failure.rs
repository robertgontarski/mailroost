//! Why a command failed, what it says about it and which exit code it gets.

use std::io::{self, Write};

use mailroost_core::db::DbError;
use mailroost_core::imap::{ImapError, ImapErrorKind};
use mailroost_core::secret_store::SecretError;
use mailroost_core::sync::SyncError;

use crate::Exit;
use crate::terminal;

pub(crate) enum Failure {
    /// Writing the output failed.
    Output(io::Error),
    Command {
        exit: Exit,
        message: String,
    },
}

impl Failure {
    pub(crate) fn new(exit: Exit, message: impl Into<String>) -> Self {
        Self::Command {
            exit,
            message: message.into(),
        }
    }

    pub(crate) fn input(error: &io::Error) -> Self {
        Self::new(
            Exit::Failure,
            format!("cannot read the input: {}", error.kind()),
        )
    }
}

/// Writes an error line.
pub(crate) fn report(err: &mut dyn Write, message: &str) {
    // why: an error that cannot be written has nowhere else to go
    let _ = writeln!(err, "error: {}", terminal::line(message));
}

impl From<io::Error> for Failure {
    fn from(error: io::Error) -> Self {
        Self::Output(error)
    }
}

impl From<DbError> for Failure {
    fn from(error: DbError) -> Self {
        Self::new(Exit::Database, error.to_string())
    }
}

impl From<SecretError> for Failure {
    fn from(error: SecretError) -> Self {
        Self::new(Exit::Database, error.to_string())
    }
}

impl From<ImapError> for Failure {
    fn from(error: ImapError) -> Self {
        Self::new(imap_exit(error), error.to_string())
    }
}

impl From<SyncError> for Failure {
    fn from(error: SyncError) -> Self {
        let exit = match error {
            SyncError::AlreadyRunning => Exit::Failure,
            SyncError::Lock(_) | SyncError::Db(_) => Exit::Database,
            SyncError::UnknownAccount => Exit::NotFound,
            SyncError::Imap(error) => imap_exit(error),
            SyncError::AllMailMissing
            | SyncError::NotGmail
            | SyncError::ServerRefused(_)
            | SyncError::TooManyFailures => Exit::Server,
        };
        Self::new(exit, error.to_string())
    }
}

fn imap_exit(error: ImapError) -> Exit {
    if error.kind == ImapErrorKind::LoginRefused {
        Exit::Authentication
    } else {
        Exit::Server
    }
}
