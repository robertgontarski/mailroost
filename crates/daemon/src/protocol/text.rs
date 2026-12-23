//! Characters that must not reach a reader as they are, in the JSON that the command line prints
//! and the MCP server returns.

use std::fmt::Write as _;

pub use mailroost_core::text::fakes_output;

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
