//! What runs beside the requests: the synchronization in the background, a synchronization asked
//! for by hand, and the question how each account is doing.
//!
//! Every pass that writes runs on one worker, one after another: a synchronization by hand first,
//! then the quick passes, then one full run. Between the batches of a full run the worker makes
//! the quick passes that fell due. Beside it each account has its own watching connection.
//! [`crate::due`] decides what is due.

use std::cell::Cell;
use std::collections::{BTreeMap, VecDeque};
use std::future::{self, Future};
use std::ops::ControlFlow;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant, SystemTime};

use mailroost_core::db::Database;
use mailroost_core::db::accounts::{Account, AccountRowId};
use mailroost_core::db::mailboxes;
use mailroost_core::drafts::Writer;
use mailroost_core::imap::{Command as ImapCommand, ImapError, ImapErrorKind, ImapSource};
use mailroost_core::random;
use mailroost_core::secret_store::Secret;
use mailroost_core::sync::{
    Paused, Progress, SyncError, SyncOptions, SyncSummary, quick_sync_account, sync_account_pausing,
};
use tokio::net::TcpStream;
use tokio::runtime::Handle;
use tokio::sync::{Notify, mpsc, oneshot, watch};
use tokio::task::{self, JoinHandle, JoinSet};
use tokio::time;

use crate::bounded::{Bounded, within};
use crate::draft::{self, DraftJob};
use crate::due::{Clock, Pass, Planner, Timings};
use crate::log::Event;
use crate::protocol::{AccountInfo, AccountState, Failure, FailureKind, Held, Response, Role};
use crate::state::{State, connect, require_accounts, visible_accounts};

const WAITING_COMMANDS: usize = 64;

/// A synchronization of every account that a client asked for.
pub(crate) struct ManualSync {
    pub(crate) options: SyncOptions,
    /// The responses before the last one. When its receiver is gone, the run has to stop.
    pub(crate) updates: mpsc::Sender<Response>,
    /// Told when every account had its turn, or why none could.
    pub(crate) finished: oneshot::Sender<Result<(), Failure>>,
}

/// One request for a password; it holds `None` while the secret store has not answered.
type Asked = watch::Receiver<Option<Result<Secret, Failure>>>;

pub(crate) enum Command {
    Sync(ManualSync),
    /// An account was added, or who may see one was changed.
    AccountsChanged,
}

/// What the worker, the watching connections and the server share.
pub(crate) struct Shared {
    pub(crate) state: Arc<State>,
    pub(crate) timings: Timings,
    planner: Mutex<Planner>,
    accounts: Mutex<BTreeMap<AccountRowId, Account>>,
    // why: a pass every few seconds must not make the keychain ask every time
    passwords: Mutex<BTreeMap<AccountRowId, Asked>>,
    /// Held while an account logs in, see [`Self::log_in`].
    logins: Mutex<BTreeMap<AccountRowId, Arc<tokio::sync::Mutex<()>>>>,
    /// Wakes the worker when something may have fallen due.
    work: Notify,
    /// Wakes the supervisor of the watching connections.
    watching: Notify,
    busy: AtomicBool,
    /// Changes of drafts that wait for the worker.
    drafts: Mutex<VecDeque<DraftJob>>,
    /// A change of a draft is under way, so the run around it must not be dropped.
    drafting: AtomicBool,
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

impl Shared {
    fn planner(&self) -> MutexGuard<'_, Planner> {
        lock(&self.planner)
    }

    fn account(&self, id: AccountRowId) -> Option<Account> {
        lock(&self.accounts).get(&id).cloned()
    }

    // why: asked in a task of its own, so that a dialog about one account holds up nothing else,
    // and kept, so that an account is asked about only once
    fn ask_password(self: &Arc<Self>, account: &Account) -> Asked {
        let id = account.row_id;
        let mut passwords = lock(&self.passwords);
        if let Some(asked) = passwords.get(&id) {
            return asked.clone();
        }
        let (answer, asked) = watch::channel(None);
        passwords.insert(id, asked.clone());
        self.planner().awaiting(id, true);
        let (shared, account) = (Arc::clone(self), account.clone());
        tokio::spawn(async move {
            let password = shared.state.password(&account).await;
            answer.send_replace(Some(password));
            shared.planner().awaiting(id, false);
            shared.work.notify_one();
        });
        asked
    }

    /// The password, or `None` while the secret store keeps the request waiting.
    fn password_now(self: &Arc<Self>, account: &Account) -> Option<Result<Secret, Failure>> {
        let asked = self.ask_password(account);
        self.answered(account.row_id, &asked)
    }

    /// What `asked` holds. A failure is given out and dropped, so that the next try asks again.
    fn answered(&self, id: AccountRowId, asked: &Asked) -> Option<Result<Secret, Failure>> {
        let answer = asked.borrow().clone()?;
        if answer.is_err() {
            let mut passwords = lock(&self.passwords);
            if passwords
                .get(&id)
                .is_some_and(|kept| kept.same_channel(asked))
            {
                passwords.remove(&id);
            }
        }
        Some(answer)
    }

    /// Has the next pass read the password again. A request that is still waiting stays.
    fn forget_password(&self, id: AccountRowId) {
        let mut passwords = lock(&self.passwords);
        if passwords
            .get(&id)
            .is_some_and(|asked| asked.borrow().is_some())
        {
            passwords.remove(&id);
        }
    }

    /// For a task that can wait. The worker cannot: see [`Self::ask_password`].
    pub(crate) async fn password(self: &Arc<Self>, account: &Account) -> Result<Secret, Failure> {
        let mut asked = self.ask_password(account);
        // why: an error is a request that was cut off, which the missing answer below covers
        let _ = asked.wait_for(Option::is_some).await;
        self.answered(account.row_id, &asked)
            .unwrap_or_else(|| Err(Failure::new(FailureKind::Other, "the daemon is stopping")))
    }

    pub(crate) fn is_refused(&self, account: AccountRowId) -> bool {
        self.planner().is_refused(account)
    }

    pub(crate) fn refused(&self, account: AccountRowId) {
        {
            let mut planner = self.planner();
            // why: a refusal is seen where the login was made and again where its pass ends
            if planner.is_refused(account) {
                return;
            }
            planner.refused(account, Instant::now());
        }
        self.state.log.write(Event::PasswordRefused(account));
        self.forget_password(account);
        self.watching.notify_one();
    }

    /// Runs `login` when its turn comes, or refuses without sending anything when the password
    /// of the account was refused meanwhile.
    // why: the watching connection and a pass would otherwise both send a password before either
    // has the answer, and a server locks an account after a few refused ones
    pub(crate) async fn log_in<T: Send + 'static>(
        self: &Arc<Self>,
        account: AccountRowId,
        login: impl Future<Output = Result<T, ImapError>> + Send + 'static,
    ) -> Result<T, ImapError> {
        let turn = Arc::clone(lock(&self.logins).entry(account).or_default());
        let shared = Arc::clone(self);
        let failed = |kind| ImapError {
            command: ImapCommand::Login,
            kind,
            code: None,
        };
        let waiting = Arc::new(());
        let caller = Arc::downgrade(&waiting);
        // why: a task of its own, as a password that is on its way is answered also when the
        // caller is dropped, and the turn lasts until then
        let done = tokio::spawn(async move {
            let _turn = turn.lock().await;
            // why: logins nobody waits for would queue up behind a very slow server
            if caller.strong_count() == 0 {
                return Err(failed(ImapErrorKind::NotConnected));
            }
            if shared.is_refused(account) {
                return Err(failed(ImapErrorKind::LoginRefused));
            }
            let done = login.await;
            if done.as_ref().is_err_and(ImapError::refuses_password) {
                shared.refused(account);
            }
            done
        })
        .await
        .unwrap_or_else(|_| Err(failed(ImapErrorKind::Panic)));
        drop(waiting);
        done
    }

    /// A new session of the account, logged in when its turn comes.
    pub(crate) async fn connect(
        self: &Arc<Self>,
        account: &Account,
        password: &Secret,
    ) -> Result<ImapSource, ImapError> {
        let server = self.state.server(&account.host, account.port);
        let (login, password) = (account.login.clone(), password.clone());
        self.log_in(account.row_id, async move {
            connect(&server, &login, &password).await
        })
        .await
    }

    /// [`Self::connect`] for a pass that has to end by `until`.
    pub(crate) async fn connect_until(
        self: &Arc<Self>,
        account: &Account,
        password: &Secret,
        until: time::Instant,
    ) -> Result<Bounded, ImapError> {
        let source = within(until, ImapCommand::Login, self.connect(account, password)).await?;
        Ok(Bounded { source, until })
    }

    pub(crate) fn announced(&self, account: AccountRowId, now: Instant) {
        self.planner().announced(account, now);
        self.work.notify_one();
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

    fn refresh(&self, database: &Database) -> Result<(), Failure> {
        let mut accounts = BTreeMap::new();
        let mut known = Vec::new();
        for account in visible_accounts(database, Role::User)? {
            let synchronized = mailboxes::list(database.connection(), account.row_id)?
                .iter()
                .any(|mailbox| mailbox.progress.is_some());
            known.push((account.row_id, synchronized));
            accounts.insert(account.row_id, account);
        }
        *lock(&self.accounts) = accounts;
        self.planner().accounts(&known, Instant::now());
        Ok(())
    }
}

/// The server's side of the schedule. The schedule ends when every clone is dropped.
#[derive(Clone)]
pub(crate) struct Schedule {
    commands: mpsc::Sender<Command>,
    shared: Arc<Shared>,
}

impl Schedule {
    /// Starts to synchronize. The task ends when every handle is dropped.
    pub(crate) fn start(state: Arc<State>, timings: Timings) -> (Self, JoinHandle<()>) {
        let (commands, received) = mpsc::channel(WAITING_COMMANDS);
        let shared = Arc::new(Shared {
            state,
            timings,
            planner: Mutex::new(Planner::new(timings)),
            accounts: Mutex::default(),
            passwords: Mutex::default(),
            logins: Mutex::default(),
            work: Notify::new(),
            watching: Notify::new(),
            busy: AtomicBool::new(false),
            drafts: Mutex::default(),
            drafting: AtomicBool::new(false),
        });
        let task = tokio::spawn(run(Arc::clone(&shared), received));
        (Self { commands, shared }, task)
    }

    pub(crate) fn sync(&self, run: ManualSync) -> Result<(), Failure> {
        self.commands.try_send(Command::Sync(run)).map_err(|_| {
            Failure::new(
                FailureKind::Other,
                "the daemon cannot take a synchronization",
            )
        })
    }

    pub(crate) fn accounts_changed(&self) {
        // why: a full queue holds a command that makes the schedule look at the accounts anyway
        let _ = self.commands.try_send(Command::AccountsChanged);
    }

    /// Queues a change of a draft. It takes its turn with the passes, also between the batches of
    /// a full run, and once started it does not depend on its client. `false` when too many wait.
    pub(crate) fn draft(&self, job: DraftJob) -> bool {
        let mut drafts = lock(&self.shared.drafts);
        if drafts.len() >= WAITING_COMMANDS {
            return false;
        }
        drafts.push_back(job);
        drop(drafts);
        self.shared.work.notify_one();
        true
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

type Manual = Arc<tokio::sync::Mutex<mpsc::Receiver<ManualSync>>>;

fn spawn_worker(
    shared: &Arc<Shared>,
    manual: &Manual,
    stop: &watch::Receiver<bool>,
) -> JoinHandle<()> {
    let (shared, manual, mut stop) = (Arc::clone(shared), Arc::clone(manual), stop.clone());
    let runtime = Handle::current();
    // why: the future of a run borrows the database across its waits, so it cannot move between
    // threads and has one of its own
    task::spawn_blocking(move || {
        runtime.block_on(async {
            let mut stopping = stop.clone();
            tokio::select! {
                () = work(&shared, &manual, &mut stop) => {}
                // why: for what does not reach a point to stop at in time
                () = async {
                    // why: a sender that is gone means the same as a request to stop
                    let _ = stopping.wait_for(|stop| *stop).await;
                    time::sleep(shared.timings.stop_patience).await;
                } => {}
            }
        });
    })
}

/// Takes the commands, wakes the worker, watches the clocks and keeps the watching connections.
async fn run(shared: Arc<Shared>, mut commands: mpsc::Receiver<Command>) {
    let (manual, received) = mpsc::channel(WAITING_COMMANDS);
    let received: Manual = Arc::new(tokio::sync::Mutex::new(received));
    let (stop, stopped) = watch::channel(false);
    let mut worker = spawn_worker(&shared, &received, &stopped);
    let mut watchers = Watchers::default();
    let mut clock = Clock::new(Instant::now(), SystemTime::now());
    let mut ticks = time::interval(shared.timings.tick);
    ticks.set_missed_tick_behavior(time::MissedTickBehavior::Delay);

    loop {
        tokio::select! {
            command = commands.recv() => match command {
                Some(Command::Sync(run)) => {
                    if shared.busy.load(Ordering::SeqCst) || manual.capacity() < WAITING_COMMANDS {
                        // why: the channel is new and empty, and a client that left needs nothing
                        let _ = run.updates.try_send(Response::SyncWaiting);
                    }
                    if let Err(refused) = manual.try_send(run) {
                        let failure = Failure::new(
                            FailureKind::Other,
                            "too many synchronizations are waiting",
                        );
                        // why: nobody is left to tell when the client went away
                        let _ = refused.into_inner().finished.send(Err(failure));
                    }
                }
                Some(Command::AccountsChanged) => shared.work.notify_one(),
                None => break,
            },
            _ = ticks.tick() => {
                let now = Instant::now();
                if clock.slept(now, SystemTime::now(), shared.timings.sleep_jump) {
                    shared.state.log.write(Event::Woke);
                    shared.planner().woke(now);
                    shared.work.notify_one();
                }
                watchers.probe(&shared, now);
                watchers.reconcile(&shared);
            }
            () = shared.watching.notified() => watchers.reconcile(&shared),
            ended = &mut worker => {
                // why: a panic costs the account it happened on a wait, and the others nothing
                if ended.is_err() {
                    let running = shared.planner().running();
                    if let Some(account) = running {
                        let failure = Failure::new(FailureKind::Other, "the synchronization crashed");
                        shared.unable(account, Pass::Full, failure);
                    }
                    shared.planner().set_running(None);
                    shared.busy.store(false, Ordering::SeqCst);
                    shared.drafting.store(false, Ordering::SeqCst);
                }
                time::sleep(shared.timings.lock_retry).await;
                worker = spawn_worker(&shared, &received, &stopped);
            }
        }
    }

    stop.send_replace(true);
    // why: a worker that panicked has nothing left to wait for
    let _ = worker.await;
}

/// The watching connections and the probes. Dropping it aborts them all.
#[derive(Default)]
struct Watchers {
    tasks: JoinSet<()>,
    watching: BTreeMap<AccountRowId, (u64, task::AbortHandle)>,
    probed: BTreeMap<AccountRowId, Instant>,
}

impl Watchers {
    fn reconcile(&mut self, shared: &Arc<Shared>) {
        while self.tasks.try_join_next().is_some() {}
        let (wanted, generation) = shared.planner().watched();
        self.watching.retain(|id, (of, task)| {
            let keep = wanted.contains(id) && *of == generation;
            if !keep {
                task.abort();
            }
            keep
        });
        for id in wanted {
            if self.watching.contains_key(&id) {
                continue;
            }
            if let Some(account) = shared.account(id) {
                let task = self
                    .tasks
                    .spawn(crate::watch::run(Arc::clone(shared), account));
                self.watching.insert(id, (generation, task));
            }
        }
    }

    // why: a bare connection is no login, so it is safe to try often, and it notices a network
    // that came back long before a backoff of minutes would
    fn probe(&mut self, shared: &Arc<Shared>, now: Instant) {
        let offline = shared.planner().offline();
        self.probed.retain(|id, _| offline.contains(id));
        let interval = shared.timings.probe_interval;
        for id in offline {
            if self
                .probed
                .get(&id)
                .is_some_and(|&at| now.saturating_duration_since(at) < interval)
            {
                continue;
            }
            let Some(account) = shared.account(id) else {
                continue;
            };
            self.probed.insert(id, now);
            let shared = Arc::clone(shared);
            self.tasks.spawn(async move {
                let address = (account.host.as_str(), account.port.get());
                let reached = time::timeout(interval, TcpStream::connect(address))
                    .await
                    .is_ok_and(|connected| connected.is_ok());
                shared.planner().probed(id, reached, Instant::now());
                shared.work.notify_one();
            });
        }
    }
}

/// The worker. It returns when the daemon stops.
async fn work(shared: &Arc<Shared>, manual: &Manual, stop: &mut watch::Receiver<bool>) {
    let mut manual = manual.lock().await;
    let mut database = None;
    let mut failures = 0;
    while !*stop.borrow() {
        if !lock(&shared.drafts).is_empty() {
            match opened(shared, &mut database).await {
                Ok(database) => drafts(shared, On::Database(database)).await,
                // why: the clients hear why nothing was done
                Err(failure) => {
                    for job in std::mem::take(&mut *lock(&shared.drafts)) {
                        job.refuse(failure.clone());
                    }
                }
            }
            // why: no `continue`, or drafts that keep coming would keep a `sync` and the passes
            // from ever starting
        }
        if let Ok(run) = manual.try_recv() {
            by_hand(shared, &mut database, run, stop).await;
            continue;
        }
        let wait = match background(shared, &mut database, &manual, stop).await {
            Ok(true) => {
                failures = 0;
                continue;
            }
            Ok(false) => {
                failures = 0;
                let due = shared.planner().next_due();
                // why: never longer than a tick, as another process can add or synchronize one
                due.map_or(shared.timings.tick, |due| {
                    due.saturating_duration_since(Instant::now())
                        .min(shared.timings.tick)
                })
            }
            Err(_) => {
                // why: the requests report why the database cannot be used
                database = None;
                failures += 1;
                shared.timings.backoff(failures, random())
            }
        };
        tokio::select! {
            () = shared.work.notified() => {}
            () = time::sleep(wait) => {}
            _ = stop.changed() => {}
            run = manual.recv() => match run {
                Some(run) => by_hand(shared, &mut database, run, stop).await,
                None => return,
            },
        }
    }
}

async fn opened<'a>(
    shared: &Shared,
    database: &'a mut Option<Database>,
) -> Result<&'a mut Database, Failure> {
    let open = match database.take() {
        Some(open) => open,
        None => {
            // why: the first opening, which may wait for the keychain, is not repeated here
            shared.state.database().await?;
            shared.state.open_connection()?
        }
    };
    Ok(database.insert(open))
}

/// Makes what is due; returns whether there was anything.
async fn background(
    shared: &Arc<Shared>,
    database: &mut Option<Database>,
    manual: &mpsc::Receiver<ManualSync>,
    stop: &watch::Receiver<bool>,
) -> Result<bool, Failure> {
    let database = opened(shared, database).await?;
    shared.refresh(database)?;
    // why: taken once, so that quick passes that fall due again cannot keep the full run waiting
    let quick = shared.planner().quick_due(Instant::now());
    let mut worked = !quick.is_empty();
    for account in quick {
        if !manual.is_empty() || *stop.borrow() {
            return Ok(true);
        }
        shared.busy.store(true, Ordering::SeqCst);
        quick_pass(shared, On::Database(database), account).await;
        shared.busy.store(false, Ordering::SeqCst);
    }
    let full = shared.planner().full_due(Instant::now());
    if let Some(account) = full.and_then(|id| shared.account(id))
        && manual.is_empty()
        && !*stop.borrow()
    {
        worked = true;
        shared.busy.store(true, Ordering::SeqCst);
        full_run(shared, database, &account, stop).await;
        shared.busy.store(false, Ordering::SeqCst);
        shared.watching.notify_one();
    }
    Ok(worked)
}

async fn full_run(
    shared: &Arc<Shared>,
    database: &mut Database,
    account: &Account,
    stop: &watch::Receiver<bool>,
) {
    let password = match shared.password_now(account) {
        None => return,
        Some(Ok(password)) => password,
        Some(Err(failure)) => return shared.unable(account.row_id, Pass::Full, failure),
    };
    let _running = Running::start(shared, account.row_id);
    // why: in the background nothing allows a mass removal
    let options = SyncOptions::default();
    let chosen = (account, &password);
    let outcome = synchronize(shared, database, chosen, &options, |_| {}, &|| {
        *stop.borrow() || shared.planner().is_refused(account.row_id)
    })
    .await;
    match outcome {
        Ok(summary) => {
            let held = summary.held.into_iter().map(Held::from).collect();
            shared.full_succeeded(account.row_id, held);
        }
        Err(error) => shared.failed(account.row_id, Pass::Full, error),
    }
}

/// A full run that makes the quick passes that fall due between its batches, and ends there when
/// `leave` says so.
async fn synchronize(
    shared: &Arc<Shared>,
    database: &mut Database,
    (account, password): (&Account, &Secret),
    options: &SyncOptions,
    progress: impl FnMut(Progress),
    leave: &dyn Fn() -> bool,
) -> Result<SyncSummary, SyncError> {
    let connect = async || shared.connect(account, password).await;
    let between = async |mut paused: Paused<'_>| {
        // why: a list that cannot be read now is read again before the next pass
        let _ = shared.refresh(paused.database());
        drafts(shared, On::Paused(&mut paused)).await;
        let due = shared.planner().quick_due(Instant::now());
        for other in due {
            quick_pass(shared, On::Paused(&mut paused), other).await;
        }
        if leave() {
            ControlFlow::Break(())
        } else {
            ControlFlow::Continue(())
        }
    };
    sync_account_pausing(
        database,
        account.row_id,
        connect,
        options,
        progress,
        between,
    )
    .await
}

/// Where a quick pass or a change of a draft writes: the database, or a full run that is paused
/// between two batches.
enum On<'a, 'run> {
    Database(&'a mut Database),
    Paused(&'a mut Paused<'run>),
}

impl<'run> On<'_, 'run> {
    fn writer(&mut self) -> Writer<'_, 'run> {
        match self {
            Self::Database(database) => Writer::Database(database),
            Self::Paused(paused) => Writer::Paused(paused),
        }
    }
}

/// Makes the changes of drafts that are waiting now.
async fn drafts(shared: &Arc<Shared>, mut on: On<'_, '_>) {
    let waiting = lock(&shared.drafts).len();
    for _ in 0..waiting {
        let Some(job) = lock(&shared.drafts).pop_front() else {
            return;
        };
        shared.drafting.store(true, Ordering::SeqCst);
        let busy = shared.busy.swap(true, Ordering::SeqCst);
        // why: boxed, as it runs deep inside a full run
        Box::pin(draft::run(shared, on.writer(), job)).await;
        shared.busy.store(busy, Ordering::SeqCst);
        shared.drafting.store(false, Ordering::SeqCst);
    }
}

async fn quick_pass(shared: &Arc<Shared>, on: On<'_, '_>, id: AccountRowId) {
    let Some(account) = shared.account(id) else {
        return;
    };
    let password = match shared.password_now(&account) {
        None => return,
        Some(Ok(password)) => password,
        Some(Err(failure)) => return shared.unable(id, Pass::Quick, failure),
    };
    shared.planner().quick_started(id, Instant::now());
    // why: one worker serves every account, and a server can answer very slowly for a long time
    let until = time::Instant::now() + shared.timings.quick_limit;
    let connect = async || shared.connect_until(&account, &password, until).await;
    let done = match on {
        On::Database(database) => quick_sync_account(database, id, connect).await,
        On::Paused(paused) => paused.quick_sync(id, connect).await,
    };
    match done {
        Ok(summary) => {
            let mut planner = shared.planner();
            planner.quick_succeeded(id);
            if summary.needs_full_pass() {
                planner.full_wanted(id, Instant::now());
            }
            drop(planner);
            shared.watching.notify_one();
        }
        // why: a slow server is not one that cannot be reached, which probes would end the wait for
        Err(SyncError::Imap(error))
            if !error.refuses_password() && time::Instant::now() >= until =>
        {
            let slow = "the mail server answers too slowly for a quick pass";
            shared.unable(id, Pass::Quick, Failure::new(FailureKind::Server, slow));
            // why: a batch is stored only when complete, so the next quick pass would start the
            // same one again; a full run has no limit, and the gap between two of them holds
            shared.planner().full_wanted(id, Instant::now());
        }
        Err(error) => shared.failed(id, Pass::Quick, error),
    }
}

async fn by_hand(
    shared: &Arc<Shared>,
    database: &mut Option<Database>,
    manual: ManualSync,
    stop: &watch::Receiver<bool>,
) {
    let ManualSync {
        options,
        updates,
        finished,
    } = manual;
    if updates.is_closed() {
        return;
    }
    shared.state.log.write(Event::SyncByHand);
    shared.busy.store(true, Ordering::SeqCst);
    let result = every_account(shared, database, &options, &updates, stop).await;
    shared.busy.store(false, Ordering::SeqCst);
    shared.watching.notify_one();
    // why: nobody is left to tell when the client went away
    let _ = finished.send(result);
}

async fn every_account(
    shared: &Arc<Shared>,
    database: &mut Option<Database>,
    options: &SyncOptions,
    updates: &mpsc::Sender<Response>,
    stop: &watch::Receiver<bool>,
) -> Result<(), Failure> {
    let database = tokio::select! {
        database = opened(shared, database) => database?,
        () = updates.closed() => return Ok(()),
    };
    shared.refresh(database)?;
    let accounts = visible_accounts(database, Role::User)?;
    require_accounts(&accounts)?;
    for account in accounts {
        if updates.is_closed() || *stop.borrow() {
            break;
        }
        let info = AccountInfo::from(account.clone());
        if updates
            .send(Response::SyncStarted(info.clone()))
            .await
            .is_err()
        {
            break;
        }
        let Some(result) = one_account(shared, database, &account, options, updates, stop).await
        else {
            break;
        };
        let response = match result {
            Ok(summary) => Response::SyncFinished(summary.into()),
            Err(failure) => Response::AccountFailed {
                account: info,
                failure,
            },
        };
        if updates.send(response).await.is_err() {
            break;
        }
    }
    Ok(())
}

/// `None` for a run that was stopped, by its client or with the daemon.
async fn one_account(
    shared: &Arc<Shared>,
    database: &mut Database,
    account: &Account,
    options: &SyncOptions,
    updates: &mpsc::Sender<Response>,
    stop: &watch::Receiver<bool>,
) -> Option<Result<SyncSummary, Failure>> {
    let id = account.row_id;
    shared.planner().allow(id, Instant::now());
    shared.forget_password(id);
    let password = match awaited_password(shared, database, account, updates, stop).await? {
        Ok(password) => password,
        Err(failure) => {
            shared.unable(id, Pass::Full, failure.clone());
            return Some(Err(failure));
        }
    };
    let _running = Running::start(shared, id);
    let downloading = Cell::new(false);
    let mut told_to_wait = false;
    loop {
        let progress = |progress: Progress| {
            if matches!(progress, Progress::Queued { .. }) {
                downloading.set(true);
            }
            // why: a client that reads slowly misses progress rather than slowing the download
            let _ = updates.try_send(Response::SyncProgress(progress.into()));
        };
        let leave = || updates.is_closed() || *stop.borrow();
        let outcome = tokio::select! {
            outcome = synchronize(shared, database, (account, &password), options, progress, &leave)
                => outcome,
            // why: a run that only lists can be dropped anywhere; once it downloads, dropping it
            // would count a try against the messages under way, so it ends between two batches
            () = async {
                updates.closed().await;
                // why: a change of a draft that began is finished; the run then ends at its pause
                if downloading.get() || shared.drafting.load(Ordering::SeqCst) {
                    future::pending::<()>().await;
                }
            } => return None,
        };
        return match outcome {
            Ok(summary) => {
                let held = summary.held.iter().cloned().map(Held::from).collect();
                shared.full_succeeded(id, held);
                Some(Ok(summary))
            }
            Err(SyncError::Stopped) => None,
            Err(SyncError::AlreadyRunning) => {
                if !told_to_wait {
                    // why: a client that left is noticed by the wait below
                    let _ = updates.send(Response::SyncWaiting).await;
                    told_to_wait = true;
                }
                drafts(shared, On::Database(database)).await;
                tokio::select! {
                    () = time::sleep(shared.timings.lock_retry) => continue,
                    () = updates.closed() => None,
                }
            }
            Err(error) => {
                shared.failed(id, Pass::Full, error);
                Some(Err(error.into()))
            }
        };
    }
}

/// The password for a run by hand, which has to wait for it. The quick passes of the other
/// accounts go on meanwhile. `None` when the run was stopped.
async fn awaited_password(
    shared: &Arc<Shared>,
    database: &mut Database,
    account: &Account,
    updates: &mpsc::Sender<Response>,
    stop: &watch::Receiver<bool>,
) -> Option<Result<Secret, Failure>> {
    let mut asked = shared.ask_password(account);
    loop {
        if let Some(answer) = shared.answered(account.row_id, &asked) {
            return Some(answer);
        }
        if updates.is_closed() || *stop.borrow() {
            return None;
        }
        // why: a list that cannot be read now is read again before the next pass
        let _ = shared.refresh(database);
        drafts(shared, On::Database(database)).await;
        let due = shared.planner().quick_due(Instant::now());
        for other in due {
            quick_pass(shared, On::Database(database), other).await;
        }
        tokio::select! {
            answered = asked.wait_for(Option::is_some) => {
                // why: a request that was cut off ends only with the daemon
                if answered.is_err() {
                    return None;
                }
            }
            () = shared.work.notified() => {}
            () = time::sleep(shared.timings.tick) => {}
            () = updates.closed() => return None,
        }
    }
}

/// Shows an account as synchronizing, also no longer when its run is dropped.
struct Running<'a> {
    shared: &'a Shared,
}

impl<'a> Running<'a> {
    fn start(shared: &'a Shared, account: AccountRowId) -> Self {
        shared.planner().set_running(Some(account));
        Self { shared }
    }
}

impl Drop for Running<'_> {
    fn drop(&mut self) {
        // why: after a panic the supervisor still has to know whose run it was
        if !std::thread::panicking() {
            self.shared.planner().set_running(None);
        }
    }
}

#[cfg(test)]
mod tests {
    use mailroost_core::secret_store::InMemorySecretStore;
    use tempfile::TempDir;

    use super::*;

    const ACCOUNT: AccountRowId = AccountRowId(1);

    // why: without the worker, which would forget an account that the database does not hold
    fn shared(directory: &TempDir) -> Arc<Shared> {
        let secrets = Arc::new(InMemorySecretStore::default());
        let timings = Timings::default();
        Arc::new(Shared {
            state: State::new(directory.path().to_owned(), secrets, Vec::new()),
            timings,
            planner: Mutex::new(Planner::new(timings)),
            accounts: Mutex::default(),
            passwords: Mutex::default(),
            logins: Mutex::default(),
            work: Notify::new(),
            watching: Notify::new(),
            busy: AtomicBool::new(false),
            drafts: Mutex::default(),
            drafting: AtomicBool::new(false),
        })
    }

    // why: on a runtime of one thread this lets every task go as far as it can
    async fn settle() {
        for _ in 0..32 {
            task::yield_now().await;
        }
    }

    /// A login that waits for the test and is then refused, with its caller.
    async fn held_login(
        shared: &Arc<Shared>,
    ) -> (JoinHandle<Result<(), ImapError>>, oneshot::Sender<()>) {
        let (answer, answered) = oneshot::channel::<()>();
        let shared = Arc::clone(shared);
        let caller = tokio::spawn(async move {
            shared
                .log_in(ACCOUNT, async move {
                    let _ = answered.await;
                    Err(ImapError {
                        command: ImapCommand::Login,
                        kind: ImapErrorKind::LoginRefused,
                        code: None,
                    })
                })
                .await
        });
        settle().await;
        (caller, answer)
    }

    fn next_login(
        shared: &Arc<Shared>,
        sent: &Arc<AtomicBool>,
    ) -> JoinHandle<Result<(), ImapError>> {
        let (shared, sent) = (Arc::clone(shared), Arc::clone(sent));
        tokio::spawn(async move {
            shared
                .log_in(ACCOUNT, async move {
                    sent.store(true, Ordering::SeqCst);
                    Ok(())
                })
                .await
        })
    }

    async fn assert_never_sent(
        next: JoinHandle<Result<(), ImapError>>,
        answer: oneshot::Sender<()>,
        sent: &AtomicBool,
    ) {
        settle().await;
        assert!(
            !sent.load(Ordering::SeqCst),
            "sent before the first had its answer"
        );
        answer.send(()).expect("the first login is still waiting");
        let refused = time::timeout(Duration::from_secs(30), next)
            .await
            .expect("an end in time")
            .expect("the caller");
        assert!(refused.is_err_and(|error| error.refuses_password()));
        assert!(!sent.load(Ordering::SeqCst), "sent after the refusal");
    }

    #[tokio::test]
    async fn a_login_that_waits_for_its_turn_is_not_sent_after_a_refusal() {
        let directory = TempDir::new().expect("a temporary directory");
        let shared = shared(&directory);
        let (_first, answer) = held_login(&shared).await;
        let sent = Arc::default();

        let next = next_login(&shared, &sent);

        assert_never_sent(next, answer, &sent).await;
    }

    #[tokio::test]
    async fn a_caller_that_is_dropped_keeps_the_turn_until_the_server_answered() {
        let directory = TempDir::new().expect("a temporary directory");
        let shared = shared(&directory);
        let (first, answer) = held_login(&shared).await;
        first.abort();
        assert!(first.await.is_err_and(|error| error.is_cancelled()));
        let sent = Arc::default();

        let next = next_login(&shared, &sent);

        assert_never_sent(next, answer, &sent).await;
    }

    #[tokio::test]
    async fn a_login_whose_caller_left_before_its_turn_is_not_sent() {
        let directory = TempDir::new().expect("a temporary directory");
        let shared = shared(&directory);
        let (answer, answered) = oneshot::channel::<()>();
        let first = Arc::clone(&shared);
        let first = tokio::spawn(async move {
            first
                .log_in(ACCOUNT, async move {
                    let _ = answered.await;
                    Ok(())
                })
                .await
        });
        settle().await;
        let sent = Arc::default();
        let gone = next_login(&shared, &sent);
        settle().await;
        gone.abort();
        assert!(gone.await.is_err_and(|error| error.is_cancelled()));

        answer.send(()).expect("the first login is still waiting");
        assert!(first.await.expect("the caller").is_ok());
        settle().await;

        assert!(!sent.load(Ordering::SeqCst), "sent for nobody");
    }
}
