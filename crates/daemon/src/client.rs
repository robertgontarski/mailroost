//! The client of the daemon.

use std::error::Error;
use std::fmt;
use std::io;
use std::path::Path;

use tokio::net::UnixStream;
use tokio::net::unix::{OwnedReadHalf, OwnedWriteHalf};

use crate::protocol::wire::{
    self, Hello, LineReader, MAX_REQUEST_BYTES, MAX_RESPONSE_BYTES, Welcome, WireError,
};
use crate::protocol::{Failure, Request, Response, Role, VERSION};

/// Replaces a running daemon with the installed program.
pub const RESTART_COMMAND: &str = "mailroost daemon install";

/// Why there is no answer. Its `Debug` leaves out the message of a failure.
#[derive(Clone, PartialEq, Eq)]
pub enum ClientError {
    /// Nothing listens on the socket.
    NotRunning,
    /// The daemon speaks another version of the protocol.
    Version {
        daemon: u32,
    },
    Connect(io::ErrorKind),
    /// The connection failed after it was made.
    Wire(WireError),
    /// The daemon could not do what was asked. The connection can be used again.
    Failed(Failure),
}

impl fmt::Display for ClientError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NotRunning => write!(
                f,
                "the Mailroost daemon is not running; start it with `{RESTART_COMMAND}`"
            ),
            Self::Version { daemon } => write!(
                f,
                "the running daemon speaks protocol version {daemon} and this program version \
                 {VERSION}; restart the daemon with `{RESTART_COMMAND}`"
            ),
            Self::Connect(kind) => write!(f, "cannot connect to the daemon: {kind}"),
            Self::Wire(WireError::Io(kind)) => write!(f, "cannot talk to the daemon: {kind}"),
            Self::Wire(WireError::Closed) => f.write_str("the daemon closed the connection"),
            Self::Wire(WireError::TooLong) => {
                f.write_str("a message to or from the daemon is too long")
            }
            Self::Wire(WireError::Malformed) => f.write_str("the daemon's answer cannot be read"),
            Self::Wire(WireError::Version(daemon)) => Self::Version { daemon: *daemon }.fmt(f),
            Self::Failed(failure) => f.write_str(&failure.message),
        }
    }
}

impl fmt::Debug for ClientError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NotRunning => f.write_str("NotRunning"),
            Self::Version { daemon } => write!(f, "Version({daemon})"),
            Self::Connect(kind) => write!(f, "Connect({kind:?})"),
            Self::Wire(error) => write!(f, "Wire({error:?})"),
            Self::Failed(failure) => write!(f, "Failed({:?})", failure.kind),
        }
    }
}

impl Error for ClientError {}

impl From<WireError> for ClientError {
    fn from(error: WireError) -> Self {
        Self::Wire(error)
    }
}

/// One connection to the daemon. Dropping it cancels the request that is running.
///
/// After an error other than [`ClientError::Failed`] the connection is of no more use.
pub struct Client {
    reader: LineReader<OwnedReadHalf>,
    writer: OwnedWriteHalf,
}

impl Client {
    /// Connects and exchanges the versions.
    pub async fn connect(socket: &Path, role: Role) -> Result<Self, ClientError> {
        let stream = UnixStream::connect(socket)
            .await
            .map_err(|error| match error.kind() {
                // why: a daemon that was killed leaves its socket file, which refuses
                io::ErrorKind::NotFound | io::ErrorKind::ConnectionRefused => {
                    ClientError::NotRunning
                }
                kind => ClientError::Connect(kind),
            })?;
        let (reader, writer) = stream.into_split();
        let mut client = Self {
            reader: LineReader::new(reader, MAX_RESPONSE_BYTES),
            writer,
        };
        let hello = Hello {
            version: VERSION,
            role,
        };
        wire::write(&mut client.writer, &hello, MAX_REQUEST_BYTES).await?;
        let welcome: Welcome = client.reader.read().await?.ok_or(WireError::Closed)?;
        if welcome.version != VERSION {
            return Err(ClientError::Version {
                daemon: welcome.version,
            });
        }
        Ok(client)
    }

    /// Sends a request; [`Self::receive`] reads its answers.
    pub async fn send(&mut self, request: &Request) -> Result<(), ClientError> {
        wire::write(&mut self.writer, request, MAX_REQUEST_BYTES).await?;
        Ok(())
    }

    /// The next response. [`Response::Failed`] comes back as [`ClientError::Failed`].
    pub async fn receive(&mut self) -> Result<Response, ClientError> {
        match self.reader.read().await?.ok_or(WireError::Closed)? {
            Response::Failed(failure) => Err(ClientError::Failed(failure)),
            response => Ok(response),
        }
    }

    /// [`Self::send`] and [`Self::receive`], for a request with a single answer.
    pub async fn call(&mut self, request: &Request) -> Result<Response, ClientError> {
        self.send(request).await?;
        self.receive().await
    }
}
