//! Runs `mailroost` in this process against the fake server, an in-memory secret store and a
//! temporary data directory.

use std::io::Cursor;
use std::sync::{Mutex, PoisonError};

use mailroost_cli::{Context, Exit, PipedInput};
use mailroost_core::db::Database;
use mailroost_core::db::accounts::{self, Account};
use mailroost_core::secret_store::{
    InMemorySecretStore, Secret, SecretError, SecretKey, SecretStore,
};
use mailroost_testkit::{FakeServer, Folder, Message, Store};
use serde_json::Value;
use tempfile::TempDir;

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

pub struct Mailroost {
    pub directory: TempDir,
    pub secrets: Recording,
    pub roots: Vec<Vec<u8>>,
}

impl Mailroost {
    pub fn new() -> Self {
        Self {
            directory: TempDir::new().expect("a temporary directory"),
            secrets: Recording::default(),
            roots: Vec::new(),
        }
    }

    pub fn run(&self, args: &[&str], input: &str) -> Run {
        let mut input = PipedInput(Cursor::new(input.to_owned()));
        let (mut out, mut err) = (Vec::new(), Vec::new());
        let exit = mailroost_cli::run(
            std::iter::once("mailroost").chain(args.iter().copied()),
            Context {
                data_dir: self.directory.path(),
                secrets: &self.secrets,
                extra_roots: &self.roots,
                input: &mut input,
                out: &mut out,
                err: &mut err,
            },
        );
        Run {
            exit,
            out: String::from_utf8(out).expect("the output is UTF-8"),
            err: String::from_utf8(err).expect("the errors are UTF-8"),
        }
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
        let database = Database::open(self.directory.path(), &self.secrets).expect("open");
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
