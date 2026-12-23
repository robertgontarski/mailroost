//! A header block split into its fields, so that only the wanted ones reach the parser and no
//! flood of other fields can push them past a parser limit.

use mail_parser::{Message, MessageParser};

use super::charset;

/// Far above an honest field; a list of about a thousand recipients still fits.
const MAX_FIELD_BYTES: usize = 64 * 1024;

#[derive(Default)]
pub(super) struct Fields {
    block: Vec<u8>,
    taken: Vec<&'static str>,
    pub(super) cut: bool,
}

impl Fields {
    /// The first occurrence of each wanted field, up to the blank line that ends the block. A
    /// field with raw 8-bit bytes is turned into UTF-8 here, on its own.
    pub(super) fn select(block: &[u8], wanted: &[&'static str]) -> Self {
        let mut selected = Self::default();
        let mut start = 0;
        let mut at = 0;
        while at < block.len() {
            let line_end = block[at..]
                .iter()
                .position(|&b| b == b'\n')
                .map_or(block.len(), |found| at + found + 1);
            at = line_end;
            if matches!(block.get(at), Some(b' ' | b'\t')) {
                continue;
            }
            let field = &block[start..at];
            start = at;
            if field == b"\n" || field == b"\r\n" {
                break;
            }
            selected.take(field, wanted);
        }
        selected
    }

    fn take(&mut self, field: &[u8], wanted: &[&'static str]) {
        let Some(colon) = field.iter().position(|&b| b == b':') else {
            return;
        };
        let name = field[..colon].trim_ascii();
        let Some(&name_wanted) = wanted
            .iter()
            .find(|wanted| name.eq_ignore_ascii_case(wanted.as_bytes()))
        else {
            return;
        };
        if self.taken.contains(&name_wanted) {
            return;
        }
        self.taken.push(name_wanted);
        let mut value = field[colon + 1..].trim_ascii_end();
        if value.len() > MAX_FIELD_BYTES {
            value = &value[..MAX_FIELD_BYTES];
            self.cut = true;
        }
        self.push(name_wanted, value);
    }

    /// Adds a field that the block did not have.
    pub(super) fn push(&mut self, name: &str, value: &[u8]) {
        let recoded;
        let value = match std::str::from_utf8(value) {
            Ok(_) => value,
            Err(_) => {
                recoded = charset::guess(value).0;
                recoded.as_bytes()
            }
        };
        self.block.extend_from_slice(name.as_bytes());
        self.block.push(b':');
        self.block.extend_from_slice(value);
        self.block.extend_from_slice(b"\r\n");
    }

    pub(super) fn has(&self, name: &str) -> bool {
        self.taken.contains(&name)
    }

    /// The fields and `body` as one message.
    pub(super) fn with_body(&self, body: &[u8]) -> Vec<u8> {
        let mut message = Vec::with_capacity(self.block.len() + 2 + body.len());
        message.extend_from_slice(&self.block);
        message.extend_from_slice(b"\r\n");
        message.extend_from_slice(body);
        message
    }
}

/// A parser that opens nothing nested.
pub(super) fn flat_parser() -> MessageParser {
    MessageParser::new()
        .max_depth(1)
        .max_parts(1)
        .max_encoded_nesting(0)
}

pub(super) fn headers_of(message: &[u8]) -> Option<Message<'_>> {
    flat_parser().parse_headers(message)
}
