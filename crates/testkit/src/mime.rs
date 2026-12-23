//! Just enough MIME to answer `BODYSTRUCTURE` and body sections.

/// A header block, its blank line included, and what follows it.
#[derive(Clone, Copy)]
pub(crate) struct Entity<'a> {
    pub(crate) header: &'a [u8],
    pub(crate) body: &'a [u8],
}

type Parameters = Vec<(Vec<u8>, Vec<u8>)>;

struct Value {
    value: Vec<u8>,
    parameters: Parameters,
}

fn find(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    haystack
        .windows(needle.len())
        .position(|window| window == needle)
}

impl<'a> Entity<'a> {
    pub(crate) fn parse(content: &'a [u8]) -> Self {
        let end = if content.starts_with(b"\r\n") {
            2
        } else {
            find(content, b"\r\n\r\n").map_or(content.len(), |at| at + 4)
        };
        let (header, body) = content.split_at(end);
        Self { header, body }
    }

    /// Every field with its folded lines, CRLF included.
    fn fields(&self) -> Vec<&'a [u8]> {
        let mut fields = Vec::new();
        let mut start = 0;
        let mut at = 0;
        while at < self.header.len() {
            at +=
                find(&self.header[at..], b"\r\n").map_or(self.header.len() - at, |found| found + 2);
            if matches!(self.header.get(at), Some(b' ' | b'\t')) {
                continue;
            }
            let field = &self.header[start..at];
            if field != b"\r\n" {
                fields.push(field);
            }
            start = at;
        }
        fields
    }

    pub(crate) fn field(&self, name: &str) -> Option<Vec<u8>> {
        self.fields().into_iter().find_map(|field| {
            let colon = field.iter().position(|&byte| byte == b':')?;
            field[..colon]
                .trim_ascii()
                .eq_ignore_ascii_case(name.as_bytes())
                .then(|| {
                    let unfolded: Vec<u8> = field[colon + 1..]
                        .iter()
                        .copied()
                        .filter(|&byte| byte != b'\r' && byte != b'\n')
                        .collect();
                    unfolded.trim_ascii().to_vec()
                })
        })
    }

    /// The `HEADER.FIELDS` section: the named fields and a blank line.
    pub(crate) fn select_fields(&self, names: &[String]) -> Vec<u8> {
        let mut selected = Vec::new();
        for field in self.fields() {
            let name = field.split(|&byte| byte == b':').next().unwrap_or_default();
            if names
                .iter()
                .any(|wanted| name.trim_ascii().eq_ignore_ascii_case(wanted.as_bytes()))
            {
                selected.extend_from_slice(field);
            }
        }
        selected.extend_from_slice(b"\r\n");
        selected
    }

    fn content_type(&self) -> (String, String, Parameters) {
        if let Some(field) = self.field("Content-Type") {
            let parsed = value(&field);
            let text = String::from_utf8_lossy(&parsed.value);
            if let Some((kind, subtype)) = text.split_once('/') {
                return (
                    kind.trim().to_ascii_uppercase(),
                    subtype.trim().to_ascii_uppercase(),
                    parsed.parameters,
                );
            }
        }
        let charset = (b"charset".to_vec(), b"us-ascii".to_vec());
        ("TEXT".to_owned(), "PLAIN".to_owned(), vec![charset])
    }

    fn children(&self) -> Vec<Entity<'a>> {
        let (kind, _, parameters) = self.content_type();
        if kind != "MULTIPART" {
            return Vec::new();
        }
        let boundary = parameters
            .iter()
            .find(|(name, _)| name.eq_ignore_ascii_case(b"boundary"));
        let Some((_, boundary)) = boundary else {
            return Vec::new();
        };
        let delimiter = [b"--", boundary.as_slice()].concat();
        let mut children = Vec::new();
        let mut start = None;
        let mut at = 0;
        let body = self.body;
        while at < body.len() {
            let next = find(&body[at..], b"\r\n").map_or(body.len(), |found| at + found + 2);
            if let Some(rest) = body[at..next].strip_prefix(delimiter.as_slice()) {
                if let Some(start) = start {
                    // why: the line break before a delimiter belongs to the delimiter
                    let end = at.saturating_sub(2).max(start);
                    children.push(Entity::parse(&body[start..end]));
                }
                if rest.starts_with(b"--") {
                    return children;
                }
                start = Some(next);
            }
            at = next;
        }
        if let Some(start) = start {
            children.push(Entity::parse(&body[start..]));
        }
        children
    }

    fn attached_message(&self) -> Option<Entity<'a>> {
        let (kind, subtype, _) = self.content_type();
        (kind == "MESSAGE" && subtype == "RFC822").then(|| Entity::parse(self.body))
    }

    /// The part with this number, such as `[2, 1]`.
    pub(crate) fn part(self, numbers: &[u32]) -> Option<Entity<'a>> {
        let mut entity = self;
        let mut message = true;
        for &number in numbers {
            if !message && let Some(inner) = entity.attached_message() {
                entity = inner;
                message = true;
            }
            let children = entity.children();
            if !children.is_empty() {
                entity = *children.get((number as usize).checked_sub(1)?)?;
            } else if !message || number != 1 {
                return None;
            }
            message = false;
        }
        Some(entity)
    }

    /// The message carried by this part, for `[n.HEADER]` and `[n.TEXT]`.
    pub(crate) fn inner(&self) -> Option<Entity<'a>> {
        self.attached_message()
    }

    pub(crate) fn structure(&self) -> Vec<u8> {
        let (kind, subtype, parameters) = self.content_type();
        let disposition = match self.field("Content-Disposition") {
            Some(field) => {
                let parsed = value(&field);
                let mut out = b"(".to_vec();
                out.extend(string(&parsed.value.to_ascii_uppercase()));
                out.push(b' ');
                out.extend(parameter_list(&parsed.parameters));
                out.push(b')');
                out
            }
            None => b"NIL".to_vec(),
        };
        let mut out = b"(".to_vec();
        if kind == "MULTIPART" {
            let mut children = self.children();
            if children.is_empty() {
                children.push(Entity::parse(b""));
            }
            for child in children {
                out.extend(child.structure());
            }
            out.push(b' ');
            out.extend(string(subtype.as_bytes()));
            out.push(b' ');
            out.extend(parameter_list(&parameters));
            out.push(b' ');
            out.extend(disposition);
            out.extend_from_slice(b" NIL NIL)");
            return out;
        }
        let encoding = self
            .field("Content-Transfer-Encoding")
            .map_or_else(|| b"7BIT".to_vec(), |field| field.to_ascii_uppercase());
        out.extend(string(kind.as_bytes()));
        out.push(b' ');
        out.extend(string(subtype.as_bytes()));
        out.push(b' ');
        out.extend(parameter_list(&parameters));
        for name in ["Content-ID", "Content-Description"] {
            out.push(b' ');
            out.extend(nstring(self.field(name).as_deref()));
        }
        out.push(b' ');
        out.extend(string(&encoding));
        out.extend(format!(" {}", self.body.len()).into_bytes());
        let lines = self.body.iter().filter(|&&byte| byte == b'\n').count();
        if let Some(inner) = self.attached_message() {
            out.extend_from_slice(b" (NIL ");
            out.extend(nstring(inner.field("Subject").as_deref()));
            out.extend_from_slice(b" NIL NIL NIL NIL NIL NIL NIL NIL) ");
            out.extend(inner.structure());
            out.extend(format!(" {lines}").into_bytes());
        } else if kind == "TEXT" {
            out.extend(format!(" {lines}").into_bytes());
        }
        out.extend_from_slice(b" NIL ");
        out.extend(disposition);
        out.extend_from_slice(b" NIL NIL)");
        out
    }
}

/// Splits `text/plain; charset="utf-8"` into the value and its parameters.
fn value(field: &[u8]) -> Value {
    let mut pieces = vec![Vec::new()];
    let (mut quoted, mut escaped) = (false, false);
    for &byte in field {
        let last = pieces.len() - 1;
        if escaped {
            pieces[last].push(byte);
            escaped = false;
        } else if quoted && byte == b'\\' {
            escaped = true;
        } else if byte == b'"' {
            quoted = !quoted;
        } else if byte == b';' && !quoted {
            pieces.push(Vec::new());
        } else {
            pieces[last].push(byte);
        }
    }
    let mut pieces = pieces.into_iter();
    Value {
        value: pieces.next().unwrap_or_default().trim_ascii().to_vec(),
        parameters: pieces
            .filter_map(|piece| {
                let equals = piece.iter().position(|&byte| byte == b'=')?;
                Some((
                    piece[..equals].trim_ascii().to_vec(),
                    piece[equals + 1..].trim_ascii().to_vec(),
                ))
            })
            .collect(),
    }
}

fn parameter_list(parameters: &[(Vec<u8>, Vec<u8>)]) -> Vec<u8> {
    if parameters.is_empty() {
        return b"NIL".to_vec();
    }
    let pairs: Vec<Vec<u8>> = parameters
        .iter()
        .flat_map(|(name, value)| [string(&name.to_ascii_uppercase()), string(value)])
        .collect();
    [b"(".to_vec(), pairs.join(&b' '), b")".to_vec()].concat()
}

/// A quoted string, or a literal for what cannot be quoted.
pub(crate) fn string(value: &[u8]) -> Vec<u8> {
    if value.iter().any(|&byte| !(b' '..=b'~').contains(&byte)) {
        return literal(value);
    }
    let mut out = b"\"".to_vec();
    for &byte in value {
        if matches!(byte, b'"' | b'\\') {
            out.push(b'\\');
        }
        out.push(byte);
    }
    out.push(b'"');
    out
}

pub(crate) fn literal(value: &[u8]) -> Vec<u8> {
    let mut out = format!("{{{}}}\r\n", value.len()).into_bytes();
    out.extend_from_slice(value);
    out
}

fn nstring(value: Option<&[u8]>) -> Vec<u8> {
    value.map_or_else(|| b"NIL".to_vec(), string)
}
