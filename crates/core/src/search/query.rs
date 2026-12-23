//! Turns what the user typed into an FTS5 expression in which every word is a quoted string, so
//! nothing typed is read as an operator, a column name or a wildcard.

/// Shorter words are matched whole; a stem of three letters would match far too much.
const MIN_PREFIX_LETTERS: usize = 5;

const VOWELS: [char; 9] = ['a', 'ą', 'e', 'ę', 'i', 'o', 'ó', 'u', 'y'];

/// All words and phrases of `text`, each of which has to match. `None` when the text holds neither
/// a letter nor a digit. The text has to be folded like the indexed one already.
pub(super) fn match_expression(text: &str) -> Option<String> {
    // why: FTS5 reads the expression up to the first NUL, which would cut a quoted string open
    let text = text.replace(char::is_control, " ");
    let mut terms = Vec::new();
    // why: every second piece is inside quotes; a quote that is never closed runs to the end
    for (index, piece) in text.split('"').enumerate() {
        if index % 2 == 0 {
            terms.extend(piece.split_whitespace().filter_map(word));
        } else {
            terms.extend(phrase(piece));
        }
    }
    (!terms.is_empty()).then(|| terms.join(" "))
}

/// The words between quotes, matched as written and next to each other.
fn phrase(text: &str) -> Option<String> {
    // why: a string without a single token matches nothing and would empty the whole result
    text.contains(char::is_alphanumeric).then(|| quoted(text))
}

/// A word typed without quotes. What the index splits, such as `e-faktura` or an address, stays
/// together as a phrase.
fn word(text: &str) -> Option<String> {
    let text = text.trim_end_matches(|c| !is_part_of_token(c));
    if !text.contains(char::is_alphanumeric) {
        return None;
    }
    // why: an address names one mailbox, so its last part is not an inflected word
    if text.contains('@') {
        return Some(quoted(text));
    }
    Some(match stem(text) {
        Some(stem) => format!("{} *", quoted(stem)),
        None => quoted(text),
    })
}

/// `text` without the final vowel of its last token, when that token is a long enough word to be
/// matched as the start of one. Numbers and codes are never shortened.
fn stem(text: &str) -> Option<&str> {
    let last = text.rsplit(|c| !is_part_of_token(c)).next()?;
    let mut letters = last.char_indices().filter(|&(_, c)| !is_combining_mark(c));
    if !letters.clone().all(|(_, c)| c.is_alphabetic())
        || letters.clone().count() < MIN_PREFIX_LETTERS
    {
        return None;
    }
    let (at, letter) = letters.next_back()?;
    if letter.to_lowercase().any(|c| VOWELS.contains(&c)) {
        Some(&text[..text.len() - last.len() + at])
    } else {
        Some(text)
    }
}

fn quoted(text: &str) -> String {
    format!("\"{}\"", text.replace('"', "\"\""))
}

fn is_part_of_token(c: char) -> bool {
    c.is_alphanumeric() || is_combining_mark(c)
}

/// An accent typed as a character of its own; the tokenizer drops it.
fn is_combining_mark(c: char) -> bool {
    ('\u{0300}'..='\u{036f}').contains(&c)
}
