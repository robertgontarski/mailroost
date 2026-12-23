use std::collections::HashMap;
use std::sync::{Mutex, MutexGuard, PoisonError};

use super::{Secret, SecretError, SecretKey, SecretStore};

/// Keeps secrets in process memory only; everything is lost when the store is dropped.
#[derive(Debug, Default)]
pub struct InMemorySecretStore {
    state: Mutex<State>,
}

#[derive(Debug, Default)]
struct State {
    entries: HashMap<SecretKey, Secret>,
    failure: Option<SecretError>,
}

impl InMemorySecretStore {
    pub fn new() -> Self {
        Self::default()
    }

    /// Makes every later operation fail with `failure`, until called again with `None`.
    pub fn set_failure(&self, failure: Option<SecretError>) {
        self.state().failure = failure;
    }

    fn state(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn available(&self) -> Result<MutexGuard<'_, State>, SecretError> {
        let state = self.state();
        match state.failure {
            Some(failure) => Err(failure),
            None => Ok(state),
        }
    }
}

impl SecretStore for InMemorySecretStore {
    fn get(&self, key: &SecretKey) -> Result<Secret, SecretError> {
        self.available()?
            .entries
            .get(key)
            .cloned()
            .ok_or(SecretError::Missing)
    }

    fn set(&self, key: &SecretKey, secret: &Secret) -> Result<(), SecretError> {
        self.available()?
            .entries
            .insert(key.clone(), secret.clone());
        Ok(())
    }

    fn delete(&self, key: &SecretKey) -> Result<(), SecretError> {
        self.available()?
            .entries
            .remove(key)
            .map(drop)
            .ok_or(SecretError::Missing)
    }
}
