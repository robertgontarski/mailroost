use super::DbError;
use crate::random;
use crate::secret_store::{Secret, SecretError, SecretKey, SecretStore};

pub(super) const KEY_LENGTH: usize = 32;

pub(super) fn existing(secrets: &dyn SecretStore) -> Result<Secret, DbError> {
    match secrets.get(&SecretKey::DatabaseKeyV1) {
        Ok(key) => checked(key),
        Err(SecretError::Missing) => Err(DbError::KeyMissing),
        Err(error) => Err(error.into()),
    }
}

pub(super) fn for_new_database(secrets: &dyn SecretStore) -> Result<Secret, DbError> {
    match secrets.get(&SecretKey::DatabaseKeyV1) {
        // why: a first run that stopped before creating the file has already stored its key
        Ok(key) => checked(key),
        Err(SecretError::Missing) => create(secrets),
        Err(error) => Err(error.into()),
    }
}

fn create(secrets: &dyn SecretStore) -> Result<Secret, DbError> {
    let mut bytes = [0; KEY_LENGTH];
    random::fill(&mut bytes).map_err(DbError::Randomness)?;
    let key = Secret::new(bytes);

    secrets.set(&SecretKey::DatabaseKeyV1, &key)?;
    // why: a file encrypted with a key the store did not keep could never be opened again
    match secrets.get(&SecretKey::DatabaseKeyV1) {
        Ok(stored) if stored.expose() == key.expose() => Ok(key),
        Ok(_) | Err(SecretError::Missing) => Err(DbError::KeyNotStored),
        Err(error) => Err(error.into()),
    }
}

fn checked(key: Secret) -> Result<Secret, DbError> {
    match key.expose().len() {
        KEY_LENGTH => Ok(key),
        found => Err(DbError::KeyLength { found }),
    }
}
