//! The secret store as the daemon uses it. A call can wait for minutes on a dialog of the
//! keychain, so it runs off the async threads, one call at a time for each account, and is visible
//! while it waits.

use std::collections::{BTreeMap, HashMap};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

use mailroost_core::secret_store::{AccountId, Secret, SecretError, SecretKey, SecretStore};
use tokio::sync::Semaphore;
use tokio::task;

/// A call that is younger than this is not taken to wait for the user.
const PATIENCE: Duration = Duration::from_millis(500);

pub(crate) struct Keys {
    store: Arc<dyn SecretStore>,
    // why: a second connection to the database must not make the keychain ask again
    database_key: Mutex<Option<Secret>>,
    // why: callers that gave up would otherwise leave one blocked thread each behind
    turn: Arc<Semaphore>,
    // why: apart from the others, so that a dialog about one password holds up no other account
    password_turns: Mutex<HashMap<AccountId, Arc<Semaphore>>>,
    calls: Mutex<Calls>,
}

#[derive(Default)]
struct Calls {
    next: u64,
    /// Calls the store has not answered: when each began, and whose password it is about.
    pending: BTreeMap<u64, (Instant, Option<AccountId>)>,
}

impl Keys {
    pub(crate) fn new(store: Arc<dyn SecretStore>) -> Self {
        Self {
            store,
            database_key: Mutex::default(),
            turn: Arc::new(Semaphore::new(1)),
            password_turns: Mutex::default(),
            calls: Mutex::default(),
        }
    }

    /// Makes the next opening ask the store again, after a key that did not open the database.
    pub(crate) fn forget_database_key(&self) {
        *self.database_key() = None;
    }

    fn database_key(&self) -> MutexGuard<'_, Option<Secret>> {
        self.database_key
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
    }

    /// Whether the store keeps a call waiting. `visible` says whose passwords the asker may know
    /// about; the database key concerns everyone.
    pub(crate) fn waiting(&self, visible: impl Fn(&AccountId) -> bool) -> bool {
        self.calls().pending.values().any(|(since, account)| {
            since.elapsed() >= PATIENCE && account.as_ref().is_none_or(&visible)
        })
    }

    pub(crate) async fn password(
        self: &Arc<Self>,
        account: AccountId,
    ) -> Result<Secret, SecretError> {
        let turn = Arc::clone(
            self.password_turns
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .entry(account.clone())
                .or_insert_with(|| Arc::new(Semaphore::new(1))),
        );
        let key = SecretKey::ImapPassword(account);
        self.after(turn, move |keys| keys.get(&key)).await
    }

    pub(crate) async fn in_turn<T: Send + 'static>(
        self: &Arc<Self>,
        work: impl FnOnce(&Self) -> Result<T, SecretError> + Send + 'static,
    ) -> Result<T, SecretError> {
        self.after(Arc::clone(&self.turn), work).await
    }

    async fn after<T: Send + 'static>(
        self: &Arc<Self>,
        turn: Arc<Semaphore>,
        work: impl FnOnce(&Self) -> Result<T, SecretError> + Send + 'static,
    ) -> Result<T, SecretError> {
        let failed = SecretError::Backend { status: None };
        let turn = turn.acquire_owned().await.map_err(|_| failed)?;
        let keys = Arc::clone(self);
        task::spawn_blocking(move || {
            let _turn = turn;
            work(&keys)
        })
        .await
        .map_err(|_| failed)?
    }

    fn tracked<T>(&self, key: &SecretKey, call: impl FnOnce() -> T) -> T {
        let account = match key {
            SecretKey::ImapPassword(account) => Some(account.clone()),
            SecretKey::DatabaseKeyV1 => None,
        };
        let number = {
            let mut calls = self.calls();
            let number = calls.next;
            calls.next += 1;
            calls.pending.insert(number, (Instant::now(), account));
            number
        };
        let _done = Done { keys: self, number };
        call()
    }

    fn calls(&self) -> MutexGuard<'_, Calls> {
        self.calls.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

struct Done<'a> {
    keys: &'a Keys,
    number: u64,
}

impl Drop for Done<'_> {
    fn drop(&mut self) {
        self.keys.calls().pending.remove(&self.number);
    }
}

impl SecretStore for Keys {
    fn get(&self, key: &SecretKey) -> Result<Secret, SecretError> {
        let database = *key == SecretKey::DatabaseKeyV1;
        // why: the lock is not held while the store answers, which `waiting` must not wait for
        if database && let Some(secret) = self.database_key().clone() {
            return Ok(secret);
        }
        let secret = self.tracked(key, || self.store.get(key))?;
        if database {
            *self.database_key() = Some(secret.clone());
        }
        Ok(secret)
    }

    fn set(&self, key: &SecretKey, secret: &Secret) -> Result<(), SecretError> {
        self.tracked(key, || self.store.set(key, secret))?;
        // why: or every account would read the key of a new database from the store again
        if *key == SecretKey::DatabaseKeyV1 {
            *self.database_key() = Some(secret.clone());
        }
        Ok(())
    }

    fn delete(&self, key: &SecretKey) -> Result<(), SecretError> {
        self.tracked(key, || self.store.delete(key))
    }
}
