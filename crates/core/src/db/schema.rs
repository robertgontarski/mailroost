use rusqlite::{Connection, Transaction, params};
use rusqlite_migration::{HookResult, M, Migrations};

use super::{DbError, references};

/// Applied in order; a released entry is never edited, reordered or removed.
fn migrations() -> [M<'static>; 5] {
    [
        M::up(include_str!("migrations/0001_initial_schema.sql")),
        M::up(include_str!("migrations/0002_agent_access.sql")),
        M::up_with_hook(
            include_str!("migrations/0003_message_references.sql"),
            backfill_references,
        ),
        M::up(include_str!("migrations/0004_agent_permissions.sql")),
        M::up(include_str!("migrations/0005_agent_action.sql")),
    ]
}

pub(super) fn supported_version(connection: &Connection) -> Result<usize, DbError> {
    let found: i32 = connection.query_row("PRAGMA user_version", [], |row| row.get(0))?;
    // why: SQLite allows a negative value, which no version of this program writes
    let found = u32::try_from(found).map_err(|_| DbError::WrongKeyOrDamaged)?;
    let supported = u32::try_from(migrations().len()).map_err(|_| DbError::Migration)?;
    if found > supported {
        return Err(DbError::NewerSchema { found, supported });
    }
    usize::try_from(found).map_err(|_| DbError::Migration)
}

pub(super) fn migrate(connection: &mut Connection, version: usize) -> Result<(), DbError> {
    // why: `to_latest` returns an error for an empty set, so it runs only when there is work
    let migrations = migrations();
    if version < migrations.len() {
        Migrations::from_slice(&migrations)
            .to_latest(connection)
            .map_err(|_| DbError::Migration)?;
    }
    Ok(())
}

// why: rows are read one at a time, so memory does not grow with the mailbox. The statement is its
// own, so that a later change to how new mail is stored cannot break this upgrade.
fn backfill_references(transaction: &Transaction<'_>) -> HookResult {
    let mut messages = transaction.prepare(
        "SELECT id, account_id, message_id, in_reply_to, references_header FROM message",
    )?;
    let mut insert = transaction.prepare(
        "INSERT INTO message_reference (message_id, account_id, identifier) VALUES (?1, ?2, ?3)",
    )?;
    let mut rows = messages.query([])?;
    while let Some(row) = rows.next()? {
        let id: i64 = row.get(0)?;
        let account: i64 = row.get(1)?;
        let message_id: Option<String> = row.get(2)?;
        let in_reply_to: Option<String> = row.get(3)?;
        let header: Option<String> = row.get(4)?;
        for identifier in references::identifiers(
            message_id.as_deref(),
            in_reply_to.as_deref(),
            header.as_deref(),
        ) {
            insert.execute(params![id, account, identifier])?;
        }
    }
    Ok(())
}
