//! A logger that takes everything, the log of the daemon and its error answers hold neither the
//! password nor anything from a mail.

use std::num::NonZeroU16;
use std::sync::{Mutex, PoisonError};
use std::time::Duration;

use log::{LevelFilter, Log, Metadata, Record};
use mailroost_daemon::client::ClientError;
use mailroost_daemon::protocol::{Password, Request, Response, Role};
use mailroost_daemon::server::Timings;
use mailroost_testkit::{Action, Fault, Folder, Message, Structure};

use crate::rig::{Daemon, PASSWORD, Server, USER, eventually, quiet, store_with, sync_request};

const CONTENT: &str = "sentinel-content-9qk31";
const FOLDER: &str = "sentinel-folder-7pz";

struct Capture(Mutex<Vec<String>>);

impl Log for Capture {
    fn enabled(&self, _: &Metadata<'_>) -> bool {
        true
    }

    fn log(&self, record: &Record<'_>) {
        self.0
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(format!("{} {}", record.target(), record.args()));
    }

    fn flush(&self) {}
}

static CAPTURE: Capture = Capture(Mutex::new(Vec::new()));

#[test]
fn neither_the_password_nor_mail_content_reaches_a_log_or_an_error_of_the_daemon() {
    log::set_logger(&CAPTURE).expect("the only logger of this test binary");
    log::set_max_level(LevelFilter::Trace);
    log::debug!("the logger listens");
    let broken = || {
        Message::new(format!(
            "From: {CONTENT} <{CONTENT}@example.test>\n\
             Subject: {CONTENT}\n\
             MIME-Version: 1.0\n\
             Content-Type: text/plain; charset={CONTENT}\n\
             Content-Transfer-Encoding: base64\n\
             \n\
             {CONTENT} !!!\n"
        ))
    };
    let mut store = store_with(&["first"]);
    store.add_folder(Folder::new(FOLDER));
    store.add(FOLDER, broken());
    store.add(
        "INBOX",
        broken().structure(Structure::Raw(format!("((\"{CONTENT}\") \"MIXED\")"))),
    );
    store.add("INBOX", broken().structure(Structure::DamagedFlat));
    let refused_uid = store.add("INBOX", broken());
    let server = Server::start(store);
    server.inject(
        Fault::new("UID FETCH", Action::No(None))
            .containing("BODY")
            .for_uids([refused_uid])
            .always(),
    );
    let timings = Timings {
        full_interval: Duration::from_millis(100),
        full_gap: Duration::ZERO,
        ..quiet()
    };
    let daemon = Daemon::started(&[&server], timings);
    let port = NonZeroU16::new(server.port()).expect("a port");
    let add = |password: String| Request::AccountAdd {
        host: "localhost".to_owned(),
        port,
        login: USER.to_owned(),
        password: Password::new(password),
    };
    let mut errors = Vec::new();
    let mut note = |answer: Result<Response, ClientError>| match answer {
        Err(error) => errors.push(format!("{error} {error:?}")),
        Ok(Response::AccountFailed { failure, .. }) => errors.push(failure.message),
        Ok(_) => {}
    };

    note(daemon.call(Role::User, &add(format!("{PASSWORD}-old"))));
    daemon.add(&server);
    daemon.sync();
    note(daemon.call(Role::User, &add(PASSWORD.to_owned())));
    note(daemon.call(Role::Agent, &add(PASSWORD.to_owned())));
    note(daemon.call(Role::User, &Request::Read { id: 999 }));
    server.inject(Fault::new("LIST", Action::Bye(None)).always());
    eventually("a run in the background fails", || {
        daemon.log().contains("pass failed")
    });
    server.clear_faults();
    server.inject(Fault::new("LOGIN", Action::No(Some("AUTHENTICATIONFAILED"))).always());
    eventually("the password is refused", || {
        daemon.log().contains("password refused")
    });
    let mut session = daemon.connect(Role::User);
    session.send(&sync_request());
    for response in session.until_done() {
        note(Ok(response));
    }
    note(daemon.call(Role::User, &Request::Folders));

    let log = daemon.log();
    assert!(log.contains("full pass done"), "{log}");
    assert!(errors.len() >= 5, "{}", errors.len());
    for secret in [PASSWORD, CONTENT, FOLDER, USER] {
        assert!(!log.contains(secret), "{secret} in the log: {log}");
    }
    let mut seen = CAPTURE
        .0
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .clone();
    assert!(seen.iter().any(|line| line.contains("the logger listens")));
    seen.extend(errors);
    for line in seen {
        assert!(!line.contains(PASSWORD), "the password in: {line}");
        assert!(!line.contains(CONTENT), "mail content in: {line}");
    }
}
