//! A synchronization that a client asked for: one run for each account, on its thread.

use std::panic;
use std::sync::Arc;

use mailroost_core::db::accounts::Account;
use mailroost_core::sync::{SyncOptions, SyncSummary};
use tokio::sync::{mpsc, oneshot};
use tokio::task::JoinSet;

use super::{Shared, lock};
use crate::log::Event;
use crate::protocol::{AccountInfo, Failure, FailureKind, Response};
use crate::state::numbered_accounts;

/// Responses of one account that wait for their turn; progress beyond them is dropped.
const WAITING_RESPONSES: usize = 32;

/// How the run of one account ended; `None` for one that was stopped.
pub(super) type Outcome = Option<Result<SyncSummary, Failure>>;

/// The run of one account.
pub(super) struct SyncJob {
    pub(super) account: Account,
    /// The request synchronizes other accounts too.
    pub(super) several: bool,
    pub(super) options: SyncOptions,
    /// The responses before the outcome. When its receiver is gone, the run has to stop.
    pub(super) updates: mpsc::Sender<Response>,
    pub(super) outcome: oneshot::Sender<Outcome>,
}

impl SyncJob {
    /// Whether nobody waits for this run any more.
    pub(super) fn abandoned(&self) -> bool {
        self.updates.is_closed()
    }
}

struct Run {
    info: AccountInfo,
    responses: mpsc::Receiver<Response>,
    outcome: oneshot::Receiver<Outcome>,
}

pub(super) async fn sync(
    shared: &Arc<Shared>,
    number: Option<i64>,
    options: SyncOptions,
    updates: mpsc::Sender<Response>,
) -> Result<(), Failure> {
    let of = Arc::clone(shared);
    let listed = shared
        .state
        .query(move |database| numbered_accounts(of.refresh(database)?, number));
    let accounts = tokio::select! {
        accounts = listed => accounts?,
        () = updates.closed() => return Ok(()),
    };
    let runs = distribute(shared, accounts, options)?;
    shared.state.log.write(Event::SyncByHand);
    forward(runs, &updates).await;
    Ok(())
}

/// Queues a run for every account, on all of them or none.
fn distribute(
    shared: &Shared,
    accounts: Vec<Account>,
    options: SyncOptions,
) -> Result<Vec<Run>, Failure> {
    // why: held throughout, so that two runs keep the same order on every account
    let mut lanes = lock(&shared.lanes);
    let accounts: Vec<_> = accounts
        .into_iter()
        .map(|account| {
            let lane = shared.lane(&mut lanes, account.row_id, &account.uuid);
            (account, lane)
        })
        .collect();
    if !accounts.iter().all(|(_, lane)| lane.takes_runs()) {
        return Err(Failure::new(
            FailureKind::Other,
            "too many synchronizations are waiting",
        ));
    }
    let several = accounts.len() > 1;
    let runs = accounts.into_iter().map(|(account, lane)| {
        let (updates, responses) = mpsc::channel(WAITING_RESPONSES);
        let (finished, outcome) = oneshot::channel();
        if lane.busy() {
            // why: the channel is new and empty
            let _ = updates.try_send(Response::SyncWaiting {
                account: account.row_id.0,
                several,
            });
        }
        let info = AccountInfo::from(account.clone());
        lane.push_run(SyncJob {
            account,
            several,
            options,
            updates,
            outcome: finished,
        });
        Run {
            info,
            responses,
            outcome,
        }
    });
    Ok(runs.collect())
}

/// Passes the responses on as they come, so those of the accounts are mixed.
async fn forward(runs: Vec<Run>, updates: &mpsc::Sender<Response>) {
    // why: dropped with this future, which closes the channel of every run and so stops it
    let mut forwarded = JoinSet::new();
    for run in runs {
        forwarded.spawn(forward_one(run, updates.clone()));
    }
    while let Some(ended) = forwarded.join_next().await {
        // why: goes on in the task of the connection, which is the one that ends
        if let Err(error) = ended
            && error.is_panic()
        {
            panic::resume_unwind(error.into_panic());
        }
    }
}

async fn forward_one(mut run: Run, updates: mpsc::Sender<Response>) {
    let mut started = false;
    loop {
        let response = tokio::select! {
            response = run.responses.recv() => response,
            () = updates.closed() => return,
        };
        let Some(response) = response else {
            break;
        };
        started |= matches!(response, Response::SyncStarted { .. });
        if updates.send(response).await.is_err() {
            return;
        }
    }
    let response = match run.outcome.await {
        Ok(Some(Ok(summary))) => Response::SyncFinished {
            account: run.info.number(),
            summary: summary.into(),
        },
        Ok(Some(Err(failure))) => Response::AccountFailed {
            account: run.info,
            failure,
        },
        // why: the daemon stops, so this account is not reported
        Ok(None) => return,
        Err(_) if started => Response::AccountFailed {
            account: run.info,
            failure: Failure::new(FailureKind::Other, "the synchronization crashed"),
        },
        // why: the account was removed before its turn
        Err(_) => return,
    };
    // why: a client that left needs nothing
    let _ = updates.send(response).await;
}
