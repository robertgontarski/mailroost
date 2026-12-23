//! What a caller can ask to read. None of it changes anything on the server: a folder is only
//! examined and content is only peeked. The commands that change something are in `drafts`.

use std::fmt::{self, Write as _};
use std::num::{NonZeroU32, NonZeroU64};

use super::names;

pub type Uid = NonZeroU32;

/// A folder name exactly as the server sent it.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct MailboxName(String);

impl MailboxName {
    /// `None` for a name that cannot be sent in a command.
    pub fn new(raw: impl Into<String>) -> Option<Self> {
        let raw = raw.into();
        sendable(&raw).then_some(Self(raw))
    }

    pub fn raw(&self) -> &str {
        &self.0
    }

    /// For people to read; commands take the raw name.
    pub fn display(&self) -> String {
        names::decode(&self.0)
    }
}

pub(super) fn sendable(value: &str) -> bool {
    !value.contains(['\r', '\n', '\0'])
}

pub(super) fn quoted(value: &str) -> String {
    format!("\"{}\"", value.replace('\\', "\\\\").replace('"', "\\\""))
}

/// A non-empty set of UIDs.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UidSet(Vec<(Uid, Option<Uid>)>);

impl UidSet {
    /// Neighbouring UIDs are sent as one range. `None` for no UIDs.
    pub fn new(uids: impl IntoIterator<Item = Uid>) -> Option<Self> {
        let mut sorted: Vec<Uid> = uids.into_iter().collect();
        sorted.sort_unstable();
        sorted.dedup();
        let mut ranges: Vec<(Uid, Option<Uid>)> = Vec::new();
        for uid in sorted {
            match ranges.last_mut() {
                Some((_, Some(last))) if last.checked_add(1) == Some(uid) => *last = uid,
                _ => ranges.push((uid, Some(uid))),
            }
        }
        (!ranges.is_empty()).then_some(Self(ranges))
    }

    /// Both ends included.
    pub fn range(first: Uid, last: Uid) -> Self {
        Self(vec![(first.min(last), Some(first.max(last)))])
    }

    /// `first` and everything above it.
    pub fn starting_at(first: Uid) -> Self {
        Self(vec![(first, None)])
    }

    pub fn contains(&self, uid: Uid) -> bool {
        self.0
            .iter()
            .any(|&(first, last)| uid >= first && last.is_none_or(|last| uid <= last))
    }
}

impl fmt::Display for UidSet {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        for (index, &(first, last)) in self.0.iter().enumerate() {
            if index > 0 {
                f.write_str(",")?;
            }
            match last {
                Some(last) if last == first => write!(f, "{first}")?,
                Some(last) => write!(f, "{first}:{last}")?,
                None => write!(f, "{first}:*")?,
            }
        }
        Ok(())
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SearchCriteria {
    All,
    Uids(UidSet),
}

impl SearchCriteria {
    pub(super) fn command(&self) -> String {
        match self {
            Self::All => "UID SEARCH ALL".to_owned(),
            Self::Uids(uids) => format!("UID SEARCH UID {uids}"),
        }
    }
}

/// The position of a MIME part, such as `1.2`.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct PartNumber(Vec<NonZeroU32>);

impl PartNumber {
    /// `None` for no numbers, which would name the whole message.
    pub fn new(numbers: Vec<NonZeroU32>) -> Option<Self> {
        (!numbers.is_empty()).then_some(Self(numbers))
    }

    pub(super) fn numbers(&self) -> impl Iterator<Item = u32> + '_ {
        self.0.iter().map(|number| number.get())
    }
}

impl fmt::Display for PartNumber {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        for (index, number) in self.0.iter().enumerate() {
            if index > 0 {
                f.write_str(".")?;
            }
            write!(f, "{number}")?;
        }
        Ok(())
    }
}

/// A piece of a message to download, always with `BODY.PEEK`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Section {
    Header,
    /// Only these header fields. One request takes this or `Header`, not both.
    HeaderFields(Vec<&'static str>),
    /// The header of one part.
    Mime(PartNumber),
    /// The content of one part, still in its transfer encoding.
    Body(PartNumber),
    /// The whole message, or its first `max_bytes`.
    Message {
        max_bytes: Option<NonZeroU32>,
    },
}

impl Section {
    pub(super) fn is_header(&self) -> bool {
        matches!(self, Self::Header | Self::HeaderFields(_))
    }

    fn write(&self, command: &mut String) -> Option<()> {
        match self {
            Self::Header => command.push_str(" BODY.PEEK[HEADER]"),
            Self::HeaderFields(fields) => {
                let plain = |field: &&str| {
                    !field.is_empty()
                        && field
                            .bytes()
                            .all(|b| b.is_ascii_alphanumeric() || b == b'-')
                };
                if fields.is_empty() || !fields.iter().all(plain) {
                    return None;
                }
                write!(command, " BODY.PEEK[HEADER.FIELDS ({})]", fields.join(" ")).ok()?;
            }
            Self::Mime(part) => write!(command, " BODY.PEEK[{part}.MIME]").ok()?,
            Self::Body(part) => write!(command, " BODY.PEEK[{part}]").ok()?,
            Self::Message { max_bytes: None } => command.push_str(" BODY.PEEK[]"),
            Self::Message {
                max_bytes: Some(max),
            } => write!(command, " BODY.PEEK[]<0.{max}>").ok()?,
        }
        Some(())
    }
}

/// One `UID FETCH`. `UID` is always asked for.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FetchRequest {
    pub uids: UidSet,
    pub flags: bool,
    pub internal_date: bool,
    pub size: bool,
    pub modseq: bool,
    pub gmail_message_id: bool,
    pub gmail_thread_id: bool,
    pub gmail_labels: bool,
    pub structure: bool,
    pub sections: Vec<Section>,
    /// Only messages changed after this `MODSEQ` (RFC 7162); their `MODSEQ` comes with them.
    pub changed_since: Option<NonZeroU64>,
}

impl FetchRequest {
    pub fn new(uids: UidSet) -> Self {
        Self {
            uids,
            flags: false,
            internal_date: false,
            size: false,
            modseq: false,
            gmail_message_id: false,
            gmail_thread_id: false,
            gmail_labels: false,
            structure: false,
            sections: Vec::new(),
            changed_since: None,
        }
    }

    /// `None` when the sections cannot be asked for together.
    pub(super) fn command(&self) -> Option<String> {
        let mut command = format!("UID FETCH {} (UID", self.uids);
        let items = [
            (self.flags, " FLAGS"),
            (self.internal_date, " INTERNALDATE"),
            (self.size, " RFC822.SIZE"),
            (self.modseq, " MODSEQ"),
            (self.gmail_message_id, " X-GM-MSGID"),
            (self.gmail_thread_id, " X-GM-THRID"),
            (self.gmail_labels, " X-GM-LABELS"),
            (self.structure, " BODYSTRUCTURE"),
        ];
        for (_, name) in items.iter().filter(|(wanted, _)| *wanted) {
            command.push_str(name);
        }
        // why: the parser drops the field list, so two header sections cannot be told apart, and
        // the same is true of two lengths of the whole message
        let headers = self.sections.iter().filter(|s| s.is_header()).count();
        let whole = self
            .sections
            .iter()
            .filter(|s| matches!(s, Section::Message { .. }))
            .count();
        let repeated = self
            .sections
            .iter()
            .enumerate()
            .any(|(index, section)| self.sections[..index].contains(section));
        if headers > 1 || whole > 1 || repeated {
            return None;
        }
        for section in &self.sections {
            section.write(&mut command)?;
        }
        command.push(')');
        if let Some(modseq) = self.changed_since {
            write!(command, " (CHANGEDSINCE {modseq})").ok()?;
        }
        Some(command)
    }
}
