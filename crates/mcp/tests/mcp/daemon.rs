//! The server next to a daemon that stops, starts or never ran, and what the daemon logs of it.

use mailroost_testkit::{FakeServer, Message};
use serde_json::json;

use crate::rig::{Daemon, Mcp, USER, inbox};

#[test]
fn without_the_daemon_every_tool_says_how_to_start_it() {
    let daemon = Daemon::new(&[]);
    let mut mcp = Mcp::connect(&daemon);

    for (tool, arguments) in [
        ("list_accounts", json!({})),
        ("search_messages", json!({"text": "weekly"})),
        ("read_message", json!({"id": 1})),
        ("read_thread", json!({"id": 1})),
    ] {
        let answer = mcp.call(tool, &arguments);

        assert_eq!(
            answer.error(),
            "the Mailroost daemon is not running; start it with `mailroost daemon install`",
            "{tool}"
        );
    }
    mcp.close();
}

#[test]
fn a_session_goes_on_after_the_daemon_is_restarted() {
    let server = FakeServer::start(inbox([Message::plain("kept", "weekly")]));
    let mut daemon = Daemon::open(&server);
    let id = daemon.id_of("kept");
    let mut mcp = Mcp::connect(&daemon);
    let before = mcp.call("read_message", &json!({"id": id})).json();

    daemon.stop();
    let while_stopped = mcp.call("read_message", &json!({"id": id}));
    daemon.start();
    let after = mcp.call("read_message", &json!({"id": id})).json();

    assert!(while_stopped.error().contains("is not running"));
    assert_eq!(before, after);
    mcp.close();
}

#[test]
fn calls_of_an_agent_leave_no_mail_content_in_the_log_of_the_daemon() {
    const CONTENT: &str = "sentinel-content-9qk31";
    let server = FakeServer::start(inbox([Message::plain(CONTENT, CONTENT)]));
    let daemon = Daemon::open(&server);
    let id = daemon.id_of(CONTENT);
    let mut mcp = Mcp::connect(&daemon);

    for (tool, arguments) in [
        ("list_accounts", json!({})),
        ("search_messages", json!({"text": CONTENT})),
        ("search_messages", json!({"text": "\"", "from": CONTENT})),
        ("read_message", json!({"id": id})),
        ("read_message", json!({"id": id, "cursor": CONTENT})),
        ("read_thread", json!({"id": id})),
        ("read_thread", json!({"id": 999})),
    ] {
        mcp.call(tool, &arguments);
    }
    mcp.close();

    let log = daemon.log();
    assert!(log.contains("database open"), "{log}");
    for secret in [CONTENT, USER, "sender@example.test"] {
        assert!(!log.contains(secret), "{secret} in the log: {log}");
    }
}
