//! The server's answers as types of this crate, so nothing outside `imap/` depends on `imap-proto`.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::num::{NonZeroU32, NonZeroU64};

use async_imap::imap_proto::rfc4315::UidSetMember;
use async_imap::imap_proto::{
    AttributeValue, BodyContentCommon, BodyContentSinglePart, BodyStructure, Capability,
    ContentEncoding, MailboxDatum, MessageSection, NameAttribute, Response, ResponseCode,
    SectionPath,
};

use super::date;
use super::names;
use super::request::{FetchRequest, MailboxName, PartNumber, Section, Uid, UidSet};

const MAX_MIME_DEPTH: usize = 32;
const MAX_MIME_PARTS: usize = 1000;

/// What the server said it can do, in upper case.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Capabilities(BTreeSet<String>);

impl Capabilities {
    pub fn has(&self, name: &str) -> bool {
        self.0.contains(&name.to_ascii_uppercase())
    }

    pub fn iter(&self) -> impl Iterator<Item = &str> {
        self.0.iter().map(String::as_str)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MailboxAttribute {
    NoInferiors,
    NoSelect,
    NonExistent,
    Marked,
    Unmarked,
    All,
    Archive,
    Drafts,
    Flagged,
    Important,
    Junk,
    Sent,
    Trash,
    Other(String),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ListedMailbox {
    pub name: MailboxName,
    pub delimiter: Option<String>,
    pub attributes: Vec<MailboxAttribute>,
}

impl ListedMailbox {
    pub fn selectable(&self) -> bool {
        !self.attributes.iter().any(|attribute| {
            matches!(
                attribute,
                MailboxAttribute::NoSelect | MailboxAttribute::NonExistent
            )
        })
    }
}

/// The answer to `EXAMINE`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ExaminedMailbox {
    pub uid_validity: NonZeroU32,
    pub uid_next: Option<NonZeroU32>,
    pub exists: u32,
    /// `None` when the folder keeps no modification sequences.
    pub highest_modseq: Option<NonZeroU64>,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct MessageFlags {
    pub seen: bool,
    pub answered: bool,
    pub flagged: bool,
    pub draft: bool,
    pub deleted: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TransferEncoding {
    SevenBit,
    EightBit,
    Binary,
    Base64,
    QuotedPrintable,
    Other(String),
}

/// One node of `BODYSTRUCTURE`. An attached message is a part without children.
#[derive(Clone, PartialEq, Eq)]
pub struct BodyPart {
    /// `None` only for a multipart that is the whole message.
    pub number: Option<PartNumber>,
    /// Lower case, such as `text/plain`.
    pub mime_type: String,
    pub charset: Option<String>,
    /// `None` for a multipart.
    pub encoding: Option<TransferEncoding>,
    /// Bytes in the transfer encoding.
    pub size: u64,
    /// Lower case, such as `attachment`.
    pub disposition: Option<String>,
    /// As the server sent it: encoded words are not decoded.
    pub file_name: Option<String>,
    pub children: Vec<BodyPart>,
}

/// Why a message the server answered for cannot be taken as downloaded.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MessageError {
    /// The server sent something the parser skipped.
    Unrecognised,
    /// A requested item did not arrive.
    Missing,
    /// The MIME structure nests too deep or has too many parts.
    Structure,
}

/// One downloaded message; a field is filled when it was asked for.
#[derive(Clone, PartialEq, Eq)]
pub struct FetchedMessage {
    pub uid: Uid,
    pub flags: Option<MessageFlags>,
    /// Unix seconds in UTC. `None` also when the server has no date for the message.
    pub internal_date: Option<i64>,
    pub size: Option<u64>,
    pub modseq: Option<NonZeroU64>,
    pub gmail_message_id: Option<u64>,
    pub gmail_thread_id: Option<u64>,
    pub gmail_labels: Option<BTreeSet<String>>,
    pub structure: Option<BodyPart>,
    sections: Vec<(Section, Option<Vec<u8>>)>,
}

impl FetchedMessage {
    /// `None` when the section was not asked for or the server answered `NIL`.
    pub fn section(&self, section: &Section) -> Option<&[u8]> {
        self.sections
            .iter()
            .find(|(asked, _)| asked == section)
            .and_then(|(_, bytes)| bytes.as_deref())
    }
}

// why: everything else is mail content
impl fmt::Debug for FetchedMessage {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "FetchedMessage {{ uid: {} }}", self.uid)
    }
}

/// A requested UID that is absent got no answer.
pub type Fetched = BTreeMap<Uid, Result<FetchedMessage, MessageError>>;

/// One untagged response.
pub(super) enum Untagged {
    Capabilities(Vec<String>),
    /// `None` for a folder whose name cannot be sent back in a command.
    List(Option<ListedMailbox>),
    Search(Vec<u32>),
    Exists(u32),
    Expunge,
    UidValidity(u32),
    UidNext(u32),
    HighestModSeq(u64),
    Fetch(Box<RawFetch>),
    /// `APPENDUID` or `COPYUID` that names exactly one message.
    Placed {
        /// The UID it was copied from; `None` for `APPENDUID`.
        source: Option<u32>,
        uid_validity: u32,
        uid: u32,
    },
    Other,
}

#[derive(Default)]
pub(super) struct RawFetch {
    uid: Option<u32>,
    flags: Option<MessageFlags>,
    /// Present but `None` for a date the server does not have or that cannot be read.
    internal_date: Option<Option<i64>>,
    size: Option<u64>,
    modseq: Option<u64>,
    gmail_message_id: Option<u64>,
    gmail_thread_id: Option<u64>,
    gmail_labels: Option<BTreeSet<String>>,
    structure: Option<Result<BodyPart, MessageError>>,
    sections: Vec<(SectionKey, Option<Vec<u8>>)>,
    unrecognised: bool,
}

#[derive(PartialEq, Eq)]
enum SectionKey {
    Header,
    Mime(Vec<u32>),
    Body(Vec<u32>),
    Message,
}

impl SectionKey {
    fn of(section: &Section) -> Self {
        match section {
            Section::Header | Section::HeaderFields(_) => Self::Header,
            Section::Mime(part) => Self::Mime(part.numbers().collect()),
            Section::Body(part) => Self::Body(part.numbers().collect()),
            Section::Message { .. } => Self::Message,
        }
    }

    fn received(path: Option<&SectionPath>) -> Option<Self> {
        match path {
            None => Some(Self::Message),
            Some(SectionPath::Full(MessageSection::Header)) => Some(Self::Header),
            Some(SectionPath::Part(numbers, None)) => Some(Self::Body(numbers.clone())),
            Some(SectionPath::Part(numbers, Some(MessageSection::Mime))) => {
                Some(Self::Mime(numbers.clone()))
            }
            _ => None,
        }
    }
}

pub(super) fn convert(response: &Response<'_>) -> Untagged {
    match response {
        Response::Capabilities(capabilities) => Untagged::Capabilities(
            capabilities
                .iter()
                .map(|capability| match capability {
                    Capability::Imap4rev1 => "IMAP4REV1".to_owned(),
                    Capability::Auth(name) => format!("AUTH={name}").to_ascii_uppercase(),
                    Capability::Atom(name) => name.to_ascii_uppercase(),
                })
                .collect(),
        ),
        Response::MailboxData(MailboxDatum::List(data)) => Untagged::List(
            MailboxName::new(data.name.as_ref()).map(|name| ListedMailbox {
                name,
                delimiter: data.delimiter.as_deref().map(unescape_delimiter),
                attributes: data.name_attributes.iter().map(attribute).collect(),
            }),
        ),
        Response::MailboxData(MailboxDatum::Search(uids)) => Untagged::Search(uids.clone()),
        Response::MailboxData(MailboxDatum::Exists(count)) => Untagged::Exists(*count),
        Response::Expunge(_) => Untagged::Expunge,
        Response::Data { outcome, .. } => match outcome.code {
            Some(ResponseCode::UidValidity(value)) => Untagged::UidValidity(value),
            Some(ResponseCode::UidNext(value)) => Untagged::UidNext(value),
            Some(ResponseCode::HighestModSeq(value)) => Untagged::HighestModSeq(value),
            ref code => placed(code.as_ref()).unwrap_or(Untagged::Other),
        },
        Response::Fetch(_, attributes) => Untagged::Fetch(Box::new(fetch(attributes))),
        _ => Untagged::Other,
    }
}

pub(super) fn placed(code: Option<&ResponseCode<'_>>) -> Option<Untagged> {
    match code? {
        ResponseCode::AppendUid(uid_validity, uids) => Some(Untagged::Placed {
            source: None,
            uid_validity: *uid_validity,
            uid: single(uids)?,
        }),
        ResponseCode::CopyUid(uid_validity, from, to) => Some(Untagged::Placed {
            source: Some(single(from)?),
            uid_validity: *uid_validity,
            uid: single(to)?,
        }),
        _ => None,
    }
}

fn single(set: &[UidSetMember]) -> Option<u32> {
    match set {
        [UidSetMember::Uid(uid)] => Some(*uid),
        [UidSetMember::UidRange(range)] if range.start() == range.end() => Some(*range.start()),
        _ => None,
    }
}

fn unescape_delimiter(delimiter: &str) -> String {
    match delimiter {
        "\\\\" => "\\".to_owned(),
        "\\\"" => "\"".to_owned(),
        other => other.to_owned(),
    }
}

fn attribute(attribute: &NameAttribute<'_>) -> MailboxAttribute {
    use MailboxAttribute as M;
    match attribute {
        NameAttribute::NoInferiors => M::NoInferiors,
        NameAttribute::NoSelect => M::NoSelect,
        NameAttribute::Marked => M::Marked,
        NameAttribute::Unmarked => M::Unmarked,
        NameAttribute::All => M::All,
        NameAttribute::Archive => M::Archive,
        NameAttribute::Drafts => M::Drafts,
        NameAttribute::Flagged => M::Flagged,
        NameAttribute::Junk => M::Junk,
        NameAttribute::Sent => M::Sent,
        NameAttribute::Trash => M::Trash,
        NameAttribute::Extension(name) if name.eq_ignore_ascii_case("\\Important") => M::Important,
        NameAttribute::Extension(name) if name.eq_ignore_ascii_case("\\NonExistent") => {
            M::NonExistent
        }
        NameAttribute::Extension(name) => M::Other(name.to_string()),
        // why: the library's list is open to new variants
        _ => M::Other(String::new()),
    }
}

fn fetch(attributes: &[AttributeValue<'_>]) -> RawFetch {
    let mut raw = RawFetch::default();
    for attribute in attributes {
        match attribute {
            AttributeValue::Uid(uid) => raw.uid = Some(*uid),
            AttributeValue::Flags(flags) => raw.flags = Some(message_flags(flags)),
            AttributeValue::InternalDate(text) => raw.internal_date = Some(date::parse(text)),
            AttributeValue::Rfc822Size(size) => raw.size = Some(u64::from(*size)),
            AttributeValue::ModSeq(modseq) => raw.modseq = Some(*modseq),
            AttributeValue::GmailMsgId(id) => raw.gmail_message_id = Some(*id),
            AttributeValue::GmailThrId(id) => raw.gmail_thread_id = Some(*id),
            AttributeValue::GmailLabels(labels) => {
                match labels.iter().map(|label| label_from_hex(label)).collect() {
                    Some(labels) => raw.gmail_labels = Some(labels),
                    None => raw.unrecognised = true,
                }
            }
            AttributeValue::BodyStructure(body) => {
                let mut parts = 0;
                raw.structure = Some(body_part(body, &[], 0, &mut parts));
            }
            AttributeValue::BodySection { section, data, .. } => {
                match SectionKey::received(section.as_ref()) {
                    Some(key) => raw
                        .sections
                        .push((key, data.as_ref().map(|bytes| bytes.to_vec()))),
                    None => raw.unrecognised = true,
                }
            }
            _ => raw.unrecognised = true,
        }
    }
    raw
}

fn message_flags<T: AsRef<str>>(flags: &[T]) -> MessageFlags {
    let has = |name: &str| {
        flags
            .iter()
            .any(|flag| flag.as_ref().eq_ignore_ascii_case(name))
    };
    MessageFlags {
        seen: has("\\Seen"),
        answered: has("\\Answered"),
        flagged: has("\\Flagged"),
        draft: has("\\Draft"),
        deleted: has("\\Deleted"),
    }
}

/// Reverses the form `guard` gives every label.
fn label_from_hex(hex: &str) -> Option<String> {
    if !hex.len().is_multiple_of(2) || !hex.bytes().all(|b| b.is_ascii_hexdigit()) {
        return None;
    }
    let bytes: Option<Vec<u8>> = (0..hex.len())
        .step_by(2)
        .map(|at| u8::from_str_radix(&hex[at..at + 2], 16).ok())
        .collect();
    Some(names::decode(&String::from_utf8_lossy(&bytes?)))
}

fn parameter<K: AsRef<str>, V: AsRef<str>>(
    parameters: Option<&Vec<(K, V)>>,
    name: &str,
) -> Option<String> {
    parameters?
        .iter()
        .find(|(key, _)| key.as_ref().eq_ignore_ascii_case(name))
        .map(|(_, value)| value.as_ref().to_owned())
}

fn body_part(
    body: &BodyStructure<'_>,
    path: &[NonZeroU32],
    depth: usize,
    parts: &mut usize,
) -> Result<BodyPart, MessageError> {
    *parts += 1;
    if depth > MAX_MIME_DEPTH || *parts > MAX_MIME_PARTS {
        return Err(MessageError::Structure);
    }
    match body {
        BodyStructure::Multipart { common, bodies, .. } => {
            let children = bodies
                .iter()
                .zip((1..=u32::MAX).filter_map(NonZeroU32::new))
                .map(|(child, index)| {
                    let mut next = path.to_vec();
                    next.push(index);
                    body_part(child, &next, depth + 1, parts)
                })
                .collect::<Result<_, _>>()?;
            Ok(node(common, None, PartNumber::new(path.to_vec()), children))
        }
        BodyStructure::Basic { common, other, .. }
        | BodyStructure::Text { common, other, .. }
        | BodyStructure::Message { common, other, .. } => {
            // why: a message that is not multipart is its own part 1
            let number =
                PartNumber::new(path.to_vec()).or_else(|| PartNumber::new(vec![NonZeroU32::MIN]));
            Ok(node(common, Some(other), number, Vec::new()))
        }
    }
}

fn node(
    common: &BodyContentCommon<'_>,
    single: Option<&BodyContentSinglePart<'_>>,
    number: Option<PartNumber>,
    children: Vec<BodyPart>,
) -> BodyPart {
    let content = common.ty.params.as_ref();
    let disposition = common.disposition.as_ref();
    BodyPart {
        number,
        mime_type: format!("{}/{}", common.ty.ty, common.ty.subtype).to_ascii_lowercase(),
        charset: parameter(content, "charset"),
        encoding: single.map(|part| match &part.transfer_encoding {
            ContentEncoding::SevenBit => TransferEncoding::SevenBit,
            ContentEncoding::EightBit => TransferEncoding::EightBit,
            ContentEncoding::Binary => TransferEncoding::Binary,
            ContentEncoding::Base64 => TransferEncoding::Base64,
            ContentEncoding::QuotedPrintable => TransferEncoding::QuotedPrintable,
            ContentEncoding::Other(name) => TransferEncoding::Other(name.to_string()),
        }),
        size: single.map_or(0, |part| u64::from(part.octets)),
        disposition: disposition.map(|d| d.ty.to_ascii_lowercase()),
        file_name: parameter(disposition.and_then(|d| d.params.as_ref()), "filename")
            .or_else(|| parameter(content, "name")),
        children,
    }
}

/// The messages of one `UID FETCH`, checked for completeness. `None` for a response that carries
/// content without saying which message it belongs to.
pub(super) fn collect(responses: Vec<Untagged>, request: &FetchRequest) -> Option<Fetched> {
    let mut merged: BTreeMap<Uid, RawFetch> = BTreeMap::new();
    for response in responses {
        let Untagged::Fetch(new) = response else {
            continue;
        };
        let Some(uid) = new.uid else {
            // why: a server may report changed flags of any message without its UID
            let content = !new.sections.is_empty() || new.structure.is_some();
            if content {
                return None;
            }
            continue;
        };
        let Some(uid) = Uid::new(uid).filter(|&uid| request.uids.contains(uid)) else {
            continue;
        };
        let into = merged.entry(uid).or_default();
        into.flags = new.flags.or(into.flags);
        into.internal_date = new.internal_date.or(into.internal_date);
        into.size = new.size.or(into.size);
        into.modseq = new.modseq.or(into.modseq);
        into.gmail_message_id = new.gmail_message_id.or(into.gmail_message_id);
        into.gmail_thread_id = new.gmail_thread_id.or(into.gmail_thread_id);
        into.gmail_labels = new.gmail_labels.or(into.gmail_labels.take());
        into.structure = new.structure.or(into.structure.take());
        into.sections.extend(new.sections);
        into.unrecognised |= new.unrecognised;
    }
    Some(
        merged
            .into_iter()
            .map(|(uid, raw)| (uid, checked(uid, raw, request)))
            .collect(),
    )
}

fn checked(
    uid: Uid,
    mut raw: RawFetch,
    request: &FetchRequest,
) -> Result<FetchedMessage, MessageError> {
    if raw.unrecognised {
        return Err(MessageError::Unrecognised);
    }
    let modseq = request.modseq || request.changed_since.is_some();
    let missing = [
        (request.flags, raw.flags.is_none()),
        (request.internal_date, raw.internal_date.is_none()),
        (request.size, raw.size.is_none()),
        (modseq, raw.modseq.is_none()),
        (request.gmail_message_id, raw.gmail_message_id.is_none()),
        (request.gmail_thread_id, raw.gmail_thread_id.is_none()),
        (request.gmail_labels, raw.gmail_labels.is_none()),
        (request.structure, raw.structure.is_none()),
    ]
    .contains(&(true, true));
    if missing {
        return Err(MessageError::Missing);
    }
    let mut sections = Vec::with_capacity(request.sections.len());
    for asked in &request.sections {
        let key = SectionKey::of(asked);
        let at = raw
            .sections
            .iter()
            .position(|(received, _)| *received == key)
            .ok_or(MessageError::Missing)?;
        sections.push((asked.clone(), raw.sections.swap_remove(at).1));
    }
    Ok(FetchedMessage {
        uid,
        flags: raw.flags,
        internal_date: raw.internal_date.flatten(),
        size: raw.size,
        modseq: raw.modseq.and_then(NonZeroU64::new),
        gmail_message_id: raw.gmail_message_id,
        gmail_thread_id: raw.gmail_thread_id,
        gmail_labels: raw.gmail_labels,
        structure: raw.structure.transpose()?,
        sections,
    })
}

/// The UIDs of a `UID SEARCH`. `None` when the server sent no result list at all, which must not
/// pass for an empty folder.
pub(super) fn search_result(
    responses: &[Untagged],
    wanted: Option<&UidSet>,
) -> Option<BTreeSet<Uid>> {
    let mut answered = false;
    let mut uids = BTreeSet::new();
    for response in responses {
        if let Untagged::Search(found) = response {
            answered = true;
            for &uid in found {
                let uid = Uid::new(uid)?;
                // why: `n:*` also matches the last message when its UID is below `n`
                if wanted.is_none_or(|wanted| wanted.contains(uid)) {
                    uids.insert(uid);
                }
            }
        }
    }
    answered.then_some(uids)
}

pub(super) fn capabilities(responses: Vec<Untagged>) -> Option<Capabilities> {
    let mut found = BTreeSet::new();
    for response in responses {
        if let Untagged::Capabilities(names) = response {
            found.extend(names);
        }
    }
    (!found.is_empty()).then_some(Capabilities(found))
}

/// `None` when a folder cannot be used; leaving it out would make its mail disappear unnoticed.
pub(super) fn mailboxes(responses: Vec<Untagged>) -> Option<Vec<ListedMailbox>> {
    responses
        .into_iter()
        .filter_map(|response| match response {
            Untagged::List(mailbox) => Some(mailbox),
            _ => None,
        })
        .collect()
}

/// `None` when the server did not say which `UIDVALIDITY` the folder has.
pub(super) fn examined(responses: &[Untagged]) -> Option<ExaminedMailbox> {
    let (mut uid_validity, mut uid_next, mut exists, mut highest_modseq) = (None, None, None, None);
    for response in responses {
        match *response {
            Untagged::UidValidity(value) => uid_validity = NonZeroU32::new(value),
            Untagged::UidNext(value) => uid_next = NonZeroU32::new(value),
            Untagged::Exists(count) => exists = Some(count),
            Untagged::HighestModSeq(value) => highest_modseq = NonZeroU64::new(value),
            _ => {}
        }
    }
    Some(ExaminedMailbox {
        uid_validity: uid_validity?,
        uid_next,
        exists: exists?,
        highest_modseq,
    })
}
