//! One authenticated connection and the command loop over it.
//!
//! The library's own methods for listing and fetching are not used: they return `Ok` with partial
//! data when the connection drops and when the server answers `NO` or `BAD`.

use std::future::{self, Future};
use std::io;
use std::pin::pin;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use async_imap::imap_proto::{self, RequestId, Response};
use async_imap::{Client, Session};
use tokio::io::AsyncWriteExt as _;
use tokio::net::TcpStream;
use tokio::time::{sleep, timeout};
use tokio_rustls::client::TlsStream;

use super::error::{Command, ImapError, ImapErrorKind};
use super::guard::{GuardError, Guarded};
use super::response::{self, Untagged};
use super::{IdleOutcome, IdleTimings, ServerConfig, tls};

type Stream = Guarded<TlsStream<TcpStream>>;

pub(super) struct Connection {
    session: Session<Stream>,
    command_timeout: Duration,
    /// The silence limit outside of `IDLE`.
    silence: Duration,
    /// `None` until the server was asked.
    idle_supported: Option<bool>,
}

/// Why `IDLE` is being ended.
#[derive(Clone, Copy)]
enum Wake {
    Change,
    Renewal,
    Stop,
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
            silence: config.timeouts.idle,
            idle_supported: None,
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
        result.map_err(|kind| self.failure(command, kind))
    }

    /// `run` for a command that ends in a literal. The announced length is that of `literal`,
    /// which is sent only once the server asked for it; `sent` is set just before.
    pub(super) async fn run_with_literal(
        &mut self,
        command: Command,
        line: &str,
        literal: &[u8],
        sent: &AtomicBool,
    ) -> Result<Vec<Untagged>, ImapError> {
        let limit = self.command_timeout;
        let result = timeout(limit, self.literal_exchange(command, line, literal, sent))
            .await
            .unwrap_or(Err(ImapErrorKind::Timeout));
        result.map_err(|kind| self.failure(command, kind))
    }

    fn failure(&self, command: Command, kind: ImapErrorKind) -> ImapError {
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
    }

    /// One `IDLE` from start to tagged `OK`. After an error the session cannot be used.
    pub(super) async fn idle(
        &mut self,
        timings: IdleTimings,
        stop: impl Future<Output = ()>,
    ) -> Result<IdleOutcome, ImapError> {
        let mut changed = false;
        if self.idle_supported.is_none() {
            let command = Command::Capability;
            let responses = timeout(timings.reply, self.run(command, "CAPABILITY"))
                .await
                .map_err(|_| ImapError::new(command, ImapErrorKind::Timeout))??;
            changed = responses.iter().any(announces);
            let capabilities = response::capabilities(responses)
                .ok_or(ImapError::new(command, ImapErrorKind::Protocol))?;
            self.idle_supported = Some(capabilities.has("IDLE"));
        }
        if self.idle_supported == Some(false) {
            return Ok(IdleOutcome::Unsupported);
        }
        let result = self.idle_exchange(timings, stop, changed).await;
        result.map_err(|kind| self.failure(Command::Idle, kind))
    }

    async fn idle_exchange(
        &mut self,
        timings: IdleTimings,
        stop: impl Future<Output = ()>,
        mut changed: bool,
    ) -> Result<IdleOutcome, ImapErrorKind> {
        let tag = timeout(timings.reply, self.start_idle(&mut changed))
            .await
            .unwrap_or(Err(ImapErrorKind::Timeout))?;

        // why: a server with no news is silent for the whole of `IDLE`
        self.session
            .get_mut()
            .set_idle(timings.renewal.saturating_add(timings.reply));
        let wake = self.watch(timings.renewal, stop, changed).await?;
        self.session.get_mut().set_idle(self.silence);

        changed |= matches!(wake, Wake::Change);
        timeout(timings.reply, self.end_idle(tag, &mut changed))
            .await
            .unwrap_or(Err(ImapErrorKind::Timeout))?;
        Ok(match wake {
            Wake::Stop => IdleOutcome::Stopped { changed },
            _ if changed => IdleOutcome::Changed,
            _ => IdleOutcome::RenewalDue,
        })
    }

    /// Sends `IDLE` and reads up to the `+` of the server.
    async fn start_idle(&mut self, changed: &mut bool) -> Result<RequestId, ImapErrorKind> {
        let tag = self
            .session
            .run_command("IDLE")
            .await
            .map_err(|error| library_failure(&error))?;
        loop {
            let response = self
                .session
                .read_response()
                .await
                .map_err(|error| io_failure(&error))?
                .ok_or(ImapErrorKind::Disconnected)?;
            match response.parsed() {
                Response::Continue(_) => return Ok(tag),
                Response::Done {
                    tag: answered,
                    status,
                    ..
                } if *answered == tag => {
                    return Err(match status {
                        imap_proto::Status::No => ImapErrorKind::No,
                        imap_proto::Status::Bad => ImapErrorKind::Bad,
                        _ => ImapErrorKind::Protocol,
                    });
                }
                other => *changed |= idle_news(other)?,
            }
        }
    }

    /// Waits inside `IDLE`. Nothing that arrives is kept, only the fact that it did.
    async fn watch(
        &mut self,
        renewal: Duration,
        stop: impl Future<Output = ()>,
        changed: bool,
    ) -> Result<Wake, ImapErrorKind> {
        let mut stop = pin!(stop);
        let mut renewal = pin!(sleep(renewal));
        let mut changed = changed;
        loop {
            // why: in this order, so that a server that never stops talking delays neither the
            // request to stop nor the renewal
            tokio::select! {
                biased;
                () = &mut stop => return Ok(Wake::Stop),
                () = future::ready(()), if changed => return Ok(Wake::Change),
                () = &mut renewal => return Ok(Wake::Renewal),
                response = self.session.read_response() => {
                    let response = response
                        .map_err(|error| io_failure(&error))?
                        .ok_or(ImapErrorKind::Disconnected)?;
                    changed |= idle_news(response.parsed())?;
                }
            }
        }
    }

    /// Sends `DONE` and reads up to the tagged `OK`.
    async fn end_idle(&mut self, tag: RequestId, changed: &mut bool) -> Result<(), ImapErrorKind> {
        self.session
            .run_command_untagged("DONE")
            .await
            .map_err(|error| library_failure(&error))?;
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
                        imap_proto::Status::Ok => Ok(()),
                        imap_proto::Status::No => Err(ImapErrorKind::No),
                        imap_proto::Status::Bad => Err(ImapErrorKind::Bad),
                        _ => Err(ImapErrorKind::Protocol),
                    };
                }
                other => *changed |= idle_news(other)?,
            }
        }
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
        self.completion(command, tag).await
    }

    async fn literal_exchange(
        &mut self,
        command: Command,
        line: &str,
        literal: &[u8],
        sent: &AtomicBool,
    ) -> Result<Vec<Untagged>, ImapErrorKind> {
        let line = format!("{line} {{{}}}", literal.len());
        let tag = self
            .session
            .run_command(&line)
            .await
            .map_err(|error| library_failure(&error))?;
        loop {
            let response = self
                .session
                .read_response()
                .await
                .map_err(|error| io_failure(&error))?
                .ok_or(ImapErrorKind::Disconnected)?;
            match response.parsed() {
                Response::Continue(_) => break,
                Response::Done {
                    tag: answered,
                    status,
                    ..
                } if *answered == tag => {
                    return Err(match status {
                        imap_proto::Status::No => ImapErrorKind::No,
                        imap_proto::Status::Bad => ImapErrorKind::Bad,
                        _ => ImapErrorKind::Protocol,
                    });
                }
                Response::Done { .. } => return Err(ImapErrorKind::Protocol),
                Response::Data {
                    status: imap_proto::Status::Bye,
                    ..
                } => return Err(ImapErrorKind::Bye),
                _ => {}
            }
        }
        sent.store(true, Ordering::SeqCst);
        // why: written past the library, which takes only text and appends its own line end
        let stream = self.session.get_mut();
        for part in [literal, b"\r\n"] {
            stream
                .write_all(part)
                .await
                .map_err(|error| io_failure(&error))?;
        }
        stream.flush().await.map_err(|error| io_failure(&error))?;
        self.completion(command, tag).await
    }

    /// Reads up to the tagged answer to `tag`.
    async fn completion(
        &mut self,
        command: Command,
        tag: RequestId,
    ) -> Result<Vec<Untagged>, ImapErrorKind> {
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
                    outcome,
                } => {
                    if *answered != tag {
                        return Err(ImapErrorKind::Protocol);
                    }
                    return match status {
                        imap_proto::Status::Ok => {
                            collected.extend(response::placed(outcome.code.as_ref()));
                            Ok(collected)
                        }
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

/// Whether a response says that the examined folder is no longer what it was.
fn announces(response: &Untagged) -> bool {
    matches!(
        response,
        Untagged::Exists(_) | Untagged::Expunge | Untagged::Fetch(_)
    )
}

/// `announces` for a response that may arrive during `IDLE`, where only untagged ones belong.
fn idle_news(response: &Response<'_>) -> Result<bool, ImapErrorKind> {
    match response {
        Response::Data {
            status: imap_proto::Status::Bye,
            ..
        } => Err(ImapErrorKind::Bye),
        Response::Done { .. } | Response::Continue(_) => Err(ImapErrorKind::Protocol),
        untagged => Ok(announces(&response::convert(untagged))),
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
