//! The text of a result: compact JSON of at most [`LIMIT`] characters, escapes included.

use mailroost_daemon::protocol::escape_json;
use rmcp::model::{CallToolResult, ContentBlock};
use serde::Serialize;

/// The most characters of the text of one result.
pub(crate) const LIMIT: usize = 40_000;

/// The JSON of `value`; `None` when it is longer than [`LIMIT`].
pub(crate) fn fitting(value: &impl Serialize) -> Result<Option<String>, String> {
    let json = serde_json::to_string(value).map_err(|_| "cannot write the result".to_owned())?;
    // why: the same characters are escaped as in the JSON of the command line
    let text = escape_json(&json);
    Ok((text.chars().count() <= LIMIT).then_some(text))
}

pub(crate) fn tool_result(answer: Result<String, String>) -> CallToolResult {
    match answer {
        Ok(text) => CallToolResult::success(vec![ContentBlock::text(text)]),
        Err(sentence) => CallToolResult::error(vec![ContentBlock::text(sentence)]),
    }
}

pub(crate) fn too_large() -> String {
    "the result is too large to return".to_owned()
}
