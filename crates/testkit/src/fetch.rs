//! One `* n FETCH (...)` response.

use std::ops::Range;

use crate::command::Token;
use crate::mime::{Entity, literal, string};
use crate::store::{LabelForm, Message, Store, Structure};

/// An untagged response and where the content of its first body literal lies.
pub(crate) struct Reply {
    pub(crate) bytes: Vec<u8>,
    pub(crate) literal: Option<Range<usize>>,
    pub(crate) uid: Option<u32>,
}

impl Reply {
    pub(crate) fn line(text: impl AsRef<[u8]>) -> Self {
        Self {
            bytes: [text.as_ref(), b"\r\n"].concat(),
            literal: None,
            uid: None,
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Item<'a> {
    Uid,
    Flags,
    InternalDate,
    Size,
    ModSeq,
    GmailMessageId,
    GmailThreadId,
    GmailLabels,
    Structure,
    Section {
        section: &'a str,
        partial: Option<(usize, usize)>,
        peek: bool,
    },
}

/// `None` for an item this server does not know, or does not offer with these switches.
pub(crate) fn item<'a>(token: &'a Token, store: &Store) -> Option<Item<'a>> {
    let Token::Atom(atom) = token else {
        return None;
    };
    if let Some(open) = atom.find('[') {
        let peek = match atom[..open].to_ascii_uppercase().as_str() {
            "BODY.PEEK" => true,
            "BODY" => false,
            _ => return None,
        };
        let close = atom.rfind(']')?;
        let partial = match &atom[close + 1..] {
            "" => None,
            range => {
                let range = range.strip_prefix('<')?.strip_suffix('>')?;
                let (start, length) = range.split_once('.')?;
                Some((start.parse().ok()?, length.parse().ok()?))
            }
        };
        return Some(Item::Section {
            section: &atom[open + 1..close],
            partial,
            peek,
        });
    }
    let item = match atom.to_ascii_uppercase().as_str() {
        "UID" => Item::Uid,
        "FLAGS" => Item::Flags,
        "INTERNALDATE" => Item::InternalDate,
        "RFC822.SIZE" => Item::Size,
        "BODYSTRUCTURE" => Item::Structure,
        "MODSEQ" if store.condstore => Item::ModSeq,
        "X-GM-MSGID" if store.gmail => Item::GmailMessageId,
        "X-GM-THRID" if store.gmail => Item::GmailThreadId,
        "X-GM-LABELS" if store.gmail => Item::GmailLabels,
        _ => return None,
    };
    Some(item)
}

fn section(content: &[u8], section: &str) -> Option<Vec<u8>> {
    let message = Entity::parse(content);
    let mut numbers = Vec::new();
    let mut rest = section;
    while rest.starts_with(|c: char| c.is_ascii_digit()) {
        let (number, after) = rest.split_once('.').unwrap_or((rest, ""));
        numbers.push(number.parse().ok()?);
        rest = after;
    }
    let part = message.part(&numbers)?;
    let (name, fields) = rest.split_once(' ').unwrap_or((rest, ""));
    let owner = || {
        if numbers.is_empty() {
            Some(message)
        } else {
            part.inner()
        }
    };
    match name.to_ascii_uppercase().as_str() {
        "" if numbers.is_empty() => Some(content.to_vec()),
        "" => Some(part.body.to_vec()),
        "MIME" if !numbers.is_empty() => Some(part.header.to_vec()),
        "HEADER" => Some(owner()?.header.to_vec()),
        "TEXT" => Some(owner()?.body.to_vec()),
        "HEADER.FIELDS" => {
            let fields: Vec<String> = fields
                .trim_matches(['(', ')'])
                .split_ascii_whitespace()
                .map(|field| field.trim_matches('"').to_owned())
                .collect();
            Some(owner()?.select_fields(&fields))
        }
        _ => None,
    }
}

fn label(label: &str, form: LabelForm) -> Vec<u8> {
    let name = label.strip_prefix('\\').unwrap_or(label);
    let atom = !name.is_empty()
        && name
            .bytes()
            .all(|byte| byte.is_ascii_graphic() && !b"(){%*\"\\]".contains(&byte));
    match form {
        LabelForm::Atom if atom => label.as_bytes().to_vec(),
        LabelForm::Atom | LabelForm::Quoted => string(label.as_bytes()),
        LabelForm::Literal => literal(label.as_bytes()),
    }
}

fn structure(message: &Message) -> Vec<u8> {
    match &message.structure {
        Structure::Derived => Entity::parse(&message.content).structure(),
        Structure::DamagedFlat => br#"(NIL "PLAIN" NIL NIL NIL "7BIT" 1 1)"#.to_vec(),
        Structure::DamagedNested => {
            br#"(("TEXT" "PLAIN" NIL NIL NIL "7BIT" 1 1)("TEXT") "MIXED")"#.to_vec()
        }
        Structure::Raw(text) => text.as_bytes().to_vec(),
    }
}

pub(crate) fn reply(sequence: usize, message: &Message, items: &[Item], store: &Store) -> Reply {
    let mut out = format!("* {sequence} FETCH (").into_bytes();
    let mut body = None;
    for (index, &item) in items.iter().enumerate() {
        if index > 0 {
            out.push(b' ');
        }
        let text = match item {
            Item::Uid => format!("UID {}", message.uid),
            Item::Flags => {
                let flags: Vec<&str> = message.flags.iter().map(String::as_str).collect();
                format!("FLAGS ({})", flags.join(" "))
            }
            Item::InternalDate => match &message.internal_date {
                Some(date) => format!("INTERNALDATE \"{date}\""),
                None => "INTERNALDATE NIL".to_owned(),
            },
            Item::Size => {
                let size = message
                    .size
                    .map_or(message.content.len(), |size| size as usize);
                format!("RFC822.SIZE {size}")
            }
            Item::ModSeq => format!("MODSEQ ({})", message.modseq),
            Item::GmailMessageId => format!("X-GM-MSGID {}", message.gmail_message_id),
            Item::GmailThreadId => format!("X-GM-THRID {}", message.gmail_thread_id),
            Item::GmailLabels => {
                out.extend_from_slice(b"X-GM-LABELS ");
                if message.labels.is_empty() && store.nil_for_no_labels {
                    out.extend_from_slice(b"NIL");
                } else {
                    let labels: Vec<Vec<u8>> = message
                        .labels
                        .iter()
                        .map(|name| label(name, store.label_form))
                        .collect();
                    out.push(b'(');
                    out.extend(labels.join(&b' '));
                    out.push(b')');
                }
                continue;
            }
            Item::Structure => {
                out.extend_from_slice(b"BODYSTRUCTURE ");
                out.extend(structure(message));
                continue;
            }
            Item::Section {
                section: name,
                partial,
                ..
            } => {
                out.extend(format!("BODY[{name}]").into_bytes());
                let mut data = section(&message.content, name);
                if let Some((start, length)) = partial {
                    out.extend(format!("<{start}>").into_bytes());
                    data = data.map(|data| data.into_iter().skip(start).take(length).collect());
                }
                out.push(b' ');
                match data {
                    Some(data) => {
                        out.extend(format!("{{{}}}\r\n", data.len()).into_bytes());
                        body.get_or_insert(out.len()..out.len() + data.len());
                        out.extend(data);
                    }
                    None => out.extend_from_slice(b"NIL"),
                }
                continue;
            }
        };
        out.extend(text.into_bytes());
    }
    out.extend_from_slice(b")\r\n");
    Reply {
        bytes: out,
        literal: body,
        uid: Some(message.uid),
    }
}
