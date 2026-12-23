//! The daemon's log, a file in the data directory. A line holds a time, an account number, an
//! event and a code, never a name, an address, a path of the user or anything from a mail: an
//! [`Event`] has no place to put one.

use std::fs::{self, OpenOptions, Permissions};
use std::io::{self, Write as _};
use std::os::unix::fs::{OpenOptionsExt as _, PermissionsExt as _};
use std::path::{Path, PathBuf};
use std::sync::{Mutex, PoisonError};
use std::time::{SystemTime, UNIX_EPOCH};

use mailroost_core::db::accounts::AccountRowId;
use mailroost_core::drafts::OldVersion;

use crate::protocol::{FailureKind, json_date};
use crate::server::ServeError;

const FILE: &str = "daemon.log";
const PREVIOUS: &str = "daemon.log.1";
/// The size at which the file becomes the previous one, which replaces the one before it.
const LIMIT: u64 = 1024 * 1024;

// why: two lines written at once could both move the file, and the second move would lose the first
static WRITING: Mutex<()> = Mutex::new(());

pub(crate) enum Event<'a> {
    Started,
    Stopped,
    StartFailed(&'a ServeError),
    /// Another daemon serves this data directory; this one waits for it to end.
    Waiting,
    DatabaseOpening,
    DatabaseOpened,
    DatabaseFailed(FailureKind),
    Woke,
    SyncByHand,
    FullPassDone(AccountRowId),
    RemovalHeld(AccountRowId),
    FullPassFailed(AccountRowId, FailureKind),
    QuickPassFailed(AccountRowId, FailureKind),
    PasswordRefused(AccountRowId),
    DraftSaved(AccountRowId),
    DraftReplaced(AccountRowId, OldVersion),
    DraftFailed(AccountRowId, FailureKind),
    ActionLogFailed(FailureKind),
    Panicked {
        file: &'a str,
        line: u32,
    },
}

impl Event<'_> {
    fn text(&self) -> String {
        match self {
            Self::Started => format!("started version={}", env!("CARGO_PKG_VERSION")),
            Self::Stopped => "stopped".to_owned(),
            Self::StartFailed(error) => format!("cannot start code={}", start_code(error)),
            Self::Waiting => "another daemon is running, waiting".to_owned(),
            Self::DatabaseOpening => "database opening".to_owned(),
            Self::DatabaseOpened => "database open".to_owned(),
            Self::DatabaseFailed(kind) => format!("database failed code={}", code(*kind)),
            Self::Woke => "woke from sleep".to_owned(),
            Self::SyncByHand => "synchronization by hand".to_owned(),
            Self::FullPassDone(account) => format!("account={} full pass done", account.0),
            Self::RemovalHeld(account) => format!("account={} removal held back", account.0),
            Self::FullPassFailed(account, kind) => {
                format!(
                    "account={} full pass failed code={}",
                    account.0,
                    code(*kind)
                )
            }
            Self::QuickPassFailed(account, kind) => {
                format!(
                    "account={} quick pass failed code={}",
                    account.0,
                    code(*kind)
                )
            }
            Self::PasswordRefused(account) => format!("account={} password refused", account.0),
            Self::DraftSaved(account) => format!("account={} draft saved", account.0),
            Self::DraftReplaced(account, old) => {
                let old = match old {
                    OldVersion::Moved => "moved",
                    OldVersion::StillThere => "still_there",
                    OldVersion::ChangedMeanwhile => "changed_meanwhile",
                    OldVersion::Unknown => "unknown",
                };
                format!("account={} draft replaced old={old}", account.0)
            }
            Self::DraftFailed(account, kind) => {
                format!("account={} draft failed code={}", account.0, code(*kind))
            }
            Self::ActionLogFailed(kind) => format!("activity log failed code={}", code(*kind)),
            // why: the full path of a source file can name the user who built the program
            Self::Panicked { file, line } => {
                let file = Path::new(file).file_name().unwrap_or_default();
                format!("panic at {}:{line}", file.display())
            }
        }
    }
}

fn code(kind: FailureKind) -> &'static str {
    match kind {
        FailureKind::Other => "other",
        FailureKind::Usage => "usage",
        FailureKind::NotFound => "not_found",
        FailureKind::Authentication => "authentication",
        FailureKind::Server => "server",
        FailureKind::Database => "database",
        FailureKind::Refused => "refused",
    }
}

fn start_code(error: &ServeError) -> &'static str {
    match error {
        ServeError::AlreadyRunning => "already_running",
        ServeError::PathTooLong(_) => "path_too_long",
        ServeError::NotASocket => "not_a_socket",
        ServeError::Directory(_) => "data_directory",
        ServeError::Lock(_) => "lock",
        ServeError::Socket(_) => "socket",
        ServeError::Start(_) => "start",
    }
}

#[derive(Clone)]
pub(crate) struct Log {
    directory: PathBuf,
}

impl Log {
    pub(crate) fn new(data_dir: &Path) -> Self {
        Self {
            directory: data_dir.to_owned(),
        }
    }

    pub(crate) fn write(&self, event: Event<'_>) {
        // why: there is nowhere to report a log that cannot be written
        let _ = self.append(&event.text());
    }

    fn append(&self, text: &str) -> io::Result<()> {
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .ok()
            .and_then(|since| i64::try_from(since.as_secs()).ok());
        let line = format!("{} {text}\n", json_date(now).unwrap_or_default());
        let path = self.directory.join(FILE);
        let _writing = WRITING.lock().unwrap_or_else(PoisonError::into_inner);
        if fs::metadata(&path).is_ok_and(|file| file.len() + line.len() as u64 > LIMIT) {
            fs::rename(&path, self.directory.join(PREVIOUS))?;
        }
        let mut file = OpenOptions::new()
            .append(true)
            .create(true)
            .mode(0o600)
            .open(&path)?;
        // why: the mode above applies only to a file that this call creates
        file.set_permissions(Permissions::from_mode(0o600))?;
        file.write_all(line.as_bytes())
    }
}
