use rusqlite::Connection;
use rusqlite_migration::{M, Migrations};

use super::DbError;

/// Applied in order; a released entry is never edited, reordered or removed.
const MIGRATIONS: &[M<'static>] = &[
    M::up(include_str!("migrations/0001_initial_schema.sql")),
    M::up(include_str!("migrations/0002_agent_access.sql")),
];

pub(super) fn supported_version(connection: &Connection) -> Result<usize, DbError> {
    let found: i32 = connection.query_row("PRAGMA user_version", [], |row| row.get(0))?;
    // why: SQLite allows a negative value, which no version of this program writes
    let found = u32::try_from(found).map_err(|_| DbError::WrongKeyOrDamaged)?;
    let supported = u32::try_from(MIGRATIONS.len()).map_err(|_| DbError::Migration)?;
    if found > supported {
        return Err(DbError::NewerSchema { found, supported });
    }
    usize::try_from(found).map_err(|_| DbError::Migration)
}

pub(super) fn migrate(connection: &mut Connection, version: usize) -> Result<(), DbError> {
    // why: `to_latest` returns an error for an empty set, so it runs only when there is work
    if version < MIGRATIONS.len() {
        Migrations::from_slice(MIGRATIONS)
            .to_latest(connection)
            .map_err(|_| DbError::Migration)?;
    }
    Ok(())
}
