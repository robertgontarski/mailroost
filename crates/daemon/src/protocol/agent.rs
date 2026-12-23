//! The log of what agents did. Nothing in it comes from a mail, and of an agent it holds only the
//! numbers it asked about.

use mailroost_core::db::actions::{Action, Outcome};
use serde::{Deserialize, Serialize};

/// The entries of a log request that names no number.
pub const DEFAULT_ACTIONS: u32 = 50;
/// The most entries one log request can be asked for.
pub const MAX_ACTIONS: u32 = 1000;

/// In place of the login of an account that is no longer there.
pub const REMOVED_ACCOUNT: &str = "removed account";

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AgentLog {
    pub schema: u32,
    /// There are older entries than those listed.
    pub truncated: bool,
    /// Newest first.
    pub actions: Vec<AgentAction>,
}

/// It has no `Debug`, as it names an account.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AgentAction {
    pub time: Option<String>,
    pub action: ActionName,
    /// The login of the account, or [`REMOVED_ACCOUNT`]; `None` for an action on no one account.
    pub account: Option<String>,
    pub message_id: Option<i64>,
    pub result: ActionResult,
    /// How many equal refusals of one hour this entry stands for.
    pub count: u32,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ActionName {
    ListAccounts,
    Search,
    Read,
    Thread,
    Status,
    CreateDraft,
    UpdateDraft,
    CheckAccount,
    AddAccount,
    SetAgentAccess,
    Folders,
    Sync,
    ReadLog,
    Unreadable,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ActionResult {
    Ok,
    Failed,
    Usage,
    NotFound,
    Authentication,
    Server,
    Database,
    Refused,
    /// It may or may not have happened.
    Unknown,
}

impl From<Action> for ActionName {
    fn from(action: Action) -> Self {
        match action {
            Action::ListAccounts => Self::ListAccounts,
            Action::Search => Self::Search,
            Action::Read => Self::Read,
            Action::Thread => Self::Thread,
            Action::Status => Self::Status,
            Action::CreateDraft => Self::CreateDraft,
            Action::UpdateDraft => Self::UpdateDraft,
            Action::CheckAccount => Self::CheckAccount,
            Action::AddAccount => Self::AddAccount,
            Action::SetAgentAccess => Self::SetAgentAccess,
            Action::Folders => Self::Folders,
            Action::Sync => Self::Sync,
            Action::ReadLog => Self::ReadLog,
            Action::Unreadable => Self::Unreadable,
        }
    }
}

impl From<Option<Outcome>> for ActionResult {
    fn from(outcome: Option<Outcome>) -> Self {
        match outcome {
            Some(Outcome::Done) => Self::Ok,
            Some(Outcome::Failed) => Self::Failed,
            Some(Outcome::Usage) => Self::Usage,
            Some(Outcome::NotFound) => Self::NotFound,
            Some(Outcome::Authentication) => Self::Authentication,
            Some(Outcome::Server) => Self::Server,
            Some(Outcome::Database) => Self::Database,
            Some(Outcome::Refused) => Self::Refused,
            None => Self::Unknown,
        }
    }
}
