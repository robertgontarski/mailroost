//! The one place that makes text safe to print. Everything from a mail or a server, and every name,
//! goes through it before it reaches a terminal.

use mailroost_daemon::protocol::fakes_output;

/// Text that has to stay on one line, such as a subject or a name.
pub(crate) fn line(text: &str) -> String {
    text.chars()
        .filter_map(|c| match c {
            '\n' | '\r' | '\t' | '\u{2028}' | '\u{2029}' => Some(' '),
            c => (!fakes_output(c)).then_some(c),
        })
        .collect()
}

/// Text of several lines, such as a body; keeps line breaks and tabs.
pub(crate) fn block(text: &str) -> String {
    // why: a lone carriage return would let later text overwrite the start of a line
    text.replace("\r\n", "\n")
        .chars()
        .filter_map(|c| match c {
            '\n' | '\t' => Some(c),
            '\r' | '\u{2028}' | '\u{2029}' => Some('\n'),
            c => (!fakes_output(c)).then_some(c),
        })
        .collect()
}
