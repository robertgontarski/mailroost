//! The watching connections and the probes of the servers that cannot be reached.

use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Instant;

use mailroost_core::db::accounts::AccountRowId;
use tokio::net::TcpStream;
use tokio::task::{self, JoinSet};
use tokio::time;

use super::Shared;

/// The watching connections and the probes. Dropping it aborts them all.
#[derive(Default)]
pub(super) struct Watchers {
    tasks: JoinSet<()>,
    watching: BTreeMap<AccountRowId, (u64, task::AbortHandle)>,
    probed: BTreeMap<AccountRowId, Instant>,
}

impl Watchers {
    pub(super) fn reconcile(&mut self, shared: &Arc<Shared>) {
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
    pub(super) fn probe(&mut self, shared: &Arc<Shared>, now: Instant) {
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
                shared.wake(id);
            });
        }
    }
}
