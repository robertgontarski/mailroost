//! Which folders are synchronized, and what a damaged message does to the others.

use mailroost_core::db::accounts::AccountKind;
use mailroost_core::search::{AccountScope, SearchOutcome, SearchRequest, search};
use mailroost_core::sync::{HoldReason, SkipReason};
use mailroost_testkit::{Action, Fault, Folder, Message, Structure};

use crate::rig::{Client, Server, fill, inbox_of, numbered, store, subjects_of};

/// One message, numbered by its place, in each folder.
fn one_in_each(folders: Vec<Folder>) -> Server {
    let mut store = store();
    for (n, folder) in (1..).zip(folders) {
        let name = folder.name.clone();
        let selectable = !folder.attributes.iter().any(|a| a == "\\Noselect");
        store.add_folder(folder);
        if selectable {
            store.add(&name, numbered(n));
        }
    }
    Server::start(store)
}

fn sorted(mut skipped: Vec<(String, SkipReason)>) -> Vec<(String, SkipReason)> {
    skipped.sort_by(|a, b| a.0.cmp(&b.0));
    skipped
}

#[test]
fn junk_and_trash_are_skipped_by_their_names_when_the_server_gives_no_roles() {
    let server = one_in_each(
        [
            "INBOX",
            "Junk",
            "Kosz",
            "Projects/Trash",
            "Spam",
            "Trash",
            "INBOX/Spam",
        ]
        .map(Folder::new)
        .into(),
    );
    let mut client = Client::new(AccountKind::Imap);

    let summary = client.sync(&server);

    assert_eq!(client.subjects(), subjects_of([1, 4]));
    assert_eq!(
        sorted(summary.skipped_folders),
        [
            ("INBOX/Spam".to_owned(), SkipReason::Junk),
            ("Junk".to_owned(), SkipReason::Junk),
            ("Kosz".to_owned(), SkipReason::Trash),
            ("Spam".to_owned(), SkipReason::Junk),
            ("Trash".to_owned(), SkipReason::Trash),
        ]
    );
    let opened = server.take_commands();
    for skipped in ["\"Junk\"", "\"Kosz\"", "\"Spam\"", "\"Trash\""] {
        assert!(
            !opened
                .iter()
                .any(|line| line == &format!("EXAMINE {skipped}")),
            "{skipped} was opened"
        );
    }
}

#[test]
fn junk_and_trash_are_skipped_by_their_roles_whatever_they_are_called() {
    let server = one_in_each(vec![
        Folder::new("INBOX"),
        Folder::new("Unwanted").attribute("\\Junk"),
        Folder::new("Bin").attribute("\\Trash"),
        // why: the roles are taken by other folders, so these names mean nothing
        Folder::new("Spam"),
        Folder::new("Trash"),
    ]);
    let mut client = Client::new(AccountKind::Imap);

    let summary = client.sync(&server);

    assert_eq!(client.subjects(), subjects_of([1, 4, 5]));
    assert_eq!(
        sorted(summary.skipped_folders),
        [
            ("Bin".to_owned(), SkipReason::Trash),
            ("Unwanted".to_owned(), SkipReason::Junk),
        ]
    );
}

#[test]
fn a_folder_that_cannot_be_opened_does_not_stop_the_run() {
    let server = one_in_each(vec![
        Folder::new("Archive").attribute("\\Noselect"),
        Folder::new("INBOX"),
    ]);
    let mut client = Client::new(AccountKind::Imap);

    let summary = client.sync(&server);

    assert_eq!(client.subjects(), subjects_of([2]));
    assert_eq!(
        summary.skipped_folders,
        [("Archive".to_owned(), SkipReason::NotSelectable)]
    );
}

#[test]
fn a_folder_the_server_refuses_to_open_does_not_stop_the_run() {
    let server = one_in_each(vec![Folder::new("Broken"), Folder::new("INBOX")]);
    server.inject(
        Fault::new("EXAMINE", Action::No(None))
            .containing("Broken")
            .always(),
    );
    let mut client = Client::new(AccountKind::Imap);

    let summary = client.sync(&server);

    assert_eq!(summary.unopened_folders, ["Broken"]);
    assert_eq!(client.subjects(), subjects_of([2]));
}

#[test]
fn a_folder_deleted_on_the_server_disappears_locally() {
    let server = one_in_each(vec![Folder::new("INBOX"), Folder::new("Old")]);
    let mut client = Client::new(AccountKind::Imap);
    client.sync(&server);

    server.update(|store| store.remove_folder("Old"));
    let summary = client.sync(&server);

    assert_eq!(summary.removed_folders, ["Old"]);
    assert_eq!(summary.removed, 1);
    assert_eq!(client.folder_names(), ["INBOX".to_owned()].into());
    assert_eq!(client.subjects(), subjects_of([1]));
    client.assert_consistent();
}

#[test]
fn a_deleted_folder_with_more_than_five_messages_waits_for_consent() {
    let mut store = inbox_of(100);
    store.add_folder(Folder::new("Old"));
    fill(&mut store, "Old", 101..=106);
    let server = Server::start(store);
    let mut client = Client::new(AccountKind::Imap);
    client.sync(&server);

    server.update(|store| store.remove_folder("Old"));
    let summary = client.sync(&server);

    assert_eq!(summary.held.len(), 1);
    assert_eq!(summary.held[0].reason, HoldReason::TooMany);
    assert_eq!(client.message_count(), 106);
    assert_eq!(client.allow_mass_delete(&server).removed, 6);
    assert_eq!(client.folder_names(), ["INBOX".to_owned()].into());
}

#[test]
fn consent_does_not_remove_a_vanished_folder_while_mail_is_still_to_be_downloaded() {
    let mut store = inbox_of(3);
    store.add_folder(Folder::new("Old"));
    fill(&mut store, "Old", 101..=106);
    let server = Server::start(store);
    let mut client = Client::new(AccountKind::Imap);
    client.sync(&server);

    server.update(|store| {
        store.remove_folder("Old");
        fill(store, "INBOX", [4]);
    });
    server.inject(
        Fault::new("UID FETCH", Action::Drop)
            .containing("BODY")
            .for_uids([4])
            .always(),
    );
    let summary = client.allow_mass_delete(&server);

    assert_eq!((summary.left, summary.removed), (1, 0));
    assert_eq!(summary.held.len(), 1);
    assert_eq!(summary.held[0].reason, HoldReason::DownloadPending);
    assert_eq!(client.message_count(), 9);

    server.clear_faults();
    assert_eq!(client.allow_mass_delete(&server).removed, 6);
    assert_eq!(client.folder_names(), ["INBOX".to_owned()].into());
    assert_eq!(client.message_count(), 4);
}

#[test]
fn a_message_without_a_server_date_is_downloaded_like_the_rest() {
    let mut store = inbox_of(3);
    store.message_mut("INBOX", 2).internal_date = None;
    let server = Server::start(store);
    let mut client = Client::new(AccountKind::Imap);

    let summary = client.sync(&server);

    assert_eq!((summary.downloaded, summary.failed), (3, 0));
    let entries = client.entries();
    assert_eq!(entries[1].internal_date, None);
    assert!(entries[0].internal_date.is_some() && entries[2].internal_date.is_some());
    assert_eq!(client.subjects(), subjects_of(1..=3));
}

#[test]
fn a_damaged_structure_marks_one_message_and_the_rest_downloads_in_full() {
    for structure in [Structure::DamagedFlat, Structure::DamagedNested] {
        let mut store = inbox_of(7);
        store.message_mut("INBOX", 4).structure = structure.clone();
        let server = Server::start(store);
        let mut client = Client::new(AccountKind::Imap);

        let summary = client.sync(&server);

        assert_eq!(
            (summary.downloaded, summary.partial),
            (7, 1),
            "{structure:?}"
        );
        let entries = client.entries();
        let partial: Vec<u32> = entries
            .iter()
            .filter(|entry| !entry.complete)
            .map(|entry| entry.uid)
            .collect();
        assert_eq!(partial, [4], "{structure:?}");
        // why: the fallback reads the start of the message, so its text is still there
        assert_eq!(entries[3].body.trim_end(), "body of message 4");
        assert_eq!(client.subjects(), subjects_of(1..=7));
        client.assert_consistent();
    }
}

#[test]
fn a_message_the_server_will_not_send_is_given_up_and_the_rest_downloads() {
    let server = Server::start(inbox_of(7));
    server.inject(
        Fault::new("UID FETCH", Action::No(None))
            .containing("BODY")
            .for_uids([4])
            .always(),
    );
    let mut client = Client::new(AccountKind::Imap);

    let summary = client.sync(&server);

    assert_eq!((summary.downloaded, summary.failed_total), (6, 1));
    assert_eq!(client.subjects(), subjects_of([1, 2, 3, 5, 6, 7]));
    assert_eq!(client.pending(), 0);
}

#[test]
fn a_mail_with_only_html_is_found_by_its_visible_words_and_by_nothing_hidden() {
    let mut store = store();
    store.add_folder(Folder::new("INBOX"));
    store.add(
        "INBOX",
        Message::new(
            "Subject: oferta\nMIME-Version: 1.0\n\
             Content-Type: text/html; charset=utf-8\n\
             Content-Transfer-Encoding: 8bit\n\n\
             <html><head><style>.ukryty { color: red }</style></head><body>\n\
             <!-- komentarz --><p class=\"akapit\">Za&#380;&oacute;&#322;&#263; faktur&#281;</p>\n\
             <script>var sekret = 1;</script></body></html>\n",
        ),
    );
    let server = Server::start(store);
    let mut client = Client::new(AccountKind::Imap);

    client.sync(&server);

    assert_eq!(client.entries()[0].body, "Zażółć fakturę");
    let found = |text: &str| {
        let request = SearchRequest {
            text,
            ..SearchRequest::default()
        };
        match search(client.database.connection(), &request, AccountScope::All) {
            Ok(SearchOutcome::Found(results)) => results.hits.len(),
            _ => panic!("no search for {text}"),
        }
    };
    assert_eq!(found("zazolc"), 1);
    for hidden in ["ukryty", "color", "komentarz", "sekret", "akapit", "oacute"] {
        assert_eq!(found(hidden), 0, "{hidden}");
    }
}
