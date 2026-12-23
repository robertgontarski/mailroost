//! Threads read from a real SQLCipher database, for new mail and for mail stored by stage 1.

mod common;

use std::collections::BTreeSet;
use std::fmt::Write as _;
use std::sync::mpsc;
use std::thread;
use std::time::Duration;

use mailroost_core::db::accounts::{self, AccountRowId};
use mailroost_core::db::messages::{self, GmailIds, Message, MessageId, MessageText};
use mailroost_core::db::{Database, threads};
use mailroost_core::secret_store::{InMemorySecretStore, SecretKey, SecretStore};
use rusqlite::{Connection, params};
use tempfile::TempDir;

// why: far above what a slow machine needs, so only a walk that does not end in practice fails
const DEADLINE: Duration = Duration::from_secs(120);

/// The identifying headers of one message.
#[derive(Clone, Copy, Default)]
struct Headers<'a> {
    message_id: Option<&'a str>,
    in_reply_to: Option<&'a str>,
    references: Option<&'a str>,
}

fn headers<'a>(message_id: &'a str, in_reply_to: &'a str, references: &'a str) -> Headers<'a> {
    let present = |value: &'a str| (!value.is_empty()).then_some(value);
    Headers {
        message_id: present(message_id),
        in_reply_to: present(in_reply_to),
        references: present(references),
    }
}

fn mail(account: AccountRowId, headers: Headers<'_>) -> Message {
    let mut message = common::message(account, MessageText::default());
    message.message_id = headers.message_id.map(str::to_owned);
    message.in_reply_to = headers.in_reply_to.map(str::to_owned);
    message.references = headers.references.map(str::to_owned);
    message
}

struct Fixture {
    database: Database,
    account: AccountRowId,
    _directory: TempDir,
}

impl Fixture {
    fn new() -> Self {
        let directory = TempDir::new().expect("temporary directory");
        let database = Database::open(directory.path(), &InMemorySecretStore::new()).expect("open");
        let account = accounts::insert(database.connection(), &common::new_account("user"))
            .expect("insert the account");
        Self {
            database,
            account,
            _directory: directory,
        }
    }

    fn other_account(&self) -> AccountRowId {
        accounts::insert(self.database.connection(), &common::new_account("other"))
            .expect("insert the account")
    }

    fn insert(&self, message: &Message) -> MessageId {
        messages::insert(self.database.connection(), message).expect("insert the message")
    }

    fn add(&self, headers: Headers<'_>) -> MessageId {
        self.insert(&mail(self.account, headers))
    }

    fn add_gmail(
        &self,
        account: AccountRowId,
        number: u64,
        thread: u64,
        headers: Headers<'_>,
    ) -> MessageId {
        let mut message = mail(account, headers);
        message.gmail = Some(GmailIds {
            message: number,
            thread: Some(thread),
        });
        self.insert(&message)
    }
}

/// The ids of the thread of `id`, and whether it was cut.
fn thread_of(database: &Database, id: MessageId) -> (BTreeSet<i64>, bool) {
    let thread = threads::read(database.connection(), id)
        .expect("read the thread")
        .expect("the message exists");
    let ids: BTreeSet<i64> = thread.messages.iter().map(|message| message.id.0).collect();
    assert_eq!(
        ids.len(),
        thread.messages.len(),
        "a message came back twice"
    );
    (ids, thread.truncated)
}

fn members(database: &Database, id: MessageId) -> BTreeSet<i64> {
    let (ids, truncated) = thread_of(database, id);
    assert!(!truncated);
    ids
}

fn set(ids: &[MessageId]) -> BTreeSet<i64> {
    ids.iter().map(|id| id.0).collect()
}

/// A data directory as stage 1 left it, filled through `fill` while it is at schema version 1.
fn stage_1(fill: impl FnOnce(&Connection)) -> (Database, TempDir) {
    let secrets = InMemorySecretStore::new();
    let keyed = TempDir::new().expect("temporary directory");
    drop(Database::open(keyed.path(), &secrets).expect("make a key"));
    let directory = TempDir::new().expect("temporary directory");

    let mut key = String::from("x'");
    for byte in secrets
        .get(&SecretKey::DatabaseKeyV1)
        .expect("key")
        .expose()
    {
        write!(key, "{byte:02x}").expect("writing into a String");
    }
    key.push('\'');
    let old = Connection::open(directory.path().join("mailroost.db")).expect("create the file");
    old.pragma_update(None, "key", &key).expect("set the key");
    old.execute_batch(include_str!("../src/db/migrations/0001_initial_schema.sql"))
        .expect("the schema of stage 1");
    old.execute_batch(
        "BEGIN;
         INSERT INTO account (id, uuid, kind, host, port, login)
             VALUES (1, '0f9d3f4e-8a41-4c53-9d6e-0d5a3b1c2e4f', 'imap', 'imap.example.test',
                     993, 'user');",
    )
    .expect("the account of stage 1");
    fill(&old);
    old.execute_batch("PRAGMA user_version = 1; COMMIT;")
        .expect("store the data of stage 1");
    drop(old);

    let database = Database::open(directory.path(), &secrets).expect("migrate");
    (database, directory)
}

fn old_mail(connection: &Connection, id: i64, headers: Headers<'_>) {
    connection
        .prepare_cached(
            "INSERT INTO message
                 (id, account_id, message_id, in_reply_to, references_header, size, body_state)
             VALUES (?1, 1, ?2, ?3, ?4, 10, 'complete')",
        )
        .expect("prepare")
        .execute(params![
            id,
            headers.message_id,
            headers.in_reply_to,
            headers.references
        ])
        .expect("a message of stage 1");
    connection
        .prepare_cached("INSERT INTO message_text (message_id) VALUES (?1)")
        .expect("prepare")
        .execute([id])
        .expect("its text");
}

fn within_deadline(work: impl FnOnce() + Send + 'static) {
    let (done, finished) = mpsc::channel();
    let worker = thread::spawn(move || {
        work();
        done.send(()).expect("the test waits");
    });
    if finished.recv_timeout(DEADLINE) == Err(mpsc::RecvTimeoutError::Timeout) {
        panic!("not finished within {DEADLINE:?}");
    }
    if let Err(panic) = worker.join() {
        std::panic::resume_unwind(panic);
    }
}

#[test]
fn replies_join_despite_a_missing_message_in_the_middle_and_any_order_of_arrival() {
    let fixture = Fixture::new();
    let dated = |date, headers| {
        let mut message = mail(fixture.account, headers);
        message.internal_date = date;
        fixture.insert(&message)
    };
    // why: <b@x> is never stored, and each reply arrives before what it answers
    let answer_to_c = dated(Some(400), headers("<d@x>", "<c@x>", ""));
    let sibling_of_c = dated(None, headers("<e@x>", "<b@x>", ""));
    let root = dated(Some(100), headers("<a@x>", "", ""));
    let c = dated(Some(300), headers("<c@x>", "<b@x>", "<a@x> <b@x>"));
    let unrelated = dated(Some(200), headers("<z@x>", "<y@x>", ""));

    for id in [answer_to_c, sibling_of_c, root, c] {
        let thread = threads::read(fixture.database.connection(), id)
            .expect("read")
            .expect("stored");
        let oldest_first: Vec<i64> = thread.messages.iter().map(|m| m.id.0).collect();
        assert_eq!(
            oldest_first,
            [sibling_of_c.0, root.0, c.0, answer_to_c.0],
            "read from {}",
            id.0
        );
    }
    assert_eq!(members(&fixture.database, unrelated), set(&[unrelated]));
}

#[test]
fn two_accounts_with_the_same_identifiers_keep_separate_threads() {
    let fixture = Fixture::new();
    let other = fixture.other_account();
    let original = headers("<a@x>", "", "");
    let reply = headers("<b@x>", "<a@x>", "<a@x>");

    let mine = [fixture.add(original), fixture.add(reply)];
    let theirs = [original, reply].map(|h| fixture.insert(&mail(other, h)));

    assert_eq!(members(&fixture.database, mine[0]), set(&mine));
    assert_eq!(members(&fixture.database, theirs[1]), set(&theirs));
}

#[test]
fn gmail_follows_its_own_thread_number_and_not_the_headers() {
    let fixture = Fixture::new();
    let other = fixture.other_account();
    let first = fixture.add_gmail(fixture.account, 1, 77, headers("<a@x>", "", ""));
    let same_number = fixture.add_gmail(fixture.account, 2, 77, headers("<b@x>", "", ""));
    let other_number = fixture.add_gmail(fixture.account, 3, 78, headers("<c@x>", "<a@x>", ""));
    let other_owner = fixture.add_gmail(other, 1, 77, headers("<a@x>", "", ""));

    assert_eq!(
        members(&fixture.database, first),
        set(&[first, same_number])
    );
    assert_eq!(
        members(&fixture.database, other_number),
        set(&[other_number])
    );
    assert_eq!(members(&fixture.database, other_owner), set(&[other_owner]));
}

#[test]
fn mail_stored_by_stage_1_has_threads_and_later_mail_joins_them() {
    let (database, _directory) = stage_1(|old| {
        old_mail(old, 1, headers("<a@x>", "", ""));
        old_mail(old, 2, headers("<c@x>", "<b@x>", "<a@x> <b@x>"));
        old_mail(old, 3, headers("<z@x>", "", ""));
    });
    let old = [MessageId(1), MessageId(2)];
    assert_eq!(members(&database, old[0]), set(&old));
    assert_eq!(members(&database, MessageId(3)), set(&[MessageId(3)]));

    let new = messages::insert(
        database.connection(),
        &mail(AccountRowId(1), headers("<d@x>", "<c@x>", "")),
    )
    .expect("mail after the migration");

    assert_eq!(members(&database, old[0]), set(&[old[0], old[1], new]));
    assert_eq!(members(&database, new), set(&[old[0], old[1], new]));
}

#[test]
fn a_header_with_thousands_of_identifiers_keeps_the_start_and_the_newest_of_the_thread() {
    let many: String = (0..5000).map(|n| format!("<r{n}@x> ")).collect();
    let (database, _directory) = stage_1(|old| {
        old_mail(old, 1, headers("<long@x>", "<parent@x>", &many));
        for (id, shared) in [
            (2, "<parent@x>"),
            (3, "<r0@x>"),
            (4, "<r4999@x>"),
            (5, "<r2500@x>"),
        ] {
            old_mail(old, id, headers("", shared, ""));
        }
    });

    assert_eq!(
        members(&database, MessageId(1)),
        BTreeSet::from([1, 2, 3, 4])
    );
}

#[test]
fn hostile_headers_fail_neither_the_migration_nor_an_insert() {
    let longest = format!("<{}@x>", "a".repeat(996));
    let too_long = format!("<{}@x>", "a".repeat(997));
    let too_long_in_bytes = format!("<{}@x>", "ż".repeat(499));
    let huge = "g".repeat(1 << 20);
    let numbers: String = (0..150).map(|n| format!("<n{n}@x>")).collect();
    let hostile = [
        Headers {
            message_id: Some(""),
            in_reply_to: Some(""),
            references: Some(""),
        },
        headers("   \r\n\t", "<><><>", ",,,<<<>>>"),
        headers("none", "@", "a@ @b no-at-sign"),
        headers(&huge, &huge, &huge),
        headers(&too_long, &too_long_in_bytes, ""),
        headers(&numbers, &numbers, &numbers),
        headers(
            "<\0@\0>",
            "'; DROP TABLE message; --",
            "\u{1}<q\u{0}w@x>\u{202e}",
        ),
    ];
    // why: each of the two shares only the longest identifier that is still kept
    let pair = [
        headers("<p@x>", &longest, ""),
        headers("<q@x>", "", &longest),
    ];

    let all: Vec<Headers<'_>> = hostile.iter().chain(&pair).copied().collect();
    let (migrated, _directory) = stage_1(|old| {
        for (id, headers) in (1..).zip(&all) {
            old_mail(old, id, *headers);
        }
    });
    let fixture = Fixture::new();
    let inserted: Vec<MessageId> = all.iter().map(|h| fixture.add(*h)).collect();
    let migrated_ids: Vec<MessageId> = (1..).map(MessageId).take(all.len()).collect();

    for (database, ids) in [(&migrated, &migrated_ids), (&fixture.database, &inserted)] {
        let (alone, joined) = ids.split_at(hostile.len());
        for id in alone {
            assert_eq!(members(database, *id), set(&[*id]), "message {}", id.0);
        }
        assert_eq!(members(database, joined[0]), set(joined));
    }
}

#[test]
fn cycles_and_thousands_of_shared_references_do_not_stall_reading() {
    within_deadline(|| {
        let shared: String = (0..99).map(|n| format!("<s{n}@x> ")).collect();
        let (database, _directory) = stage_1(|old| {
            old_mail(old, 1, headers("<one@x>", "<two@x>", "<two@x>"));
            old_mail(old, 2, headers("<two@x>", "<one@x>", "<one@x>"));
            old_mail(old, 3, headers("<self@x>", "<self@x>", "<self@x>"));
            // why: every message names the same identifiers, so the paths between them multiply
            for id in 4..=2003 {
                old_mail(old, id, headers(&format!("<m{id}@x>"), "", &shared));
            }
        });

        assert_eq!(members(&database, MessageId(1)), BTreeSet::from([1, 2]));
        assert_eq!(members(&database, MessageId(3)), BTreeSet::from([3]));
        let (ids, truncated) = thread_of(&database, MessageId(4));
        assert!(truncated);
        assert_eq!(ids.len(), threads::MAX_MESSAGES);
        assert!(ids.contains(&4));
    });
}

#[test]
fn a_thread_is_marked_as_cut_only_above_the_limit_and_keeps_the_requested_message() {
    let fixture = Fixture::new();
    let reply = headers("", "<root@x>", "");
    let limit = threads::MAX_MESSAGES;
    let first = fixture.add(reply);
    let first_gmail = fixture.add_gmail(fixture.account, 0, 9, Headers::default());
    for number in 1..limit as u64 {
        fixture.add(reply);
        fixture.add_gmail(fixture.account, number, 9, Headers::default());
    }
    for id in [first, first_gmail] {
        let (ids, truncated) = thread_of(&fixture.database, id);
        assert_eq!((ids.len(), truncated), (limit, false));
    }

    fixture.add(reply);
    fixture.add_gmail(fixture.account, limit as u64, 9, Headers::default());

    for id in [first, first_gmail] {
        let (ids, truncated) = thread_of(&fixture.database, id);
        assert_eq!((ids.len(), truncated), (limit, true));
        assert!(ids.contains(&id.0), "the oldest message was asked for");
    }
}

#[test]
fn a_cut_chain_of_replies_keeps_the_messages_nearest_to_the_requested_one() {
    let fixture = Fixture::new();
    let chain: Vec<MessageId> = (0..600)
        .map(|n| {
            let parent = format!("<c{}@x>", n - 1);
            fixture.add(headers(&format!("<c{n}@x>"), &parent, ""))
        })
        .collect();

    let (ids, truncated) = thread_of(&fixture.database, chain[599]);

    assert!(truncated);
    assert_eq!(ids, set(&chain[600 - threads::MAX_MESSAGES..]));
}

#[test]
fn removing_a_message_leaves_the_rest_of_the_thread_readable() {
    let fixture = Fixture::new();
    let root = fixture.add(headers("<a@x>", "", ""));
    let middle = fixture.add(headers("<b@x>", "<a@x>", "<a@x>"));
    let last = fixture.add(headers("<c@x>", "<b@x>", "<a@x> <b@x>"));

    messages::delete(fixture.database.connection(), &[middle]).expect("remove");

    assert_eq!(members(&fixture.database, last), set(&[root, last]));
    assert!(
        threads::read(fixture.database.connection(), middle)
            .expect("read")
            .is_none()
    );
}
