use std::error::Error;
use std::fmt;
use std::io;

use rusqlite::ErrorCode;

use crate::secret_store::SecretError;

// why: no variant holds a library error, because those can carry SQL text, the key or mail content
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DbError {
    /// The database file exists and the secret store has no key for it.
    KeyMissing,
    KeyLength {
        found: usize,
    },
    /// The secret store accepted a new key and then returned something else.
    KeyNotStored,
    WrongKeyOrDamaged,
    CipherInactive,
    NewerSchema {
        found: u32,
        supported: u32,
    },
    /// A write-ahead log with data lies next to a missing or empty database file.
    OrphanedLog,
    NotAFile,
    /// A stored row, or a value about to be stored, does not fit its type.
    InvalidValue,
    /// The row to change is not there.
    RowMissing,
    Busy,
    SecretStore(SecretError),
    FileSystem(io::ErrorKind),
    Randomness(io::ErrorKind),
    Migration,
    /// Any other database failure, with SQLite's extended result code when there is one.
    Sqlite {
        code: Option<i32>,
    },
}

impl fmt::Display for DbError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::KeyMissing => f.write_str(
                "the database exists but its key is not in the secret store; the database was \
                 left untouched",
            ),
            Self::KeyLength { found } => write!(
                f,
                "the stored database key has {found} bytes instead of {}",
                super::key::KEY_LENGTH
            ),
            Self::KeyNotStored => f.write_str("the secret store did not keep the new database key"),
            Self::WrongKeyOrDamaged => f.write_str(
                "the database cannot be read: the key is wrong, or the file is damaged or not \
                 encrypted",
            ),
            Self::CipherInactive => {
                f.write_str("database encryption is not active, so the database was not used")
            }
            Self::NewerSchema { found, supported } => write!(
                f,
                "the database has schema version {found} from a newer Mailroost; this version \
                 supports up to {supported}"
            ),
            Self::OrphanedLog => f.write_str(
                "a database log was found without its database; nothing was changed, so move the \
                 log file away or restore the database",
            ),
            Self::NotAFile => f.write_str("the database path is not a regular file"),
            Self::InvalidValue => f.write_str("a database value does not fit its type"),
            Self::RowMissing => f.write_str("the database has no such row"),
            Self::Busy => f.write_str("the database is in use by another process"),
            Self::SecretStore(error) => error.fmt(f),
            Self::FileSystem(kind) => write!(f, "cannot access the database files: {kind}"),
            Self::Randomness(kind) => write!(f, "cannot generate a database key: {kind}"),
            Self::Migration => f.write_str("updating the database schema failed"),
            Self::Sqlite { code: None } => f.write_str("the database failed"),
            Self::Sqlite { code: Some(code) } => {
                write!(f, "the database failed (SQLite code {code})")
            }
        }
    }
}

impl Error for DbError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match self {
            Self::SecretStore(error) => Some(error),
            _ => None,
        }
    }
}

impl From<SecretError> for DbError {
    fn from(error: SecretError) -> Self {
        Self::SecretStore(error)
    }
}

impl From<io::Error> for DbError {
    fn from(error: io::Error) -> Self {
        Self::FileSystem(error.kind())
    }
}

impl From<rusqlite::Error> for DbError {
    fn from(error: rusqlite::Error) -> Self {
        if matches!(
            error,
            rusqlite::Error::InvalidColumnType(..)
                | rusqlite::Error::FromSqlConversionFailure(..)
                | rusqlite::Error::IntegralValueOutOfRange(..)
                | rusqlite::Error::Utf8Error(..)
        ) {
            return Self::InvalidValue;
        }
        let Some(failure) = error.sqlite_error() else {
            return Self::Sqlite { code: None };
        };
        match failure.code {
            ErrorCode::NotADatabase | ErrorCode::DatabaseCorrupt => Self::WrongKeyOrDamaged,
            ErrorCode::DatabaseBusy | ErrorCode::DatabaseLocked => Self::Busy,
            _ => Self::Sqlite {
                code: Some(failure.extended_code),
            },
        }
    }
}
