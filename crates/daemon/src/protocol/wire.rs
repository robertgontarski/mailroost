//! Lines of JSON with a limit of their length, and the exchange of versions.

use std::io;

use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use tokio::io::{AsyncBufReadExt as _, AsyncRead, AsyncWrite, AsyncWriteExt as _, BufReader};

use super::{Role, VERSION};

/// The longest line the daemon reads.
pub const MAX_REQUEST_BYTES: usize = 8 * 1024 * 1024;

// why: a stored message holds at most 8 MiB of body, and its labels and attachment names come from
// one server response of at most 64 MiB; JSON writes a control character as six bytes
/// The longest line the client reads: enough for the largest message the database can hold.
pub const MAX_RESPONSE_BYTES: usize = 512 * 1024 * 1024;

// why: no variant holds what was read, or the error of serde_json, which can quote it
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WireError {
    Io(io::ErrorKind),
    /// The connection ended in the middle of a line, or before an answer that was due.
    Closed,
    /// A line is longer than the limit. The connection cannot be read any further.
    TooLong,
    /// A line is not the JSON that was expected.
    Malformed,
    /// The other side speaks this version of the protocol.
    Version(u32),
}

impl From<io::Error> for WireError {
    fn from(error: io::Error) -> Self {
        match error.kind() {
            io::ErrorKind::BrokenPipe | io::ErrorKind::ConnectionReset => Self::Closed,
            kind => Self::Io(kind),
        }
    }
}

/// Reads one value from each line.
pub struct LineReader<R> {
    inner: BufReader<R>,
    line: Vec<u8>,
    limit: usize,
}

impl<R: AsyncRead + Unpin> LineReader<R> {
    pub fn new(reader: R, limit: usize) -> Self {
        Self {
            inner: BufReader::new(reader),
            line: Vec::new(),
            limit,
        }
    }

    /// The next value; `None` when the connection is closed between two lines.
    ///
    /// Dropping the future loses nothing, so it can wait for the other side to close while
    /// something else runs.
    pub async fn read<T: DeserializeOwned>(&mut self) -> Result<Option<T>, WireError> {
        loop {
            let available = self.inner.fill_buf().await?;
            if available.is_empty() {
                return if self.line.is_empty() {
                    Ok(None)
                } else {
                    Err(WireError::Closed)
                };
            }
            let end = available.iter().position(|&byte| byte == b'\n');
            let part = &available[..end.unwrap_or(available.len())];
            if part.len() > self.limit - self.line.len() {
                return Err(WireError::TooLong);
            }
            self.line.extend_from_slice(part);
            let used = part.len() + usize::from(end.is_some());
            self.inner.consume(used);
            if end.is_some() {
                // why: taking the buffer gives back the memory of a long line
                let line = std::mem::take(&mut self.line);
                return serde_json::from_slice(&line)
                    .map(Some)
                    .map_err(|_| WireError::Malformed);
            }
        }
    }
}

/// Writes `value` as one line. Nothing is written when the line would be longer than `limit`.
pub async fn write<W: AsyncWrite + Unpin>(
    writer: &mut W,
    value: &impl Serialize,
    limit: usize,
) -> Result<(), WireError> {
    let mut line = serde_json::to_vec(value).map_err(|_| WireError::Malformed)?;
    if line.len() > limit {
        return Err(WireError::TooLong);
    }
    line.push(b'\n');
    writer.write_all(&line).await?;
    writer.flush().await?;
    Ok(())
}

// why: these two lines have to stay readable by every version, older and newer
#[derive(Serialize, Deserialize)]
pub(crate) struct Hello {
    pub(crate) version: u32,
    pub(crate) role: Role,
}

#[derive(Serialize, Deserialize)]
pub(crate) struct Welcome {
    pub(crate) version: u32,
}

/// The daemon's side of the exchange of versions. It answers with its own version also when the
/// client has another one, so that the client can say so; the connection is to be closed then.
pub async fn accept<R: AsyncRead + Unpin, W: AsyncWrite + Unpin>(
    reader: &mut LineReader<R>,
    writer: &mut W,
) -> Result<Role, WireError> {
    let hello: Value = reader.read().await?.ok_or(WireError::Closed)?;
    let version = Welcome::deserialize(&hello)
        .map_err(|_| WireError::Malformed)?
        .version;
    write(writer, &Welcome { version: VERSION }, MAX_RESPONSE_BYTES).await?;
    if version != VERSION {
        return Err(WireError::Version(version));
    }
    let hello = Hello::deserialize(&hello).map_err(|_| WireError::Malformed)?;
    Ok(hello.role)
}
