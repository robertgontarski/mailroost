//! The quick pass: what it takes, and what it leaves to a full run.

use std::ops::ControlFlow;

use mailroost_core::db::accounts::{AccountKind, AccountRowId};
use mailroost_core::sync::{FullPassReason, Paused, QuickSummary, SyncSummary};
use mailroost_testkit::{Action, Fault, Folder, Store};

use crate::rig::{Client, Server, connector, fill, inbox_of, numbered, subjects_of};

/// A full run that is under way when `arrives` changes the server, followed by a quick pass in its
/// first pause.
fn quick_pass_inside_a_full_run(
    server: &Server,
    client: &mut Client,
    arrives: impl FnOnce(&mut Store),
) -> (SyncSummary, QuickSummary) {
    let account: AccountRowId = client.account;
    let mut arrives = Some(arrives);
    let mut quick = None;
    let full = client.sync_pausing(server, async |mut paused: Paused<'_>| {
        if let Some(arrives) = arrives.take() {
            server.update(arrives);
            quick = Some(
                paused
                    .quick_sync(account, connector(server))
                    .await
                    .expect("a quick pass"),
            );
        }
        ControlFlow::Continue(())
    });
    (full, quick.expect("the full run paused"))
}

#[test]
fn a_quick_pass_takes_new_mail_and_removes_nothing() {
    let server = Server::start(inbox_of(3));
    let mut client = Client::new(AccountKind::Imap);
    client.sync(&server);
    server.update(|store| {
        store.expunge("INBOX", 1);
        store.add("INBOX", numbered(4));
    });

    let quick = client.quick(&server);

    assert_eq!((quick.summary.downloaded, quick.summary.removed), (1, 0));
    assert!(!quick.needs_full_pass(), "{quick:?}");
    assert_eq!(client.subjects(), subjects_of(1..=4));
    client.assert_consistent();
}

#[test]
fn a_new_folder_and_a_new_uidvalidity_are_left_to_the_full_run() {
    let server = Server::start(inbox_of(3));
    let mut client = Client::new(AccountKind::Imap);
    client.sync(&server);
    let before = client.entries();
    server.update(|store| {
        store.renumber("INBOX", 7, 101);
        store.add_folder(Folder::new("Archive"));
        fill(store, "Archive", [4]);
    });

    let quick = client.quick(&server);

    let mut wanted = quick.full_pass.clone();
    wanted.sort_by(|a, b| a.0.cmp(&b.0));
    assert_eq!(
        wanted,
        [
            ("Archive".to_owned(), FullPassReason::NotSynchronized),
            ("INBOX".to_owned(), FullPassReason::UidValidityChanged),
        ]
    );
    assert_eq!(quick.summary.downloaded, 0);
    assert_eq!(client.entries(), before);

    client.sync(&server);

    assert_eq!(client.subjects(), subjects_of(1..=4));
    client.assert_consistent();
}

#[test]
fn a_message_a_quick_pass_gives_up_inside_a_full_run_stays_counted() {
    let server = Server::start(inbox_of(3));
    let mut client = Client::new(AccountKind::Imap);
    client.sync(&server);
    server.update(|store| fill(store, "INBOX", [4]));
    server.inject(
        Fault::new("UID FETCH", Action::No(None))
            .containing("BODY")
            .for_uids([5])
            .always(),
    );

    let (full, quick) = quick_pass_inside_a_full_run(&server, &mut client, |store| {
        fill(store, "INBOX", [5]);
    });

    assert_eq!(quick.summary.failed, 1);
    assert_eq!(full.failed_total, 1);
    assert_eq!(client.subjects(), subjects_of(1..=4));
}

#[test]
fn a_message_a_quick_pass_leaves_queued_inside_a_full_run_is_downloaded_later() {
    let server = Server::start(inbox_of(3));
    let mut client = Client::new(AccountKind::Imap);
    client.sync(&server);
    server.update(|store| fill(store, "INBOX", [4]));
    server.inject(
        Fault::new("UID FETCH", Action::Drop)
            .containing("BODY")
            .for_uids([5])
            .always(),
    );

    let (full, quick) = quick_pass_inside_a_full_run(&server, &mut client, |store| {
        fill(store, "INBOX", [5]);
    });

    assert_eq!(quick.summary.left, 1);
    assert_eq!(full.failed_total, 0);
    assert_eq!(client.pending(), 1);

    server.clear_faults();
    client.sync(&server);

    assert_eq!(client.subjects(), subjects_of(1..=5));
    assert_eq!(client.pending(), 0);
    client.assert_consistent();
}

#[test]
fn a_folder_that_returns_during_a_full_run_keeps_what_a_quick_pass_stored_there() {
    let mut store = inbox_of(3);
    store.add_folder(Folder::new("Archive"));
    fill(&mut store, "Archive", [11, 12]);
    let server = Server::start(store);
    let mut client = Client::new(AccountKind::Imap);
    client.sync(&server);
    let archive = server.update(|store| {
        let archive = store.folder("Archive").clone();
        store.remove_folder("Archive");
        fill(store, "INBOX", [4]);
        archive
    });

    let (full, quick) = quick_pass_inside_a_full_run(&server, &mut client, |store| {
        store.add_folder(archive);
        fill(store, "Archive", [13]);
    });

    assert_eq!(quick.summary.downloaded, 1);
    assert_eq!((full.removed, full.removed_folders), (0, Vec::new()));
    assert!(client.folder_names().contains("Archive"));
    assert_eq!(client.subjects(), subjects_of((1..=4).chain(11..=13)));
    client.assert_consistent();
}

/// Takes `Archive` off the server before a full run and brings it back in its first pause, with
/// message 13 that a quick pass cannot download because of `fault`.
fn archive_returns_during_a_full_run(
    archived: impl IntoIterator<Item = u32>,
    fault: Action,
) -> (Client, SyncSummary, QuickSummary) {
    let mut store = inbox_of(3);
    store.add_folder(Folder::new("Archive"));
    fill(&mut store, "Archive", archived);
    let server = Server::start(store);
    let mut client = Client::new(AccountKind::Imap);
    client.sync(&server);
    let archive = server.update(|store| {
        let archive = store.folder("Archive").clone();
        store.remove_folder("Archive");
        fill(store, "INBOX", [4]);
        archive
    });
    let uid = archive.uid_next;
    // why: the full run fetches no body of this UID in `INBOX`, so only `Archive` is hit
    server.inject(
        Fault::new("UID FETCH", fault)
            .containing("BODY")
            .for_uids([uid])
            .always(),
    );

    let (full, quick) = quick_pass_inside_a_full_run(&server, &mut client, |store| {
        store.add_folder(archive);
        fill(store, "Archive", [13]);
    });

    (client, full, quick)
}

#[test]
fn a_folder_that_returns_during_a_full_run_keeps_a_message_a_quick_pass_gave_up() {
    let (client, full, quick) = archive_returns_during_a_full_run([11, 12], Action::No(None));

    assert_eq!(quick.summary.failed, 1);
    assert_eq!((full.failed_total, full.removed_folders), (1, Vec::new()));
    assert!(client.folder_names().contains("Archive"));
}

#[test]
fn a_folder_that_returns_during_a_full_run_keeps_a_message_a_quick_pass_left_queued() {
    let (client, full, quick) = archive_returns_during_a_full_run([], Action::Drop);

    assert_eq!(quick.summary.left, 1);
    assert_eq!((client.pending(), full.removed_folders), (1, Vec::new()));
    assert!(client.folder_names().contains("Archive"));
}

#[test]
fn a_vanished_folder_with_only_an_old_given_up_message_is_removed() {
    let mut store = inbox_of(3);
    store.add_folder(Folder::new("Archive"));
    fill(&mut store, "Archive", 11..=14);
    let server = Server::start(store);
    let mut client = Client::new(AccountKind::Imap);
    // why: only `Archive` reaches UID 4
    server.inject(
        Fault::new("UID FETCH", Action::No(None))
            .containing("BODY")
            .for_uids([4])
            .always(),
    );
    assert_eq!(client.sync(&server).failed_total, 1);
    server.clear_faults();
    server.update(|store| store.remove_folder("Archive"));

    let summary = client.sync(&server);

    assert_eq!(summary.removed_folders, ["Archive"]);
    assert_eq!(summary.failed_total, 0);
    assert_eq!(client.subjects(), subjects_of(1..=3));
    client.assert_consistent();
}

#[test]
fn a_highestmodseq_above_63_bits_does_not_stop_a_quick_pass() {
    let mut store = inbox_of(3);
    store.condstore = true;
    let server = Server::start(store);
    let mut client = Client::new(AccountKind::Imap);
    client.sync(&server);
    server.update(|store| {
        fill(store, "INBOX", [4]);
        store.folder_mut("INBOX").highest_modseq = u64::MAX;
    });

    let quick = client.quick(&server);

    assert_eq!(quick.summary.downloaded, 1);
    assert_eq!(client.subjects(), subjects_of(1..=4));
    client.assert_consistent();
}
