//! The fallback for a message whose structure the server could not describe: the structure is read
//! from the start of the message itself, and everything after that goes the normal way.

use std::collections::BTreeMap;
use std::num::NonZeroU32;

use mail_parser::{MessageParser, MessagePart, PartFlags, PartKind};

use super::body::{Body, BodyPlan, PartData};
use super::{MAX_RAW_BYTES, Problems};
use crate::db::messages::Attachment;
use crate::imap::{BodyPart, PartNumber, TransferEncoding};

const MAX_DEPTH: usize = 32;
const MAX_PARTS: usize = 1000;
const MAX_HEADERS: usize = 10_000;

/// It has no `Debug`, so that mail content cannot end up in a log by accident.
#[derive(Clone, Default, PartialEq, Eq)]
pub struct RawMessage {
    pub body: Body,
    /// The size is `None` for the attachment that the cut went through.
    pub attachments: Vec<Attachment>,
}

/// Reads at most [`MAX_RAW_BYTES`] of a message. `full_size` is `RFC822.SIZE`, if known.
pub fn parse_raw_message(raw: &[u8], full_size: Option<u64>) -> RawMessage {
    parse_up_to(raw, MAX_RAW_BYTES, full_size)
}

/// [`parse_raw_message`] for a message the caller holds whole and has bounded itself.
pub(crate) fn parse_whole_message(raw: &[u8]) -> RawMessage {
    parse_up_to(raw, raw.len(), None)
}

fn parse_up_to(raw: &[u8], limit: usize, full_size: Option<u64>) -> RawMessage {
    let read = &raw[..raw.len().min(limit)];
    let cut = read.len() < raw.len() || full_size.is_some_and(|size| size > read.len() as u64);
    let mut problems = Problems {
        truncated: cut,
        ..Problems::default()
    };
    let parser = MessageParser::new()
        .max_depth(MAX_DEPTH)
        .max_parts(MAX_PARTS)
        .max_encoded_nesting(0)
        .max_headers(MAX_HEADERS);
    let Some(message) = parser.parse(read) else {
        let mut empty = RawMessage::default();
        empty.body.problems = problems;
        return empty;
    };
    let mut parts = BTreeMap::new();
    let structure = convert(message.root().root_part(), &[], &mut parts, &mut problems);
    let plan = BodyPlan::new(&structure);
    let mut body = plan.decode(|number| {
        parts.get(number).map(|part: &MessagePart<'_>| PartData {
            mime_headers: part.raw_headers(),
            content: part.raw_body(),
        })
    });
    body.problems.merge(problems);
    let mut attachments = plan.attachments(|number| parts.get(number).map(|p| p.raw_headers()));
    if cut {
        for attachment in &mut attachments {
            let reaches_end = parts.iter().any(|(number, part)| {
                number.to_string() == attachment.part_number
                    && part.offset_end() as usize >= read.len()
            });
            if reaches_end {
                attachment.size = None;
            }
        }
    }
    RawMessage { body, attachments }
}

/// The parsed tree in the shape of `BODYSTRUCTURE`, with the same part numbers.
fn convert<'m>(
    part: MessagePart<'m>,
    path: &[NonZeroU32],
    parts: &mut BTreeMap<PartNumber, MessagePart<'m>>,
    problems: &mut Problems,
) -> BodyPart {
    let flags = part.flags();
    problems.limit |= flags.intersects(PartFlags::LIMIT_REACHED | PartFlags::HEADER_LIMIT);
    let content_type = part.content_type();
    let mut mime_type = content_type.map_or_else(
        || "text/plain".to_owned(),
        |found| {
            format!("{}/{}", found.ctype(), found.subtype().unwrap_or_default())
                .to_ascii_lowercase()
        },
    );
    let children: Vec<BodyPart> = if matches!(part.kind(), PartKind::Multipart) {
        part.children()
            .zip((1..=u32::MAX).filter_map(NonZeroU32::new))
            .map(|(child, index)| {
                let mut next = path.to_vec();
                next.push(index);
                convert(child, &next, parts, problems)
            })
            .collect()
    } else {
        Vec::new()
    };
    // why: a multipart whose boundary never appears still has text worth reading
    if children.is_empty() && mime_type.starts_with("multipart/") {
        "text/plain".clone_into(&mut mime_type);
        problems.decoding = true;
    }
    let number = if children.is_empty() {
        PartNumber::new(path.to_vec()).or_else(|| PartNumber::new(vec![NonZeroU32::MIN]))
    } else {
        PartNumber::new(path.to_vec())
    };
    if children.is_empty()
        && let Some(number) = &number
    {
        parts.insert(number.clone(), part);
    }
    let disposition = part.content_disposition();
    BodyPart {
        number,
        mime_type,
        charset: None,
        encoding: None::<TransferEncoding>,
        size: if children.is_empty() {
            part.raw_body().len() as u64
        } else {
            0
        },
        disposition: disposition.map(|d| d.ctype().to_ascii_lowercase()),
        file_name: disposition
            .and_then(|d| d.attribute("filename"))
            .or_else(|| content_type?.attribute("name"))
            .map(str::to_owned),
        children,
    }
}
