//! Rows of the `mailbox` table. No function here begins or commits a transaction.

use std::num::{NonZeroU32, NonZeroU64};

use rusqlite::{Connection, Row, params};

use super::DbError;
use super::accounts::AccountRowId;
use super::values::{expect_one, from_integer, row_id, text_enum, to_integer};

row_id!(MailboxId);

pub type Uid = NonZeroU32;
pub type UidValidity = NonZeroU32;

/// One message position on the server.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct MailboxUid {
    pub mailbox: MailboxId,
    pub uidvalidity: UidValidity,
    pub uid: Uid,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MailboxRole {
    All,
    Archive,
    Drafts,
    Flagged,
    Important,
    Inbox,
    Junk,
    Sent,
    Trash,
}

text_enum!(MailboxRole {
    All => "all",
    Archive => "archive",
    Drafts => "drafts",
    Flagged => "flagged",
    Important => "important",
    Inbox => "inbox",
    Junk => "junk",
    Sent => "sent",
    Trash => "trash",
});

/// How far a folder has been synchronized under one `UIDVALIDITY`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MailboxProgress {
    pub uidvalidity: UidValidity,
    /// 0 means that no UID has been seen yet.
    pub highest_uid: u32,
    /// At most `i64::MAX`, as RFC 7162 requires; a larger value is rejected when stored.
    pub modseq: Option<NonZeroU64>,
}

/// What the server's folder list says about a folder.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MailboxListing {
    pub name_raw: String,
    pub name: String,
    pub role: Option<MailboxRole>,
    pub selectable: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Mailbox {
    pub id: MailboxId,
    pub account: AccountRowId,
    pub listing: MailboxListing,
    pub progress: Option<MailboxProgress>,
}

/// Adds the folder, or updates the one with the same raw name and keeps its progress.
pub fn upsert(
    connection: &Connection,
    account: AccountRowId,
    listing: &MailboxListing,
) -> Result<MailboxId, DbError> {
    let id = connection
        .prepare_cached(
            "INSERT INTO mailbox (account_id, name_raw, name, role, selectable)
             VALUES (?1, ?2, ?3, ?4, ?5)
             ON CONFLICT (account_id, name_raw) DO UPDATE
                SET name = excluded.name,
                    role = excluded.role,
                    selectable = excluded.selectable
             RETURNING id",
        )?
        .query_row(
            params![
                account,
                listing.name_raw,
                listing.name,
                listing.role,
                listing.selectable,
            ],
            |row| row.get(0),
        )?;
    Ok(id)
}

pub fn list(connection: &Connection, account: AccountRowId) -> Result<Vec<Mailbox>, DbError> {
    let mut statement = connection.prepare_cached(
        "SELECT id, account_id, name_raw, name, role, selectable, uidvalidity, highest_uid, modseq
           FROM mailbox
          WHERE account_id = ?1
          ORDER BY id",
    )?;
    let mut rows = statement.query([account])?;
    let mut mailboxes = Vec::new();
    while let Some(row) = rows.next()? {
        mailboxes.push(from_row(row)?);
    }
    Ok(mailboxes)
}

pub fn set_progress(
    connection: &Connection,
    mailbox: MailboxId,
    progress: MailboxProgress,
) -> Result<(), DbError> {
    let modseq = progress
        .modseq
        .map(|modseq| to_integer(modseq.get()))
        .transpose()?;
    let changed = connection
        .prepare_cached(
            "UPDATE mailbox SET uidvalidity = ?2, highest_uid = ?3, modseq = ?4 WHERE id = ?1",
        )?
        .execute(params![
            mailbox,
            progress.uidvalidity.get(),
            progress.highest_uid,
            modseq,
        ])?;
    expect_one(changed)
}

/// Does nothing when the folder is no longer under this `UIDVALIDITY`.
pub fn set_modseq(
    connection: &Connection,
    mailbox: MailboxId,
    uidvalidity: UidValidity,
    modseq: NonZeroU64,
) -> Result<(), DbError> {
    connection
        .prepare_cached("UPDATE mailbox SET modseq = ?3 WHERE id = ?1 AND uidvalidity = ?2")?
        .execute(params![
            mailbox,
            uidvalidity.get(),
            to_integer(modseq.get())?,
        ])?;
    Ok(())
}

/// Forgets how far the folder was synchronized, so that it is planned as a new one.
pub fn clear_progress(connection: &Connection, mailbox: MailboxId) -> Result<(), DbError> {
    let changed = connection
        .prepare_cached(
            "UPDATE mailbox SET uidvalidity = NULL, highest_uid = 0, modseq = NULL WHERE id = ?1",
        )?
        .execute([mailbox])?;
    expect_one(changed)
}

/// Removes the folder with its locations and queue items; the messages stay.
pub fn delete(connection: &Connection, mailbox: MailboxId) -> Result<(), DbError> {
    connection
        .prepare_cached("DELETE FROM mailbox WHERE id = ?1")?
        .execute([mailbox])?;
    Ok(())
}

fn from_row(row: &Row<'_>) -> Result<Mailbox, DbError> {
    let uidvalidity: Option<UidValidity> = row.get(6)?;
    let highest_uid: u32 = row.get(7)?;
    let modseq = match row.get::<_, Option<i64>>(8)? {
        None => None,
        Some(value) => Some(NonZeroU64::new(from_integer(value)?).ok_or(DbError::InvalidValue)?),
    };
    let progress = match uidvalidity {
        Some(uidvalidity) => Some(MailboxProgress {
            uidvalidity,
            highest_uid,
            modseq,
        }),
        None if highest_uid == 0 && modseq.is_none() => None,
        None => return Err(DbError::InvalidValue),
    };
    Ok(Mailbox {
        id: row.get(0)?,
        account: row.get(1)?,
        listing: MailboxListing {
            name_raw: row.get(2)?,
            name: row.get(3)?,
            role: row.get(4)?,
            selectable: row.get(5)?,
        },
        progress,
    })
}
