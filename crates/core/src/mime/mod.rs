//! What one mail says, decoded from what a synchronization downloads. Nothing here touches the
//! network or the database, and everything that comes in is untrusted.

mod body;
mod charset;
pub mod compose;
mod fields;
mod header;
mod html;
mod raw;

pub use body::{Body, BodyPlan, PartData, PlannedPart};
pub use header::{HEADER_FIELDS, Header, parse_header};
pub(crate) use raw::parse_whole_message;
pub use raw::{RawMessage, parse_raw_message};

/// Encoded bytes of one text part that are decoded; a larger one is cut. Mail services accept
/// messages of a few tens of megabytes, and text that long is not written by a person.
pub const MAX_PART_BYTES: usize = 8 * 1024 * 1024;

/// Bytes of indexed text, and separately of stored HTML, per message, so that one mail cannot
/// bloat the database and its search index.
pub const MAX_BODY_BYTES: usize = 8 * 1024 * 1024;

/// Bytes of a message with a damaged structure that are read.
pub const MAX_RAW_BYTES: usize = 1024 * 1024;

/// What could not be read in full. The message is still usable.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Problems {
    /// Content is shorter than the server said it is.
    pub truncated: bool,
    /// A text part was not supplied.
    pub missing: bool,
    /// A transfer encoding or a charset was unknown or broken, so some text may be wrong.
    pub decoding: bool,
    /// Something was cut or left out because it is over a size or count limit.
    pub limit: bool,
}

impl Problems {
    pub fn any(self) -> bool {
        self.truncated || self.missing || self.decoding || self.limit
    }

    pub fn merge(&mut self, other: Self) {
        self.truncated |= other.truncated;
        self.missing |= other.missing;
        self.decoding |= other.decoding;
        self.limit |= other.limit;
    }
}

// why: SQLite functions and many readers treat NUL as the end of a text
fn without_nul(text: String) -> String {
    if text.contains('\0') {
        text.replace('\0', "\u{FFFD}")
    } else {
        text
    }
}

#[cfg(test)]
mod tests;
