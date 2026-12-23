//! What each tool does: it asks the daemon and writes the answer.

use std::hash::{DefaultHasher, Hasher as _};
use std::path::Path;

use mailroost_daemon::client::{Client, ClientError};
use mailroost_daemon::protocol::{
    AccountChoice, AccountInfo, DEFAULT_RESULTS, FailureKind, FoundMessage, MAX_RESULTS, Request,
    Response, Role, SCHEMA, SearchResults, ShownMessage,
};
use rmcp::model::{CallToolResult, JsonObject};
use serde::Serialize;

use crate::arguments::Arguments;
use crate::draft;
use crate::page::{self, Entry, Pages, Position};
use crate::result;
use crate::tools::Tool;

/// The most characters of the sender and of the subject of a message that was found.
const FOUND_FIELD: usize = 500;

const NO_ACCOUNT: &str = "No account is open to agents. The user can open one in a terminal: \
     `mailroost account list` shows the numbers and `mailroost account agent-access <NUMBER> on` \
     opens an account.";

const BAD_CURSOR: &str = "`cursor` is not one this tool returned for these arguments; leave it out \
     to start from the beginning";

pub(crate) async fn answer(socket: &Path, tool: Tool, arguments: JsonObject) -> CallToolResult {
    let answer = match Arguments::new(tool, arguments) {
        Ok(arguments) => match tool {
            Tool::ListAccounts => list_accounts(socket).await,
            Tool::SearchMessages => search_messages(socket, &arguments).await,
            Tool::ReadMessage => read_message(socket, &arguments).await,
            Tool::ReadThread => read_thread(socket, &arguments).await,
            Tool::CreateDraft => draft::create(socket, &arguments).await,
            Tool::UpdateDraft => draft::update(socket, &arguments).await,
        },
        Err(sentence) => Err(match tool {
            Tool::CreateDraft | Tool::UpdateDraft => draft::not_asked(&sentence),
            _ => sentence,
        }),
    };
    result::tool_result(answer)
}

/// One connection for each call, so that neither the daemon's limit for a silent connection nor its
/// restart between two calls can end the server.
pub(crate) async fn connect(socket: &Path) -> Result<Client, String> {
    Client::connect(socket, Role::Agent).await.map_err(sentence)
}

async fn ask(client: &mut Client, request: Request) -> Result<Response, String> {
    client.call(&request).await.map_err(sentence)
}

fn sentence(error: ClientError) -> String {
    match error {
        ClientError::Wire(_) => format!("{error}; call the tool again"),
        error => error.to_string(),
    }
}

fn thread_changed() -> String {
    "the thread changed while it was read; call read_thread again without `cursor`".to_owned()
}

/// Why a message of a thread that was just listed could not be read.
fn thread_read_sentence(error: ClientError) -> String {
    match error {
        // why: it was in the thread a moment ago
        ClientError::Failed(failure) if failure.kind == FailureKind::NotFound => thread_changed(),
        error => sentence(error),
    }
}

pub(crate) fn unexpected() -> String {
    "the daemon gave an unexpected answer".to_owned()
}

#[derive(Serialize)]
struct Accounts {
    schema: u32,
    accounts: Vec<AccountInfo>,
    #[serde(skip_serializing_if = "Option::is_none")]
    hint: Option<&'static str>,
}

async fn list_accounts(socket: &Path) -> Result<String, String> {
    let mut client = connect(socket).await?;
    let Response::Accounts(accounts) = ask(&mut client, Request::AccountList).await? else {
        return Err(unexpected());
    };
    let answer = Accounts {
        schema: SCHEMA,
        hint: accounts.is_empty().then_some(NO_ACCOUNT),
        accounts,
    };
    result::fitting(&answer)?.ok_or_else(result::too_large)
}

#[derive(Serialize)]
struct Found<'a> {
    schema: u32,
    truncated: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    next_cursor: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    note: Option<String>,
    results: &'a [FoundEntry],
}

#[derive(Serialize)]
struct FoundEntry {
    /// The fields of `untrusted_content` of which only the start is given.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    cut: Vec<&'static str>,
    #[serde(flatten)]
    message: FoundMessage,
}

impl From<FoundMessage> for FoundEntry {
    fn from(mut message: FoundMessage) -> Self {
        let content = &mut message.untrusted_content;
        let cut = [
            ("sender", &mut content.sender),
            ("subject", &mut content.subject),
        ]
        .into_iter()
        .filter_map(|(name, value)| {
            let (end, _) = value.char_indices().nth(FOUND_FIELD)?;
            value.truncate(end);
            Some(name)
        })
        .collect();
        Self { cut, message }
    }
}

async fn search_messages(socket: &Path, arguments: &Arguments) -> Result<String, String> {
    let account = arguments
        .string("account")?
        .filter(|account| !account.trim().is_empty());
    let text = arguments.string("text")?.unwrap_or_default();
    let from = arguments
        .string("from")?
        .filter(|from| !from.trim().is_empty());
    let max = arguments.count("max", MAX_RESULTS)?;
    let cursor = arguments.string("cursor")?;
    if text.trim().is_empty() && from.is_none() {
        return Err("give `text` with words to find, or `from` with a sender's address".to_owned());
    }
    // why: a cursor of one choice of accounts must not go on with the results of another
    let scope = account.map(hash_of);
    let after = cursor
        .map(|cursor| after_cursor(cursor, scope).ok_or_else(|| BAD_CURSOR.to_owned()))
        .transpose()?;

    let mut client = connect(socket).await?;
    let request = Request::Search {
        account: account.map(|account| AccountChoice::Address(account.to_owned())),
        text: text.to_owned(),
        from: from.map(str::to_owned),
        max: Some(max.unwrap_or(DEFAULT_RESULTS)),
    };
    let Response::Found(SearchResults {
        truncated, results, ..
    }) = ask(&mut client, request).await?
    else {
        return Err(unexpected());
    };
    let start = match after {
        None => 0,
        // why: a number of results to skip would move with every new message
        Some(id) => {
            1 + results.iter().position(|hit| hit.id == id).ok_or_else(|| {
                "the results changed since the part before; search again without `cursor`"
                    .to_owned()
            })?
        }
    };
    let entries: Vec<FoundEntry> = results.into_iter().skip(start).map(Into::into).collect();
    found(truncated, &entries, scope)
}

/// The number of the last message of the part before; `None` for a cursor that was made for another
/// `account`.
fn after_cursor(cursor: &str, scope: Option<u64>) -> Option<i64> {
    let (id, bound) = match cursor.split_once('.') {
        None => (cursor, None),
        Some((id, bound)) => (id, Some(u64::from_str_radix(bound, 16).ok()?)),
    };
    if bound != scope {
        return None;
    }
    id.parse().ok()
}

/// As many of the entries as fit.
fn found(truncated: bool, entries: &[FoundEntry], scope: Option<u64>) -> Result<String, String> {
    let page = |count: usize| {
        let shown = &entries[..count];
        let more = count < entries.len();
        let mut notes = Vec::new();
        if more {
            notes.push(
                "Not all results fit: call search_messages with the same arguments and `cursor` \
                 set to `next_cursor` for the rest.",
            );
        }
        if truncated {
            notes.push("More messages match than `max`; raise it or narrow the search.");
        }
        if shown.iter().any(|entry| !entry.cut.is_empty()) {
            notes.push("read_message gives the whole of the fields named in `cut`.");
        }
        result::fitting(&Found {
            schema: SCHEMA,
            truncated,
            next_cursor: shown.last().filter(|_| more).map(|last| match scope {
                None => last.message.id.to_string(),
                Some(scope) => format!("{}.{scope:016x}", last.message.id),
            }),
            note: (!notes.is_empty()).then(|| notes.join(" ")),
            results: shown,
        })
    };
    if let Some(text) = page(entries.len())? {
        return Ok(text);
    }
    let (mut fitting, mut low, mut high) = (None, 1, entries.len());
    while low < high {
        let middle = low.midpoint(high);
        match page(middle)? {
            Some(text) => {
                fitting = Some(text);
                low = middle + 1;
            }
            None => high = middle,
        }
    }
    fitting.ok_or_else(result::too_large)
}

fn hash_of(value: impl std::hash::Hash) -> u64 {
    let mut hasher = DefaultHasher::new();
    value.hash(&mut hasher);
    hasher.finish()
}

/// Tells a message apart from itself after a change, and from any other one.
fn version(message: &ShownMessage) -> Result<u64, String> {
    let content = serde_json::to_vec(&message.untrusted_content)
        .map_err(|_| "cannot write the result".to_owned())?;
    Ok(hash_of((message.id, content)))
}

/// Fails when the message is not the one that the unit of a cursor was counted in.
fn check(message: &ShownMessage, unit: usize, expected: u64, again: &str) -> Result<(), String> {
    if unit == 0 {
        return Ok(());
    }
    if version(message)? != expected {
        return Err(format!(
            "the message changed since the part before; call {again} without `cursor` to read it \
             from the start"
        ));
    }
    if unit >= page::units(&message.untrusted_content) {
        return Err(BAD_CURSOR.to_owned());
    }
    Ok(())
}

fn message(response: Response) -> Result<ShownMessage, String> {
    match response {
        Response::Message(message) => Ok(*message),
        _ => Err(unexpected()),
    }
}

#[derive(Serialize)]
struct MessagePage {
    schema: u32,
    account: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    next_cursor: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    note: Option<&'static str>,
    #[serde(flatten)]
    message: Entry,
}

async fn read_message(socket: &Path, arguments: &Arguments) -> Result<String, String> {
    let id = arguments.id()?;
    let (unit, expected) = match arguments.string("cursor")? {
        None => (0, 0),
        Some(cursor) => cursor
            .split_once('.')
            .and_then(|(unit, version)| {
                Some((unit.parse().ok()?, u64::from_str_radix(version, 16).ok()?))
            })
            .ok_or_else(|| BAD_CURSOR.to_owned())?,
    };

    let mut client = connect(socket).await?;
    let message = message(ask(&mut client, Request::Read { id }).await?)?;
    check(&message, unit, expected, "read_message")?;
    let account = message.account.clone();
    let version = version(&message)?;
    let mut pages = Pages::new(Position { message: 0, unit }, 1, false);
    pages.add(message);
    pages.fit(|entries, next| {
        let Some(entry) = entries.into_iter().next() else {
            return Err(unexpected());
        };
        result::fitting(&MessagePage {
            schema: SCHEMA,
            account: account.clone(),
            next_cursor: next.map(|(next, _)| format!("{}.{version:016x}", next.unit)),
            note: next.map(|_| {
                "This is a part of the message: call read_message with the same `id` and `cursor` \
                 set to `next_cursor` for the rest. Join the parts field by field."
            }),
            message: entry,
        })
    })
}

#[derive(Serialize)]
struct ThreadPage<'a> {
    schema: u32,
    account: &'a str,
    message_count: usize,
    /// The thread holds more messages than `message_count`, which cannot be read here.
    truncated: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    next_cursor: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    note: Option<String>,
    messages: Vec<Entry>,
}

/// Where a part of a thread starts: a message by its number, a unit of it, what that message held,
/// and which messages came before it.
struct ThreadCursor {
    id: i64,
    unit: usize,
    version: u64,
    before: u64,
}

impl ThreadCursor {
    fn parse(cursor: &str) -> Option<Self> {
        let mut fields = cursor.split('.');
        let parsed = Self {
            id: fields.next()?.parse().ok()?,
            unit: fields.next()?.parse().ok()?,
            version: u64::from_str_radix(fields.next()?, 16).ok()?,
            before: u64::from_str_radix(fields.next()?, 16).ok()?,
        };
        fields.next().is_none().then_some(parsed)
    }
}

async fn read_thread(socket: &Path, arguments: &Arguments) -> Result<String, String> {
    let id = arguments.id()?;
    let cursor = arguments
        .string("cursor")?
        .map(|cursor| ThreadCursor::parse(cursor).ok_or_else(|| BAD_CURSOR.to_owned()))
        .transpose()?;
    let mut client = connect(socket).await?;
    let Response::Thread(thread) = ask(&mut client, Request::Thread { id }).await? else {
        return Err(unexpected());
    };
    let ids = thread.messages;
    let mut start = Position {
        message: 0,
        unit: 0,
    };
    let mut moved = false;
    if let Some(cursor) = &cursor {
        start = Position {
            message: ids
                .iter()
                .position(|&found| found == cursor.id)
                .ok_or_else(thread_changed)?,
            unit: cursor.unit,
        };
        moved = hash_of(&ids[..start.message]) != cursor.before;
    }

    let mut pages = Pages::new(start, ids.len(), true);
    while let Some(index) = pages.wanted() {
        let response = client
            .call(&Request::Read { id: ids[index] })
            .await
            .map_err(thread_read_sentence)?;
        let message = message(response)?;
        if let Some(cursor) = &cursor
            && index == start.message
        {
            check(&message, cursor.unit, cursor.version, "read_thread")?;
        }
        pages.add(message);
    }

    pages.fit(|messages, next| {
        let next_cursor = match next {
            None => None,
            Some((next, message)) => {
                // why: a message that the next part starts at its beginning needs no check
                let version = match message {
                    Some(message) if next.unit > 0 => version(message)?,
                    _ => 0,
                };
                Some(format!(
                    "{}.{}.{version:016x}.{:016x}",
                    ids[next.message],
                    next.unit,
                    hash_of(&ids[..next.message])
                ))
            }
        };
        let mut notes = Vec::new();
        if next_cursor.is_some() {
            notes.push(
                "This is a part of the thread: call read_thread with the same `id` and `cursor` set \
                 to `next_cursor` for the rest.",
            );
        }
        if thread.truncated {
            notes.push("The thread is longer than can be read here; some messages are left out.");
        }
        if moved {
            notes.push(
                "Messages were added or removed before this part; read the thread again without \
                 `cursor` to see them.",
            );
        }
        result::fitting(&ThreadPage {
            schema: SCHEMA,
            account: &thread.account,
            message_count: ids.len(),
            truncated: thread.truncated,
            next_cursor,
            note: (!notes.is_empty()).then(|| notes.join(" ")),
            messages,
        })
    })
}

#[cfg(test)]
mod tests {
    use mailroost_daemon::protocol::Failure;

    use super::*;

    #[test]
    fn only_a_missing_message_means_that_the_thread_changed() {
        let failed = |kind| ClientError::Failed(Failure::new(kind, "the daemon's words"));

        assert_eq!(
            thread_read_sentence(failed(FailureKind::NotFound)),
            thread_changed()
        );
        for kind in [FailureKind::Database, FailureKind::Other] {
            assert_eq!(thread_read_sentence(failed(kind)), "the daemon's words");
        }
    }
}
