//! `mailroost mcp` as a process, since its standard output belongs to the protocol.

use std::io::{BufRead as _, BufReader, Read as _, Write as _};
use std::path::Path;
use std::process::{ChildStdin, Command, Stdio};
use std::sync::Arc;
use std::sync::mpsc::{self, Receiver};
use std::thread;
use std::time::{Duration, Instant};

use mailroost_core::secret_store::InMemorySecretStore;
use mailroost_daemon::protocol::socket_path;
use mailroost_daemon::server::{self, Config, Limits, Timings};
use serde_json::{Value, json};
use tempfile::TempDir;
use tokio::sync::oneshot;

const PATIENCE: Duration = Duration::from_secs(30);

fn send(input: &mut ChildStdin, message: &Value) {
    writeln!(input, "{message}").expect("write to the server");
}

fn answer(lines: &Receiver<String>, id: u64) -> Value {
    let line = lines.recv_timeout(PATIENCE).expect("an answer in time");
    let message: Value = serde_json::from_str(&line).expect("a line of the protocol");
    assert_eq!(message["jsonrpc"], "2.0", "{line}");
    assert_eq!(message["id"], id, "{line}");
    message
}

/// Runs `mailroost mcp` for a user whose home is `home`, asks for the accounts and ends the input.
/// Returns the result of that call.
fn accounts_through_the_binary(home: &Path) -> Value {
    let mut child = Command::new(env!("CARGO_BIN_EXE_mailroost"))
        .arg("mcp")
        .env("HOME", home)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("start mailroost");
    let mut input = child.stdin.take().expect("input");
    let output = BufReader::new(child.stdout.take().expect("output"));
    let (sender, lines) = mpsc::channel();
    let reader = thread::spawn(move || {
        for line in output.lines() {
            sender.send(line.expect("UTF-8")).expect("the test listens");
        }
        sender
    });

    send(
        &mut input,
        &json!({"jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {
            "protocolVersion": "2025-06-18",
            "capabilities": {},
            "clientInfo": {"name": "test", "version": "1"}
        }}),
    );
    answer(&lines, 1);
    send(
        &mut input,
        &json!({"jsonrpc": "2.0", "method": "notifications/initialized"}),
    );
    send(
        &mut input,
        &json!({"jsonrpc": "2.0", "id": 2, "method": "tools/call",
            "params": {"name": "list_accounts", "arguments": {}}}),
    );
    let result = answer(&lines, 2)["result"].clone();
    drop(input);

    let started = Instant::now();
    let status = loop {
        if let Some(status) = child.try_wait().expect("the process") {
            break status;
        }
        if started.elapsed() > PATIENCE {
            child.kill().expect("end the process");
            panic!("the server did not end with its input");
        }
        thread::sleep(Duration::from_millis(10));
    };
    drop(reader.join().expect("the reader"));
    let mut errors = String::new();
    child
        .stderr
        .take()
        .expect("errors")
        .read_to_string(&mut errors)
        .expect("UTF-8");
    assert!(status.success(), "{status}: {errors}");
    assert_eq!(errors, "");
    assert!(lines.try_recv().is_err(), "more than the two answers");
    result
}

#[test]
fn mcp_writes_only_protocol_lines_with_and_without_a_daemon() {
    // why: the socket is under `Library/Application Support` of the home, and the path of a socket
    // is limited to about 100 bytes, which the usual temporary directory of macOS uses up
    let home = TempDir::new_in("/tmp").expect("a temporary directory");
    let data_dir = home.path().join("Library/Application Support/mailroost");

    let without = accounts_through_the_binary(home.path());

    let config = Config {
        data_dir: data_dir.clone(),
        secrets: Arc::new(InMemorySecretStore::default()),
        extra_roots: Vec::new(),
        limits: Limits::default(),
        timings: Timings::default(),
    };
    let (stop, stopped) = oneshot::channel::<()>();
    let daemon = thread::spawn(move || {
        tokio::runtime::Builder::new_multi_thread()
            .enable_all()
            .build()
            .expect("a runtime")
            .block_on(server::serve(config, async {
                stopped.await.ok();
            }))
    });
    let socket = socket_path(&data_dir);
    let started = Instant::now();
    while std::os::unix::net::UnixStream::connect(&socket).is_err() {
        assert!(!daemon.is_finished(), "the daemon ended");
        assert!(started.elapsed() < PATIENCE, "the daemon did not start");
        thread::sleep(Duration::from_millis(10));
    }
    let with = accounts_through_the_binary(home.path());
    stop.send(()).expect("stop the daemon");
    daemon.join().expect("the daemon").expect("it served");

    assert_eq!(without["isError"], true);
    let without = without["content"][0]["text"].as_str().expect("text");
    assert!(without.contains("`mailroost daemon install`"), "{without}");
    assert_eq!(with["isError"], false, "{with}");
}
