//! What `search` and `read` share: shown dates and the writing of JSON.

use std::fmt::Write as _;
use std::io::Write;

use serde::Serialize;

use crate::Exit;
use crate::failure::Failure;
use crate::terminal;

/// A date of the JSON output, `YYYY-MM-DDTHH:MM:SSZ`, as it is shown to a person.
pub(crate) fn shown_date(date: Option<&str>) -> String {
    match date.and_then(|date| Some((date.get(..10)?, date.get(11..16)?))) {
        Some((day, time)) => format!("{day} {time} UTC"),
        None => "no date".to_owned(),
    }
}

/// Writes `value` as JSON in which nothing can act on a terminal, and nothing is lost either.
pub(crate) fn json(out: &mut dyn Write, value: &impl Serialize) -> Result<(), Failure> {
    let json = serde_json::to_string_pretty(value)
        .map_err(|_| Failure::new(Exit::Failure, "cannot write the result as JSON"))?;
    writeln!(out, "{}", escaped(&json))?;
    Ok(())
}

// why: serde_json escapes only what JSON requires, which leaves DEL, the C1 controls and the bidi
// characters as they are. Outside strings the text holds none of them but its own line breaks.
fn escaped(json: &str) -> String {
    let mut escaped = String::with_capacity(json.len());
    for c in json.chars() {
        if c != '\n' && terminal::fakes_output(c) {
            for unit in c.encode_utf16(&mut [0; 2]) {
                // why: writing into a String cannot fail
                let _ = write!(escaped, "\\u{unit:04x}");
            }
        } else {
            escaped.push(c);
        }
    }
    escaped
}
