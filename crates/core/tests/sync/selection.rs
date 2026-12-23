//! What gets downloaded: nothing twice, and no more than the limit allows.

use mailroost_core::db::accounts::{AccountKind, SyncLimit};
use mailroost_core::sync::{SyncError, SyncOptions};
use mailroost_testkit::{Action, Fault, Folder, LabelForm, Message};

use crate::rig::{
    ALL_MAIL, Client, Server, cut_off, fill, gmail_store, inbox_of, limited, newest, numbered,
    since, store, subjects_of,
};

#[test]
fn a_second_run_without_changes_adds_and_downloads_nothing() {
    let server = Server::start(inbox_of(60));
    let mut client = Client::new(AccountKind::Imap);
    client.sync(&server);
    let first = client.entries();
    server.take_commands();

    let summary = client.sync(&server);

    assert_eq!(summary.downloaded, 0);
    assert_eq!(summary.removed, 0);
    assert_eq!(client.entries(), first);
    assert_eq!(client.message_count(), 60);
    let commands = server.take_commands();
    assert!(
        !commands.iter().any(|line| line.contains("BODY")),
        "{commands:?}"
    );
}

/// Both as they travel; the second is `Łódź` in modified UTF-7.
const SENT_LABELS: [&str; 5] = [
    "\\Inbox",
    "&AUEA8wBkAXo-",
    "Prace domowe",
    "say \"hi\" (now)",
    "back\\slash",
];
const READ_LABELS: [&str; 5] = [
    "Prace domowe",
    "\\Inbox",
    "back\\slash",
    "say \"hi\" (now)",
    "Łódź",
];

#[test]
fn a_gmail_message_with_several_labels_is_stored_once_with_all_of_them_in_every_form() {
    for form in [LabelForm::Atom, LabelForm::Quoted, LabelForm::Literal] {
        let mut store = gmail_store();
        store.label_form = form;
        let message = numbered(1).gmail_ids(77, 77).labels(SENT_LABELS);
        store.add("INBOX", message.clone());
        store.add(ALL_MAIL, message);
        let server = Server::start(store);
        let mut client = Client::new(AccountKind::Gmail);

        client.sync(&server);

        let entries = client.entries();
        assert_eq!(entries.len(), 1, "{form:?}");
        assert_eq!(entries[0].folder, ALL_MAIL);
        let mut labels = entries[0].labels.clone();
        labels.sort();
        assert_eq!(labels, READ_LABELS, "{form:?}");
        assert!(entries[0].complete, "{form:?}");
    }
}

#[test]
fn a_gmail_message_without_labels_may_come_as_an_empty_list_or_as_nil() {
    for nil in [false, true] {
        let mut store = gmail_store();
        store.nil_for_no_labels = nil;
        store.add(ALL_MAIL, numbered(1));
        let server = Server::start(store);
        let mut client = Client::new(AccountKind::Gmail);

        client.sync(&server);

        let entries = client.entries();
        assert_eq!(entries.len(), 1, "nil: {nil}");
        assert!(entries[0].labels.is_empty());
        assert!(entries[0].complete);
    }
}

#[test]
fn changed_gmail_labels_reach_the_database_in_every_form() {
    for form in [LabelForm::Atom, LabelForm::Quoted, LabelForm::Literal] {
        let mut store = gmail_store();
        store.label_form = form;
        let uid = store.add(ALL_MAIL, numbered(1).labels(["\\Inbox"]));
        let server = Server::start(store);
        let mut client = Client::new(AccountKind::Gmail);
        client.sync(&server);

        server.update(|store| store.set_labels(ALL_MAIL, uid, &["&AUEA8wBkAXo-"]));
        let summary = client.sync(&server);

        assert_eq!(summary.updated, 1, "{form:?}");
        assert_eq!(client.entries()[0].labels, ["Łódź"], "{form:?}");
    }
}

/// 600 messages in three folders, their dates interleaved: `n % 3` picks the folder.
fn three_folders() -> Server {
    let mut store = store();
    for (rest, name) in ["INBOX", "Archive", "Projects"].into_iter().enumerate() {
        store.add_folder(Folder::new(name));
        fill(
            &mut store,
            name,
            (1..=600).filter(|n| *n as usize % 3 == rest),
        );
    }
    Server::start(store)
}

#[test]
fn a_limit_takes_the_newest_of_the_whole_account_and_full_later_adds_the_rest_once() {
    let server = three_folders();
    let mut client = Client::new(AccountKind::Imap);

    let summary = client.sync_limited(&server, newest(500));

    assert_eq!(summary.downloaded, 500);
    assert_eq!(client.message_count(), 500);
    assert_eq!(client.subjects(), subjects_of(101..=600));

    let summary = client.sync_limited(&server, SyncLimit::Full);

    assert_eq!(summary.downloaded, 100);
    assert_eq!(client.message_count(), 600);
    assert_eq!(client.entries().len(), 600);
    assert_eq!(client.subjects(), subjects_of(1..=600));
    client.assert_consistent();
}

#[test]
fn a_limit_after_an_interrupted_full_run_is_not_exceeded() {
    let server = three_folders();
    let mut client = Client::new(AccountKind::Imap);
    // why: the first batch of 50 newest messages holds one text command for each of three folders
    cut_off(
        &server,
        Fault::new("UID FETCH", Action::Drop)
            .containing("BODY.PEEK[1]")
            .after(3),
    );
    let ended = client.try_sync(&server, limited(SyncLimit::Full));
    assert!(matches!(ended, Err(SyncError::Imap(_))), "{ended:?}");
    let stored = client.message_count();
    assert!(stored > 0 && stored < 500, "{stored}");
    assert_eq!(client.pending(), 600 - stored);
    server.clear_faults();

    client.sync_limited(&server, newest(500));

    assert_eq!(client.message_count(), 500);
    assert_eq!(client.subjects(), subjects_of(101..=600));
    assert_eq!(client.pending(), 0);
}

#[test]
fn a_remembered_limit_keeps_applying_and_new_mail_still_arrives() {
    let server = Server::start(inbox_of(20));
    let mut client = Client::new(AccountKind::Imap);
    client.sync_limited(&server, newest(5));

    server.update(|store| fill(store, "INBOX", [21, 22]));
    client.sync(&server);

    assert_eq!(client.subjects(), subjects_of(16..=22));
}

#[test]
fn since_takes_only_mail_from_that_date_on() {
    let dated = |n: u32, date: &str| {
        let mut message = numbered(n);
        message.internal_date = Some(date.to_owned());
        message
    };
    let mut store = store();
    store.add_folder(Folder::new("INBOX"));
    store.add_folder(Folder::new("Archive"));
    store.add("INBOX", dated(1, "28-Feb-2026 23:59:59 +0000"));
    store.add("INBOX", dated(2, "01-Mar-2026 00:00:00 +0000"));
    store.add("Archive", dated(3, "15-Mar-2026 12:00:00 +0000"));
    store.add("Archive", dated(4, "01-Jan-2026 12:00:00 +0000"));
    // 23:30 UTC of the last day of February
    store.add("Archive", dated(5, "01-Mar-2026 00:30:00 +0100"));
    store.add(
        "INBOX",
        Message::plain("message-00006", "x").without_internal_date(),
    );
    let server = Server::start(store);
    let mut client = Client::new(AccountKind::Imap);

    let summary = client
        .try_sync(&server, limited(since("2026-03-01")))
        .expect("sync");

    assert_eq!(summary.downloaded, 2);
    assert_eq!(client.subjects(), subjects_of([2, 3]));
    let again = client
        .try_sync(&server, SyncOptions::default())
        .expect("sync");
    assert_eq!(again.downloaded, 0);
}
