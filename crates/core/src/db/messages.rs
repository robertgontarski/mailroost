//! Rows of a message and of the tables that hang off it. No function here begins or commits a
//! transaction, so a caller that needs a whole message or a whole list stored at once opens one.

use std::collections::{BTreeMap, BTreeSet};

use rusqlite::{Connection, OptionalExtension as _, params};

use super::accounts::AccountRowId;
use super::mailboxes::{MailboxId, MailboxUid, Uid, UidValidity};
use super::values::{from_integer, row_id, text_enum, to_integer};
use super::{DbError, references};

row_id!(MessageId);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BodyState {
    Complete,
    Partial,
    NotDownloaded,
}

text_enum!(BodyState {
    Complete => "complete",
    Partial => "partial",
    NotDownloaded => "not_downloaded",
});

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum AddressRole {
    From,
    Sender,
    ReplyTo,
    To,
    Cc,
    Bcc,
}

text_enum!(AddressRole {
    From => "from",
    Sender => "sender",
    ReplyTo => "reply_to",
    To => "to",
    Cc => "cc",
    Bcc => "bcc",
});

/// `X-GM-MSGID` and `X-GM-THRID`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct GmailIds {
    pub message: u64,
    pub thread: Option<u64>,
}

/// The text the search index is built from.
#[derive(Clone, Default, PartialEq, Eq)]
pub struct MessageText {
    pub subject: String,
    pub sender: String,
    pub recipients: String,
    pub body: String,
}

#[derive(Clone, PartialEq, Eq)]
pub struct Address {
    pub name: Option<String>,
    pub address: String,
}

#[derive(Clone, PartialEq, Eq)]
pub struct Attachment {
    pub part_number: String,
    pub name: Option<String>,
    pub mime_type: String,
    pub size: Option<u64>,
}

/// A whole message. It has no `Debug`, so that mail content cannot end up in a log by accident.
#[derive(Clone, PartialEq, Eq)]
pub struct Message {
    pub account: AccountRowId,
    pub gmail: Option<GmailIds>,
    pub message_id: Option<String>,
    pub in_reply_to: Option<String>,
    pub references: Option<String>,
    /// Unix seconds in UTC, as is `sent_date`.
    pub internal_date: Option<i64>,
    pub sent_date: Option<i64>,
    pub size: u64,
    pub body_state: BodyState,
    pub text: MessageText,
    pub html: Option<String>,
    /// Addresses of each role in header order. An empty list is not stored.
    pub addresses: BTreeMap<AddressRole, Vec<Address>>,
    pub labels: BTreeSet<String>,
    /// In the order of their part numbers.
    pub attachments: Vec<Attachment>,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Flags {
    pub seen: bool,
    pub answered: bool,
    pub flagged: bool,
    pub draft: bool,
    pub deleted: bool,
}

/// Stores the message, with the identifiers that tie it to its thread, without a location;
/// `add_location` gives it one.
pub fn insert(connection: &Connection, message: &Message) -> Result<MessageId, DbError> {
    let size = to_integer(message.size)?;
    connection
        .prepare_cached(
            "INSERT INTO message
                 (account_id, gm_msgid, gm_thrid, message_id, in_reply_to, references_header,
                  internal_date, sent_date, size, body_state)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)",
        )?
        .execute(params![
            message.account,
            message.gmail.map(|ids| ids.message.to_be_bytes()),
            message
                .gmail
                .and_then(|ids| ids.thread)
                .map(u64::to_be_bytes),
            message.message_id,
            message.in_reply_to,
            message.references,
            message.internal_date,
            message.sent_date,
            size,
            message.body_state,
        ])?;
    let id = MessageId(connection.last_insert_rowid());

    insert_references(connection, id, message)?;

    let text = &message.text;
    connection
        .prepare_cached(
            "INSERT INTO message_text (message_id, subject, sender, recipients, body)
             VALUES (?1, ?2, ?3, ?4, ?5)",
        )?
        .execute(params![
            id,
            text.subject,
            text.sender,
            text.recipients,
            text.body
        ])?;

    if let Some(html) = &message.html {
        connection
            .prepare_cached("INSERT INTO message_html (message_id, html) VALUES (?1, ?2)")?
            .execute(params![id, html])?;
    }

    let mut statement = connection.prepare_cached(
        "INSERT INTO message_address (message_id, role, position, name, address)
         VALUES (?1, ?2, ?3, ?4, ?5)",
    )?;
    for (role, addresses) in &message.addresses {
        for (position, address) in (0_i64..).zip(addresses) {
            statement.execute(params![id, role, position, address.name, address.address])?;
        }
    }

    insert_labels(connection, id, &message.labels)?;

    let mut statement = connection.prepare_cached(
        "INSERT INTO attachment (message_id, part_number, name, mime_type, size)
         VALUES (?1, ?2, ?3, ?4, ?5)",
    )?;
    for attachment in &message.attachments {
        statement.execute(params![
            id,
            attachment.part_number,
            attachment.name,
            attachment.mime_type,
            attachment.size.map(to_integer).transpose()?,
        ])?;
    }
    Ok(id)
}

pub fn read(connection: &Connection, id: MessageId) -> Result<Option<Message>, DbError> {
    let mut statement = connection.prepare_cached(
        "SELECT m.account_id, m.gm_msgid, m.gm_thrid, m.message_id, m.in_reply_to,
                m.references_header, m.internal_date, m.sent_date, m.size, m.body_state,
                t.subject, t.sender, t.recipients, t.body, h.html
           FROM message AS m
           LEFT JOIN message_text AS t ON t.message_id = m.id
           LEFT JOIN message_html AS h ON h.message_id = m.id
          WHERE m.id = ?1",
    )?;
    let mut rows = statement.query([id])?;
    let Some(row) = rows.next()? else {
        return Ok(None);
    };

    let gm_message: Option<[u8; 8]> = row.get(1)?;
    let gm_thread: Option<[u8; 8]> = row.get(2)?;
    let gmail = match (gm_message, gm_thread) {
        (Some(message), thread) => Some(GmailIds {
            message: u64::from_be_bytes(message),
            thread: thread.map(u64::from_be_bytes),
        }),
        (None, None) => None,
        (None, Some(_)) => return Err(DbError::InvalidValue),
    };
    // why: a missing `message_text` row reads as NULL here and fails the conversion to `String`
    Ok(Some(Message {
        account: row.get(0)?,
        gmail,
        message_id: row.get(3)?,
        in_reply_to: row.get(4)?,
        references: row.get(5)?,
        internal_date: row.get(6)?,
        sent_date: row.get(7)?,
        size: from_integer(row.get(8)?)?,
        body_state: row.get(9)?,
        text: MessageText {
            subject: row.get(10)?,
            sender: row.get(11)?,
            recipients: row.get(12)?,
            body: row.get(13)?,
        },
        html: row.get(14)?,
        addresses: addresses(connection, id)?,
        labels: labels(connection, id)?,
        attachments: attachments(connection, id)?,
    }))
}

pub fn find_by_gmail_id(
    connection: &Connection,
    account: AccountRowId,
    gmail_message_id: u64,
) -> Result<Option<MessageId>, DbError> {
    let id = connection
        .prepare_cached("SELECT id FROM message WHERE account_id = ?1 AND gm_msgid = ?2")?
        .query_row(params![account, gmail_message_id.to_be_bytes()], |row| {
            row.get(0)
        })
        .optional()?;
    Ok(id)
}

pub fn replace_labels(
    connection: &Connection,
    id: MessageId,
    labels: &BTreeSet<String>,
) -> Result<(), DbError> {
    connection
        .prepare_cached("DELETE FROM message_label WHERE message_id = ?1")?
        .execute([id])?;
    insert_labels(connection, id, labels)
}

pub fn add_location(
    connection: &Connection,
    position: MailboxUid,
    id: MessageId,
    flags: Flags,
) -> Result<(), DbError> {
    connection
        .prepare_cached(
            "INSERT INTO message_location
                 (mailbox_id, uidvalidity, uid, message_id, seen, answered, flagged, draft, deleted)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
        )?
        .execute(params![
            position.mailbox,
            position.uidvalidity.get(),
            position.uid.get(),
            id,
            flags.seen,
            flags.answered,
            flags.flagged,
            flags.draft,
            flags.deleted,
        ])?;
    Ok(())
}

/// The newest message of the account whose `Message-ID` header is exactly `<id>`.
pub fn find_by_message_id(
    connection: &Connection,
    account: AccountRowId,
    message_id: &str,
) -> Result<Option<MessageId>, DbError> {
    let bare = message_id.trim_start_matches('<').trim_end_matches('>');
    // why: the references are the only index over identifiers
    let id = connection
        .prepare_cached(
            "SELECT m.id
               FROM message_reference AS r
               JOIN message AS m ON m.id = r.message_id
              WHERE r.account_id = ?1 AND r.identifier = ?2 AND m.message_id = ?3
              ORDER BY m.id DESC
              LIMIT 1",
        )?
        .query_row(params![account, bare, message_id], |row| row.get(0))
        .optional()?;
    Ok(id)
}

/// Every position the message is stored at, with its flags there.
pub fn positions_of(
    connection: &Connection,
    id: MessageId,
) -> Result<Vec<(MailboxUid, Flags)>, DbError> {
    let positions = connection
        .prepare_cached(
            "SELECT mailbox_id, uidvalidity, uid, seen, answered, flagged, draft, deleted
               FROM message_location
              WHERE message_id = ?1",
        )?
        .query_map([id], |row| {
            let position = MailboxUid {
                mailbox: row.get(0)?,
                uidvalidity: row.get(1)?,
                uid: row.get(2)?,
            };
            let flags = Flags {
                seen: row.get(3)?,
                answered: row.get(4)?,
                flagged: row.get(5)?,
                draft: row.get(6)?,
                deleted: row.get(7)?,
            };
            Ok((position, flags))
        })?
        .collect::<Result<_, _>>()?;
    Ok(positions)
}

/// The message stored at this position, if any.
pub fn find_by_location(
    connection: &Connection,
    position: MailboxUid,
) -> Result<Option<MessageId>, DbError> {
    let id = connection
        .prepare_cached(
            "SELECT message_id FROM message_location
              WHERE mailbox_id = ?1 AND uidvalidity = ?2 AND uid = ?3",
        )?
        .query_row(
            params![
                position.mailbox,
                position.uidvalidity.get(),
                position.uid.get()
            ],
            |row| row.get(0),
        )
        .optional()?;
    Ok(id)
}

/// Returns `false` when nothing is stored at this position.
pub fn set_flags(
    connection: &Connection,
    position: MailboxUid,
    flags: Flags,
) -> Result<bool, DbError> {
    let changed = connection
        .prepare_cached(
            "UPDATE message_location
                SET seen = ?4, answered = ?5, flagged = ?6, draft = ?7, deleted = ?8
              WHERE mailbox_id = ?1 AND uidvalidity = ?2 AND uid = ?3",
        )?
        .execute(params![
            position.mailbox,
            position.uidvalidity.get(),
            position.uid.get(),
            flags.seen,
            flags.answered,
            flags.flagged,
            flags.draft,
            flags.deleted,
        ])?;
    Ok(changed == 1)
}

/// The `internal_date` of the message stored at each position of the folder.
pub fn location_dates(
    connection: &Connection,
    mailbox: MailboxId,
    uidvalidity: UidValidity,
) -> Result<BTreeMap<Uid, Option<i64>>, DbError> {
    let dates = connection
        .prepare_cached(
            "SELECT l.uid, m.internal_date
               FROM message_location AS l
               JOIN message AS m ON m.id = l.message_id
              WHERE l.mailbox_id = ?1 AND l.uidvalidity = ?2",
        )?
        .query_map(params![mailbox, uidvalidity.get()], |row| {
            Ok((row.get(0)?, row.get(1)?))
        })?
        .collect::<Result<_, _>>()?;
    Ok(dates)
}

/// Every position of the folder, under any `UIDVALIDITY`, with the message stored there.
pub fn locations(
    connection: &Connection,
    mailbox: MailboxId,
) -> Result<Vec<(MailboxUid, MessageId, Flags)>, DbError> {
    let locations = connection
        .prepare_cached(
            "SELECT uidvalidity, uid, message_id, seen, answered, flagged, draft, deleted
               FROM message_location
              WHERE mailbox_id = ?1",
        )?
        .query_map([mailbox], |row| {
            let position = MailboxUid {
                mailbox,
                uidvalidity: row.get(0)?,
                uid: row.get(1)?,
            };
            let flags = Flags {
                seen: row.get(3)?,
                answered: row.get(4)?,
                flagged: row.get(5)?,
                draft: row.get(6)?,
                deleted: row.get(7)?,
            };
            Ok((position, row.get(2)?, flags))
        })?
        .collect::<Result<_, _>>()?;
    Ok(locations)
}

/// In how many positions the message is stored.
pub fn location_count(connection: &Connection, id: MessageId) -> Result<u64, DbError> {
    let count = connection
        .prepare_cached("SELECT count(*) FROM message_location WHERE message_id = ?1")?
        .query_row([id], |row| row.get(0))?;
    from_integer(count)
}

/// Positions that hold nothing are skipped; the messages stay.
pub fn remove_locations(connection: &Connection, positions: &[MailboxUid]) -> Result<(), DbError> {
    let mut statement = connection.prepare_cached(
        "DELETE FROM message_location WHERE mailbox_id = ?1 AND uidvalidity = ?2 AND uid = ?3",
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

/// Whether the folder holds a position under another `UIDVALIDITY` than this one.
pub fn has_other_uidvalidity(
    connection: &Connection,
    mailbox: MailboxId,
    uidvalidity: UidValidity,
) -> Result<bool, DbError> {
    let found = connection
        .prepare_cached(
            "SELECT EXISTS (SELECT 1 FROM message_location
                             WHERE mailbox_id = ?1 AND uidvalidity <> ?2)",
        )?
        .query_row(params![mailbox, uidvalidity.get()], |row| row.get(0))?;
    Ok(found)
}

/// The `internal_date` of the messages stored in the folder, under any `UIDVALIDITY`.
pub fn folder_dates(
    connection: &Connection,
    mailbox: MailboxId,
) -> Result<BTreeSet<Option<i64>>, DbError> {
    let dates = connection
        .prepare_cached(
            "SELECT m.internal_date
               FROM message_location AS l
               JOIN message AS m ON m.id = l.message_id
              WHERE l.mailbox_id = ?1",
        )?
        .query_map([mailbox], |row| row.get(0))?
        .collect::<Result<_, _>>()?;
    Ok(dates)
}

pub fn without_location(
    connection: &Connection,
    account: AccountRowId,
) -> Result<Vec<MessageId>, DbError> {
    let ids = connection
        .prepare_cached(
            "SELECT m.id FROM message AS m
              WHERE m.account_id = ?1
                AND NOT EXISTS (SELECT 1 FROM message_location AS l WHERE l.message_id = m.id)",
        )?
        .query_map([account], |row| row.get(0))?
        .collect::<Result<_, _>>()?;
    Ok(ids)
}

/// Removes the messages with everything that hangs off them, the search index included.
pub fn delete(connection: &Connection, ids: &[MessageId]) -> Result<(), DbError> {
    let mut statement = connection.prepare_cached("DELETE FROM message WHERE id = ?1")?;
    for id in ids {
        statement.execute([id])?;
    }
    Ok(())
}

fn insert_references(
    connection: &Connection,
    id: MessageId,
    message: &Message,
) -> Result<(), DbError> {
    let mut statement = connection.prepare_cached(
        "INSERT INTO message_reference (message_id, account_id, identifier) VALUES (?1, ?2, ?3)",
    )?;
    for identifier in references::identifiers(
        message.message_id.as_deref(),
        message.in_reply_to.as_deref(),
        message.references.as_deref(),
    ) {
        statement.execute(params![id, message.account, identifier])?;
    }
    Ok(())
}

fn insert_labels(
    connection: &Connection,
    id: MessageId,
    labels: &BTreeSet<String>,
) -> Result<(), DbError> {
    let mut statement = connection.prepare_cached(
        "INSERT INTO message_label (message_id, label) VALUES (?1, ?2)
         ON CONFLICT (message_id, label) DO NOTHING",
    )?;
    for label in labels {
        statement.execute(params![id, label])?;
    }
    Ok(())
}

fn addresses(
    connection: &Connection,
    id: MessageId,
) -> Result<BTreeMap<AddressRole, Vec<Address>>, DbError> {
    let mut statement = connection.prepare_cached(
        "SELECT role, name, address FROM message_address
          WHERE message_id = ?1
          ORDER BY role, position",
    )?;
    let mut rows = statement.query([id])?;
    let mut addresses: BTreeMap<AddressRole, Vec<Address>> = BTreeMap::new();
    while let Some(row) = rows.next()? {
        addresses.entry(row.get(0)?).or_default().push(Address {
            name: row.get(1)?,
            address: row.get(2)?,
        });
    }
    Ok(addresses)
}

pub fn labels(connection: &Connection, id: MessageId) -> Result<BTreeSet<String>, DbError> {
    let labels = connection
        .prepare_cached("SELECT label FROM message_label WHERE message_id = ?1")?
        .query_map([id], |row| row.get(0))?
        .collect::<Result<_, _>>()?;
    Ok(labels)
}

fn attachments(connection: &Connection, id: MessageId) -> Result<Vec<Attachment>, DbError> {
    let mut statement = connection.prepare_cached(
        "SELECT part_number, name, mime_type, size FROM attachment WHERE message_id = ?1",
    )?;
    let mut rows = statement.query([id])?;
    let mut attachments = Vec::new();
    while let Some(row) = rows.next()? {
        attachments.push(Attachment {
            part_number: row.get(0)?,
            name: row.get(1)?,
            mime_type: row.get(2)?,
            size: row
                .get::<_, Option<i64>>(3)?
                .map(from_integer)
                .transpose()?,
        });
    }
    // why: as text, part 10 would sort before part 2
    attachments.sort_by_cached_key(|attachment| {
        attachment
            .part_number
            .split('.')
            .map(|segment| segment.parse::<u32>().ok())
            .collect::<Vec<_>>()
    });
    Ok(attachments)
}
