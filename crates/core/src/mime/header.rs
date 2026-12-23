use std::collections::BTreeMap;

use mail_parser::{AddressList, TextList};

use super::fields::{Fields, headers_of};
use super::{Problems, without_nul};
use crate::db::messages::{Address, AddressRole};

/// Addresses kept per role; above this a list is not a real list of recipients.
const MAX_ADDRESSES: usize = 2000;

/// The header fields [`parse_header`] reads.
pub const HEADER_FIELDS: [&str; 11] = [
    "Subject",
    "From",
    "Sender",
    "Reply-To",
    "To",
    "Cc",
    "Bcc",
    "Message-ID",
    "In-Reply-To",
    "References",
    "Date",
];

/// The message header. A field that cannot be read is empty. It has no `Debug`, so that mail
/// content cannot end up in a log by accident.
#[derive(Clone, Default, PartialEq, Eq)]
pub struct Header {
    pub subject: String,
    /// Groups are flattened into their members.
    pub addresses: BTreeMap<AddressRole, Vec<Address>>,
    /// Identifiers are written as `<id>`, several of them separated by spaces.
    pub message_id: Option<String>,
    pub in_reply_to: Option<String>,
    pub references: Option<String>,
    /// Unix seconds in UTC, from the `Date` field.
    pub sent_date: Option<i64>,
    pub problems: Problems,
}

impl Header {
    /// The indexed sender: everyone in `From`.
    pub fn sender_text(&self) -> String {
        self.joined(&[AddressRole::From])
    }

    /// The indexed recipients: `To`, `Cc` and `Bcc`.
    pub fn recipients_text(&self) -> String {
        self.joined(&[AddressRole::To, AddressRole::Cc, AddressRole::Bcc])
    }

    fn joined(&self, roles: &[AddressRole]) -> String {
        let written: Vec<String> = roles
            .iter()
            .filter_map(|role| self.addresses.get(role))
            .flatten()
            .map(|entry| match &entry.name {
                Some(name) if entry.address.is_empty() => name.clone(),
                Some(name) => format!("{name} <{}>", entry.address),
                None => entry.address.clone(),
            })
            .collect();
        written.join(", ")
    }
}

/// Reads a header block, or the start of a whole message.
pub fn parse_header(block: &[u8]) -> Header {
    let fields = Fields::select(block, &HEADER_FIELDS);
    let mut header = Header::default();
    header.problems.limit = fields.cut;
    let buffer = fields.with_body(b"");
    let Some(message) = headers_of(&buffer) else {
        return header;
    };
    let message = message.root();

    header.subject = without_nul(message.subject().unwrap_or_default().to_owned());
    for (role, list) in [
        (AddressRole::From, message.from()),
        (AddressRole::Sender, message.sender()),
        (AddressRole::ReplyTo, message.reply_to()),
        (AddressRole::To, message.to()),
        (AddressRole::Cc, message.cc()),
        (AddressRole::Bcc, message.bcc()),
    ] {
        let Some(list) = list else {
            continue;
        };
        let (addresses, cut) = addresses(list);
        header.problems.limit |= cut;
        if !addresses.is_empty() {
            header.addresses.insert(role, addresses);
        }
    }
    header.message_id = message.message_id().and_then(|id| identifiers([id]));
    header.in_reply_to = message.in_reply_to().and_then(list_identifiers);
    header.references = message.references().and_then(list_identifiers);
    header.sent_date = message
        .date()
        .filter(|date| date.is_valid())
        .map(|date| date.to_timestamp());
    header.problems.decoding = [
        &header.subject,
        &header.sender_text(),
        &header.recipients_text(),
    ]
    .iter()
    .any(|text| text.contains(char::REPLACEMENT_CHARACTER));
    header
}

fn addresses(list: AddressList<'_>) -> (Vec<Address>, bool) {
    let text = |value: Option<&str>| {
        value
            .filter(|value| !value.is_empty())
            .map(|value| without_nul(value.to_owned()))
    };
    let mut found = list.mailboxes().filter_map(|mailbox| {
        let name = text(mailbox.name());
        let address = text(mailbox.address());
        (name.is_some() || address.is_some()).then(|| Address {
            name,
            address: address.unwrap_or_default(),
        })
    });
    let kept: Vec<Address> = found.by_ref().take(MAX_ADDRESSES).collect();
    let cut = found.next().is_some();
    (kept, cut)
}

fn list_identifiers(list: TextList<'_>) -> Option<String> {
    identifiers(list.iter())
}

fn identifiers<'a>(ids: impl IntoIterator<Item = &'a str>) -> Option<String> {
    let written: Vec<String> = ids
        .into_iter()
        .filter(|id| !id.is_empty())
        .map(|id| format!("<{id}>"))
        .collect();
    (!written.is_empty()).then(|| without_nul(written.join(" ")))
}
