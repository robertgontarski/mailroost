//! The thread of one account. Its passes that write run one after another: a synchronization by
//! hand first, then the quick pass, then a full run. Changes of drafts go before them, and between
//! the batches of a full run go those and the quick pass that fell due.
//!
//! A full run holds one of the places of the full runs from its start to its end, also during the
//! quick passes and changes of drafts between its batches. It takes its place only once the
//! password is there, and gives it up while another process holds the lock of the account.

use std::cell::Cell;
use std::future::{self, Future};
use std::ops::ControlFlow;
use std::pin::Pin;
use std::sync::Arc;
use std::time::Instant;

use mailroost_core::db::Database;
use mailroost_core::db::accounts::{Account, AccountRowId};
use mailroost_core::drafts::Writer;
use mailroost_core::secret_store::Secret;
use mailroost_core::sync::{
    Paused, Progress, SyncError, SyncOptions, SyncSummary, quick_sync_account, sync_account_pausing,
};
use tokio::sync::{OwnedSemaphorePermit, Semaphore, mpsc};
use tokio::time;

use super::lane::Lane;
use super::manual::{Outcome, SyncJob};
use super::{Shared, random};
use crate::draft;
use crate::due::Pass;
use crate::protocol::{AccountInfo, Failure, FailureKind, Held, Response};

type Requested = Pin<Box<dyn Future<Output = Option<OwnedSemaphorePermit>>>>;

/// The place of a full run that this thread asks for, or got and has not used yet. There is never
/// more than one request, which keeps its turn until it is dropped.
// why: a granted place is held also before it is looked at, so no request may stay while the
// thread waits for something without a time limit, such as the keychain
#[derive(Default)]
struct Slot {
    requested: Option<Requested>,
    granted: Option<OwnedSemaphorePermit>,
}

impl Slot {
    fn request(&mut self, slots: &Arc<Semaphore>) {
        if self.requested.is_none() && self.granted.is_none() {
            let slots = Arc::clone(slots);
            // why: the semaphore is never closed
            self.requested = Some(Box::pin(async move { slots.acquire_owned().await.ok() }));
        }
    }

    fn waiting(&self) -> bool {
        self.requested.is_some()
    }

    /// Ends when the request is granted. Dropping this keeps the request.
    async fn wait(&mut self) {
        if let Some(requested) = &mut self.requested {
            self.granted = requested.await;
            self.requested = None;
        }
    }

    /// The place, if there is one now; asks for one otherwise.
    async fn take(&mut self, slots: &Arc<Semaphore>) -> Option<OwnedSemaphorePermit> {
        self.request(slots);
        tokio::select! {
            biased;
            () = self.wait() => {}
            () = future::ready(()) => {}
        }
        self.granted.take()
    }

    fn give_up(&mut self) {
        *self = Self::default();
    }
}

/// Runs until the daemon stops or the account is gone.
pub(super) async fn run(shared: &Arc<Shared>, lane: &Lane) {
    let mut stop = lane.stopping();
    let mut worker = Worker {
        shared,
        lane,
        database: None,
        slot: Slot::default(),
    };
    let mut failures = 0;
    while !lane.leaving() {
        if lane.drafts_waiting() > 0 {
            match opened(shared, &mut worker.database).await {
                Ok(database) => drafts(shared, lane, On::Database(database)).await,
                // why: the clients hear why nothing was done
                Err(failure) => {
                    for job in lane.take_drafts() {
                        job.refuse(failure.clone());
                    }
                }
            }
            // why: no `continue`, or drafts that keep coming would keep a `sync` and the passes
            // from ever starting
        }
        if let Some(job) = lane.next_run() {
            worker.by_hand(job).await;
            continue;
        }
        let wait = match worker.background().await {
            Ok(true) => {
                failures = 0;
                continue;
            }
            Ok(false) => {
                failures = 0;
                let due = shared
                    .planner()
                    .next_due(lane.account, !worker.slot.waiting());
                due.map_or(shared.timings.tick, |due| {
                    due.saturating_duration_since(Instant::now())
                        .min(shared.timings.tick)
                })
            }
            Err(_) => {
                // why: the requests report why the database cannot be used
                worker.database = None;
                worker.slot.give_up();
                failures += 1;
                shared.timings.backoff(failures, random())
            }
        };
        tokio::select! {
            () = lane.work.notified() => {}
            () = time::sleep(wait) => {}
            _ = stop.changed() => {}
            () = worker.slot.wait(), if worker.slot.waiting() => {}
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

struct Worker<'a> {
    shared: &'a Arc<Shared>,
    lane: &'a Lane,
    database: Option<Database>,
    slot: Slot,
}

impl Worker<'_> {
    /// Makes what is due; returns whether there was anything.
    async fn background(&mut self) -> Result<bool, Failure> {
        let (shared, lane) = (self.shared, self.lane);
        let id = lane.account;
        let now = Instant::now();
        let quick = shared.planner().quick_due(now).contains(&id);
        let full = shared.planner().full_due(now).contains(&id);
        if !full {
            self.slot.give_up();
        }
        let Some(account) = shared.account(id).filter(|_| quick || full) else {
            return Ok(false);
        };
        let database = opened(shared, &mut self.database).await?;
        if quick {
            quick_pass(shared, lane, On::Database(database)).await;
        }
        if !full || lane.run_waiting() || lane.leaving() {
            return Ok(quick);
        }
        let password = match shared.password_now(&account) {
            Some(Ok(password)) => password,
            unanswered => {
                self.slot.give_up();
                if let Some(Err(failure)) = unanswered {
                    shared.unable(id, Pass::Full, failure);
                    return Ok(true);
                }
                return Ok(quick);
            }
        };
        let Some(_place) = self.slot.take(&shared.slots).await else {
            return Ok(quick);
        };
        full_run(shared, lane, database, (&account, &password)).await;
        shared.refresh_one(database, id);
        shared.watching.notify_one();
        Ok(true)
    }

    async fn by_hand(&mut self, job: SyncJob) {
        // why: the run waits for the keychain, and asks for its own place after that
        self.slot.give_up();
        if job.abandoned() {
            return;
        }
        let (shared, lane) = (self.shared, self.lane);
        let _working = lane.working(None);
        let SyncJob {
            account,
            several,
            options,
            updates,
            outcome,
        } = job;
        let started = Response::SyncStarted {
            account: AccountInfo::from(account.clone()),
            several,
        };
        // why: a client that left is noticed by the run
        let _ = updates.send(started).await;
        let waiting = Response::SyncWaiting {
            account: account.row_id.0,
            several,
        };
        let result = self
            .one_account(&account, &options, &updates, &waiting)
            .await;
        self.slot.give_up();
        if let Some(database) = &self.database {
            shared.refresh_one(database, account.row_id);
        }
        shared.watching.notify_one();
        // why: nobody is left to tell when the client went away
        let _ = outcome.send(result);
    }

    /// `None` for a run that was stopped, by its client or with the daemon.
    async fn one_account(
        &mut self,
        account: &Account,
        options: &SyncOptions,
        updates: &mpsc::Sender<Response>,
        waiting: &Response,
    ) -> Outcome {
        let (shared, lane) = (self.shared, self.lane);
        let id = account.row_id;
        if let Err(failure) = opened(shared, &mut self.database).await {
            return Some(Err(failure));
        }
        shared.planner().allow(id, Instant::now());
        shared.forget_password(id);
        let password = match self.awaited_password(account, updates).await? {
            Ok(password) => password,
            Err(failure) => {
                shared.unable(id, Pass::Full, failure.clone());
                return Some(Err(failure));
            }
        };
        let downloading = Cell::new(false);
        let mut running = None;
        let mut told_to_wait = false;
        loop {
            let place = self
                .awaited_place(updates, waiting, &mut told_to_wait)
                .await?;
            running.get_or_insert_with(|| Running::start(shared, id));
            let database = self.database.as_mut()?;
            let progress = |progress: Progress| {
                if matches!(progress, Progress::Queued { .. }) {
                    downloading.set(true);
                }
                // why: a client that reads slowly misses progress rather than slowing the download
                let _ = updates.try_send(Response::SyncProgress {
                    account: id.0,
                    progress: progress.into(),
                });
            };
            let leave = || updates.is_closed() || lane.leaving();
            let working = lane.working(Some(Pass::Full));
            let chosen = (account, &password);
            let outcome = tokio::select! {
                outcome = synchronize(shared, lane, database, chosen, options, progress, &leave)
                    => outcome,
                // why: a run that only lists can be dropped anywhere; once it downloads, dropping
                // it would count a try against the messages under way, so it ends between two
                // batches
                () = async {
                    updates.closed().await;
                    // why: a change of a draft that began is finished; the run then ends at its
                    // pause
                    if downloading.get() || lane.drafting() {
                        future::pending::<()>().await;
                    }
                } => return None,
            };
            drop(working);
            return match outcome {
                Ok(summary) => {
                    let held = summary.held.iter().cloned().map(Held::from).collect();
                    shared.full_succeeded(id, held);
                    Some(Ok(summary))
                }
                Err(SyncError::Stopped) => None,
                Err(SyncError::AlreadyRunning) => {
                    drop(place);
                    tell_to_wait(updates, waiting, &mut told_to_wait);
                    drafts(shared, lane, On::Database(database)).await;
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

    /// The password for a run by hand, which has to wait for it. The quick passes and drafts of
    /// the account go on meanwhile. `None` when the run was stopped.
    async fn awaited_password(
        &mut self,
        account: &Account,
        updates: &mpsc::Sender<Response>,
    ) -> Option<Result<Secret, Failure>> {
        let (shared, lane) = (self.shared, self.lane);
        let mut asked = shared.ask_password(account);
        loop {
            if let Some(answer) = shared.answered(account.row_id, &asked) {
                return Some(answer);
            }
            if updates.is_closed() || lane.leaving() {
                return None;
            }
            self.meanwhile().await;
            tokio::select! {
                answered = asked.wait_for(Option::is_some) => {
                    // why: a request that was cut off ends only with the daemon
                    if answered.is_err() {
                        return None;
                    }
                }
                () = lane.work.notified() => {}
                () = time::sleep(shared.timings.tick) => {}
                () = updates.closed() => return None,
            }
        }
    }

    /// The place of a run by hand among the full runs. `None` when the run was stopped.
    async fn awaited_place(
        &mut self,
        updates: &mpsc::Sender<Response>,
        waiting: &Response,
        told_to_wait: &mut bool,
    ) -> Option<OwnedSemaphorePermit> {
        let (shared, lane) = (self.shared, self.lane);
        loop {
            if updates.is_closed() || lane.leaving() {
                return None;
            }
            if let Some(place) = self.slot.take(&shared.slots).await {
                return Some(place);
            }
            tell_to_wait(updates, waiting, told_to_wait);
            self.meanwhile().await;
            tokio::select! {
                () = self.slot.wait(), if self.slot.waiting() => {}
                () = lane.work.notified() => {}
                () = time::sleep(shared.timings.tick) => {}
                () = updates.closed() => return None,
            }
        }
    }

    /// What goes on while a run by hand waits.
    async fn meanwhile(&mut self) {
        let (shared, lane) = (self.shared, self.lane);
        let Some(database) = &mut self.database else {
            return;
        };
        drafts(shared, lane, On::Database(database)).await;
        if shared
            .planner()
            .quick_due(Instant::now())
            .contains(&lane.account)
        {
            quick_pass(shared, lane, On::Database(database)).await;
        }
    }
}

fn tell_to_wait(updates: &mpsc::Sender<Response>, waiting: &Response, told: &mut bool) {
    if !*told {
        // why: nothing of this run is waiting to be taken yet, and a client that left needs
        // nothing
        let _ = updates.try_send(waiting.clone());
        *told = true;
    }
}

async fn full_run(
    shared: &Arc<Shared>,
    lane: &Lane,
    database: &mut Database,
    chosen: (&Account, &Secret),
) {
    let id = chosen.0.row_id;
    let _working = lane.working(Some(Pass::Full));
    let _running = Running::start(shared, id);
    // why: in the background nothing allows a mass removal
    let options = SyncOptions::default();
    let leave = || lane.leaving() || shared.planner().is_refused(id);
    let outcome = synchronize(shared, lane, database, chosen, &options, |_| {}, &leave).await;
    match outcome {
        Ok(summary) => {
            let held = summary.held.into_iter().map(Held::from).collect();
            shared.full_succeeded(id, held);
        }
        Err(error) => shared.failed(id, Pass::Full, error),
    }
}

/// A full run that makes the changes of drafts and the quick pass of its account between its
/// batches, and ends there when `leave` says so.
async fn synchronize(
    shared: &Arc<Shared>,
    lane: &Lane,
    database: &mut Database,
    (account, password): (&Account, &Secret),
    options: &SyncOptions,
    progress: impl FnMut(Progress),
    leave: &dyn Fn() -> bool,
) -> Result<SyncSummary, SyncError> {
    let connect = async || shared.connect(account, password).await;
    let between = async |mut paused: Paused<'_>| {
        drafts(shared, lane, On::Paused(&mut paused)).await;
        if shared
            .planner()
            .quick_due(Instant::now())
            .contains(&account.row_id)
        {
            quick_pass(shared, lane, On::Paused(&mut paused)).await;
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
async fn drafts(shared: &Arc<Shared>, lane: &Lane, mut on: On<'_, '_>) {
    for _ in 0..lane.drafts_waiting() {
        let Some(job) = lane.next_draft() else {
            return;
        };
        lane.set_drafting(true);
        let working = lane.working(None);
        // why: boxed, as it runs deep inside a full run
        Box::pin(draft::run(shared, on.writer(), job)).await;
        drop(working);
        lane.set_drafting(false);
    }
}

async fn quick_pass(shared: &Arc<Shared>, lane: &Lane, on: On<'_, '_>) {
    let id = lane.account;
    let Some(account) = shared.account(id) else {
        return;
    };
    let password = match shared.password_now(&account) {
        None => return,
        Some(Ok(password)) => password,
        Some(Err(failure)) => return shared.unable(id, Pass::Quick, failure),
    };
    let _working = lane.working(Some(Pass::Quick));
    shared.planner().quick_started(id, Instant::now());
    // why: the drafts and a run by hand of the account wait for this, and a server can answer very
    // slowly for a long time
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

/// Shows an account as synchronizing, also no longer when its run is dropped.
struct Running<'a> {
    shared: &'a Shared,
    account: AccountRowId,
}

impl<'a> Running<'a> {
    fn start(shared: &'a Shared, account: AccountRowId) -> Self {
        shared.planner().set_running(account, true);
        Self { shared, account }
    }
}

impl Drop for Running<'_> {
    fn drop(&mut self) {
        self.shared.planner().set_running(self.account, false);
    }
}
