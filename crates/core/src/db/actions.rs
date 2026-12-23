//! Rows of the `agent_action` table: what agents asked for and how it ended. An entry holds times,
//! codes, numbers and an account uuid, so no text has a place to go.
//!
//! Unlike in the other modules of rows, [`add`] and [`finish`] begin their own transaction, as an
//! equal refusal has to be found and counted up in one step.

use rusqlite::{Connection, OptionalExtension as _, Transaction, TransactionBehavior, params};

use super::DbError;
use super::messages::MessageId;
use super::values::{expect_one, int_enum, row_id};
use crate::secret_store::AccountId;

row_id!(ActionId);

/// How long an entry is kept, in seconds.
pub const KEPT_SECONDS: i64 = 90 * 86_400;
/// How many of the successful reads are kept, the newest ones. Changes and refusals do not count.
pub const READS_KEPT: u32 = 100_000;
/// How many entries of requests that were refused or failed are kept, the newest ones, failed
/// attempts at changes included. A change that was made, or whose end is not known, is not among
/// them.
pub const REFUSALS_KEPT: u32 = 100_000;
/// Equal refusals within this many seconds of the first one are one entry with a counter.
pub const REPEAT_SECONDS: i64 = 3600;
// why: one delete must not hold the database for long
const CLEAN_CHUNK: u32 = 1000;

/// What an agent asked for. The numbers are stored, so none is changed or used again.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Action {
    ListAccounts,
    Search,
    Read,
    Thread,
    Status,
    CreateDraft,
    UpdateDraft,
    CheckAccount,
    AddAccount,
    SetAgentAccess,
    Folders,
    Sync,
    ReadLog,
    /// A request that could not be read, so what it asked for is not known.
    Unreadable,
}

int_enum!(Action {
    ListAccounts => 1,
    Search => 2,
    Read => 3,
    Thread => 4,
    Status => 5,
    CreateDraft => 6,
    UpdateDraft => 7,
    CheckAccount => 8,
    AddAccount => 9,
    SetAgentAccess => 10,
    Folders => 11,
    Sync => 12,
    ReadLog => 13,
    Unreadable => 14,
});

impl Action {
    /// Whether it changes something, here or on the server.
    pub fn changes(self) -> bool {
        match self {
            Self::CreateDraft
            | Self::UpdateDraft
            | Self::AddAccount
            | Self::SetAgentAccess
            | Self::Sync => true,
            Self::ListAccounts
            | Self::Search
            | Self::Read
            | Self::Thread
            | Self::Status
            | Self::CheckAccount
            | Self::Folders
            | Self::ReadLog
            | Self::Unreadable => false,
        }
    }
}

/// How an action ended. An entry without one has an end that is not known.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Outcome {
    Done,
    Failed,
    Usage,
    NotFound,
    Authentication,
    Server,
    Database,
    Refused,
}

int_enum!(Outcome {
    Done => 0,
    Failed => 1,
    Usage => 2,
    NotFound => 3,
    Authentication => 4,
    Server => 5,
    Database => 6,
    Refused => 7,
});

/// One action of an agent, or several equal refusals.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Entry {
    /// Unix seconds in UTC; of equal refusals, the first.
    pub happened_at: i64,
    pub action: Action,
    pub account: Option<AccountId>,
    /// As the agent asked for it, so there may be no such message.
    pub message: Option<MessageId>,
    /// `None` when the end is not known.
    pub outcome: Option<Outcome>,
    /// How many equal refusals this stands for; 1 otherwise.
    pub count: u32,
}

/// An entry to be written.
#[derive(Debug, Clone, Copy)]
pub struct NewEntry<'a> {
    pub happened_at: i64,
    pub action: Action,
    pub account: Option<&'a AccountId>,
    pub message: Option<MessageId>,
    /// `None` before the action has run.
    pub outcome: Option<Outcome>,
}

/// Writes an entry. A refusal or failure equal to one of the last hour is counted up there instead,
/// and the id is that of the earlier entry.
pub fn add(connection: &mut Connection, entry: &NewEntry<'_>) -> Result<ActionId, DbError> {
    // why: a transaction that starts as a reader fails at once when another one writes, without the
    // wait that the busy timeout gives
    let transaction = Transaction::new(connection, TransactionBehavior::Immediate)?;
    let account = entry.account.map(AccountId::as_str);
    let equal = match entry.outcome {
        Some(outcome) if outcome != Outcome::Done => equal_refusal(
            &transaction,
            (entry.action, account, entry.message, outcome),
            entry.happened_at,
            None,
        )?,
        _ => None,
    };
    let id = match equal {
        Some(id) => {
            count_up(&transaction, id, 1)?;
            id
        }
        None => {
            transaction
                .prepare_cached(
                    "INSERT INTO agent_action
                         (happened_at, action, is_change, account_uuid, message_id, result)
                     VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
                )?
                .execute(params![
                    entry.happened_at,
                    entry.action,
                    entry.action.changes(),
                    account,
                    entry.message,
                    entry.outcome,
                ])?;
            ActionId(transaction.last_insert_rowid())
        }
    };
    transaction.commit()?;
    Ok(id)
}

/// Records how the action of an entry without an outcome ended.
pub fn finish(connection: &mut Connection, id: ActionId, outcome: Outcome) -> Result<(), DbError> {
    let transaction = Transaction::new(connection, TransactionBehavior::Immediate)?;
    let mut equal = None;
    if outcome != Outcome::Done {
        let (happened_at, action, account, message) = transaction
            .prepare_cached(
                "SELECT happened_at, action, account_uuid, message_id
                   FROM agent_action WHERE id = ?1",
            )?
            .query_row([id], |row| {
                Ok((
                    row.get::<_, i64>(0)?,
                    row.get::<_, Action>(1)?,
                    row.get::<_, Option<String>>(2)?,
                    row.get::<_, Option<MessageId>>(3)?,
                ))
            })
            .optional()?
            .ok_or(DbError::RowMissing)?;
        equal = equal_refusal(
            &transaction,
            (action, account.as_deref(), message, outcome),
            happened_at,
            Some(id),
        )?;
    }
    match equal {
        Some(equal) => {
            count_up(&transaction, equal, 1)?;
            transaction
                .prepare_cached("DELETE FROM agent_action WHERE id = ?1")?
                .execute([id])?;
        }
        None => {
            let changed = transaction
                .prepare_cached("UPDATE agent_action SET result = ?2 WHERE id = ?1")?
                .execute(params![id, outcome])?;
            expect_one(changed)?;
        }
    }
    transaction.commit()?;
    Ok(())
}

fn equal_refusal(
    connection: &Connection,
    (action, account, message, outcome): (Action, Option<&str>, Option<MessageId>, Outcome),
    happened_at: i64,
    except: Option<ActionId>,
) -> Result<Option<ActionId>, DbError> {
    // why: `result <> 0` is what lets SQLite use the index of refusals, whatever is bound
    let found = connection
        .prepare_cached(
            "SELECT id FROM agent_action
              WHERE action = ?1 AND account_uuid IS ?2 AND message_id IS ?3 AND request_id IS NULL
                AND result = ?4 AND result <> 0
                AND happened_at > ?5 - ?6 AND happened_at <= ?5 AND id IS NOT ?7
              ORDER BY happened_at DESC
              LIMIT 1",
        )?
        .query_row(
            params![
                action,
                account,
                message,
                outcome,
                happened_at,
                REPEAT_SECONDS,
                except,
            ],
            |row| row.get(0),
        )
        .optional()?;
    Ok(found)
}

fn count_up(connection: &Connection, id: ActionId, by: u32) -> Result<(), DbError> {
    let changed = connection
        .prepare_cached("UPDATE agent_action SET repeat_count = repeat_count + ?2 WHERE id = ?1")?
        .execute(params![id, by])?;
    expect_one(changed)
}

/// Up to `limit` entries from `since` on, newest first.
pub fn list(connection: &Connection, since: i64, limit: u32) -> Result<Vec<Entry>, DbError> {
    let mut statement = connection.prepare_cached(
        "SELECT happened_at, action, account_uuid, message_id, result, repeat_count
           FROM agent_action
          WHERE happened_at >= ?1
          ORDER BY happened_at DESC, id DESC
          LIMIT ?2",
    )?;
    let mut rows = statement.query(params![since, limit])?;
    let mut entries = Vec::new();
    while let Some(row) = rows.next()? {
        let account: Option<String> = row.get(2)?;
        entries.push(Entry {
            happened_at: row.get(0)?,
            action: row.get(1)?,
            account: account
                .map(|uuid| AccountId::parse(&uuid).map_err(|_| DbError::InvalidValue))
                .transpose()?,
            message: row.get(3)?,
            outcome: row.get(4)?,
            count: row.get(5)?,
        });
    }
    Ok(entries)
}

/// Removes a bounded number of the entries that are older than [`KEPT_SECONDS`], of the
/// successful reads beyond [`READS_KEPT`] and of the refusals beyond [`REFUSALS_KEPT`]; returns
/// whether there may be more to remove.
pub fn clean(connection: &Connection, now: i64) -> Result<bool, DbError> {
    let old = connection
        .prepare_cached(
            "DELETE FROM agent_action WHERE id IN (
                 SELECT id FROM agent_action WHERE happened_at < ?1 LIMIT ?2)",
        )?
        .execute(params![now.saturating_sub(KEPT_SECONDS), CLEAN_CHUNK])?;
    // why: written as literals, as the index of successful reads is used only for them
    let reads = connection
        .prepare_cached(
            "DELETE FROM agent_action WHERE id IN (
                 SELECT id FROM agent_action
                  WHERE is_change = 0 AND result = 0
                  ORDER BY happened_at DESC, id DESC
                  LIMIT ?1 OFFSET ?2)",
        )?
        .execute(params![CLEAN_CHUNK, READS_KEPT])?;
    // why: `result <> 0` is written as a literal for the index of refusals to be used. It leaves
    // out entries without a result, as those of changes that may have been made
    let refusals = connection
        .prepare_cached(
            "DELETE FROM agent_action WHERE id IN (
                 SELECT id FROM agent_action
                  WHERE result <> 0
                  ORDER BY happened_at DESC, id DESC
                  LIMIT ?1 OFFSET ?2)",
        )?
        .execute(params![CLEAN_CHUNK, REFUSALS_KEPT])?;
    let chunk = CLEAN_CHUNK as usize;
    Ok(old == chunk || reads == chunk || refusals == chunk)
}
