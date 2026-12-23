//! The one place that makes text safe to print. Everything from a mail or a server, and every name,
//! goes through it before it reaches a terminal.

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

/// Control characters, characters that reverse the writing direction, and invisible ones.
pub(crate) fn fakes_output(c: char) -> bool {
    c.is_control()
        || matches!(c,
            '\u{00ad}' | '\u{034f}' | '\u{061c}' | '\u{115f}' | '\u{1160}' | '\u{17b4}'
            | '\u{17b5}' | '\u{180b}'..='\u{180f}' | '\u{200b}'..='\u{200f}'
            | '\u{2028}'..='\u{202e}' | '\u{2060}'..='\u{206f}' | '\u{3164}' | '\u{feff}'
            | '\u{ffa0}' | '\u{fff0}'..='\u{fffb}' | '\u{110bd}' | '\u{13430}'..='\u{1343f}'
            | '\u{1bca0}'..='\u{1bca3}' | '\u{1d173}'..='\u{1d17a}' | '\u{e0000}'..='\u{e0fff}')
}
