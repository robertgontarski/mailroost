//! The socket file and the lock that says who may replace it.

use std::fs::{self, DirBuilder, File, OpenOptions, Permissions, TryLockError};
use std::io;
use std::os::unix::fs::{
    DirBuilderExt as _, FileTypeExt as _, MetadataExt as _, OpenOptionsExt as _,
    PermissionsExt as _,
};
use std::os::unix::net::SocketAddr;
use std::path::{self, Path, PathBuf};

use tokio::net::UnixListener;

use crate::protocol::socket_path;
use crate::server::ServeError;

const LOCK_FILE: &str = "daemon.lock";
// why: both names are shorter than `daemon.sock`, so a path that fits there fits here too
const STAGING_DIRECTORY: &str = ".b";
const STAGING_SOCKET: &str = "s";

/// The listening socket of one data directory. Dropping it removes the socket file.
pub(crate) struct Socket {
    pub(crate) listener: UnixListener,
    /// The only user whose connections are served.
    pub(crate) owner: u32,
    path: PathBuf,
    // why: declared last, so that the lock is released after the socket file is gone
    _lock: File,
}

impl Socket {
    pub(crate) fn bind(data_dir: &Path) -> Result<Self, ServeError> {
        let directory_failed = |error: io::Error| ServeError::Directory(error.kind());
        let data_dir = path::absolute(data_dir).map_err(directory_failed)?;
        let path = socket_path(&data_dir);
        if SocketAddr::from_pathname(&path).is_err() {
            return Err(ServeError::PathTooLong(path));
        }
        private_directory(&data_dir).map_err(directory_failed)?;
        let owner = fs::metadata(&data_dir).map_err(directory_failed)?.uid();
        let lock = lock(&data_dir)?;
        let listener = listen(&data_dir, &path)?;
        Ok(Self {
            listener,
            owner,
            path,
            _lock: lock,
        })
    }
}

impl Drop for Socket {
    fn drop(&mut self) {
        // why: the next daemon replaces a file that could not be removed
        let _ = fs::remove_file(&self.path);
    }
}

fn private_directory(directory: &Path) -> io::Result<()> {
    DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(directory)?;
    fs::set_permissions(directory, Permissions::from_mode(0o700))
}

fn lock(data_dir: &Path) -> Result<File, ServeError> {
    let file = OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(false)
        .mode(0o600)
        .open(data_dir.join(LOCK_FILE))
        .map_err(|error| ServeError::Lock(error.kind()))?;
    match file.try_lock() {
        Ok(()) => Ok(file),
        Err(TryLockError::WouldBlock) => Err(ServeError::AlreadyRunning),
        Err(TryLockError::Error(error)) => Err(ServeError::Lock(error.kind())),
    }
}

/// The caller holds the lock, so a socket that is already there was left by a daemon that died.
fn listen(data_dir: &Path, path: &Path) -> Result<UnixListener, ServeError> {
    let failed = |error: io::Error| ServeError::Socket(error.kind());
    match fs::symlink_metadata(path) {
        Ok(metadata) if !metadata.file_type().is_socket() => return Err(ServeError::NotASocket),
        Err(error) if error.kind() != io::ErrorKind::NotFound => return Err(failed(error)),
        _ => {}
    }
    // why: a socket is created with the rights the umask leaves, so it is made where nobody else
    // can reach it and moved into place once its rights are narrow
    let staging = data_dir.join(STAGING_DIRECTORY);
    let staged = staging.join(STAGING_SOCKET);
    private_directory(&staging).map_err(failed)?;
    match fs::remove_file(&staged) {
        Err(error) if error.kind() != io::ErrorKind::NotFound => return Err(failed(error)),
        _ => {}
    }
    let listener = UnixListener::bind(&staged).map_err(failed)?;
    fs::set_permissions(&staged, Permissions::from_mode(0o600)).map_err(failed)?;
    fs::rename(&staged, path).map_err(failed)?;
    // why: an empty directory that stays is used again by the next start
    let _ = fs::remove_dir(&staging);
    Ok(listener)
}
