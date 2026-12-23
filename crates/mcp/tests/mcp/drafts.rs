//! The two tools that write: what they put on the server, and whom they refuse.

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use mailroost_core::secret_store::{Secret, SecretError, SecretKey, SecretStore};
use mailroost_testkit::{FakeServer, Message};
use serde_json::{Value, json};

use crate::rig::{Daemon, Mcp, USER, inbox, with_drafts};

fn question() -> Message {
    Message::new(
        "From: Anna <anna@example.com>\n\
         Subject: question\n\
         Message-ID: <two@example.com>\n\
         References: <one@example.com>\n\
         \n\
         weekly question\n",
    )
}

fn server() -> FakeServer {
    FakeServer::start(with_drafts(inbox([question()])))
}

/// The drafts and the trash of the server, as text.
fn folders(server: &FakeServer) -> [Vec<String>; 2] {
    server.update(|store| {
        ["Drafts", "Trash"].map(|folder| {
            store
                .folder(folder)
                .messages
                .iter()
                .map(|message| String::from_utf8_lossy(&message.content).into_owned())
                .collect()
        })
    })
}

/// The commands that can change a mailbox, after a check that no forbidden one was sent.
fn changes(server: &FakeServer) -> Vec<String> {
    let lines: Vec<String> = server.commands().into_iter().map(|c| c.line).collect();
    for line in &lines {
        for forbidden in ["STORE", "UID STORE", "EXPUNGE", "UID EXPUNGE", "COPY"] {
            assert!(!line.starts_with(forbidden), "{line}");
        }
        for forbidden in ["UID COPY", "MOVE"] {
            assert!(!line.starts_with(forbidden), "{line}");
        }
    }
    lines
        .into_iter()
        .filter(|line| {
            ["APPEND", "SELECT", "UID MOVE"]
                .iter()
                .any(|verb| line.starts_with(verb))
        })
        .collect()
}

fn new_mail() -> Value {
    json!({
        "account": USER,
        "to": [{"address": "anna@example.com"}],
        "subject": "plan",
        "text": "first words"
    })
}

#[test]
fn an_answer_is_saved_with_the_thread_headers_and_then_replaced() {
    let server = server();
    let daemon = Daemon::open(&server);
    let id = daemon.id_of("question");
    let mut mcp = Mcp::connect(&daemon);

    let created = mcp
        .call(
            "create_draft",
            &json!({"reply_to_id": id, "text": "first words"}),
        )
        .json();

    let [drafts, _] = folders(&server);
    assert_eq!(drafts.len(), 1);
    assert!(drafts[0].contains("In-Reply-To: <two@example.com>\r\n"));
    let references = drafts[0].split_once("References:").expect("references").1;
    assert!(references.contains("<one@example.com>"));
    assert!(references.contains("<two@example.com>"));
    assert!(drafts[0].contains("Subject: Re: question\r\n"));
    assert!(drafts[0].contains("<anna@example.com>"));
    assert_eq!(created["sent"], false);
    assert_eq!(changes(&server), ["APPEND \"Drafts\" <content>"]);

    let updated = mcp
        .call(
            "update_draft",
            &json!({"id": created["id"], "text": "second words"}),
        )
        .json();

    let [drafts, trash] = folders(&server);
    assert_eq!((drafts.len(), trash.len()), (1, 1));
    assert!(drafts[0].contains("second words"));
    assert!(drafts[0].contains("In-Reply-To: <two@example.com>\r\n"));
    assert!(trash[0].contains("first words"));
    assert_eq!(updated["sent"], false);
    assert_eq!(updated["old_version"], "moved_to_trash");
    assert!(updated["id"] != created["id"]);
    assert_eq!(
        changes(&server)[1..],
        [
            "APPEND \"Drafts\" <content>",
            "SELECT \"Drafts\"",
            "UID MOVE 1 \"Trash\""
        ]
    );
    mcp.close();
}

/// The answers to changes that need the account or a message of it, one session from its start.
fn probes(daemon: &Daemon, message: i64) -> Vec<String> {
    let mut mcp = Mcp::connect(daemon);
    [
        ("create_draft", new_mail()),
        ("create_draft", json!({"reply_to_id": message, "text": "a"})),
        ("update_draft", json!({"id": message, "text": "a"})),
    ]
    .into_iter()
    .map(|(tool, arguments)| {
        let answer = mcp.call(tool, &arguments);
        assert!(answer.failed, "{}", answer.text);
        assert!(answer.text.contains("nothing was sent"), "{}", answer.text);
        answer.line
    })
    .collect()
}

#[test]
fn a_closed_account_takes_no_draft_and_answers_like_one_that_does_not_exist() {
    let closed = server();
    let (with_closed, _) = Daemon::with(&[&closed]);
    let (empty, _) = Daemon::with(&[]);
    let hidden = with_closed.id_of("question");

    let closed_answers = probes(&with_closed, hidden);
    let missing_answers = probes(&empty, hidden);

    assert_eq!(closed_answers, missing_answers);
    assert!(changes(&closed).is_empty());
    assert_eq!(folders(&closed), [Vec::<String>::new(), Vec::new()]);
}

#[test]
fn an_account_closed_during_a_session_takes_no_further_change_of_a_draft() {
    let server = server();
    let (daemon, accounts) = Daemon::with(&[&server]);
    daemon.agent_access(accounts[0], true);
    let mut mcp = Mcp::connect(&daemon);
    let created = mcp.call("create_draft", &new_mail()).json();
    let before = (folders(&server), changes(&server));

    daemon.agent_access(accounts[0], false);
    let refused = [
        mcp.call("create_draft", &new_mail()),
        mcp.call("update_draft", &json!({"id": created["id"], "text": "b"})),
    ];

    for answer in &refused {
        assert!(answer.error().contains("there is no"), "{}", answer.text);
    }
    assert_eq!((folders(&server), changes(&server)), before);
    mcp.close();
}

#[test]
fn a_draft_over_a_limit_or_with_a_header_in_a_value_is_refused_without_touching_the_server() {
    let server = server();
    let daemon = Daemon::open(&server);
    let mut mcp = Mcp::connect(&daemon);
    let many: Vec<Value> = (0..101)
        .map(|n| json!({"address": format!("r{n}@example.com")}))
        .collect();
    let cases = [
        ("too many recipients", "to", json!(many)),
        (
            "too long a text",
            "text",
            json!("a".repeat(1024 * 1024 + 1)),
        ),
        (
            "a header in the subject",
            "subject",
            json!("x\r\nBcc: sentinel@example.com"),
        ),
        (
            "two recipients in one address",
            "to",
            json!([{"address": "a@example.com>, <sentinel@example.com"}]),
        ),
    ];

    for (case, field, value) in cases {
        let mut arguments = new_mail();
        arguments[field] = value;

        let answer = mcp.call("create_draft", &arguments);

        assert!(answer.error().contains("nothing was sent"), "{case}");
        assert!(!answer.text.contains("sentinel"), "{case}: {}", answer.text);
    }
    assert!(changes(&server).is_empty());
    assert_eq!(folders(&server), [Vec::<String>::new(), Vec::new()]);
    mcp.close();
}

/// A keychain that fails the first read and then does not answer until the test is over.
#[derive(Default)]
struct Stuck {
    asked: AtomicUsize,
    released: (Mutex<bool>, Condvar),
}

impl SecretStore for Stuck {
    fn get(&self, _: &SecretKey) -> Result<Secret, SecretError> {
        if self.asked.fetch_add(1, Ordering::SeqCst) > 0 {
            let released = self.released.0.lock().expect("the lock");
            drop(
                self.released
                    .1
                    .wait_while(released, |released| !*released)
                    .expect("the lock"),
            );
        }
        Err(SecretError::Backend { status: None })
    }

    fn set(&self, _: &SecretKey, _: &Secret) -> Result<(), SecretError> {
        Err(SecretError::Backend { status: None })
    }

    fn delete(&self, _: &SecretKey) -> Result<(), SecretError> {
        Ok(())
    }
}

/// Releases the keychain also when a test fails, as the daemon cannot stop before.
struct Released(Arc<Stuck>);

impl Drop for Released {
    fn drop(&mut self) {
        *self.0.released.0.lock().expect("the lock") = true;
        self.0.released.1.notify_all();
    }
}

#[test]
fn the_tools_that_write_answer_while_a_database_that_failed_waits_for_the_keychain() {
    let mut daemon = Daemon::new(&[]);
    let stuck = Arc::new(Stuck::default());
    daemon.start_with(Arc::clone(&stuck) as Arc<dyn SecretStore>);
    // why: dropped before the daemon
    let _released = Released(Arc::clone(&stuck));
    let started = Instant::now();
    // why: without the wait the call could end with the failure of the first opening
    while !daemon.log().contains("database failed") {
        assert!(
            started.elapsed() < Duration::from_secs(30),
            "the first opening did not fail"
        );
        thread::sleep(Duration::from_millis(10));
    }
    let mut mcp = Mcp::connect(&daemon);

    for (tool, arguments) in [
        ("create_draft", new_mail()),
        ("update_draft", json!({"id": 1, "text": "a"})),
    ] {
        // why: `call` fails the test when no answer comes in time
        let answer = mcp.call(tool, &arguments);

        let text = answer.error();
        assert!(
            text.contains("keychain") && text.contains("nothing was sent"),
            "{tool}: {text}"
        );
    }
    mcp.close();
}
