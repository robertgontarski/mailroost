//! The daemon on a thread of the test with an in-memory secret store and a temporary data
//! directory, a client of it, and a proxy that holds an account's connections back.

use std::collections::BTreeSet;
use std::net::{Ipv4Addr, TcpListener as StdListener};
use std::num::NonZeroU16;
use std::ops::Deref;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use mailroost_core::secret_store::{InMemorySecretStore, SecretStore};
use mailroost_daemon::client::{Client, ClientError};
use mailroost_daemon::protocol::{
    AccountInfo, AccountState, AccountStatus, Password, Request, Response, Role, SearchResults,
    socket_path,
};
use mailroost_daemon::server::{self, Config, Limits, ServeError, Timings};
use mailroost_testkit::{FakeServer, Folder, Message, Store};
use tempfile::TempDir;
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
use tokio::net::{TcpListener, TcpStream};
use tokio::runtime::Runtime;
use tokio::sync::{Semaphore, oneshot};
use tokio::time;

pub const USER: &str = "user@example.test";
pub const PASSWORD: &str = "sentinel-password-4hd92";

/// Long enough for anything a test waits for, on a loaded machine.
pub const PATIENCE: Duration = Duration::from_secs(30);
const POLL: Duration = Duration::from_millis(10);
const NEVER: Duration = Duration::from_secs(60 * 60);

/// No pass is made on a timer; a test shortens what it is about.
pub fn quiet() -> Timings {
    Timings {
        full_interval: NEVER,
        full_gap: NEVER,
        quick_interval: NEVER,
        quick_gap: Duration::from_millis(50),
        retry_first: Duration::from_millis(50),
        retry_longest: Duration::from_millis(200),
        lock_retry: Duration::from_millis(50),
        tick: Duration::from_millis(50),
        probe_interval: Duration::from_secs(1),
        stop_patience: Duration::from_secs(1),
        ..Timings::default()
    }
}

#[track_caller]
pub fn eventually(what: &str, mut done: impl FnMut() -> bool) {
    let started = Instant::now();
    while !done() {
        assert!(started.elapsed() < PATIENCE, "never happened: {what}");
        thread::sleep(POLL);
    }
}

/// A server that is checked at the end for commands that could change it.
pub struct Server(pub FakeServer);

impl Server {
    pub fn start(store: Store) -> Self {
        Self(FakeServer::start(store))
    }

    pub fn lines(&self) -> Vec<String> {
        self.0.commands().into_iter().map(|c| c.line).collect()
    }

    pub fn count(&self, verb: &str) -> usize {
        self.lines()
            .iter()
            .filter(|line| line.starts_with(verb))
            .count()
    }
}

impl Deref for Server {
    type Target = FakeServer;

    fn deref(&self) -> &FakeServer {
        &self.0
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        if thread::panicking() {
            return;
        }
        let harmless = [
            "CAPABILITY",
            "LOGIN",
            "LIST",
            "EXAMINE",
            "UID SEARCH",
            "UID FETCH",
            "IDLE",
            "DONE",
            "LOGOUT",
        ];
        for line in self.lines() {
            let verb_known = harmless
                .iter()
                .any(|verb| line == *verb || line.starts_with(&format!("{verb} ")));
            let marks_read = line.starts_with("UID FETCH") && line.contains("BODY[");
            assert!(verb_known && !marks_read, "sent to the server: {line}");
        }
    }
}

pub fn store_with(subjects: &[&str]) -> Store {
    let mut store = Store::new(USER, PASSWORD);
    store.add_folder(Folder::new("INBOX"));
    for subject in subjects {
        store.add("INBOX", Message::plain(subject, "weekly"));
    }
    store
}

type Running = (oneshot::Sender<()>, JoinHandle<Result<(), ServeError>>);

pub struct Daemon {
    // why: declared first, so that the daemon stops before its directory is removed
    running: Option<Running>,
    pub directory: TempDir,
    pub secrets: Arc<InMemorySecretStore>,
    roots: Vec<Vec<u8>>,
}

impl Daemon {
    /// A daemon that trusts these servers, not running yet.
    pub fn new(servers: &[&Server]) -> Self {
        Self {
            running: None,
            directory: TempDir::new().expect("a temporary directory"),
            secrets: Arc::default(),
            roots: servers.iter().map(|server| server.ca_der()).collect(),
        }
    }

    pub fn started(servers: &[&Server], timings: Timings) -> Self {
        let mut daemon = Self::new(servers);
        daemon.start(timings);
        daemon
    }

    pub fn config(&self, secrets: Arc<dyn SecretStore>, timings: Timings) -> Config {
        Config {
            data_dir: self.directory.path().to_owned(),
            secrets,
            extra_roots: self.roots.clone(),
            limits: Limits::default(),
            timings,
        }
    }

    pub fn start(&mut self, timings: Timings) {
        let secrets = Arc::clone(&self.secrets) as Arc<dyn SecretStore>;
        self.start_with(secrets, timings);
    }

    pub fn start_with(&mut self, secrets: Arc<dyn SecretStore>, timings: Timings) {
        let config = self.config(secrets, timings);
        let (stop, stopped) = oneshot::channel::<()>();
        let thread = thread::spawn(move || {
            runtime().block_on(server::serve(config, async {
                stopped.await.ok();
            }))
        });
        let socket = self.socket();
        let started = Instant::now();
        while std::os::unix::net::UnixStream::connect(&socket).is_err() {
            assert!(
                !thread.is_finished(),
                "the daemon ended: {:?}",
                thread.join()
            );
            assert!(started.elapsed() < PATIENCE, "the daemon did not start");
            thread::sleep(POLL);
        }
        self.running = Some((stop, thread));
    }

    pub fn stop(&mut self) {
        if let Some((stop, thread)) = self.running.take() {
            stop.send(()).ok();
            let ended = thread.join();
            if !thread::panicking() {
                ended.expect("the daemon").expect("the daemon served");
            }
        }
    }

    pub fn socket(&self) -> PathBuf {
        socket_path(self.directory.path())
    }

    pub fn connect(&self, role: Role) -> Session {
        let runtime = runtime();
        let client = runtime
            .block_on(Client::connect(&self.socket(), role))
            .expect("connect to the daemon");
        Session { client, runtime }
    }

    /// The single answer of a request.
    pub fn call(&self, role: Role, request: &Request) -> Result<Response, ClientError> {
        let mut session = self.connect(role);
        session.send(request);
        session.receive()
    }

    pub fn add(&self, server: &Server) -> AccountInfo {
        self.add_on(server.port())
    }

    pub fn add_on(&self, port: u16) -> AccountInfo {
        let request = Request::AccountAdd {
            host: "localhost".to_owned(),
            port: NonZeroU16::new(port).expect("a port"),
            login: USER.to_owned(),
            password: Password::new(PASSWORD.to_owned()),
        };
        match self.call(Role::User, &request) {
            Ok(Response::AccountAdded(account)) => account,
            Ok(_) => panic!("an unexpected answer"),
            Err(error) => panic!("the account was not added: {error}"),
        }
    }

    pub fn sync(&self) {
        let mut session = self.connect(Role::User);
        session.send(&sync_request());
        let responses = session.until_done();
        let finished = responses
            .iter()
            .any(|response| matches!(response, Response::SyncFinished(_)));
        let failed = responses
            .iter()
            .any(|response| matches!(response, Response::AccountFailed { .. }));
        assert!(finished && !failed, "the synchronization failed");
    }

    pub fn search(&self, role: Role, max: Option<u32>) -> SearchResults {
        let request = Request::Search {
            text: "weekly".to_owned(),
            from: None,
            max,
        };
        match self.call(role, &request) {
            Ok(Response::Found(found)) => found,
            Ok(_) => panic!("an unexpected answer"),
            Err(error) => panic!("the search failed: {error}"),
        }
    }

    /// Every stored subject once for each stored message.
    pub fn subjects(&self) -> Vec<String> {
        let mut subjects: Vec<String> = self
            .search(Role::User, None)
            .results
            .into_iter()
            .map(|found| found.untrusted_content.subject)
            .collect();
        subjects.sort();
        subjects
    }

    pub fn holds(&self, subject: &str) -> bool {
        self.subjects().iter().any(|found| found == subject)
    }

    pub fn status(&self, role: Role) -> mailroost_daemon::protocol::DaemonStatus {
        match self.call(role, &Request::Status) {
            Ok(Response::Status(status)) => status,
            Ok(_) => panic!("an unexpected answer"),
            Err(error) => panic!("no status: {error}"),
        }
    }

    pub fn account_status(&self, id: i64) -> AccountStatus {
        self.status(Role::User)
            .accounts
            .into_iter()
            .find(|status| status.account.number() == id)
            .expect("the account")
    }

    pub fn synchronizing(&self, id: i64) -> bool {
        self.account_status(id).state == AccountState::Synchronizing
    }

    pub fn log(&self) -> String {
        std::fs::read_to_string(self.directory.path().join("daemon.log")).expect("the log")
    }
}

impl Drop for Daemon {
    fn drop(&mut self) {
        self.stop();
    }
}

pub fn sync_request() -> Request {
    Request::Sync {
        limit: None,
        allow_mass_delete: false,
    }
}

fn runtime() -> Runtime {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("a runtime")
}

pub struct Session {
    // why: declared first, as the socket belongs to the runtime and has to go before it
    client: Client,
    runtime: Runtime,
}

impl Session {
    pub fn send(&mut self, request: &Request) {
        self.runtime
            .block_on(self.client.send(request))
            .expect("send the request");
    }

    pub fn receive(&mut self) -> Result<Response, ClientError> {
        self.runtime.block_on(async {
            time::timeout(PATIENCE, self.client.receive())
                .await
                .expect("an answer in time")
        })
    }

    /// The responses before [`Response::Done`].
    pub fn until_done(&mut self) -> Vec<Response> {
        let mut responses = Vec::new();
        loop {
            match self.receive() {
                Ok(Response::Done) => return responses,
                Ok(response) => responses.push(response),
                Err(error) => panic!("the request failed: {error}"),
            }
        }
    }
}

struct Gate {
    closed: AtomicBool,
    permits: Semaphore,
}

/// Passes connections on to a server. One accepted while the gate is closed sends each further
/// piece of its client only when the test lets it, so a run can be held where it is.
pub struct Proxy {
    pub port: u16,
    gate: Arc<Gate>,
    stop: Option<(oneshot::Sender<()>, JoinHandle<()>)>,
}

impl Proxy {
    pub fn start(server: &Server) -> Self {
        let target = server.port();
        let listener = StdListener::bind((Ipv4Addr::LOCALHOST, 0)).expect("a local port");
        listener.set_nonblocking(true).expect("non-blocking");
        let port = listener.local_addr().expect("an address").port();
        let gate = Arc::new(Gate {
            closed: AtomicBool::new(false),
            permits: Semaphore::new(0),
        });
        let (stop, stopped) = oneshot::channel();
        let shared = Arc::clone(&gate);
        let thread = thread::spawn(move || {
            let runtime = runtime();
            runtime.spawn(async move {
                let listener = TcpListener::from_std(listener).expect("a listener");
                while let Ok((client, _)) = listener.accept().await {
                    let gated = shared.closed.load(Ordering::SeqCst);
                    tokio::spawn(forward(client, target, gated, Arc::clone(&shared)));
                }
            });
            runtime.block_on(stopped).ok();
        });
        Self {
            port,
            gate,
            stop: Some((stop, thread)),
        }
    }

    pub fn close(&self) {
        self.gate.closed.store(true, Ordering::SeqCst);
    }

    /// Lets one more piece through.
    pub fn step(&self) {
        if self.gate.permits.available_permits() == 0 {
            self.gate.permits.add_permits(1);
        }
    }

    pub fn open(&self) {
        self.gate.closed.store(false, Ordering::SeqCst);
        self.gate.permits.add_permits(1_000_000);
    }
}

impl Drop for Proxy {
    fn drop(&mut self) {
        if let Some((stop, thread)) = self.stop.take() {
            stop.send(()).ok();
            thread.join().ok();
        }
    }
}

async fn forward(client: TcpStream, target: u16, gated: bool, gate: Arc<Gate>) {
    let Ok(server) = TcpStream::connect((Ipv4Addr::LOCALHOST, target)).await else {
        return;
    };
    let (mut from_client, mut to_client) = client.into_split();
    let (mut from_server, mut to_server) = server.into_split();
    let upward = async {
        let mut buffer = vec![0; 64 * 1024];
        while let Ok(read @ 1..) = from_client.read(&mut buffer).await {
            if gated {
                let Ok(permit) = gate.permits.acquire().await else {
                    break;
                };
                permit.forget();
            }
            if to_server.write_all(&buffer[..read]).await.is_err() {
                break;
            }
        }
    };
    tokio::select! {
        () = upward => {}
        _ = tokio::io::copy(&mut from_server, &mut to_client) => {}
    }
}

pub fn distinct(values: &[String]) -> usize {
    values.iter().collect::<BTreeSet<_>>().len()
}
