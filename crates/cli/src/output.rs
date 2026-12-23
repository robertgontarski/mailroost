//! What `search` and `read` share: shown dates and the writing of JSON.

use std::io::Write;

use mailroost_daemon::protocol::escape_json;
use serde::Serialize;

use crate::Exit;
use crate::failure::Failure;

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
    writeln!(out, "{}", escape_json(&json))?;
    Ok(())
}
