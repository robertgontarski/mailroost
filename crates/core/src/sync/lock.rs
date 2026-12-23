use std::fs::{File, OpenOptions, TryLockError};
use std::os::unix::fs::OpenOptionsExt as _;
use std::path::Path;

use super::SyncError;
use crate::secret_store::AccountId;

/// Held until the file is dropped; the system releases it when the process dies.
pub(super) fn acquire(directory: &Path, account: &AccountId) -> Result<File, SyncError> {
    let file = OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(false)
        .mode(0o600)
        // why: a file of its own, so that locking and closing it cannot touch the locks of SQLite;
        // why: named by the uuid, as SQLite can give the row number of a removed account to another
        .open(directory.join(format!("sync-{}.lock", account.as_str())))
        .map_err(|error| SyncError::Lock(error.kind()))?;
    match file.try_lock() {
        Ok(()) => Ok(file),
        Err(TryLockError::WouldBlock) => Err(SyncError::AlreadyRunning),
        Err(TryLockError::Error(error)) => Err(SyncError::Lock(error.kind())),
    }
}
