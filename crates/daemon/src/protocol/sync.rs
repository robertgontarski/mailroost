//! A synchronization a client asked for: its limit, its progress and its outcome.

use std::num::NonZeroU32;

use mailroost_core::db::accounts;
use mailroost_core::sync;
use serde::{Deserialize, Serialize};

use super::SkipReason;

/// How much of the history to keep.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SyncLimit {
    Full,
    Newest(NonZeroU32),
    /// `YYYY-MM-DD`.
    Since(String),
}

impl SyncLimit {
    /// `None` for a date the calendar does not have.
    pub fn to_core(&self) -> Option<accounts::SyncLimit> {
        Some(match self {
            Self::Full => accounts::SyncLimit::Full,
            Self::Newest(count) => accounts::SyncLimit::Newest(*count),
            Self::Since(date) => accounts::SyncLimit::Since(accounts::SinceDate::parse(date)?),
        })
    }
}

impl From<accounts::SyncLimit> for SyncLimit {
    fn from(limit: accounts::SyncLimit) -> Self {
        match limit {
            accounts::SyncLimit::Full => Self::Full,
            accounts::SyncLimit::Newest(count) => Self::Newest(count),
            accounts::SyncLimit::Since(date) => Self::Since(date.to_string()),
        }
    }
}

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Progress {
    Listing { folder: String },
    Queued { total: u64 },
    Downloaded { done: u64, total: u64 },
    Reconnecting,
}

/// [`mailroost_core::sync::SyncSummary`], field by field.
#[derive(Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SyncSummary {
    pub downloaded: u64,
    pub partial: u64,
    pub linked: u64,
    pub gone: u64,
    pub failed: u64,
    pub failed_total: u64,
    pub left: u64,
    pub skipped_folders: Vec<(String, SkipReason)>,
    pub updated: u64,
    pub unchecked: u64,
    pub removed: u64,
    pub removed_folders: Vec<String>,
    pub held: Vec<Held>,
    pub rebuilt_folders: Vec<String>,
    pub changed_folders: Vec<String>,
    pub unopened_folders: Vec<String>,
}

/// A removal that was not made.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Held {
    pub folder: String,
    pub messages: u64,
    pub reason: HoldReason,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum HoldReason {
    EmptyList,
    TooMany,
    IncompleteList,
    DownloadPending,
    DownloadFailed,
}

impl HoldReason {
    /// Whether allowing a mass removal removes what is held for this reason.
    pub fn can_be_allowed(self) -> bool {
        matches!(self, Self::EmptyList | Self::TooMany | Self::DownloadFailed)
    }
}

impl From<sync::Progress> for Progress {
    fn from(progress: sync::Progress) -> Self {
        match progress {
            sync::Progress::Listing { folder } => Self::Listing { folder },
            sync::Progress::Queued { total } => Self::Queued { total },
            sync::Progress::Downloaded { done, total } => Self::Downloaded { done, total },
            sync::Progress::Reconnecting => Self::Reconnecting,
        }
    }
}

impl From<sync::SyncSummary> for SyncSummary {
    fn from(summary: sync::SyncSummary) -> Self {
        // why: without `..`, so that a new count cannot be left out unnoticed
        let sync::SyncSummary {
            downloaded,
            partial,
            linked,
            gone,
            failed,
            failed_total,
            left,
            skipped_folders,
            updated,
            unchecked,
            removed,
            removed_folders,
            held,
            rebuilt_folders,
            changed_folders,
            unopened_folders,
        } = summary;
        Self {
            downloaded,
            partial,
            linked,
            gone,
            failed,
            failed_total,
            left,
            skipped_folders: skipped_folders
                .into_iter()
                .map(|(folder, reason)| (folder, reason.into()))
                .collect(),
            updated,
            unchecked,
            removed,
            removed_folders,
            held: held.into_iter().map(Held::from).collect(),
            rebuilt_folders,
            changed_folders,
            unopened_folders,
        }
    }
}

impl From<sync::Held> for Held {
    fn from(held: sync::Held) -> Self {
        Self {
            folder: held.folder,
            messages: held.messages,
            reason: held.reason.into(),
        }
    }
}

impl From<sync::HoldReason> for HoldReason {
    fn from(reason: sync::HoldReason) -> Self {
        match reason {
            sync::HoldReason::EmptyList => Self::EmptyList,
            sync::HoldReason::TooMany => Self::TooMany,
            sync::HoldReason::IncompleteList => Self::IncompleteList,
            sync::HoldReason::DownloadPending => Self::DownloadPending,
            sync::HoldReason::DownloadFailed => Self::DownloadFailed,
        }
    }
}
