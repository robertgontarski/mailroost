//! Accounts, their passwords and their folders on the server.

use std::num::NonZeroU16;

use mailroost_core::db::accounts::{self, Account};
use mailroost_core::db::mailboxes::MailboxRole;
use mailroost_core::secret_store::Secret;
use mailroost_core::sync;
use serde::{Deserialize, Serialize};

use super::Role;

/// A password on its way to the daemon. It has no `Debug`.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Password(String);

impl Password {
    pub fn new(password: String) -> Self {
        Self(password)
    }

    pub fn into_secret(self) -> Secret {
        Secret::new(self.0)
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AccountKind {
    Gmail,
    Imap,
}

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AccountInfo {
    /// The number a person chooses the account by. An agent gets none: a gap between numbers
    /// would tell it of an account hidden from it.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub id: Option<i64>,
    pub kind: AccountKind,
    pub host: String,
    pub port: NonZeroU16,
    pub login: String,
    pub agent_access: bool,
}

/// A folder on the server, and what synchronization does with it.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Folder {
    pub name: String,
    pub role: Option<FolderRole>,
    /// `None` when the folder is synchronized.
    pub skip: Option<SkipReason>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FolderRole {
    All,
    Archive,
    Drafts,
    Flagged,
    Important,
    Inbox,
    Junk,
    Sent,
    Trash,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SkipReason {
    Junk,
    Trash,
    NotSelectable,
    PartOfAllMail,
}

impl From<accounts::AccountKind> for AccountKind {
    fn from(kind: accounts::AccountKind) -> Self {
        match kind {
            accounts::AccountKind::Gmail => Self::Gmail,
            accounts::AccountKind::Imap => Self::Imap,
        }
    }
}

impl From<Account> for AccountInfo {
    fn from(account: Account) -> Self {
        Self {
            id: Some(account.row_id.0),
            kind: account.kind.into(),
            host: account.host,
            port: account.port,
            login: account.login,
            agent_access: account.agent_access,
        }
    }
}

impl AccountInfo {
    /// The number, for a caller in the user role, which always gets one.
    pub fn number(&self) -> i64 {
        self.id.unwrap_or_default()
    }

    pub(crate) fn seen_by(account: Account, role: Role) -> Self {
        let info = Self::from(account);
        match role {
            Role::User => info,
            Role::Agent => Self { id: None, ..info },
        }
    }
}

impl From<sync::Folder> for Folder {
    fn from(folder: sync::Folder) -> Self {
        Self {
            name: folder.listing.name,
            role: folder.listing.role.map(FolderRole::from),
            skip: folder.skip.map(SkipReason::from),
        }
    }
}

impl From<MailboxRole> for FolderRole {
    fn from(role: MailboxRole) -> Self {
        match role {
            MailboxRole::All => Self::All,
            MailboxRole::Archive => Self::Archive,
            MailboxRole::Drafts => Self::Drafts,
            MailboxRole::Flagged => Self::Flagged,
            MailboxRole::Important => Self::Important,
            MailboxRole::Inbox => Self::Inbox,
            MailboxRole::Junk => Self::Junk,
            MailboxRole::Sent => Self::Sent,
            MailboxRole::Trash => Self::Trash,
        }
    }
}

impl From<sync::SkipReason> for SkipReason {
    fn from(reason: sync::SkipReason) -> Self {
        match reason {
            sync::SkipReason::Junk => Self::Junk,
            sync::SkipReason::Trash => Self::Trash,
            sync::SkipReason::NotSelectable => Self::NotSelectable,
            sync::SkipReason::PartOfAllMail => Self::PartOfAllMail,
        }
    }
}
