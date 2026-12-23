//! What goes over the socket: one JSON value on each line.
//!
//! A connection starts with the versions: the client sends its version and its [`Role`], the daemon
//! answers with its own version, and both go on only when the two are equal. After that the client
//! sends a [`Request`] and reads [`Response`]s, one request at a time. Closing the connection
//! cancels the request that is running.
//!
//! `folders` and `sync` are answered by several responses, the last of which is [`Response::Done`]
//! or [`Response::Failed`]. Every other request is answered by exactly one response. The accounts of
//! a `sync` run side by side, so their responses come mixed and each says which account it is about.
//!
//! No type that holds a password, a name, an address or mail content has `Debug`.

mod account;
mod agent;
mod date;
mod draft;
mod failure;
mod mail;
mod status;
mod sync;
mod text;
pub mod wire;

use std::num::NonZeroU16;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

pub use account::{
    AccessLevel, AccountChoice, AccountInfo, AccountKind, Folder, FolderRole, Password, SkipReason,
};
pub use agent::{
    ActionName, ActionResult, AgentAction, AgentLog, DEFAULT_ACTIONS, MAX_ACTIONS, REMOVED_ACCOUNT,
};
pub use date::json_date;
pub use draft::{DraftSaved, DraftStart, OldDraft};
pub use failure::{Failure, FailureKind};
pub use mail::{
    BodyState, DEFAULT_RESULTS, File, FoundContent, FoundMessage, MAX_AGENT_SEARCH_BYTES,
    MAX_AGENT_SEARCH_WORDS, MAX_RESULTS, MessageContent, Person, SCHEMA, SearchResults,
    ShownMessage, ThreadIds,
};
pub use status::{AccountState, AccountStatus, DaemonState, DaemonStatus};
pub use sync::{Held, HoldReason, Progress, SyncLimit, SyncSummary};
pub use text::{escape_json, fakes_output};

/// Changes with every change of the messages that an older program would not understand.
pub const VERSION: u32 = 5;

/// The failure of a request the daemon could not read, so nothing was done for it.
pub const UNREADABLE_REQUEST: &str = "the request cannot be read";

/// The failure of a connection of an agent beyond those agents may hold; nothing was done for it.
pub const TOO_MANY_AGENTS: &str =
    "too many calls of agents are open at once; try again when one of them has ended";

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
    /// Changes what agents may do with an account: answered by [`Response::AgentAccessSet`].
    /// `None` keeps what the account has; one of the two has to be given.
    AgentAccess {
        account: i64,
        level: Option<AccessLevel>,
        organize: Option<bool>,
    },
    /// For each account [`Response::Folders`] or [`Response::AccountFailed`].
    Folders {
        /// The number of the only account asked about; `None` for all of them.
        account: Option<i64>,
    },
    /// For each account [`Response::SyncStarted`], any number of [`Response::SyncWaiting`] and
    /// [`Response::SyncProgress`], then [`Response::SyncFinished`] or
    /// [`Response::AccountFailed`].
    Sync {
        /// The number of the only account to synchronize; `None` for all of them.
        account: Option<i64>,
        /// `None` keeps the remembered limit of each account.
        limit: Option<SyncLimit>,
        allow_mass_delete: bool,
    },
    Search {
        /// The only account to search; `None` for all the role may see.
        account: Option<AccountChoice>,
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
    /// Saves a new draft: answered by [`Response::Draft`]. Nothing is sent.
    CreateDraft {
        start: DraftStart,
        /// `None` for nobody, or for whoever an answer goes to.
        to: Option<Vec<Person>>,
        cc: Vec<Person>,
        bcc: Vec<Person>,
        text: String,
    },
    /// Replaces a draft with a new version: answered by [`Response::Draft`]. `None` keeps what the
    /// draft has. Nothing is sent.
    UpdateDraft {
        id: i64,
        to: Option<Vec<Person>>,
        cc: Option<Vec<Person>>,
        bcc: Option<Vec<Person>>,
        subject: Option<String>,
        text: Option<String>,
    },
    /// What agents did: answered by [`Response::AgentLog`]. Only a person may ask.
    AgentLog {
        /// `None` for [`DEFAULT_ACTIONS`].
        max: Option<u32>,
    },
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
    SyncStarted {
        account: AccountInfo,
        /// The request synchronizes more than one account.
        several: bool,
    },
    /// The run of this account is queued behind a synchronization in the background.
    SyncWaiting {
        account: i64,
        /// As in [`Response::SyncStarted`], which this can come before.
        several: bool,
    },
    SyncProgress {
        account: i64,
        progress: Progress,
    },
    SyncFinished {
        account: i64,
        summary: SyncSummary,
    },
    Found(SearchResults),
    Message(Box<ShownMessage>),
    Thread(ThreadIds),
    Status(DaemonStatus),
    Draft(DraftSaved),
    AgentLog(AgentLog),
}
