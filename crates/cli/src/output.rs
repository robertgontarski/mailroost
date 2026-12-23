//! What `search` and `read` share: dates and JSON.

use std::fmt::Write as _;
use std::io::Write;

use serde::Serialize;

use crate::Exit;
use crate::failure::Failure;
use crate::terminal;

/// The number agents check before they read the rest.
pub(crate) const SCHEMA: u32 = 1;

/// Date and time of day in UTC; `None` outside the years 0000 to 9999.
fn civil(seconds: i64) -> Option<(i64, i64, i64, i64, i64, i64)> {
    let days = seconds.div_euclid(86_400);
    let rest = seconds.rem_euclid(86_400);
    // why: days counted from 0000-03-01, so that the leap day ends a year
    let days = days.checked_add(719_468)?;
    let era = days.div_euclid(146_097);
    let day_of_era = days.rem_euclid(146_097);
    let year_of_era =
        (day_of_era - day_of_era / 1460 + day_of_era / 36_524 - day_of_era / 146_096) / 365;
    let day_of_year = day_of_era - (365 * year_of_era + year_of_era / 4 - year_of_era / 100);
    let shifted = (5 * day_of_year + 2) / 153;
    let day = day_of_year - (153 * shifted + 2) / 5 + 1;
    let month = if shifted < 10 {
        shifted + 3
    } else {
        shifted - 9
    };
    let year = era
        .checked_mul(400)?
        .checked_add(year_of_era + i64::from(month <= 2))?;
    (0..=9999)
        .contains(&year)
        .then_some((year, month, day, rest / 3600, rest / 60 % 60, rest % 60))
}

pub(crate) fn json_date(seconds: Option<i64>) -> Option<String> {
    let (year, month, day, hour, minute, second) = civil(seconds?)?;
    Some(format!(
        "{year:04}-{month:02}-{day:02}T{hour:02}:{minute:02}:{second:02}Z"
    ))
}

pub(crate) fn shown_date(seconds: Option<i64>) -> String {
    match seconds.and_then(civil) {
        Some((year, month, day, hour, minute, _)) => {
            format!("{year:04}-{month:02}-{day:02} {hour:02}:{minute:02} UTC")
        }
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
