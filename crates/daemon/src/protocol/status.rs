//! What the daemon says about itself.

use serde::{Deserialize, Serialize};

use super::{AccountInfo, Failure, Held};

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DaemonStatus {
    /// The version of the program that runs as the daemon.
    pub version: String,
    pub state: DaemonState,
    /// Empty until the database is open.
    pub accounts: Vec<AccountStatus>,
}

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DaemonState {
    /// The keychain has not answered yet, most likely because macOS is asking the user.
    WaitingForKeychain,
    Ready,
    /// The database cannot be used.
    Failed(Failure),
}

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AccountStatus {
    pub account: AccountInfo,
    pub state: AccountState,
    /// Removals that the last full run did not make.
    pub held: Vec<Held>,
}

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AccountState {
    /// Nothing is downloaded before the first `sync` by hand.
    AwaitingFirstSync,
    /// Up to date and waiting for new mail.
    Watching,
    Synchronizing,
    /// The last attempt failed and another one follows.
    Retrying(Failure),
    /// The server refused the password; nothing more is tried until a `sync` by hand.
    PasswordRefused,
}
