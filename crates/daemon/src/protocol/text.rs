//! Characters that must not reach a reader as they are, in the JSON that the command line prints
//! and the MCP server returns.

use std::fmt::Write as _;

/// Control characters, characters that reverse the writing direction, and invisible ones.
pub fn fakes_output(c: char) -> bool {
    c.is_control()
        || matches!(c,
            '\u{00ad}' | '\u{034f}' | '\u{061c}' | '\u{115f}' | '\u{1160}' | '\u{17b4}'
            | '\u{17b5}' | '\u{180b}'..='\u{180f}' | '\u{200b}'..='\u{200f}'
            | '\u{2028}'..='\u{202e}' | '\u{2060}'..='\u{206f}' | '\u{3164}' | '\u{feff}'
            | '\u{ffa0}' | '\u{fff0}'..='\u{fffb}' | '\u{110bd}' | '\u{13430}'..='\u{1343f}'
            | '\u{1bca0}'..='\u{1bca3}' | '\u{1d173}'..='\u{1d17a}' | '\u{e0000}'..='\u{e0fff}')
}

/// Writes every such character that serde_json left in `json` as an escape, so that nothing can
/// act on a reader and nothing is lost either. The line breaks between the values stay.
// why: serde_json escapes only what JSON requires, which leaves DEL, the C1 controls and the bidi
// characters as they are. Outside strings the text holds none of them but its own line breaks.
pub fn escape_json(json: &str) -> String {
    let mut escaped = String::with_capacity(json.len());
    for c in json.chars() {
        if c != '\n' && fakes_output(c) {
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
