use std::fs::{File, OpenOptions, TryLockError};
use std::os::unix::fs::OpenOptionsExt as _;
use std::path::Path;

use super::SyncError;

// why: a file of its own, so that locking and closing it cannot touch the locks of SQLite
const FILE_NAME: &str = "sync.lock";

/// Held until the file is dropped; the system releases it when the process dies.
pub(super) fn acquire(directory: &Path) -> Result<File, SyncError> {
    let file = OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(false)
        .mode(0o600)
        .open(directory.join(FILE_NAME))
        .map_err(|error| SyncError::Lock(error.kind()))?;
    match file.try_lock() {
        Ok(()) => Ok(file),
        Err(TryLockError::WouldBlock) => Err(SyncError::AlreadyRunning),
        Err(TryLockError::Error(error)) => Err(SyncError::Lock(error.kind())),
    }
}
