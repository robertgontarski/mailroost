//! What the role of an agent may ask for, and what it can learn of an account closed to it.

use std::num::NonZeroU16;

use mailroost_daemon::client::ClientError;
use mailroost_daemon::protocol::{Failure, FailureKind, Password, Request, Response, Role};
use serde_json::Value;

use crate::rig::{Daemon, PASSWORD, Server, USER, quiet, store_with, sync_request};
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
        allowed: true,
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
                allowed: true,
            },
        ),
        ("folders", Request::Folders),
        ("sync", sync_request()),
    ];

    for (name, request) in requests {
        let refused = failure(daemon.call(Role::Agent, &request));

        assert_eq!(
            refused.message, "an agent is not allowed to do this",
            "{name}"
        );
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
