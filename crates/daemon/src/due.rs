//! What the schedule decides: what is due, how long to wait after a failure, which account is
//! paused and whether the Mac slept. Nothing here waits or talks to anything; the time is passed in.

use std::collections::{BTreeMap, BTreeSet};
use std::time::{Duration, Instant, SystemTime};

use mailroost_core::db::accounts::AccountRowId;
use mailroost_core::imap::IdleTimings;

use crate::protocol::{AccountState, Failure, Held};

/// Every interval of the synchronization in the background.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Timings {
    /// From the end of one full run of an account to the next.
    pub full_interval: Duration,
    /// At least this long between two full runs that a quick pass asked for.
    pub full_gap: Duration,
    /// From the start of one quick pass of an account to the next, when nothing is announced.
    pub quick_interval: Duration,
    /// At least this long between two quick passes of an account, however much is announced.
    pub quick_gap: Duration,
    /// How long one quick pass in the background may take; past it, it counts as a failure.
    pub quick_limit: Duration,
    /// The wait after the first failure; it doubles with each further one.
    pub retry_first: Duration,
    pub retry_longest: Duration,
    /// The wait for a lock that another process holds.
    pub lock_retry: Duration,
    /// How often the clocks and the watched connections are looked at.
    pub tick: Duration,
    /// The system clock running ahead of the monotonic one by more than this means sleep.
    pub sleep_jump: Duration,
    /// How often a server that cannot be reached is tried with a bare connection.
    pub probe_interval: Duration,
    /// How long a pass under way may take to reach a point to stop at, when the daemon stops.
    pub stop_patience: Duration,
    pub idle: IdleTimings,
}

impl Default for Timings {
    fn default() -> Self {
        Self {
            full_interval: Duration::from_secs(30 * 60),
            full_gap: Duration::from_secs(5 * 60),
            quick_interval: Duration::from_secs(45),
            quick_gap: Duration::from_secs(5),
            quick_limit: Duration::from_secs(120),
            retry_first: Duration::from_secs(5),
            retry_longest: Duration::from_secs(5 * 60),
            lock_retry: Duration::from_secs(5),
            tick: Duration::from_secs(5),
            sleep_jump: Duration::from_secs(30),
            probe_interval: Duration::from_secs(15),
            stop_patience: Duration::from_secs(3),
            idle: IdleTimings::default(),
        }
    }
}

impl Timings {
    /// The wait after `failures` failures in a row, at most a quarter shorter by chance, so that
    /// accounts that failed together do not come back together.
    pub(crate) fn backoff(&self, failures: u32, random: u32) -> Duration {
        let doubled = 1_u32 << failures.saturating_sub(1).min(20);
        let wait = self
            .retry_first
            .saturating_mul(doubled)
            .min(self.retry_longest);
        wait - (wait / 4).mul_f64(f64::from(random) / f64::from(u32::MAX))
    }
}

/// The two clocks as they were last read.
pub(crate) struct Clock {
    monotonic: Instant,
    wall: SystemTime,
}

impl Clock {
    pub(crate) fn new(monotonic: Instant, wall: SystemTime) -> Self {
        Self { monotonic, wall }
    }

    /// Whether the Mac slept since the last reading: the monotonic clock stops during sleep and
    /// the system clock does not.
    pub(crate) fn slept(
        &mut self,
        monotonic: Instant,
        wall: SystemTime,
        threshold: Duration,
    ) -> bool {
        let awake = monotonic.saturating_duration_since(self.monotonic);
        // why: a system clock that was set back says nothing about sleep
        let passed = wall.duration_since(self.wall).unwrap_or_default();
        *self = Self::new(monotonic, wall);
        passed.saturating_sub(awake) > threshold
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Pass {
    Full,
    Quick,
}

#[derive(Default)]
struct Retry {
    failures: u32,
    not_before: Option<Instant>,
    failure: Option<Failure>,
}

impl Retry {
    fn allows(&self, now: Instant) -> bool {
        self.not_before.is_none_or(|at| at <= now)
    }
}

struct Entry {
    /// A folder has saved progress, which only a `sync` by hand gives a new account.
    synchronized: bool,
    /// The login has worked since the daemon started.
    proven: bool,
    refused: bool,
    /// The secret store has not answered about the password, so no pass can start.
    awaiting: bool,
    full_due: Instant,
    quick_due: Instant,
    full_ended: Option<Instant>,
    quick_started: Option<Instant>,
    full: Retry,
    quick: Retry,
    held: Vec<Held>,
    /// The last failure was one of the network.
    offline: bool,
    /// The answer to the last probe while offline.
    reached: Option<bool>,
}

impl Entry {
    fn active(&self) -> bool {
        self.synchronized && !self.refused
    }

    /// Whether a pass can get anywhere. While the probes find no server, a pass would only hold
    /// the others up until its connection timed out.
    fn reachable(&self) -> bool {
        !(self.offline && self.reached == Some(false))
    }

    fn startable(&self) -> bool {
        self.active() && self.reachable() && !self.awaiting
    }

    fn retry(&mut self, pass: Pass) -> &mut Retry {
        match pass {
            Pass::Full => &mut self.full,
            Pass::Quick => &mut self.quick,
        }
    }
}

pub(crate) struct Planner {
    timings: Timings,
    entries: BTreeMap<AccountRowId, Entry>,
    /// The accounts whose full run is under way.
    running: BTreeSet<AccountRowId>,
    /// Grows when every watching connection has to be opened again.
    generation: u64,
}

impl Planner {
    pub(crate) fn new(timings: Timings) -> Self {
        Self {
            timings,
            entries: BTreeMap::new(),
            running: BTreeSet::new(),
            generation: 0,
        }
    }

    /// The accounts there are now, each with whether it has been synchronized.
    pub(crate) fn accounts(&mut self, known: &[(AccountRowId, bool)], now: Instant) {
        self.entries
            .retain(|id, _| known.iter().any(|(found, _)| found == id));
        for &(id, synchronized) in known {
            self.entry(id, now).synchronized = synchronized;
        }
    }

    /// Drops what is known of an account whose number no longer means it.
    pub(crate) fn forget(&mut self, id: AccountRowId) {
        self.entries.remove(&id);
    }

    /// Whether a folder of the account has saved progress, without waiting for the whole list.
    pub(crate) fn synchronized(&mut self, id: AccountRowId, synchronized: bool) {
        if let Some(entry) = self.entries.get_mut(&id) {
            entry.synchronized = synchronized;
        }
    }

    fn entry(&mut self, id: AccountRowId, now: Instant) -> &mut Entry {
        let quick_due = now + self.timings.quick_interval;
        self.entries.entry(id).or_insert_with(|| Entry {
            synchronized: false,
            proven: false,
            refused: false,
            awaiting: false,
            full_due: now,
            quick_due,
            full_ended: None,
            quick_started: None,
            full: Retry::default(),
            quick: Retry::default(),
            held: Vec::new(),
            offline: false,
            reached: None,
        })
    }

    /// Everything is due at once, on new connections. A paused account stays paused.
    pub(crate) fn woke(&mut self, now: Instant) {
        self.generation += 1;
        for entry in self.entries.values_mut() {
            entry.full_due = now;
            entry.quick_due = now;
            entry.full = Retry::default();
            entry.quick = Retry::default();
            entry.offline = false;
        }
    }

    pub(crate) fn quick_due(&self, now: Instant) -> Vec<AccountRowId> {
        self.entries
            .iter()
            .filter(|(_, entry)| {
                entry.startable() && entry.quick_due <= now && entry.quick.allows(now)
            })
            .map(|(&id, _)| id)
            .collect()
    }

    pub(crate) fn full_due(&self, now: Instant) -> Vec<AccountRowId> {
        self.entries
            .iter()
            .filter(|(_, entry)| {
                entry.startable() && entry.full_due <= now && entry.full.allows(now)
            })
            .map(|(&id, _)| id)
            .collect()
    }

    /// When something of the account is due next; `None` when nothing will be. Without `full`,
    /// only its quick pass counts, as its full run waits for something else.
    pub(crate) fn next_due(&self, id: AccountRowId, full: bool) -> Option<Instant> {
        let entry = self.entries.get(&id).filter(|entry| entry.startable())?;
        [
            full.then_some((entry.full_due, &entry.full)),
            Some((entry.quick_due, &entry.quick)),
        ]
        .into_iter()
        .flatten()
        .map(|(due, retry)| retry.not_before.map_or(due, |at| at.max(due)))
        .min()
    }

    /// Whether a request for the password of the account is waiting for its answer.
    pub(crate) fn awaiting(&mut self, id: AccountRowId, awaiting: bool) {
        if let Some(entry) = self.entries.get_mut(&id) {
            entry.awaiting = awaiting;
        }
    }

    /// The server announced a change.
    pub(crate) fn announced(&mut self, id: AccountRowId, now: Instant) {
        let gap = self.timings.quick_gap;
        if let Some(entry) = self.entries.get_mut(&id) {
            let soonest = entry.quick_started.map_or(now, |at| now.max(at + gap));
            entry.quick_due = entry.quick_due.min(soonest);
        }
    }

    /// A quick pass found something only a full run can take.
    pub(crate) fn full_wanted(&mut self, id: AccountRowId, now: Instant) {
        let gap = self.timings.full_gap;
        if let Some(entry) = self.entries.get_mut(&id) {
            let soonest = entry.full_ended.map_or(now, |at| now.max(at + gap));
            entry.full_due = entry.full_due.min(soonest);
        }
    }

    // why: set at the start, so that an announcement during the pass brings the next one forward
    pub(crate) fn quick_started(&mut self, id: AccountRowId, now: Instant) {
        let interval = self.timings.quick_interval;
        if let Some(entry) = self.entries.get_mut(&id) {
            entry.quick_started = Some(now);
            entry.quick_due = now + interval;
        }
    }

    pub(crate) fn quick_succeeded(&mut self, id: AccountRowId) {
        if let Some(entry) = self.entries.get_mut(&id) {
            entry.proven = true;
            entry.offline = false;
            entry.quick = Retry::default();
        }
    }

    pub(crate) fn full_succeeded(&mut self, id: AccountRowId, held: Vec<Held>, now: Instant) {
        let interval = self.timings.full_interval;
        let entry = self.entry(id, now);
        entry.proven = true;
        entry.offline = false;
        entry.full = Retry::default();
        entry.quick = Retry::default();
        entry.full_ended = Some(now);
        entry.full_due = now + interval;
        entry.held = held;
    }

    pub(crate) fn failed(
        &mut self,
        id: AccountRowId,
        pass: Pass,
        failure: Failure,
        offline: bool,
        now: Instant,
        random: u32,
    ) {
        let timings = self.timings;
        let entry = self.entry(id, now);
        if offline != entry.offline {
            entry.reached = None;
        }
        entry.offline = offline;
        // why: made again when the wait is over, also when a person asked for it while not due
        match pass {
            Pass::Full => entry.full_due = now,
            Pass::Quick => entry.quick_due = now,
        }
        let retry = entry.retry(pass);
        retry.failures = retry.failures.saturating_add(1);
        retry.not_before = Some(now + timings.backoff(retry.failures, random));
        retry.failure = Some(failure);
    }

    /// Another process holds the lock: the same pass again a little later, and no failure.
    pub(crate) fn busy(&mut self, id: AccountRowId, pass: Pass, now: Instant) {
        let wait = self.timings.lock_retry;
        if let Some(entry) = self.entries.get_mut(&id) {
            match pass {
                Pass::Full => entry.full_due = now + wait,
                Pass::Quick => entry.quick_due = now + wait,
            }
        }
    }

    /// The server refused the password: nothing more is tried until [`Self::allow`].
    pub(crate) fn refused(&mut self, id: AccountRowId, now: Instant) {
        let entry = self.entry(id, now);
        entry.refused = true;
        entry.offline = false;
    }

    /// A person asked for another try.
    pub(crate) fn allow(&mut self, id: AccountRowId, now: Instant) {
        self.entry(id, now).refused = false;
    }

    pub(crate) fn is_refused(&self, id: AccountRowId) -> bool {
        self.entries.get(&id).is_some_and(|entry| entry.refused)
    }

    pub(crate) fn offline(&self) -> Vec<AccountRowId> {
        self.entries
            .iter()
            .filter(|(_, entry)| entry.active() && entry.offline)
            .map(|(&id, _)| id)
            .collect()
    }

    /// What a probe of an offline account found. Only a server that could not be reached and now
    /// can ends the wait: one that always answers and then fails keeps its backoff.
    pub(crate) fn probed(&mut self, id: AccountRowId, reached: bool, now: Instant) {
        let Some(entry) = self.entries.get_mut(&id) else {
            return;
        };
        if reached && entry.reached == Some(false) {
            entry.offline = false;
            entry.full.not_before = None;
            entry.full.failures = 0;
            entry.quick.not_before = None;
            entry.quick.failures = 0;
            entry.quick_due = now;
            self.generation += 1;
        }
        entry.reached = Some(reached);
    }

    /// The accounts to hold a watching connection for, and the generation of those connections.
    // why: only after a login has worked, so that a wrong password is refused once, not twice
    pub(crate) fn watched(&self) -> (Vec<AccountRowId>, u64) {
        let watched = self
            .entries
            .iter()
            .filter(|(_, entry)| entry.active() && entry.proven)
            .map(|(&id, _)| id)
            .collect();
        (watched, self.generation)
    }

    pub(crate) fn set_running(&mut self, id: AccountRowId, running: bool) {
        if running {
            self.running.insert(id);
        } else {
            self.running.remove(&id);
        }
    }

    /// `None` for an account that nothing is going on with.
    pub(crate) fn state(&self, id: AccountRowId) -> Option<AccountState> {
        let entry = self.entries.get(&id);
        if entry.is_some_and(|entry| entry.refused) {
            return Some(AccountState::PasswordRefused);
        }
        if self.running.contains(&id) {
            return Some(AccountState::Synchronizing);
        }
        // why: nothing is retried for an account that still waits for its first `sync`
        let entry = entry.filter(|entry| entry.synchronized)?;
        let failure = entry.full.failure.as_ref().or(entry.quick.failure.as_ref());
        failure.cloned().map(AccountState::Retrying)
    }

    pub(crate) fn held(&self, id: AccountRowId) -> Vec<Held> {
        self.entries
            .get(&id)
            .map(|entry| entry.held.clone())
            .unwrap_or_default()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const ONE: AccountRowId = AccountRowId(1);
    const TWO: AccountRowId = AccountRowId(2);

    fn seconds(count: u64) -> Duration {
        Duration::from_secs(count)
    }

    fn synchronized(now: Instant) -> Planner {
        let mut planner = Planner::new(Timings::default());
        planner.accounts(&[(ONE, true), (TWO, true)], now);
        planner.full_succeeded(ONE, Vec::new(), now);
        planner.full_succeeded(TWO, Vec::new(), now);
        planner
    }

    #[test]
    fn the_wait_after_a_failure_doubles_from_five_seconds_up_to_five_minutes() {
        let timings = Timings::default();

        let waits: Vec<u64> = [1, 2, 3, 4, 7, 8, u32::MAX]
            .into_iter()
            .map(|failures| timings.backoff(failures, 0).as_secs())
            .collect();

        assert_eq!(waits, [5, 10, 20, 40, 300, 300, 300]);
    }

    #[test]
    fn chance_shortens_a_wait_by_at_most_a_quarter() {
        let timings = Timings::default();

        let half = timings.backoff(3, u32::MAX / 2);
        let most = timings.backoff(3, u32::MAX);

        assert_eq!(most, seconds(15));
        assert!(half > most && half < seconds(20), "{half:?}");
    }

    #[test]
    fn a_failed_account_is_not_tried_before_its_wait_is_over() {
        let now = Instant::now();
        let mut planner = Planner::new(Timings::default());
        planner.accounts(&[(ONE, true)], now);
        let failure = Failure::new(crate::protocol::FailureKind::Server, "unreachable");

        planner.failed(ONE, Pass::Full, failure, false, now, 0);

        assert_eq!(planner.full_due(now + seconds(4)), []);
        assert_eq!(planner.full_due(now + seconds(5)), [ONE]);
    }

    #[test]
    fn a_jump_of_the_system_clock_past_the_monotonic_one_means_sleep() {
        let (monotonic, wall) = (Instant::now(), SystemTime::now());
        let threshold = seconds(30);
        let mut clock = Clock::new(monotonic, wall);

        let awake = clock.slept(monotonic + seconds(60), wall + seconds(60), threshold);
        let asleep = clock.slept(monotonic + seconds(65), wall + seconds(3665), threshold);
        let again = clock.slept(monotonic + seconds(70), wall + seconds(3670), threshold);
        let set_back = clock.slept(monotonic + seconds(75), wall, threshold);

        assert_eq!(
            [awake, asleep, again, set_back],
            [false, true, false, false]
        );
    }

    #[test]
    fn after_sleep_everything_is_due_at_once_on_new_connections() {
        let now = Instant::now();
        let mut planner = synchronized(now);
        let (_, before) = planner.watched();

        planner.woke(now + seconds(1));

        assert_eq!(planner.quick_due(now + seconds(1)), [ONE, TWO]);
        assert!(!planner.full_due(now + seconds(1)).is_empty());
        assert_ne!(planner.watched().1, before);
    }

    #[test]
    fn a_refused_password_pauses_only_its_account_until_a_person_asks_again() {
        let now = Instant::now();
        let mut planner = synchronized(now);
        let later = now + seconds(3600);

        planner.refused(ONE, now);
        planner.woke(now);

        assert_eq!(planner.quick_due(later), [TWO]);
        assert_eq!(planner.full_due(later), [TWO]);
        assert_eq!(planner.watched().0, [TWO]);
        assert!(planner.state(ONE) == Some(AccountState::PasswordRefused));

        planner.allow(ONE, later);

        assert_eq!(planner.quick_due(later), [ONE, TWO]);
    }

    #[test]
    fn an_account_that_was_never_synchronized_is_never_due() {
        let now = Instant::now();
        let mut planner = Planner::new(Timings::default());

        planner.accounts(&[(ONE, false)], now);
        planner.woke(now);

        assert_eq!(planner.quick_due(now + seconds(3600)), []);
        assert_eq!(planner.full_due(now + seconds(3600)), []);
        assert_eq!(planner.next_due(ONE, true), None);
    }
}
