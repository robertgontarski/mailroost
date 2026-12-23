//! HTML to the text that gets indexed and shown. The converter of `mail-parser` loses the whole
//! body of a page without `</head>` and everything between `<` and `>` in `a < b and c > d`, so
//! only its entity decoding is used. Every byte is passed once.

use mail_parser::add_html_token;

/// Longer than any named or numeric entity.
const MAX_ENTITY: usize = 32;

pub(super) fn to_text(html: &str) -> String {
    let mut out = Text::default();
    let mut rest = html;
    while let Some(special) = rest.find(['<', '&']) {
        out.run(&rest[..special]);
        rest = &rest[special..];
        rest = if rest.starts_with('&') {
            out.entity(rest)
        } else {
            out.markup(rest)
        };
    }
    out.run(rest);
    let kept = out.written.trim_end().len();
    out.written.truncate(kept);
    out.written
}

#[derive(Default)]
struct Text {
    written: String,
    space: bool,
    preformatted: usize,
}

impl Text {
    fn run(&mut self, text: &str) {
        for c in text.chars() {
            self.push(c);
        }
    }

    fn push(&mut self, c: char) {
        if c == '\n' && self.preformatted > 0 {
            self.line_break();
        } else if c.is_ascii_whitespace() {
            self.space = true;
        } else {
            if self.space && !self.written.is_empty() && !self.written.ends_with('\n') {
                self.written.push(' ');
            }
            self.space = false;
            self.written.push(c);
        }
    }

    /// Ends the line; a second call leaves one blank line.
    fn line_break(&mut self) {
        self.space = false;
        if !self.written.is_empty() && !self.written.ends_with("\n\n") {
            self.written.push('\n');
        }
    }

    fn end_line(&mut self) {
        if !self.written.ends_with('\n') {
            self.line_break();
        }
        self.space = false;
    }

    /// `rest` starts with `&`; returns what follows the part taken.
    fn entity<'a>(&mut self, rest: &'a str) -> &'a str {
        let name = rest[1..]
            .bytes()
            .take(MAX_ENTITY)
            .take_while(|b| b.is_ascii_alphanumeric() || *b == b'#')
            .count();
        let end = name + 1;
        if name == 0 || rest.as_bytes().get(end) != Some(&b';') {
            self.push('&');
            return &rest[1..];
        }
        let mut decoded = String::new();
        add_html_token(&mut decoded, &rest.as_bytes()[..=end], false);
        self.run(&decoded);
        &rest[end + 1..]
    }

    /// `rest` starts with `<`; returns what follows the part taken.
    fn markup<'a>(&mut self, rest: &'a str) -> &'a str {
        let after = &rest[1..];
        if let Some(comment) = after.strip_prefix("!--") {
            // why: `<!-->` is a complete comment, so the search starts at the opening dashes
            let from_dashes = &after[1..];
            return from_dashes
                .find("-->")
                .map_or(&comment[comment.len()..], |at| &from_dashes[at + 3..]);
        }
        let closing = after.starts_with('/');
        let named = if closing { &after[1..] } else { after };
        if !named.starts_with(|c: char| c.is_ascii_alphabetic()) {
            if closing || after.starts_with(['!', '?']) {
                return after.find('>').map_or("", |at| &after[at + 1..]);
            }
            self.push('<');
            return after;
        }
        let length = named
            .bytes()
            .take_while(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b':'))
            .count();
        let name = named[..length].to_ascii_lowercase();
        let Some((self_closing, following)) = tag_end(&named[length..]) else {
            return "";
        };
        match name.as_str() {
            "script" | "style" | "title" | "template" if !closing && !self_closing => {
                return skip_element(following, &name);
            }
            "br" => self.line_break(),
            "td" | "th" => self.space = true,
            "pre" => {
                self.end_line();
                self.preformatted = if closing {
                    self.preformatted.saturating_sub(1)
                } else {
                    self.preformatted + 1
                };
            }
            "address" | "article" | "aside" | "blockquote" | "body" | "caption" | "center"
            | "dd" | "details" | "div" | "dl" | "dt" | "fieldset" | "figcaption" | "figure"
            | "footer" | "form" | "h1" | "h2" | "h3" | "h4" | "h5" | "h6" | "header" | "hr"
            | "li" | "main" | "nav" | "ol" | "p" | "section" | "summary" | "table" | "tr"
            | "ul" => {
                self.end_line();
            }
            _ => {}
        }
        following
    }
}

/// Whether the tag closes itself, and what follows its `>`. A `>` inside a quoted value does not
/// end it. `None` for a tag that never ends.
fn tag_end(attributes: &str) -> Option<(bool, &str)> {
    let bytes = attributes.as_bytes();
    let mut at = 0;
    while at < bytes.len() {
        match bytes[at] {
            b'>' => return Some((at > 0 && bytes[at - 1] == b'/', &attributes[at + 1..])),
            b'=' => {
                at += 1;
                while bytes.get(at).is_some_and(u8::is_ascii_whitespace) {
                    at += 1;
                }
                if let Some(&quote @ (b'"' | b'\'')) = bytes.get(at) {
                    at += 1 + bytes[at + 1..].iter().position(|&b| b == quote)? + 1;
                }
            }
            _ => at += 1,
        }
    }
    None
}

/// What follows the closing tag of an element whose content is not text.
fn skip_element<'a>(content: &'a str, name: &str) -> &'a str {
    let mut rest = content;
    while let Some(at) = rest.find("</") {
        rest = &rest[at + 2..];
        let bytes = rest.as_bytes();
        let closes = bytes
            .get(..name.len())
            .is_some_and(|found| found.eq_ignore_ascii_case(name.as_bytes()))
            && !bytes.get(name.len()).is_some_and(u8::is_ascii_alphanumeric);
        if closes {
            return rest.find('>').map_or("", |end| &rest[end + 1..]);
        }
    }
    ""
}
