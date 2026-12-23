//! Which tools there are, and what a model can learn of an account that is closed to agents.

use mailroost_testkit::{FakeServer, Message};
use serde_json::{Value, json};

use crate::rig::{Daemon, Mcp, USER, inbox, inbox_of};

fn mail(subject: &str, identifying_headers: &str) -> Message {
    Message::new(format!(
        "From: sender@example.test\n\
         Subject: {subject}\n\
         {identifying_headers}\n\
         \n\
         weekly\n"
    ))
}

#[test]
fn the_server_offers_exactly_these_six_tools_and_refuses_any_other_name() {
    let daemon = Daemon::new(&[]);
    let mut mcp = Mcp::connect(&daemon);

    let listed: Value = serde_json::from_str(&mcp.request("tools/list", &json!({}))).expect("JSON");
    let unknown: Value =
        serde_json::from_str(&mcp.request("tools/call", &json!({"name": "sync", "arguments": {}})))
            .expect("JSON");

    let tools = listed["result"]["tools"].as_array().expect("tools");
    let names: Vec<&str> = tools
        .iter()
        .map(|tool| tool["name"].as_str().expect("a name"))
        .collect();
    assert_eq!(
        names,
        [
            "list_accounts",
            "search_messages",
            "read_message",
            "read_thread",
            "create_draft",
            "update_draft"
        ]
    );
    let read_only: Vec<bool> = tools
        .iter()
        .map(|tool| tool["annotations"]["readOnlyHint"] == true)
        .collect();
    assert_eq!(read_only, [true, true, true, true, false, false]);
    assert_eq!(unknown["error"]["code"], -32602, "{unknown}");
    mcp.close();
}

/// Every answer about something of the closed account, one session from its start.
fn probes(daemon: &Daemon, hidden_id: i64) -> Vec<String> {
    let mut mcp = Mcp::connect(daemon);
    [
        ("search_messages", json!({"text": "hidden"})),
        ("search_messages", json!({"from": "hidden@example.test"})),
        ("read_message", json!({"id": hidden_id})),
        ("read_message", json!({"id": hidden_id, "cursor": "5.00"})),
        ("read_thread", json!({"id": hidden_id})),
        (
            "read_thread",
            json!({"id": hidden_id, "cursor": format!("{hidden_id}.0.0.0")}),
        ),
    ]
    .into_iter()
    .map(|(tool, arguments)| mcp.call(tool, &arguments).line)
    .collect()
}

#[test]
fn a_closed_account_is_answered_byte_for_byte_like_mail_that_does_not_exist() {
    let open_mail = || inbox([mail("visible", "Message-ID: <root@example.test>")]);
    let open = FakeServer::start(open_mail());
    // why: a reply in the closed account to the open message must not join its thread
    let closed = FakeServer::start(inbox([Message::new(
        "From: hidden@example.test\n\
         Subject: hidden\n\
         In-Reply-To: <root@example.test>\n\
         \n\
         weekly hidden\n",
    )]));
    let (with_closed, accounts) = Daemon::with(&[&open, &closed]);
    with_closed.agent_access(accounts[0], true);
    let alone = FakeServer::start(open_mail());
    let without_closed = Daemon::open(&alone);
    let hidden_id = with_closed.id_of("hidden");
    let visible_id = with_closed.id_of("visible");

    let closed_answers = probes(&with_closed, hidden_id);
    let missing_answers = probes(&without_closed, hidden_id);
    let mut mcp = Mcp::connect(&with_closed);
    let listed = mcp.call("list_accounts", &json!({})).json();
    let found = mcp
        .call("search_messages", &json!({"text": "weekly"}))
        .json();
    let thread = mcp.call("read_thread", &json!({"id": visible_id})).json();

    assert_eq!(closed_answers, missing_answers);
    let ports: Vec<&Value> = listed["accounts"]
        .as_array()
        .expect("accounts")
        .iter()
        .map(|account| &account["port"])
        .collect();
    assert_eq!(ports, [&json!(open.port())]);
    assert!(listed["accounts"][0].get("id").is_none(), "{listed}");
    let results = found["results"].as_array().expect("results");
    assert_eq!(results.len(), 1, "{found}");
    assert_eq!(results[0]["id"], visible_id);
    assert_eq!(found["truncated"], false);
    assert_eq!(thread["message_count"], 1, "{thread}");
    mcp.close();
}

#[test]
fn an_account_closed_during_a_session_disappears_from_the_next_call() {
    let server = FakeServer::start(inbox([mail("secret", "Message-ID: <a@example.test>")]));
    let (daemon, accounts) = Daemon::with(&[&server]);
    daemon.agent_access(accounts[0], true);
    let id = daemon.id_of("secret");
    let mut mcp = Mcp::connect(&daemon);
    let before = mcp.call("read_message", &json!({"id": id})).json();
    assert_eq!(before["untrusted_content"]["subject"], "secret");

    daemon.agent_access(accounts[0], false);

    for tool in ["read_message", "read_thread"] {
        let answer = mcp.call(tool, &json!({"id": id}));
        assert_eq!(answer.error(), format!("there is no message with id {id}"));
    }
    mcp.close();
}

#[test]
fn with_no_open_account_the_list_says_how_to_open_one_as_with_no_account_at_all() {
    let server = FakeServer::start(inbox([mail("closed", "Message-ID: <a@example.test>")]));
    let (closed, _) = Daemon::with(&[&server]);
    let (empty, _) = Daemon::with(&[]);

    let [closed_answers, empty_answers] = [&closed, &empty].map(|daemon| {
        let mut mcp = Mcp::connect(daemon);
        [
            mcp.call("list_accounts", &json!({})),
            mcp.call("search_messages", &json!({"text": "closed"})),
        ]
    });

    for (closed, empty) in closed_answers.iter().zip(&empty_answers) {
        assert_eq!(closed.line, empty.line);
    }
    let listed = closed_answers[0].json();
    assert_eq!(listed["accounts"], json!([]));
    let hint = listed["hint"].as_str().expect("a hint");
    assert!(
        hint.contains("`mailroost account agent-access <NUMBER> on`"),
        "{hint}"
    );
    assert_eq!(closed_answers[1].json()["results"], json!([]));
}

#[test]
fn a_search_in_a_closed_account_is_answered_byte_for_byte_like_one_in_an_unknown_account() {
    const SECOND: &str = "second@example.test";
    let open = FakeServer::start(inbox([mail("visible", "Message-ID: <a@example.test>")]));
    let closed = FakeServer::start(inbox_of(
        SECOND,
        [mail("secret", "Message-ID: <b@example.test>")],
    ));
    let (daemon, accounts) = Daemon::with_logins(&[(&open, USER), (&closed, SECOND)]);
    daemon.agent_access(accounts[0], true);

    let [of_closed, of_unknown] = [SECOND, "nobody@example.test"].map(|account| {
        let mut mcp = Mcp::connect(&daemon);
        let line = mcp
            .call(
                "search_messages",
                &json!({"text": "weekly", "account": account}),
            )
            .line;
        mcp.close();
        line
    });
    let mut mcp = Mcp::connect(&daemon);
    let of_open = mcp
        .call(
            "search_messages",
            &json!({"text": "weekly", "account": USER}),
        )
        .json();

    assert_eq!(of_closed, of_unknown);
    assert!(
        of_closed.contains("no account with this address"),
        "{of_closed}"
    );
    let subjects: Vec<&Value> = of_open["results"]
        .as_array()
        .expect("results")
        .iter()
        .map(|found| &found["untrusted_content"]["subject"])
        .collect();
    assert_eq!(subjects, [&json!("visible")]);
    mcp.close();
}

#[test]
fn a_search_that_names_an_open_account_finds_only_its_mail() {
    const SECOND: &str = "second@example.test";
    let first = FakeServer::start(inbox([mail(
        "of-the-first",
        "Message-ID: <a@example.test>",
    )]));
    let second = FakeServer::start(inbox_of(
        SECOND,
        [mail("of-the-second", "Message-ID: <b@example.test>")],
    ));
    let (daemon, accounts) = Daemon::with_logins(&[(&first, USER), (&second, SECOND)]);
    for account in accounts {
        daemon.agent_access(account, true);
    }
    let mut mcp = Mcp::connect(&daemon);
    let mut subjects = |arguments: Value| {
        let found = mcp.call("search_messages", &arguments).json();
        let mut subjects: Vec<String> = found["results"]
            .as_array()
            .expect("results")
            .iter()
            .map(|found| found["untrusted_content"]["subject"].to_string())
            .collect();
        subjects.sort();
        subjects
    };

    let of_first = subjects(json!({"text": "weekly", "account": USER}));
    let of_second = subjects(json!({"text": "weekly", "account": SECOND}));
    let of_both = subjects(json!({"text": "weekly"}));

    assert_eq!(of_first, ["\"of-the-first\""]);
    assert_eq!(of_second, ["\"of-the-second\""]);
    assert_eq!(of_both, ["\"of-the-first\"", "\"of-the-second\""]);
    mcp.close();
}
