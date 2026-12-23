//! The daemon on a thread of the test with an in-memory secret store and a temporary data
//! directory, a client of it, and a proxy that holds an account's connections back.

use std::collections::BTreeSet;
use std::net::{Ipv4Addr, TcpListener as StdListener};
use std::num::NonZeroU16;
use std::ops::Deref;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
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
use tokio::sync::{Notify, Semaphore, oneshot};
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
pub struct Server(pub FakeServer, bool);

impl Server {
    pub fn start(store: Store) -> Self {
        Self(FakeServer::start(store), false)
    }

    /// One whose drafts folder may be changed, and nothing else.
    pub fn start_for_drafts(store: Store) -> Self {
        Self(FakeServer::start(store), true)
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
            assert!(
                verb_known && !marks_read || self.1 && changes_a_draft(&line),
                "sent to the server: {line}"
            );
        }
    }
}

fn changes_a_draft(line: &str) -> bool {
    line == "APPEND \"Drafts\" <content>"
        || line == "SELECT \"Drafts\""
        || line
            .strip_prefix("UID MOVE ")
            .and_then(|moved| moved.strip_suffix(" \"Trash\""))
            .is_some_and(|uid| uid.parse::<u32>().is_ok())
}

/// [`store_with`] a drafts folder and a trash.
pub fn drafts_store(subjects: &[&str]) -> Store {
    let mut store = store_with(subjects);
    store.add_folder(Folder::new("Drafts").attribute("\\Drafts"));
    store.add_folder(Folder::new("Trash").attribute("\\Trash"));
    store
}

pub fn store_with(subjects: &[&str]) -> Store {
    store_of(USER, subjects)
}

/// [`store_with`] for another login.
pub fn store_of(login: &str, subjects: &[&str]) -> Store {
    let mut store = Store::new(login, PASSWORD);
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
    /// Taken at the next start.
    pub limits: Limits,
    roots: Vec<Vec<u8>>,
}

impl Daemon {
    /// A daemon that trusts these servers, not running yet.
    pub fn new(servers: &[&Server]) -> Self {
        Self {
            running: None,
            directory: TempDir::new().expect("a temporary directory"),
            secrets: Arc::default(),
            limits: Limits::default(),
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
            limits: self.limits,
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
        self.add_login(port, USER)
    }

    pub fn add_as(&self, server: &Server, login: &str) -> AccountInfo {
        self.add_login(server.port(), login)
    }

    fn add_login(&self, port: u16, login: &str) -> AccountInfo {
        let request = Request::AccountAdd {
            host: "localhost".to_owned(),
            port: NonZeroU16::new(port).expect("a port"),
            login: login.to_owned(),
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
            .any(|response| matches!(response, Response::SyncFinished { .. }));
        let failed = responses
            .iter()
            .any(|response| matches!(response, Response::AccountFailed { .. }));
        assert!(finished && !failed, "the synchronization failed");
    }

    pub fn search(&self, role: Role, max: Option<u32>) -> SearchResults {
        let request = Request::Search {
            account: None,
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
        account: None,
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
    /// Holds the connections that were accepted before as well.
    all: AtomicBool,
    permits: Semaphore,
    /// The pieces that had to wait for the test, so far.
    arrived: AtomicUsize,
    /// Connections that have not ended yet.
    live: AtomicUsize,
    cut: Notify,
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
            all: AtomicBool::new(false),
            permits: Semaphore::new(0),
            arrived: AtomicUsize::new(0),
            live: AtomicUsize::new(0),
            cut: Notify::new(),
        });
        let (stop, stopped) = oneshot::channel();
        let shared = Arc::clone(&gate);
        let thread = thread::spawn(move || {
            let runtime = runtime();
            runtime.spawn(async move {
                let listener = TcpListener::from_std(listener).expect("a listener");
                while let Ok((client, _)) = listener.accept().await {
                    let gated = shared.closed.load(Ordering::SeqCst);
                    let gate = Arc::clone(&shared);
                    gate.live.fetch_add(1, Ordering::SeqCst);
                    tokio::spawn(async move {
                        forward(client, target, gated, Arc::clone(&gate)).await;
                        gate.live.fetch_sub(1, Ordering::SeqCst);
                    });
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

    /// Holds every connection, also those that are open already.
    pub fn close_all(&self) {
        self.gate.all.store(true, Ordering::SeqCst);
        self.close();
    }

    /// Lets one more piece through.
    pub fn step(&self) {
        if self.gate.permits.available_permits() == 0 {
            self.gate.permits.add_permits(1);
        }
    }

    /// The connections that are open now.
    pub fn live(&self) -> usize {
        self.gate.live.load(Ordering::SeqCst)
    }

    /// Drops every connection that is open now.
    pub fn cut(&self) {
        self.gate.cut.notify_waiters();
    }

    /// Closes the gate and holds the login that `cause` brings about: the two pieces of the TLS
    /// handshake go through, what follows them, the `LOGIN`, waits for [`Self::open`].
    pub fn hold_login(&self, cause: impl FnOnce()) {
        let before = self.gate.arrived.load(Ordering::SeqCst);
        self.close();
        cause();
        for piece in 1..=3 {
            eventually("a piece of the login is held", || {
                self.gate.arrived.load(Ordering::SeqCst) >= before + piece
            });
            if piece < 3 {
                self.gate.permits.add_permits(1);
            }
        }
    }

    /// Connections accepted from now on pass freely; the held ones stay held.
    pub fn pass_new(&self) {
        self.gate.closed.store(false, Ordering::SeqCst);
    }

    pub fn open(&self) {
        self.gate.closed.store(false, Ordering::SeqCst);
        self.gate.all.store(false, Ordering::SeqCst);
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
            if gated || gate.all.load(Ordering::SeqCst) {
                gate.arrived.fetch_add(1, Ordering::SeqCst);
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
        () = gate.cut.notified() => {}
        _ = tokio::io::copy(&mut from_server, &mut to_client) => {}
    }
}

/// Lets the held connections go on, one piece at a time, until a full run of the account has
/// logged in and is held.
// why: a quick pass that the watching connection asked for may have the worker first, and it
// would wait in the proxy until its connection timed out. The watching connection has to be in
// `IDLE` already, so that the login seen here is not its own.
pub fn hold_a_run(daemon: &Daemon, server: &Server, proxy: &Proxy, account: i64) {
    let mut logins = None;
    eventually("a full run is held", || {
        if !daemon.synchronizing(account) {
            logins = None;
        } else if server.count("LOGIN") > *logins.get_or_insert_with(|| server.count("LOGIN")) {
            return true;
        }
        proxy.step();
        false
    });
}

pub fn distinct(values: &[String]) -> usize {
    values.iter().collect::<BTreeSet<_>>().len()
}
