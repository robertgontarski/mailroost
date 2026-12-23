//! Rows of the `account` table. No function here begins or commits a transaction.

use std::fmt;
use std::num::{NonZeroU16, NonZeroU32};

use rusqlite::{Connection, OptionalExtension as _, Row, params};

use super::DbError;
use super::messages::MessageId;
use super::values::{expect_one, int_enum, row_id, text_enum};
use crate::secret_store::AccountId;

row_id!(AccountRowId);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AccountKind {
    Gmail,
    Imap,
}

text_enum!(AccountKind {
    Gmail => "gmail",
    Imap => "imap",
});

/// What agents may do with an account. Each level contains the ones before it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum AgentLevel {
    /// The account and its mail are hidden from agents.
    None,
    Read,
    Draft,
    Send,
}

int_enum!(AgentLevel {
    None => 0,
    Read => 1,
    Draft => 2,
    Send => 3,
});

/// How much of the history the account keeps in sync.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SyncLimit {
    Full,
    Newest(NonZeroU32),
    Since(SinceDate),
}

/// A calendar date from year 0000 to 9999.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub struct SinceDate {
    year: u16,
    month: u8,
    day: u8,
}

impl SinceDate {
    /// Parses `YYYY-MM-DD` and rejects dates the calendar does not have.
    pub fn parse(text: &str) -> Option<Self> {
        let shaped = text.len() == 10
            && text.bytes().enumerate().all(|(index, byte)| match index {
                4 | 7 => byte == b'-',
                _ => byte.is_ascii_digit(),
            });
        if !shaped {
            return None;
        }
        let year: u16 = text[..4].parse().ok()?;
        let month: u8 = text[5..7].parse().ok()?;
        let day: u8 = text[8..].parse().ok()?;

        let leap =
            year.is_multiple_of(4) && (!year.is_multiple_of(100) || year.is_multiple_of(400));
        let days_in_month = match month {
            1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
            4 | 6 | 9 | 11 => 30,
            2 if leap => 29,
            2 => 28,
            _ => return None,
        };
        (1..=days_in_month)
            .contains(&day)
            .then_some(Self { year, month, day })
    }

    /// 00:00 UTC of this date in Unix seconds.
    pub fn unix_start(self) -> i64 {
        // why: counting years from March puts the leap day last, so month lengths follow a formula
        let year = i64::from(self.year) - i64::from(self.month <= 2);
        let month = (i64::from(self.month) + 9) % 12;
        let era = year.div_euclid(400);
        let year_of_era = year.rem_euclid(400);
        let day_of_year = (153 * month + 2) / 5 + i64::from(self.day) - 1;
        let day_of_era = year_of_era * 365 + year_of_era / 4 - year_of_era / 100 + day_of_year;
        // why: 146 097 days make 400 years, and 1970-01-01 is day 719 468 counted this way
        (era * 146_097 + day_of_era - 719_468) * 86_400
    }
}

impl fmt::Display for SinceDate {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{:04}-{:02}-{:02}", self.year, self.month, self.day)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NewAccount {
    pub uuid: AccountId,
    pub kind: AccountKind,
    pub host: String,
    pub port: NonZeroU16,
    pub login: String,
    pub limit: SyncLimit,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Account {
    pub row_id: AccountRowId,
    pub uuid: AccountId,
    pub kind: AccountKind,
    pub host: String,
    pub port: NonZeroU16,
    pub login: String,
    pub limit: SyncLimit,
    /// [`AgentLevel::None`] for a new account.
    pub agent_level: AgentLevel,
    /// Whether agents may organize the mail, whatever the level; off for a new account.
    pub agent_organize: bool,
}

pub fn insert(connection: &Connection, account: &NewAccount) -> Result<AccountRowId, DbError> {
    let (count, since) = limit_columns(account.limit);
    connection
        .prepare_cached(
            "INSERT INTO account
                 (uuid, kind, host, port, login, sync_limit_count, sync_limit_since)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
        )?
        .execute(params![
            account.uuid.as_str(),
            account.kind,
            account.host,
            account.port.get(),
            account.login,
            count,
            since,
        ])?;
    Ok(AccountRowId(connection.last_insert_rowid()))
}

/// All accounts in the order they were added.
pub fn list(connection: &Connection) -> Result<Vec<Account>, DbError> {
    let mut statement = connection.prepare_cached(
        "SELECT id, uuid, kind, host, port, login, sync_limit_count, sync_limit_since,
                agent_level, agent_organize
           FROM account
          ORDER BY id",
    )?;
    let mut rows = statement.query([])?;
    let mut accounts = Vec::new();
    while let Some(row) = rows.next()? {
        accounts.push(from_row(row)?);
    }
    Ok(accounts)
}

/// The account with this server and login; the host is compared without regard to ASCII case.
pub fn find(
    connection: &Connection,
    host: &str,
    port: NonZeroU16,
    login: &str,
) -> Result<Option<Account>, DbError> {
    let mut statement = connection.prepare_cached(
        "SELECT id, uuid, kind, host, port, login, sync_limit_count, sync_limit_since,
                agent_level, agent_organize
           FROM account
          WHERE host = ?1 AND port = ?2 AND login = ?3",
    )?;
    let mut rows = statement.query(params![host, port.get(), login])?;
    rows.next()?.map(from_row).transpose()
}

pub fn set_sync_limit(
    connection: &Connection,
    account: AccountRowId,
    limit: SyncLimit,
) -> Result<(), DbError> {
    let (count, since) = limit_columns(limit);
    let changed = connection
        .prepare_cached(
            "UPDATE account SET sync_limit_count = ?2, sync_limit_since = ?3 WHERE id = ?1",
        )?
        .execute(params![account, count, since])?;
    expect_one(changed)
}

/// `None` leaves that setting as it is. [`DbError::RowMissing`] when there is no such account.
pub fn set_agent_permissions(
    connection: &Connection,
    account: AccountRowId,
    level: Option<AgentLevel>,
    organize: Option<bool>,
) -> Result<(), DbError> {
    let changed = connection
        .prepare_cached(
            "UPDATE account
                SET agent_level = COALESCE(?2, agent_level),
                    agent_organize = COALESCE(?3, agent_organize)
              WHERE id = ?1",
        )?
        .execute(params![account, level, organize])?;
    expect_one(changed)
}

/// The account a message belongs to, or `None` when there is no such message.
pub fn of_message(
    connection: &Connection,
    message: MessageId,
) -> Result<Option<AccountRowId>, DbError> {
    let account = connection
        .prepare_cached("SELECT account_id FROM message WHERE id = ?1")?
        .query_row([message], |row| row.get(0))
        .optional()?;
    Ok(account)
}

fn limit_columns(limit: SyncLimit) -> (Option<u32>, Option<String>) {
    match limit {
        SyncLimit::Full => (None, None),
        SyncLimit::Newest(count) => (Some(count.get()), None),
        SyncLimit::Since(date) => (None, Some(date.to_string())),
    }
}

fn from_row(row: &Row<'_>) -> Result<Account, DbError> {
    let uuid: String = row.get(1)?;
    let count: Option<NonZeroU32> = row.get(6)?;
    let since: Option<String> = row.get(7)?;
    let limit = match (count, since) {
        (None, None) => SyncLimit::Full,
        (Some(count), None) => SyncLimit::Newest(count),
        (None, Some(since)) => {
            SyncLimit::Since(SinceDate::parse(&since).ok_or(DbError::InvalidValue)?)
        }
        (Some(_), Some(_)) => return Err(DbError::InvalidValue),
    };
    Ok(Account {
        row_id: row.get(0)?,
        uuid: AccountId::parse(&uuid).map_err(|_| DbError::InvalidValue)?,
        kind: row.get(2)?,
        host: row.get(3)?,
        port: row.get(4)?,
        login: row.get(5)?,
        limit,
        agent_level: row.get(8)?,
        agent_organize: row.get(9)?,
    })
}
