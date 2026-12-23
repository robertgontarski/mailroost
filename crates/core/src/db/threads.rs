//! The messages of one thread. A thread is not stored: it is worked out when it is read, so it never
//! has to be merged or repaired after a removal.

use rusqlite::{Connection, OptionalExtension as _, params};

use super::DbError;
use super::accounts::AccountRowId;
use super::messages::MessageId;
use super::references::MAX_IDENTIFIERS;

/// Messages returned for one thread.
pub const MAX_MESSAGES: usize = 500;

// why: one more than returned tells whether the thread was cut
const FETCHED: i64 = MAX_MESSAGES as i64 + 1;

// why: the walk visits messages and identifiers, and this many of both always hold `FETCHED`
// messages, so the recursion ends by itself without ever cutting a thread early
const MAX_VISITED: i64 = FETCHED * (MAX_IDENTIFIERS as i64 + 1);

/// It has no `Debug`, so that mail content cannot end up in a log by accident.
#[derive(Clone, PartialEq, Eq)]
pub struct ThreadMessage {
    pub id: MessageId,
    /// Unix seconds in UTC, as is `sent_date`.
    pub internal_date: Option<i64>,
    pub sent_date: Option<i64>,
    pub sender: String,
    pub subject: String,
}

/// It has no `Debug`, as its messages have none.
#[derive(Clone, PartialEq, Eq)]
pub struct Thread {
    pub account: AccountRowId,
    /// Oldest first by `internal_date`, then by id; a message without that date comes first.
    pub messages: Vec<ThreadMessage>,
    /// Whether the thread holds more than `MAX_MESSAGES` messages.
    pub truncated: bool,
}

/// The thread of a message, which is always among the returned ones; `None` when there is no such
/// message. All messages belong to the account of this one.
///
/// Gmail messages are tied by `X-GM-THRID`, and a cut thread keeps the newest. Other messages are
/// tied by any identifier they share, directly or through further messages, and a cut thread keeps
/// those reached in the fewest steps.
pub fn read(connection: &Connection, id: MessageId) -> Result<Option<Thread>, DbError> {
    let found: Option<(AccountRowId, Option<[u8; 8]>)> = connection
        .prepare_cached("SELECT account_id, gm_thrid FROM message WHERE id = ?1")?
        .query_row([id], |row| Ok((row.get(0)?, row.get(1)?)))
        .optional()?;
    let Some((account, gmail_thread)) = found else {
        return Ok(None);
    };

    let mut ids = match gmail_thread {
        Some(thread) => by_gmail_thread(connection, account, thread, id)?,
        None => by_references(connection, account, id)?,
    };
    let truncated = ids.len() > MAX_MESSAGES;
    ids.truncate(MAX_MESSAGES);

    let messages = rows(connection, &ids)?;
    // why: a removal by another connection can fall between these statements
    if !messages.iter().any(|message| message.id == id) {
        return Ok(None);
    }
    Ok(Some(Thread {
        account,
        messages,
        truncated,
    }))
}

/// The requested message first, then the newest.
fn by_gmail_thread(
    connection: &Connection,
    account: AccountRowId,
    thread: [u8; 8],
    id: MessageId,
) -> Result<Vec<MessageId>, DbError> {
    let ids = connection
        .prepare_cached(
            "SELECT id FROM message
              WHERE account_id = ?1 AND gm_thrid = ?2
              ORDER BY id = ?3 DESC, internal_date DESC, id DESC
              LIMIT ?4",
        )?
        .query_map(params![account, thread, id, FETCHED], |row| row.get(0))?
        .collect::<Result<_, _>>()?;
    Ok(ids)
}

/// Breadth first from the requested message, which comes first.
fn by_references(
    connection: &Connection,
    account: AccountRowId,
    id: MessageId,
) -> Result<Vec<MessageId>, DbError> {
    // why: a row is either a message or an identifier, and `UNION` takes each only once, so a cycle
    // ends and an identifier shared by many messages is followed once, not once per message.
    // Following it takes no more than `FETCHED` of its messages, which already proves a cut.
    // `CROSS JOIN` keeps the planner from reading all of them first.
    let ids = connection
        .prepare_cached(
            "WITH RECURSIVE walk (message, identifier) AS (
                 VALUES (?1, NULL)
                  UNION
                 SELECT r.message_id, NULL
                   FROM walk AS w
                  CROSS JOIN message_reference AS r
                     ON r.message_id IN (SELECT s.message_id FROM message_reference AS s
                                          WHERE s.account_id = ?2 AND s.identifier = w.identifier
                                          ORDER BY s.message_id DESC
                                          LIMIT ?3)
                    AND r.identifier = w.identifier
                  UNION
                 SELECT NULL, r.identifier
                   FROM walk AS w
                  CROSS JOIN message_reference AS r ON r.message_id = w.message
                  LIMIT ?4
             )
             SELECT message FROM walk WHERE message IS NOT NULL LIMIT ?3",
        )?
        .query_map(params![id, account, FETCHED, MAX_VISITED], |row| row.get(0))?
        .collect::<Result<_, _>>()?;
    Ok(ids)
}

fn rows(connection: &Connection, ids: &[MessageId]) -> Result<Vec<ThreadMessage>, DbError> {
    let list = ids
        .iter()
        .map(|id| id.0.to_string())
        .collect::<Vec<_>>()
        .join(",");
    let messages = connection
        .prepare_cached(
            "SELECT m.id, m.internal_date, m.sent_date, t.sender, t.subject
               FROM json_each(?1) AS wanted
              CROSS JOIN message AS m ON m.id = wanted.value
               JOIN message_text AS t ON t.message_id = m.id
              ORDER BY m.internal_date, m.id",
        )?
        .query_map([format!("[{list}]")], |row| {
            Ok(ThreadMessage {
                id: row.get(0)?,
                internal_date: row.get(1)?,
                sent_date: row.get(2)?,
                sender: row.get(3)?,
                subject: row.get(4)?,
            })
        })?
        .collect::<Result<_, _>>()?;
    Ok(messages)
}
