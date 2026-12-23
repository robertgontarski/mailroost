//! The parts of one client command.

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Token {
    /// Brackets belong to their atom, as in `BODY.PEEK[HEADER.FIELDS (DATE)]<0.10>`.
    Atom(String),
    String(Vec<u8>),
    Open,
    Close,
}

impl Token {
    pub(crate) fn text(&self) -> String {
        match self {
            Self::Atom(atom) => atom.clone(),
            Self::String(bytes) => String::from_utf8_lossy(bytes).into_owned(),
            Self::Open => "(".to_owned(),
            Self::Close => ")".to_owned(),
        }
    }
}

/// Splits a command whose literals are still in place as `{length}CRLF` and their bytes.
pub(crate) fn tokens(input: &[u8]) -> Vec<Token> {
    let mut tokens = Vec::new();
    let mut at = 0;
    while at < input.len() {
        match input[at] {
            b' ' | b'\r' | b'\n' => at += 1,
            b'(' => {
                tokens.push(Token::Open);
                at += 1;
            }
            b')' => {
                tokens.push(Token::Close);
                at += 1;
            }
            b'"' => {
                let mut text = Vec::new();
                at += 1;
                while at < input.len() && input[at] != b'"' {
                    if input[at] == b'\\' {
                        at += 1;
                    }
                    text.extend(input.get(at));
                    at += 1;
                }
                at += 1;
                tokens.push(Token::String(text));
            }
            b'{' => {
                let end = input[at..]
                    .iter()
                    .position(|&byte| byte == b'\n')
                    .map_or(input.len(), |found| at + found + 1);
                let length = literal_length(&input[at..end]).unwrap_or(0);
                let last = end.saturating_add(length).min(input.len());
                tokens.push(Token::String(input[end..last].to_vec()));
                at = last;
            }
            _ => {
                let start = at;
                let mut brackets = 0usize;
                while at < input.len() {
                    match input[at] {
                        b'[' => brackets += 1,
                        b']' => brackets = brackets.saturating_sub(1),
                        b' ' | b'(' | b')' | b'\r' | b'\n' if brackets == 0 => break,
                        _ => {}
                    }
                    at += 1;
                }
                tokens.push(Token::Atom(
                    String::from_utf8_lossy(&input[start..at]).into_owned(),
                ));
            }
        }
    }
    tokens
}

/// The length announced by a line that ends in `{length}` and an optional CRLF.
pub(crate) fn literal_length(line: &[u8]) -> Option<usize> {
    let line = line.trim_ascii_end().strip_suffix(b"}")?;
    let open = line.iter().rposition(|&byte| byte == b'{')?;
    let digits = line[open + 1..]
        .strip_suffix(b"+")
        .unwrap_or(&line[open + 1..]);
    std::str::from_utf8(digits).ok()?.parse().ok()
}

/// Whether `value` belongs to a sequence set such as `1,3:5,9:*`, where `*` is `largest`.
pub(crate) fn in_set(set: &str, value: u32, largest: u32) -> bool {
    let number = |text: &str| match text {
        "*" => Some(largest),
        _ => text.parse().ok(),
    };
    set.split(',').any(|range| {
        let (first, last) = range.split_once(':').unwrap_or((range, range));
        match (number(first), number(last)) {
            (Some(first), Some(last)) => (first.min(last)..=first.max(last)).contains(&value),
            _ => false,
        }
    })
}
