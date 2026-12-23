//! Which parts make the body and which are attachments, and the decoding of both.

use mail_parser::{DecodeProblems, HeaderForm, PartFlags};

use super::fields::{Fields, flat_parser, headers_of};
use super::{MAX_BODY_BYTES, MAX_PART_BYTES, Problems, charset, html, without_nul};
use crate::db::messages::Attachment;
use crate::imap::{BodyPart, PartNumber, TransferEncoding};

/// A text part to download: its MIME header and its content.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PlannedPart {
    pub number: PartNumber,
    /// Bytes in the transfer encoding, as the server reports them.
    pub size: u64,
}

/// What the server sent for one text part.
#[derive(Clone, Copy)]
pub struct PartData<'a> {
    /// `BODY[n.MIME]`; may be empty, the structure then says how to decode.
    pub mime_headers: &'a [u8],
    /// `BODY[n]`, still in its transfer encoding.
    pub content: &'a [u8],
}

/// The decoded body. It has no `Debug`, so that mail content cannot end up in a log by accident.
#[derive(Clone, Default, PartialEq, Eq)]
pub struct Body {
    /// The one version that gets indexed: plain text, or text made from HTML where there is none.
    pub text: String,
    /// The original HTML, whichever version was indexed.
    pub html: Option<String>,
    pub problems: Problems,
}

struct TextPart {
    planned: PlannedPart,
    is_html: bool,
    charset: Option<String>,
    encoding: Option<TransferEncoding>,
}

struct AttachmentPart {
    number: PartNumber,
    mime_type: String,
    size: u64,
    file_name: Option<String>,
}

enum Choice {
    Text(usize),
    All(Vec<Choice>),
    /// Versions of the same content.
    OneOf(Vec<Choice>),
}

/// The parts of one message by what they are for.
pub struct BodyPlan {
    texts: Vec<TextPart>,
    attached: Vec<AttachmentPart>,
    choice: Choice,
}

impl BodyPlan {
    pub fn new(structure: &BodyPart) -> Self {
        let mut plan = Self {
            texts: Vec::new(),
            attached: Vec::new(),
            choice: Choice::All(Vec::new()),
        };
        plan.choice = plan.walk(structure, Position::default());
        plan
    }

    /// In the order of the message.
    pub fn text_parts(&self) -> impl Iterator<Item = &PlannedPart> {
        self.texts.iter().map(|part| &part.planned)
    }

    /// Only the MIME header of these is needed, for the name.
    pub fn attachment_parts(&self) -> impl Iterator<Item = &PartNumber> {
        self.attached.iter().map(|part| &part.number)
    }

    fn walk(&mut self, part: &BodyPart, position: Position) -> Choice {
        let attached = position.attached || part.disposition.as_deref() == Some("attachment");
        if part.mime_type.starts_with("multipart/") && !part.children.is_empty() {
            let related = part.mime_type == "multipart/related";
            let children = part
                .children
                .iter()
                .enumerate()
                .map(|(index, child)| {
                    let position = Position {
                        attached,
                        first: index == 0,
                        related,
                    };
                    self.walk(child, position)
                })
                .collect();
            return if part.mime_type == "multipart/alternative" {
                Choice::OneOf(children)
            } else {
                Choice::All(children)
            };
        }
        let Some(number) = part.number.clone() else {
            return Choice::All(Vec::new());
        };
        // why: the rule of RFC 8621 4.1.4: past the first part, a text with a file name, or any
        // text in `multipart/related`, is a file that came along and not the message
        let along = !position.first && (position.related || part.file_name.is_some());
        let is_text = matches!(part.mime_type.as_str(), "text/plain" | "text/html");
        if !is_text || attached || along {
            self.attached.push(AttachmentPart {
                number,
                mime_type: part.mime_type.clone(),
                size: part.size,
                file_name: part.file_name.clone(),
            });
            return Choice::All(Vec::new());
        }
        self.texts.push(TextPart {
            planned: PlannedPart {
                number,
                size: part.size,
            },
            is_html: part.mime_type == "text/html",
            charset: part.charset.clone(),
            encoding: part.encoding.clone(),
        });
        Choice::Text(self.texts.len() - 1)
    }

    /// Decodes the downloaded text parts.
    pub fn decode<'a>(&self, data: impl Fn(&PartNumber) -> Option<PartData<'a>>) -> Body {
        let mut body = Body::default();
        let mut markup: Option<String> = None;
        let decoded: Vec<Option<String>> = self
            .texts
            .iter()
            .map(|part| {
                let Some(data) = data(&part.planned.number) else {
                    body.problems.missing = true;
                    return None;
                };
                let text = decode_part(part, data, &mut body.problems);
                if !part.is_html {
                    return Some(text);
                }
                let readable = without_nul(html::to_text(&text));
                let all = markup.get_or_insert_default();
                append(all, &text, &mut body.problems);
                Some(readable)
            })
            .collect();
        if let Some((text, _)) = render(&self.choice, &self.texts, &decoded, &mut body.problems) {
            append(&mut body.text, &text, &mut body.problems);
        }
        body.html = markup;
        body
    }

    /// The attachment list, with names taken from the MIME headers where there are any.
    pub fn attachments<'a>(
        &self,
        mime_headers: impl Fn(&PartNumber) -> Option<&'a [u8]>,
    ) -> Vec<Attachment> {
        self.attached
            .iter()
            .map(|part| Attachment {
                part_number: part.number.to_string(),
                name: mime_headers(&part.number)
                    .and_then(name_from_headers)
                    .or_else(|| part.file_name.as_deref().and_then(decode_words))
                    .map(without_nul),
                mime_type: without_nul(part.mime_type.clone()),
                size: Some(part.size),
            })
            .collect()
    }
}

#[derive(Clone, Copy)]
struct Position {
    attached: bool,
    first: bool,
    related: bool,
}

impl Default for Position {
    fn default() -> Self {
        Self {
            attached: false,
            first: true,
            related: false,
        }
    }
}

/// The text of a subtree, and whether any of it was plain text to begin with.
fn render(
    choice: &Choice,
    parts: &[TextPart],
    decoded: &[Option<String>],
    problems: &mut Problems,
) -> Option<(String, bool)> {
    match choice {
        Choice::Text(index) => decoded[*index]
            .as_ref()
            .filter(|text| !text.trim().is_empty())
            .map(|text| (text.clone(), !parts[*index].is_html)),
        Choice::All(children) => {
            let mut joined = String::new();
            let mut plain = false;
            for child in children {
                if let Some((text, from_plain)) = render(child, parts, decoded, problems) {
                    append(&mut joined, &text, problems);
                    plain |= from_plain;
                }
            }
            (!joined.is_empty()).then_some((joined, plain))
        }
        Choice::OneOf(children) => {
            let mut fallback = None;
            for child in children {
                match render(child, parts, decoded, problems) {
                    Some(found @ (_, true)) => return Some(found),
                    found => fallback = fallback.or(found),
                }
            }
            fallback
        }
    }
}

fn append(all: &mut String, text: &str, problems: &mut Problems) {
    if !all.is_empty() && !all.ends_with('\n') {
        all.push('\n');
    }
    let room = MAX_BODY_BYTES.saturating_sub(all.len());
    let end = text.floor_char_boundary(room.min(text.len()));
    problems.limit |= end < text.len();
    all.push_str(&text[..end]);
}

fn decode_part(part: &TextPart, data: PartData<'_>, problems: &mut Problems) -> String {
    let mut content = data.content;
    problems.truncated |= (content.len() as u64) < part.planned.size;
    if content.len() > MAX_PART_BYTES {
        content = &content[..MAX_PART_BYTES];
        problems.limit = true;
    }
    // why: only these two fields decide the decoding, and for a message of one part the server
    // sends its whole header here
    let mut fields = Fields::select(
        data.mime_headers,
        &["Content-Type", "Content-Transfer-Encoding"],
    );
    if !fields.has("Content-Transfer-Encoding") {
        match part.encoding {
            Some(TransferEncoding::Base64) => {
                fields.push("Content-Transfer-Encoding", b" base64");
            }
            Some(TransferEncoding::QuotedPrintable) => {
                fields.push("Content-Transfer-Encoding", b" quoted-printable");
            }
            _ => {}
        }
    }
    problems.limit |= fields.cut;
    let buffer = fields.with_body(content);
    let Some(message) = flat_parser().parse(&buffer) else {
        return String::new();
    };
    let root = message.root().root_part();
    let (bytes, found) = root.decoded_checked();
    let label = root
        .content_type()
        .and_then(|content_type| content_type.attribute("charset"))
        .or(part.charset.as_deref());
    let (text, wrong) = charset::decode(&bytes, label);
    problems.decoding |= wrong || found != DecodeProblems::default();
    problems.limit |= root.flags().contains(PartFlags::HEADER_LIMIT);
    let text = match text.strip_prefix('\u{FEFF}') {
        Some(rest) => rest.to_owned(),
        None => text,
    };
    without_nul(text)
}

fn name_from_headers(mime_headers: &[u8]) -> Option<String> {
    let selected = Fields::select(mime_headers, &["Content-Type", "Content-Disposition"]);
    let buffer = prefer_extended(&selected.with_body(b""));
    let message = headers_of(&buffer)?;
    let root = message.root().root_part();
    root.content_disposition()
        .and_then(|disposition| disposition.attribute("filename"))
        .or_else(|| root.content_type()?.attribute("name"))
        .filter(|name| !name.is_empty())
        .map(str::to_owned)
}

/// Drops `filename=` where `filename*=` is also given, and the same for `name`: the parser shows
/// both under one name, and the plain one is only the ASCII stand-in.
fn prefer_extended(headers: &[u8]) -> Vec<u8> {
    let mut parameters = Vec::new();
    let mut start = 0;
    let mut quoted = false;
    let mut escaped = false;
    for (at, &byte) in headers.iter().enumerate() {
        match byte {
            _ if escaped => escaped = false,
            b'\\' if quoted => escaped = true,
            b'"' => quoted = !quoted,
            // why: a new field cannot start inside a quoted value
            b'\n' if !matches!(headers.get(at + 1), Some(b' ' | b'\t')) => {
                parameters.push(&headers[start..=at]);
                start = at + 1;
                quoted = false;
            }
            b';' if !quoted => {
                parameters.push(&headers[start..=at]);
                start = at + 1;
            }
            _ => {}
        }
    }
    parameters.push(&headers[start..]);

    let name_of = |parameter: &[u8]| {
        let name = parameter.split(|&b| b == b'=').next().unwrap_or_default();
        name.trim_ascii().to_ascii_lowercase()
    };
    let extended = |plain: &[u8]| {
        parameters.iter().any(|parameter| {
            name_of(parameter)
                .strip_prefix(plain)
                .is_some_and(|rest| rest.starts_with(b"*"))
        })
    };
    let dropped: Vec<&[u8]> = [b"filename".as_slice(), b"name"]
        .into_iter()
        .filter(|plain| extended(plain))
        .collect();
    let mut kept = Vec::with_capacity(headers.len());
    for parameter in &parameters {
        if !dropped.contains(&name_of(parameter).as_slice()) {
            kept.extend_from_slice(parameter);
        } else if parameter.ends_with(b"\n") {
            // why: the line break ends the field and has to stay
            kept.extend_from_slice(b"\r\n");
        }
    }
    kept
}

/// The name as `BODYSTRUCTURE` has it, where RFC 2047 words are still encoded.
fn decode_words(name: &str) -> Option<String> {
    let parsed = HeaderForm::Text.parse(name.as_bytes());
    let text = parsed.value().as_text()?;
    (!text.is_empty()).then(|| text.to_owned())
}
