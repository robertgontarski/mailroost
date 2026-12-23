//! What each request does, and which role may send it.

use std::sync::Arc;
use std::time::Duration;

use mailroost_core::db::accounts::{self, Account, AccountRowId, AgentLevel};
use mailroost_core::db::actions::{Action, Outcome};
use mailroost_core::db::messages::{self, MessageId};
use mailroost_core::db::{Database, mailboxes, threads, words};
use mailroost_core::imap::MailSource as _;
use mailroost_core::search::{AccountScope, MaxResults, SearchOutcome, SearchRequest, search};
use mailroost_core::sync::{SyncOptions, classify};
use tokio::sync::mpsc;
use tokio::time;

use crate::account;
use crate::draft::{self, Wanted};
use crate::journal::{self, Target, Ticket};
use crate::protocol::{
    AccountChoice, AccountInfo, AccountState, AccountStatus, DaemonState, DaemonStatus, DraftStart,
    Failure, FailureKind, Folder, MAX_AGENT_SEARCH_BYTES, MAX_AGENT_SEARCH_WORDS, Request,
    Response, Role, SearchResults, ShownMessage, ThreadIds,
};
use crate::schedule::Schedule;
use crate::state::{
    DatabaseState, State, addressed_account, no_account, numbered_accounts, require_accounts,
    visible_accounts,
};

/// How long `status` waits for a database that is being opened before it says so.
const OPENING_PATIENCE: Duration = Duration::from_secs(1);

/// The level an account must have for an agent to do this with it; `None` for what no level allows.
// why: every request is named and there is no catch-all, so that one added later does not compile
// until somebody says what an agent needs for it
fn needed_level(request: &Request) -> Option<AgentLevel> {
    match request {
        Request::AccountList
        | Request::Search { .. }
        | Request::Read { .. }
        | Request::Thread { .. }
        | Request::Status => Some(AgentLevel::Read),
        // why: a draft is the one thing an agent may change; a person sends it
        Request::CreateDraft { .. } | Request::UpdateDraft { .. } => Some(AgentLevel::Draft),
        Request::AccountCheck { .. }
        | Request::AccountAdd { .. }
        | Request::AgentAccess { .. }
        | Request::Folders { .. }
        | Request::Sync { .. }
        | Request::AgentLog { .. } => None,
    }
}

/// How the log of agents names a request.
fn logged(request: &Request) -> (Action, Target) {
    let numbered = |number: &Option<i64>| number.map_or(Target::Nothing, Target::Number);
    match request {
        Request::AccountCheck { .. } => (Action::CheckAccount, Target::Nothing),
        Request::AccountAdd { .. } => (Action::AddAccount, Target::Nothing),
        Request::AccountList => (Action::ListAccounts, Target::Nothing),
        Request::AgentAccess { account, .. } => (Action::SetAgentAccess, Target::Number(*account)),
        Request::Folders { account } => (Action::Folders, numbered(account)),
        Request::Sync { account, .. } => (Action::Sync, numbered(account)),
        Request::Search { account, .. } => {
            let target = match account {
                None => Target::Nothing,
                Some(AccountChoice::Number(number)) => Target::Number(*number),
                Some(AccountChoice::Address(login)) => Target::login(login),
            };
            (Action::Search, target)
        }
        Request::Read { id } => (Action::Read, Target::Message(*id)),
        Request::Thread { id } => (Action::Thread, Target::Message(*id)),
        Request::Status => (Action::Status, Target::Nothing),
        Request::CreateDraft { start, .. } => {
            let target = match start {
                DraftStart::New { account, .. } => Target::login(account),
                DraftStart::Reply { id } => Target::Message(*id),
            };
            (Action::CreateDraft, target)
        }
        Request::UpdateDraft { id, .. } => (Action::UpdateDraft, Target::Message(*id)),
        Request::AgentLog { .. } => (Action::ReadLog, Target::Nothing),
    }
}

/// Records a request of an agent that is refused without being looked at; `None` for one that
/// cannot be read.
pub(crate) async fn turned_away(state: &State, request: Option<&Request>, kind: FailureKind) {
    let (action, target) = request.map_or((Action::Unreadable, Target::Nothing), logged);
    let ticket = state.journal.ticket(action, target);
    // why: the client gets a refusal either way, which gives nothing away
    let _ = ticket.finish(Some(journal::outcome_of(kind))).await;
}

/// The last response of a request. `folders` and `sync` send the ones before it through `updates`.
///
/// Every request of an agent passes here and leaves an entry in the log, refused ones too.
pub(crate) async fn answer(
    state: &Arc<State>,
    schedule: &Schedule,
    role: Role,
    request: Request,
    updates: mpsc::Sender<Response>,
) -> Response {
    let mut ticket = (role == Role::Agent).then(|| {
        let (action, target) = logged(&request);
        state.journal.ticket(action, target)
    });
    let needed = match (role, needed_level(&request)) {
        // why: a person is not limited by the levels
        (Role::User, _) => Some(AgentLevel::None),
        (Role::Agent, needed) => needed,
    };
    let response = match needed {
        None => Response::Failed(Failure::new(
            FailureKind::Refused,
            "an agent is not allowed to do this",
        )),
        Some(needed) => async {
            if let Some(ticket) = ticket.as_mut().filter(|ticket| ticket.changes()) {
                // why: only changes of drafts get here, and their entry needs the database
                draft::database_within_patience(state).await?;
                ticket.begin().await?;
            }
            handle(
                state,
                schedule,
                (role, needed),
                request,
                updates,
                &mut ticket,
            )
            .await
        }
        .await
        .unwrap_or_else(Response::Failed),
    };
    // why: a change of a draft that was queued took its entry with it
    let Some(ticket) = ticket else {
        return response;
    };
    let outcome = match &response {
        Response::Failed(failure) => journal::outcome_of(failure.kind),
        _ => Outcome::Done,
    };
    match ticket.finish(Some(outcome)).await {
        Ok(()) => response,
        Err(failure) => Response::Failed(failure),
    }
}

async fn handle(
    state: &Arc<State>,
    schedule: &Schedule,
    (role, needed): (Role, AgentLevel),
    request: Request,
    updates: mpsc::Sender<Response>,
    ticket: &mut Option<Ticket>,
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
        Request::AgentAccess {
            account,
            level,
            organize,
        } => {
            let level = level.map(AgentLevel::from);
            let changed = account::set_agent_access(state, account, level, organize).await?;
            schedule.accounts_changed();
            Response::AgentAccessSet(changed)
        }
        Request::Folders { account } => {
            folders(state, schedule, role, account, &updates).await?;
            Response::Done
        }
        Request::Sync {
            account,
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
            schedule.sync(account, options, updates).await?;
            Response::Done
        }
        Request::Search {
            account,
            text,
            from,
            max,
        } => Response::Found(find(state, role, account, text, from, max).await?),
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
            Response::Draft(draft::answer(state, schedule, (role, needed), wanted, ticket).await?)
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
            Response::Draft(draft::answer(state, schedule, (role, needed), wanted, ticket).await?)
        }
        Request::AgentLog { max } => Response::AgentLog(journal::read(state, max).await?),
    })
}

async fn folders(
    state: &Arc<State>,
    schedule: &Schedule,
    role: Role,
    number: Option<i64>,
    updates: &mpsc::Sender<Response>,
) -> Result<(), Failure> {
    let accounts = numbered_accounts(state.accounts(role).await?, number)?;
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
    account: Option<AccountChoice>,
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
            // why: an agent hears the same when there is no account and when all are hidden
            if role == Role::User {
                require_accounts(&accounts)?;
            }
            let chosen = account
                .map(|choice| chosen_account(accounts.clone(), role, choice))
                .transpose()?;
            let ids: Vec<AccountRowId> = match &chosen {
                Some(account) => vec![account.row_id],
                None => accounts.iter().map(|account| account.row_id).collect(),
            };
            let scope = if role == Role::User && chosen.is_none() {
                AccountScope::All
            } else {
                AccountScope::Only(&ids)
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

/// The account a request names, among those `role` may see.
fn chosen_account(
    accounts: Vec<Account>,
    role: Role,
    choice: AccountChoice,
) -> Result<Account, Failure> {
    match choice {
        // why: an agent that could try numbers would learn of hidden accounts from the gaps
        AccountChoice::Number(_) if role == Role::Agent => Err(Failure::new(
            FailureKind::Refused,
            "an agent names an account by its address",
        )),
        AccountChoice::Number(number) => numbered_accounts(accounts, Some(number))?
            .pop()
            .ok_or_else(|| no_account(number)),
        AccountChoice::Address(login) => addressed_account(accounts, &login),
    }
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
