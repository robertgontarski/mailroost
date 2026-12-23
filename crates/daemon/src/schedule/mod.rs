//! What runs beside the requests: the synchronization in the background, a synchronization asked
//! for by hand, and the question how each account is doing.
//!
//! Every account has a thread of its own, with its own connection to the database and its own
//! queue, see [`worker`], so that one account never waits for another. Only so many full runs go
//! on at once; quick passes and changes of drafts do not wait for one of their places. Beside its
//! thread each account has its own watching connection. [`crate::due`] decides what is due.
//!
//! Nothing that holds a lock of this module waits, and locks are taken in one order only:
//! `lanes` before the queue of a lane, `passwords` before `planner`.

mod lane;
mod login;
mod manual;
mod watchers;
mod worker;

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant, SystemTime};

use mailroost_core::db::Database;
use mailroost_core::db::accounts::{Account, AccountRowId};
use mailroost_core::db::mailboxes;
use mailroost_core::imap::{ImapError, ImapErrorKind, ImapSource};
use mailroost_core::random;
use mailroost_core::secret_store::{AccountId, Secret};
use mailroost_core::sync::{SyncError, SyncOptions};
use tokio::runtime::Handle;
use tokio::sync::{Notify, Semaphore, mpsc};
use tokio::task::{self, JoinHandle, JoinSet};
use tokio::time;

use self::lane::Lane;
use self::login::Asked;
use self::watchers::Watchers;
use crate::draft::DraftJob;
use crate::due::{Clock, Pass, Planner, Timings};
use crate::log::Event;
use crate::protocol::{AccountState, Failure, FailureKind, Held, Response, Role};
use crate::state::{State, visible_accounts};

const WAITING_COMMANDS: usize = 64;
/// How many full runs go on at once, over all accounts.
const FULL_RUNS: usize = 4;

/// What the account threads, the watching connections and the server share.
pub(crate) struct Shared {
    pub(crate) state: Arc<State>,
    pub(crate) timings: Timings,
    planner: Mutex<Planner>,
    accounts: Mutex<BTreeMap<AccountRowId, Account>>,
    // why: a pass every few seconds must not make the keychain ask every time
    passwords: Mutex<BTreeMap<AccountRowId, Asked>>,
    /// Held while an account logs in, see [`Self::log_in`].
    logins: Mutex<BTreeMap<AccountRowId, Arc<tokio::sync::Mutex<()>>>>,
    /// The queue of every account that has or is about to get a thread.
    lanes: Mutex<BTreeMap<AccountRowId, Arc<Lane>>>,
    /// The places of the full runs.
    slots: Arc<Semaphore>,
    /// Wakes the supervisor when a lane has no thread yet.
    added: Notify,
    /// Wakes the task that reads the list of accounts.
    listing: Notify,
    /// Wakes the supervisor of the watching connections.
    watching: Notify,
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

pub(crate) fn random() -> u32 {
    let mut bytes = [0; 4];
    // why: without the generator the waits are only less spread out
    let _ = random::fill(&mut bytes);
    u32::from_le_bytes(bytes)
}

fn synchronized(database: &Database, account: AccountRowId) -> Result<bool, Failure> {
    Ok(mailboxes::list(database.connection(), account)?
        .iter()
        .any(|mailbox| mailbox.progress.is_some()))
}

impl Shared {
    fn new(state: Arc<State>, timings: Timings) -> Arc<Self> {
        Arc::new(Self {
            state,
            timings,
            planner: Mutex::new(Planner::new(timings)),
            accounts: Mutex::default(),
            passwords: Mutex::default(),
            logins: Mutex::default(),
            lanes: Mutex::default(),
            slots: Arc::new(Semaphore::new(FULL_RUNS)),
            added: Notify::new(),
            listing: Notify::new(),
            watching: Notify::new(),
        })
    }

    fn planner(&self) -> MutexGuard<'_, Planner> {
        lock(&self.planner)
    }

    fn account(&self, id: AccountRowId) -> Option<Account> {
        lock(&self.accounts).get(&id).cloned()
    }

    /// Has the thread of the account look at what there is to do.
    fn wake(&self, account: AccountRowId) {
        if let Some(lane) = lock(&self.lanes).get(&account) {
            lane.work.notify_one();
        }
    }

    fn wake_all(&self) {
        for lane in lock(&self.lanes).values() {
            lane.work.notify_one();
        }
    }

    pub(crate) fn announced(&self, account: AccountRowId, now: Instant) {
        self.planner().announced(account, now);
        self.wake(account);
    }

    /// Records the end of a pass that did not succeed.
    fn failed(&self, account: AccountRowId, pass: Pass, error: SyncError) {
        let now = Instant::now();
        match error {
            SyncError::AlreadyRunning => self.planner().busy(account, pass, now),
            SyncError::Stopped => {}
            SyncError::Imap(error) if error.refuses_password() => {
                self.refused(account);
            }
            error => {
                let offline = matches!(
                    error,
                    SyncError::Imap(error) if matches!(
                        error.kind,
                        ImapErrorKind::Network(_)
                            | ImapErrorKind::Timeout
                            | ImapErrorKind::Disconnected
                    )
                );
                let failure = Failure::from(error);
                self.log_failed(account, pass, failure.kind);
                self.planner()
                    .failed(account, pass, failure, offline, now, random());
            }
        }
    }

    /// A failure that is not one of the synchronization, such as a password that cannot be read.
    fn unable(&self, account: AccountRowId, pass: Pass, failure: Failure) {
        self.log_failed(account, pass, failure.kind);
        self.planner()
            .failed(account, pass, failure, false, Instant::now(), random());
    }

    fn log_failed(&self, account: AccountRowId, pass: Pass, kind: FailureKind) {
        self.state.log.write(match pass {
            Pass::Full => Event::FullPassFailed(account, kind),
            Pass::Quick => Event::QuickPassFailed(account, kind),
        });
    }

    /// Records the end of a full run that succeeded.
    fn full_succeeded(&self, account: AccountRowId, held: Vec<Held>) {
        self.state.log.write(Event::FullPassDone(account));
        if !held.is_empty() {
            self.state.log.write(Event::RemovalHeld(account));
        }
        self.planner().full_succeeded(account, held, Instant::now());
    }

    /// Takes over the list of accounts: a new one gets its lane, and the lane of one that is gone
    /// ends. Returns the accounts.
    // why: always called with the connection that answers requests, whose lock keeps an older list
    // from being taken over after a newer one
    fn refresh(&self, database: &Database) -> Result<Vec<Account>, Failure> {
        let listed = visible_accounts(database, Role::User)?;
        let mut accounts = BTreeMap::new();
        let mut known = Vec::new();
        for account in &listed {
            known.push((account.row_id, synchronized(database, account.row_id)?));
            accounts.insert(account.row_id, account.clone());
        }
        for id in self.end_lanes(&accounts) {
            // why: the database can give the number of a removed account to the next one
            lock(&self.passwords).remove(&id);
            lock(&self.logins).remove(&id);
            self.planner().forget(id);
        }
        *lock(&self.accounts) = accounts;
        self.planner().accounts(&known, Instant::now());
        for account in &listed {
            self.lane(&mut lock(&self.lanes), account.row_id, &account.uuid);
        }
        Ok(listed)
    }

    /// Reads again what changes about one account when it was synchronized.
    fn refresh_one(&self, database: &Database, account: AccountRowId) {
        // why: what cannot be read now is read with the whole list a moment later
        if let Ok(synchronized) = synchronized(database, account) {
            self.planner().synchronized(account, synchronized);
        }
    }

    /// The lane of the account, a new one when there is none.
    fn lane(
        &self,
        lanes: &mut BTreeMap<AccountRowId, Arc<Lane>>,
        account: AccountRowId,
        uuid: &AccountId,
    ) -> Arc<Lane> {
        Arc::clone(lanes.entry(account).or_insert_with(|| {
            self.added.notify_one();
            Arc::new(Lane::new(account, uuid.clone()))
        }))
    }

    fn end_lanes(&self, accounts: &BTreeMap<AccountRowId, Account>) -> Vec<AccountRowId> {
        let mut ended = Vec::new();
        lock(&self.lanes).retain(|id, lane| {
            let keep = accounts
                .get(id)
                .is_some_and(|account| account.uuid == lane.uuid);
            if !keep {
                lane.end();
                ended.push(*id);
            }
            keep
        });
        ended
    }
}

/// The server's side of the schedule. The schedule ends when every clone is dropped.
#[derive(Clone)]
pub(crate) struct Schedule {
    commands: mpsc::Sender<()>,
    shared: Arc<Shared>,
}

impl Schedule {
    /// Starts to synchronize. The task ends when every handle is dropped.
    pub(crate) fn start(state: Arc<State>, timings: Timings) -> (Self, JoinHandle<()>) {
        let (commands, received) = mpsc::channel(WAITING_COMMANDS);
        let shared = Shared::new(state, timings);
        let task = tokio::spawn(run(Arc::clone(&shared), received));
        (Self { commands, shared }, task)
    }

    /// Synchronizes the account with this number, or every account, each on its own thread. The
    /// responses before the last one go to `updates`; when its receiver is gone, or this future is
    /// dropped, the runs have to stop.
    pub(crate) async fn sync(
        &self,
        account: Option<i64>,
        options: SyncOptions,
        updates: mpsc::Sender<Response>,
    ) -> Result<(), Failure> {
        manual::sync(&self.shared, account, options, updates).await
    }

    /// An account was added, or who may see one was changed.
    pub(crate) fn accounts_changed(&self) {
        // why: a full queue holds a command that makes the schedule look at the accounts anyway
        let _ = self.commands.try_send(());
    }

    /// Queues a change of a draft of `account`. It takes its turn with the passes of that account,
    /// also between the batches of a full run, and once started it does not depend on its client.
    /// `false` when too many wait.
    pub(crate) fn draft(&self, account: &Account, job: DraftJob) -> bool {
        let mut lanes = lock(&self.shared.lanes);
        self.shared
            .lane(&mut lanes, account.row_id, &account.uuid)
            .push_draft(job)
    }

    /// The password, or `None` when the secret store has not answered within `patience`.
    pub(crate) async fn password_within(
        &self,
        account: &Account,
        patience: Duration,
    ) -> Option<Result<Secret, Failure>> {
        let mut asked = self.shared.ask_password(account);
        // why: a timeout is an answer here: what there is gets read below either way
        let _ = time::timeout(patience, asked.wait_for(Option::is_some)).await;
        self.shared.answered(account.row_id, &asked)
    }

    pub(crate) fn is_refused(&self, account: AccountRowId) -> bool {
        self.shared.planner().is_refused(account)
    }

    /// A login for a person who asked: one try also for a paused account, as a `sync` makes, in
    /// the turn of the account.
    pub(crate) async fn connect_asked(
        &self,
        account: &Account,
        password: &Secret,
    ) -> Result<ImapSource, ImapError> {
        self.shared.planner().allow(account.row_id, Instant::now());
        self.shared.forget_password(account.row_id);
        self.shared.connect(account, password).await
    }

    pub(crate) fn account(&self, account: AccountRowId) -> (Option<AccountState>, Vec<Held>) {
        let planner = self.shared.planner();
        (planner.state(account), planner.held(account))
    }
}

/// The lanes of the account threads that ended, each with whether its thread panicked.
type Threads = JoinSet<(Arc<Lane>, Instant, bool)>;

fn spawn_thread(threads: &mut Threads, shared: &Arc<Shared>, lane: Arc<Lane>, delay: Duration) {
    let (shared, of) = (Arc::clone(shared), Arc::clone(&lane));
    let runtime = Handle::current();
    // why: the future of a run borrows the database across its waits, so it cannot move between
    // threads and has one of its own
    let thread = task::spawn_blocking(move || {
        runtime.block_on(async {
            let mut stop = of.stopping();
            let mut stopping = of.stopping();
            tokio::select! {
                () = async {
                    // why: only the wait races against the stop; the worker is dropped by nothing
                    // but the patience below, so that it reaches a point to stop at
                    tokio::select! {
                        () = of.rest(delay) => worker::run(&shared, &of).await,
                        _ = stop.wait_for(|stop| *stop) => {}
                    }
                } => {}
                // why: for what does not reach a point to stop at in time
                () = async {
                    // why: a sender that is gone means the same as a request to stop
                    let _ = stopping.wait_for(|stop| *stop).await;
                    time::sleep(shared.timings.stop_patience).await;
                } => {}
            }
        });
    });
    let started = Instant::now();
    threads.spawn(async move { (lane, started, thread.await.is_err()) });
}

/// Starts the threads of the new lanes.
fn start_threads(threads: &mut Threads, shared: &Arc<Shared>) {
    let new: Vec<Arc<Lane>> = lock(&shared.lanes)
        .values()
        .filter(|lane| lane.start())
        .cloned()
        .collect();
    for lane in new {
        spawn_thread(threads, shared, lane, Duration::ZERO);
    }
}

// why: a panic costs the account it happened on a wait, and the others nothing
fn restart(
    threads: &mut Threads,
    shared: &Arc<Shared>,
    (lane, started, panicked): (Arc<Lane>, Instant, bool),
) {
    if !panicked || lane.leaving() {
        return;
    }
    let pass = lane.crashed().unwrap_or(Pass::Full);
    let failure = Failure::new(FailureKind::Other, "the synchronization crashed");
    shared.unable(lane.account, pass, failure);
    let lived = started.elapsed() > shared.timings.retry_longest;
    let delay = shared.timings.backoff(lane.panicked(lived), random());
    spawn_thread(threads, shared, lane, delay);
}

/// Reads the list of accounts again and again, as another process can add or synchronize one.
async fn list(shared: Arc<Shared>) {
    let mut failures = 0;
    loop {
        let of = Arc::clone(&shared);
        let listed = shared
            .state
            .query(move |database| of.refresh(database))
            .await;
        let wait = if listed.is_ok() {
            failures = 0;
            shared.timings.tick
        } else {
            // why: the requests report why the database cannot be used
            failures += 1;
            shared.timings.backoff(failures, random())
        };
        tokio::select! {
            () = shared.listing.notified() => {}
            () = time::sleep(wait) => {}
        }
    }
}

/// Takes the commands, watches the clocks, keeps the account threads and the watching connections.
async fn run(shared: Arc<Shared>, mut commands: mpsc::Receiver<()>) {
    let mut lister = tokio::spawn(list(Arc::clone(&shared)));
    let mut threads = Threads::new();
    let mut watchers = Watchers::default();
    let mut clock = Clock::new(Instant::now(), SystemTime::now());
    let mut ticks = time::interval(shared.timings.tick);
    ticks.set_missed_tick_behavior(time::MissedTickBehavior::Delay);

    loop {
        tokio::select! {
            command = commands.recv() => match command {
                Some(()) => shared.listing.notify_one(),
                None => break,
            },
            _ = ticks.tick() => {
                let now = Instant::now();
                if clock.slept(now, SystemTime::now(), shared.timings.sleep_jump) {
                    shared.state.log.write(Event::Woke);
                    shared.planner().woke(now);
                    shared.wake_all();
                }
                watchers.probe(&shared, now);
                watchers.reconcile(&shared);
            }
            () = shared.watching.notified() => watchers.reconcile(&shared),
            () = shared.added.notified() => start_threads(&mut threads, &shared),
            Some(ended) = threads.join_next() => {
                if let Ok(ended) = ended {
                    restart(&mut threads, &shared, ended);
                }
            }
            _ = &mut lister => {
                time::sleep(shared.timings.lock_retry).await;
                lister = tokio::spawn(list(Arc::clone(&shared)));
            }
        }
    }

    lister.abort();
    for lane in lock(&shared.lanes).values() {
        lane.end();
    }
    // why: each thread ends within its own patience, all at the same time
    while threads.join_next().await.is_some() {}
}
