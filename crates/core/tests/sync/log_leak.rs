//! A logger that takes everything sees neither the password nor anything from a mail.

use std::sync::{Mutex, PoisonError};

use log::{LevelFilter, Log, Metadata, Record};
use mailroost_core::db::accounts::AccountKind;
use mailroost_core::sync::SyncOptions;
use mailroost_testkit::{Message, Structure};

use crate::rig::{Client, PASSWORD, Server, inbox_of};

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
fn neither_the_password_nor_mail_content_is_logged_or_reported_when_parsing_fails() {
    log::set_logger(&CAPTURE).expect("the only logger of this test binary");
    log::set_max_level(LevelFilter::Trace);
    log::debug!("the logger listens");

    let mail = || {
        Message::new(format!(
            "From: {CONTENT} <{CONTENT}@example.com>\n\
             Subject: {CONTENT}\n\
             MIME-Version: 1.0\n\
             Content-Type: text/plain; charset={CONTENT}\n\
             Content-Transfer-Encoding: base64\n\
             \n\
             {CONTENT} !!!\n"
        ))
    };
    let mut store = inbox_of(2);
    store.add("INBOX", mail());
    // why: the first fails in the parser of the server's answers, with mail text inside it
    store.add(
        "INBOX",
        mail().structure(Structure::Raw(format!("((\"{CONTENT}\") \"MIXED\")"))),
    );
    store.add("INBOX", mail().structure(Structure::DamagedFlat));
    let server = Server::start(store);
    let mut client = Client::new(AccountKind::Imap);

    let summary = client.sync(&server);
    let refused = client.try_sync_as(&server, &format!("{PASSWORD}-old"), SyncOptions::default());

    assert!(summary.partial >= 2, "{summary:?}");
    let error = refused.expect_err("a wrong password");
    let mut seen = CAPTURE
        .0
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .clone();
    assert!(seen.iter().any(|line| line.contains("the logger listens")));
    seen.push(format!("{error} {error:?}"));
    seen.push(format!("{summary:?}"));
    for line in seen {
        assert!(!line.contains(PASSWORD), "the password in: {line}");
        assert!(!line.contains(CONTENT), "mail content in: {line}");
    }
}
