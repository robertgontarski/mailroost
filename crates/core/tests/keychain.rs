#![cfg(target_os = "macos")]

use mailroost_core::secret_store::{
    AccountId, KeychainStore, Secret, SecretError, SecretKey, SecretStore,
};

/// Removes the entry when the test ends, also when an assertion fails.
struct Cleanup<'a> {
    store: &'a KeychainStore,
    key: SecretKey,
}

impl Drop for Cleanup<'_> {
    fn drop(&mut self) {
        match self.store.delete(&self.key) {
            Ok(()) | Err(SecretError::Missing) => {}
            Err(error) => eprintln!(
                "remove the keychain entry mailroost / {} by hand: {error}",
                self.key.entry_name()
            ),
        }
    }
}

#[test]
#[ignore = "writes to the login keychain; run by hand: cargo nextest run -p mailroost-core \
            --test keychain --run-ignored only --locked"]
fn a_secret_is_written_read_replaced_and_deleted_in_the_login_keychain() {
    // why: only a password entry of a new random account; the database key entry may be the one
    // that opens the user's real database
    let key = SecretKey::ImapPassword(AccountId::random().expect("random account id"));
    let store = KeychainStore::new().expect("login keychain");
    assert_eq!(store.get(&key).err(), Some(SecretError::Missing));
    let cleanup = Cleanup { store: &store, key };
    let key = &cleanup.key;

    for value in [b"first\0\xff".as_slice(), b"second"] {
        store.set(key, &Secret::new(value)).expect("write");

        assert_eq!(store.get(key).expect("read").expose(), value);
    }

    store.delete(key).expect("delete");

    assert_eq!(store.get(key).err(), Some(SecretError::Missing));
    assert_eq!(store.delete(key), Err(SecretError::Missing));
}
