//! Builds the bytes of a plain text draft, and reads a draft back so that it can be built again
//! with some fields changed. Addresses, names, subjects and identifiers come from other people's
//! mail: everything that goes into a header is checked first, because `mail-builder` writes
//! identifiers as they are and lets one address become two.

use std::fmt;

use mail_builder::MessageBuilder;
use mail_builder::headers::address::Address as BuilderAddress;
use mail_builder::headers::message_id::MessageId;
use mail_parser::{MessageParser, MessagePart, PartKind};

use super::{Header, charset, html, parse_header};
use crate::db::messages::{Address, AddressRole, Message};
use crate::db::references;
use crate::random;
use crate::text::fakes_output;

/// Bytes of the text of a draft, with every line end counted as one.
pub const MAX_TEXT_BYTES: usize = 1024 * 1024;

/// Addresses in `To`, `Cc` and `Bcc` together.
pub const MAX_RECIPIENTS: usize = 100;

pub const MAX_SUBJECT_BYTES: usize = 4096;

// why: a hundred recipients with names this long still fit in the header field that is read back
const MAX_NAME_BYTES: usize = 200;

/// The longest address a mail server accepts.
const MAX_ADDRESS_BYTES: usize = 254;

/// What fits on a header line of 998 bytes after the longest field name.
const MAX_IDENTIFIER_BYTES: usize = 980;

// why: the first names the thread and the newest tie the reply to it; a longer list only grows
const MAX_REPLY_REFERENCES: usize = 20;

const MAX_REBUILT_REFERENCES: usize = 100;

const MAX_DRAFT_BYTES: usize = 8 * 1024 * 1024;

// why: a request for a receipt can be kept here, among what a program notes for itself
const PROGRAM_NOTES: &str = "X-Mozilla-Draft-Info";

/// Fields a person sets in a mail program, each with the values that say the same as no field.
// why: some programs write those on every mail, and nothing is lost with them
const SET_BY_A_PERSON: [(&str, &[&str]); 11] = [
    ("Importance", &["normal"]),
    ("Priority", &["normal"]),
    ("X-Priority", &["3", "3 (normal)", "normal"]),
    ("X-MSMail-Priority", &["normal"]),
    ("Sensitivity", &["normal"]),
    ("Disposition-Notification-To", &[]),
    ("Return-Receipt-To", &[]),
    ("X-Confirm-Reading-To", &[]),
    ("Expires", &[]),
    ("Expiry-Date", &[]),
    ("Reply-By", &[]),
];

// why: `.invalid` can never be a real domain, and says nothing about the computer or the program
const NO_SENDER_DOMAIN: &str = "draft.invalid";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Field {
    From,
    ReplyTo,
    To,
    Cc,
    Bcc,
    Subject,
    Text,
    Thread,
}

/// It names the field and never holds its value.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ComposeError {
    /// The field holds something that cannot be written into a mail and read back unchanged.
    Invalid(Field),
    TooLong(Field),
    TooManyRecipients,
    /// The system gave no random bytes for the `Message-ID`.
    NoRandomness,
}

impl fmt::Display for Field {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::From => "From",
            Self::ReplyTo => "Reply-To",
            Self::To => "To",
            Self::Cc => "Cc",
            Self::Bcc => "Bcc",
            Self::Subject => "subject",
            Self::Text => "text",
            Self::Thread => "thread headers",
        })
    }
}

impl fmt::Display for ComposeError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Invalid(field) => write!(f, "the {field} of the draft is not valid"),
            Self::TooLong(field) => write!(f, "the {field} of the draft is too long"),
            Self::TooManyRecipients => {
                write!(f, "a draft takes at most {MAX_RECIPIENTS} recipients")
            }
            Self::NoRandomness => f.write_str("the system gave no random bytes"),
        }
    }
}

impl std::error::Error for ComposeError {}

/// The fields of a draft as given, not yet checked. It has no `Debug`, because it is mail content.
#[derive(Clone, Default, PartialEq, Eq)]
pub struct DraftFields {
    /// `None` leaves the field out, for the mail program to fill in.
    pub from: Option<Address>,
    /// Only kept from an existing draft.
    pub reply_to: Vec<Address>,
    pub to: Vec<Address>,
    pub cc: Vec<Address>,
    pub bcc: Vec<Address>,
    pub subject: String,
    pub text: String,
}

/// `In-Reply-To` and `References`. Only checked identifiers can be in it: it comes from
/// [`reply`] or [`read_draft`], and the default is a message that answers nothing.
#[derive(Clone, Default, PartialEq, Eq)]
pub struct ThreadHeaders {
    /// Without angle brackets, as are `references`.
    in_reply_to: Vec<String>,
    references: Vec<String>,
}

/// A draft whose every header value was checked. It has no `Debug`, because it is mail content.
#[derive(Clone, PartialEq, Eq)]
pub struct Draft {
    fields: DraftFields,
    thread: ThreadHeaders,
}

/// It has no `Debug`, because it is mail content.
#[derive(Clone, PartialEq, Eq)]
pub struct Composed {
    /// `<id>`, new for every composed message.
    pub message_id: String,
    /// The whole message with CRLF line ends.
    pub content: Vec<u8>,
}

impl Draft {
    /// Spaces around names and the subject are dropped, and every line end of the text becomes
    /// CRLF.
    pub fn new(fields: DraftFields, thread: ThreadHeaders) -> Result<Self, ComposeError> {
        let recipients = fields.to.len() + fields.cc.len() + fields.bcc.len();
        if recipients > MAX_RECIPIENTS || fields.reply_to.len() > MAX_RECIPIENTS {
            return Err(ComposeError::TooManyRecipients);
        }
        let list = |entries: &[Address], field| -> Result<Vec<Address>, ComposeError> {
            entries.iter().map(|entry| mailbox(entry, field)).collect()
        };
        let from = fields
            .from
            .as_ref()
            .map(|entry| mailbox(entry, Field::From))
            .transpose()?;

        if fields.subject.chars().any(fakes_output) {
            return Err(ComposeError::Invalid(Field::Subject));
        }
        let subject = fields.subject.trim();
        if subject.len() > MAX_SUBJECT_BYTES {
            return Err(ComposeError::TooLong(Field::Subject));
        }

        Ok(Self {
            fields: DraftFields {
                from,
                reply_to: list(&fields.reply_to, Field::ReplyTo)?,
                to: list(&fields.to, Field::To)?,
                cc: list(&fields.cc, Field::Cc)?,
                bcc: list(&fields.bcc, Field::Bcc)?,
                subject: subject.to_owned(),
                text: body_text(&fields.text)?,
            },
            thread,
        })
    }
}

/// The bytes of the draft. The result is read back with our own parser, and a field that would not
/// come back as it went in is an error.
pub fn compose(draft: &Draft) -> Result<Composed, ComposeError> {
    let fields = &draft.fields;
    let thread = &draft.thread;
    let message_id = new_message_id(fields.from.as_ref())?;

    let mut builder = MessageBuilder::new()
        .message_id(message_id.clone())
        .subject(fields.subject.as_str())
        .text_body(fields.text.as_str());
    if let Some(from) = &fields.from {
        builder = builder.from(written(from));
    }
    if !fields.reply_to.is_empty() {
        builder = builder.reply_to(written_list(&fields.reply_to));
    }
    if !fields.to.is_empty() {
        builder = builder.to(written_list(&fields.to));
    }
    if !fields.cc.is_empty() {
        builder = builder.cc(written_list(&fields.cc));
    }
    if !fields.bcc.is_empty() {
        builder = builder.bcc(written_list(&fields.bcc));
    }
    if !thread.in_reply_to.is_empty() {
        let ids = thread.in_reply_to.iter().map(String::as_str);
        builder = builder.in_reply_to(MessageId::new_list(ids));
    }
    if !thread.references.is_empty() {
        let ids = thread.references.iter().map(String::as_str);
        builder = builder.references(MessageId::new_list(ids));
    }
    let content = builder
        .write_to_vec()
        .map_err(|_| ComposeError::Invalid(Field::Text))?;

    let composed = Composed {
        message_id: format!("<{message_id}>"),
        content,
    };
    verify(&composed, draft)?;
    Ok(composed)
}

/// The sender of the drafts of an account: its login, when that is an address.
pub fn login_sender(login: &str) -> Option<Address> {
    is_address(login).then(|| Address {
        name: None,
        address: login.to_owned(),
    })
}

/// What an answer to a message starts with. It has no `Debug`, because it is mail content.
#[derive(Clone, PartialEq, Eq)]
pub struct Reply {
    pub to: Vec<Address>,
    pub subject: String,
    pub thread: ThreadHeaders,
}

/// The recipient, subject and thread headers of an answer. What cannot be written is left out, so
/// that a damaged mail can still be answered.
pub fn reply(answered: &Message) -> Reply {
    // why: a `Reply-To` that has only unusable addresses leaves the recipient empty, and does not
    // send the answer to someone the sender asked not to be answered at
    let asked = [AddressRole::ReplyTo, AddressRole::From]
        .iter()
        .filter_map(|role| answered.addresses.get(role))
        .find(|list| list.iter().any(|entry| !entry.address.is_empty()));
    let to = asked
        .into_iter()
        .flatten()
        .filter_map(salvaged)
        .take(MAX_RECIPIENTS)
        .collect();

    let answered_id = writable(answered.message_id.as_deref()).next();
    let mut chain: Vec<&str> = writable(answered.references.as_deref()).collect();
    if chain.is_empty() {
        let parents: Vec<&str> = writable(answered.in_reply_to.as_deref()).collect();
        if let [parent] = parents.as_slice() {
            chain.push(parent);
        }
    }
    chain.retain(|&id| Some(id) != answered_id);
    chain.extend(answered_id);
    let mut references: Vec<String> = Vec::new();
    for id in chain {
        if !references.iter().any(|kept| kept == id) {
            references.push(id.to_owned());
        }
    }
    if references.len() > MAX_REPLY_REFERENCES {
        references.drain(1..=references.len() - MAX_REPLY_REFERENCES);
    }

    Reply {
        to,
        subject: reply_subject(&answered.text.subject),
        thread: ThreadHeaders {
            in_reply_to: answered_id.map(str::to_owned).into_iter().collect(),
            references,
        },
    }
}

/// An existing draft, taken apart. Its fields are not checked yet: [`Draft::new`] does that, after
/// the changes are made. It has no `Debug`, because it is mail content.
#[derive(Clone, PartialEq, Eq)]
pub struct ExistingDraft {
    pub fields: DraftFields,
    pub thread: ThreadHeaders,
}

/// Why building a draft again would lose something of it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NotRebuildable {
    Attachment,
    InlinePart,
    Structure,
    /// A header field that cannot be kept as it is.
    Headers,
    /// A part or a field that cannot be read in full.
    Damaged,
    TooLarge,
}

impl fmt::Display for NotRebuildable {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Attachment => "the draft has an attachment",
            Self::InlinePart => "the draft has a picture or another part inside its text",
            Self::Structure => "the draft has a structure that cannot be kept",
            Self::Headers => "the draft has header fields that cannot be kept",
            Self::Damaged => "the draft cannot be read in full",
            Self::TooLarge => "the draft is too large",
        })
    }
}

impl std::error::Error for NotRebuildable {}

/// Takes apart a draft of plain text, of HTML, or of both as versions of one text. Of the last the
/// plain version is kept; HTML alone is turned into plain text. Formatting is lost either way.
/// Header fields that only mail programs use for themselves are not kept. A field a person sets,
/// such as the importance or a request for a receipt, makes the draft [`NotRebuildable`].
pub fn read_draft(content: &[u8]) -> Result<ExistingDraft, NotRebuildable> {
    if content.len() > MAX_DRAFT_BYTES {
        return Err(NotRebuildable::TooLarge);
    }
    let message = MessageParser::new()
        .max_encoded_nesting(0)
        .parse(content)
        .ok_or(NotRebuildable::Damaged)?;
    let message = message.root();
    let root = message.root_part();

    let text = draft_text(root)?;
    if text.len() > 2 * MAX_TEXT_BYTES {
        return Err(NotRebuildable::TooLarge);
    }

    let single = [
        "From",
        "Sender",
        "Reply-To",
        "To",
        "Cc",
        "Bcc",
        "Subject",
        "Message-ID",
        "In-Reply-To",
        "References",
        "Content-Type",
        "Content-Transfer-Encoding",
    ];
    for name in single {
        let count = root
            .headers()
            .iter()
            .filter(|header| header.name().as_str().eq_ignore_ascii_case(name))
            .count();
        if count > 1 || (count == 1 && name == "Sender") {
            return Err(NotRebuildable::Headers);
        }
    }
    let lost = root.headers().iter().any(|header| {
        let name = header.name();
        if name.as_str().eq_ignore_ascii_case(PROGRAM_NOTES) {
            return asks_for_receipt(header.raw_value());
        }
        SET_BY_A_PERSON.iter().any(|(field, unset)| {
            name.as_str().eq_ignore_ascii_case(field) && {
                let value = header.raw_value().trim_ascii();
                !unset
                    .iter()
                    .any(|unset| value.eq_ignore_ascii_case(unset.as_bytes()))
            }
        })
    });
    if lost {
        return Err(NotRebuildable::Headers);
    }
    let lists = [
        message.from(),
        message.reply_to(),
        message.to(),
        message.cc(),
        message.bcc(),
    ];
    if lists.iter().flatten().any(|list| list.has_groups()) {
        return Err(NotRebuildable::Headers);
    }

    let Header {
        subject,
        mut addresses,
        in_reply_to,
        references,
        problems,
        ..
    } = parse_header(content);
    if problems.limit || problems.decoding {
        return Err(NotRebuildable::Damaged);
    }
    let mut from = addresses.remove(&AddressRole::From).unwrap_or_default();
    if from.len() > 1 {
        return Err(NotRebuildable::Headers);
    }
    let mut take = |role| addresses.remove(&role).unwrap_or_default();

    Ok(ExistingDraft {
        fields: DraftFields {
            from: from.pop(),
            reply_to: take(AddressRole::ReplyTo),
            to: take(AddressRole::To),
            cc: take(AddressRole::Cc),
            bcc: take(AddressRole::Bcc),
            subject,
            text,
        },
        thread: ThreadHeaders {
            in_reply_to: all_identifiers(in_reply_to.as_deref())?,
            references: all_identifiers(references.as_deref())?,
        },
    })
}

/// Whether `receipt` or `DSN` among the `;` separated notes is anything but `0`.
fn asks_for_receipt(notes: &[u8]) -> bool {
    notes.split(|&byte| byte == b';').any(|note| {
        let mut parts = note.splitn(2, |&byte| byte == b'=');
        let name = parts.next().unwrap_or_default().trim_ascii();
        (name.eq_ignore_ascii_case(b"receipt") || name.eq_ignore_ascii_case(b"DSN"))
            && parts.next().is_some_and(|value| value.trim_ascii() != b"0")
    })
}

fn draft_text(root: MessagePart<'_>) -> Result<String, NotRebuildable> {
    match mime_type(&root).as_str() {
        "text/plain" => leaf_text(&root),
        "text/html" => Ok(html::to_text(&leaf_text(&root)?)),
        "multipart/alternative" if matches!(root.kind(), PartKind::Multipart) => {
            let mut plain = None;
            let mut markup = None;
            for child in root.children() {
                let slot = match mime_type(&child).as_str() {
                    "text/plain" => &mut plain,
                    "text/html" => &mut markup,
                    _ => return Err(unwanted(&child)),
                };
                if slot.replace(leaf_text(&child)?).is_some() {
                    return Err(NotRebuildable::Structure);
                }
            }
            match (plain, markup) {
                (Some(plain), _) => Ok(plain),
                _ => Err(NotRebuildable::Structure),
            }
        }
        // why: its boundary never appears, so what it holds is not known
        kind if kind.starts_with("multipart/") && !matches!(root.kind(), PartKind::Multipart) => {
            Err(NotRebuildable::Damaged)
        }
        _ => Err(unwanted(&root)),
    }
}

/// What is wrong with a part that is not one of the expected texts.
fn unwanted(part: &MessagePart<'_>) -> NotRebuildable {
    let mut waiting = vec![*part];
    let mut inline = false;
    while let Some(part) = waiting.pop() {
        if matches!(part.kind(), PartKind::Multipart) {
            inline |= mime_type(&part) == "multipart/related";
            waiting.extend(part.children());
        } else if part
            .content_disposition()
            .is_some_and(|found| found.ctype().eq_ignore_ascii_case("attachment"))
        {
            return NotRebuildable::Attachment;
        } else if !matches!(mime_type(&part).as_str(), "text/plain" | "text/html") {
            if part.content_id().is_none() && !inline {
                return NotRebuildable::Attachment;
            }
            inline = true;
        }
    }
    if inline {
        NotRebuildable::InlinePart
    } else {
        NotRebuildable::Structure
    }
}

fn mime_type(part: &MessagePart<'_>) -> String {
    part.content_type().map_or_else(
        || "text/plain".to_owned(),
        |found| {
            format!("{}/{}", found.ctype(), found.subtype().unwrap_or_default())
                .to_ascii_lowercase()
        },
    )
}

fn leaf_text(part: &MessagePart<'_>) -> Result<String, NotRebuildable> {
    let attached = part
        .content_disposition()
        .is_some_and(|found| !found.ctype().eq_ignore_ascii_case("inline"));
    if attached || part.attachment_name().is_some() {
        return Err(NotRebuildable::Attachment);
    }
    if part.has_problems() {
        return Err(NotRebuildable::Damaged);
    }
    let (bytes, problems) = part.decoded_checked();
    let label = part
        .content_type()
        .and_then(|content_type| content_type.attribute("charset"));
    let (text, wrong) = charset::decode(&bytes, label);
    if wrong || !problems.is_empty() || text.contains('\0') {
        return Err(NotRebuildable::Damaged);
    }
    Ok(text)
}

/// Identifiers of a header value that are safe to write into a header.
fn writable(value: Option<&str>) -> impl Iterator<Item = &str> {
    references::split(value).filter(|id| {
        id.len() <= MAX_IDENTIFIER_BYTES
            && id.bytes().all(|byte| byte.is_ascii_graphic())
            && !id.contains("=?")
    })
}

/// Every identifier of a header of an existing draft, or an error when one would be lost.
fn all_identifiers(value: Option<&str>) -> Result<Vec<String>, NotRebuildable> {
    let written = value
        .unwrap_or_default()
        .split(|c: char| matches!(c, '<' | '>') || c.is_whitespace())
        .filter(|word| !word.is_empty())
        .count();
    let kept: Vec<String> = writable(value).map(str::to_owned).collect();
    if kept.len() != written || written > MAX_REBUILT_REFERENCES {
        return Err(NotRebuildable::Headers);
    }
    Ok(kept)
}

// why: a space or one of these marks would let one address become two, a comment or a header
fn is_address(address: &str) -> bool {
    let plain = |c: char| !fakes_output(c) && !c.is_whitespace() && !"<>,;:\"()[]\\".contains(c);
    address.len() <= MAX_ADDRESS_BYTES
        && !address.contains("=?")
        && address.chars().all(plain)
        && matches!(
            address.split_once('@'),
            Some((local, domain)) if !local.is_empty() && !domain.is_empty() && !domain.contains('@')
        )
}

fn mailbox(entry: &Address, field: Field) -> Result<Address, ComposeError> {
    if !is_address(&entry.address) {
        return Err(ComposeError::Invalid(field));
    }
    let name = entry.name.as_deref().unwrap_or_default();
    if name.chars().any(fakes_output) {
        return Err(ComposeError::Invalid(field));
    }
    let name = name.trim();
    if name.len() > MAX_NAME_BYTES {
        return Err(ComposeError::TooLong(field));
    }
    Ok(Address {
        name: (!name.is_empty()).then(|| name.to_owned()),
        address: entry.address.clone(),
    })
}

/// A recipient taken from someone else's mail: a bad name is dropped, a bad address drops it all.
fn salvaged(entry: &Address) -> Option<Address> {
    let kept = mailbox(entry, Field::To)
        .ok()
        .filter(|kept| kept.name.as_deref().is_none_or(|name| !name.contains("=?")));
    kept.or_else(|| login_sender(&entry.address))
}

fn reply_subject(answered: &str) -> String {
    let clean: String = answered
        .chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .filter(|&c| !fakes_output(c))
        .collect();
    // why: written as it is, `=?` would be decoded again by whoever reads the draft
    let clean = clean.replace("=?", "= ?");
    let clean = clean.trim();
    let marked = ["re:", "odp:"].iter().any(|prefix| {
        clean
            .get(..prefix.len())
            .is_some_and(|start| start.eq_ignore_ascii_case(prefix))
    });
    let subject = if marked {
        clean.to_owned()
    } else {
        format!("Re: {clean}")
    };
    subject[..subject.floor_char_boundary(MAX_SUBJECT_BYTES)]
        .trim_end()
        .to_owned()
}

fn body_text(text: &str) -> Result<String, ComposeError> {
    // why: every line end is at most two bytes, so a longer text is too long however it is counted
    if text.len() > 2 * MAX_TEXT_BYTES {
        return Err(ComposeError::TooLong(Field::Text));
    }
    if text.contains('\0') {
        return Err(ComposeError::Invalid(Field::Text));
    }
    // why: a leading byte order mark would be taken for one when the draft is read
    let text = text.trim_start_matches('\u{FEFF}');
    let lines = text.replace("\r\n", "\n").replace('\r', "\n");
    if lines.len() > MAX_TEXT_BYTES {
        return Err(ComposeError::TooLong(Field::Text));
    }
    Ok(lines.replace('\n', "\r\n"))
}

// why: 128 random bits make it unique without a clock, a host name or a process number. The domain
// is that of `From`, which the message shows anyway
fn new_message_id(from: Option<&Address>) -> Result<String, ComposeError> {
    let mut bytes = [0; 16];
    random::fill(&mut bytes).map_err(|_| ComposeError::NoRandomness)?;
    let domain = from
        .and_then(|from| from.address.split_once('@'))
        .map(|(_, domain)| domain)
        .filter(|domain| {
            domain
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'-'))
        })
        .unwrap_or(NO_SENDER_DOMAIN);
    Ok(format!("{:032x}@{domain}", u128::from_be_bytes(bytes)))
}

fn written(entry: &Address) -> BuilderAddress<'_> {
    BuilderAddress::new_address(entry.name.as_deref(), entry.address.as_str())
}

fn written_list(entries: &[Address]) -> BuilderAddress<'_> {
    BuilderAddress::new_list(entries.iter().map(written).collect())
}

fn verify(composed: &Composed, draft: &Draft) -> Result<(), ComposeError> {
    let Draft { fields, thread } = draft;
    let header = parse_header(&composed.content);
    if header.subject != fields.subject {
        return Err(ComposeError::Invalid(Field::Subject));
    }
    let roles = [
        (AddressRole::From, Field::From, fields.from.as_slice()),
        (AddressRole::ReplyTo, Field::ReplyTo, &fields.reply_to),
        (AddressRole::To, Field::To, &fields.to),
        (AddressRole::Cc, Field::Cc, &fields.cc),
        (AddressRole::Bcc, Field::Bcc, &fields.bcc),
    ];
    for (role, field, expected) in roles {
        if header.addresses.get(&role).map_or(&[][..], Vec::as_slice) != expected {
            return Err(ComposeError::Invalid(field));
        }
    }
    let read = |value: &Option<String>| -> Vec<String> {
        writable(value.as_deref()).map(str::to_owned).collect()
    };
    if header.message_id.as_ref() != Some(&composed.message_id)
        || read(&header.in_reply_to) != thread.in_reply_to
        || read(&header.references) != thread.references
    {
        return Err(ComposeError::Invalid(Field::Thread));
    }
    let same_text = MessageParser::new()
        .max_encoded_nesting(0)
        .parse(&composed.content)
        .is_some_and(|message| *message.root().root_part().decoded() == *fields.text.as_bytes());
    if !same_text {
        return Err(ComposeError::Invalid(Field::Text));
    }
    Ok(())
}

#[cfg(test)]
mod tests;
