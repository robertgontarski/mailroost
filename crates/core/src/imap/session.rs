//! One authenticated connection and the command loop over it.
//!
//! The library's own methods for listing and fetching are not used: they return `Ok` with partial
//! data when the connection drops and when the server answers `NO` or `BAD`.

use std::io;
use std::time::Duration;

use async_imap::imap_proto::{self, Response};
use async_imap::{Client, Session};
use tokio::net::TcpStream;
use tokio::time::timeout;
use tokio_rustls::client::TlsStream;

use super::error::{Command, ImapError, ImapErrorKind};
use super::guard::{GuardError, Guarded};
use super::response::{self, Untagged};
use super::{ServerConfig, tls};

type Stream = Guarded<TlsStream<TcpStream>>;

pub(super) struct Connection {
    session: Session<Stream>,
    command_timeout: Duration,
}

fn io_failure(error: &io::Error) -> ImapErrorKind {
    use io::ErrorKind as K;
    if let Some(guard) = error
        .get_ref()
        .and_then(|inner| inner.downcast_ref::<GuardError>())
    {
        return match guard {
            GuardError::TooLarge => ImapErrorKind::ResponseTooLarge,
            GuardError::Malformed => ImapErrorKind::Parse,
        };
    }
    match error.kind() {
        K::UnexpectedEof | K::ConnectionReset | K::ConnectionAborted | K::BrokenPipe => {
            ImapErrorKind::Disconnected
        }
        K::TimedOut => ImapErrorKind::Timeout,
        // why: the library reports a parse failure this way, with the whole response in its text,
        // so the text is never read
        K::Other => ImapErrorKind::Parse,
        kind => ImapErrorKind::Network(kind),
    }
}

fn library_failure(error: &async_imap::error::Error) -> ImapErrorKind {
    use async_imap::error::Error as E;
    match error {
        E::Io(error) => io_failure(error),
        E::No(_) => ImapErrorKind::No,
        E::Bad(_) => ImapErrorKind::Bad,
        E::ConnectionLost => ImapErrorKind::Disconnected,
        E::Parse(_) => ImapErrorKind::Parse,
        E::Validate(_) => ImapErrorKind::InvalidInput,
        _ => ImapErrorKind::Protocol,
    }
}

impl Connection {
    pub(super) async fn open(
        config: &ServerConfig,
        user: &str,
        password: &str,
    ) -> Result<Self, ImapError> {
        let failed = |kind| ImapError::new(Command::Login, kind);
        let limit = config.timeouts.connect;
        let tls = timeout(
            limit,
            tls::connect(&config.host, config.port.get(), &config.extra_roots),
        )
        .await
        .map_err(|_| failed(ImapErrorKind::Timeout))?
        .map_err(failed)?;
        let stream = Guarded::new(
            tls,
            config.timeouts.idle,
            config.limits.response_bytes,
            config.limits.command_bytes,
        );
        let session = timeout(
            config.timeouts.command,
            authenticate(stream, user, password),
        )
        .await
        .map_err(|_| failed(ImapErrorKind::Timeout))??;
        Ok(Self {
            session,
            command_timeout: config.timeouts.command,
        })
    }

    /// The untagged responses, returned only after the tagged `OK` of this command.
    pub(super) async fn run(
        &mut self,
        command: Command,
        line: &str,
    ) -> Result<Vec<Untagged>, ImapError> {
        let result = timeout(self.command_timeout, self.exchange(command, line))
            .await
            .unwrap_or(Err(ImapErrorKind::Timeout));
        result.map_err(|kind| {
            let status = self.session.get_ref().status();
            let code = match kind {
                ImapErrorKind::No | ImapErrorKind::Bad => status.code,
                ImapErrorKind::Bye => status.bye.flatten(),
                _ => None,
            };
            ImapError {
                command,
                kind,
                code,
            }
        })
    }

    async fn exchange(
        &mut self,
        command: Command,
        line: &str,
    ) -> Result<Vec<Untagged>, ImapErrorKind> {
        let tag = self
            .session
            .run_command(line)
            .await
            .map_err(|error| library_failure(&error))?;
        let mut collected = Vec::new();
        loop {
            let response = self
                .session
                .read_response()
                .await
                .map_err(|error| io_failure(&error))?
                .ok_or(ImapErrorKind::Disconnected)?;
            match response.parsed() {
                Response::Done {
                    tag: answered,
                    status,
                    ..
                } => {
                    if *answered != tag {
                        return Err(ImapErrorKind::Protocol);
                    }
                    return match status {
                        imap_proto::Status::Ok => Ok(collected),
                        imap_proto::Status::No => Err(ImapErrorKind::No),
                        imap_proto::Status::Bad => Err(ImapErrorKind::Bad),
                        _ => Err(ImapErrorKind::Protocol),
                    };
                }
                Response::Data {
                    status: imap_proto::Status::Bye,
                    ..
                } if command != Command::Logout => return Err(ImapErrorKind::Bye),
                Response::Continue(_) => return Err(ImapErrorKind::Protocol),
                untagged => collected.push(response::convert(untagged)),
            }
        }
    }
}

async fn authenticate(
    stream: Stream,
    user: &str,
    password: &str,
) -> Result<Session<Stream>, ImapError> {
    let failed = |kind, code| ImapError {
        command: Command::Login,
        kind,
        code,
    };
    let mut client = Client::new(stream);
    let greeting = client
        .read_response()
        .await
        .map_err(|error| failed(io_failure(&error), None))?
        .ok_or(failed(ImapErrorKind::Disconnected, None))?;
    match greeting.parsed() {
        Response::Data {
            status: imap_proto::Status::Ok,
            ..
        } => {}
        Response::Data {
            status: imap_proto::Status::Bye,
            ..
        } => {
            let code = client.get_ref().status().bye.flatten();
            return Err(failed(ImapErrorKind::Bye, code));
        }
        _ => return Err(failed(ImapErrorKind::Protocol, None)),
    }
    match client.login(user, password).await {
        Ok(session) => Ok(session),
        Err((error, client)) => {
            let status = client.get_ref().status();
            Err(match (status.bye, library_failure(&error)) {
                (Some(code), _) => failed(ImapErrorKind::Bye, code),
                (None, ImapErrorKind::No) => failed(ImapErrorKind::LoginRefused, status.code),
                (None, ImapErrorKind::Bad) => failed(ImapErrorKind::Bad, status.code),
                (None, kind) => failed(kind, None),
            })
        }
    }
}
