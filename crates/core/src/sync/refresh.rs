//! Brings flags and labels of stored messages up to date.
//!
//! With CONDSTORE only what changed since the last complete run is asked for. Gmail is compared in
//! full all the same: nothing we have says that a changed label raises `MODSEQ`.

use std::collections::{BTreeMap, BTreeSet};
use std::num::NonZeroU64;
use std::ops::ControlFlow;

use rusqlite::TransactionBehavior;

use super::message::stored_flags;
use super::plan::Snapshot;
use super::remote::{Remote, Stop, fetch_each, lost, retried};
use super::{Paused, SyncError, SyncSummary, pause};
use crate::db::Database;
use crate::db::accounts::AccountRowId;
use crate::db::mailboxes::{self, MailboxId, Uid, UidValidity};
use crate::db::messages;
use crate::imap::{FetchRequest, FetchedMessage, ImapError, MailSource, MailboxName, UidSet};

/// Compares every message that was stored before this run and is still on the server. Returns the
/// folders where nothing was left unread.
pub(super) async fn run<S: MailSource, C: AsyncFnMut() -> Result<S, ImapError>>(
    database: &mut Database,
    remote: &mut Remote<S, C>,
    (account, gmail): (AccountRowId, bool),
    folders: &[Snapshot],
    changed: &mut BTreeSet<MailboxId>,
    summary: &mut SyncSummary,
    between: &mut impl AsyncFnMut(Paused<'_>) -> ControlFlow<()>,
) -> Result<BTreeSet<MailboxId>, SyncError> {
    // why: the download is over, so nothing of the queue belongs to this run any more
    let taken = BTreeMap::new();
    let mut compared = BTreeSet::new();
    for snapshot in folders {
        let folder = &snapshot.folder;
        if changed.contains(&folder.id) {
            continue;
        }
        pause(database, account, &taken, between).await?;
        let uids: Vec<Uid> = snapshot
            .stored
            .intersection(&snapshot.listed)
            .copied()
            .collect();
        let since = snapshot.changed_since.filter(|_| !gmail);
        let answers = match since {
            Some(since) => {
                let at = (&folder.name, snapshot.uidvalidity);
                changed_only(remote, at, &uids, since).await
            }
            None => Ok(None),
        };
        let answers = match answers {
            Ok(Some(answers)) => Ok(answers),
            Ok(None) => {
                let between = async || pause(database, account, &taken, between).await;
                every_one(remote, gmail, snapshot, &uids, between).await
            }
            Err(stop) => Err(stop),
        };
        let answers = match answers {
            Ok(answers) => answers,
            Err(Stop::End(error)) => return Err(error),
            Err(Stop::Changed) => {
                changed.insert(folder.id);
                summary.changed_folders.push(folder.display.clone());
                continue;
            }
        };
        summary.unchecked += answers.unreadable;
        let at = (folder.id, snapshot.uidvalidity);
        summary.updated += store(database, gmail, at, &answers.found)?;
        if answers.complete && snapshot.complete {
            compared.insert(folder.id);
        }
    }
    Ok(compared)
}

/// What the server told about the stored messages of one folder.
#[derive(Default)]
pub(super) struct Answers {
    pub(super) found: BTreeMap<Uid, FetchedMessage>,
    pub(super) unreadable: u64,
    /// No message that needed an answer is without one.
    pub(super) complete: bool,
}

/// One request for what changed, however large the folder is. `None` when the server does not
/// answer it in a usable way, so that everything has to be compared.
pub(super) async fn changed_only<S: MailSource, C: AsyncFnMut() -> Result<S, ImapError>>(
    remote: &mut Remote<S, C>,
    (name, uidvalidity): (&MailboxName, UidValidity),
    uids: &[Uid],
    since: NonZeroU64,
) -> Result<Option<Answers>, Stop> {
    let (Some(&first), Some(&last)) = (uids.first(), uids.last()) else {
        return Ok(None);
    };
    let mut request = FetchRequest::new(UidSet::range(first, last));
    request.flags = true;
    request.changed_since = Some(since);
    let mut fetched = match retried(async || remote.fetch(name, uidvalidity, &request).await).await
    {
        Ok(fetched) => fetched,
        Err(Stop::End(SyncError::Imap(error))) if !lost(error) => return Ok(None),
        Err(stop) => return Err(stop),
    };

    // why: the range also covers messages that are not stored; their answers are left alone
    let mut answers = Answers::default();
    for uid in uids {
        match fetched.remove(uid) {
            Some(Ok(message)) => {
                answers.found.insert(*uid, message);
            }
            Some(Err(_)) => answers.unreadable += 1,
            None => {}
        }
    }
    answers.complete = answers.unreadable == 0;
    Ok(Some(answers))
}

async fn every_one<S: MailSource, C: AsyncFnMut() -> Result<S, ImapError>>(
    remote: &mut Remote<S, C>,
    gmail: bool,
    snapshot: &Snapshot,
    uids: &[Uid],
    between: impl AsyncFnMut() -> Result<(), SyncError>,
) -> Result<Answers, Stop> {
    let wanted = |set: UidSet| {
        let mut request = FetchRequest::new(set);
        request.flags = true;
        request.gmail_labels = gmail;
        request
    };
    let mut answers = Answers::default();
    fetch_each(
        remote,
        &snapshot.folder.name,
        snapshot.uidvalidity,
        uids,
        wanted,
        |uid, message| match message {
            Some(message) => {
                answers.found.insert(uid, message);
            }
            None => answers.unreadable += 1,
        },
        between,
    )
    .await?;
    answers.complete = answers.found.len() == uids.len();
    Ok(answers)
}

/// Stores `HIGHESTMODSEQ` for the folders that were compared. Called after the removals, which end
/// the pass over a folder.
pub(super) fn remember(
    database: &mut Database,
    folders: &[Snapshot],
    compared: &BTreeSet<MailboxId>,
) -> Result<(), SyncError> {
    let transaction = database
        .connection_mut()
        .transaction_with_behavior(TransactionBehavior::Immediate)?;
    for snapshot in folders {
        let id = snapshot.folder.id;
        let Some(modseq) = snapshot.highest_modseq.filter(|_| compared.contains(&id)) else {
            continue;
        };
        // why: a message whose removal was held back was not compared, and if the server lists it
        // again, only a full comparison sees what changed meanwhile
        let held = !snapshot.stored.is_subset(&snapshot.listed)
            && messages::locations(&transaction, id)?
                .into_iter()
                .any(|(position, ..)| {
                    position.uidvalidity == snapshot.uidvalidity
                        && snapshot.stored.contains(&position.uid)
                        && !snapshot.listed.contains(&position.uid)
                });
        if !held {
            mailboxes::set_modseq(&transaction, id, snapshot.uidvalidity, modseq)?;
        }
    }
    transaction.commit()?;
    Ok(())
}

/// Returns how many messages changed.
pub(super) fn store(
    database: &mut Database,
    gmail: bool,
    (mailbox, uidvalidity): (MailboxId, UidValidity),
    found: &BTreeMap<Uid, FetchedMessage>,
) -> Result<u64, SyncError> {
    let transaction = database
        .connection_mut()
        .transaction_with_behavior(TransactionBehavior::Immediate)?;
    let mut updated = 0;
    for (position, id, flags) in messages::locations(&transaction, mailbox)? {
        if position.uidvalidity != uidvalidity {
            continue;
        }
        let Some(message) = found.get(&position.uid) else {
            continue;
        };
        let mut differs = false;
        if let Some(current) = message.flags.map(stored_flags)
            && current != flags
        {
            messages::set_flags(&transaction, position, current)?;
            differs = true;
        }
        if gmail
            && let Some(labels) = &message.gmail_labels
            && *labels != messages::labels(&transaction, id)?
        {
            messages::replace_labels(&transaction, id, labels)?;
            differs = true;
        }
        updated += u64::from(differs);
    }
    transaction.commit()?;
    Ok(updated)
}
