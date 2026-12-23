//! Rows of the `sync_queue` table. No function here begins or commits a transaction.

use std::cmp::Reverse;
use std::collections::{BTreeMap, BTreeSet};

use rusqlite::{Connection, params};

use super::DbError;
use super::accounts::AccountRowId;
use super::mailboxes::{MailboxId, MailboxUid, Uid, UidValidity};
use super::values::{expect_one, from_integer, text_enum};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum QueueState {
    Pending,
    /// Given up; the item is no longer handed out.
    Failed,
}

text_enum!(QueueState {
    Pending => "pending",
    Failed => "failed",
});

/// Why an item failed, as a number so that no server reply or mail content can be kept.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct QueueErrorCode(pub u16);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct QueueItem {
    pub position: MailboxUid,
    /// Unix seconds in UTC.
    pub internal_date: Option<i64>,
    pub attempts: u32,
}

/// Adds a pending item; one that is already queued keeps its state and attempts.
pub fn enqueue(
    connection: &Connection,
    position: MailboxUid,
    internal_date: Option<i64>,
) -> Result<(), DbError> {
    connection
        .prepare_cached(
            "INSERT INTO sync_queue (mailbox_id, uidvalidity, uid, internal_date)
             VALUES (?1, ?2, ?3, ?4)
             ON CONFLICT (mailbox_id, uidvalidity, uid) DO NOTHING",
        )?
        .execute(params![
            position.mailbox,
            position.uidvalidity.get(),
            position.uid.get(),
            internal_date,
        ])?;
    Ok(())
}

/// Up to `limit` pending items of the account: newest first across its folders, undated ones last.
pub fn next(
    connection: &Connection,
    account: AccountRowId,
    limit: usize,
) -> Result<Vec<QueueItem>, DbError> {
    let mailboxes: Vec<MailboxId> = connection
        .prepare_cached("SELECT id FROM mailbox WHERE account_id = ?1")?
        .query_map([account], |row| row.get(0))?
        .collect::<Result<_, _>>()?;

    // why: one query per folder walks the index; a single query over the account would sort the
    // whole queue for every batch
    let mut statement = connection.prepare_cached(
        "SELECT mailbox_id, uidvalidity, uid, internal_date, attempts
           FROM sync_queue
          WHERE mailbox_id = ?1 AND state = ?2
          ORDER BY internal_date DESC, uid DESC
          LIMIT ?3",
    )?;
    let sql_limit = i64::try_from(limit).unwrap_or(i64::MAX);
    let mut items = Vec::new();
    for mailbox in mailboxes {
        let rows =
            statement.query_map(params![mailbox, QueueState::Pending, sql_limit], |row| {
                Ok(QueueItem {
                    position: MailboxUid {
                        mailbox: row.get(0)?,
                        uidvalidity: row.get(1)?,
                        uid: row.get(2)?,
                    },
                    internal_date: row.get(3)?,
                    attempts: row.get(4)?,
                })
            })?;
        for item in rows {
            items.push(item?);
        }
    }
    // why: `None` is the smallest option, so reversing the order puts undated items last
    items.sort_by_key(|item| {
        (
            Reverse(item.internal_date),
            Reverse(item.position.uid),
            item.position.mailbox,
        )
    });
    items.truncate(limit);
    Ok(items)
}

pub fn raise_attempts(connection: &Connection, positions: &[MailboxUid]) -> Result<(), DbError> {
    let mut statement = connection.prepare_cached(
        "UPDATE sync_queue SET attempts = attempts + 1
          WHERE mailbox_id = ?1 AND uidvalidity = ?2 AND uid = ?3",
    )?;
    for position in positions {
        let changed = statement.execute(params![
            position.mailbox,
            position.uidvalidity.get(),
            position.uid.get(),
        ])?;
        expect_one(changed)?;
    }
    Ok(())
}

/// Takes back one attempt, for a fetch that ended without the program dying.
pub fn lower_attempts(connection: &Connection, positions: &[MailboxUid]) -> Result<(), DbError> {
    let mut statement = connection.prepare_cached(
        "UPDATE sync_queue SET attempts = attempts - 1
          WHERE mailbox_id = ?1 AND uidvalidity = ?2 AND uid = ?3 AND attempts > 0",
    )?;
    for position in positions {
        statement.execute(params![
            position.mailbox,
            position.uidvalidity.get(),
            position.uid.get(),
        ])?;
    }
    Ok(())
}

/// Makes every failed item of the account pending again, with no attempts counted.
pub fn retry_failed(connection: &Connection, account: AccountRowId) -> Result<(), DbError> {
    connection
        .prepare_cached(
            "UPDATE sync_queue SET state = ?2, attempts = 0, error_code = NULL
              WHERE state = ?3
                AND mailbox_id IN (SELECT id FROM mailbox WHERE account_id = ?1)",
        )?
        .execute(params![account, QueueState::Pending, QueueState::Failed])?;
    Ok(())
}

/// The date of every queued item of the folder, pending or failed.
pub fn dates(
    connection: &Connection,
    mailbox: MailboxId,
    uidvalidity: UidValidity,
) -> Result<BTreeMap<Uid, Option<i64>>, DbError> {
    let dates = connection
        .prepare_cached(
            "SELECT uid, internal_date FROM sync_queue
              WHERE mailbox_id = ?1 AND uidvalidity = ?2",
        )?
        .query_map(params![mailbox, uidvalidity.get()], |row| {
            Ok((row.get(0)?, row.get(1)?))
        })?
        .collect::<Result<_, _>>()?;
    Ok(dates)
}

/// The dates of the failed items of the account.
pub fn failed_dates(
    connection: &Connection,
    account: AccountRowId,
) -> Result<BTreeSet<Option<i64>>, DbError> {
    let dates = connection
        .prepare_cached(
            "SELECT q.internal_date
               FROM sync_queue AS q
               JOIN mailbox AS m ON m.id = q.mailbox_id
              WHERE m.account_id = ?1 AND q.state = ?2",
        )?
        .query_map(params![account, QueueState::Failed], |row| row.get(0))?
        .collect::<Result<_, _>>()?;
    Ok(dates)
}

pub fn mark_failed(
    connection: &Connection,
    position: MailboxUid,
    error: QueueErrorCode,
) -> Result<(), DbError> {
    let changed = connection
        .prepare_cached(
            "UPDATE sync_queue SET state = ?4, error_code = ?5
              WHERE mailbox_id = ?1 AND uidvalidity = ?2 AND uid = ?3",
        )?
        .execute(params![
            position.mailbox,
            position.uidvalidity.get(),
            position.uid.get(),
            QueueState::Failed,
            error.0,
        ])?;
    expect_one(changed)
}

/// Items that are not queued are skipped.
pub fn remove(connection: &Connection, positions: &[MailboxUid]) -> Result<(), DbError> {
    let mut statement = connection.prepare_cached(
        "DELETE FROM sync_queue WHERE mailbox_id = ?1 AND uidvalidity = ?2 AND uid = ?3",
    )?;
    for position in positions {
        statement.execute(params![
            position.mailbox,
            position.uidvalidity.get(),
            position.uid.get(),
        ])?;
    }
    Ok(())
}

/// Removes every item of the folder, pending or failed, that is under another `UIDVALIDITY` or
/// whose UID is not in `keep`. Returns how many were removed.
pub fn retain(
    connection: &Connection,
    mailbox: MailboxId,
    uidvalidity: UidValidity,
    keep: &BTreeSet<Uid>,
) -> Result<usize, DbError> {
    let mut outside = Vec::new();
    let mut statement = connection
        .prepare_cached("SELECT uidvalidity, uid FROM sync_queue WHERE mailbox_id = ?1")?;
    let mut rows = statement.query([mailbox])?;
    while let Some(row) = rows.next()? {
        let position = MailboxUid {
            mailbox,
            uidvalidity: row.get(0)?,
            uid: row.get(1)?,
        };
        if position.uidvalidity != uidvalidity || !keep.contains(&position.uid) {
            outside.push(position);
        }
    }
    remove(connection, &outside)?;
    Ok(outside.len())
}

/// Items of one folder in this state.
pub fn folder_count(
    connection: &Connection,
    mailbox: MailboxId,
    state: QueueState,
) -> Result<u64, DbError> {
    let count = connection
        .prepare_cached("SELECT count(*) FROM sync_queue WHERE mailbox_id = ?1 AND state = ?2")?
        .query_row(params![mailbox, state], |row| row.get(0))?;
    from_integer(count)
}

pub fn count(
    connection: &Connection,
    account: AccountRowId,
    state: QueueState,
) -> Result<u64, DbError> {
    let count = connection
        .prepare_cached(
            "SELECT count(*)
               FROM sync_queue AS q
               JOIN mailbox AS m ON m.id = q.mailbox_id
              WHERE m.account_id = ?1 AND q.state = ?2",
        )?
        .query_row(params![account, state], |row| row.get(0))?;
    from_integer(count)
}
