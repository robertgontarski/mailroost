//! A folder whose `UIDVALIDITY` changed is rebuilt without duplicates and without losing mail on
//! the way.

use std::collections::BTreeSet;

use mailroost_core::db::accounts::AccountKind;
use mailroost_core::sync::{HoldReason, SyncError, SyncOptions};
use mailroost_testkit::{Action, Fault};

use crate::rig::{
    ALL_MAIL, Client, Entry, Server, cut_off, fill, gmail_store, inbox_of, subjects_of,
    without_rows,
};

fn rows(entries: &[Entry]) -> BTreeSet<(String, i64)> {
    entries.iter().map(|e| (e.subject.clone(), e.row)).collect()
}

#[test]
fn a_plain_imap_folder_is_rebuilt_without_duplicates_whether_or_not_uids_overlap() {
    for first_uid in [1, 1000] {
        let server = Server::start(inbox_of(8));
        let mut client = Client::new(AccountKind::Imap);
        client.sync(&server);

        server.update(|store| store.renumber("INBOX", 2, first_uid));
        let summary = client.sync(&server);

        assert_eq!(summary.rebuilt_folders, ["INBOX"]);
        assert_eq!(summary.downloaded, 8);
        assert!(summary.held.is_empty(), "{:?}", summary.held);
        let entries = client.entries();
        let positions: Vec<(u32, u32)> = entries.iter().map(|e| (e.uidvalidity, e.uid)).collect();
        let expected: Vec<(u32, u32)> = (first_uid..first_uid + 8).map(|uid| (2, uid)).collect();
        assert_eq!(positions, expected);
        assert_eq!(client.message_count(), 8);
        assert_eq!(client.subjects(), subjects_of(1..=8));
        client.assert_consistent();
    }
}

#[test]
fn a_gmail_rebuild_keeps_every_message_and_downloads_no_content() {
    let mut store = gmail_store();
    fill(&mut store, ALL_MAIL, 1..=8);
    let server = Server::start(store);
    let mut client = Client::new(AccountKind::Gmail);
    client.sync(&server);
    let before = client.entries();
    server.take_commands();

    server.update(|store| store.renumber(ALL_MAIL, 2, 500));
    let summary = client.sync(&server);

    assert_eq!((summary.downloaded, summary.linked), (0, 8));
    let after = client.entries();
    assert_eq!(rows(&after), rows(&before));
    assert!(after.iter().all(|e| e.uidvalidity == 2 && e.uid >= 500));
    assert_eq!(client.message_count(), 8);
    let commands = server.take_commands();
    assert!(
        !commands.iter().any(|line| line.contains("BODY")),
        "{commands:?}"
    );
    client.assert_consistent();
}

#[test]
fn an_interrupted_plain_rebuild_keeps_the_old_copies_until_the_new_ones_are_there() {
    let rebuilt = |server: &Server, client: &mut Client| {
        server.update(|store| store.renumber("INBOX", 2, 1000));
        client.sync(server);
        without_rows(client.entries())
    };
    let server = Server::start(inbox_of(120));
    let mut client = Client::new(AccountKind::Imap);
    client.sync(&server);
    let expected = rebuilt(&server, &mut client);

    let server = Server::start(inbox_of(120));
    let mut client = Client::new(AccountKind::Imap);
    client.sync(&server);
    let old = client.entries();
    server.update(|store| store.renumber("INBOX", 2, 1000));
    cut_off(
        &server,
        Fault::new("UID FETCH", Action::Drop)
            .containing("BODY.PEEK[1]")
            .after(1),
    );

    let ended = client.try_sync(&server, SyncOptions::default());

    assert!(matches!(ended, Err(SyncError::Imap(_))), "{ended:?}");
    let during = client.entries();
    let kept: Vec<&Entry> = during.iter().filter(|e| e.uidvalidity == 1).collect();
    assert_eq!(kept, old.iter().collect::<Vec<_>>());
    assert_eq!(during.len(), 170);

    server.clear_faults();
    client.sync(&server);

    assert_eq!(without_rows(client.entries()), expected);
    assert_eq!(client.message_count(), 120);
    assert_eq!(client.pending(), 0);
    client.assert_consistent();
}

#[test]
fn an_interrupted_gmail_rebuild_keeps_every_message_under_its_old_id() {
    let mut store = gmail_store();
    fill(&mut store, ALL_MAIL, 1..=8);
    let server = Server::start(store);
    let mut client = Client::new(AccountKind::Gmail);
    client.sync(&server);
    let before = client.entries();
    server.update(|store| store.renumber(ALL_MAIL, 2, 500));
    cut_off(
        &server,
        Fault::new("UID FETCH", Action::Drop).containing("X-GM-MSGID"),
    );

    let ended = client.try_sync(&server, SyncOptions::default());

    assert!(matches!(ended, Err(SyncError::Imap(_))), "{ended:?}");
    assert_eq!(client.entries(), before);

    server.clear_faults();
    client.sync(&server);

    let after = client.entries();
    assert_eq!(rows(&after), rows(&before));
    assert_eq!(after.len(), 8);
    client.assert_consistent();
}

#[test]
fn a_rebuild_that_would_lose_much_mail_waits_for_consent() {
    let server = Server::start(inbox_of(20));
    let mut client = Client::new(AccountKind::Imap);
    client.sync(&server);

    server.update(|store| {
        for uid in 1..=6 {
            store.expunge("INBOX", uid);
        }
        store.renumber("INBOX", 2, 1000);
    });
    let summary = client.sync(&server);

    assert_eq!(summary.held.len(), 1);
    assert_eq!(summary.held[0].reason, HoldReason::TooMany);
    assert_eq!(client.message_count(), 34);

    client.allow_mass_delete(&server);

    assert_eq!(client.message_count(), 14);
    assert_eq!(client.subjects(), subjects_of(7..=20));
}

#[test]
fn a_rebuild_that_could_not_download_one_message_keeps_the_old_copies() {
    let server = Server::start(inbox_of(8));
    let mut client = Client::new(AccountKind::Imap);
    client.sync(&server);
    let old = client.entries();
    server.update(|store| store.renumber("INBOX", 2, 1000));
    server.inject(
        Fault::new("UID FETCH", Action::Drop)
            .containing("BODY")
            .for_uids([1003])
            .always(),
    );

    let summary = client.sync(&server);

    assert_eq!((summary.left, summary.removed), (1, 0));
    assert_eq!(summary.held.len(), 1);
    assert_eq!(summary.held[0].reason, HoldReason::DownloadPending);
    let during = client.entries();
    let kept: Vec<&Entry> = during.iter().filter(|e| e.uidvalidity == 1).collect();
    assert_eq!(kept, old.iter().collect::<Vec<_>>());

    server.clear_faults();
    client.sync(&server);

    assert_eq!(client.message_count(), 8);
    assert_eq!(client.subjects(), subjects_of(1..=8));
    client.assert_consistent();
}
