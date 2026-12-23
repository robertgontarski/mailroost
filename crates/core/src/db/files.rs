use std::ffi::OsString;
use std::fs::{self, DirBuilder, File, OpenOptions, Permissions};
use std::io;
use std::os::unix::fs::{DirBuilderExt as _, OpenOptionsExt as _, PermissionsExt as _};
use std::path::{Path, PathBuf};

use super::DbError;

const DIRECTORY_MODE: u32 = 0o700;
const FILE_MODE: u32 = 0o600;
const LOCK_FILE_NAME: &str = "open.lock";

pub(super) fn prepare_directory(directory: &Path) -> Result<(), DbError> {
    // why: the mode applies only to what this call creates, so existing parents keep theirs
    DirBuilder::new()
        .recursive(true)
        .mode(DIRECTORY_MODE)
        .create(directory)?;
    fs::set_permissions(directory, Permissions::from_mode(DIRECTORY_MODE))?;
    Ok(())
}

/// Holds an exclusive lock until the returned file is dropped.
pub(super) fn lock(directory: &Path) -> Result<File, DbError> {
    let file = OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(false)
        .mode(FILE_MODE)
        .open(directory.join(LOCK_FILE_NAME))?;
    file.lock()?;
    Ok(file)
}

// why: the file is never opened here, because closing any handle to it would drop the locks SQLite
// holds for another connection in this process
pub(super) fn database_exists(path: &Path) -> Result<bool, DbError> {
    let length = match fs::symlink_metadata(path) {
        Ok(metadata) if metadata.is_file() => Some(metadata.len()),
        Ok(_) => return Err(DbError::NotAFile),
        Err(error) if error.kind() == io::ErrorKind::NotFound => None,
        Err(error) => return Err(error.into()),
    };
    // why: SQLite counts a one-byte file as empty and would write a new database over it
    if length == Some(1) {
        return Err(DbError::WrongKeyOrDamaged);
    }
    // why: SQLite deletes the log of an empty database, and that log may hold the only copy
    if length.unwrap_or(0) == 0 && has_data(&sibling(path, "-wal"))? {
        return Err(DbError::OrphanedLog);
    }
    Ok(length.is_some())
}

pub(super) fn create_database(path: &Path) -> Result<(), DbError> {
    OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(FILE_MODE)
        .open(path)?;
    Ok(())
}

// why: SQLite gives new -wal and -shm files the mode of the database, but keeps that of old ones
pub(super) fn restrict_database(path: &Path) -> Result<(), DbError> {
    fs::set_permissions(path, Permissions::from_mode(FILE_MODE))?;
    for suffix in ["-wal", "-shm", "-journal"] {
        match fs::set_permissions(sibling(path, suffix), Permissions::from_mode(FILE_MODE)) {
            Err(error) if error.kind() != io::ErrorKind::NotFound => return Err(error.into()),
            _ => {}
        }
    }
    Ok(())
}

fn has_data(path: &Path) -> Result<bool, DbError> {
    match fs::symlink_metadata(path) {
        Ok(metadata) => Ok(metadata.len() > 0),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(error) => Err(error.into()),
    }
}

fn sibling(path: &Path, suffix: &str) -> PathBuf {
    let mut name = OsString::from(path);
    name.push(suffix);
    PathBuf::from(name)
}
