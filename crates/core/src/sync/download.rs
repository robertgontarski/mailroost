//! Empties the download queue, newest mail first.
//!
//! A batch that fails is halved until one message is left. If the server answered something
//! unusable, that message is then read the fallback way and at last given up; if the connection
//! was lost, it stays queued. The attempt counter of an item is raised before its fetch and taken back when
//! the program survives it, so what stays counted is a death of the program: such a message is
//! next fetched alone, then the fallback way, then given up.
//!
//! A message the server leaves out of an `OK` answer leaves the queue, unless plain IMAP listed it
//! and it may replace a stored copy that is about to be removed: then it stays queued.

use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::ops::ControlFlow;

use rusqlite::{Connection, TransactionBehavior};

use super::message::{self, Outcome, Outcomes, Source};
use super::plan::{Active, Planned, Snapshot};
use super::remote::{Failure, Remote, lost};
use super::{FailureCode, Paused, Progress, SyncError, SyncSummary, pause};
use crate::db::accounts::AccountRowId;
use crate::db::mailboxes::{MailboxId, MailboxUid, UidValidity};
use crate::db::messages::{self, BodyState};
use crate::db::queue::{self, QueueItem};
use crate::db::{Database, DbError};
use crate::imap::{ImapError, ImapErrorKind, MailSource};

const BATCH: usize = 50;
/// Lost connections in a row without a stored message. Halving a batch down to one message and
/// trying that one takes nine.
const MAX_LOSSES: u32 = 15;
/// Tries of one message in one way before a lost connection is blamed on it.
const TRIES: u32 = 3;
/// Messages given up in a row, so that a server refusing everything cannot fail the whole queue.
const MAX_FAILURES: u32 = 10;

/// Items of one folder that are fetched together.
struct Group {
    mailbox: MailboxId,
    positions: Vec<MailboxUid>,
    fallback: bool,
    losses: u32,
}

impl Group {
    fn new(mailbox: MailboxId, positions: Vec<MailboxUid>) -> Self {
        Self {
            mailbox,
            positions,
            fallback: false,
            losses: 0,
        }
    }

    fn fallback(position: MailboxUid) -> Self {
        Self {
            fallback: true,
            ..Self::new(position.mailbox, vec![position])
        }
    }
}

pub(super) struct Downloaded {
    /// Folders whose `UIDVALIDITY` changed after their list was taken.
    pub(super) changed: BTreeSet<MailboxId>,
    /// Folder and date of every message that stays queued although the server answered `OK`
    /// without it, because it may replace a stored one.
    pub(super) withheld: Vec<(MailboxId, Option<i64>)>,
}

struct Run<'a, F> {
    database: &'a mut Database,
    planned: &'a Planned,
    gmail: bool,
    /// A quick pass, which may run inside a full run and must leave its queue alone.
    quick: bool,
    /// Plain IMAP folders that hold copies under an old `UIDVALIDITY`.
    rebuilding: BTreeSet<MailboxId>,
    dates: BTreeMap<MailboxUid, Option<i64>>,
    withheld: Vec<(MailboxId, Option<i64>)>,
    summary: &'a mut SyncSummary,
    progress: &'a mut F,
    total: u64,
    done: u64,
    losses: u32,
    failures: u32,
}

/// Downloads what is queued for the account, or only the positions `only` names.
pub(super) async fn run<S: MailSource, C: AsyncFnMut() -> Result<S, ImapError>>(
    database: &mut Database,
    remote: &mut Remote<S, C>,
    (account, gmail): (AccountRowId, bool),
    planned: &Planned,
    only: Option<&BTreeSet<MailboxUid>>,
    (summary, progress): (&mut SyncSummary, &mut impl FnMut(Progress)),
    between: &mut impl AsyncFnMut(Paused<'_>) -> ControlFlow<()>,
) -> Result<Downloaded, SyncError> {
    let mut changed = BTreeSet::new();
    let mut folders = BTreeMap::new();
    let mut rebuilding = BTreeSet::new();
    for snapshot in &planned.folders {
        let id = snapshot.folder.id;
        folders.insert(id, snapshot);
        if !gmail
            && messages::has_other_uidvalidity(database.connection(), id, snapshot.uidvalidity)?
        {
            rebuilding.insert(id);
        }
    }
    let mut items = queue::next(database.connection(), account, usize::MAX)?;
    if let Some(only) = only {
        items.retain(|item| only.contains(&item.position));
    }
    let mut run = Run {
        database,
        planned,
        gmail,
        quick: only.is_some(),
        rebuilding,
        dates: items
            .iter()
            .map(|item| (item.position, item.internal_date))
            .collect(),
        withheld: Vec::new(),
        summary,
        progress,
        total: items.len() as u64,
        done: 0,
        losses: 0,
        failures: 0,
    };
    for batch in items.chunks(BATCH) {
        let mut work = run.groups(batch)?;
        while let Some(group) = work.pop_front() {
            pause(run.database, account, &run.dates, between).await?;
            let Some(&snapshot) = folders.get(&group.mailbox) else {
                continue;
            };
            let folder = &snapshot.folder;
            if !remote.connected() {
                (run.progress)(Progress::Reconnecting);
            }
            let examined = match remote.examine(&folder.name).await {
                Ok(examined) => examined,
                Err(Failure::Changed) => continue,
                Err(Failure::Fatal(error)) => return Err(error),
                Err(Failure::Request(error)) if lost(error) => {
                    run.lose(error)?;
                    work.push_front(group);
                    continue;
                }
                Err(Failure::Request(_)) => {
                    run.summary.unopened_folders.push(folder.display.clone());
                    folders.remove(&group.mailbox);
                    continue;
                }
            };
            let Some(uidvalidity) = group.positions.first().map(|first| first.uidvalidity) else {
                continue;
            };
            if uidvalidity != examined.uid_validity {
                run.drop_changed(folder, examined.uid_validity)?;
                changed.insert(group.mailbox);
                folders.remove(&group.mailbox);
                continue;
            }

            run.in_transaction(|connection| queue::raise_attempts(connection, &group.positions))?;
            let source = Source {
                folder: &folder.name,
                uidvalidity,
                account,
                gmail,
            };
            let fetched = match group.positions.as_slice() {
                [position] if group.fallback => {
                    message::fetch_raw(remote, source, position.uid).await
                }
                positions => {
                    let uids: Vec<_> = positions.iter().map(|position| position.uid).collect();
                    message::fetch(remote, source, &uids).await
                }
            };
            match fetched {
                Ok(outcomes) => {
                    if let Err(error) = run.store(snapshot, &group, outcomes, &mut work) {
                        // why: a write that waited too long says nothing about the messages; any
                        // why: other failure may come from one of them, which stays counted
                        if error == SyncError::Db(DbError::Busy) {
                            run.take_back(&group.positions).ok();
                        }
                        return Err(error);
                    }
                }
                Err(failure) => {
                    run.take_back(&group.positions)?;
                    match failure {
                        // why: the session was replaced meanwhile; the examine above sees it
                        Failure::Changed => work.push_front(group),
                        Failure::Fatal(error) => return Err(error),
                        Failure::Request(error) => run.retry(group, error, &mut work)?,
                    }
                }
            }
        }
    }
    Ok(Downloaded {
        changed,
        withheld: run.withheld,
    })
}

impl<F: FnMut(Progress)> Run<'_, F> {
    /// The queued UIDs of such a folder mean nothing any more; the next run plans it again.
    fn drop_changed(&mut self, folder: &Active, current: UidValidity) -> Result<(), SyncError> {
        self.summary.changed_folders.push(folder.display.clone());
        if self.quick {
            return Ok(());
        }
        queue::retain(
            self.database.connection(),
            folder.id,
            current,
            &BTreeSet::new(),
        )?;
        Ok(())
    }

    /// Takes back the attempt counted for a fetch that the program survived.
    fn take_back(&mut self, positions: &[MailboxUid]) -> Result<(), SyncError> {
        let lower = |connection: &Connection| queue::lower_attempts(connection, positions);
        match self.in_transaction(lower) {
            // why: an attempt left counted reads as a death of the program, so it is worth a
            // why: second wait
            Err(SyncError::Db(DbError::Busy)) => self.in_transaction(lower),
            done => done,
        }
    }

    fn in_transaction(
        &mut self,
        change: impl FnOnce(&Connection) -> Result<(), DbError>,
    ) -> Result<(), SyncError> {
        let transaction = self
            .database
            .connection_mut()
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        change(&transaction)?;
        transaction.commit()?;
        Ok(())
    }

    /// Splits a batch by folder, and sets apart the items a dead program left counted.
    fn groups(&mut self, batch: &[QueueItem]) -> Result<VecDeque<Group>, SyncError> {
        let mut groups: VecDeque<Group> = VecDeque::new();
        let mut fresh: Vec<Group> = Vec::new();
        for item in batch {
            let position = item.position;
            match item.attempts {
                0 => match fresh.iter_mut().find(|g| g.mailbox == position.mailbox) {
                    Some(group) => group.positions.push(position),
                    None => fresh.push(Group::new(position.mailbox, vec![position])),
                },
                1 => groups.push_back(Group::new(position.mailbox, vec![position])),
                2 => groups.push_back(Group::fallback(position)),
                _ => self.give_up(position, FailureCode::Crashed)?,
            }
        }
        groups.extend(fresh);
        Ok(groups)
    }

    /// Whether a message the server did not send may replace a copy that this run would remove.
    fn may_replace(&self, snapshot: &Snapshot, position: MailboxUid) -> bool {
        // why: a list that is short or empty proves nothing about what is gone
        let listed = !snapshot.complete
            || snapshot.listed.is_empty()
            || snapshot.listed.contains(&position.uid);
        let date = self.dates.get(&position).copied().flatten();
        !self.gmail
            && listed
            && (self.rebuilding.contains(&position.mailbox) || self.planned.may_be_vanished(date))
    }

    /// Stores what arrived and takes it off the queue, all in one transaction.
    fn store(
        &mut self,
        snapshot: &Snapshot,
        group: &Group,
        outcomes: Outcomes,
        work: &mut VecDeque<Group>,
    ) -> Result<(), SyncError> {
        let withheld: Vec<MailboxUid> = group
            .positions
            .iter()
            .copied()
            .filter(|&position| {
                matches!(outcomes.get(&position.uid), Some(Outcome::Gone) | None)
                    && self.may_replace(snapshot, position)
            })
            .collect();
        let transaction = self
            .database
            .connection_mut()
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let mut added = SyncSummary::default();
        let mut fallbacks = Vec::new();
        let mut unreadable = Vec::new();
        for &position in &group.positions {
            match outcomes.get(&position.uid) {
                Some(Outcome::Ready(ready)) => {
                    let (message, flags) = ready.as_ref();
                    if messages::find_by_location(&transaction, position)?.is_none() {
                        let known = match message.gmail {
                            Some(ids) => messages::find_by_gmail_id(
                                &transaction,
                                message.account,
                                ids.message,
                            )?,
                            None => None,
                        };
                        let id = if let Some(id) = known {
                            messages::replace_labels(&transaction, id, &message.labels)?;
                            added.linked += 1;
                            id
                        } else {
                            added.downloaded += 1;
                            added.partial += u64::from(message.body_state != BodyState::Complete);
                            messages::insert(&transaction, message)?
                        };
                        messages::add_location(&transaction, position, id, *flags)?;
                    }
                    queue::remove(&transaction, &[position])?;
                }
                Some(Outcome::NeedsFallback) => fallbacks.push(position),
                Some(Outcome::Unreadable(code)) => unreadable.push((position, *code)),
                Some(Outcome::Gone) | None if withheld.contains(&position) => {}
                Some(Outcome::Gone) | None => {
                    added.gone += 1;
                    queue::remove(&transaction, &[position])?;
                }
            }
        }
        queue::lower_attempts(&transaction, &fallbacks)?;
        queue::lower_attempts(&transaction, &withheld)?;
        let refused: Vec<_> = unreadable.iter().map(|&(position, _)| position).collect();
        queue::lower_attempts(&transaction, &refused)?;
        let stored = added.downloaded + added.linked;
        if stored > 0 {
            self.failures = 0;
            self.losses = 0;
        }
        for &(position, code) in &unreadable {
            if self.failures >= MAX_FAILURES {
                break;
            }
            queue::mark_failed(&transaction, position, code.into())?;
            self.failures += 1;
            added.failed += 1;
        }
        transaction.commit()?;

        let dates = &self.dates;
        self.withheld.extend(
            withheld
                .iter()
                .map(|position| (position.mailbox, dates.get(position).copied().flatten())),
        );
        self.summary.downloaded += added.downloaded;
        self.summary.partial += added.partial;
        self.summary.linked += added.linked;
        self.summary.gone += added.gone;
        self.summary.failed += added.failed;
        self.report(stored + added.gone + added.failed);
        for position in fallbacks.into_iter().rev() {
            work.push_front(Group::fallback(position));
        }
        self.check_failures()
    }

    /// Decides what a failed fetch is repeated as.
    fn retry(
        &mut self,
        mut group: Group,
        error: ImapError,
        work: &mut VecDeque<Group>,
    ) -> Result<(), SyncError> {
        if lost(error) {
            self.lose(error)?;
        }
        if group.positions.len() > 1 {
            let rest = group.positions.split_off(group.positions.len() / 2);
            work.push_front(Group::new(group.mailbox, rest));
            work.push_front(Group::new(group.mailbox, group.positions));
            return Ok(());
        }
        let Some(&position) = group.positions.first() else {
            return Ok(());
        };
        if lost(error) {
            group.losses += 1;
            // why: after that it stays queued; a lost connection proves nothing about a message,
            // so it must not cost the message a part of its content
            if group.losses < TRIES {
                work.push_front(group);
            }
        } else if group.fallback {
            let code = match error.kind {
                ImapErrorKind::No | ImapErrorKind::Bad => FailureCode::Refused,
                ImapErrorKind::ResponseTooLarge => FailureCode::TooLarge,
                ImapErrorKind::Panic => FailureCode::ParserPanic,
                _ => FailureCode::Response,
            };
            self.give_up(position, code)?;
        } else {
            work.push_front(Group::fallback(position));
        }
        Ok(())
    }

    fn lose(&mut self, error: ImapError) -> Result<(), SyncError> {
        self.losses += 1;
        if self.losses > MAX_LOSSES {
            return Err(SyncError::Imap(error));
        }
        Ok(())
    }

    fn give_up(&mut self, position: MailboxUid, code: FailureCode) -> Result<(), SyncError> {
        queue::mark_failed(self.database.connection(), position, code.into())?;
        self.summary.failed += 1;
        self.failures += 1;
        self.report(1);
        self.check_failures()
    }

    fn report(&mut self, resolved: u64) {
        if resolved > 0 {
            self.done += resolved;
            (self.progress)(Progress::Downloaded {
                done: self.done,
                total: self.total,
            });
        }
    }

    fn check_failures(&self) -> Result<(), SyncError> {
        if self.failures >= MAX_FAILURES {
            return Err(SyncError::TooManyFailures);
        }
        Ok(())
    }
}
