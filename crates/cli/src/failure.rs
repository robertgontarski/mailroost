//! Why a command failed, what it says about it and which exit code it gets.

use std::io::{self, Write};

use mailroost_daemon::client::ClientError;
use mailroost_daemon::protocol::{self, FailureKind};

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

impl From<protocol::Failure> for Failure {
    fn from(failure: protocol::Failure) -> Self {
        let exit = match failure.kind {
            FailureKind::Other | FailureKind::Refused => Exit::Failure,
            FailureKind::Usage => Exit::Usage,
            FailureKind::NotFound => Exit::NotFound,
            FailureKind::Authentication => Exit::Authentication,
            FailureKind::Server => Exit::Server,
            FailureKind::Database => Exit::Database,
        };
        Self::new(exit, failure.message)
    }
}

impl From<ClientError> for Failure {
    fn from(error: ClientError) -> Self {
        let exit = match error {
            ClientError::Failed(failure) => return failure.into(),
            ClientError::NotRunning => Exit::DaemonDown,
            _ => Exit::Failure,
        };
        Self::new(exit, error.to_string())
    }
}
