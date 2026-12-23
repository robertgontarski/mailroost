//! What every connection and the schedule share: the secrets and the connection to the database
//! that answers requests.

use std::panic;
use std::path::PathBuf;
use std::sync::{Arc, Mutex, PoisonError};

use mailroost_core::db::Database;
use mailroost_core::db::accounts::{self, Account};
use mailroost_core::imap::{ImapError, ImapSource, MailSource as _, ServerConfig};
use mailroost_core::secret_store::{Secret, SecretStore};
use tokio::sync::watch;
use tokio::task;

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
    extra_roots: Vec<Vec<u8>>,
    database: watch::Sender<DatabaseState>,
}

impl State {
    /// Starts to open the database, without waiting for it.
    pub(crate) fn new(
        data_dir: PathBuf,
        secrets: Arc<dyn SecretStore>,
        extra_roots: Vec<Vec<u8>>,
    ) -> Arc<Self> {
        let state = Arc::new(Self {
            log: Log::new(&data_dir),
            data_dir,
            keys: Arc::new(Keys::new(secrets)),
            extra_roots,
            database: watch::Sender::new(DatabaseState::Opening),
        });
        state.open();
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

    /// Runs `work` on the connection that answers requests.
    pub(crate) async fn query<T: Send + 'static>(
        self: &Arc<Self>,
        work: impl FnOnce(&mut Database) -> Result<T, Failure> + Send + 'static,
    ) -> Result<T, Failure> {
        let database = self.database().await?;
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
        self.query(move |database| visible_accounts(database, role))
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
        Role::Agent => accounts.retain(|account| account.agent_access),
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
