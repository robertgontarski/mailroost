//! Search over the stored mail. It only reads and needs no network.
//!
//! Every word has to be found, in any of subject, sender, recipients and body. Case and accents do
//! not count, and `ł` is the same as `l`. A word of five letters or more loses its final vowel and
//! matches as the start of a word; text between quotes matches as written.

mod query;

use rusqlite::{Connection, params};

use crate::db::DbError;
use crate::db::accounts::AccountRowId;
use crate::db::messages::MessageId;

/// How many messages a search returns at most.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MaxResults(u32);

impl MaxResults {
    pub const LARGEST: u32 = 10_000;

    /// `None` for zero and for more than [`Self::LARGEST`].
    pub fn new(count: u32) -> Option<Self> {
        (1..=Self::LARGEST).contains(&count).then_some(Self(count))
    }

    pub fn get(self) -> u32 {
        self.0
    }
}

impl Default for MaxResults {
    fn default() -> Self {
        Self(50)
    }
}

/// Whose mail a search may look at. It has no default, so every caller has to say it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AccountScope<'a> {
    All,
    /// Only the accounts listed; an empty list finds nothing.
    Only(&'a [AccountRowId]),
}

impl AccountScope<'_> {
    /// The list as a JSON array, bound as one parameter; `None` for all accounts.
    fn json_list(self) -> Option<String> {
        match self {
            Self::All => None,
            Self::Only(accounts) => {
                let ids: Vec<String> = accounts.iter().map(|id| id.0.to_string()).collect();
                Some(format!("[{}]", ids.join(",")))
            }
        }
    }
}

/// What to look for. It has no `Debug`, so that what the user searches for cannot end up in a log
/// by accident.
#[derive(Clone, Copy, Default)]
pub struct SearchRequest<'a> {
    /// As the user typed it; blank to filter by sender only.
    pub text: &'a str,
    /// A whole address from the `From` field, compared without regard to ASCII case.
    pub from: Option<&'a str>,
    pub max: MaxResults,
}

/// One message found. Everything but the ids, the date and `seen` comes from the mail or the
/// account; it has no `Debug`, so that none of it can end up in a log by accident.
#[derive(Clone, PartialEq, Eq)]
pub struct Hit {
    pub id: MessageId,
    /// When the server received the message, in Unix seconds in UTC.
    pub date: Option<i64>,
    /// Everyone in `From`, as `Name <address>` separated by commas.
    pub sender: String,
    pub subject: String,
    pub account: AccountRowId,
    pub account_login: String,
    pub seen: bool,
}

#[derive(Clone, Default, PartialEq, Eq)]
pub struct Results {
    /// Newest first; messages without a date come last.
    pub hits: Vec<Hit>,
    /// More messages matched than [`SearchRequest::max`] let through.
    pub truncated: bool,
}

#[derive(Clone, PartialEq, Eq)]
pub enum SearchOutcome {
    /// Blank text and no sender: nothing was asked for.
    NothingAsked,
    /// The text holds no letter or digit, so there is no word to look for.
    NoWords,
    Found(Results),
}

pub fn search(
    connection: &Connection,
    request: &SearchRequest<'_>,
    scope: AccountScope<'_>,
) -> Result<SearchOutcome, DbError> {
    let from = request.from.map(str::trim);
    let expression = if request.text.trim().is_empty() {
        if from.is_none() {
            return Ok(SearchOutcome::NothingAsked);
        }
        None
    } else {
        let Some(expression) = query::match_expression(&fold(connection, request.text)?) else {
            return Ok(SearchOutcome::NoWords);
        };
        Some(expression)
    };
    let results = found(connection, expression.as_deref(), from, scope, request.max)?;
    Ok(SearchOutcome::Found(results))
}

/// Applies to the query the replacements the index was built with.
fn fold(connection: &Connection, text: &str) -> Result<String, DbError> {
    let folded = connection
        .prepare_cached(
            "SELECT replace(replace(?1, lower_from, lower_to), upper_from, upper_to)
               FROM search_fold",
        )?
        .query_row([text], |row| row.get(0))?;
    Ok(folded)
}

fn found(
    connection: &Connection,
    expression: Option<&str>,
    from: Option<&str>,
    scope: AccountScope<'_>,
    max: MaxResults,
) -> Result<Results, DbError> {
    // why: without words there is no MATCH to run, and an always true test of ?1 keeps the
    // numbering of the parameters
    let words = if expression.is_some() {
        "m.id IN (SELECT rowid FROM message_fts WHERE message_fts MATCH ?1)"
    } else {
        "?1 IS NULL"
    };
    // why: the inner query picks the newest ids first, so that text is read only for those; the
    // accounts are filtered there too, or hidden mail would take room in the limit and show in
    // `truncated`
    let sql = format!(
        "SELECT newest.id, newest.internal_date, t.sender, t.subject, a.id, a.login,
                EXISTS (SELECT 1 FROM message_location AS l
                         WHERE l.message_id = newest.id AND l.seen = 1)
           FROM (SELECT m.id, m.account_id, m.internal_date
                   FROM message AS m
                  WHERE {words}
                    AND (?4 IS NULL OR m.account_id IN (SELECT value FROM json_each(?4)))
                    AND (?2 IS NULL OR EXISTS (
                            SELECT 1 FROM message_address AS f
                             WHERE f.message_id = m.id AND f.role = 'from'
                               AND f.address = ?2 AND f.address <> ''))
                  ORDER BY m.internal_date DESC, m.id DESC
                  LIMIT ?3) AS newest
           JOIN message_text AS t ON t.message_id = newest.id
           JOIN account AS a ON a.id = newest.account_id
          ORDER BY newest.internal_date DESC, newest.id DESC"
    );
    let wanted = max.get() as usize;
    // why: one row more than asked for tells whether the list was cut
    let mut hits = connection
        .prepare_cached(&sql)?
        .query_map(
            params![expression, from, max.get() + 1, scope.json_list()],
            |row| {
                Ok(Hit {
                    id: row.get(0)?,
                    date: row.get(1)?,
                    sender: row.get(2)?,
                    subject: row.get(3)?,
                    account: row.get(4)?,
                    account_login: row.get(5)?,
                    seen: row.get(6)?,
                })
            },
        )?
        .collect::<Result<Vec<_>, _>>()?;
    let truncated = hits.len() > wanted;
    hits.truncate(wanted);
    Ok(Results { hits, truncated })
}
