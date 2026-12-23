//! The log of what agents did: what is in it, what is not, and what happens without it.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::thread::{self, JoinHandle};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use mailroost_core::db::Database;
use mailroost_core::db::actions::{self, Action, NewEntry, Outcome};
use mailroost_daemon::client::ClientError;
use mailroost_daemon::protocol::{
    AccessLevel, AccountChoice, ActionName, ActionResult, AgentLog, DraftStart, FailureKind,
    Person, Request, Response, Role,
};
use mailroost_testkit::Message;

use crate::rig::{Daemon, Server, USER, drafts_store, eventually, quiet, store_with, sync_request};

type Line = (ActionName, Option<String>, Option<i64>, ActionResult, u32);

fn log_of(daemon: &Daemon) -> AgentLog {
    let request = Request::AgentLog { max: Some(1000) };
    match daemon.call(Role::User, &request) {
        Ok(Response::AgentLog(log)) => log,
        Ok(_) => panic!("an unexpected answer"),
        Err(error) => panic!("no log: {error}"),
    }
}

/// Oldest first.
fn lines(daemon: &Daemon) -> Vec<Line> {
    log_of(daemon)
        .actions
        .into_iter()
        .rev()
        .map(|entry| {
            (
                entry.action,
                entry.account,
                entry.message_id,
                entry.result,
                entry.count,
            )
        })
        .collect()
}

fn allow_drafts(daemon: &Daemon, account: i64) {
    let request = Request::AgentAccess {
        account,
        level: Some(AccessLevel::Draft),
        organize: None,
    };
    assert!(daemon.call(Role::User, &request).is_ok());
}

fn search(account: Option<&str>, text: &str, from: Option<&str>) -> Request {
    Request::Search {
        account: account.map(|login| AccountChoice::Address(login.to_owned())),
        text: text.to_owned(),
        from: from.map(str::to_owned),
        max: None,
    }
}

fn draft(login: &str, address: &str, subject: &str, text: &str) -> Request {
    Request::CreateDraft {
        start: DraftStart::New {
            account: login.to_owned(),
            subject: subject.to_owned(),
        },
        to: Some(vec![Person {
            name: None,
            address: address.to_owned(),
        }]),
        cc: Vec::new(),
        bcc: Vec::new(),
        text: text.to_owned(),
    }
}

fn database(daemon: &Daemon) -> Database {
    Database::open(daemon.directory.path(), &*daemon.secrets).expect("open the database")
}

/// Every value of every entry, as text.
fn stored(daemon: &Daemon) -> Vec<String> {
    let database = database(daemon);
    let mut statement = database
        .connection()
        .prepare("SELECT * FROM agent_action")
        .expect("the table");
    let columns = statement.column_count();
    let mut rows = statement.query([]).expect("the entries");
    let mut values = Vec::new();
    while let Some(row) = rows.next().expect("an entry") {
        for column in 0..columns {
            let value = row.get_ref(column).expect("a value");
            values.push(match value.as_str() {
                Ok(text) => text.to_owned(),
                Err(_) => format!("{value:?}"),
            });
        }
    }
    values
}

#[test]
fn what_an_agent_did_and_was_refused_is_listed_and_what_the_user_did_is_not() {
    let server = Server::start_for_drafts(drafts_store(&["first"]));
    let daemon = Daemon::started(&[&server], quiet());
    let account = daemon.add(&server).number();
    daemon.sync();
    allow_drafts(&daemon, account);
    let id = daemon.search(Role::User, None).results[0].id;
    let requests = [
        Request::AccountList,
        search(Some(USER), "weekly", None),
        Request::Read { id },
        Request::Thread { id },
        Request::Status,
        draft(USER, "anna@example.com", "plan", "words"),
        sync_request(),
        Request::Read { id: 9999 },
    ];

    for request in &requests {
        // why: some are meant to be refused
        let _ = daemon.call(Role::Agent, request);
    }

    let own = Some(USER.to_owned());
    let ok = ActionResult::Ok;
    assert_eq!(
        lines(&daemon),
        [
            (ActionName::ListAccounts, None, None, ok, 1),
            (ActionName::Search, own.clone(), None, ok, 1),
            (ActionName::Read, own.clone(), Some(id), ok, 1),
            (ActionName::Thread, own.clone(), Some(id), ok, 1),
            (ActionName::Status, None, None, ok, 1),
            (ActionName::CreateDraft, own, None, ok, 1),
            (ActionName::Sync, None, None, ActionResult::Refused, 1),
            (
                ActionName::Read,
                None,
                Some(9999),
                ActionResult::NotFound,
                1
            ),
        ]
    );
    let log = log_of(&daemon);
    assert!(!log.truncated);
    assert!(log.actions.iter().all(|entry| entry.time.is_some()));
}

#[test]
fn equal_refusals_are_one_entry_with_a_counter_and_reads_stay_apart() {
    let daemon = Daemon::started(&[], quiet());

    for _ in 0..3 {
        let _ = daemon.call(Role::Agent, &sync_request());
        let _ = daemon.call(Role::Agent, &Request::Status);
    }

    let status = (ActionName::Status, None, None, ActionResult::Ok, 1);
    assert_eq!(
        lines(&daemon),
        [
            (ActionName::Sync, None, None, ActionResult::Refused, 3),
            status.clone(),
            status.clone(),
            status,
        ]
    );
}

#[test]
fn nothing_of_a_mail_of_an_address_or_of_a_search_is_written_to_the_log() {
    const SENTINEL: &str = "sentinel-8xk2";
    let address = format!("{SENTINEL}@example.test");
    let mut store = drafts_store(&[]);
    store.add(
        "INBOX",
        Message::new(format!(
            "From: {address}\n\
             Subject: {SENTINEL}-subject\n\
             \n\
             {SENTINEL}-content\n"
        )),
    );
    let server = Server::start_for_drafts(store);
    let daemon = Daemon::started(&[&server], quiet());
    let account = daemon.add(&server).number();
    daemon.sync();
    allow_drafts(&daemon, account);
    let Ok(Response::Found(found)) = daemon.call(Role::User, &search(None, SENTINEL, None)) else {
        panic!("the mail is not found");
    };
    let id = found.results[0].id;
    let requests = [
        search(Some(USER), &format!("{SENTINEL}-query"), Some(&address)),
        search(Some(&address), SENTINEL, None),
        Request::Read { id },
        Request::Thread { id },
        draft(
            USER,
            &address,
            &format!("{SENTINEL}-drafted"),
            &format!("{SENTINEL}-words"),
        ),
        draft(&address, &address, SENTINEL, SENTINEL),
        sync_request(),
    ];

    for request in &requests {
        let _ = daemon.call(Role::Agent, request);
    }

    let listed = serde_json::to_string(&log_of(&daemon)).expect("JSON");
    assert_eq!(log_of(&daemon).actions.len(), requests.len());
    assert!(!listed.contains(SENTINEL), "{listed}");
    let values = stored(&daemon);
    assert!(!values.is_empty());
    for value in values {
        assert!(
            !value.contains(SENTINEL) && !value.contains(USER),
            "{value}"
        );
    }
    assert!(!daemon.log().contains(SENTINEL));
}

#[test]
fn without_its_entry_a_change_does_not_run_and_a_read_is_not_answered() {
    let server = Server::start_for_drafts(drafts_store(&["first"]));
    let daemon = Daemon::started(&[&server], quiet());
    let account = daemon.add(&server).number();
    daemon.sync();
    allow_drafts(&daemon, account);
    let id = daemon.search(Role::User, None).results[0].id;
    let writer = database(&daemon);
    writer
        .connection()
        .execute_batch(
            "CREATE TRIGGER no_entry BEFORE INSERT ON agent_action
             BEGIN SELECT RAISE(ABORT, 'no entry'); END",
        )
        .expect("stop the log");
    let change = draft(USER, "anna@example.com", "plan", "words");

    let refused = [change.clone(), Request::Read { id }].map(|request| {
        match daemon.call(Role::Agent, &request) {
            Err(ClientError::Failed(failure)) => failure,
            _ => panic!("served without an entry"),
        }
    });

    let [of_the_change, of_the_read] = refused;
    assert_eq!(of_the_change.kind, FailureKind::Database);
    assert!(
        of_the_change.message.contains("nothing was done"),
        "{}",
        of_the_change.message
    );
    assert_eq!(of_the_read.kind, FailureKind::Database);
    assert_eq!((server.count("APPEND"), server.count("SELECT")), (0, 0));
    assert!(daemon.call(Role::User, &Request::Read { id }).is_ok());

    writer
        .connection()
        .execute_batch("DROP TRIGGER no_entry")
        .expect("let the log write");
    assert!(daemon.call(Role::Agent, &change).is_ok());
    assert_eq!(server.count("APPEND"), 1);
}

#[test]
fn entries_older_than_90_days_are_not_listed_and_are_removed() {
    let server = Server::start(store_with(&["first"]));
    let mut daemon = Daemon::started(&[&server], quiet());
    daemon.add(&server);
    daemon.stop();
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .expect("after 1970")
        .as_secs();
    let now = i64::try_from(now).expect("a time");
    let day = i64::try_from(Duration::from_secs(86_400).as_secs()).expect("a day");
    let mut writer = database(&daemon);
    for (happened_at, action) in [
        (now - 91 * day, Action::Search),
        (now - 89 * day, Action::Thread),
    ] {
        let entry = NewEntry {
            happened_at,
            action,
            account: None,
            message: None,
            outcome: Some(Outcome::Done),
        };
        actions::add(writer.connection_mut(), &entry).expect("an entry");
    }
    drop(writer);
    daemon.start(quiet());

    let listed: Vec<ActionName> = lines(&daemon).into_iter().map(|line| line.0).collect();
    // why: the log is cleaned at the start or after this many new entries, whichever comes first
    let mut agent = daemon.connect(Role::Agent);
    for _ in 0..1000 {
        agent.send(&Request::Status);
        agent.receive().expect("the status");
    }

    assert_eq!(listed, [ActionName::Thread]);
    let reader = database(&daemon);
    eventually("the old entry is removed", || {
        let left = actions::list(reader.connection(), 0, 2000).expect("the entries");
        !left.iter().any(|entry| entry.action == Action::Search)
    });
    let left = actions::list(reader.connection(), 0, 2000).expect("the entries");
    assert!(left.iter().any(|entry| entry.action == Action::Thread));
}

/// Agent connections that each send one request after another until this is dropped.
struct Flood {
    stop: Arc<AtomicBool>,
    answered: Arc<AtomicUsize>,
    senders: Vec<JoinHandle<()>>,
}

impl Flood {
    fn start(daemon: &Daemon, connections: usize) -> Self {
        let stop = Arc::new(AtomicBool::new(false));
        let answered = Arc::new(AtomicUsize::new(0));
        let senders = (0..connections)
            .map(|_| {
                let mut agent = daemon.connect(Role::Agent);
                let stop = Arc::clone(&stop);
                let answered = Arc::clone(&answered);
                thread::spawn(move || {
                    while !stop.load(Ordering::SeqCst) {
                        agent.send(&Request::Status);
                        agent.receive().expect("the status");
                        answered.fetch_add(1, Ordering::SeqCst);
                    }
                })
            })
            .collect();
        Self {
            stop,
            answered,
            senders,
        }
    }

    fn answered(&self) -> usize {
        self.answered.load(Ordering::SeqCst)
    }
}

impl Drop for Flood {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        for sender in self.senders.drain(..) {
            let ended = sender.join();
            if !thread::panicking() {
                ended.expect("a sender");
            }
        }
    }
}

#[test]
fn old_entries_are_removed_while_agents_keep_sending() {
    let daemon = Daemon::started(&[], quiet());
    let flood = Flood::start(&daemon, 12);
    eventually("the agents are sending", || flood.answered() >= 100);
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .expect("after 1970")
        .as_secs();
    let old = i64::try_from(now).expect("a time") - 91 * 86_400;
    let mut writer = database(&daemon);
    let entry = NewEntry {
        happened_at: old,
        action: Action::Search,
        account: None,
        message: None,
        outcome: Some(Outcome::Done),
    };
    // why: added under way, so that the cleaning at the start cannot be what removes it
    actions::add(writer.connection_mut(), &entry).expect("an entry");

    eventually("the old entry is removed", || {
        let left: u32 = writer
            .connection()
            .query_row(
                "SELECT count(*) FROM agent_action WHERE happened_at <= ?1",
                [old],
                |row| row.get(0),
            )
            .expect("the entries");
        left == 0
    });

    let so_far = flood.answered();
    eventually("the agents are still sending", || flood.answered() > so_far);
}
