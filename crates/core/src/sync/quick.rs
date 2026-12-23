//! The quick pass: new mail of the synchronized folders, and changed flags where CONDSTORE names
//! them.
//!
//! Nothing is removed here. `highest_uid` of a folder moves only past mail that is stored or given
//! up, so a pass that ends early is made good by the next one. Flags of Gmail are left to the full
//! run, which compares them together with the labels.

use std::collections::{BTreeMap, BTreeSet};
use std::ops::ControlFlow;

use rusqlite::TransactionBehavior;

use super::folders::{Folder, classify};
use super::plan::{Active, Planned, Snapshot, ended, shows_all_mail, storable};
use super::remote::{Remote, Stop, fetch_each_asking_again, lost, retried};
use super::{Paused, SyncError, SyncSummary, download, find_account, refresh};
use crate::db::Database;
use crate::db::accounts::{AccountKind, AccountRowId};
use crate::db::mailboxes::{self, Mailbox, MailboxId, MailboxProgress, MailboxUid, Uid};
use crate::db::messages;
use crate::db::queue::{self, QueueState};
use crate::imap::{
    ExaminedMailbox, FetchRequest, FetchedMessage, ImapError, MailSource, SearchCriteria, UidSet,
};

/// Why a folder needs a full run.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FullPassReason {
    /// The folder is new on the server, or no run has got through it yet.
    NotSynchronized,
    UidValidityChanged,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct QuickSummary {
    /// Counts of this pass; `left` is what it queued and did not get. Nothing is removed or held.
    pub summary: SyncSummary,
    /// Folders this pass left alone, or gave up in the middle. A full run may not be able to
    /// help, for instance with a folder the server cannot open, so one has to be rate limited.
    pub full_pass: Vec<(String, FullPassReason)>,
}

impl QuickSummary {
    pub fn needs_full_pass(&self) -> bool {
        !self.full_pass.is_empty()
    }
}

/// What one folder has above its `highest_uid`.
struct Arrivals {
    mailbox: MailboxId,
    above: BTreeSet<Uid>,
}

/// The caller holds the lock. `taken` are the queued positions of a paused full run.
pub(super) async fn run<S: MailSource>(
    database: &mut Database,
    account: AccountRowId,
    connect: impl AsyncFnMut() -> Result<S, ImapError>,
    taken: &BTreeMap<MailboxUid, Option<i64>>,
) -> Result<QuickSummary, SyncError> {
    let account = find_account(database, account)?;
    let gmail = account.kind == AccountKind::Gmail;
    let mut remote = Remote::new(connect);
    let mut result = QuickSummary::default();

    let condstore =
        !gmail && ended(retried(async || remote.has_capability("CONDSTORE").await).await)?;
    let folders = classify(
        account.kind,
        &ended(retried(async || remote.list().await).await)?,
    );
    if gmail && !shows_all_mail(&folders) {
        return Err(SyncError::AllMailMissing);
    }
    let mut stored: BTreeMap<String, Mailbox> =
        mailboxes::list(database.connection(), account.row_id)?
            .into_iter()
            .map(|mailbox| (mailbox.listing.name_raw.clone(), mailbox))
            .collect();

    let mut arrivals = Vec::new();
    let mut snapshots = Vec::new();
    let mut wanted = BTreeSet::new();
    for Folder {
        name,
        listing,
        skip,
    } in folders
    {
        if skip.is_some() {
            continue;
        }
        let display = listing.name;
        let Some((id, progress)) = stored
            .remove(&listing.name_raw)
            .and_then(|mailbox| Some((mailbox.id, mailbox.progress?)))
        else {
            result
                .full_pass
                .push((display, FullPassReason::NotSynchronized));
            continue;
        };
        let examined = match retried(async || remote.examine(&name).await).await {
            Ok(examined) => examined,
            // why: one folder the server cannot open must not stop the others
            Err(Stop::End(SyncError::Imap(error))) if !gmail && !lost(error) => {
                result.summary.unopened_folders.push(display);
                continue;
            }
            Err(Stop::End(error)) => return Err(error),
            Err(Stop::Changed) => {
                result.summary.changed_folders.push(display);
                continue;
            }
        };
        if examined.uid_validity != progress.uidvalidity {
            result
                .full_pass
                .push((display, FullPassReason::UidValidityChanged));
            continue;
        }
        let folder = Active {
            id,
            name,
            display,
            progress: Some(progress),
        };
        let examined = ExaminedMailbox {
            highest_modseq: examined
                .highest_modseq
                .filter(|&modseq| condstore && storable(modseq)),
            ..examined
        };
        match visit(database, &mut remote, &folder, progress, examined, taken).await {
            Ok((found, updated)) => {
                result.summary.updated += updated.0;
                result.summary.unchecked += updated.1;
                wanted.extend(found.new.iter().copied());
                if !found.new.is_empty() {
                    snapshots.push(Snapshot {
                        folder,
                        uidvalidity: progress.uidvalidity,
                        listed: found.new.iter().map(|position| position.uid).collect(),
                        stored: BTreeSet::new(),
                        queued: BTreeSet::new(),
                        complete: true,
                        unidentified: false,
                        highest_modseq: None,
                        changed_since: None,
                    });
                }
                arrivals.push(Arrivals {
                    mailbox: id,
                    above: found.above,
                });
            }
            Err(Stop::End(error)) => return Err(error),
            Err(Stop::Changed) => result.summary.changed_folders.push(folder.display),
        }
    }

    if !wanted.is_empty() {
        let planned = Planned::arrivals(snapshots);
        let mut go_on = async |_: Paused<'_>| ControlFlow::Continue(());
        download::run(
            database,
            &mut remote,
            (account.row_id, gmail),
            &planned,
            Some(&wanted),
            (&mut result.summary, &mut |_| {}),
            &mut go_on,
        )
        .await?;
    }
    remote.logout().await;

    let pending: BTreeSet<MailboxUid> = if arrivals.iter().all(|found| found.above.is_empty()) {
        BTreeSet::new()
    } else {
        queue::next(database.connection(), account.row_id, usize::MAX)?
            .into_iter()
            .map(|item| item.position)
            .collect()
    };
    result.summary.left = wanted.intersection(&pending).count() as u64;
    advance(database, account.row_id, &arrivals, &pending)?;
    result.summary.failed_total =
        queue::count(database.connection(), account.row_id, QueueState::Failed)?;
    let changed = result.summary.changed_folders.iter().cloned();
    result
        .full_pass
        .extend(changed.map(|name| (name, FullPassReason::UidValidityChanged)));
    Ok(result)
}

struct Visited {
    /// Above `highest_uid`, stored or not.
    above: BTreeSet<Uid>,
    /// Of those, what this pass has to download.
    new: BTreeSet<MailboxUid>,
}

/// Queues what arrived in one folder and takes over its changed flags. Returns also how many
/// messages changed and how many could not be checked.
async fn visit<S: MailSource, C: AsyncFnMut() -> Result<S, ImapError>>(
    database: &mut Database,
    remote: &mut Remote<S, C>,
    folder: &Active,
    progress: MailboxProgress,
    examined: ExaminedMailbox,
    taken: &BTreeMap<MailboxUid, Option<i64>>,
) -> Result<(Visited, (u64, u64)), Stop> {
    let uidvalidity = progress.uidvalidity;
    let mut above = BTreeSet::new();
    let first = progress.highest_uid.checked_add(1).and_then(Uid::new);
    if let Some(first) = first.filter(|_| examined.exists > 0) {
        let criteria = SearchCriteria::Uids(UidSet::starting_at(first));
        above = retried(async || remote.search(&folder.name, uidvalidity, &criteria).await).await?;
        // why: `n:*` also matches the last message when its UID is below `n`
        above.retain(|&uid| uid >= first);
    }

    let stored =
        messages::location_dates(database.connection(), folder.id, uidvalidity).map_err(db)?;
    let position = |uid| MailboxUid {
        mailbox: folder.id,
        uidvalidity,
        uid,
    };
    let unknown: Vec<Uid> = above
        .iter()
        .copied()
        .filter(|&uid| !stored.contains_key(&uid) && !taken.contains_key(&position(uid)))
        .collect();
    let date_of = |set| {
        let mut request = FetchRequest::new(set);
        request.internal_date = true;
        request
    };
    let mut dates = BTreeMap::new();
    let answered = |uid, found: Option<FetchedMessage>| {
        dates.insert(uid, found.and_then(|found| found.internal_date));
    };
    let unanswered = fetch_each_asking_again(
        remote,
        &folder.name,
        uidvalidity,
        &unknown,
        date_of,
        answered,
    )
    .await?;
    dates.extend(unanswered.into_iter().map(|uid| (uid, None)));

    // why: an empty `MODSEQ` marks a full run that is under way, was interrupted or held a removal
    // back; only a comparison of everything may follow
    let mut updated = (0, 0);
    let since = progress
        .modseq
        .zip(examined.highest_modseq)
        .filter(|(before, now)| now > before);
    if let Some((since, now)) = since {
        let uids: Vec<Uid> = stored.keys().copied().collect();
        let at = (&folder.name, uidvalidity);
        let answers = if uids.is_empty() {
            Some(refresh::Answers {
                complete: true,
                ..refresh::Answers::default()
            })
        } else {
            refresh::changed_only(remote, at, &uids, since).await?
        };
        if let Some(answers) = answers {
            let at = (folder.id, uidvalidity);
            updated.0 = refresh::store(database, false, at, &answers.found).map_err(Stop::End)?;
            updated.1 = answers.unreadable;
            if answers.complete {
                mailboxes::set_modseq(database.connection(), folder.id, uidvalidity, now)
                    .map_err(db)?;
            }
        }
    }

    let transaction = database
        .connection_mut()
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .map_err(|error| Stop::End(error.into()))?;
    for (&uid, &date) in &dates {
        queue::enqueue(&transaction, position(uid), date).map_err(db)?;
    }
    transaction
        .commit()
        .map_err(|error| Stop::End(error.into()))?;
    let new = dates.into_keys().map(position).collect();
    Ok((Visited { above, new }, updated))
}

/// Moves `highest_uid` of each folder up to the first message that is still waiting.
fn advance(
    database: &mut Database,
    account: AccountRowId,
    arrivals: &[Arrivals],
    pending: &BTreeSet<MailboxUid>,
) -> Result<(), SyncError> {
    let transaction = database
        .connection_mut()
        .transaction_with_behavior(TransactionBehavior::Immediate)?;
    for mailbox in mailboxes::list(&transaction, account)? {
        let Some(progress) = mailbox.progress else {
            continue;
        };
        let Some(found) = arrivals.iter().find(|found| found.mailbox == mailbox.id) else {
            continue;
        };
        let done = found.above.iter().take_while(|&&uid| {
            !pending.contains(&MailboxUid {
                mailbox: mailbox.id,
                uidvalidity: progress.uidvalidity,
                uid,
            })
        });
        if let Some(highest) = done.last() {
            let progress = MailboxProgress {
                highest_uid: highest.get(),
                ..progress
            };
            mailboxes::set_progress(&transaction, mailbox.id, progress)?;
        }
    }
    transaction.commit()?;
    Ok(())
}

fn db(error: crate::db::DbError) -> Stop {
    Stop::End(error.into())
}
