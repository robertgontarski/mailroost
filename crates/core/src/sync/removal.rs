//! Removes what is gone from the server. This is the only place synchronization deletes a stored
//! message, and every doubt keeps it.
//!
//! A position under an old `UIDVALIDITY` stays until its folder is downloaded again, so the old
//! copy of a message is there until the new one is. It is also what remembers a removal that was
//! held back.

use std::collections::{BTreeMap, BTreeSet};

use rusqlite::{Connection, TransactionBehavior};

use super::plan::{Planned, Snapshot};
use super::{Held, HoldReason, SyncError, SyncSummary};
use crate::db::Database;
use crate::db::accounts::AccountRowId;
use crate::db::mailboxes::{self, MailboxId, MailboxUid, UidValidity};
use crate::db::messages::{self, MessageId};
use crate::db::queue::{self, QueueState};

/// Losing more messages than this at once is never taken on trust.
const MOST_LOST: usize = 1000;
/// Up to this many lost messages their share of the folder does not matter.
const FEW: usize = 5;
const SHARE_PERCENT: usize = 10;

/// Whether losing `lost` of `stored` messages needs the user's consent.
fn mass_removal(stored: usize, lost: usize, list_is_empty: bool) -> Option<HoldReason> {
    if lost == 0 {
        None
    } else if list_is_empty {
        Some(HoldReason::EmptyList)
    } else if lost > MOST_LOST || (lost > FEW && lost * 100 > stored * SHARE_PERCENT) {
        Some(HoldReason::TooMany)
    } else {
        None
    }
}

type Positions = Vec<(MailboxUid, MessageId)>;

fn positions(connection: &Connection, mailbox: MailboxId) -> Result<Positions, SyncError> {
    Ok(messages::locations(connection, mailbox)?
        .into_iter()
        .map(|(position, id, _)| (position, id))
        .collect())
}

/// How many positions the fullest of the old copies of a folder has. A folder whose `UIDVALIDITY`
/// changed again before it was downloaded holds several, of the same mail.
fn largest_copy(old: &Positions) -> usize {
    let mut copies: BTreeMap<UidValidity, usize> = BTreeMap::new();
    for (position, _) in old {
        *copies.entry(position.uidvalidity).or_default() += 1;
    }
    copies.into_values().max().unwrap_or(0)
}

/// The messages that are stored nowhere else than at these positions.
fn doomed(connection: &Connection, removed: &Positions) -> Result<Vec<MessageId>, SyncError> {
    let mut here: BTreeMap<MessageId, u64> = BTreeMap::new();
    for &(_, id) in removed {
        *here.entry(id).or_default() += 1;
    }
    let mut doomed = Vec::new();
    for (id, count) in here {
        if messages::location_count(connection, id)? == count {
            doomed.push(id);
        }
    }
    Ok(doomed)
}

fn remove(
    connection: &Connection,
    removed: &Positions,
    doomed: &[MessageId],
) -> Result<(), SyncError> {
    let removed: Vec<MailboxUid> = removed.iter().map(|&(position, _)| position).collect();
    messages::remove_locations(connection, &removed)?;
    messages::delete(connection, doomed)?;
    Ok(())
}

#[derive(Clone, Copy)]
pub(super) struct Removal<'a> {
    pub(super) account: AccountRowId,
    pub(super) gmail: bool,
    pub(super) allow_mass_delete: bool,
    pub(super) planned: &'a Planned,
    /// Folders whose `UIDVALIDITY` changed after their list was taken.
    pub(super) changed: &'a BTreeSet<MailboxId>,
    /// Messages that may replace stored ones and that the server did not send. They are still
    /// queued, and count as not downloaded, so that consent can end the wait for them.
    pub(super) withheld: &'a [(MailboxId, Option<i64>)],
}

pub(super) fn run(
    database: &mut Database,
    removal: Removal<'_>,
    summary: &mut SyncSummary,
) -> Result<(), SyncError> {
    for snapshot in &removal.planned.folders {
        if !removal.changed.contains(&snapshot.folder.id) {
            folder(database, removal, snapshot, summary)?;
        }
    }
    vanished_folders(database, removal, summary)
}

/// Positions the server's full list no longer has, and those of an old `UIDVALIDITY`.
fn folder(
    database: &mut Database,
    removal: Removal<'_>,
    snapshot: &Snapshot,
    summary: &mut SyncSummary,
) -> Result<(), SyncError> {
    let mailbox = snapshot.folder.id;
    let transaction = database
        .connection_mut()
        .transaction_with_behavior(TransactionBehavior::Immediate)?;

    let mut current = 0;
    let mut missing = Positions::new();
    let mut old = Positions::new();
    let mut here = BTreeSet::new();
    for (position, id) in positions(&transaction, mailbox)? {
        if position.uidvalidity != snapshot.uidvalidity {
            here.insert(id);
            old.push((position, id));
            continue;
        }
        let uid = position.uid;
        let listed = snapshot.listed.contains(&uid);
        // why: a quick pass inside this run stores mail that arrived after the list was taken;
        // counted, it would make a loss look smaller than it is
        if !listed && !snapshot.stored.contains(&uid) {
            continue;
        }
        here.insert(id);
        current += 1;
        // why: only what was stored when the list was taken can be told as gone by that list
        if !listed {
            missing.push((position, id));
        }
    }
    // why: the folder with all mail of Gmail may be listed under another name than before
    if removal.gmail {
        for &(vanished, _) in &removal.planned.vanished {
            for (position, id) in positions(&transaction, vanished)? {
                // why: the folder list cannot tell that mail stored after it was read is gone
                if !removal.planned.vanished_positions.contains(&position) {
                    continue;
                }
                here.insert(id);
                old.push((position, id));
            }
        }
    }

    let missing_count = missing.len();
    let old_count = old.len();
    let largest_copy = largest_copy(&old);
    let mut removed = missing;
    removed.append(&mut old);
    let doomed = doomed(&transaction, &removed)?;
    // why: a plain IMAP copy under a new `UIDVALIDITY` is another row, so what is lost is what the
    // new copies do not make up for
    let (stored, lost) = if removal.gmail || old_count == 0 {
        (here.len(), doomed.len())
    } else {
        let replaced = current - missing_count;
        (
            largest_copy,
            missing_count.max(largest_copy.saturating_sub(replaced)),
        )
    };

    let pending = queue::folder_count(&transaction, mailbox, QueueState::Pending)?;
    let failed = queue::folder_count(&transaction, mailbox, QueueState::Failed)?;
    let withheld = removal.withheld.iter().filter(|(id, _)| *id == mailbox);
    let withheld = withheld.count() as u64;
    // why: a position whose message is also stored elsewhere loses nothing
    let reason = if doomed.is_empty() {
        None
    } else if !snapshot.complete || snapshot.unidentified {
        Some(HoldReason::IncompleteList)
    } else if pending > withheld && (removal.gmail || old_count > 0) {
        Some(HoldReason::DownloadPending)
    } else if removal.allow_mass_delete {
        None
    } else if (failed > 0 || withheld > 0) && old_count > 0 {
        Some(HoldReason::DownloadFailed)
    } else {
        mass_removal(stored, lost, snapshot.listed.is_empty())
    };

    if let Some(reason) = reason {
        summary.held.push(Held {
            folder: snapshot.folder.display.clone(),
            messages: doomed.len() as u64,
            reason,
        });
        return Ok(());
    }
    remove(&transaction, &removed, &doomed)?;
    if snapshot.complete && !snapshot.listed.is_empty() {
        // why: a quick pass inside this run queues or gives up mail that arrived after the list
        // was taken; `highest_uid` may have passed it, so its row is all that remembers it
        let gone: Vec<MailboxUid> = snapshot
            .queued
            .difference(&snapshot.listed)
            .map(|&uid| MailboxUid {
                mailbox,
                uidvalidity: snapshot.uidvalidity,
                uid,
            })
            .collect();
        queue::remove(&transaction, &gone)?;
    }
    transaction.commit()?;
    // why: under a new `UIDVALIDITY` the old copies of plain IMAP are replaced, not lost
    summary.removed += if removal.gmail || old_count == 0 {
        doomed.len() as u64
    } else {
        lost as u64
    };
    Ok(())
}

/// Folders the server's list no longer has. A renamed folder is one of them, and a new one beside.
fn vanished_folders(
    database: &mut Database,
    removal: Removal<'_>,
    summary: &mut SyncSummary,
) -> Result<(), SyncError> {
    let planned = removal.planned;
    if planned.vanished.is_empty() {
        return Ok(());
    }
    let waiting = !summary.unopened_folders.is_empty()
        || !summary.changed_folders.is_empty()
        || queue::count(database.connection(), removal.account, QueueState::Pending)?
            > removal.withheld.len() as u64;
    // why: a short list of any folder may miss the mail that is now under another name
    let short = planned.folders.iter().any(|folder| !folder.complete);
    let failed = queue::failed_dates(database.connection(), removal.account)?;
    let withheld = removal.withheld.iter().map(|&(_, date)| date);
    let unreplaced = withheld
        .chain(failed)
        .any(|date| planned.may_be_vanished(date));
    let transaction = database
        .connection_mut()
        .transaction_with_behavior(TransactionBehavior::Immediate)?;

    let mut removed = Positions::new();
    let mut folders = Vec::new();
    for (mailbox, name) in &planned.vanished {
        let here = positions(&transaction, *mailbox)?;
        // why: Gmail mail leaves such a folder only when it is found again or removed above
        if removal.gmail && !here.is_empty() {
            continue;
        }
        // why: the folder is back and a quick pass stored, gave up or queued mail there; planning
        // emptied its queue, so any row in it is from such a pass, and the next run looks again
        let arrived = here
            .iter()
            .any(|(position, _)| !planned.vanished_positions.contains(position));
        if arrived
            || queue::folder_count(&transaction, *mailbox, QueueState::Pending)? > 0
            || queue::folder_count(&transaction, *mailbox, QueueState::Failed)? > 0
        {
            continue;
        }
        folders.push((*mailbox, name, here.len()));
        removed.extend(here);
    }

    let doomed = doomed(&transaction, &removed)?;
    let reason = if waiting && !removed.is_empty() {
        Some(HoldReason::DownloadPending)
    } else if short && !removed.is_empty() {
        Some(HoldReason::IncompleteList)
    } else if removal.allow_mass_delete {
        None
    } else if unreplaced && !removed.is_empty() {
        Some(HoldReason::DownloadFailed)
    } else if planned.no_folders {
        Some(HoldReason::EmptyList)
    } else {
        // why: all of their mail goes, so only a handful is taken without consent
        mass_removal(removed.len(), removed.len(), false)
    };
    if let Some(reason) = reason {
        for (_, name, messages) in folders.into_iter().filter(|&(_, _, held)| held > 0) {
            summary.held.push(Held {
                folder: name.clone(),
                messages: messages as u64,
                reason,
            });
        }
        return Ok(());
    }

    remove(&transaction, &removed, &doomed)?;
    for &(mailbox, _, _) in &folders {
        mailboxes::delete(&transaction, mailbox)?;
    }
    transaction.commit()?;
    summary.removed += doomed.len() as u64;
    if !removal.gmail {
        let names = folders.into_iter().map(|(_, name, _)| name.clone());
        summary.removed_folders.extend(names);
    }
    Ok(())
}
