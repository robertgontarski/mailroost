//! The daemon on a thread of the test with an in-memory secret store and a temporary data
//! directory, and an MCP client that speaks JSON-RPC lines to the server over an in-memory pipe.

use std::num::NonZeroU16;
use std::sync::Arc;
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use mailroost_core::secret_store::{InMemorySecretStore, SecretStore};
use mailroost_daemon::client::Client;
use mailroost_daemon::protocol::{AccessLevel, Password, Request, Response, Role, socket_path};
use mailroost_daemon::server::{self, Config, Limits, ServeError, Timings};
use mailroost_mcp::ServeError as McpError;
use mailroost_testkit::{FakeServer, Folder, Message, Store};
use serde_json::{Value, json};
use tempfile::TempDir;
use tokio::io::{
    AsyncBufReadExt as _, AsyncWriteExt as _, BufReader, DuplexStream, ReadHalf, WriteHalf,
};
use tokio::runtime::Runtime;
use tokio::sync::oneshot;
use tokio::task;
use tokio::time;

pub const USER: &str = "user@example.test";
const PASSWORD: &str = "sentinel-password-4hd92";

/// The most characters of the text of one result.
pub const LIMIT: usize = 40_000;

/// Long enough for anything a test waits for, on a loaded machine.
const PATIENCE: Duration = Duration::from_secs(60);
const POLL: Duration = Duration::from_millis(10);
const NEVER: Duration = Duration::from_secs(60 * 60);

// why: no pass is made on a timer, so that nothing changes while a test reads
fn quiet() -> Timings {
    Timings {
        full_interval: NEVER,
        full_gap: NEVER,
        quick_interval: NEVER,
        quick_gap: NEVER,
        retry_first: NEVER,
        retry_longest: NEVER,
        lock_retry: Duration::from_millis(50),
        tick: Duration::from_millis(50),
        probe_interval: Duration::from_secs(1),
        stop_patience: Duration::from_secs(1),
        ..Timings::default()
    }
}

fn runtime() -> Runtime {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("a runtime")
}

pub fn inbox(messages: impl IntoIterator<Item = Message>) -> Store {
    inbox_of(USER, messages)
}

/// [`inbox`] for another login.
pub fn inbox_of(login: &str, messages: impl IntoIterator<Item = Message>) -> Store {
    let mut store = Store::new(login, PASSWORD);
    store.add_folder(Folder::new("INBOX"));
    for message in messages {
        store.add("INBOX", message);
    }
    store
}

pub fn gmail(messages: impl IntoIterator<Item = Message>) -> Store {
    let mut store = Store::new(USER, PASSWORD);
    store.gmail = true;
    store.add_folder(Folder::new("INBOX"));
    store.add_folder(Folder::new("[Gmail]/All Mail").attribute("\\All"));
    for message in messages {
        store.add("[Gmail]/All Mail", message);
    }
    store
}

/// Gives the store the folders that changes of drafts need.
pub fn with_drafts(mut store: Store) -> Store {
    store.add_folder(Folder::new("Drafts").attribute("\\Drafts"));
    store.add_folder(Folder::new("Trash").attribute("\\Trash"));
    store
}

type Running = (oneshot::Sender<()>, JoinHandle<Result<(), ServeError>>);

pub struct Daemon {
    // why: declared first, so that the daemon stops before its directory is removed
    running: Option<Running>,
    pub directory: TempDir,
    secrets: Arc<InMemorySecretStore>,
    roots: Vec<Vec<u8>>,
}

impl Daemon {
    pub fn new(servers: &[&FakeServer]) -> Self {
        Self {
            running: None,
            directory: TempDir::new().expect("a temporary directory"),
            secrets: Arc::default(),
            roots: servers.iter().map(|server| server.ca_der()).collect(),
        }
    }

    /// Started, with the accounts of these servers added and synchronized, none open to agents.
    pub fn with(servers: &[&FakeServer]) -> (Self, Vec<i64>) {
        let logins: Vec<_> = servers.iter().map(|server| (*server, USER)).collect();
        Self::with_logins(&logins)
    }

    /// [`Self::with`] accounts of these logins.
    pub fn with_logins(accounts: &[(&FakeServer, &str)]) -> (Self, Vec<i64>) {
        let servers: Vec<_> = accounts.iter().map(|(server, _)| *server).collect();
        let mut daemon = Self::new(&servers);
        daemon.start();
        // why: accounts are synchronized side by side, so one `sync` for all of them would not say
        // whose mail gets the lower numbers
        let accounts = accounts
            .iter()
            .map(|(server, login)| {
                let account = daemon.add(server, login);
                daemon.sync();
                account
            })
            .collect();
        (daemon, accounts)
    }

    /// [`Self::with`] one account, which is open to agents.
    pub fn open(server: &FakeServer) -> Self {
        let (daemon, accounts) = Self::with(&[server]);
        daemon.agent_access(accounts[0], true);
        daemon
    }

    pub fn start(&mut self) {
        self.start_with(Arc::clone(&self.secrets) as Arc<dyn SecretStore>);
    }

    pub fn start_with(&mut self, secrets: Arc<dyn SecretStore>) {
        let config = Config {
            data_dir: self.directory.path().to_owned(),
            secrets,
            extra_roots: self.roots.clone(),
            limits: Limits::default(),
            timings: quiet(),
        };
        let (stop, stopped) = oneshot::channel::<()>();
        let thread = thread::spawn(move || {
            runtime().block_on(server::serve(config, async {
                stopped.await.ok();
            }))
        });
        let socket = socket_path(self.directory.path());
        let started = Instant::now();
        while std::os::unix::net::UnixStream::connect(&socket).is_err() {
            assert!(!thread.is_finished(), "the daemon ended");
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

    /// Every answer of a request of the user.
    fn ask(&self, request: &Request) -> Vec<Response> {
        runtime().block_on(async {
            let socket = socket_path(self.directory.path());
            let mut client = Client::connect(&socket, Role::User)
                .await
                .expect("connect to the daemon");
            client.send(request).await.expect("send the request");
            let mut responses = Vec::new();
            loop {
                let response = time::timeout(PATIENCE, client.receive())
                    .await
                    .expect("an answer in time")
                    .unwrap_or_else(|error| panic!("the request failed: {error}"));
                let more =
                    matches!(request, Request::Sync { .. }) && !matches!(response, Response::Done);
                responses.push(response);
                if !more {
                    return responses;
                }
            }
        })
    }

    fn add(&self, server: &FakeServer, login: &str) -> i64 {
        let request = Request::AccountAdd {
            host: "localhost".to_owned(),
            port: NonZeroU16::new(server.port()).expect("a port"),
            login: login.to_owned(),
            password: Password::new(PASSWORD.to_owned()),
        };
        match self.ask(&request).pop() {
            Some(Response::AccountAdded(account)) => account.number(),
            _ => panic!("the account was not added"),
        }
    }

    fn sync(&self) {
        let responses = self.ask(&Request::Sync {
            account: None,
            limit: None,
            allow_mass_delete: false,
        });
        assert!(
            !responses
                .iter()
                .any(|response| matches!(response, Response::AccountFailed { .. })),
            "the synchronization failed"
        );
    }

    pub fn agent_access(&self, account: i64, allowed: bool) {
        let level = if allowed {
            AccessLevel::Draft
        } else {
            AccessLevel::Off
        };
        let request = Request::AgentAccess {
            account,
            level: Some(level),
            organize: None,
        };
        assert!(matches!(
            self.ask(&request).pop(),
            Some(Response::AgentAccessSet(_))
        ));
    }

    /// The number of the only message the user finds by these words.
    pub fn id_of(&self, words: &str) -> i64 {
        let request = Request::Search {
            account: None,
            text: words.to_owned(),
            from: None,
            max: None,
        };
        match self.ask(&request).pop() {
            Some(Response::Found(found)) => {
                assert_eq!(found.results.len(), 1, "{words}");
                found.results[0].id
            }
            _ => panic!("no results"),
        }
    }

    /// The whole message as the daemon gives it, the reference for what the parts add up to.
    pub fn whole(&self, id: i64) -> Value {
        match self.ask(&Request::Read { id }).pop() {
            Some(Response::Message(message)) => {
                serde_json::to_value(*message).expect("the message as JSON")
            }
            _ => panic!("no message"),
        }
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

/// The answer of a tool: the line as it came, and its text.
pub struct Answer {
    pub line: String,
    pub text: String,
    pub failed: bool,
}

impl Answer {
    #[track_caller]
    pub fn json(&self) -> Value {
        assert!(!self.failed, "the tool failed: {}", self.text);
        serde_json::from_str(&self.text).expect("JSON")
    }

    #[track_caller]
    pub fn error(&self) -> &str {
        assert!(self.failed, "the tool did not fail: {}", self.text);
        &self.text
    }
}

/// An MCP client with the server on its own side of the pipe.
pub struct Mcp {
    output: BufReader<ReadHalf<DuplexStream>>,
    input: WriteHalf<DuplexStream>,
    server: task::JoinHandle<Result<(), McpError>>,
    // why: declared last, as the streams and the task belong to it
    runtime: Runtime,
    last_id: u64,
}

impl Mcp {
    /// A session that is initialized, for the data directory of `daemon`.
    pub fn connect(daemon: &Daemon) -> Self {
        let runtime = runtime();
        let (client, server) = tokio::io::duplex(1024 * 1024);
        let (input, output) = tokio::io::split(server);
        let data_dir = daemon.directory.path().to_owned();
        let server =
            runtime.spawn(async move { mailroost_mcp::serve(&data_dir, input, output).await });
        let (output, input) = tokio::io::split(client);
        let mut mcp = Self {
            output: BufReader::new(output),
            input,
            server,
            runtime,
            last_id: 0,
        };
        let greeting = mcp.request(
            "initialize",
            &json!({
                "protocolVersion": "2025-06-18",
                "capabilities": {},
                "clientInfo": {"name": "test", "version": "1"}
            }),
        );
        assert!(greeting.contains("\"serverInfo\""), "{greeting}");
        mcp.send(&json!({"jsonrpc": "2.0", "method": "notifications/initialized"}));
        mcp
    }

    fn send(&mut self, message: &Value) {
        let line = format!("{message}\n");
        self.runtime
            .block_on(self.input.write_all(line.as_bytes()))
            .expect("write to the server");
    }

    /// The line that answers this request, checked to be one of the protocol.
    pub fn request(&mut self, method: &str, params: &Value) -> String {
        self.last_id += 1;
        let id = self.last_id;
        self.send(&json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params}));
        let mut line = String::new();
        self.runtime.block_on(async {
            time::timeout(PATIENCE, self.output.read_line(&mut line))
                .await
                .expect("an answer in time")
                .expect("read from the server");
        });
        let message: Value = serde_json::from_str(&line).expect("a line of the protocol");
        assert_eq!(message["jsonrpc"], "2.0", "{line}");
        assert_eq!(message["id"], id, "{line}");
        line
    }

    /// The next answer of this session is the same line as the one of a session with as many
    /// requests before it.
    pub fn call(&mut self, tool: &str, arguments: &Value) -> Answer {
        let line = self.request("tools/call", &json!({"name": tool, "arguments": arguments}));
        let message: Value = serde_json::from_str(&line).expect("JSON");
        let result = &message["result"];
        let content = result["content"].as_array().expect("a result with content");
        assert_eq!(content.len(), 1, "{line}");
        let text = content[0]["text"].as_str().expect("text").to_owned();
        assert!(
            text.chars().count() <= LIMIT,
            "{} characters",
            text.chars().count()
        );
        Answer {
            text,
            failed: result["isError"] == true,
            line,
        }
    }

    /// Every part of a long result, following `next_cursor`.
    pub fn parts(&mut self, tool: &str, arguments: &Value) -> Vec<Value> {
        let mut parts = Vec::new();
        let mut arguments = arguments.clone();
        loop {
            let part = self.call(tool, &arguments).json();
            let next = part.get("next_cursor").cloned();
            parts.push(part);
            match next {
                Some(cursor) => arguments["cursor"] = cursor,
                None => return parts,
            }
            assert!(parts.len() < 500, "the parts do not end");
        }
    }

    /// Ends the input and waits for the server to end.
    pub fn close(self) {
        let Self {
            output,
            mut input,
            server,
            runtime,
            ..
        } = self;
        runtime.block_on(async {
            input.shutdown().await.expect("end the input");
            drop(input);
            drop(output);
            let ended = time::timeout(PATIENCE, server)
                .await
                .expect("an end in time");
            ended.expect("the server task").expect("a clean end");
        });
    }
}
