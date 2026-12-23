//! Found and read messages, in the shape of the JSON output. Everything that comes from a mail is
//! under `untrusted_content`; the order of the fields is the order in the output.

use mailroost_core::db::messages::{Address, AddressRole, Message, MessageId};
use mailroost_core::search::{Hit, MaxResults, Results};
use serde::{Deserialize, Serialize};

use super::json_date;

/// The number agents check before they read the rest.
pub const SCHEMA: u32 = 1;

/// Bytes, and words as the search index splits them, that `text` and `from` of a search by an agent
/// may each hold.
pub const MAX_AGENT_SEARCH_BYTES: usize = 1024;
pub const MAX_AGENT_SEARCH_WORDS: u64 = 32;

/// The most results a search can be asked for.
pub const MAX_RESULTS: u32 = MaxResults::LARGEST;
/// The results of a search that names no number.
pub const DEFAULT_RESULTS: u32 = 50;

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SearchResults {
    pub schema: u32,
    /// More messages matched than were asked for.
    pub truncated: bool,
    /// Newest first.
    pub results: Vec<FoundMessage>,
}

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FoundMessage {
    pub id: i64,
    pub date: Option<String>,
    /// The login of the account.
    pub account: String,
    pub seen: bool,
    pub untrusted_content: FoundContent,
}

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FoundContent {
    pub sender: String,
    pub subject: String,
}

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ShownMessage {
    pub schema: u32,
    pub id: i64,
    /// The login of the account.
    pub account: String,
    pub received: Option<String>,
    pub size: u64,
    pub state: BodyState,
    pub untrusted_content: MessageContent,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BodyState {
    Complete,
    Partial,
    NotDownloaded,
}

/// The messages of one thread, by number; [`super::Request::Read`] reads each of them.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ThreadIds {
    /// The login of the account.
    pub account: String,
    /// The thread holds more messages than are listed.
    pub truncated: bool,
    /// Oldest first.
    pub messages: Vec<i64>,
}

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MessageContent {
    pub subject: String,
    pub date: Option<String>,
    pub from: Vec<Person>,
    pub sender: Vec<Person>,
    pub reply_to: Vec<Person>,
    pub to: Vec<Person>,
    pub cc: Vec<Person>,
    pub bcc: Vec<Person>,
    pub message_id: Option<String>,
    pub in_reply_to: Option<String>,
    pub references: Option<String>,
    pub labels: Vec<String>,
    pub attachments: Vec<File>,
    pub body: String,
}

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Person {
    pub name: Option<String>,
    pub address: String,
}

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct File {
    pub part: String,
    pub name: Option<String>,
    #[serde(rename = "type")]
    pub mime_type: String,
    pub size: Option<u64>,
}

impl From<Results> for SearchResults {
    fn from(results: Results) -> Self {
        Self {
            schema: SCHEMA,
            truncated: results.truncated,
            results: results.hits.into_iter().map(FoundMessage::from).collect(),
        }
    }
}

impl From<Hit> for FoundMessage {
    fn from(hit: Hit) -> Self {
        Self {
            id: hit.id.0,
            date: json_date(hit.date),
            account: hit.account_login,
            seen: hit.seen,
            untrusted_content: FoundContent {
                sender: hit.sender,
                subject: hit.subject,
            },
        }
    }
}

impl ShownMessage {
    /// `login` is that of the account the message belongs to.
    pub fn new(id: MessageId, login: String, mut message: Message) -> Self {
        let mut people = |role: AddressRole| {
            message
                .addresses
                .remove(&role)
                .unwrap_or_default()
                .into_iter()
                .map(Person::from)
                .collect()
        };
        let (from, sender, reply_to) = (
            people(AddressRole::From),
            people(AddressRole::Sender),
            people(AddressRole::ReplyTo),
        );
        let (to, cc, bcc) = (
            people(AddressRole::To),
            people(AddressRole::Cc),
            people(AddressRole::Bcc),
        );
        Self {
            schema: SCHEMA,
            id: id.0,
            account: login,
            received: json_date(message.internal_date),
            size: message.size,
            state: match message.body_state {
                mailroost_core::db::messages::BodyState::Complete => BodyState::Complete,
                mailroost_core::db::messages::BodyState::Partial => BodyState::Partial,
                mailroost_core::db::messages::BodyState::NotDownloaded => BodyState::NotDownloaded,
            },
            untrusted_content: MessageContent {
                subject: message.text.subject,
                date: json_date(message.sent_date),
                from,
                sender,
                reply_to,
                to,
                cc,
                bcc,
                message_id: message.message_id,
                in_reply_to: message.in_reply_to,
                references: message.references,
                labels: message.labels.into_iter().collect(),
                attachments: message
                    .attachments
                    .into_iter()
                    .map(|attachment| File {
                        part: attachment.part_number,
                        name: attachment.name,
                        mime_type: attachment.mime_type,
                        size: attachment.size,
                    })
                    .collect(),
                body: message.text.body,
            },
        }
    }
}

impl From<Address> for Person {
    fn from(address: Address) -> Self {
        Self {
            name: address.name,
            address: address.address,
        }
    }
}
