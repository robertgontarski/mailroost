//! Synchronization of one account: decides what to download, in which order, and what one
//! transaction holds.
//!
//! A run lists every folder in full and queues what is new, downloads the queue (newest mail
//! first, one transaction per batch), then compares flags and labels, and removes at the end what
//! is gone from the server. A run that ends early removes nothing. CONDSTORE shortens only the
//! comparison of flags: it says nothing about removed mail.
//!
//! The limit of the account decides about old mail and about a folder that is planned for the
//! first time or again; mail that arrives later is always downloaded.
//!
//! When a folder's `UIDVALIDITY` changes, its Gmail messages are found again by `X-GM-MSGID` and
//! keep their ids. Plain IMAP has no such identity: the folder is downloaded anew under new ids,
//! and the old copies are removed only after that. Until then both are stored. A message the
//! server lists and does not send is asked for again by the next run.
//!
//! A quick pass takes only the mail above the highest UID of every synchronized folder, and on
//! plain IMAP with CONDSTORE the flags that changed. It removes nothing, and leaves a folder that
//! is new, or counts its UIDs anew, to the full run. It can run while a full run is paused between
//! two batches.
//!
//! A folder renamed on a plain IMAP server is a new folder, downloaded under the limit, beside a
//! vanished one. The vanished one is removed like any other, unless a message that could not be
//! downloaded has the date of one of its messages.

mod download;
mod error;
mod folders;
mod lock;
mod message;
mod plan;
mod quick;
mod refresh;
mod remote;
mod removal;

use std::collections::BTreeMap;
use std::fs::File;
use std::ops::ControlFlow;

use crate::db::Database;
use crate::db::accounts::{self, Account, AccountKind, AccountRowId, SyncLimit};
use crate::db::mailboxes::MailboxUid;
use crate::db::queue::{self, QueueErrorCode, QueueState};
use crate::imap::{ImapError, MailSource};

pub use error::SyncError;
pub use folders::{Folder, SkipReason, classify};
pub use quick::{FullPassReason, QuickSummary};

use remote::Remote;

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct SyncOptions {
    /// Replaces the remembered limit of the account; `None` keeps it. A new limit also gives the
    /// mails that failed earlier another try.
    pub limit: Option<SyncLimit>,
    /// Removes also what is held back as a mass removal, in every folder of the account.
    pub allow_mass_delete: bool,
}

/// Why messages the server no longer has stay stored.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HoldReason {
    /// The server listed nothing.
    EmptyList,
    /// More than 1000 messages, or more than 5 that are over 10% of the folder.
    TooMany,
    /// A list is shorter than its folder said it is, or a Gmail message on it could not be
    /// matched against the stored mail that lost its position. A vanished folder waits for the
    /// lists of all the others.
    IncompleteList,
    /// Waiting for queued messages, which may replace these.
    DownloadPending,
    /// Some replacements could not be downloaded.
    DownloadFailed,
}

impl HoldReason {
    /// Whether [`SyncOptions::allow_mass_delete`] removes what is held for this reason.
    pub fn can_be_allowed(self) -> bool {
        matches!(self, Self::EmptyList | Self::TooMany | Self::DownloadFailed)
    }
}

/// A removal that was not made.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Held {
    pub folder: String,
    pub messages: u64,
    pub reason: HoldReason,
}

/// What a run is doing. Holds nothing that comes from a mail, only folder names and counts.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Progress {
    Listing {
        folder: String,
    },
    /// Planning is over and this many messages wait for download.
    Queued {
        total: u64,
    },
    /// `done` messages of `total` are stored, given up or gone from the server.
    Downloaded {
        done: u64,
        total: u64,
    },
    Reconnecting,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SyncSummary {
    /// Messages stored by this run.
    pub downloaded: u64,
    /// Of those, how many could not be read in full.
    pub partial: u64,
    /// Positions of a message that was already stored, now linked to it (Gmail).
    pub linked: u64,
    /// Queued messages the server no longer had.
    pub gone: u64,
    /// Messages this run gave up on.
    pub failed: u64,
    /// Messages of the account that are given up, from this run and earlier ones.
    pub failed_total: u64,
    /// Messages still queued, for a later run.
    pub left: u64,
    pub skipped_folders: Vec<(String, SkipReason)>,
    /// Stored messages whose flags or labels changed.
    pub updated: u64,
    /// Stored messages whose flags or labels the server's answer did not tell.
    pub unchecked: u64,
    /// Messages removed because the server no longer has them.
    pub removed: u64,
    /// Folders removed because the server no longer has them.
    pub removed_folders: Vec<String>,
    /// Removals that were not made, and why.
    pub held: Vec<Held>,
    /// Folders whose `UIDVALIDITY` changed since the last run, taken up again by this one.
    pub rebuilt_folders: Vec<String>,
    /// Folders whose `UIDVALIDITY` changed during the run; the next one takes them up.
    pub changed_folders: Vec<String>,
    /// Folders the server refused to open.
    pub unopened_folders: Vec<String>,
}

/// Why a queued message was given up, as stored in the queue.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FailureCode {
    /// The server's metadata for the message cannot be read.
    Metadata = 1,
    /// The server refused to send it.
    Refused = 2,
    /// The response cannot be read.
    Response = 3,
    TooLarge = 4,
    ParserPanic = 5,
    /// The program died every time it tried this message.
    Crashed = 6,
    /// Neither the structure nor the start of the message can be had.
    Content = 7,
}

impl From<FailureCode> for QueueErrorCode {
    fn from(code: FailureCode) -> Self {
        Self(code as u16)
    }
}

/// A full run between two batches, with nothing in flight and the lock of its account still held.
pub struct Paused<'a> {
    database: &'a mut Database,
    account: AccountRowId,
    // why: the full run downloads these itself, and fails when another pass took one off the queue
    taken: &'a BTreeMap<MailboxUid, Option<i64>>,
}

impl Paused<'_> {
    pub fn database(&self) -> &Database {
        self.database
    }

    pub(crate) fn database_mut(&mut self) -> &mut Database {
        self.database
    }

    /// The lock a write for `account` needs beside the one the paused run holds.
    pub(crate) fn lock_for(&self, account: AccountRowId) -> Result<Option<File>, SyncError> {
        (account != self.account)
            .then(|| lock_account(self.database, account))
            .transpose()
    }

    /// [`quick_sync_account`] from inside the paused run: for its own account under the lock it
    /// holds, for any other under the lock of that one.
    pub async fn quick_sync<S: MailSource>(
        &mut self,
        account: AccountRowId,
        connect: impl AsyncFnMut() -> Result<S, ImapError>,
    ) -> Result<QuickSummary, SyncError> {
        let _lock = self.lock_for(account)?;
        quick::run(self.database, account, connect, self.taken).await
    }
}

async fn pause(
    database: &mut Database,
    account: AccountRowId,
    taken: &BTreeMap<MailboxUid, Option<i64>>,
    between: &mut impl AsyncFnMut(Paused<'_>) -> ControlFlow<()>,
) -> Result<(), SyncError> {
    let paused = Paused {
        database,
        account,
        taken,
    };
    match between(paused).await {
        ControlFlow::Continue(()) => Ok(()),
        ControlFlow::Break(()) => Err(SyncError::Stopped),
    }
}

fn find_account(database: &Database, account: AccountRowId) -> Result<Account, SyncError> {
    accounts::list(database.connection())?
        .into_iter()
        .find(|found| found.row_id == account)
        .ok_or(SyncError::UnknownAccount)
}

/// Excludes every other pass over this account, in this process or another.
pub(crate) fn lock_account(database: &Database, account: AccountRowId) -> Result<File, SyncError> {
    lock::acquire(database.directory(), &find_account(database, account)?.uuid)
}

/// Downloads the mail that arrived in the synchronized folders of the account, and on plain IMAP
/// takes over changed flags. Removes nothing. Nothing changes on the server.
///
/// `connect` is as for [`sync_account`], and the two exclude each other for one account.
pub async fn quick_sync_account<S: MailSource>(
    database: &mut Database,
    account: AccountRowId,
    connect: impl AsyncFnMut() -> Result<S, ImapError>,
) -> Result<QuickSummary, SyncError> {
    let _lock = lock_account(database, account)?;
    quick::run(database, account, connect, &BTreeMap::new()).await
}

/// Brings the stored mail of the account up to date with the server. Nothing changes on the server.
///
/// `connect` returns a logged-in source; it is called again after every failed request, because a
/// failure closes the session. Only one run per account can be active in a data directory; runs of
/// different accounts, each on a connection of its own, go on side by side.
pub async fn sync_account<S: MailSource>(
    database: &mut Database,
    account: AccountRowId,
    connect: impl AsyncFnMut() -> Result<S, ImapError>,
    options: &SyncOptions,
    progress: impl FnMut(Progress),
) -> Result<SyncSummary, SyncError> {
    let go_on = async |_: Paused<'_>| ControlFlow::Continue(());
    sync_account_pausing(database, account, connect, options, progress, go_on).await
}

/// [`sync_account`] that calls `between` between the batches of the download and of the comparison
/// of flags and labels. `Break` ends the run with [`SyncError::Stopped`]: like any run that ends
/// early it removes nothing, and what it stored stays.
pub async fn sync_account_pausing<S: MailSource>(
    database: &mut Database,
    account: AccountRowId,
    connect: impl AsyncFnMut() -> Result<S, ImapError>,
    options: &SyncOptions,
    mut progress: impl FnMut(Progress),
    mut between: impl AsyncFnMut(Paused<'_>) -> ControlFlow<()>,
) -> Result<SyncSummary, SyncError> {
    let _lock = lock_account(database, account)?;
    // why: read again under the lock, as a run that just ended may have changed the limit
    let account = find_account(database, account)?;
    let gmail = account.kind == AccountKind::Gmail;

    let mut remote = Remote::new(connect);
    let mut summary = SyncSummary::default();
    let planned = plan::run(
        database,
        &mut remote,
        &account,
        options,
        &mut summary,
        &mut progress,
    )
    .await?;
    let download::Downloaded {
        mut changed,
        withheld,
    } = download::run(
        database,
        &mut remote,
        (account.row_id, gmail),
        &planned,
        None,
        (&mut summary, &mut progress),
        &mut between,
    )
    .await?;
    let compared = refresh::run(
        database,
        &mut remote,
        (account.row_id, gmail),
        &planned.folders,
        &mut changed,
        &mut summary,
        &mut between,
    )
    .await?;
    let removal = removal::Removal {
        account: account.row_id,
        gmail,
        allow_mass_delete: options.allow_mass_delete,
        planned: &planned,
        changed: &changed,
        withheld: &withheld,
    };
    removal::run(database, removal, &mut summary)?;
    refresh::remember(database, &planned.folders, &compared)?;
    remote.logout().await;

    let connection = database.connection();
    summary.left = queue::count(connection, account.row_id, QueueState::Pending)?;
    summary.failed_total = queue::count(connection, account.row_id, QueueState::Failed)?;
    Ok(summary)
}
