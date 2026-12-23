//! What each request does, and which role may send it.

use std::sync::Arc;
use std::time::Duration;

use mailroost_core::db::accounts::{self, AccountRowId};
use mailroost_core::db::messages::{self, MessageId};
use mailroost_core::db::{Database, mailboxes, threads, words};
use mailroost_core::imap::MailSource as _;
use mailroost_core::search::{AccountScope, MaxResults, SearchOutcome, SearchRequest, search};
use mailroost_core::sync::{SyncOptions, classify};
use tokio::sync::{mpsc, oneshot};
use tokio::time;

use crate::account;
use crate::draft::{self, Wanted};
use crate::protocol::{
    AccountInfo, AccountState, AccountStatus, DaemonState, DaemonStatus, Failure, FailureKind,
    Folder, MAX_AGENT_SEARCH_BYTES, MAX_AGENT_SEARCH_WORDS, Request, Response, Role, SearchResults,
    ShownMessage, ThreadIds,
};
use crate::schedule::{ManualSync, Schedule};
use crate::state::{DatabaseState, State, require_accounts, visible_accounts};

/// How long `status` waits for a database that is being opened before it says so.
const OPENING_PATIENCE: Duration = Duration::from_secs(1);

// why: a list of what an agent may do, so that a request added later is refused until it is named
fn allowed(role: Role, request: &Request) -> bool {
    match role {
        Role::User => true,
        Role::Agent => matches!(
            request,
            Request::AccountList
                | Request::Search { .. }
                | Request::Read { .. }
                | Request::Thread { .. }
                | Request::Status
                // why: a draft is the one thing an agent may change; a person sends it
                | Request::CreateDraft { .. }
                | Request::UpdateDraft { .. }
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
        Request::Thread { id } => Response::Thread(thread(state, role, id).await?),
        Request::Status => Response::Status(status(state, schedule, role).await?),
        Request::CreateDraft {
            start,
            to,
            cc,
            bcc,
            text,
        } => {
            let wanted = Wanted::create(start, to, cc, bcc, text);
            Response::Draft(draft::answer(state, schedule, role, wanted).await?)
        }
        Request::UpdateDraft {
            id,
            to,
            cc,
            bcc,
            subject,
            text,
        } => {
            let wanted = Wanted::update(id, to, cc, bcc, subject, text);
            Response::Draft(draft::answer(state, schedule, role, wanted).await?)
        }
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
        let listed = async {
            let password = state.password(&account).await?;
            let mut source = schedule.connect_asked(&account, &password).await?;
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

// why: the time of a search grows with its words, also by what only a closed account holds
fn within_limits(text: &str, from: Option<&str>) -> Result<(), Failure> {
    for value in [Some(text), from].into_iter().flatten() {
        if value.len() > MAX_AGENT_SEARCH_BYTES || words::count(value)? > MAX_AGENT_SEARCH_WORDS {
            return Err(Failure::new(
                FailureKind::Usage,
                format!(
                    "a search of an agent takes at most {} KiB and {MAX_AGENT_SEARCH_WORDS} words \
                     in `text` and in `from`",
                    MAX_AGENT_SEARCH_BYTES / 1024
                ),
            ));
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
    if role == Role::Agent {
        within_limits(&text, from.as_deref())?;
    }
    state
        .query_as(role, move |database| {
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
        .query_as(role, move |database| {
            let message = MessageId(id);
            let login = owner(database, role, message)?;
            let content =
                messages::read(database.connection(), message)?.ok_or_else(|| missing(message))?;
            Ok(ShownMessage::new(message, login, content))
        })
        .await
}

async fn thread(state: &Arc<State>, role: Role, id: i64) -> Result<ThreadIds, Failure> {
    state
        .query_as(role, move |database| {
            let message = MessageId(id);
            let login = owner(database, role, message)?;
            let thread =
                threads::read(database.connection(), message)?.ok_or_else(|| missing(message))?;
            Ok(ThreadIds {
                account: login,
                truncated: thread.truncated,
                messages: thread.messages.iter().map(|found| found.id.0).collect(),
            })
        })
        .await
}

pub(crate) fn missing(message: MessageId) -> Failure {
    Failure::new(
        FailureKind::NotFound,
        format!("there is no message with id {}", message.0),
    )
}

/// The login of the account of a message that this role may see.
// why: decided before anything of the message is read, so that nothing about a hidden message, not
// even a failure to read it, differs from a missing one
pub(crate) fn owner(
    database: &Database,
    role: Role,
    message: MessageId,
) -> Result<String, Failure> {
    let account =
        accounts::of_message(database.connection(), message)?.ok_or_else(|| missing(message))?;
    Ok(visible_accounts(database, role)?
        .into_iter()
        .find(|found| found.row_id == account)
        .ok_or_else(|| missing(message))?
        .login)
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
                .query_as(role, move |database| {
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
