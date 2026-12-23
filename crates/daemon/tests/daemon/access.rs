//! What the role of an agent may ask for, and what it can learn of an account closed to it.

use std::num::NonZeroU16;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex, PoisonError};
use std::thread;

use mailroost_core::secret_store::{
    InMemorySecretStore, Secret, SecretError, SecretKey, SecretStore,
};
use mailroost_daemon::client::ClientError;
use mailroost_daemon::protocol::{
    AccessLevel, AccountChoice, DraftStart, Failure, FailureKind, Password, Person, Request,
    Response, Role,
};
use mailroost_testkit::{Message, Store};
use serde_json::Value;

use crate::rig::{
    Daemon, PASSWORD, Server, USER, drafts_store, eventually, quiet, store_of, store_with,
    sync_request,
};
use crate::socket::Raw;

fn has_key(value: &Value, name: &str) -> bool {
    match value {
        Value::Object(fields) => {
            fields.contains_key(name) || fields.values().any(|value| has_key(value, name))
        }
        Value::Array(values) => values.iter().any(|value| has_key(value, name)),
        _ => false,
    }
}

fn failure(answer: Result<Response, ClientError>) -> Failure {
    match answer {
        Err(ClientError::Failed(failure)) => failure,
        Ok(_) => panic!("the request was served"),
        Err(error) => panic!("no answer: {error}"),
    }
}

fn open_to_agents(daemon: &Daemon, account: i64) {
    let request = Request::AgentAccess {
        account,
        level: Some(AccessLevel::Draft),
        organize: None,
    };
    let answer = daemon.call(Role::User, &request);
    assert!(matches!(answer, Ok(Response::AgentAccessSet(_))));
}

#[test]
fn an_agent_is_refused_everything_outside_its_list_and_nothing_happens() {
    let server = Server::start(store_with(&["only"]));
    let daemon = Daemon::started(&[&server], quiet());
    let account = daemon.add(&server).number();
    let port = NonZeroU16::new(server.port()).expect("a port");
    let before = server.lines().len();
    let requests = [
        (
            "account check",
            Request::AccountCheck {
                host: "localhost".to_owned(),
                port,
                login: "other".to_owned(),
            },
        ),
        (
            "account add",
            Request::AccountAdd {
                host: "localhost".to_owned(),
                port,
                login: USER.to_owned(),
                password: Password::new(PASSWORD.to_owned()),
            },
        ),
        (
            "agent access",
            Request::AgentAccess {
                account,
                level: Some(AccessLevel::Draft),
                organize: None,
            },
        ),
        ("folders", Request::Folders { account: None }),
        ("sync", sync_request()),
        ("agent log", Request::AgentLog { max: None }),
    ];

    for (name, request) in requests {
        let refused = failure(daemon.call(Role::Agent, &request));

        assert_eq!(
            refused.message, "an agent is not allowed to do this",
            "{name}"
        );
        assert_eq!(refused.kind, FailureKind::Refused, "{name}");
    }
    assert_eq!(server.lines().len(), before);
    let status = daemon.status(Role::User);
    assert_eq!(status.accounts.len(), 1);
    assert!(!status.accounts[0].account.agent_access);
}

#[test]
fn a_closed_account_answers_an_agent_like_one_that_does_not_exist() {
    let open = Server::start(store_with(&["open"]));
    let mut store = store_with(&["closed-1", "closed-2"]);
    for message in &mut store.folder_mut("INBOX").messages {
        message.internal_date = Some("20-Jun-2026 12:00:00 +0000".to_owned());
    }
    let closed = Server::start(store);
    let daemon = Daemon::started(&[&open, &closed], quiet());
    let visible = daemon.add(&open).number();
    daemon.add(&closed);
    daemon.sync();
    open_to_agents(&daemon, visible);
    let hidden_id = daemon
        .search(Role::User, None)
        .results
        .into_iter()
        .find(|found| found.untrusted_content.subject == "closed-1")
        .expect("stored")
        .id;

    let found = daemon.search(Role::Agent, Some(1));
    let hidden = failure(daemon.call(Role::Agent, &Request::Read { id: hidden_id }));
    let missing = failure(daemon.call(Role::Agent, &Request::Read { id: 9999 }));
    let listed = daemon.call(Role::Agent, &Request::AccountList);
    let status = daemon.status(Role::Agent);

    let subjects: Vec<&str> = found
        .results
        .iter()
        .map(|found| found.untrusted_content.subject.as_str())
        .collect();
    assert_eq!(subjects, ["open"]);
    assert!(!found.truncated, "hidden mail took room in the limit");
    assert_eq!(hidden.kind, FailureKind::NotFound);
    assert_eq!(missing.kind, FailureKind::NotFound);
    assert_eq!(
        hidden.message.replace(&hidden_id.to_string(), "N"),
        missing.message.replace("9999", "N")
    );
    let Ok(Response::Accounts(listed)) = listed else {
        panic!("no list");
    };
    let listed: Vec<(Option<i64>, u16)> = listed.iter().map(|a| (a.id, a.port.get())).collect();
    assert_eq!(listed, [(None, open.port())]);
    let known: Vec<(Option<i64>, u16)> = status
        .accounts
        .iter()
        .map(|a| (a.account.id, a.account.port.get()))
        .collect();
    assert_eq!(known, [(None, open.port())]);
}

#[test]
fn with_every_account_closed_an_agent_finds_nothing_as_with_no_account_at_all() {
    let server = Server::start(store_with(&["closed"]));
    let empty = Daemon::started(&[], quiet());
    let daemon = Daemon::started(&[&server], quiet());
    daemon.add(&server);
    daemon.sync();

    let none = empty.search(Role::Agent, None);
    let closed = daemon.search(Role::Agent, None);

    assert!(none.results.is_empty() && closed.results.is_empty());
    assert!(!none.truncated && !closed.truncated);
    assert!(daemon.status(Role::Agent).accounts.is_empty());
}

#[test]
fn an_answer_to_an_agent_carries_no_account_number() {
    let server = Server::start(store_with(&["only"]));
    let daemon = Daemon::started(&[&server], quiet());
    let account = daemon.add(&server).number();
    open_to_agents(&daemon, account);

    for request in ["account_list", "status"] {
        for (role, numbered) in [("agent", false), ("user", true)] {
            let mut raw = Raw::greeted_as(&daemon, role);
            raw.write(format!("\"{request}\"\n").as_bytes());
            let answer = raw.read().expect("an answer");

            let text = answer.to_string();
            assert!(text.contains("localhost"), "no account: {role} {request}");
            assert_eq!(has_key(&answer, "id"), numbered, "{role} {request}");
        }
    }
}

const TOO_LARGE: &str =
    "a search of an agent takes at most 1 KiB and 32 words in `text` and in `from`";

fn search(
    daemon: &Daemon,
    role: Role,
    text: &str,
    from: Option<&str>,
) -> Result<Response, ClientError> {
    let request = Request::Search {
        account: None,
        text: text.to_owned(),
        from: from.map(str::to_owned),
        max: None,
    };
    daemon.call(role, &request)
}

fn words(count: usize, between: &str) -> String {
    vec!["zylbert"; count].join(between)
}

#[test]
fn a_search_of_an_agent_takes_exactly_its_limits_and_nothing_above_them() {
    let server = Server::start(store_with(&["only"]));
    let daemon = Daemon::started(&[&server], quiet());
    daemon.add(&server);
    let address = |bytes: usize| format!("{}@example.com", "a".repeat(bytes - 12));
    let quoted = |count| format!("\"{}\"", words(count, " "));
    let within = [
        ("1 KiB of text", "a".repeat(1024), None),
        ("1 KiB of two-byte letters", "ł".repeat(512), None),
        ("1 KiB of from", String::new(), Some(address(1024))),
        ("32 words", words(32, " "), None),
        ("32 words in quotes", quoted(32), None),
        ("32 words joined", words(32, "-"), None),
        ("32 words in from", String::new(), Some(words(32, "."))),
    ];
    let above = [
        ("1 KiB and a byte of text", "a".repeat(1025), None),
        ("two-byte letters", "ł".repeat(513), None),
        (
            "1 KiB and a byte of from",
            String::new(),
            Some(address(1025)),
        ),
        ("33 words", words(33, " "), None),
        ("33 words in quotes", quoted(33), None),
        ("33 words joined by hyphens", words(33, "-"), None),
        ("33 words joined by dots", words(33, "."), None),
        ("33 words in from", String::new(), Some(words(33, "."))),
    ];

    for (case, text, from) in within {
        let answer = search(&daemon, Role::Agent, &text, from.as_deref());

        assert!(matches!(answer, Ok(Response::Found(_))), "{case}");
    }
    for (case, text, from) in above {
        let refused = failure(search(&daemon, Role::Agent, &text, from.as_deref()));
        let of_the_user = search(&daemon, Role::User, &text, from.as_deref());

        assert_eq!(refused.kind, FailureKind::Usage, "{case}");
        assert_eq!(refused.message, TOO_LARGE, "{case}");
        assert!(matches!(of_the_user, Ok(Response::Found(_))), "{case}");
    }
}

#[test]
fn a_search_over_the_limit_is_refused_alike_whether_or_not_a_closed_account_holds_the_word() {
    let server = Server::start(store_with(&["zylbert"]));
    let holding = Daemon::started(&[&server], quiet());
    holding.add(&server);
    holding.sync();
    let empty = Daemon::started(&[], quiet());

    let [held, missing] = [&holding, &empty]
        .map(|daemon| failure(search(daemon, Role::Agent, &words(33, " "), None)));

    assert!(held == missing);
    assert_eq!(held.message, TOO_LARGE);
}

fn set_level(daemon: &Daemon, account: i64, level: AccessLevel) {
    let request = Request::AgentAccess {
        account,
        level: Some(level),
        organize: None,
    };
    let answer = daemon.call(Role::User, &request);
    assert!(matches!(answer, Ok(Response::AgentAccessSet(_))));
}

fn with_question_and_draft() -> Store {
    let mut store = drafts_store(&[]);
    store.add(
        "INBOX",
        Message::new(
            "From: anna@example.com\n\
             Subject: question\n\
             Message-ID: <question@example.test>\n\
             \n\
             weekly question\n",
        ),
    );
    store.add(
        "Drafts",
        Message::new(format!(
            "From: {USER}\n\
             To: anna@example.com\n\
             Subject: plan\n\
             Message-ID: <plan@example.test>\n\
             \n\
             weekly first words\n"
        ))
        .flags(["\\Draft"]),
    );
    store
}

fn new_draft(start: DraftStart) -> Request {
    Request::CreateDraft {
        start,
        to: Some(vec![Person {
            name: None,
            address: "anna@example.com".to_owned(),
        }]),
        cc: Vec::new(),
        bcc: Vec::new(),
        text: "weekly words".to_owned(),
    }
}

fn new_to(login: &str) -> Request {
    new_draft(DraftStart::New {
        account: login.to_owned(),
        subject: "news".to_owned(),
    })
}

fn new_text(id: i64) -> Request {
    Request::UpdateDraft {
        id,
        to: None,
        cc: None,
        bcc: None,
        subject: None,
        text: Some("weekly second words".to_owned()),
    }
}

fn id_of(daemon: &Daemon, subject: &str) -> i64 {
    daemon
        .search(Role::User, None)
        .results
        .into_iter()
        .find(|found| found.untrusted_content.subject == subject)
        .expect("the message")
        .id
}

fn search_in(account: Option<AccountChoice>) -> Request {
    Request::Search {
        account,
        text: "weekly".to_owned(),
        from: None,
        max: None,
    }
}

/// What the answer lets the agent learn: how much it was given, or how it was turned down.
fn outcome(answer: Result<Response, ClientError>) -> Result<usize, FailureKind> {
    match answer {
        Ok(Response::Accounts(accounts)) => Ok(accounts.len()),
        Ok(Response::Found(found)) => Ok(found.results.len()),
        Ok(Response::Status(status)) => Ok(status.accounts.len()),
        Ok(Response::Message(_) | Response::Thread(_) | Response::Draft(_)) => Ok(1),
        Ok(_) => panic!("an unexpected answer"),
        Err(ClientError::Failed(failure)) => Err(failure.kind),
        Err(error) => panic!("no answer: {error}"),
    }
}

#[test]
fn each_level_lets_through_its_own_requests_and_no_more() {
    let server = Server::start_for_drafts(with_question_and_draft());
    let daemon = Daemon::started(&[&server], quiet());
    let account = daemon.add(&server).number();
    daemon.sync();
    let question = id_of(&daemon, "question");
    let hidden = [
        ("list", Ok(0)),
        ("status", Ok(0)),
        ("search", Ok(0)),
        ("search one", Err(FailureKind::NotFound)),
        ("read", Err(FailureKind::NotFound)),
        ("thread", Err(FailureKind::NotFound)),
        ("new draft", Err(FailureKind::NotFound)),
        ("reply", Err(FailureKind::NotFound)),
        ("update", Err(FailureKind::NotFound)),
    ];

    for level in [
        AccessLevel::Off,
        AccessLevel::Read,
        AccessLevel::Draft,
        AccessLevel::Send,
    ] {
        set_level(&daemon, account, level);
        let stored = daemon.subjects().len();
        let draft = id_of(&daemon, "plan");
        let appended = server.count("APPEND");
        let requests = [
            Request::AccountList,
            Request::Status,
            search_in(None),
            search_in(Some(AccountChoice::Address(USER.to_owned()))),
            Request::Read { id: question },
            Request::Thread { id: question },
            new_to(USER),
            new_draft(DraftStart::Reply { id: question }),
            new_text(draft),
        ];

        let got: Vec<(&str, Result<usize, FailureKind>)> = hidden
            .iter()
            .zip(requests)
            .map(|((name, _), request)| (*name, outcome(daemon.call(Role::Agent, &request))))
            .collect();

        let writes = match level {
            AccessLevel::Off => {
                assert_eq!(got, hidden);
                false
            }
            AccessLevel::Read | AccessLevel::Draft | AccessLevel::Send => {
                let writes = level != AccessLevel::Read;
                let draft = if writes {
                    Ok(1)
                } else {
                    Err(FailureKind::Refused)
                };
                let expected = [
                    ("list", Ok(1)),
                    ("status", Ok(1)),
                    ("search", Ok(stored)),
                    ("search one", Ok(stored)),
                    ("read", Ok(1)),
                    ("thread", Ok(1)),
                    ("new draft", draft),
                    ("reply", draft),
                    ("update", draft),
                ];
                assert_eq!(got, expected, "{level:?}");
                writes
            }
        };
        let expected = if writes { appended + 3 } else { appended };
        assert_eq!(server.count("APPEND"), expected, "{level:?}");
    }
}

#[test]
fn a_search_or_a_draft_naming_a_hidden_account_is_answered_like_one_naming_none() {
    const SECOND: &str = "second@example.test";
    let open = Server::start(store_with(&["open"]));
    let closed = Server::start(store_of(SECOND, &["closed"]));
    let namesake = Server::start(store_with(&["namesake"]));
    let daemon = Daemon::started(&[&open, &closed, &namesake], quiet());
    let visible = daemon.add(&open).number();
    let hidden = daemon.add_as(&closed, SECOND).number();
    daemon.add(&namesake);
    daemon.sync();
    open_to_agents(&daemon, visible);
    let by_address = |login: &str| search_in(Some(AccountChoice::Address(login.to_owned())));
    let by_number = |number| search_in(Some(AccountChoice::Number(number)));
    let refused = |request: Request| failure(daemon.call(Role::Agent, &request));

    let pairs = [
        (by_address(SECOND), by_address("nobody@example.test")),
        (by_number(hidden), by_number(99)),
        (new_to(SECOND), new_to("nobody@example.test")),
    ]
    .map(|(of_hidden, of_missing)| (refused(of_hidden), refused(of_missing)));
    let numbered = refused(by_number(visible));
    let Ok(Response::Found(found)) = daemon.call(Role::Agent, &by_address(USER)) else {
        panic!("the hidden namesake made the address ambiguous");
    };

    for (of_hidden, of_missing) in &pairs {
        assert!(
            of_hidden == of_missing,
            "{} / {}",
            of_hidden.message,
            of_missing.message
        );
    }
    assert_eq!(pairs[0].0.kind, FailureKind::NotFound);
    assert_eq!(pairs[1].0.kind, FailureKind::Refused);
    assert_eq!(numbered.kind, FailureKind::Refused);
    let subjects: Vec<&str> = found
        .results
        .iter()
        .map(|found| found.untrusted_content.subject.as_str())
        .collect();
    assert_eq!(subjects, ["open"]);
    assert!(!found.truncated);
}

#[test]
fn a_search_that_names_a_visible_account_finds_only_its_mail() {
    const SECOND: &str = "second@example.test";
    let first = Server::start(store_with(&["of-the-first"]));
    let second = Server::start(store_of(SECOND, &["of-the-second"]));
    let daemon = Daemon::started(&[&first, &second], quiet());
    let one = daemon.add(&first).number();
    let two = daemon.add_as(&second, SECOND).number();
    daemon.sync();
    open_to_agents(&daemon, one);
    open_to_agents(&daemon, two);
    let subjects = |role, account| {
        let Ok(Response::Found(found)) = daemon.call(role, &search_in(account)) else {
            panic!("no results");
        };
        let mut subjects: Vec<String> = found
            .results
            .into_iter()
            .map(|found| found.untrusted_content.subject)
            .collect();
        subjects.sort();
        subjects
    };
    let number = |number| Some(AccountChoice::Number(number));
    let address = |login: &str| Some(AccountChoice::Address(login.to_owned()));

    assert_eq!(subjects(Role::User, number(one)), ["of-the-first"]);
    assert_eq!(subjects(Role::User, number(two)), ["of-the-second"]);
    assert_eq!(subjects(Role::Agent, address(USER)), ["of-the-first"]);
    assert_eq!(subjects(Role::Agent, address(SECOND)), ["of-the-second"]);
    for role in [Role::User, Role::Agent] {
        assert_eq!(subjects(role, None), ["of-the-first", "of-the-second"]);
    }
}

#[test]
fn the_permission_to_organize_is_set_apart_from_the_level() {
    let server = Server::start(store_with(&["only"]));
    let daemon = Daemon::started(&[&server], quiet());
    let account = daemon.add(&server).number();
    let set = |level, organize| {
        let request = Request::AgentAccess {
            account,
            level,
            organize,
        };
        daemon.call(Role::User, &request)
    };
    let changed = |answer| match answer {
        Ok(Response::AgentAccessSet(info)) => {
            (info.agent_level, info.agent_organize, info.agent_access)
        }
        _ => panic!("not changed"),
    };

    let organize_alone = changed(set(None, Some(true)));
    let level_alone = changed(set(Some(AccessLevel::Read), None));
    let neither = failure(set(None, None));

    assert_eq!(organize_alone, (AccessLevel::Off, true, false));
    assert_eq!(level_alone, (AccessLevel::Read, true, true));
    assert_eq!(neither.kind, FailureKind::Usage);
}

/// A keychain that keeps every request for a password waiting until the test answers.
#[derive(Default)]
struct HeldPasswords {
    inner: Arc<InMemorySecretStore>,
    answered: (Mutex<bool>, Condvar),
    asked: AtomicUsize,
}

impl HeldPasswords {
    fn answer(&self) {
        *self
            .answered
            .0
            .lock()
            .unwrap_or_else(PoisonError::into_inner) = true;
        self.answered.1.notify_all();
    }
}

impl SecretStore for HeldPasswords {
    fn get(&self, key: &SecretKey) -> Result<Secret, SecretError> {
        if matches!(key, SecretKey::ImapPassword(_)) {
            self.asked.fetch_add(1, Ordering::SeqCst);
            let answered = self
                .answered
                .0
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            drop(
                self.answered
                    .1
                    .wait_while(answered, |answered| !*answered)
                    .unwrap_or_else(PoisonError::into_inner),
            );
        }
        self.inner.get(key)
    }

    fn set(&self, key: &SecretKey, secret: &Secret) -> Result<(), SecretError> {
        self.inner.set(key, secret)
    }

    fn delete(&self, key: &SecretKey) -> Result<(), SecretError> {
        self.inner.delete(key)
    }
}

/// Answers also when a test fails, as the daemon cannot stop before.
struct Answered(Arc<HeldPasswords>);

impl Drop for Answered {
    fn drop(&mut self) {
        self.0.answer();
    }
}

#[test]
fn a_level_lowered_after_a_change_was_accepted_stops_it_before_the_server_is_asked() {
    let server = Server::start_for_drafts(drafts_store(&["first"]));
    let mut daemon = Daemon::started(&[&server], quiet());
    let account = daemon.add(&server).number();
    set_level(&daemon, account, AccessLevel::Draft);
    // why: the account was never synchronized, so after a restart only the draft asks for the
    // password, and it does so once the level has been looked at for the first time
    daemon.stop();
    let keychain = Arc::new(HeldPasswords {
        inner: Arc::clone(&daemon.secrets),
        ..HeldPasswords::default()
    });
    daemon.start_with(Arc::clone(&keychain) as Arc<dyn SecretStore>, quiet());
    let commands = server.lines().len();

    let refused = thread::scope(|scope| {
        // why: dropped before the scope waits for the thread
        let _answered = Answered(Arc::clone(&keychain));
        let draft = scope.spawn(|| failure(daemon.call(Role::Agent, &new_to(USER))));
        eventually("the change waits for the password", || {
            keychain.asked.load(Ordering::SeqCst) == 1
        });
        set_level(&daemon, account, AccessLevel::Read);
        keychain.answer();
        draft.join().expect("the draft")
    });

    assert_eq!(refused.kind, FailureKind::Refused, "{}", refused.message);
    assert_eq!(server.lines().len(), commands);
    assert!(server.update(|store| store.folder("Drafts").messages.is_empty()));
}
