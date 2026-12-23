//! `mcp`: the MCP server, on the real standard input and output, as the protocol needs streams that
//! can be awaited.

use crate::failure::Failure;
use crate::{Context, Exit};

pub(crate) fn run(context: &Context<'_>) -> Result<Exit, Failure> {
    mailroost_mcp::run(context.data_dir)
        .map_err(|error| Failure::new(Exit::Failure, error.to_string()))?;
    Ok(Exit::Success)
}
