//! What every connection and the schedule share: the secrets and the connection to the database
//! that answers requests.

use std::panic;
use std::path::PathBuf;
use std::sync::{Arc, Mutex, PoisonError};

use mailroost_core::db::Database;
use mailroost_core::db::accounts::{self, Account, AgentLevel};
use mailroost_core::imap::{ImapError, ImapSource, MailSource as _, ServerConfig};
use mailroost_core::secret_store::{Secret, SecretStore};
use tokio::sync::{OnceCell, watch};
use tokio::task;

use crate::journal::{self, Journal};
use crate::keys::Keys;
use crate::log::{Event, Log};
use crate::protocol::{Failure, FailureKind, Role};

#[derive(Clone)]
pub(crate) enum DatabaseState {
    /// Most of the time this takes is the keychain's.
    Opening,
    Ready(Arc<Mutex<Database>>),
    Failed(Failure),
}

pub(crate) struct State {
    pub(crate) data_dir: PathBuf,
    pub(crate) keys: Arc<Keys>,
    pub(crate) log: Log,
    pub(crate) journal: Journal,
    extra_roots: Vec<Vec<u8>>,
    database: watch::Sender<DatabaseState>,
    // why: a search of an agent must not hold up what the user asks
    agent_database: OnceCell<Arc<Mutex<Database>>>,
}

impl State {
    /// Starts to open the database, without waiting for it.
    pub(crate) fn new(
        data_dir: PathBuf,
        secrets: Arc<dyn SecretStore>,
        extra_roots: Vec<Vec<u8>>,
    ) -> Arc<Self> {
        let (journal, jobs) = Journal::new();
        let state = Arc::new(Self {
            journal,
            log: Log::new(&data_dir),
            data_dir,
            keys: Arc::new(Keys::new(secrets)),
            extra_roots,
            database: watch::Sender::new(DatabaseState::Opening),
            agent_database: OnceCell::new(),
        });
        state.open();
        tokio::spawn(journal::write(Arc::clone(&state), jobs));
        state
    }

    // why: a task of its own, so that a caller that gives up does not lose the attempt and cause a
    // second dialog of the keychain
    fn open(self: &Arc<Self>) {
        let state = Arc::clone(self);
        state.log.write(Event::DatabaseOpening);
        tokio::spawn(async move {
            let opening = Arc::clone(&state);
            let opened = task::spawn_blocking(move || opening.open_connection()).await;
            let next = match opened {
                Ok(Ok(database)) => DatabaseState::Ready(Arc::new(Mutex::new(database))),
                Ok(Err(failure)) => DatabaseState::Failed(failure),
                Err(_) => DatabaseState::Failed(Failure::new(
                    FailureKind::Database,
                    "opening the database failed",
                )),
            };
            match &next {
                DatabaseState::Failed(failure) => {
                    state.log.write(Event::DatabaseFailed(failure.kind));
                    state.keys.forget_database_key();
                }
                _ => state.log.write(Event::DatabaseOpened),
            }
            state.database.send_replace(next);
        });
    }

    /// Another connection to the database. It blocks.
    pub(crate) fn open_connection(&self) -> Result<Database, Failure> {
        Ok(Database::open(&self.data_dir, self.keys.as_ref())?)
    }

    pub(crate) fn database_state(&self) -> watch::Receiver<DatabaseState> {
        self.database.subscribe()
    }

    /// The connection that answers requests, once it is open. After a failure it is tried again.
    pub(crate) async fn database(self: &Arc<Self>) -> Result<Arc<Mutex<Database>>, Failure> {
        let again = self.database.send_if_modified(|state| {
            let failed = matches!(state, DatabaseState::Failed(_));
            if failed {
                *state = DatabaseState::Opening;
            }
            failed
        });
        if again {
            self.open();
        }
        let mut receiver = self.database.subscribe();
        let state = receiver
            .wait_for(|state| !matches!(state, DatabaseState::Opening))
            .await
            .map(|state| state.clone());
        match state {
            Ok(DatabaseState::Ready(database)) => Ok(database),
            Ok(DatabaseState::Failed(failure)) => Err(failure),
            Ok(DatabaseState::Opening) | Err(_) => Err(Failure::new(
                FailureKind::Database,
                "the database is not open",
            )),
        }
    }

    // why: opened after the first one, which created the database and got its key
    async fn agent_database(self: &Arc<Self>) -> Result<Arc<Mutex<Database>>, Failure> {
        let open = || async {
            let state = Arc::clone(self);
            task::spawn_blocking(move || state.open_connection())
                .await
                .unwrap_or_else(|_| {
                    Err(Failure::new(
                        FailureKind::Database,
                        "opening the database failed",
                    ))
                })
                .map(|database| Arc::new(Mutex::new(database)))
        };
        self.agent_database.get_or_try_init(open).await.cloned()
    }

    /// Runs `work` on the connection that answers the requests of the user.
    pub(crate) async fn query<T: Send + 'static>(
        self: &Arc<Self>,
        work: impl FnOnce(&mut Database) -> Result<T, Failure> + Send + 'static,
    ) -> Result<T, Failure> {
        self.query_as(Role::User, work).await
    }

    /// Runs `work` on the connection that answers the requests of `role`.
    pub(crate) async fn query_as<T: Send + 'static>(
        self: &Arc<Self>,
        role: Role,
        work: impl FnOnce(&mut Database) -> Result<T, Failure> + Send + 'static,
    ) -> Result<T, Failure> {
        let mut database = self.database().await?;
        if role == Role::Agent {
            database = self.agent_database().await?;
        }
        let done = task::spawn_blocking(move || {
            work(&mut database.lock().unwrap_or_else(PoisonError::into_inner))
        })
        .await;
        match done {
            Ok(result) => result,
            // why: goes on in the task of the connection, which is the one that ends
            Err(error) if error.is_panic() => panic::resume_unwind(error.into_panic()),
            Err(_) => Err(Failure::new(FailureKind::Other, "the daemon is stopping")),
        }
    }

    pub(crate) async fn accounts(self: &Arc<Self>, role: Role) -> Result<Vec<Account>, Failure> {
        self.query_as(role, move |database| visible_accounts(database, role))
            .await
    }

    pub(crate) async fn password(&self, account: &Account) -> Result<Secret, Failure> {
        self.keys
            .password(account.uuid.clone())
            .await
            .map_err(|error| {
                Failure::new(
                    FailureKind::Database,
                    format!("cannot get the password of this account: {error}"),
                )
            })
    }

    pub(crate) fn server(&self, host: &str, port: std::num::NonZeroU16) -> ServerConfig {
        let mut server = ServerConfig::new(host, port);
        server.extra_roots.clone_from(&self.extra_roots);
        server
    }
}

/// The accounts `role` may know of. Every answer that depends on accounts starts from this list.
pub(crate) fn visible_accounts(database: &Database, role: Role) -> Result<Vec<Account>, Failure> {
    let mut accounts = accounts::list(database.connection())?;
    match role {
        Role::User => {}
        Role::Agent => accounts.retain(|account| account.agent_level >= AgentLevel::Read),
    }
    Ok(accounts)
}

pub(crate) async fn connect(
    server: &ServerConfig,
    login: &str,
    password: &Secret,
) -> Result<ImapSource, ImapError> {
    let mut source = ImapSource::new(server.clone());
    source.login(login, password).await?;
    Ok(source)
}

/// Refuses an agent what the level of this account does not allow. Only for an account out of
/// [`visible_accounts`]: the refusal says that the account is there.
pub(crate) fn permit(account: &Account, role: Role, needed: AgentLevel) -> Result<(), Failure> {
    if role == Role::Agent && account.agent_level < needed {
        return Err(Failure::new(
            FailureKind::Refused,
            "the access level of agents for this account does not allow this; the user can raise \
             it in a terminal with `mailroost account agent-access <NUMBER> on`",
        ));
    }
    Ok(())
}

pub(crate) fn no_account(number: i64) -> Failure {
    Failure::new(
        FailureKind::NotFound,
        format!("there is no account {number}"),
    )
}

/// The one with this number, or all of them when none is named. Fails also when there is no account
/// at all.
pub(crate) fn numbered_accounts(
    mut accounts: Vec<Account>,
    number: Option<i64>,
) -> Result<Vec<Account>, Failure> {
    require_accounts(&accounts)?;
    if let Some(number) = number {
        accounts.retain(|account| account.row_id.0 == number);
        if accounts.is_empty() {
            return Err(no_account(number));
        }
    }
    Ok(accounts)
}

/// The only one of `accounts` with this login. The caller passes what its role may see, so that a
/// hidden account neither answers nor makes an address ambiguous.
pub(crate) fn addressed_account(accounts: Vec<Account>, login: &str) -> Result<Account, Failure> {
    let mut named = accounts
        .into_iter()
        .filter(|account| account.login == login);
    match (named.next(), named.next()) {
        (Some(account), None) => Ok(account),
        (Some(_), Some(_)) => Err(Failure::new(
            FailureKind::Usage,
            "several accounts have this address, so which one is meant cannot be told",
        )),
        (None, _) => Err(Failure::new(
            FailureKind::NotFound,
            "there is no account with this address",
        )),
    }
}

/// Fails when there is no account for a person to work with.
pub(crate) fn require_accounts(accounts: &[Account]) -> Result<(), Failure> {
    if accounts.is_empty() {
        return Err(Failure::new(
            FailureKind::NotFound,
            "there is no account yet; add one with `mailroost account add`",
        ));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::num::NonZeroU16;
    use std::sync::mpsc;
    use std::time::Duration;

    use mailroost_core::db::accounts::{AccountKind, NewAccount, SyncLimit};
    use mailroost_core::secret_store::{AccountId, InMemorySecretStore};
    use tempfile::TempDir;
    use tokio::sync::oneshot;
    use tokio::time;

    use super::*;
    use crate::account::set_agent_access;

    #[tokio::test]
    async fn access_of_agents_is_taken_away_while_a_query_of_an_agent_holds_its_connection() {
        let directory = TempDir::new().expect("a temporary directory");
        let secrets = Arc::new(InMemorySecretStore::default());
        let state = State::new(directory.path().to_owned(), secrets, Vec::new());
        let account = NewAccount {
            uuid: AccountId::random().expect("a random id"),
            kind: AccountKind::Imap,
            host: "localhost".to_owned(),
            port: NonZeroU16::new(993).expect("a port"),
            login: "user@example.test".to_owned(),
            limit: SyncLimit::Full,
        };
        let added = state
            .query(move |database| Ok(accounts::insert(database.connection(), &account)?))
            .await;
        let Ok(id) = added else {
            panic!("the account was not added");
        };
        assert!(
            set_agent_access(&state, id.0, Some(AgentLevel::Draft), None)
                .await
                .is_ok()
        );
        let (entered, holding) = oneshot::channel();
        let (release, released) = mpsc::channel::<()>();
        let agent = Arc::clone(&state);
        let agent_query = tokio::spawn(async move {
            agent
                .query_as(Role::Agent, move |_| {
                    let _ = entered.send(());
                    // why: a test that fails drops the sender, which ends the wait too
                    let _ = released.recv();
                    Ok(())
                })
                .await
        });
        holding.await.expect("the query of the agent runs");

        let changed = time::timeout(
            Duration::from_secs(30),
            set_agent_access(&state, id.0, Some(AgentLevel::None), None),
        )
        .await
        .expect("the user waited for the query of the agent");

        assert!(changed.is_ok_and(|account| !account.agent_access));
        assert!(!agent_query.is_finished());
        release.send(()).expect("the query is still waiting");
        assert!(agent_query.await.is_ok_and(|done| done.is_ok()));
    }
}
