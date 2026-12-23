//! The server on the local socket. There is no TCP port.
//!
//! Only the user who owns the data directory is served. What a connection may do follows from the
//! role it names; the daemon decides it for every request.

use std::error::Error;
use std::fmt;
use std::io;
use std::panic;
use std::path::PathBuf;
use std::pin::pin;
use std::sync::Arc;
use std::time::Duration;

use mailroost_core::secret_store::SecretStore;
use serde::de::IgnoredAny;
use tokio::net::UnixStream;
use tokio::net::unix::OwnedWriteHalf;
use tokio::signal::unix::{SignalKind, signal};
use tokio::sync::{Semaphore, mpsc};
use tokio::task::JoinSet;
use tokio::time;

pub use crate::due::Timings;
use crate::log::{Event, Log};
use crate::protocol::wire::{self, LineReader, MAX_REQUEST_BYTES, MAX_RESPONSE_BYTES, WireError};
use crate::protocol::{
    Failure, FailureKind, Request, Response, Role, TOO_MANY_AGENTS, UNREADABLE_REQUEST,
};
use crate::request;
use crate::schedule::Schedule;
use crate::socket::Socket;
use crate::state::State;

/// How long a stop waits for runs that are under way, and for threads that do not come back.
const STOP_PATIENCE: Duration = Duration::from_secs(5);
/// The pause after a connection could not be taken, for instance with no file descriptor left.
const ACCEPT_PAUSE: Duration = Duration::from_millis(100);
/// How often a daemon that waits for another one to end looks again.
const BUSY_PAUSE: Duration = Duration::from_secs(5);
const WAITING_RESPONSES: usize = 32;

/// Everything the daemon takes from its surroundings.
pub struct Config {
    pub data_dir: PathBuf,
    pub secrets: Arc<dyn SecretStore>,
    /// Certificate authorities in DER form, trusted besides those of the system.
    pub extra_roots: Vec<Vec<u8>>,
    pub limits: Limits,
    /// The intervals of the synchronization in the background.
    pub timings: Timings,
}

/// What a client can take of the daemon.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Limits {
    /// A connection above this number is closed at once.
    pub connections: usize,
    /// Of those, how many an agent cannot take, so that agents cannot lock the user out.
    pub user_connections: usize,
    /// For the line with the version and the role.
    pub hello: Duration,
    /// For the whole line of the next request.
    pub request: Duration,
    /// For a client to take one response.
    pub response: Duration,
}

impl Default for Limits {
    fn default() -> Self {
        Self {
            connections: 32,
            user_connections: 8,
            hello: Duration::from_secs(10),
            request: Duration::from_secs(300),
            response: Duration::from_secs(30),
        }
    }
}

/// Why the daemon cannot run.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ServeError {
    AlreadyRunning,
    /// The socket would be at this path, which is longer than the system allows.
    PathTooLong(PathBuf),
    /// Something that is not a socket is where the socket belongs.
    NotASocket,
    Directory(io::ErrorKind),
    Lock(io::ErrorKind),
    Socket(io::ErrorKind),
    Start(io::ErrorKind),
}

impl fmt::Display for ServeError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::AlreadyRunning => f.write_str("another Mailroost daemon is already running"),
            Self::PathTooLong(path) => write!(
                f,
                "the path of the daemon's socket is too long for this system: {}",
                path.display()
            ),
            Self::NotASocket => f.write_str(
                "there is a file that is not a socket where the daemon's socket belongs; move it \
                 away",
            ),
            Self::Directory(kind) => write!(f, "cannot use the data directory: {kind}"),
            Self::Lock(kind) => write!(f, "cannot lock the data directory: {kind}"),
            Self::Socket(kind) => write!(f, "cannot open the daemon's socket: {kind}"),
            Self::Start(kind) => write!(f, "cannot start the daemon: {kind}"),
        }
    }
}

impl Error for ServeError {}

/// Runs the daemon as a process of its own, until `SIGTERM` or `SIGINT`.
///
/// With `wait_for_other` it does not fail while another daemon serves the data directory but waits
/// for it to end, so that whoever restarts a daemon that exits does not do so over and over.
///
/// It replaces the panic hook of the process.
pub fn run(config: Config, wait_for_other: bool) -> Result<(), ServeError> {
    // why: the message of a panic can quote what was being worked on, and it would end in the log
    let log = Log::new(&config.data_dir);
    let panics = log.clone();
    panic::set_hook(Box::new(move |info| {
        use std::io::Write as _;
        let (file, line) = info
            .location()
            .map_or(("", 0), |location| (location.file(), location.line()));
        panics.write(Event::Panicked { file, line });
        // why: there is nowhere to report a stream that cannot be written
        let _ = writeln!(io::stderr(), "panic at {file}:{line}");
    }));
    let start = |error: io::Error| ServeError::Start(error.kind());
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .map_err(start)?;
    let served = runtime.block_on(async {
        let mut terminate = signal(SignalKind::terminate()).map_err(start)?;
        let mut interrupt = signal(SignalKind::interrupt()).map_err(start)?;
        let mut stop = pin!(async move {
            tokio::select! {
                _ = terminate.recv() => {}
                _ = interrupt.recv() => {}
            }
        });
        let mut waiting = false;
        let socket = loop {
            match Socket::bind(&config.data_dir) {
                Err(ServeError::AlreadyRunning) if wait_for_other => {
                    if !waiting {
                        log.write(Event::Waiting);
                        waiting = true;
                    }
                    tokio::select! {
                        () = &mut stop => return Ok(()),
                        () = time::sleep(BUSY_PAUSE) => {}
                    }
                }
                bound => break bound?,
            }
        };
        serve_on(socket, config, stop).await;
        Ok(())
    });
    // why: a thread that waits for a dialog of the keychain would keep the process alive
    runtime.shutdown_timeout(STOP_PATIENCE);
    if let Err(error) = &served {
        log.write(Event::StartFailed(error));
    }
    served
}

/// Serves until `stop` completes, then ends every connection and removes the socket.
///
/// The socket is there, and [`ServeError`] is ruled out, before the database is open.
pub async fn serve(config: Config, stop: impl Future<Output = ()>) -> Result<(), ServeError> {
    let socket = Socket::bind(&config.data_dir)?;
    serve_on(socket, config, stop).await;
    Ok(())
}

async fn serve_on(socket: Socket, config: Config, stop: impl Future<Output = ()>) {
    let log = Log::new(&config.data_dir);
    log.write(Event::Started);
    let state = State::new(config.data_dir, config.secrets, config.extra_roots);
    let (schedule, mut scheduled) = Schedule::start(Arc::clone(&state), config.timings);

    let limits = config.limits;
    let free = Arc::new(Semaphore::new(limits.connections));
    let for_agents = limits.connections.saturating_sub(limits.user_connections);
    let free_for_agents = Arc::new(Semaphore::new(for_agents));
    let mut connections = JoinSet::new();
    tokio::pin!(stop);
    loop {
        tokio::select! {
            () = &mut stop => break,
            // why: taken out of the set as they end; one that panicked ends alone
            Some(_) = connections.join_next() => {}
            accepted = socket.listener.accept() => {
                let Ok((stream, _)) = accepted else {
                    time::sleep(ACCEPT_PAUSE).await;
                    continue;
                };
                if stream.peer_cred().map(|peer| peer.uid()).ok() != Some(socket.owner) {
                    continue;
                }
                let Ok(slot) = Arc::clone(&free).try_acquire_owned() else {
                    continue;
                };
                let state = Arc::clone(&state);
                let schedule = schedule.clone();
                let agents = Arc::clone(&free_for_agents);
                connections.spawn(async move {
                    let _slot = slot;
                    // why: whatever ends a connection concerns only its client, which sees it closed
                    let _ = connection(stream, &state, &schedule, limits, &agents).await;
                });
            }
        }
    }

    connections.shutdown().await;
    drop(schedule);
    if time::timeout(STOP_PATIENCE, &mut scheduled).await.is_err() {
        scheduled.abort();
    }
    // why: after the connections and the account threads, whose ends are still recorded
    state.journal.stop(STOP_PATIENCE).await;
    log.write(Event::Stopped);
}

async fn connection(
    stream: UnixStream,
    state: &Arc<State>,
    schedule: &Schedule,
    limits: Limits,
    agents: &Semaphore,
) -> Result<(), WireError> {
    let (reader, mut writer) = stream.into_split();
    let mut reader = LineReader::new(reader, MAX_REQUEST_BYTES);
    let Ok(role) = time::timeout(limits.hello, wire::accept(&mut reader, &mut writer)).await else {
        return Ok(());
    };
    let role: Role = role?;
    let _agent = match role {
        Role::User => None,
        Role::Agent => match agents.try_acquire() {
            Ok(slot) => Some(slot),
            Err(_) => {
                // why: a client sends its request before it reads an answer
                let request = reader.read::<Request>();
                let request = match time::timeout(limits.hello, request).await {
                    Ok(Ok(Some(request))) => Some(Some(request)),
                    Ok(Err(WireError::Malformed)) => Some(None),
                    _ => None,
                };
                if let Some(request) = request {
                    request::turned_away(state, request.as_ref(), FailureKind::Other).await;
                    let failure = Failure::new(FailureKind::Other, TOO_MANY_AGENTS);
                    send(&mut writer, &Response::Failed(failure), limits).await?;
                }
                return Ok(());
            }
        },
    };
    loop {
        let Ok(request) = time::timeout(limits.request, reader.read::<Request>()).await else {
            return Ok(());
        };
        let request = match request {
            Ok(Some(request)) => request,
            Ok(None) => return Ok(()),
            Err(error @ (WireError::Malformed | WireError::TooLong)) => {
                if role == Role::Agent {
                    request::turned_away(state, None, FailureKind::Usage).await;
                }
                let failure = Failure::new(FailureKind::Usage, UNREADABLE_REQUEST);
                send(&mut writer, &Response::Failed(failure), limits).await?;
                return Err(error);
            }
            Err(error) => return Err(error),
        };

        let (updates, mut received) = mpsc::channel(WAITING_RESPONSES);
        let answer = request::answer(state, schedule, role, request, updates);
        tokio::pin!(answer);
        let last = loop {
            tokio::select! {
                biased;
                Some(response) = received.recv() => send(&mut writer, &response, limits).await?,
                last = &mut answer => break last,
                // why: the client closed, or spoke before its answer; both end the request
                _ = reader.read::<IgnoredAny>() => return Ok(()),
            }
        };
        while let Ok(response) = received.try_recv() {
            send(&mut writer, &response, limits).await?;
        }
        send(&mut writer, &last, limits).await?;
    }
}

async fn send(
    writer: &mut OwnedWriteHalf,
    response: &Response,
    limits: Limits,
) -> Result<(), WireError> {
    time::timeout(
        limits.response,
        wire::write(writer, response, MAX_RESPONSE_BYTES),
    )
    .await
    .map_err(|_| WireError::Io(io::ErrorKind::TimedOut))?
}
