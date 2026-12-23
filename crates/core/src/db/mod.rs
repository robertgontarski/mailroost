pub mod accounts;
pub mod actions;
mod error;
mod files;
mod key;
pub mod mailboxes;
pub mod messages;
pub mod queue;
pub(crate) mod references;
mod schema;
pub mod threads;
mod values;
pub mod words;

use std::fmt::Write as _;
use std::path::{self, Path, PathBuf};
use std::time::Duration;

use rusqlite::config::DbConfig;
use rusqlite::{Connection, OpenFlags, OptionalExtension as _};

use crate::secret_store::{Secret, SecretStore};

pub use error::DbError;

const FILE_NAME: &str = "mailroost.db";
// why: how long a write waits for the one ahead of it. A download batch held the database for up to
// why: 2 s, with megabytes of text in it. Removing 1000 mails of 2 kB, the most a folder loses without
// why: consent, took 4 s, and 12 s in a debug build. A larger removal that the user allows, or one of
// why: very large mails, takes minutes, which no wait should cover: the other write then fails as
// why: busy and can be made again
const BUSY_TIMEOUT: Duration = Duration::from_secs(30);

/// The encrypted database, opened, verified and migrated.
#[derive(Debug)]
pub struct Database {
    connection: Connection,
    directory: PathBuf,
}

impl Database {
    /// Opens the database in `data_dir`, creating the directory, the key and the database when the
    /// database file does not exist yet. An existing file is never replaced or removed.
    pub fn open(data_dir: &Path, secrets: &dyn SecretStore) -> Result<Self, DbError> {
        // why: SQLite reads a relative name that starts with `file:` as a URI
        let data_dir = path::absolute(data_dir)?;
        files::prepare_directory(&data_dir)?;
        // why: two first runs at once could each store a key and leave the file under the lost one
        let _lock = files::lock(&data_dir)?;

        let path = data_dir.join(FILE_NAME);
        // why: decided before the key is asked for, so a missing key never leads to a second one
        // for a file that is already encrypted
        let exists = files::database_exists(&path)?;
        let key = if exists {
            key::existing(secrets)?
        } else {
            let key = key::for_new_database(secrets)?;
            files::create_database(&path)?;
            key
        };
        files::restrict_database(&path)?;

        Ok(Self {
            connection: connect(&path, &key)?,
            directory: data_dir,
        })
    }

    /// The data directory the database was opened in, as an absolute path.
    pub fn directory(&self) -> &Path {
        &self.directory
    }

    pub fn connection(&self) -> &Connection {
        &self.connection
    }

    pub fn connection_mut(&mut self) -> &mut Connection {
        &mut self.connection
    }
}

fn connect(path: &Path, key: &Secret) -> Result<Connection, DbError> {
    // why: without SQLITE_OPEN_CREATE only `files::create_database` can bring the file into being
    let flags = OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_NO_MUTEX;
    let mut connection = Connection::open_with_flags(path, flags)?;
    connection.busy_timeout(BUSY_TIMEOUT)?;
    // why: closing a rejected database must not move its write-ahead log into the file
    connection.set_db_config(DbConfig::SQLITE_DBCONFIG_NO_CKPT_ON_CLOSE, true)?;
    // why: SQLCipher writes its own diagnostics to stderr or the system log, past our error type
    connection.pragma_update(None, "cipher_log_level", "NONE")?;

    apply_key(&connection, key)?;
    verify_encryption(&connection)?;
    // why: checked before any setting that writes, so a newer database stays as it was
    let version = schema::supported_version(&connection)?;
    configure(&connection)?;
    schema::migrate(&mut connection, version)?;

    connection.set_db_config(DbConfig::SQLITE_DBCONFIG_NO_CKPT_ON_CLOSE, false)?;
    Ok(connection)
}

fn apply_key(connection: &Connection, key: &Secret) -> Result<(), DbError> {
    // why: the x'..' form is used as the key itself; any other text is stretched as a passphrase
    let mut raw = String::from("x'");
    for byte in key.expose() {
        // why: writing into a String cannot fail
        let _ = write!(raw, "{byte:02x}");
    }
    raw.push('\'');
    connection.pragma_update(None, "key", &raw)?;
    Ok(())
}

fn verify_encryption(connection: &Connection) -> Result<(), DbError> {
    // why: plain SQLite ignores the key pragma without an error and returns no row here
    let cipher_version: Option<String> = connection
        .query_row("PRAGMA cipher_version", [], |row| row.get(0))
        .optional()?;
    if cipher_version.is_none_or(|version| version.is_empty()) {
        return Err(DbError::CipherInactive);
    }

    // why: the key is only tried once a page is read
    connection.query_row("SELECT count(*) FROM sqlite_master", [], |row| {
        row.get::<_, i64>(0)
    })?;

    let status: Option<String> = connection
        .query_row("PRAGMA cipher_status", [], |row| row.get(0))
        .optional()?;
    if status.as_deref() != Some("1") {
        return Err(DbError::CipherInactive);
    }
    Ok(())
}

fn configure(connection: &Connection) -> Result<(), DbError> {
    let journal_mode: String =
        connection.pragma_update_and_check(None, "journal_mode", "WAL", |row| row.get(0))?;
    if journal_mode != "wal" {
        return Err(DbError::Sqlite { code: None });
    }
    connection.pragma_update(None, "foreign_keys", true)?;
    connection.pragma_update(None, "secure_delete", true)?;
    connection.pragma_update(None, "recursive_triggers", true)?;
    Ok(())
}
