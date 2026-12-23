//! What one account thread and the rest of the daemon share: its queue and what it is doing.

use std::collections::VecDeque;
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicUsize, Ordering};
use std::thread;
use std::time::Duration;

use mailroost_core::db::accounts::AccountRowId;
use mailroost_core::secret_store::AccountId;
use tokio::sync::{Notify, watch};
use tokio::time;

use super::manual::SyncJob;
use super::{WAITING_COMMANDS, lock};
use crate::draft::DraftJob;
use crate::due::Pass;
use crate::protocol::{Failure, FailureKind};

#[derive(Default)]
struct Queue {
    drafts: VecDeque<DraftJob>,
    /// Runs by hand that wait for the thread.
    manual: VecDeque<SyncJob>,
}

pub(super) struct Lane {
    pub(super) account: AccountRowId,
    /// Tells the account apart from a later one with the same number.
    pub(super) uuid: AccountId,
    /// Wakes the thread when something may have fallen due or was queued.
    pub(super) work: Notify,
    queue: Mutex<Queue>,
    /// How much the thread is in the middle of, see [`Working`].
    busy: AtomicUsize,
    /// A change of a draft is under way, so the run around it must not be dropped.
    drafting: AtomicBool,
    stop: watch::Sender<bool>,
    started: AtomicBool,
    /// The pass a panic happened in.
    crashed: Mutex<Option<Pass>>,
    /// Panics of the thread in a row.
    panics: AtomicU32,
}

impl Lane {
    pub(super) fn new(account: AccountRowId, uuid: AccountId) -> Self {
        Self {
            account,
            uuid,
            work: Notify::new(),
            queue: Mutex::default(),
            busy: AtomicUsize::new(0),
            drafting: AtomicBool::new(false),
            stop: watch::Sender::new(false),
            started: AtomicBool::new(false),
            crashed: Mutex::default(),
            panics: AtomicU32::new(0),
        }
    }

    /// Whether the thread is yet to be started, which is then up to the caller.
    pub(super) fn start(&self) -> bool {
        !self.started.swap(true, Ordering::SeqCst)
    }

    pub(super) fn stopping(&self) -> watch::Receiver<bool> {
        self.stop.subscribe()
    }

    /// The daemon stops or the account is gone.
    pub(super) fn leaving(&self) -> bool {
        *self.stop.borrow()
    }

    /// Ends the thread and what waits for it.
    pub(super) fn end(&self) {
        self.stop.send_replace(true);
        let queue = std::mem::take(&mut *lock(&self.queue));
        let gone = Failure::new(FailureKind::NotFound, "there is no such account");
        for job in queue.drafts {
            job.refuse(gone.clone());
        }
    }

    pub(super) fn push_draft(&self, job: DraftJob) -> bool {
        {
            let mut queue = lock(&self.queue);
            if queue.drafts.len() >= WAITING_COMMANDS {
                return false;
            }
            queue.drafts.push_back(job);
        }
        self.work.notify_one();
        true
    }

    pub(super) fn drafts_waiting(&self) -> usize {
        lock(&self.queue).drafts.len()
    }

    pub(super) fn next_draft(&self) -> Option<DraftJob> {
        lock(&self.queue).drafts.pop_front()
    }

    pub(super) fn take_drafts(&self) -> VecDeque<DraftJob> {
        std::mem::take(&mut lock(&self.queue).drafts)
    }

    /// Whether another run by hand can wait.
    pub(super) fn takes_runs(&self) -> bool {
        lock(&self.queue).manual.len() < WAITING_COMMANDS
    }

    pub(super) fn push_run(&self, job: SyncJob) {
        lock(&self.queue).manual.push_back(job);
        self.work.notify_one();
    }

    pub(super) fn next_run(&self) -> Option<SyncJob> {
        lock(&self.queue).manual.pop_front()
    }

    pub(super) fn run_waiting(&self) -> bool {
        lock(&self.queue).manual.iter().any(|job| !job.abandoned())
    }

    /// Waits `delay`, or less when a run by hand or a change of a draft is queued for someone who
    /// still waits for it.
    // why: the wait after a panic must not hold back an answer somebody waits for. A wake alone
    // does not end it, or an account that keeps crashing would spin
    pub(super) async fn rest(&self, delay: Duration) {
        let rested = time::sleep(delay);
        tokio::pin!(rested);
        // why: what is queued before the wake is waited for leaves a permit, so none is missed
        while !self.asked() {
            tokio::select! {
                () = &mut rested => return,
                () = self.work.notified() => {}
            }
        }
    }

    fn asked(&self) -> bool {
        self.run_waiting() || lock(&self.queue).drafts.iter().any(|job| !job.abandoned())
    }

    /// Whether a run by hand that is asked for now has to wait.
    pub(super) fn busy(&self) -> bool {
        self.busy.load(Ordering::SeqCst) > 0 || self.run_waiting()
    }

    pub(super) fn drafting(&self) -> bool {
        self.drafting.load(Ordering::SeqCst)
    }

    pub(super) fn set_drafting(&self, drafting: bool) {
        self.drafting.store(drafting, Ordering::SeqCst);
    }

    pub(super) fn working(&self, pass: Option<Pass>) -> Working<'_> {
        self.busy.fetch_add(1, Ordering::SeqCst);
        Working { lane: self, pass }
    }

    pub(super) fn crashed(&self) -> Option<Pass> {
        lock(&self.crashed).take()
    }

    /// Counts a panic; `lived` when the thread ran long enough to forget the earlier ones.
    pub(super) fn panicked(&self, lived: bool) -> u32 {
        self.set_drafting(false);
        if lived {
            self.panics.store(0, Ordering::SeqCst);
        }
        self.panics.fetch_add(1, Ordering::SeqCst).saturating_add(1)
    }
}

/// Marks the thread as busy, also no longer when the work is dropped.
pub(super) struct Working<'a> {
    lane: &'a Lane,
    pass: Option<Pass>,
}

impl Drop for Working<'_> {
    fn drop(&mut self) {
        self.lane.busy.fetch_sub(1, Ordering::SeqCst);
        // why: the innermost pass is dropped first, and it is the one that panicked
        if thread::panicking() {
            let mut crashed = lock(&self.lane.crashed);
            *crashed = crashed.or(self.pass);
        }
    }
}
