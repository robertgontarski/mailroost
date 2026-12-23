//! What goes over the socket: one JSON value on each line.
//!
//! A connection starts with the versions: the client sends its version and its [`Role`], the daemon
//! answers with its own version, and both go on only when the two are equal. After that the client
//! sends a [`Request`] and reads [`Response`]s, one request at a time. Closing the connection
//! cancels the request that is running.
//!
//! `folders` and `sync` are answered by several responses, the last of which is [`Response::Done`]
//! or [`Response::Failed`]. Every other request is answered by exactly one response.
//!
//! No type that holds a password, a name, an address or mail content has `Debug`.

mod account;
mod date;
mod failure;
mod mail;
mod status;
mod sync;
mod text;
pub mod wire;

use std::num::NonZeroU16;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

pub use account::{AccountInfo, AccountKind, Folder, FolderRole, Password, SkipReason};
pub use date::json_date;
pub use failure::{Failure, FailureKind};
pub use mail::{
    BodyState, DEFAULT_RESULTS, File, FoundContent, FoundMessage, MAX_RESULTS, MessageContent,
    Person, SCHEMA, SearchResults, ShownMessage, ThreadIds,
};
pub use status::{AccountState, AccountStatus, DaemonState, DaemonStatus};
pub use sync::{Held, HoldReason, Progress, SyncLimit, SyncSummary};
pub use text::{escape_json, fakes_output};

/// Changes with every change of the messages that an older program would not understand.
pub const VERSION: u32 = 2;

const SOCKET_FILE: &str = "daemon.sock";

/// Where the daemon of this data directory listens.
pub fn socket_path(data_dir: &Path) -> PathBuf {
    data_dir.join(SOCKET_FILE)
}

/// Who is at the other end. The daemon decides from it what the connection may do.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Role {
    /// A person at the command line.
    User,
    /// A program that acts for a model; it sees only the accounts opened to agents.
    Agent,
}

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Request {
    /// Asks, before a password is typed, whether the account can be added: answered by
    /// [`Response::Done`], or by a failure when it is already there.
    AccountCheck {
        host: String,
        port: NonZeroU16,
        login: String,
    },
    /// The daemon proves the login, then stores the account and its password.
    AccountAdd {
        host: String,
        port: NonZeroU16,
        login: String,
        password: Password,
    },
    AccountList,
    /// Opens an account to agents, or closes it.
    AgentAccess {
        account: i64,
        allowed: bool,
    },
    /// For each account [`Response::Folders`] or [`Response::AccountFailed`].
    Folders,
    /// For each account [`Response::SyncStarted`], any number of [`Response::SyncWaiting`] and
    /// [`Response::SyncProgress`], then [`Response::SyncFinished`] or
    /// [`Response::AccountFailed`].
    Sync {
        /// `None` keeps the remembered limit of each account.
        limit: Option<SyncLimit>,
        allow_mass_delete: bool,
    },
    Search {
        text: String,
        from: Option<String>,
        /// `None` for the default number of results.
        max: Option<u32>,
    },
    Read {
        id: i64,
    },
    /// The thread of a message: answered by [`Response::Thread`].
    Thread {
        id: i64,
    },
    Status,
}

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Response {
    /// The request is complete.
    Done,
    /// The request as a whole failed.
    Failed(Failure),
    AccountAdded(AccountInfo),
    Accounts(Vec<AccountInfo>),
    /// The account as it is after the change.
    AgentAccessSet(AccountInfo),
    Folders {
        account: AccountInfo,
        folders: Vec<Folder>,
    },
    /// The work on one account failed; the others go on.
    AccountFailed {
        account: AccountInfo,
        failure: Failure,
    },
    SyncStarted(AccountInfo),
    /// The run is queued behind a synchronization in the background.
    SyncWaiting,
    SyncProgress(Progress),
    SyncFinished(SyncSummary),
    Found(SearchResults),
    Message(Box<ShownMessage>),
    Thread(ThreadIds),
    Status(DaemonStatus),
}
