//! A logger that takes everything, and the error stream, see neither the password nor anything
//! from a mail.

use std::sync::{Mutex, PoisonError};

use log::{LevelFilter, Log, Metadata, Record};
use mailroost_cli::Exit;
use mailroost_testkit::{Action, FakeServer, Fault, Message, Structure};

use crate::rig::{Mailroost, PASSWORD, USER, inbox_of};

const CONTENT: &str = "sentinel-content-9qk31";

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
fn mailroost_never_logs_or_reports_the_password_or_mail_content_even_when_parsing_fails() {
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
    let mut store = inbox_of(2);
    store.add("INBOX", broken());
    // why: these two fail in the parser of the server's answers, with mail text inside it
    store.add(
        "INBOX",
        broken().structure(Structure::Raw(format!("((\"{CONTENT}\") \"MIXED\")"))),
    );
    store.add("INBOX", broken().structure(Structure::DamagedFlat));
    let refused_uid = store.add("INBOX", broken());
    let server = FakeServer::start(store);
    let mut mailroost = Mailroost::new();
    mailroost.roots.push(server.ca_der());
    server.inject(
        Fault::new("UID FETCH", Action::No(None))
            .containing("BODY")
            .for_uids([refused_uid])
            .always(),
    );

    let refused = mailroost.add_with(&server, USER, &format!("{PASSWORD}-old"));
    let added = mailroost.add_with(&server, USER, PASSWORD).ok();
    let synced = mailroost.command(&["sync"]);
    let missing = mailroost.command(&["read", "999"]);
    let listed = mailroost.command(&["folders"]).ok();
    mailroost.settle(&server);
    server.inject(Fault::new("LOGIN", Action::Bye(None)));
    let dropped = mailroost.command(&["sync"]);

    assert_eq!(refused.exit, Exit::Authentication);
    assert_eq!(synced.exit, Exit::Partial, "{}{}", synced.out, synced.err);
    assert!(
        synced.out.contains("not readable in full"),
        "{}",
        synced.out
    );
    let mut seen = CAPTURE
        .0
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .clone();
    assert!(seen.iter().any(|line| line.contains("the logger listens")));
    for run in [refused, added, synced, missing, listed, dropped] {
        seen.push(run.out);
        seen.push(run.err);
    }
    for line in seen {
        assert!(!line.contains(PASSWORD), "the password in: {line}");
        assert!(!line.contains(CONTENT), "mail content in: {line}");
    }
}
