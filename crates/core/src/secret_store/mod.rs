mod error;
mod key;
#[cfg(target_os = "macos")]
mod keychain;
mod memory;

use std::fmt;

pub use error::SecretError;
pub use key::{AccountId, InvalidAccountId, SecretKey};
#[cfg(target_os = "macos")]
pub use keychain::KeychainStore;
pub use memory::InMemorySecretStore;

pub trait SecretStore: Send + Sync {
    // why: a missing entry is an error variant and never a default, so that a locked or refusing
    // store cannot be taken for an empty one and make the caller create a new database key
    fn get(&self, key: &SecretKey) -> Result<Secret, SecretError>;

    fn set(&self, key: &SecretKey, secret: &Secret) -> Result<(), SecretError>;

    fn delete(&self, key: &SecretKey) -> Result<(), SecretError>;
}

#[derive(Clone)]
pub struct Secret(Vec<u8>);

impl Secret {
    pub fn new(bytes: impl Into<Vec<u8>>) -> Self {
        Self(bytes.into())
    }

    pub fn expose(&self) -> &[u8] {
        &self.0
    }
}

impl fmt::Debug for Secret {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("Secret(<redacted>)")
    }
}
