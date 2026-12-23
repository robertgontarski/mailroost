use std::sync::Arc;

use apple_native_keyring_store::keychain::Store;
use keyring_core::{CredentialStore, Entry, Error};

use super::{Secret, SecretError, SecretKey, SecretStore};

const SERVICE: &str = "mailroost";

/// Secrets in the user's login keychain.
pub struct KeychainStore {
    // why: held here instead of keyring-core's default store, which is global to the process
    store: Arc<CredentialStore>,
}

impl KeychainStore {
    pub fn new() -> Result<Self, SecretError> {
        let store: Arc<CredentialStore> = Store::new().map_err(classify)?;
        Ok(Self { store })
    }

    fn entry(&self, key: &SecretKey) -> Result<Entry, SecretError> {
        Entry::new_in_store(&self.store, SERVICE, &key.entry_name()).map_err(classify)
    }
}

impl SecretStore for KeychainStore {
    // why: only the raw-byte calls, because `get_password` can put the stored bytes into its error
    fn get(&self, key: &SecretKey) -> Result<Secret, SecretError> {
        let bytes = self.entry(key)?.get_secret().map_err(classify)?;
        Ok(Secret::new(bytes))
    }

    fn set(&self, key: &SecretKey, secret: &Secret) -> Result<(), SecretError> {
        self.entry(key)?
            .set_secret(secret.expose())
            .map_err(classify)
    }

    fn delete(&self, key: &SecretKey) -> Result<(), SecretError> {
        self.entry(key)?.delete_credential().map_err(classify)
    }
}

fn classify(error: Error) -> SecretError {
    match error {
        Error::NoEntry => SecretError::Missing,
        Error::PlatformFailure(cause) | Error::NoStorageAccess(cause) => from_status(
            cause
                .downcast_ref::<security_framework::base::Error>()
                .map(|cause| cause.code()),
        ),
        _ => SecretError::Backend { status: None },
    }
}

fn from_status(status: Option<i32>) -> SecretError {
    match status {
        // why: -25299 (duplicate item) is what a refused overwrite looks like: the library adds
        // the item after any failed read. -25244 is a write refused for another program's item.
        Some(-128 | -25293 | -25299 | -25244) => SecretError::AccessRefused,
        Some(-25308) => SecretError::Locked,
        _ => SecretError::Backend { status },
    }
}
