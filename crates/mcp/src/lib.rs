//! The MCP server of Mailroost. It reads mail and writes drafts for a model through the daemon, in
//! the agent role, so the daemon alone decides which accounts it sees. Nothing here sends mail.
//!
//! Standard output carries the protocol and nothing else, and there is no logger.

mod arguments;
mod call;
mod draft;
mod page;
mod result;
mod tools;

use std::error::Error;
use std::fmt;
use std::io::{self, Write as _};
use std::panic;
use std::path::{Path, PathBuf};

use mailroost_daemon::protocol::socket_path;
use rmcp::model::{
    CallToolRequestParams, CallToolResponse, Implementation, ListToolsResult,
    PaginatedRequestParams, ServerCapabilities, ServerConfig,
};
use rmcp::service::{RequestContext, ServerInitializeError};
use rmcp::{ErrorData, RoleServer, ServerHandler, ServiceExt as _};
use tokio::io::{AsyncRead, AsyncWrite};

/// Why the server ended before its input did.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ServeError {
    Start(io::ErrorKind),
    /// The client did not open the session as the protocol asks.
    Initialize,
    Stopped,
}

impl fmt::Display for ServeError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Start(kind) => write!(f, "cannot start the MCP server: {kind}"),
            Self::Initialize => f.write_str("the MCP client did not initialize the session"),
            Self::Stopped => f.write_str("the MCP server stopped unexpectedly"),
        }
    }
}

impl Error for ServeError {}

/// Serves on the standard input and output of the process until the input ends, for the daemon of
/// `data_dir`, which does not have to run yet.
///
/// It replaces the panic hook of the process.
pub fn run(data_dir: &Path) -> Result<(), ServeError> {
    // why: the message of a panic can quote what was being worked on, and clients keep the errors
    // of a server in their logs
    panic::set_hook(Box::new(|info| {
        let (file, line) = info
            .location()
            .map_or(("", 0), |location| (location.file(), location.line()));
        // why: there is nowhere to report a stream that cannot be written
        let _ = writeln!(io::stderr(), "panic at {file}:{line}");
    }));
    let runtime = tokio::runtime::Builder::new_current_thread()
        // why: rmcp starts timers, and a runtime without them panics after `initialize`
        .enable_all()
        .build()
        .map_err(|error| ServeError::Start(error.kind()))?;
    let (input, output) = rmcp::transport::stdio();
    let served = runtime.block_on(serve(data_dir, input, output));
    // why: a read of the standard input that is under way cannot be cancelled
    runtime.shutdown_background();
    served
}

/// [`run`] on any streams, inside a tokio runtime with timers and IO.
pub async fn serve<R, W>(data_dir: &Path, input: R, output: W) -> Result<(), ServeError>
where
    R: AsyncRead + Send + Unpin + 'static,
    W: AsyncWrite + Send + Unpin + 'static,
{
    let server = Server {
        socket: socket_path(data_dir),
    };
    let service = match server.serve((input, output)).await {
        Ok(service) => service,
        // why: the input ended before a session was opened, which is an end like any other
        Err(ServerInitializeError::ConnectionClosed(_)) => return Ok(()),
        Err(_) => return Err(ServeError::Initialize),
    };
    service.waiting().await.map_err(|_| ServeError::Stopped)?;
    Ok(())
}

struct Server {
    socket: PathBuf,
}

impl ServerHandler for Server {
    fn get_info(&self) -> ServerConfig {
        ServerConfig::new(ServerCapabilities::builder().enable_tools().build())
            .with_server_info(Implementation::new("mailroost", env!("CARGO_PKG_VERSION")))
            .with_instructions(tools::INSTRUCTIONS)
    }

    async fn list_tools(
        &self,
        _request: Option<PaginatedRequestParams>,
        _context: RequestContext<RoleServer>,
    ) -> Result<ListToolsResult, ErrorData> {
        Ok(ListToolsResult::with_all_items(tools::list()))
    }

    async fn call_tool(
        &self,
        request: CallToolRequestParams,
        _context: RequestContext<RoleServer>,
    ) -> Result<CallToolResponse, ErrorData> {
        let tool = tools::Tool::named(&request.name)
            .ok_or_else(|| ErrorData::invalid_params("there is no tool with this name", None))?;
        let arguments = request.arguments.unwrap_or_default();
        Ok(call::answer(&self.socket, tool, arguments).await.into())
    }
}
