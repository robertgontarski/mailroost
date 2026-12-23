//! Runs `mailroost` in this process against the fake server, with its daemon on a thread of the
//! test, an in-memory secret store and a temporary data directory.

use std::cell::RefCell;
use std::io::Cursor;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, PoisonError};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use mailroost_cli::{Context, Exit, PipedInput};
use mailroost_core::db::Database;
use mailroost_core::db::accounts::{self, Account};
use mailroost_core::secret_store::{
    InMemorySecretStore, Secret, SecretError, SecretKey, SecretStore,
};
use mailroost_daemon::protocol::socket_path;
use mailroost_daemon::server::{self, Config, Limits, ServeError, Timings};
use mailroost_testkit::{FakeServer, Folder, Message, Store};
use serde_json::Value;
use tempfile::TempDir;
use tokio::sync::oneshot;

pub const USER: &str = "user@example.test";
pub const PASSWORD: &str = "sentinel-password-4hd92";
pub const ALL_MAIL: &str = "[Gmail]/All Mail";

pub struct Run {
    pub exit: Exit,
    pub out: String,
    pub err: String,
}

impl Run {
    pub fn ok(self) -> Self {
        assert_eq!(self.exit, Exit::Success, "{}{}", self.out, self.err);
        self
    }

    pub fn json(&self) -> Value {
        serde_json::from_str(&self.out)
            .unwrap_or_else(|error| panic!("not JSON: {error}: {}{}", self.out, self.err))
    }
}

/// The in-memory store, which also remembers under which keys something was stored.
#[derive(Default)]
pub struct Recording {
    inner: InMemorySecretStore,
    stored: Mutex<Vec<SecretKey>>,
}

impl Recording {
    pub fn stored(&self) -> Vec<SecretKey> {
        self.stored
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }
}

impl SecretStore for Recording {
    fn get(&self, key: &SecretKey) -> Result<Secret, SecretError> {
        self.inner.get(key)
    }

    fn set(&self, key: &SecretKey, secret: &Secret) -> Result<(), SecretError> {
        self.stored
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(key.clone());
        self.inner.set(key, secret)
    }

    fn delete(&self, key: &SecretKey) -> Result<(), SecretError> {
        self.inner.delete(key)
    }
}

/// Long enough for anything a test waits for, on a loaded machine.
const PATIENCE: Duration = Duration::from_secs(30);
/// How long the server has to hear nothing before the background counts as finished.
const QUIET: Duration = Duration::from_millis(500);
const POLL: Duration = Duration::from_millis(10);

// why: the background makes no pass of its own after the one that follows a first `sync`, so that
// it cannot take the work, or the fault, that a test prepares for a command
fn timings() -> Timings {
    let never = Duration::from_secs(60 * 60);
    Timings {
        full_interval: never,
        full_gap: never,
        quick_interval: never,
        quick_gap: never,
        retry_first: never,
        retry_longest: never,
        lock_retry: Duration::from_millis(100),
        tick: Duration::from_millis(100),
        probe_interval: Duration::from_secs(1),
        stop_patience: Duration::from_secs(1),
        ..Timings::default()
    }
}

/// How to stop the daemon, and its thread.
type Running = (oneshot::Sender<()>, JoinHandle<Result<(), ServeError>>);

/// The daemon on its own thread, with what it was started with. Dropping it stops it.
struct Daemon {
    secrets: Arc<Recording>,
    roots: Vec<Vec<u8>>,
    running: Option<Running>,
}

impl Daemon {
    fn start(data_dir: PathBuf, secrets: Arc<Recording>, roots: Vec<Vec<u8>>) -> Self {
        let socket = socket_path(&data_dir);
        let config = Config {
            data_dir,
            secrets: Arc::clone(&secrets) as Arc<dyn SecretStore>,
            extra_roots: roots.clone(),
            limits: Limits::default(),
            timings: timings(),
        };
        let (stop, stopped) = oneshot::channel::<()>();
        let thread = thread::spawn(move || {
            let runtime = tokio::runtime::Builder::new_multi_thread()
                .worker_threads(2)
                .enable_all()
                .build()
                .expect("a runtime");
            runtime.block_on(server::serve(config, async {
                stopped.await.ok();
            }))
        });
        let started = Instant::now();
        while !socket.exists() {
            assert!(
                !thread.is_finished(),
                "the daemon ended: {:?}",
                thread.join()
            );
            assert!(started.elapsed() < PATIENCE, "the daemon did not start");
            thread::sleep(POLL);
        }
        Self {
            secrets,
            roots,
            running: Some((stop, thread)),
        }
    }
}

impl Drop for Daemon {
    fn drop(&mut self) {
        if let Some((stop, thread)) = self.running.take() {
            stop.send(()).ok();
            let ended = thread.join();
            if !thread::panicking() {
                ended.expect("the daemon").expect("the daemon served");
            }
        }
    }
}

/// One command against the daemon that serves `data_dir`, from any thread.
pub fn run_in(data_dir: &Path, args: &[&str], input: &str) -> Run {
    let mut input = PipedInput(Cursor::new(input.to_owned()));
    let (mut out, mut err) = (Vec::new(), Vec::new());
    let exit = mailroost_cli::run(
        std::iter::once("mailroost").chain(args.iter().copied()),
        Context {
            data_dir,
            input: &mut input,
            out: &mut out,
            err: &mut err,
            daemon: None,
        },
    );
    Run {
        exit,
        out: String::from_utf8(out).expect("the output is UTF-8"),
        err: String::from_utf8(err).expect("the errors are UTF-8"),
    }
}

pub struct Mailroost {
    // why: declared first, so that the daemon stops before its directory is removed
    daemon: RefCell<Option<Daemon>>,
    pub directory: TempDir,
    pub secrets: Arc<Recording>,
    pub roots: Vec<Vec<u8>>,
}

impl Mailroost {
    pub fn new() -> Self {
        Self {
            daemon: RefCell::new(None),
            directory: TempDir::new().expect("a temporary directory"),
            secrets: Arc::default(),
            roots: Vec::new(),
        }
    }

    /// Starts the daemon, or starts it anew when the authorities or the secret store that a test
    /// gives it have changed.
    fn start_daemon(&self) {
        let mut daemon = self.daemon.borrow_mut();
        let current = daemon.as_ref().is_some_and(|daemon| {
            daemon.roots == self.roots && Arc::ptr_eq(&daemon.secrets, &self.secrets)
        });
        if !current {
            drop(daemon.take());
            *daemon = Some(Daemon::start(
                self.directory.path().to_owned(),
                Arc::clone(&self.secrets),
                self.roots.clone(),
            ));
        }
    }

    /// Stops the daemon; the next command starts another one.
    pub fn stop_daemon(&self) {
        drop(self.daemon.borrow_mut().take());
    }

    /// Waits until the daemon, which watches the account on `server` after its first `sync`, has
    /// made the quick pass that follows. What a test changes afterwards is left to its commands.
    pub fn settle(&self, server: &FakeServer) {
        let started = Instant::now();
        let mut heard = (0, started);
        loop {
            let commands = server.commands();
            if commands.len() != heard.0 {
                heard = (commands.len(), Instant::now());
            }
            let watcher = commands
                .iter()
                .find(|received| received.line == "IDLE")
                .map(|received| received.connection);
            let passed = watcher.is_some_and(|watcher| {
                commands
                    .iter()
                    .any(|received| received.connection > watcher)
            });
            if passed && server.idling() == 1 && heard.1.elapsed() >= QUIET {
                return;
            }
            assert!(started.elapsed() < PATIENCE, "not settled: {commands:?}");
            thread::sleep(POLL);
        }
    }

    pub fn run(&self, args: &[&str], input: &str) -> Run {
        self.start_daemon();
        self.invoke(args, input)
    }

    fn invoke(&self, args: &[&str], input: &str) -> Run {
        run_in(self.directory.path(), args, input)
    }

    /// Runs one command with no daemon to answer it.
    pub fn without_daemon(&self, args: &[&str], input: &str) -> Run {
        self.stop_daemon();
        self.invoke(args, input)
    }

    pub fn command(&self, args: &[&str]) -> Run {
        self.run(args, "")
    }

    pub fn add_with(&self, server: &FakeServer, login: &str, password: &str) -> Run {
        let port = server.port().to_string();
        self.run(
            &[
                "account",
                "add",
                "--host",
                server.host(),
                "--port",
                &port,
                "--login",
                login,
            ],
            &format!("{password}\n"),
        )
    }

    /// Trusts the authority of `server` and adds its account.
    pub fn add(&mut self, server: &FakeServer) {
        self.roots.push(server.ca_der());
        self.add_with(server, USER, PASSWORD).ok();
    }

    pub fn accounts(&self) -> Vec<Account> {
        let database = Database::open(self.directory.path(), &*self.secrets).expect("open");
        accounts::list(database.connection()).expect("accounts")
    }

    /// Subjects that `search` finds, newest first.
    pub fn subjects(&self, args: &[&str]) -> Vec<String> {
        let args: Vec<&str> = ["search", "--json"].iter().chain(args).copied().collect();
        results(&self.command(&args).ok().json())
            .iter()
            .map(|entry| text(&entry["untrusted_content"]["subject"]))
            .collect()
    }

    /// The only message that `search` finds for these words.
    pub fn id_of(&self, words: &str) -> String {
        let found = self.command(&["search", "--json", words]).ok().json();
        let found = results(&found);
        assert_eq!(found.len(), 1, "{words}: {found:?}");
        found[0]["id"].to_string()
    }
}

pub fn results(json: &Value) -> &[Value] {
    json["results"].as_array().expect("a list of results")
}

pub fn text(value: &Value) -> String {
    value.as_str().expect("a string").to_owned()
}

pub fn store() -> Store {
    Store::new(USER, PASSWORD)
}

/// An inbox with `report-1` to `report-N`, a day apart, the last one the newest.
pub fn inbox_of(count: u32) -> Store {
    let mut store = store();
    store.add_folder(Folder::new("INBOX"));
    for n in 1..=count {
        let message = Message::plain(&format!("report-{n}"), "weekly").received_on(2026, 1, n);
        store.add("INBOX", message);
    }
    store
}

pub fn gmail_store() -> Store {
    let mut store = store();
    store.gmail = true;
    store.add_folder(Folder::new("INBOX"));
    store.add_folder(Folder::new(ALL_MAIL).attribute("\\All"));
    store
}
