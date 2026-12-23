//! The socket file, who may hold it and what a client that misbehaves gets.

use std::fs::{self, Permissions};
use std::io::{BufRead as _, BufReader, Write as _};
use std::os::unix::fs::{FileTypeExt as _, PermissionsExt as _};
use std::os::unix::net::{UnixListener, UnixStream};
use std::thread;

use mailroost_daemon::client::{Client, ClientError, RESTART_COMMAND};
use mailroost_daemon::protocol::wire::MAX_REQUEST_BYTES;
use mailroost_daemon::protocol::{FailureKind, Request, Response, Role, TOO_MANY_AGENTS, VERSION};
use mailroost_daemon::server::{self, Limits, ServeError};
use serde_json::{Value, json};

use crate::rig::{Daemon, PATIENCE, eventually, quiet};

fn mode(path: &std::path::Path) -> u32 {
    fs::metadata(path).expect("the file").permissions().mode() & 0o777
}

fn tried_to_serve(daemon: &Daemon) -> Result<(), ServeError> {
    let config = daemon.config(daemon.secrets.clone(), quiet());
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("a runtime")
        .block_on(server::serve(config, std::future::ready(())))
}

fn answers(daemon: &Daemon) -> bool {
    matches!(
        daemon.call(Role::User, &Request::AccountList),
        Ok(Response::Accounts(_))
    )
}

/// A connection that speaks the protocol by hand.
pub struct Raw {
    stream: UnixStream,
    lines: BufReader<UnixStream>,
}

impl Raw {
    fn connect(daemon: &Daemon) -> Self {
        let stream = UnixStream::connect(daemon.socket()).expect("connect");
        stream.set_read_timeout(Some(PATIENCE)).expect("a timeout");
        let lines = BufReader::new(stream.try_clone().expect("a second handle"));
        Self { stream, lines }
    }

    fn greeted(daemon: &Daemon) -> Self {
        Self::greeted_as(daemon, "user")
    }

    pub fn greeted_as(daemon: &Daemon, role: &str) -> Self {
        let mut raw = Self::connect(daemon);
        raw.write(format!("{{\"version\":{VERSION},\"role\":\"{role}\"}}\n").as_bytes());
        assert_eq!(raw.read(), Some(json!({"version": VERSION})));
        raw
    }

    pub fn write(&mut self, bytes: &[u8]) {
        self.stream.write_all(bytes).expect("write");
    }

    /// The next line; `None` when the daemon closed the connection.
    pub fn read(&mut self) -> Option<Value> {
        let mut line = String::new();
        match self.lines.read_line(&mut line) {
            Ok(0) => None,
            Ok(_) => Some(serde_json::from_str(&line).expect("JSON")),
            Err(error) if error.kind() == std::io::ErrorKind::ConnectionReset => None,
            Err(error) => panic!("cannot read: {error}"),
        }
    }
}

#[test]
fn the_socket_and_its_directory_are_for_their_owner_alone() {
    let mut daemon = Daemon::new(&[]);
    fs::set_permissions(daemon.directory.path(), Permissions::from_mode(0o755)).expect("widen");

    daemon.start(quiet());

    assert_eq!(mode(daemon.directory.path()), 0o700);
    assert_eq!(mode(&daemon.socket()), 0o600);
    let kind = fs::metadata(daemon.socket())
        .expect("the socket")
        .file_type();
    assert!(kind.is_socket());
}

#[test]
fn a_second_daemon_is_turned_away_and_leaves_the_first_one_serving() {
    let daemon = Daemon::started(&[], quiet());

    let second = tried_to_serve(&daemon);

    assert_eq!(second, Err(ServeError::AlreadyRunning));
    assert!(answers(&daemon));
}

#[test]
fn a_socket_left_by_a_crash_means_not_running_and_is_replaced() {
    let mut daemon = Daemon::new(&[]);
    drop(UnixListener::bind(daemon.socket()).expect("a socket nobody listens on"));
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("a runtime");

    let before = runtime.block_on(Client::connect(&daemon.socket(), Role::User));
    daemon.start(quiet());

    assert!(matches!(before, Err(ClientError::NotRunning)));
    assert!(answers(&daemon));
}

#[test]
fn a_stopped_daemon_removes_its_socket() {
    let mut daemon = Daemon::started(&[], quiet());

    daemon.stop();

    assert!(!daemon.socket().exists());
}

#[test]
fn a_file_where_the_socket_belongs_is_left_as_it_is() {
    let daemon = Daemon::new(&[]);
    fs::write(daemon.socket(), "not a socket").expect("write");

    let refused = tried_to_serve(&daemon);

    assert_eq!(refused, Err(ServeError::NotASocket));
    assert_eq!(
        fs::read_to_string(daemon.socket()).expect("the file"),
        "not a socket"
    );
}

#[test]
fn a_data_directory_with_too_long_a_path_is_named_in_the_error_and_not_created() {
    let daemon = Daemon::new(&[]);
    let deep = daemon.directory.path().join("d".repeat(120));
    let mut config = daemon.config(daemon.secrets.clone(), quiet());
    config.data_dir.clone_from(&deep);

    let refused = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("a runtime")
        .block_on(server::serve(config, std::future::ready(())));

    assert_eq!(
        refused,
        Err(ServeError::PathTooLong(deep.join("daemon.sock")))
    );
    assert!(!deep.exists());
}

#[test]
fn a_line_that_is_not_a_request_is_answered_and_ends_the_connection() {
    let daemon = Daemon::started(&[], quiet());
    let mut raw = Raw::greeted(&daemon);

    raw.write(b"{\"sync\":\n");

    let answer = raw.read().expect("an answer");
    assert_eq!(answer["failed"]["kind"], "usage", "{answer}");
    assert_eq!(raw.read(), None);
    assert!(answers(&daemon));
}

#[test]
fn a_line_above_the_limit_is_refused_before_its_end() {
    let daemon = Daemon::started(&[], quiet());
    let mut raw = Raw::greeted(&daemon);
    let mut sender = raw.stream.try_clone().expect("a second handle");

    // why: no line feed ever follows, so only the limit can end the wait for this request
    let writing = thread::spawn(move || {
        sender.write_all(&vec![b'a'; MAX_REQUEST_BYTES + 1]).ok();
        sender
    });

    let answer = raw.read().expect("an answer");
    assert_eq!(answer["failed"]["kind"], "usage", "{answer}");
    assert_eq!(raw.read(), None);
    writing.join().expect("the writer");
    assert!(answers(&daemon));
}

#[test]
fn a_client_of_another_version_learns_the_version_and_is_served_nothing() {
    let daemon = Daemon::started(&[], quiet());
    let mut raw = Raw::connect(&daemon);

    raw.write(format!("{{\"version\":{},\"role\":\"user\"}}\n", VERSION + 1).as_bytes());

    assert_eq!(raw.read(), Some(json!({"version": VERSION})));
    assert_eq!(raw.read(), None);
}

#[test]
fn a_daemon_of_another_version_makes_the_client_name_the_restart_command() {
    let daemon = Daemon::new(&[]);
    let listener = UnixListener::bind(daemon.socket()).expect("listen");
    let other = thread::spawn(move || {
        let (stream, _) = listener.accept().expect("a client");
        let mut hello = String::new();
        BufReader::new(&stream)
            .read_line(&mut hello)
            .expect("the hello");
        writeln!(&stream, "{{\"version\":{}}}", VERSION + 1).expect("answer");
    });

    let refused = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("a runtime")
        .block_on(Client::connect(&daemon.socket(), Role::User));
    other.join().expect("the other daemon");

    let Err(error) = refused else {
        panic!("connected to another version");
    };
    assert_eq!(
        error,
        ClientError::Version {
            daemon: VERSION + 1
        }
    );
    assert!(error.to_string().contains(RESTART_COMMAND), "{error}");
}

#[test]
fn a_request_that_fails_leaves_the_connection_usable() {
    let daemon = Daemon::started(&[], quiet());
    let mut session = daemon.connect(Role::User);
    session.send(&Request::Read { id: 1 });
    let missing = session.receive();

    session.send(&Request::AccountList);

    assert!(matches!(
        missing,
        Err(ClientError::Failed(failure)) if failure.kind == FailureKind::NotFound
    ));
    assert!(matches!(session.receive(), Ok(Response::Accounts(_))));
}

#[test]
fn agents_that_hold_all_their_connections_are_refused_more_and_the_user_is_served() {
    let mut daemon = Daemon::new(&[]);
    daemon.limits = Limits {
        connections: 3,
        user_connections: 1,
        ..Limits::default()
    };
    daemon.start(quiet());
    let mut held = [Role::Agent, Role::Agent].map(|role| daemon.connect(role));
    // why: an answered request shows that the connection has its slot
    for session in &mut held {
        session.send(&Request::AccountList);
        assert!(matches!(session.receive(), Ok(Response::Accounts(_))));
    }

    let third = daemon.call(Role::Agent, &Request::AccountList);

    assert!(matches!(
        third,
        Err(ClientError::Failed(failure)) if failure.message == TOO_MANY_AGENTS
    ));
    // why: a slot is given back after its answer was sent, and until then a connection is closed
    eventually("the user is served", || served(&daemon, Role::User));

    drop(held);
    eventually("an agent is served again", || served(&daemon, Role::Agent));
}

/// Whether a new connection of `role` gets an answer.
fn served(daemon: &Daemon, role: Role) -> bool {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("a runtime")
        .block_on(async {
            match Client::connect(&daemon.socket(), role).await {
                Ok(mut client) => client.call(&Request::AccountList).await.is_ok(),
                Err(_) => false,
            }
        })
}
