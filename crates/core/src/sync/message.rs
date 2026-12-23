//! Downloads a batch of one folder and turns the answers into messages.

use std::collections::BTreeMap;
use std::num::NonZeroU32;

use super::FailureCode;
use super::remote::{Failure, Remote};
use crate::db::accounts::AccountRowId;
use crate::db::mailboxes::UidValidity;
use crate::db::messages::{Attachment, BodyState, Flags, GmailIds, Message, MessageText};
use crate::imap::{
    FetchRequest, FetchedMessage, ImapError, MailSource, MailboxName, MessageFlags, Section, Uid,
    UidSet,
};
use crate::mime::{
    Body, BodyPlan, HEADER_FIELDS, Header, MAX_RAW_BYTES, PartData, parse_header, parse_raw_message,
};

/// Parts of one kind asked for per message; the rest of an absurd message is left out.
const MAX_SECTIONS: usize = 100;

pub(super) enum Outcome {
    Ready(Box<(Message, Flags)>),
    /// The server answered `OK` without it.
    Gone,
    /// The structure cannot be used; read the start of the message instead.
    NeedsFallback,
    Unreadable(FailureCode),
}

pub(super) type Outcomes = BTreeMap<Uid, Outcome>;

#[derive(Clone, Copy)]
pub(super) struct Source<'a> {
    pub(super) folder: &'a MailboxName,
    pub(super) uidvalidity: UidValidity,
    pub(super) account: AccountRowId,
    pub(super) gmail: bool,
}

fn request(source: Source<'_>, set: UidSet) -> FetchRequest {
    let mut request = FetchRequest::new(set);
    request.flags = true;
    request.internal_date = true;
    request.size = true;
    request.gmail_message_id = source.gmail;
    request.gmail_thread_id = source.gmail;
    request.gmail_labels = source.gmail;
    request
}

/// Three steps: metadata with headers, structure, then the text parts, one command for each
/// combination of parts found in the batch. Of an attachment only the part header is asked for.
pub(super) async fn fetch<S: MailSource, C: AsyncFnMut() -> Result<S, ImapError>>(
    remote: &mut Remote<S, C>,
    source: Source<'_>,
    uids: &[Uid],
) -> Result<Outcomes, Failure> {
    let mut outcomes = Outcomes::new();
    let header = Section::HeaderFields(HEADER_FIELDS.to_vec());

    let Some(set) = UidSet::new(uids.iter().copied()) else {
        return Ok(outcomes);
    };
    let mut wanted = request(source, set);
    wanted.sections = vec![header.clone()];
    let mut fetched = remote
        .fetch(source.folder, source.uidvalidity, &wanted)
        .await?;
    let mut metadata = BTreeMap::new();
    for &uid in uids {
        match fetched.remove(&uid) {
            Some(Ok(found)) => {
                metadata.insert(uid, found);
            }
            Some(Err(_)) => {
                outcomes.insert(uid, Outcome::Unreadable(FailureCode::Metadata));
            }
            None => {
                outcomes.insert(uid, Outcome::Gone);
            }
        }
    }

    let Some(set) = UidSet::new(metadata.keys().copied()) else {
        return Ok(outcomes);
    };
    let mut wanted = FetchRequest::new(set);
    wanted.structure = true;
    let mut fetched = remote
        .fetch(source.folder, source.uidvalidity, &wanted)
        .await?;
    let mut plans = BTreeMap::new();
    let mut layouts: Vec<(Vec<Section>, Vec<Uid>)> = Vec::new();
    for &uid in metadata.keys() {
        match fetched.remove(&uid) {
            Some(Ok(FetchedMessage {
                structure: Some(structure),
                ..
            })) => {
                let plan = BodyPlan::new(&structure);
                let sections = sections(&plan);
                plans.insert(uid, plan);
                match layouts.iter_mut().find(|(known, _)| *known == sections) {
                    Some((_, members)) => members.push(uid),
                    None => layouts.push((sections, vec![uid])),
                }
            }
            // why: it answered for the metadata, so only `fetch_raw` may call it gone; off the
            // queue, no later run would download it
            _ => {
                outcomes.insert(uid, Outcome::NeedsFallback);
            }
        }
    }

    for (sections, members) in layouts {
        let Some(set) = UidSet::new(members.iter().copied()) else {
            continue;
        };
        let mut fetched = if sections.is_empty() {
            BTreeMap::new()
        } else {
            let mut wanted = FetchRequest::new(set);
            wanted.sections.clone_from(&sections);
            remote
                .fetch(source.folder, source.uidvalidity, &wanted)
                .await?
        };
        for uid in members {
            let parts = match fetched.remove(&uid) {
                Some(Ok(parts)) => Some(parts),
                None if sections.is_empty() => None,
                Some(Err(_)) | None => {
                    outcomes.insert(uid, Outcome::NeedsFallback);
                    continue;
                }
            };
            let (Some(found), Some(plan)) = (metadata.get(&uid), plans.get(&uid)) else {
                continue;
            };
            let head = parse_header(found.section(&header).unwrap_or_default());
            let outcome = assemble(source, found, head, plan, parts.as_ref());
            outcomes.insert(uid, outcome);
        }
    }
    Ok(outcomes)
}

/// The fallback: at most [`MAX_RAW_BYTES`] of the message, stored as partial.
pub(super) async fn fetch_raw<S: MailSource, C: AsyncFnMut() -> Result<S, ImapError>>(
    remote: &mut Remote<S, C>,
    source: Source<'_>,
    uid: Uid,
) -> Result<Outcomes, Failure> {
    let max_bytes = u32::try_from(MAX_RAW_BYTES).ok().and_then(NonZeroU32::new);
    let section = Section::Message { max_bytes };
    let mut wanted = request(source, UidSet::range(uid, uid));
    wanted.sections = vec![section.clone()];
    let mut fetched = remote
        .fetch(source.folder, source.uidvalidity, &wanted)
        .await?;
    let outcome = match fetched.remove(&uid) {
        None => Outcome::Gone,
        Some(Err(_)) => Outcome::Unreadable(FailureCode::Content),
        Some(Ok(found)) => match found.section(&section) {
            None => Outcome::Unreadable(FailureCode::Content),
            Some(raw) => {
                let parsed = parse_raw_message(raw, found.size);
                let head = parse_header(raw);
                ready(
                    source,
                    &found,
                    head,
                    parsed.body,
                    parsed.attachments,
                    BodyState::Partial,
                )
            }
        },
    };
    Ok(Outcomes::from([(uid, outcome)]))
}

/// The header and the content of each text part, and the header of each attachment.
fn sections(plan: &BodyPlan) -> Vec<Section> {
    let mut sections = Vec::new();
    for part in plan.text_parts().take(MAX_SECTIONS) {
        sections.push(Section::Mime(part.number.clone()));
        sections.push(Section::Body(part.number.clone()));
    }
    for number in plan.attachment_parts().take(MAX_SECTIONS) {
        sections.push(Section::Mime(number.clone()));
    }
    sections
}

fn assemble(
    source: Source<'_>,
    metadata: &FetchedMessage,
    header: Header,
    plan: &BodyPlan,
    parts: Option<&FetchedMessage>,
) -> Outcome {
    let body = plan.decode(|number| {
        let parts = parts?;
        Some(PartData {
            mime_headers: parts
                .section(&Section::Mime(number.clone()))
                .unwrap_or_default(),
            content: parts.section(&Section::Body(number.clone()))?,
        })
    });
    let attachments = plan.attachments(|number| parts?.section(&Section::Mime(number.clone())));
    // why: a part shorter than the server said is the only sign of cut base64
    let state = if body.problems.any() || header.problems.limit {
        BodyState::Partial
    } else {
        BodyState::Complete
    };
    ready(source, metadata, header, body, attachments, state)
}

fn ready(
    source: Source<'_>,
    metadata: &FetchedMessage,
    header: Header,
    body: Body,
    attachments: Vec<Attachment>,
    body_state: BodyState,
) -> Outcome {
    let text = MessageText {
        subject: header.subject.clone(),
        sender: header.sender_text(),
        recipients: header.recipients_text(),
        body: body.text,
    };
    let message = Message {
        account: source.account,
        gmail: metadata.gmail_message_id.map(|message| GmailIds {
            message,
            thread: metadata.gmail_thread_id,
        }),
        message_id: header.message_id,
        in_reply_to: header.in_reply_to,
        references: header.references,
        internal_date: metadata.internal_date,
        sent_date: header.sent_date,
        size: metadata.size.unwrap_or_default(),
        body_state,
        text,
        html: body.html,
        addresses: header.addresses,
        labels: metadata.gmail_labels.clone().unwrap_or_default(),
        attachments,
    };
    let flags = stored_flags(metadata.flags.unwrap_or_default());
    Outcome::Ready(Box::new((message, flags)))
}

pub(super) fn stored_flags(flags: MessageFlags) -> Flags {
    Flags {
        seen: flags.seen,
        answered: flags.answered,
        flagged: flags.flagged,
        draft: flags.draft,
        deleted: flags.deleted,
    }
}
