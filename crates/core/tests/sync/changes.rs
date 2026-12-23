//! Later runs: changed flags, and what may and may not be removed.

use std::num::NonZeroU32;

use mailroost_core::db::accounts::AccountKind;
use mailroost_core::db::mailboxes::{self, MailboxUid};
use mailroost_core::db::messages::{self, BodyState, Flags, Message, MessageText};
use mailroost_core::sync::{Held, HoldReason, SyncError, SyncOptions, SyncSummary};
use mailroost_testkit::{Action, Fault, Store};

use crate::rig::{ALL_MAIL, Client, Server, fill, gmail_store, inbox_of, numbered, subjects_of};

fn condstore(count: u32) -> Server {
    let mut store = inbox_of(count);
    store.condstore = true;
    Server::start(store)
}

fn synced(server: &Server) -> Client {
    let mut client = Client::new(AccountKind::Imap);
    client.sync(server);
    client
}

fn seen(client: &Client) -> Vec<u32> {
    client
        .entries()
        .iter()
        .filter(|entry| entry.seen)
        .map(|entry| entry.uid)
        .collect()
}

fn asked_for_changes_only(commands: &[String]) -> bool {
    commands.iter().any(|line| line.contains("CHANGEDSINCE"))
}

#[test]
fn with_condstore_removing_one_message_removes_only_that_one() {
    let server = condstore(10);
    let mut client = synced(&server);
    server.take_commands();

    server.update(|store| store.expunge("INBOX", 4));
    let summary = client.sync(&server);

    assert!(asked_for_changes_only(&server.take_commands()));
    assert_eq!(summary.removed, 1);
    assert_eq!(client.subjects(), subjects_of((1..=10).filter(|&n| n != 4)));
    assert_eq!(client.message_count(), 9);
    client.assert_consistent();
}

#[test]
fn with_condstore_a_change_of_the_read_state_reaches_the_database_both_ways() {
    let server = condstore(5);
    let mut client = synced(&server);
    server.take_commands();

    server.update(|store| store.set_flags("INBOX", 2, &["\\Seen"]));
    assert_eq!(client.sync(&server).updated, 1);
    assert_eq!(seen(&client), [2]);

    server.update(|store| store.set_flags("INBOX", 2, &[]));
    assert_eq!(client.sync(&server).updated, 1);
    assert!(seen(&client).is_empty());

    assert!(asked_for_changes_only(&server.take_commands()));
}

#[test]
fn every_flag_is_compared_when_the_server_refuses_to_tell_only_the_changes() {
    for refusal in [Action::No(None), Action::Bad] {
        let server = condstore(5);
        let mut client = synced(&server);
        server.update(|store| store.set_flags("INBOX", 3, &["\\Seen"]));
        server.inject(Fault::new("UID FETCH", refusal.clone()).containing("CHANGEDSINCE"));

        client.sync(&server);

        assert_eq!(server.pending_faults(), 0, "{refusal:?}");
        assert_eq!(seen(&client), [3], "{refusal:?}");
    }
}

#[test]
fn every_flag_is_compared_when_the_server_counts_anew_or_loses_condstore() {
    let counts_anew: fn(&mut Store) = |store| {
        store.set_flags("INBOX", 3, &["\\Seen"]);
        store.folder_mut("INBOX").highest_modseq = 1;
        store.message_mut("INBOX", 3).modseq = 1;
    };
    let loses_condstore: fn(&mut Store) = |store| {
        store.set_flags("INBOX", 3, &["\\Seen"]);
        store.condstore = false;
        store.message_mut("INBOX", 3).modseq = 1;
    };
    for change in [counts_anew, loses_condstore] {
        let server = condstore(5);
        let mut client = synced(&server);
        server.take_commands();

        server.update(change);
        client.sync(&server);

        assert!(!asked_for_changes_only(&server.take_commands()));
        assert_eq!(seen(&client), [3]);
    }
}

#[test]
fn without_condstore_flags_and_removals_are_found_too() {
    let server = Server::start(inbox_of(5));
    let mut client = synced(&server);

    server.update(|store| {
        store.set_flags("INBOX", 2, &["\\Seen"]);
        store.expunge("INBOX", 5);
    });
    let summary = client.sync(&server);

    assert_eq!((summary.updated, summary.removed), (1, 1));
    assert_eq!(seen(&client), [2]);
    assert_eq!(client.subjects(), subjects_of(1..=4));
}

#[test]
fn gmail_flags_are_compared_in_full_even_with_condstore() {
    let mut store = gmail_store();
    store.condstore = true;
    fill(&mut store, ALL_MAIL, 1..=3);
    let server = Server::start(store);
    let mut client = Client::new(AccountKind::Gmail);
    client.sync(&server);
    server.take_commands();

    server.update(|store| store.set_flags(ALL_MAIL, 2, &["\\Seen"]));
    client.sync(&server);

    assert!(!asked_for_changes_only(&server.take_commands()));
    assert_eq!(seen(&client), [2]);
}

fn expunge(server: &Server, uids: impl IntoIterator<Item = u32>) {
    server.update(|store| {
        for uid in uids {
            store.expunge("INBOX", uid);
        }
    });
}

fn held(folder: &str, messages: u64, reason: HoldReason) -> Vec<Held> {
    vec![Held {
        folder: folder.to_owned(),
        messages,
        reason,
    }]
}

/// Stores `stored` messages, removes `lost` of them on the server and synchronizes again.
fn lose(stored: u32, lost: u32) -> (Server, Client, SyncSummary) {
    let server = Server::start(inbox_of(stored));
    let mut client = synced(&server);
    expunge(&server, 1..=lost);
    let summary = client.sync(&server);
    (server, client, summary)
}

#[test]
fn up_to_five_lost_messages_or_up_to_a_tenth_of_a_folder_are_removed() {
    for (stored, lost) in [(6, 5), (10, 5), (60, 6)] {
        let (_server, client, summary) = lose(stored, lost);

        assert_eq!(summary.removed, u64::from(lost), "{lost} of {stored}");
        assert!(summary.held.is_empty(), "{lost} of {stored}");
        assert_eq!(client.message_count(), u64::from(stored - lost));
        client.assert_consistent();
    }
}

#[test]
fn more_than_five_lost_messages_that_are_over_a_tenth_wait_for_consent() {
    for (stored, lost) in [(7, 6), (59, 6)] {
        let (server, mut client, summary) = lose(stored, lost);

        assert_eq!(summary.removed, 0, "{lost} of {stored}");
        assert_eq!(
            summary.held,
            held("INBOX", u64::from(lost), HoldReason::TooMany)
        );
        assert_eq!(client.message_count(), u64::from(stored));

        // why: without consent it stays held on every later run
        assert_eq!(client.sync(&server).removed, 0);

        assert_eq!(client.allow_mass_delete(&server).removed, u64::from(lost));
        assert_eq!(client.subjects(), subjects_of(lost + 1..=stored));
        client.assert_consistent();
    }
}

/// An inbox whose first run stored nothing, then `count` messages written straight into the
/// database at the positions the server has them, so that no run has to download them.
fn seeded(count: u32) -> (Server, Client) {
    let server = Server::start(inbox_of(0));
    let mut client = synced(&server);
    server.update(|store| fill(store, "INBOX", 1..=count));

    let account = client.account;
    let inbox = mailboxes::list(client.database.connection(), account).expect("folders")[0].id;
    let transaction = client
        .database
        .connection_mut()
        .transaction()
        .expect("begin");
    for uid in 1..=count {
        let message = Message {
            account,
            gmail: None,
            message_id: None,
            in_reply_to: None,
            references: None,
            internal_date: None,
            sent_date: None,
            size: 0,
            body_state: BodyState::Complete,
            text: MessageText::default(),
            html: None,
            addresses: Default::default(),
            labels: Default::default(),
            attachments: Vec::new(),
        };
        let id = messages::insert(&transaction, &message).expect("insert");
        let position = MailboxUid {
            mailbox: inbox,
            uidvalidity: NonZeroU32::MIN,
            uid: NonZeroU32::new(uid).expect("non-zero"),
        };
        messages::add_location(&transaction, position, id, Flags::default()).expect("location");
    }
    transaction.commit().expect("commit");
    (server, client)
}

#[test]
fn a_thousand_lost_messages_are_removed_and_one_more_waits_for_consent() {
    // both are under a tenth of the folder, so only the count decides
    for (lost, removed) in [(1000, 1000), (1001, 0)] {
        let (server, mut client) = seeded(10_100);
        server.update(|store| {
            store
                .folder_mut("INBOX")
                .messages
                .retain(|message| message.uid > lost);
        });

        let summary = client.sync(&server);

        assert_eq!(summary.removed, removed, "{lost} lost");
        assert_eq!(client.message_count(), 10_100 - removed);
        if removed == 0 {
            assert_eq!(
                summary.held,
                held("INBOX", u64::from(lost), HoldReason::TooMany)
            );
        }
    }
}

#[test]
fn an_emptied_folder_removes_nothing_without_consent() {
    let server = Server::start(inbox_of(3));
    let mut client = synced(&server);
    expunge(&server, 1..=3);

    let summary = client.sync(&server);

    assert_eq!(summary.held, held("INBOX", 3, HoldReason::EmptyList));
    assert_eq!(client.message_count(), 3);
    assert_eq!(client.allow_mass_delete(&server).removed, 3);
    assert_eq!(client.message_count(), 0);
}

#[test]
fn a_list_shorter_than_the_folder_removes_nothing_even_with_consent() {
    let server = Server::start(inbox_of(10));
    let mut client = synced(&server);
    server.inject(Fault::new("UID SEARCH", Action::Omit).for_uids([2]));
    let options = SyncOptions {
        allow_mass_delete: true,
        ..SyncOptions::default()
    };

    let summary = client.try_sync(&server, options).expect("sync");

    assert_eq!(server.pending_faults(), 0);
    assert_eq!(summary.held, held("INBOX", 1, HoldReason::IncompleteList));
    assert_eq!(client.message_count(), 10);
}

#[test]
fn a_server_that_lists_no_folders_removes_nothing_without_consent() {
    let server = Server::start(inbox_of(3));
    let mut client = synced(&server);
    server.update(|store| store.remove_folder("INBOX"));

    let summary = client.sync(&server);

    assert_eq!(summary.held, held("INBOX", 3, HoldReason::EmptyList));
    assert_eq!(client.message_count(), 3);
    assert_eq!(client.allow_mass_delete(&server).removed, 3);
    assert_eq!(client.message_count(), 0);
    assert!(client.folder_names().is_empty());
}

#[test]
fn a_gmail_account_that_no_longer_shows_all_mail_keeps_everything() {
    let mut store = gmail_store();
    fill(&mut store, ALL_MAIL, 1..=3);
    let server = Server::start(store);
    let mut client = Client::new(AccountKind::Gmail);
    client.sync(&server);
    let before = client.entries();
    let options = SyncOptions {
        allow_mass_delete: true,
        ..SyncOptions::default()
    };

    server.update(|store| store.remove_folder(ALL_MAIL));
    let ended = client.try_sync(&server, options);

    assert_eq!(ended, Err(SyncError::AllMailMissing));
    assert_eq!(client.entries(), before);
}

#[test]
fn a_gmail_message_gone_from_all_mail_is_removed() {
    let mut store = gmail_store();
    store.add(ALL_MAIL, numbered(1));
    store.add(ALL_MAIL, numbered(2));
    let server = Server::start(store);
    let mut client = Client::new(AccountKind::Gmail);
    client.sync(&server);

    server.update(|store| store.expunge(ALL_MAIL, 1));

    assert_eq!(client.sync(&server).removed, 1);
    assert_eq!(client.subjects(), subjects_of([2]));
    client.assert_consistent();
}
