//! What each request does, and which role may send it.

use std::sync::Arc;
use std::time::Duration;

use mailroost_core::db::accounts::AccountRowId;
use mailroost_core::db::mailboxes;
use mailroost_core::db::messages::{self, MessageId};
use mailroost_core::imap::MailSource as _;
use mailroost_core::search::{AccountScope, MaxResults, SearchOutcome, SearchRequest, search};
use mailroost_core::sync::{SyncOptions, classify};
use tokio::sync::{mpsc, oneshot};
use tokio::time;

use crate::account;
use crate::protocol::{
    AccountInfo, AccountState, AccountStatus, DaemonState, DaemonStatus, Failure, FailureKind,
    Folder, Request, Response, Role, SearchResults, ShownMessage,
};
use crate::schedule::{ManualSync, Schedule};
use crate::state::{DatabaseState, State, connect, require_accounts, visible_accounts};

/// How long `status` waits for a database that is being opened before it says so.
const OPENING_PATIENCE: Duration = Duration::from_secs(1);

// why: a list of what an agent may do, so that a request added later is refused until it is named
fn allowed(role: Role, request: &Request) -> bool {
    match role {
        Role::User => true,
        Role::Agent => matches!(
            request,
            Request::AccountList | Request::Search { .. } | Request::Read { .. } | Request::Status
        ),
    }
}

/// The last response of a request. `folders` and `sync` send the ones before it through `updates`.
pub(crate) async fn answer(
    state: &Arc<State>,
    schedule: &Schedule,
    role: Role,
    request: Request,
    updates: mpsc::Sender<Response>,
) -> Response {
    if !allowed(role, &request) {
        return Response::Failed(Failure::new(
            FailureKind::Other,
            "an agent is not allowed to do this",
        ));
    }
    handle(state, schedule, role, request, updates)
        .await
        .unwrap_or_else(Response::Failed)
}

async fn handle(
    state: &Arc<State>,
    schedule: &Schedule,
    role: Role,
    request: Request,
    updates: mpsc::Sender<Response>,
) -> Result<Response, Failure> {
    Ok(match request {
        Request::AccountCheck { host, port, login } => {
            account::check(state, &host, port, &login).await?;
            Response::Done
        }
        Request::AccountAdd {
            host,
            port,
            login,
            password,
        } => {
            let added = account::add(state, schedule, &host, port, &login, password).await?;
            Response::AccountAdded(added)
        }
        Request::AccountList => Response::Accounts(
            state
                .accounts(role)
                .await?
                .into_iter()
                .map(|account| AccountInfo::seen_by(account, role))
                .collect(),
        ),
        Request::AgentAccess { account, allowed } => {
            let changed = account::set_agent_access(state, account, allowed).await?;
            schedule.accounts_changed();
            Response::AgentAccessSet(changed)
        }
        Request::Folders => {
            folders(state, schedule, role, &updates).await?;
            Response::Done
        }
        Request::Sync {
            limit,
            allow_mass_delete,
        } => {
            let limit = match limit {
                None => None,
                Some(limit) => Some(limit.to_core().ok_or_else(|| {
                    Failure::new(FailureKind::Usage, "expected a date such as 2026-01-31")
                })?),
            };
            let options = SyncOptions {
                limit,
                allow_mass_delete,
            };
            let (finished, result) = oneshot::channel();
            schedule.sync(ManualSync {
                options,
                updates,
                finished,
            })?;
            result.await.map_err(|_| {
                Failure::new(FailureKind::Other, "the synchronization did not finish")
            })??;
            Response::Done
        }
        Request::Search { text, from, max } => {
            Response::Found(find(state, role, text, from, max).await?)
        }
        Request::Read { id } => Response::Message(Box::new(read(state, role, id).await?)),
        Request::Status => Response::Status(status(state, schedule, role).await?),
    })
}

async fn folders(
    state: &Arc<State>,
    schedule: &Schedule,
    role: Role,
    updates: &mpsc::Sender<Response>,
) -> Result<(), Failure> {
    let accounts = state.accounts(role).await?;
    require_accounts(&accounts)?;
    for account in accounts {
        let server = state.server(&account.host, account.port);
        let listed = async {
            let password = state.password(&account).await?;
            let mut source = connect(&server, &account.login, &password)
                .await
                .inspect_err(|error| {
                    if error.refuses_password() {
                        schedule.refused(account.row_id);
                    }
                })?;
            let listed = source.list().await?;
            // why: the list is complete, so a failed goodbye changes nothing
            let _ = source.logout().await;
            Ok::<_, Failure>(listed)
        }
        .await;
        let info = AccountInfo::from(account.clone());
        let response = match listed {
            Ok(listed) => Response::Folders {
                account: info,
                folders: classify(account.kind, &listed)
                    .into_iter()
                    .map(Folder::from)
                    .collect(),
            },
            Err(failure) => Response::AccountFailed {
                account: info,
                failure,
            },
        };
        // why: nobody listens any more, and the request is about to be dropped
        if updates.send(response).await.is_err() {
            break;
        }
    }
    Ok(())
}

async fn find(
    state: &Arc<State>,
    role: Role,
    text: String,
    from: Option<String>,
    max: Option<u32>,
) -> Result<SearchResults, Failure> {
    let max = match max {
        None => MaxResults::default(),
        Some(max) => MaxResults::new(max).ok_or_else(|| {
            Failure::new(
                FailureKind::Usage,
                format!("expected a number from 1 to {}", MaxResults::LARGEST),
            )
        })?,
    };
    state
        .query(move |database| {
            let accounts = visible_accounts(database, role)?;
            let ids: Vec<AccountRowId> = accounts.iter().map(|account| account.row_id).collect();
            // why: an agent hears the same when there is no account and when all are hidden
            let scope = match role {
                Role::User => {
                    require_accounts(&accounts)?;
                    AccountScope::All
                }
                Role::Agent => AccountScope::Only(&ids),
            };
            let request = SearchRequest {
                text: &text,
                from: from.as_deref(),
                max,
            };
            match search(database.connection(), &request, scope)? {
                SearchOutcome::Found(results) => Ok(SearchResults::from(results)),
                SearchOutcome::NothingAsked => Err(Failure::new(
                    FailureKind::Usage,
                    "give a text to find or --from",
                )),
                SearchOutcome::NoWords => Err(Failure::new(
                    FailureKind::Usage,
                    "the text has no letter or digit, so there is no word to find",
                )),
            }
        })
        .await
}

async fn read(state: &Arc<State>, role: Role, id: i64) -> Result<ShownMessage, Failure> {
    state
        .query(move |database| {
            let missing = || {
                Failure::new(
                    FailureKind::NotFound,
                    format!("there is no message with id {id}"),
                )
            };
            let connection = database.connection();
            let message = MessageId(id);
            // why: decided before the message is read, so that nothing about a hidden message, not
            // even a failure to read it, differs from a missing one
            let account = mailroost_core::db::accounts::of_message(connection, message)?
                .ok_or_else(missing)?;
            let login = visible_accounts(database, role)?
                .into_iter()
                .find(|found| found.row_id == account)
                .ok_or_else(missing)?
                .login;
            let content = messages::read(connection, message)?.ok_or_else(missing)?;
            Ok(ShownMessage::new(message, login, content))
        })
        .await
}

async fn status(
    state: &Arc<State>,
    schedule: &Schedule,
    role: Role,
) -> Result<DaemonStatus, Failure> {
    let mut receiver = state.database_state();
    let opened = receiver.wait_for(|state| !matches!(state, DatabaseState::Opening));
    // why: a timeout is an answer here: the state is read below either way
    let _ = time::timeout(OPENING_PATIENCE, opened).await;
    let current = receiver.borrow().clone();

    let mut accounts = Vec::new();
    let daemon = match current {
        DatabaseState::Opening => DaemonState::WaitingForKeychain,
        DatabaseState::Failed(failure) => DaemonState::Failed(failure),
        DatabaseState::Ready(_) => {
            let known = state
                .query(move |database| {
                    let mut known = Vec::new();
                    for account in visible_accounts(database, role)? {
                        let synchronized = mailboxes::list(database.connection(), account.row_id)?
                            .iter()
                            .any(|mailbox| mailbox.progress.is_some());
                        known.push((account, synchronized));
                    }
                    Ok(known)
                })
                .await?;
            // why: a password of a hidden account that is being asked for must not show
            let waiting = state
                .keys
                .waiting(|id| known.iter().any(|(account, _)| account.uuid == *id));
            for (account, synchronized) in known {
                let idle = if synchronized {
                    AccountState::Watching
                } else {
                    AccountState::AwaitingFirstSync
                };
                let (current, held) = schedule.account(account.row_id);
                accounts.push(AccountStatus {
                    account: AccountInfo::seen_by(account, role),
                    state: current.unwrap_or(idle),
                    held,
                });
            }
            if waiting {
                DaemonState::WaitingForKeychain
            } else {
                DaemonState::Ready
            }
        }
    };
    Ok(DaemonStatus {
        version: env!("CARGO_PKG_VERSION").to_owned(),
        state: daemon,
        accounts,
    })
}
