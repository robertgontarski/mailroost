//! Whether the draft on the server still says what the stored message says, which is all that an
//! agent can have read.

use crate::db::messages::Message;
use crate::mime::{parse_header, parse_whole_message};

/// Reads `content` the way synchronization read the stored message and compares everything a person
/// can see or a new version carries over. What cannot be read in full is not the same.
pub(super) fn same(content: &[u8], stored: &Message) -> bool {
    let header = parse_header(content);
    let read = parse_whole_message(content);
    // why: a server and our parser may give the end of a text part different line breaks
    let text = |text: &str| text.replace("\r\n", "\n").trim_end_matches('\n').to_owned();
    !header.problems.limit
        && !read.body.problems.any()
        && read.attachments.is_empty()
        && header.subject == stored.text.subject
        && header.addresses == stored.addresses
        && header.message_id == stored.message_id
        && header.in_reply_to == stored.in_reply_to
        && header.references == stored.references
        && header.sent_date == stored.sent_date
        && text(&read.body.text) == text(&stored.text.body)
        && read.body.html.as_deref().map(text) == stored.html.as_deref().map(text)
}
