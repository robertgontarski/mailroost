mod common;

use std::fmt::Write as _;
use std::fs;
use std::path::Path;
use std::sync::atomic::{AtomicUsize, Ordering};

use mailroost_core::db::messages::{self, Address, AddressRole, MessageText};
use mailroost_core::db::{Database, DbError, accounts, actions};
use mailroost_core::secret_store::{
    InMemorySecretStore, Secret, SecretError, SecretKey, SecretStore,
};
use rusqlite::{Connection, ErrorCode};
use tempfile::TempDir;

const KEY: SecretKey = SecretKey::DatabaseKeyV1;
const DB: &str = "mailroost.db";
const WAL: &str = "mailroost.db-wal";
const PLAINTEXT_HEADER: &[u8] = b"SQLite format 3";
// why: one lowercase word, so the search index would hold it byte for byte as well
const MARKER: &str = "zqxvmarker7391fragment";

/// A store whose reads fail or lie while its writes succeed, as a keychain can.
struct UnreadableStore {
    read: Result<Vec<u8>, SecretError>,
    missing_first: bool,
    reads: AtomicUsize,
    writes: AtomicUsize,
}

impl UnreadableStore {
    fn new(read: Result<Vec<u8>, SecretError>, missing_first: bool) -> Self {
        Self {
            read,
            missing_first,
            reads: AtomicUsize::new(0),
            writes: AtomicUsize::new(0),
        }
    }
}

impl SecretStore for UnreadableStore {
    fn get(&self, _key: &SecretKey) -> Result<Secret, SecretError> {
        if self.reads.fetch_add(1, Ordering::SeqCst) == 0 && self.missing_first {
            return Err(SecretError::Missing);
        }
        self.read.clone().map(Secret::new)
    }

    fn set(&self, _key: &SecretKey, _secret: &Secret) -> Result<(), SecretError> {
        self.writes.fetch_add(1, Ordering::SeqCst);
        Ok(())
    }

    fn delete(&self, _key: &SecretKey) -> Result<(), SecretError> {
        panic!("opening a database never deletes a secret");
    }
}

fn contains(path: &Path, needle: &str) -> bool {
    fs::read(path)
        .expect("database file is readable")
        .windows(needle.len())
        .any(|window| window == needle.as_bytes())
}

fn size(path: &Path) -> u64 {
    fs::metadata(path).expect("database file exists").len()
}

/// The files that hold data; `-shm` is only an index that any reader may rewrite.
fn snapshot(directory: &Path) -> Vec<Option<Vec<u8>>> {
    [DB, WAL, "mailroost.db-journal"]
        .iter()
        .map(|name| fs::read(directory.join(name)).ok())
        .collect()
}

fn connect_with(path: &Path, key: &Secret) -> Connection {
    let mut hex = String::from("x'");
    for byte in key.expose() {
        write!(hex, "{byte:02x}").expect("writing into a String");
    }
    hex.push('\'');
    let connection = Connection::open(path).expect("open the file");
    connection
        .pragma_update(None, "key", &hex)
        .expect("set the key");
    connection
}

fn schema_objects(connection: &Connection) -> rusqlite::Result<i64> {
    connection.query_row("SELECT count(*) FROM sqlite_master", [], |row| row.get(0))
}

fn marked_message(database: &mut Database) -> messages::MessageId {
    let account = accounts::insert(database.connection(), &common::new_account("user"))
        .expect("insert account");
    let mut message = common::message(
        account,
        MessageText {
            subject: MARKER.to_owned(),
            sender: MARKER.to_owned(),
            recipients: MARKER.to_owned(),
            body: format!("{MARKER} ").repeat(50),
        },
    );
    message.html = Some(format!("<p>{MARKER}</p>"));
    message.labels.insert(MARKER.to_owned());
    message.addresses.insert(
        AddressRole::To,
        vec![Address {
            name: Some(MARKER.to_owned()),
            address: format!("{MARKER}@example.test"),
        }],
    );
    messages::insert(database.connection(), &message).expect("insert message")
}

/// A database with one message, closed, and the store that holds its key.
fn existing_database() -> (TempDir, InMemorySecretStore) {
    let directory = TempDir::new().expect("temporary directory");
    let secrets = InMemorySecretStore::new();
    let mut database = Database::open(directory.path(), &secrets).expect("create the database");
    marked_message(&mut database);
    drop(database);
    (directory, secrets)
}

/// The same, as a crash leaves it: the latest rows are still only in the write-ahead log.
fn crashed_database() -> (TempDir, InMemorySecretStore) {
    let source = TempDir::new().expect("temporary directory");
    let secrets = InMemorySecretStore::new();
    let mut database = Database::open(source.path(), &secrets).expect("create the database");
    marked_message(&mut database);
    let copy = TempDir::new().expect("temporary directory");
    for name in [DB, WAL] {
        fs::copy(source.path().join(name), copy.path().join(name)).expect("copy while open");
    }
    assert!(size(&copy.path().join(WAL)) > 0, "the log holds data");
    (copy, secrets)
}

#[test]
fn mail_content_is_found_neither_in_the_database_file_nor_in_its_log() {
    let directory = TempDir::new().expect("temporary directory");
    let secrets = InMemorySecretStore::new();
    let mut database = Database::open(directory.path(), &secrets).expect("create the database");
    let (file, log) = (directory.path().join(DB), directory.path().join(WAL));
    let log_before = size(&log);

    let id = marked_message(&mut database);

    let stored = messages::read(database.connection(), id)
        .expect("read the message")
        .expect("the message is there");
    assert!(stored.text.body.contains(MARKER), "the marker is stored");
    assert!(size(&log) > log_before, "the marker's pages are in the log");
    assert!(!contains(&file, MARKER));
    assert!(!contains(&log, MARKER));

    drop(database);

    assert!(size(&file) > 4096, "the log was merged into the file");
    assert!(!contains(&file, MARKER));
    assert!(!fs::read(&file).expect("read").starts_with(PLAINTEXT_HEADER));
    if log.exists() {
        assert!(!contains(&log, MARKER));
    }
}

#[test]
fn the_leak_check_finds_the_marker_in_an_unencrypted_database() {
    let directory = TempDir::new().expect("temporary directory");
    let file = directory.path().join(DB);
    let connection = Connection::open(&file).expect("plain database");
    connection
        .query_row("PRAGMA journal_mode = WAL", [], |_| Ok(()))
        .expect("WAL");
    connection
        .execute_batch("CREATE TABLE t (x TEXT)")
        .expect("table");
    connection
        .execute("INSERT INTO t VALUES (?1)", [MARKER])
        .expect("row");

    assert!(contains(&directory.path().join(WAL), MARKER));
    drop(connection);
    assert!(contains(&file, MARKER));
    assert!(fs::read(&file).expect("read").starts_with(PLAINTEXT_HEADER));
}

#[test]
fn the_database_cannot_be_read_without_its_key_or_with_another_one() {
    let (directory, secrets) = existing_database();
    let file = directory.path().join(DB);
    let right = secrets.get(&KEY).expect("stored key");

    let without = Connection::open(&file).expect("open the file");
    let other = connect_with(&file, &Secret::new([0x5c; 32]));
    for connection in [without, other] {
        let error = schema_objects(&connection).expect_err("unreadable");
        assert_eq!(error.sqlite_error_code(), Some(ErrorCode::NotADatabase));
    }
    assert!(schema_objects(&connect_with(&file, &right)).expect("right key") > 0);
}

#[test]
fn open_refuses_a_wrong_key_and_leaves_the_files_untouched() {
    for (directory, secrets) in [existing_database(), crashed_database()] {
        let right = secrets.get(&KEY).expect("stored key");
        let before = snapshot(directory.path());
        for (stored, expected) in [
            (vec![0x5c; 32], DbError::WrongKeyOrDamaged),
            (vec![0x5c; 31], DbError::KeyLength { found: 31 }),
        ] {
            secrets
                .set(&KEY, &Secret::new(stored))
                .expect("replace the key");

            let error = Database::open(directory.path(), &secrets).expect_err("wrong key");

            assert_eq!(error, expected);
            assert!(snapshot(directory.path()) == before, "files changed");
        }
        secrets.set(&KEY, &right).expect("restore the key");
        Database::open(directory.path(), &secrets).expect("the right key still opens it");
    }
}

#[test]
fn open_leaves_an_existing_database_untouched_when_the_store_has_no_key() {
    for (directory, _) in [existing_database(), crashed_database()] {
        let empty = InMemorySecretStore::new();
        let before = snapshot(directory.path());

        let error = Database::open(directory.path(), &empty).expect_err("no key");

        assert_eq!(error, DbError::KeyMissing);
        assert!(snapshot(directory.path()) == before, "files changed");
        assert_eq!(empty.get(&KEY).err(), Some(SecretError::Missing));
    }
}

#[test]
fn a_store_that_cannot_be_read_never_leads_to_a_new_key_or_file() {
    let (existing, _) = existing_database();
    let before = snapshot(existing.path());
    for failure in [
        SecretError::Locked,
        SecretError::AccessRefused,
        SecretError::Backend { status: Some(-1) },
    ] {
        let fresh = TempDir::new().expect("temporary directory");
        for directory in [fresh.path(), existing.path()] {
            let secrets = UnreadableStore::new(Err(failure), false);

            let error = Database::open(directory, &secrets).expect_err("unreadable store");

            assert_eq!(error, DbError::SecretStore(failure));
            assert_eq!(secrets.writes.load(Ordering::SeqCst), 0, "{failure:?}");
        }
        assert!(!fresh.path().join(DB).exists(), "{failure:?}");
        assert!(snapshot(existing.path()) == before, "{failure:?}");
    }
}

#[test]
fn no_database_is_created_when_the_store_does_not_keep_the_new_key() {
    for (read_back, expected) in [
        (Ok(vec![0x5c; 32]), DbError::KeyNotStored),
        (Err(SecretError::Missing), DbError::KeyNotStored),
        (
            Err(SecretError::Locked),
            DbError::SecretStore(SecretError::Locked),
        ),
    ] {
        let directory = TempDir::new().expect("temporary directory");
        let secrets = UnreadableStore::new(read_back, true);

        let error = Database::open(directory.path(), &secrets).expect_err("key not kept");

        assert_eq!(error, expected);
        assert_eq!(secrets.writes.load(Ordering::SeqCst), 1);
        assert!(!directory.path().join(DB).exists());
    }
}

#[test]
fn a_key_left_by_an_interrupted_first_run_is_reused() {
    for empty_file_left in [false, true] {
        let directory = TempDir::new().expect("temporary directory");
        let file = directory.path().join(DB);
        if empty_file_left {
            fs::write(&file, b"").expect("empty file");
        }
        let secrets = InMemorySecretStore::new();
        secrets
            .set(&KEY, &Secret::new([0xa7; 32]))
            .expect("left-over key");

        drop(Database::open(directory.path(), &secrets).expect("finish the first run"));

        assert_eq!(secrets.get(&KEY).expect("key").expose(), [0xa7; 32]);
        let connection = connect_with(&file, &Secret::new([0xa7; 32]));
        assert!(schema_objects(&connection).expect("that key opens the file") > 0);
    }
}

#[test]
fn an_unencrypted_database_is_refused_and_left_as_it_was() {
    let directory = TempDir::new().expect("temporary directory");
    let connection = Connection::open(directory.path().join(DB)).expect("plain database");
    connection
        .execute_batch("CREATE TABLE t (x TEXT)")
        .expect("table");
    drop(connection);
    let secrets = InMemorySecretStore::new();
    secrets.set(&KEY, &Secret::new([0xa7; 32])).expect("key");
    let before = snapshot(directory.path());

    let error = Database::open(directory.path(), &secrets).expect_err("plaintext file");

    assert_eq!(error, DbError::WrongKeyOrDamaged);
    assert!(snapshot(directory.path()) == before, "files changed");
}

#[test]
fn a_database_from_a_newer_version_is_reported_and_left_untouched() {
    let source = TempDir::new().expect("temporary directory");
    let secrets = InMemorySecretStore::new();
    drop(Database::open(source.path(), &secrets).expect("create the database"));
    let newer = connect_with(&source.path().join(DB), &secrets.get(&KEY).expect("key"));
    let current: u32 = newer
        .query_row("PRAGMA user_version", [], |row| row.get(0))
        .expect("schema version");
    newer
        .pragma_update(None, "user_version", current + 1)
        .expect("pretend to be newer");
    // why: copied while open, so the new version is still only in the write-ahead log
    let directory = TempDir::new().expect("temporary directory");
    for name in [DB, WAL] {
        fs::copy(source.path().join(name), directory.path().join(name)).expect("copy");
    }
    let before = snapshot(directory.path());

    let error = Database::open(directory.path(), &secrets).expect_err("newer schema");

    assert_eq!(
        error,
        DbError::NewerSchema {
            found: current + 1,
            supported: current
        }
    );
    assert!(error.to_string().contains("newer Mailroost"), "{error}");
    assert!(snapshot(directory.path()) == before, "files changed");
}

#[test]
fn error_texts_contain_neither_the_key_nor_sql() {
    let directory = TempDir::new().expect("temporary directory");
    let secrets = InMemorySecretStore::new();
    secrets.set(&KEY, &Secret::new([0xa7; 32])).expect("key");
    let database = Database::open(directory.path(), &secrets).expect("create the database");
    let account = common::new_account(MARKER);
    accounts::insert(database.connection(), &account).expect("first insert");
    let mut errors =
        vec![accounts::insert(database.connection(), &account).expect_err("duplicate account")];
    drop(database);

    secrets.set(&KEY, &Secret::new([0xb9; 32])).expect("key");
    errors.push(Database::open(directory.path(), &secrets).expect_err("wrong key"));
    secrets.set(&KEY, &Secret::new([0xa7; 31])).expect("key");
    errors.push(Database::open(directory.path(), &secrets).expect_err("short key"));
    errors.push(
        Database::open(directory.path(), &InMemorySecretStore::new()).expect_err("missing key"),
    );
    secrets.set_failure(Some(SecretError::AccessRefused));
    errors.push(Database::open(directory.path(), &secrets).expect_err("refused"));

    for error in errors {
        let text = format!("{error} {error:?}").to_lowercase();
        for forbidden in [
            "a7a7", "b9b9", "167, 167", "185, 185", "insert", "select", "pragma", "account.",
            MARKER,
        ] {
            assert!(!text.contains(forbidden), "{forbidden:?} in {text}");
        }
    }
}

#[cfg(target_os = "macos")]
#[test]
fn the_database_is_encrypted_with_commoncrypto() {
    let directory = TempDir::new().expect("temporary directory");
    let database =
        Database::open(directory.path(), &InMemorySecretStore::new()).expect("create the database");

    let provider: String = database
        .connection()
        .query_row("PRAGMA cipher_provider", [], |row| row.get(0))
        .expect("cipher provider");

    assert_eq!(provider, "commoncrypto");
}

#[test]
fn a_database_of_stage_1_opens_with_its_data_and_agent_access_off() {
    let secrets = InMemorySecretStore::new();
    let keyed = TempDir::new().expect("temporary directory");
    drop(Database::open(keyed.path(), &secrets).expect("make a key"));
    let directory = TempDir::new().expect("temporary directory");
    let old = connect_with(&directory.path().join(DB), &secrets.get(&KEY).expect("key"));
    old.execute_batch(include_str!("../src/db/migrations/0001_initial_schema.sql"))
        .expect("the schema of stage 1");
    old.execute_batch(
        "INSERT INTO account (id, uuid, kind, host, port, login, sync_limit_count)
             VALUES (7, '0f9d3f4e-8a41-4c53-9d6e-0d5a3b1c2e4f', 'imap', 'imap.example.test',
                     993, 'user', 500);
         INSERT INTO message (id, account_id, size, body_state) VALUES (3, 7, 10, 'complete');
         INSERT INTO message_text (message_id, subject, body) VALUES (3, 'kept', 'stored before');
         PRAGMA user_version = 1;",
    )
    .expect("the data of stage 1");
    drop(old);

    let database = Database::open(directory.path(), &secrets).expect("open");

    let connection = database.connection();
    let accounts = accounts::list(connection).expect("accounts");
    assert_eq!(accounts.len(), 1);
    assert_eq!(
        (accounts[0].row_id.0, accounts[0].login.as_str()),
        (7, "user")
    );
    assert_eq!(accounts[0].agent_level, accounts::AgentLevel::None);
    let kept = messages::read(connection, messages::MessageId(3))
        .expect("read")
        .expect("the message");
    assert_eq!(
        (kept.text.subject.as_str(), kept.text.body.as_str()),
        ("kept", "stored before")
    );
    let found: i64 = connection
        .query_row(
            "SELECT rowid FROM message_fts WHERE message_fts MATCH 'before'",
            [],
            |row| row.get(0),
        )
        .expect("still indexed");
    assert_eq!(found, 3);
}

#[test]
fn a_database_of_stage_2_keeps_its_data_and_an_open_account_may_draft_but_not_organize() {
    let secrets = InMemorySecretStore::new();
    let keyed = TempDir::new().expect("temporary directory");
    drop(Database::open(keyed.path(), &secrets).expect("make a key"));
    let directory = TempDir::new().expect("temporary directory");
    let old = connect_with(&directory.path().join(DB), &secrets.get(&KEY).expect("key"));
    for schema in [
        include_str!("../src/db/migrations/0001_initial_schema.sql"),
        include_str!("../src/db/migrations/0002_agent_access.sql"),
        include_str!("../src/db/migrations/0003_message_references.sql"),
    ] {
        old.execute_batch(schema).expect("the schema of stage 2");
    }
    old.execute_batch(
        "INSERT INTO account (id, uuid, kind, host, port, login, agent_access)
             VALUES (1, '0f9d3f4e-8a41-4c53-9d6e-0d5a3b1c2e4f', 'imap', 'imap.example.test',
                     993, 'open', 1),
                    (2, '1f9d3f4e-8a41-4c53-9d6e-0d5a3b1c2e4f', 'imap', 'imap.example.test',
                     993, 'closed', 0);
         INSERT INTO message (id, account_id, size, body_state) VALUES (3, 1, 10, 'complete');
         INSERT INTO message_text (message_id, subject, body) VALUES (3, 'kept', 'stored before');
         PRAGMA user_version = 3;",
    )
    .expect("the data of stage 2");
    drop(old);

    let mut database = Database::open(directory.path(), &secrets).expect("open");

    let listed: Vec<_> = accounts::list(database.connection())
        .expect("accounts")
        .into_iter()
        .map(|account| (account.login, account.agent_level, account.agent_organize))
        .collect();
    assert_eq!(
        listed,
        [
            ("open".to_owned(), accounts::AgentLevel::Draft, false),
            ("closed".to_owned(), accounts::AgentLevel::None, false),
        ]
    );
    let kept = messages::read(database.connection(), messages::MessageId(3))
        .expect("read")
        .expect("the message");
    assert_eq!(
        (kept.text.subject.as_str(), kept.text.body.as_str()),
        ("kept", "stored before")
    );
    let entry = actions::NewEntry {
        happened_at: 1,
        action: actions::Action::Read,
        account: None,
        message: None,
        outcome: Some(actions::Outcome::Done),
    };
    actions::add(database.connection_mut(), &entry).expect("the log takes entries");
    let logged = actions::list(database.connection(), 0, 10).expect("the log");
    assert_eq!(logged.len(), 1);
}
