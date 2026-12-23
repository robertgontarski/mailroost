//! The log of what agents do, in the database. One task writes it, on a connection of its own, in
//! the order the entries are handed to it.
//!
//! The entry of a read is written after the read and before its answer. While another writer holds
//! the database, the answer waits [`ENTRY_PATIENCE`] and then goes out; the entry stays queued and
//! is written as soon as the database is free. An entry that cannot be written at all, or finds no
//! place in the queue, refuses the read. The entry of a change is written before the change runs,
//! and a change without one does not run; one whose end is not known keeps no outcome.

use std::future;
use std::mem;
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use mailroost_core::db::accounts::{self, AccountRowId};
use mailroost_core::db::actions::{self, Action, ActionId, NewEntry, Outcome};
use mailroost_core::db::messages::MessageId;
use mailroost_core::db::{Database, DbError};
use mailroost_core::secret_store::AccountId;
use tokio::sync::{mpsc, oneshot, watch};
use tokio::task;
use tokio::time;

use crate::log::Event;
use crate::protocol::{
    AgentAction, AgentLog, DEFAULT_ACTIONS, Failure, FailureKind, MAX_ACTIONS, REMOVED_ACCOUNT,
    SCHEMA, json_date,
};
use crate::state::{DatabaseState, State};

/// How long an answer waits for its entry to be written.
const ENTRY_PATIENCE: Duration = Duration::from_millis(500);
/// How long a change waits for its entry, after which it does not run.
const CHANGE_PATIENCE: Duration = Duration::from_secs(10);
/// How long a reading of the log waits for the entries queued before it.
const LIST_PATIENCE: Duration = Duration::from_secs(5);
const WAITING_ENTRIES: usize = 1024;
/// The longest login that is looked up; a longer one names no account.
const LONGEST_LOGIN: usize = 4096;
/// Old entries are removed after so many new ones, or after so much time.
const CLEAN_AFTER_ENTRIES: u32 = 1000;
const CLEAN_INTERVAL: Duration = Duration::from_secs(60 * 60);
const CLEAN_CHECK: Duration = Duration::from_secs(60);
const BUSY_PAUSE: Duration = Duration::from_millis(50);

/// What a request was about, as the agent named it. It has no `Debug`, as a login is an address.
/// A login is only looked up and never stored.
pub(crate) enum Target {
    Nothing,
    Message(i64),
    Number(i64),
    Login(String),
}

impl Target {
    pub(crate) fn login(login: &str) -> Self {
        if login.len() > LONGEST_LOGIN {
            Self::Nothing
        } else {
            Self::Login(login.to_owned())
        }
    }
}

struct Asked {
    happened_at: i64,
    action: Action,
    target: Target,
}

enum Job {
    Add {
        asked: Asked,
        outcome: Outcome,
        done: Option<oneshot::Sender<Result<(), Failure>>>,
    },
    Begin {
        asked: Asked,
        queue: mpsc::Sender<Job>,
        done: oneshot::Sender<Result<Begun, Failure>>,
    },
    Finish {
        id: ActionId,
        outcome: Outcome,
        done: oneshot::Sender<()>,
    },
    Reached(oneshot::Sender<()>),
    Stop(oneshot::Sender<()>),
}

/// The written entry of a change. Dropped before the change started, it records a failure.
struct Begun {
    id: ActionId,
    queue: mpsc::Sender<Job>,
    started: bool,
}

impl Drop for Begun {
    fn drop(&mut self) {
        if !self.started {
            // why: nothing waits for it, and an entry without an outcome is what stays otherwise
            let _ = self.queue.try_send(Job::Finish {
                id: self.id,
                outcome: Outcome::Failed,
                done: oneshot::channel().0,
            });
        }
    }
}

enum Stage {
    Unwritten(Asked),
    Begun(Begun),
    Closed,
}

/// The entry of one request of an agent. A request that is dropped before its end is recorded as
/// failed, except a change that may have happened, which keeps no outcome.
pub(crate) struct Ticket {
    queue: mpsc::Sender<Job>,
    stage: Stage,
}

fn now() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .ok()
        .and_then(|since| i64::try_from(since.as_secs()).ok())
        .unwrap_or_default()
}

fn unwritable(consequence: &str) -> Failure {
    Failure::new(
        FailureKind::Database,
        format!("the activity log of agents cannot be written, so {consequence}"),
    )
}

fn no_change() -> Failure {
    unwritable("nothing was done; nothing was sent, and nothing on the server was changed")
}

fn no_answer() -> Failure {
    unwritable("this is not answered")
}

/// Puts a job in the queue unless it stays full for `patience`.
async fn hand_over(queue: &mpsc::Sender<Job>, job: Job, patience: Duration) -> Result<(), Job> {
    // why: a place is taken first, so that a future that is dropped has not half sent the job
    match time::timeout(patience, queue.reserve()).await {
        Ok(Ok(place)) => {
            place.send(job);
            Ok(())
        }
        _ => Err(job),
    }
}

impl Ticket {
    pub(crate) fn changes(&self) -> bool {
        matches!(&self.stage, Stage::Unwritten(asked) if asked.action.changes())
    }

    /// Writes the entry of a change that is about to run; on a failure it must not run.
    pub(crate) async fn begin(&mut self) -> Result<(), Failure> {
        let Stage::Unwritten(asked) = mem::replace(&mut self.stage, Stage::Closed) else {
            return Ok(());
        };
        let (done, written) = oneshot::channel();
        let job = Job::Begin {
            asked,
            queue: self.queue.clone(),
            done,
        };
        if let Err(Job::Begin { asked, .. }) = hand_over(&self.queue, job, ENTRY_PATIENCE).await {
            self.stage = Stage::Unwritten(asked);
            return Err(no_change());
        }
        match time::timeout(CHANGE_PATIENCE, written).await {
            Ok(Ok(Ok(begun))) => {
                self.stage = Stage::Begun(begun);
                Ok(())
            }
            _ => Err(no_change()),
        }
    }

    /// From now on the change may happen, so an end that is never recorded is not known.
    pub(crate) fn started(&mut self) {
        if let Stage::Begun(begun) = &mut self.stage {
            begun.started = true;
        }
    }

    /// Records the end; `None` when it is not known, which only a change can be. A failure means
    /// that what was read must not be given out.
    pub(crate) async fn finish(mut self, outcome: Option<Outcome>) -> Result<(), Failure> {
        match mem::replace(&mut self.stage, Stage::Closed) {
            Stage::Unwritten(asked) => {
                let (done, written) = oneshot::channel();
                let job = Job::Add {
                    asked,
                    outcome: outcome.unwrap_or(Outcome::Failed),
                    done: Some(done),
                };
                hand_over(&self.queue, job, ENTRY_PATIENCE)
                    .await
                    .map_err(|_| no_answer())?;
                match time::timeout(ENTRY_PATIENCE, written).await {
                    // why: it stays queued behind the writer that holds the database
                    Err(_) | Ok(Ok(Ok(()))) => Ok(()),
                    Ok(_) => Err(no_answer()),
                }
            }
            Stage::Begun(mut begun) => {
                begun.started = true;
                if let Some(outcome) = outcome {
                    let (done, written) = oneshot::channel();
                    let job = Job::Finish {
                        id: begun.id,
                        outcome,
                        done,
                    };
                    // why: what happened stays answered even when it cannot be recorded, and the
                    // entry then has no outcome, which says as much
                    if hand_over(&self.queue, job, ENTRY_PATIENCE).await.is_ok() {
                        let _ = time::timeout(ENTRY_PATIENCE, written).await;
                    }
                }
                Ok(())
            }
            Stage::Closed => Ok(()),
        }
    }

    /// Ends a change that was queued and did not start, where nothing can be waited for.
    pub(crate) fn not_run(mut self, kind: FailureKind) {
        if let Stage::Begun(mut begun) = mem::replace(&mut self.stage, Stage::Closed) {
            begun.started = true;
            // why: nobody waits, and the entry without an outcome stays when the queue is full
            let _ = self.queue.try_send(Job::Finish {
                id: begun.id,
                outcome: outcome_of(kind),
                done: oneshot::channel().0,
            });
        }
    }
}

impl Drop for Ticket {
    fn drop(&mut self) {
        if let Stage::Unwritten(asked) = mem::replace(&mut self.stage, Stage::Closed) {
            // why: there is nobody to tell when the queue is full, and nothing was answered
            let _ = self.queue.try_send(Job::Add {
                asked,
                outcome: Outcome::Failed,
                done: None,
            });
        }
    }
}

pub(crate) fn outcome_of(kind: FailureKind) -> Outcome {
    match kind {
        FailureKind::Other => Outcome::Failed,
        FailureKind::Usage => Outcome::Usage,
        FailureKind::NotFound => Outcome::NotFound,
        FailureKind::Authentication => Outcome::Authentication,
        FailureKind::Server => Outcome::Server,
        FailureKind::Database => Outcome::Database,
        FailureKind::Refused => Outcome::Refused,
    }
}

/// The way to the task that writes the log.
pub(crate) struct Journal {
    queue: mpsc::Sender<Job>,
    stop: watch::Sender<bool>,
}

/// What [`write`] takes.
pub(crate) struct Jobs {
    queued: mpsc::Receiver<Job>,
    stop: watch::Receiver<bool>,
}

impl Journal {
    pub(crate) fn new() -> (Self, Jobs) {
        let (queue, queued) = mpsc::channel(WAITING_ENTRIES);
        let (stop, stopping) = watch::channel(false);
        let jobs = Jobs {
            queued,
            stop: stopping,
        };
        (Self { queue, stop }, jobs)
    }

    /// The entry of a request that has just arrived.
    pub(crate) fn ticket(&self, action: Action, target: Target) -> Ticket {
        Ticket {
            queue: self.queue.clone(),
            stage: Stage::Unwritten(Asked {
                happened_at: now(),
                action,
                target,
            }),
        }
    }

    /// Writes what is queued and ends the task, waiting for it at most `patience`.
    pub(crate) async fn stop(&self, patience: Duration) {
        let (done, stopped) = oneshot::channel();
        let ended = async {
            if self.queue.send(Job::Stop(done)).await.is_ok() {
                // why: a task that is gone has ended too
                let _ = stopped.await;
            }
        };
        self.stop.send_replace(true);
        // why: what cannot be written in time is left to the end of the process
        let _ = time::timeout(patience, ended).await;
    }

    /// Waits for the entries queued so far.
    async fn caught_up(&self) {
        let (done, reached) = oneshot::channel();
        if hand_over(&self.queue, Job::Reached(done), ENTRY_PATIENCE)
            .await
            .is_ok()
        {
            // why: the log is read as it is when a writer holds the database for long
            let _ = time::timeout(LIST_PATIENCE, reached).await;
        }
    }
}

/// The newest entries of the log, with the login each account has now.
pub(crate) async fn read(state: &Arc<State>, max: Option<u32>) -> Result<AgentLog, Failure> {
    let max = max.unwrap_or(DEFAULT_ACTIONS);
    if !(1..=MAX_ACTIONS).contains(&max) {
        return Err(Failure::new(
            FailureKind::Usage,
            format!("expected a number from 1 to {MAX_ACTIONS}"),
        ));
    }
    state.journal.caught_up().await;
    state
        .query(move |database| {
            let accounts = accounts::list(database.connection())?;
            let since = now().saturating_sub(actions::KEPT_SECONDS);
            let mut entries = actions::list(database.connection(), since, max + 1)?;
            let truncated = entries.len() > max as usize;
            entries.truncate(max as usize);
            let listed = entries
                .into_iter()
                .map(|entry| AgentAction {
                    time: json_date(Some(entry.happened_at)),
                    action: entry.action.into(),
                    account: entry.account.map(|uuid| {
                        accounts
                            .iter()
                            .find(|account| account.uuid == uuid)
                            .map_or_else(
                                || REMOVED_ACCOUNT.to_owned(),
                                |account| account.login.clone(),
                            )
                    }),
                    message_id: entry.message.map(|message| message.0),
                    result: entry.outcome.into(),
                    count: entry.count,
                })
                .collect();
            Ok(AgentLog {
                schema: SCHEMA,
                truncated,
                actions: listed,
            })
        })
        .await
}

/// The account a target names, also one that is hidden from agents.
fn account_of(database: &Database, target: &Target) -> Result<Option<AccountId>, DbError> {
    let connection = database.connection();
    let row = match target {
        Target::Nothing => return Ok(None),
        Target::Message(id) => accounts::of_message(connection, MessageId(*id))?,
        Target::Number(number) => Some(AccountRowId(*number)),
        Target::Login(_) => None,
    };
    // why: also for a message that does not exist, so that it costs what a hidden one does
    let mut named = accounts::list(connection)?
        .into_iter()
        .filter(|account| match target {
            Target::Login(login) => account.login == *login,
            _ => Some(account.row_id) == row,
        });
    Ok(match (named.next(), named.next()) {
        (Some(account), None) => Some(account.uuid),
        _ => None,
    })
}

fn insert(
    database: &mut Database,
    asked: &Asked,
    outcome: Option<Outcome>,
) -> Result<ActionId, DbError> {
    let account = account_of(database, &asked.target)?;
    let message = match asked.target {
        Target::Message(id) => Some(MessageId(id)),
        _ => None,
    };
    let entry = NewEntry {
        happened_at: asked.happened_at,
        action: asked.action,
        account: account.as_ref(),
        message,
        outcome,
    };
    actions::add(database.connection_mut(), &entry)
}

/// The writing side of the log.
struct Writer {
    state: Arc<State>,
    stop: watch::Receiver<bool>,
    database: Option<Database>,
    added: u32,
    cleaned: Option<Instant>,
}

impl Writer {
    /// The connection of the log, once the first one of the daemon is open.
    async fn database(&mut self) -> Result<Database, Failure> {
        if let Some(database) = self.database.take() {
            return Ok(database);
        }
        let mut opened = self.state.database_state();
        let current = tokio::select! {
            biased;
            current = opened.wait_for(|state| !matches!(state, DatabaseState::Opening)) => {
                current.map(|state| state.clone()).ok()
            }
            _ = self.stop.wait_for(|stop| *stop) => None,
        };
        match current {
            Some(DatabaseState::Ready(_)) => {}
            // why: the requests try again; this task must not have the keychain asked on its own
            Some(DatabaseState::Failed(failure)) => return Err(failure),
            _ => return Err(no_answer()),
        }
        let state = Arc::clone(&self.state);
        task::spawn_blocking(move || state.open_connection())
            .await
            .unwrap_or_else(|_| Err(no_answer()))
    }

    /// Runs `work`; with `until_free` again and again while another writer holds the database.
    async fn run<T: Send + 'static>(
        &mut self,
        until_free: bool,
        mut work: impl FnMut(&mut Database) -> Result<T, DbError> + Send + 'static,
    ) -> Result<T, Failure> {
        let done = async {
            let mut database = self.database().await?;
            let stop = self.stop.clone();
            let (database, done) = task::spawn_blocking(move || {
                loop {
                    match work(&mut database) {
                        Err(DbError::Busy) if until_free && !*stop.borrow() => {
                            thread::sleep(BUSY_PAUSE);
                        }
                        done => break (database, done),
                    }
                }
            })
            .await
            .map_err(|_| no_answer())?;
            self.database = Some(database);
            done.map_err(Failure::from)
        }
        .await;
        if let Err(failure) = &done {
            self.state.log.write(Event::ActionLogFailed(failure.kind));
        }
        done
    }

    async fn take(&mut self, job: Job) {
        match job {
            Job::Add {
                asked,
                outcome,
                done,
            } => {
                let written = self
                    .run(true, move |database| {
                        insert(database, &asked, Some(outcome)).map(drop)
                    })
                    .await;
                self.added += 1;
                if let Some(done) = done {
                    // why: a request that did not wait is answered already
                    let _ = done.send(written);
                }
            }
            Job::Begin { asked, queue, done } => {
                let written = self
                    .run(false, move |database| insert(database, &asked, None))
                    .await;
                self.added += 1;
                // why: a request that gave up drops the entry, which records that nothing ran
                let _ = done.send(written.map(|id| Begun {
                    id,
                    queue,
                    started: false,
                }));
            }
            Job::Finish { id, outcome, done } => {
                // why: an entry that cannot be completed says that the end is not known
                let _ = self
                    .run(true, move |database| {
                        actions::finish(database.connection_mut(), id, outcome)
                    })
                    .await;
                let _ = done.send(());
            }
            Job::Reached(done) => {
                let _ = done.send(());
            }
            // why: taken by the loop of the task
            Job::Stop(_) => {}
        }
    }

    fn clean_due(&self) -> bool {
        matches!(
            *self.state.database_state().borrow(),
            DatabaseState::Ready(_)
        ) && (self.added >= CLEAN_AFTER_ENTRIES
            || self
                .cleaned
                .is_none_or(|cleaned| cleaned.elapsed() >= CLEAN_INTERVAL))
    }

    /// One bounded step of cleaning; returns whether another one is due.
    async fn clean(&mut self) -> bool {
        self.added = 0;
        self.cleaned = Some(Instant::now());
        self.run(false, |database| {
            actions::clean(database.connection(), now())
        })
        .await
        .unwrap_or(false)
    }
}

/// Writes the log until [`Journal::stop`].
pub(crate) async fn write(state: Arc<State>, mut jobs: Jobs) {
    let mut writer = Writer {
        state,
        stop: jobs.stop,
        database: None,
        added: 0,
        cleaned: None,
    };
    let mut checks = time::interval(CLEAN_CHECK);
    let mut more = false;
    let stopped = loop {
        tokio::select! {
            // why: a request waits for its entry, and nothing waits for the cleaning
            biased;
            job = jobs.queued.recv() => match job {
                Some(Job::Stop(done)) => break Some(done),
                Some(job) => {
                    writer.take(job).await;
                    // why: the queue may never run empty, so a step also takes its turn between
                    // entries; twice as often while a backlog is left, so that it shrinks
                    let turn = if more { CLEAN_AFTER_ENTRIES / 2 } else { CLEAN_AFTER_ENTRIES };
                    if writer.added >= turn && (more || writer.clean_due()) {
                        more = writer.clean().await;
                    }
                }
                None => break None,
            },
            () = future::ready(()), if more => more = writer.clean().await,
            _ = checks.tick() => more |= writer.clean_due(),
        }
    };
    // why: a finish that a dropped request queued behind the stop is still written
    while let Ok(job) = jobs.queued.try_recv() {
        writer.take(job).await;
    }
    drop(writer);
    if let Some(done) = stopped {
        let _ = done.send(());
    }
}
