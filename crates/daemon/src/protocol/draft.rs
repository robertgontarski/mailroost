//! What a draft starts from, and what became of one that was saved. Nothing here is ever sent.

use serde::{Deserialize, Serialize};

/// What a new draft is. It has no `Debug`, because it is mail content.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DraftStart {
    /// A new mail of the account with this login.
    New { account: String, subject: String },
    /// An answer to a stored message. Its account, thread headers and subject follow from it.
    Reply { id: i64 },
}

/// A draft that the server has confirmed. It has no `Debug`, as it names an account.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DraftSaved {
    /// The login of the account.
    pub account: String,
    /// The number of the new version; `None` until a later synchronization stores it.
    pub id: Option<i64>,
    /// The `Message-ID` Mailroost wrote into the draft.
    pub message_id: String,
    /// What became of the replaced version; `None` for a new draft.
    pub old_version: Option<OldDraft>,
}

/// Where the version that was to be replaced is now.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum OldDraft {
    MovedToTrash,
    /// Still in the drafts folder, beside the new one.
    StillInDrafts,
    /// It was changed or removed on the server meanwhile, and was not moved.
    ChangedMeanwhile,
    Unknown,
}
