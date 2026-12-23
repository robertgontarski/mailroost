//! Lists the folders and their messages, and fills the download queue.

use std::cmp::Reverse;
use std::collections::{BTreeMap, BTreeSet};
use std::num::{NonZeroU32, NonZeroU64};

use rusqlite::{Connection, TransactionBehavior};

use super::folders::{Folder, SkipReason, classify};
use super::message::stored_flags;
use super::remote::{Remote, Stop, fetch_each_asking_again, lost, retried};
use super::{Progress, SyncError, SyncOptions, SyncSummary};
use crate::db::accounts::{self, Account, AccountKind, AccountRowId, SyncLimit};
use crate::db::mailboxes::{
    self, MailboxId, MailboxProgress, MailboxRole, MailboxUid, Uid, UidValidity,
};
use crate::db::messages::{self, Flags, MessageId};
use crate::db::queue::{self, QueueState};
use crate::db::{Database, DbError};
use crate::imap::{
    ExaminedMailbox, FetchRequest, FetchedMessage, ImapError, MailSource, MailboxName,
    SearchCriteria, UidSet,
};

/// Messages one `UID SEARCH` answer may hold, roughly: the parser needs time that grows with the
/// square of the line.
const SEARCH_CHUNK: u32 = 50_000;

/// A folder messages are downloaded from.
#[derive(Clone)]
pub(super) struct Active {
    pub(super) id: MailboxId,
    pub(super) name: MailboxName,
    pub(super) display: String,
    pub(super) progress: Option<MailboxProgress>,
}

/// One folder as it was found, before anything of this run was stored.
pub(super) struct Snapshot {
    pub(super) folder: Active,
    pub(super) uidvalidity: UidValidity,
    /// The full list of the server.
    pub(super) listed: BTreeSet<Uid>,
    /// Positions stored before this run, under the current `UIDVALIDITY`.
    pub(super) stored: BTreeSet<Uid>,
    /// Positions queued before this run, pending or failed, under the current `UIDVALIDITY`.
    pub(super) queued: BTreeSet<Uid>,
    /// `false` when the list is shorter than the folder said it is.
    pub(super) complete: bool,
    /// A listed message could not be matched against the stored Gmail mail that lost its position,
    /// so any of that mail may still be on the server.
    pub(super) unidentified: bool,
    /// `HIGHESTMODSEQ` as the folder was opened, before anything of this run was read.
    pub(super) highest_modseq: Option<NonZeroU64>,
    /// Flags need comparing only where `MODSEQ` is above this; `None` compares all of them.
    pub(super) changed_since: Option<NonZeroU64>,
}

pub(super) struct Planned {
    pub(super) folders: Vec<Snapshot>,
    /// Stored folders the server's folder list no longer has, with their names.
    pub(super) vanished: Vec<(MailboxId, String)>,
    /// What the vanished folders held when the folder list was read.
    pub(super) vanished_positions: BTreeSet<MailboxUid>,
    /// The server listed no folder at all.
    pub(super) no_folders: bool,
    /// Plain IMAP: the dates of the mail stored in the vanished folders.
    vanished_dates: BTreeSet<Option<i64>>,
}

impl Planned {
    /// Folders of a quick pass, which lists only new mail and knows of no vanished folder.
    pub(super) fn arrivals(folders: Vec<Snapshot>) -> Self {
        Self {
            folders,
            vanished: Vec::new(),
            vanished_positions: BTreeSet::new(),
            no_folders: false,
            vanished_dates: BTreeSet::new(),
        }
    }

    /// Whether a message of this date may be one of a vanished folder under a new name: a rename
    /// keeps the date, and a date the server never told may be any.
    pub(super) fn may_be_vanished(&self, date: Option<i64>) -> bool {
        !self.vanished_dates.is_empty() && (date.is_none() || self.vanished_dates.contains(&date))
    }
}

/// What finding Gmail messages again needs.
#[derive(Clone, Copy)]
struct Gmail<'a> {
    account: AccountRowId,
    vanished: &'a [(MailboxId, String)],
}

/// A stored Gmail message found again at a new position.
struct Relink {
    position: MailboxUid,
    message: MessageId,
    flags: Flags,
    labels: BTreeSet<String>,
    /// Old positions of the message, which the new one replaces.
    replaces: Vec<MailboxUid>,
}

/// What planning learned about one folder.
struct Listed {
    snapshot: Snapshot,
    /// Never planned, or planned under another `UIDVALIDITY`: the limit decides what it gets.
    fresh: bool,
    /// Arrived since the last run; downloaded whatever the limit is.
    new: BTreeSet<Uid>,
    highest_uid: u32,
    relinks: Vec<Relink>,
    dates: BTreeMap<Uid, Option<i64>>,
}

struct Stored {
    active: Vec<Active>,
    skipped: Vec<MailboxId>,
    vanished: Vec<(MailboxId, String)>,
}

pub(super) async fn run<S: MailSource, C: AsyncFnMut() -> Result<S, ImapError>>(
    database: &mut Database,
    remote: &mut Remote<S, C>,
    account: &Account,
    options: &SyncOptions,
    summary: &mut SyncSummary,
    progress: &mut impl FnMut(Progress),
) -> Result<Planned, SyncError> {
    let gmail = account.kind == AccountKind::Gmail;
    if gmail && !ended(retried(async || remote.has_capability("X-GM-EXT-1").await).await)? {
        return Err(SyncError::NotGmail);
    }
    let condstore = ended(retried(async || remote.has_capability("CONDSTORE").await).await)?;
    let folders = classify(
        account.kind,
        &ended(retried(async || remote.list().await).await)?,
    );
    let no_folders = folders.is_empty();
    if gmail && !shows_all_mail(&folders) {
        return Err(SyncError::AllMailMissing);
    }

    let Stored {
        active,
        skipped,
        vanished,
    } = store_folders(database, account, folders, summary)?;

    let mut listed = Vec::new();
    for folder in active {
        progress(Progress::Listing {
            folder: folder.display.clone(),
        });
        let display = folder.display.clone();
        let examined = match retried(async || remote.examine(&folder.name).await).await {
            Ok(mut examined) => {
                examined.highest_modseq = examined
                    .highest_modseq
                    .filter(|&modseq| condstore && storable(modseq));
                examined
            }
            // why: one folder the server cannot open must not stop the others
            Err(Stop::End(SyncError::Imap(error))) if !gmail && !lost(error) => {
                summary.unopened_folders.push(display);
                continue;
            }
            Err(Stop::End(error)) => return Err(error),
            Err(Stop::Changed) => {
                summary.changed_folders.push(display);
                continue;
            }
        };
        let gmail = gmail.then_some(Gmail {
            account: account.row_id,
            vanished: &vanished,
        });
        let full_dates = options.limit.is_some();
        match list_folder(database, remote, folder, examined, gmail, full_dates).await {
            Ok(found) => {
                if found.snapshot.folder.progress.is_some() && found.fresh {
                    summary.rebuilt_folders.push(display);
                }
                listed.push(found);
            }
            Err(Stop::End(error)) => return Err(error),
            Err(Stop::Changed) => summary.changed_folders.push(display),
        }
    }

    let transaction = database
        .connection_mut()
        .transaction_with_behavior(TransactionBehavior::Immediate)?;
    let unusable = skipped
        .into_iter()
        .chain(vanished.iter().map(|&(id, _)| id));
    for mailbox in unusable {
        // why: a queued UID of such a folder must not be downloaded; if the folder comes back, it
        // is planned anew, so that what is dropped here is queued again
        if queue::retain(&transaction, mailbox, NonZeroU32::MIN, &BTreeSet::new())? > 0 {
            mailboxes::clear_progress(&transaction, mailbox)?;
        }
    }
    if let Some(limit) = options.limit {
        // why: in the same transaction as the queue it shapes, so the two never disagree
        accounts::set_sync_limit(&transaction, account.row_id, limit)?;
        queue::retry_failed(&transaction, account.row_id)?;
    }
    let mut vanished_positions = BTreeSet::new();
    for &(mailbox, _) in &vanished {
        let here = messages::locations(&transaction, mailbox)?;
        vanished_positions.extend(here.into_iter().map(|(position, ..)| position));
    }
    let mut vanished_dates = BTreeSet::new();
    if !gmail {
        for &(mailbox, _) in &vanished {
            vanished_dates.extend(messages::folder_dates(&transaction, mailbox)?);
        }
    }
    let renames = !vanished_dates.is_empty();
    fill_queue(&transaction, account, options, &listed, renames, summary)?;
    let total = queue::count(&transaction, account.row_id, QueueState::Pending)?;
    transaction.commit()?;
    progress(Progress::Queued { total });
    Ok(Planned {
        folders: listed.into_iter().map(|folder| folder.snapshot).collect(),
        vanished,
        vanished_positions,
        no_folders,
        vanished_dates,
    })
}

/// Whether `HIGHESTMODSEQ` can be kept: RFC 7162 limits it to 63 bits, and a larger one could
/// not be stored.
pub(super) fn storable(modseq: NonZeroU64) -> bool {
    i64::try_from(modseq.get()).is_ok()
}

pub(super) fn shows_all_mail(folders: &[Folder]) -> bool {
    folders
        .iter()
        .any(|folder| folder.listing.role == Some(MailboxRole::All) && folder.skip.is_none())
}

pub(super) fn ended<T>(result: Result<T, Stop>) -> Result<T, SyncError> {
    result.map_err(|stop| match stop {
        Stop::End(error) => error,
        // why: no request made outside a folder can end this way
        Stop::Changed => SyncError::TooManyFailures,
    })
}

fn fill_queue(
    connection: &Connection,
    account: &Account,
    options: &SyncOptions,
    listed: &[Listed],
    renames: bool,
    summary: &mut SyncSummary,
) -> Result<(), SyncError> {
    let choose = options.limit.is_some() || listed.iter().any(|folder| folder.fresh);
    let wanted = if choose {
        select(options.limit.unwrap_or(account.limit), listed)
    } else {
        BTreeSet::new()
    };
    for folder in listed {
        let snapshot = &folder.snapshot;
        let mailbox = snapshot.folder.id;
        let mut present = snapshot.stored.clone();
        for relink in &folder.relinks {
            messages::add_location(connection, relink.position, relink.message, relink.flags)?;
            messages::replace_labels(connection, relink.message, &relink.labels)?;
            messages::remove_locations(connection, &relink.replaces)?;
            summary.linked += 1;
            present.insert(relink.position.uid);
        }

        let reselect = folder.fresh || options.limit.is_some();
        let mut queued = folder.new.clone();
        if reselect {
            let first = position(snapshot, Uid::MIN);
            let last = position(snapshot, Uid::MAX);
            queued.extend(wanted.range(first..=last).map(|position| position.uid));
            // why: a limit cannot tell that a mail without a date is outside it, and one that
            // may replace a stored copy is downloaded rather than let that copy go
            if account.kind != AccountKind::Gmail
                && (folder.fresh && renames
                    || messages::has_other_uidvalidity(connection, mailbox, snapshot.uidvalidity)?)
            {
                let undated = |uid: &&Uid| folder.dates.get(uid) == Some(&None);
                queued.extend(snapshot.listed.iter().filter(undated));
            }
        }
        queued.retain(|uid| !present.contains(uid));
        if reselect {
            queue::retain(connection, mailbox, snapshot.uidvalidity, &queued)?;
        }
        for &uid in &queued {
            let date = folder.dates.get(&uid).copied().flatten();
            queue::enqueue(connection, position(snapshot, uid), date)?;
        }
        // why: a short list may miss the replacement of a stored message, and only a folder that
        // is planned anew again is sure to ask for it
        if folder.fresh && !snapshot.complete {
            continue;
        }
        mailboxes::set_progress(
            connection,
            mailbox,
            MailboxProgress {
                uidvalidity: snapshot.uidvalidity,
                highest_uid: folder.highest_uid,
                // why: stored again only when this run has compared the folder, so that one
                // that ends early leaves the next run to compare everything
                modseq: None,
            },
        )?;
    }
    Ok(())
}

/// Writes the server's folder list and tells the folders to use from all the others.
fn store_folders(
    database: &mut Database,
    account: &Account,
    folders: Vec<Folder>,
    summary: &mut SyncSummary,
) -> Result<Stored, SyncError> {
    let transaction = database
        .connection_mut()
        .transaction_with_behavior(TransactionBehavior::Immediate)?;
    let mut found = BTreeMap::new();
    for folder in folders {
        let id = mailboxes::upsert(&transaction, account.row_id, &folder.listing)?;
        found.insert(id, folder);
    }
    let mut sorted = Stored {
        active: Vec::new(),
        skipped: Vec::new(),
        vanished: Vec::new(),
    };
    for stored in mailboxes::list(&transaction, account.row_id)? {
        match found.remove(&stored.id) {
            Some(Folder {
                name,
                skip: None,
                listing,
            }) => sorted.active.push(Active {
                id: stored.id,
                name,
                display: listing.name,
                progress: stored.progress,
            }),
            Some(Folder {
                skip: Some(reason),
                listing,
                ..
            }) => {
                if reason != SkipReason::PartOfAllMail {
                    summary.skipped_folders.push((listing.name, reason));
                }
                sorted.skipped.push(stored.id);
            }
            None => sorted.vanished.push((stored.id, stored.listing.name)),
        }
    }
    transaction.commit()?;
    Ok(sorted)
}

/// The full list of the folder, and the date of every message a decision needs one for.
async fn list_folder<S: MailSource, C: AsyncFnMut() -> Result<S, ImapError>>(
    database: &Database,
    remote: &mut Remote<S, C>,
    folder: Active,
    examined: ExaminedMailbox,
    gmail: Option<Gmail<'_>>,
    full_dates: bool,
) -> Result<Listed, Stop> {
    let uidvalidity = examined.uid_validity;
    let mut listed = BTreeSet::new();
    for criteria in searches(examined) {
        listed.extend(
            retried(async || remote.search(&folder.name, uidvalidity, &criteria).await).await?,
        );
    }

    let connection = database.connection();
    let stored = messages::location_dates(connection, folder.id, uidvalidity).map_err(db)?;
    let mut known = queue::dates(connection, folder.id, uidvalidity).map_err(db)?;
    let queued: BTreeSet<Uid> = known.keys().copied().collect();
    let before = folder
        .progress
        .filter(|progress| progress.uidvalidity == uidvalidity);
    let fresh = before.is_none();
    let mut new: BTreeSet<Uid> = before.map_or_else(BTreeSet::new, |before| {
        listed
            .iter()
            .filter(|uid| uid.get() > before.highest_uid)
            .filter(|uid| !stored.contains_key(uid) && !known.contains_key(uid))
            .copied()
            .collect()
    });
    let (relinks, unidentified) = if let Some(gmail) = gmail {
        let unstored: Vec<Uid> = listed
            .iter()
            .filter(|uid| !stored.contains_key(uid))
            .copied()
            .collect();
        let at = (&folder, uidvalidity);
        relink(database, remote, gmail, at, &unstored, &mut known).await?
    } else {
        (Vec::new(), false)
    };
    for relink in &relinks {
        new.remove(&relink.position.uid);
    }
    let snapshot_stored: BTreeSet<Uid> = stored.keys().copied().collect();
    known.extend(stored);

    let mut dates = BTreeMap::new();
    let mut unknown = Vec::new();
    for &uid in &listed {
        match known.get(&uid) {
            Some(&date) => {
                dates.insert(uid, date);
            }
            None if fresh || full_dates || new.contains(&uid) => unknown.push(uid),
            None => {}
        }
    }
    let wanted = |set| {
        let mut request = FetchRequest::new(set);
        request.internal_date = true;
        request
    };
    let answered = |uid, found: Option<FetchedMessage>| {
        dates.insert(uid, found.and_then(|found| found.internal_date));
    };
    let unanswered = fetch_each_asking_again(
        remote,
        &folder.name,
        uidvalidity,
        &unknown,
        wanted,
        answered,
    )
    .await?;
    // why: the limit chooses among the dated, and `highest_uid` passes them all, so one without an
    // entry would never be downloaded
    dates.extend(unanswered.into_iter().map(|uid| (uid, None)));

    let highest = listed
        .last()
        .map_or(0, |uid| uid.get())
        .max(before.map_or(0, |before| before.highest_uid));
    let complete = u32::try_from(listed.len()).map_or(true, |count| count >= examined.exists);
    Ok(Listed {
        snapshot: Snapshot {
            folder,
            uidvalidity,
            listed,
            stored: snapshot_stored,
            queued,
            complete,
            unidentified,
            highest_modseq: examined.highest_modseq,
            // why: a value below the stored one means the server counts anew
            changed_since: before
                .and_then(|before| before.modseq)
                .filter(|&stored| examined.highest_modseq.is_some_and(|now| now >= stored)),
        },
        fresh,
        new,
        highest_uid: highest,
        relinks,
        dates,
    })
}

fn db(error: DbError) -> Stop {
    Stop::End(error.into())
}

/// Looks for stored mail whose position stopped being valid, by `X-GM-MSGID` and without
/// downloading content. The flag is `true` when a message asked about stayed unidentified.
async fn relink<S: MailSource, C: AsyncFnMut() -> Result<S, ImapError>>(
    database: &Database,
    remote: &mut Remote<S, C>,
    gmail: Gmail<'_>,
    (folder, uidvalidity): (&Active, UidValidity),
    unstored: &[Uid],
    known: &mut BTreeMap<Uid, Option<i64>>,
) -> Result<(Vec<Relink>, bool), Stop> {
    let connection = database.connection();
    let mut old: BTreeMap<MessageId, Vec<MailboxUid>> = BTreeMap::new();
    for (position, id, _) in messages::locations(connection, folder.id).map_err(db)? {
        if position.uidvalidity != uidvalidity {
            old.entry(id).or_default().push(position);
        }
    }
    // why: the folder with all mail may be listed under another name than before
    for &(mailbox, _) in gmail.vanished {
        for (position, id, _) in messages::locations(connection, mailbox).map_err(db)? {
            old.entry(id).or_default().push(position);
        }
    }
    if old.is_empty() {
        return Ok((Vec::new(), false));
    }

    let wanted = |set: UidSet| {
        let mut request = FetchRequest::new(set);
        request.flags = true;
        request.internal_date = true;
        request.gmail_message_id = true;
        request.gmail_labels = true;
        request
    };
    let mut found = Vec::new();
    let mut unreadable = false;
    let unanswered = fetch_each_asking_again(
        remote,
        &folder.name,
        uidvalidity,
        unstored,
        wanted,
        |uid, message| match message {
            Some(message) => found.push((uid, message)),
            None => unreadable = true,
        },
    )
    .await?;
    let mut unidentified = unreadable || !unanswered.is_empty();

    let mut relinks = Vec::new();
    for (uid, message) in found {
        let Some(gmail_id) = message.gmail_message_id else {
            unidentified = true;
            continue;
        };
        let id = messages::find_by_gmail_id(connection, gmail.account, gmail_id).map_err(db)?;
        let Some((id, replaces)) = id.and_then(|id| Some((id, old.remove(&id)?))) else {
            continue;
        };
        known.insert(uid, message.internal_date);
        relinks.push(Relink {
            position: MailboxUid {
                mailbox: folder.id,
                uidvalidity,
                uid,
            },
            message: id,
            flags: stored_flags(message.flags.unwrap_or_default()),
            labels: message.gmail_labels.unwrap_or_default(),
            replaces,
        });
    }
    Ok((relinks, unidentified))
}

/// One search for a small folder, and several over UID ranges for a large one.
fn searches(examined: ExaminedMailbox) -> Vec<SearchCriteria> {
    let chunks = examined.exists.div_ceil(SEARCH_CHUNK);
    let Some(next) = examined.uid_next.filter(|_| chunks > 1) else {
        return vec![SearchCriteria::All];
    };
    let span = (next.get() - 1).div_ceil(chunks).max(1);
    let mut searches = Vec::new();
    let mut first = Uid::MIN;
    for _ in 1..chunks {
        let Some(after) = first.checked_add(span) else {
            break;
        };
        let last = Uid::new(after.get() - 1).unwrap_or(first);
        searches.push(SearchCriteria::Uids(UidSet::range(first, last)));
        first = after;
    }
    // why: open at the top, so mail that arrives after `EXAMINE` is not cut off
    searches.push(SearchCriteria::Uids(UidSet::starting_at(first)));
    searches
}

fn position(folder: &Snapshot, uid: Uid) -> MailboxUid {
    MailboxUid {
        mailbox: folder.folder.id,
        uidvalidity: folder.uidvalidity,
        uid,
    }
}

/// The messages of the account the limit covers, stored ones included. Mail without a date is
/// outside a date range and comes last under a count.
fn select(limit: SyncLimit, listed: &[Listed]) -> BTreeSet<MailboxUid> {
    let all = listed.iter().flat_map(|folder| {
        folder
            .dates
            .iter()
            .map(|(&uid, &date)| (date, position(&folder.snapshot, uid)))
    });
    match limit {
        SyncLimit::Full => all.map(|(_, position)| position).collect(),
        SyncLimit::Since(since) => {
            let start = since.unix_start();
            all.filter(|(date, _)| date.is_some_and(|date| date >= start))
                .map(|(_, position)| position)
                .collect()
        }
        SyncLimit::Newest(count) => {
            let mut all: Vec<_> = all.collect();
            // why: the order of the queue; `None` is the smallest date, so it ends up last
            all.sort_unstable_by_key(|&(date, position)| {
                (Reverse(date), Reverse(position.uid), position.mailbox)
            });
            let count = usize::try_from(count.get()).unwrap_or(usize::MAX);
            all.into_iter()
                .take(count)
                .map(|(_, position)| position)
                .collect()
        }
    }
}
