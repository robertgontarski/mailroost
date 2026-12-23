//! A server that leaves a message out of an `OK` answer never makes it disappear silently.

use std::collections::BTreeSet;

use mailroost_core::db::accounts::{AccountKind, SyncLimit};
use mailroost_core::imap::{
    Capabilities, ExaminedMailbox, FetchRequest, Fetched, ImapError, ImapSource, ListedMailbox,
    MailSource, MailboxName, SearchCriteria, Uid,
};
use mailroost_core::secret_store::Secret;
use mailroost_core::sync::{Held, HoldReason, SyncError, SyncOptions, SyncSummary};
use mailroost_testkit::{Action, Fault, Folder};

use crate::rig::{
    ALL_MAIL, Client, Entry, PASSWORD, Server, cut_off, fill, gmail_store, inbox_of, limited,
    newest, numbered, since, subjects_of, without_rows,
};

/// Only the request that asks for the dates while planning.
const DATES: &str = "(UID INTERNALDATE)";
/// Only the request that looks for stored Gmail mail again.
const RELINK: &str = "INTERNALDATE X-GM-MSGID";

fn omit(containing: &str, uid: u32) -> Fault {
    Fault::new("UID FETCH", Action::Omit)
        .containing(containing)
        .for_uids([uid])
}

enum Asked<'a> {
    Search,
    Fetch(&'a FetchRequest),
}

/// Expunges one message right after the server answered a chosen request.
struct Expunging<'a> {
    inner: ImapSource,
    server: &'a Server,
    folder: &'a str,
    uid: u32,
    after: fn(Asked<'_>) -> bool,
}

impl Expunging<'_> {
    fn answered(&self, asked: Asked<'_>) {
        if (self.after)(asked) {
            self.server.update(|store| {
                let messages = &store.folder(self.folder).messages;
                if messages.iter().any(|message| message.uid == self.uid) {
                    store.expunge(self.folder, self.uid);
                }
            });
        }
    }
}

impl MailSource for Expunging<'_> {
    async fn login(&mut self, user: &str, password: &Secret) -> Result<(), ImapError> {
        self.inner.login(user, password).await
    }

    async fn capabilities(&mut self) -> Result<Capabilities, ImapError> {
        self.inner.capabilities().await
    }

    async fn list(&mut self) -> Result<Vec<ListedMailbox>, ImapError> {
        self.inner.list().await
    }

    async fn examine(&mut self, folder: &MailboxName) -> Result<ExaminedMailbox, ImapError> {
        self.inner.examine(folder).await
    }

    async fn search(&mut self, criteria: &SearchCriteria) -> Result<BTreeSet<Uid>, ImapError> {
        let found = self.inner.search(criteria).await;
        self.answered(Asked::Search);
        found
    }

    async fn fetch(&mut self, request: &FetchRequest) -> Result<Fetched, ImapError> {
        let fetched = self.inner.fetch(request).await;
        self.answered(Asked::Fetch(request));
        fetched
    }

    async fn logout(&mut self) -> Result<(), ImapError> {
        self.inner.logout().await
    }
}

fn sync_expunging(
    client: &mut Client,
    server: &Server,
    (folder, uid): (&str, u32),
    after: fn(Asked<'_>) -> bool,
) -> SyncSummary {
    let wrap = |inner| Expunging {
        inner,
        server,
        folder,
        uid,
        after,
    };
    client
        .try_sync_through(server, PASSWORD, SyncOptions::default(), wrap, |_| {})
        .expect("sync")
}

#[test]
fn a_mail_left_out_of_the_structure_or_the_text_answer_is_stored_as_partial() {
    for request in ["BODYSTRUCTURE", "BODY.PEEK[1]"] {
        let server = Server::start(inbox_of(3));
        let mut client = Client::new(AccountKind::Imap);
        server.inject(omit(request, 2));

        let summary = client.sync(&server);

        assert_eq!(server.pending_faults(), 0, "{request}");
        assert_eq!((summary.downloaded, summary.partial), (3, 1), "{request}");
        assert_eq!((summary.gone, summary.left), (0, 0), "{request}");
        let entry = &client.entries()[1];
        assert!(!entry.complete, "{request}");
        assert_eq!(entry.body.trim_end(), "body of message 2", "{request}");
    }
}

#[test]
fn a_mail_left_out_of_the_metadata_answer_is_reported_gone_and_a_full_run_brings_it() {
    let server = Server::start(inbox_of(3));
    let mut client = Client::new(AccountKind::Imap);
    server.inject(omit("HEADER.FIELDS", 2));

    let summary = client.sync(&server);

    assert_eq!((summary.downloaded, summary.gone, summary.left), (2, 1, 0));
    client.sync_limited(&server, SyncLimit::Full);
    assert_eq!(client.subjects(), subjects_of(1..=3));
    client.assert_consistent();
}

#[test]
fn a_mail_expunged_between_two_requests_of_its_download_is_gone() {
    let after_metadata: fn(Asked<'_>) -> bool =
        |asked| matches!(asked, Asked::Fetch(r) if r.size && r.sections.len() == 1);
    let after_structure: fn(Asked<'_>) -> bool =
        |asked| matches!(asked, Asked::Fetch(r) if r.structure);
    for after in [after_metadata, after_structure] {
        let server = Server::start(inbox_of(3));
        let mut client = Client::new(AccountKind::Imap);

        let summary = sync_expunging(&mut client, &server, ("INBOX", 2), after);

        assert_eq!((summary.downloaded, summary.gone), (2, 1));
        assert_eq!((summary.failed, summary.left), (0, 0));
        assert_eq!(client.subjects(), subjects_of([1, 3]));
        client.assert_consistent();
    }
}

#[test]
fn a_date_left_out_once_is_asked_again_and_counts_for_since_and_limit() {
    for (limit, expected) in [(since("2026-01-01"), 1..=3), (newest(2), 2..=3)] {
        let server = Server::start(inbox_of(3));
        let mut client = Client::new(AccountKind::Imap);
        server.inject(omit(DATES, 3));

        client.sync_limited(&server, limit);

        assert_eq!(server.pending_faults(), 0, "{limit:?}");
        assert_eq!(client.subjects(), subjects_of(expected), "{limit:?}");
    }
}

#[test]
fn a_date_the_server_never_tells_does_not_keep_mail_out_of_a_full_history() {
    let server = Server::start(inbox_of(3));
    let mut client = Client::new(AccountKind::Imap);
    server.inject(omit(DATES, 3).always());

    let summary = client.sync(&server);

    assert_eq!((summary.downloaded, summary.gone), (3, 0));
    assert_eq!(client.subjects(), subjects_of(1..=3));
}

#[test]
fn new_mail_without_a_listed_date_arrives_in_spite_of_a_remembered_limit() {
    for limit in [since("2026-01-01"), newest(1)] {
        let server = Server::start(inbox_of(2));
        let mut client = Client::new(AccountKind::Imap);
        client.sync_limited(&server, limit);
        server.update(|store| fill(store, "INBOX", [3]));
        server.inject(omit(DATES, 3).always());

        client.sync(&server);

        assert!(client.subjects().contains("message-00003"), "{limit:?}");
    }
}

#[test]
fn a_new_uidvalidity_with_a_date_left_out_keeps_every_mail_of_a_full_history() {
    for fault in [omit(DATES, 102), omit(DATES, 102).always()] {
        let server = Server::start(inbox_of(3));
        let mut client = Client::new(AccountKind::Imap);
        client.sync(&server);
        server.update(|store| {
            store.renumber("INBOX", 7777, 101);
            store.add("INBOX", numbered(4));
        });
        server.inject(fault);

        let summary = client.sync(&server);

        assert_eq!((summary.downloaded, summary.gone), (4, 0));
        assert!(summary.held.is_empty(), "{:?}", summary.held);
        assert_eq!(client.subjects(), subjects_of(1..=4));
        assert_eq!(client.message_count(), 4);
        client.assert_consistent();
    }
}

/// Five stored Gmail messages under a limit of one, so that only finding them again by
/// `X-GM-MSGID` keeps the older four, and then a new `UIDVALIDITY`.
fn renumbered_gmail() -> (Server, Client) {
    let mut store = gmail_store();
    fill(&mut store, ALL_MAIL, 1..=5);
    let server = Server::start(store);
    let mut client = Client::new(AccountKind::Gmail);
    client.sync(&server);
    client.sync_limited(&server, newest(1));
    server.update(|store| store.renumber(ALL_MAIL, 7777, 101));
    (server, client)
}

#[test]
fn an_unanswered_gmail_id_holds_removal_even_with_consent_until_the_server_answers() {
    let refused = Fault::new("UID FETCH", Action::No(None))
        .containing(RELINK)
        .for_uids([101]);
    for fault in [omit(RELINK, 101), refused] {
        let (server, mut client) = renumbered_gmail();
        let ids = |client: &Client| -> BTreeSet<i64> {
            client.entries().iter().map(|entry| entry.row).collect()
        };
        let before = ids(&client);
        server.inject(fault.always());

        for summary in [client.sync(&server), client.allow_mass_delete(&server)] {
            assert_eq!(summary.removed, 0);
            assert_eq!(summary.held.len(), 1, "{:?}", summary.held);
            assert_eq!(summary.held[0].reason, HoldReason::IncompleteList);
            assert_eq!(client.message_count(), 5);
        }
        server.clear_faults();
        let summary = client.sync(&server);

        assert!(summary.held.is_empty(), "{:?}", summary.held);
        assert_eq!(ids(&client), before);
        assert!(client.entries().iter().all(|e| e.uidvalidity == 7777));
        client.assert_consistent();
    }
}

#[test]
fn a_gmail_mail_expunged_after_it_was_listed_is_held_once_and_then_removed() {
    let (server, mut client) = renumbered_gmail();

    let summary = sync_expunging(&mut client, &server, (ALL_MAIL, 101), |asked| {
        matches!(asked, Asked::Search)
    });

    assert_eq!(summary.removed, 0);
    assert_eq!(summary.held.len(), 1, "{:?}", summary.held);
    let next = client.try_sync(&server, limited(newest(1))).expect("sync");
    assert_eq!(next.removed, 1);
    assert!(next.held.is_empty(), "{:?}", next.held);
    assert_eq!(client.subjects(), subjects_of(2..=5));
    client.assert_consistent();
}

fn held(folder: &str, messages: u64, reason: HoldReason) -> [Held; 1] {
    [Held {
        folder: folder.to_owned(),
        messages,
        reason,
    }]
}

fn positions(client: &Client) -> Vec<(String, u32, u32)> {
    let entries = client.entries().into_iter();
    entries.map(|e| (e.folder, e.uidvalidity, e.uid)).collect()
}

fn inbox_at(uidvalidity: u32, uids: [u32; 3]) -> Vec<(String, u32, u32)> {
    uids.map(|uid| ("INBOX".to_owned(), uidvalidity, uid))
        .into()
}

fn entries_of(client: &Client, folder: &str, uidvalidity: u32) -> Vec<Entry> {
    let mut entries = client.entries();
    entries.retain(|e| e.folder == folder && e.uidvalidity == uidvalidity);
    entries
}

/// Three stored messages of a plain IMAP inbox, which the server then renumbers to 101 to 103.
fn renumbered_imap() -> (Server, Client) {
    let server = Server::start(inbox_of(3));
    let mut client = Client::new(AccountKind::Imap);
    client.sync(&server);
    server.update(|store| store.renumber("INBOX", 7, 101));
    (server, client)
}

/// Messages 11 to 13, stored from the folder `Old`, which the server then renames to `New`, where
/// their UIDs are 1 to 3 again.
fn renamed(limit: SyncLimit) -> (Server, Client) {
    let mut store = inbox_of(2);
    store.add_folder(Folder::new("Old"));
    fill(&mut store, "Old", 11..=13);
    let server = Server::start(store);
    let mut client = Client::new(AccountKind::Imap);
    client.sync_limited(&server, limit);
    server.update(|store| {
        store.remove_folder("Old");
        store.add_folder(Folder::new("New").uid_validity(50));
        fill(store, "New", 11..=13);
    });
    (server, client)
}

#[test]
fn a_renumbered_mail_left_out_once_holds_the_old_copies_until_the_next_run_brings_it() {
    let (server, mut client) = renumbered_imap();
    let old = client.entries();
    server.inject(omit("HEADER.FIELDS", 102));

    let summary = client.sync(&server);

    assert_eq!(server.pending_faults(), 0);
    assert_eq!(
        (
            summary.downloaded,
            summary.gone,
            summary.left,
            summary.removed
        ),
        (2, 0, 1, 0)
    );
    assert_eq!(summary.held, held("INBOX", 3, HoldReason::DownloadFailed));
    assert_eq!(entries_of(&client, "INBOX", 1), old);
    let next = client.sync(&server);
    assert_eq!((next.downloaded, next.left), (1, 0));
    assert!(next.held.is_empty(), "{:?}", next.held);
    assert_eq!(positions(&client), inbox_at(7, [101, 102, 103]));
    assert_eq!(client.message_count(), 3);
    assert_eq!(client.subjects(), subjects_of(1..=3));
    client.assert_consistent();
}

/// What the server does about the mail once the old copies were removed with consent.
#[derive(Debug, Clone, Copy)]
enum Then {
    SendsIt,
    Expunges,
    GoesOnLeavingItOut,
}

#[test]
fn a_renumbered_mail_left_out_every_time_holds_until_consent_and_is_never_given_up() {
    for then in [Then::SendsIt, Then::Expunges, Then::GoesOnLeavingItOut] {
        let (server, mut client) = renumbered_imap();
        let old = client.entries();
        server.inject(omit("HEADER.FIELDS", 102).always());

        for run in 1..=4 {
            let summary = client.sync(&server);

            assert_eq!(
                (summary.left, summary.gone, summary.removed),
                (1, 0, 0),
                "run {run}"
            );
            assert_eq!((summary.failed, summary.failed_total), (0, 0), "run {run}");
            assert_eq!(summary.held, held("INBOX", 3, HoldReason::DownloadFailed));
            assert_eq!(entries_of(&client, "INBOX", 1), old, "run {run}");
        }
        let allowed = client.allow_mass_delete(&server);
        assert_eq!((allowed.removed, allowed.failed_total), (1, 0));
        assert!(allowed.held.is_empty(), "{:?}", allowed.held);
        assert_eq!(client.subjects(), subjects_of([1, 3]));
        assert_eq!(client.message_count(), 2);
        assert_eq!(client.pending(), 1);

        match then {
            Then::SendsIt => server.clear_faults(),
            Then::Expunges => server.update(|store| store.expunge("INBOX", 102)),
            Then::GoesOnLeavingItOut => {}
        }
        let last = client.sync(&server);

        let expected = match then {
            Then::SendsIt => (1, 0, subjects_of(1..=3)),
            Then::Expunges | Then::GoesOnLeavingItOut => (0, 1, subjects_of([1, 3])),
        };
        assert_eq!(
            (last.downloaded, last.gone, client.subjects()),
            expected,
            "{then:?}"
        );
        assert!(last.held.is_empty(), "{then:?}: {:?}", last.held);
        assert_eq!((client.pending(), last.failed_total), (0, 0), "{then:?}");
        client.assert_consistent();
    }
}

#[test]
fn a_renumbered_mail_expunged_after_it_was_listed_is_held_once_and_then_removed() {
    let (server, mut client) = renumbered_imap();

    let summary = sync_expunging(&mut client, &server, ("INBOX", 102), |asked| {
        matches!(asked, Asked::Search)
    });

    assert_eq!(summary.held, held("INBOX", 3, HoldReason::DownloadFailed));
    assert_eq!((summary.removed, summary.left), (0, 1));
    assert_eq!(client.message_count(), 5);
    let next = client.sync(&server);
    assert_eq!((next.gone, next.removed, next.left), (1, 1, 0));
    assert!(next.held.is_empty(), "{:?}", next.held);
    assert_eq!(client.subjects(), subjects_of([1, 3]));
    assert_eq!(client.message_count(), 2);
    client.assert_consistent();
}

#[test]
fn an_interrupted_rebuild_with_a_mail_left_out_ends_with_the_complete_set() {
    let synced = || {
        let server = Server::start(inbox_of(120));
        let mut client = Client::new(AccountKind::Imap);
        client.sync(&server);
        server.update(|store| store.renumber("INBOX", 7, 1001));
        (server, client)
    };
    let (server, mut client) = synced();
    client.sync(&server);
    let expected = without_rows(client.entries());
    let (server_cut, mut client) = synced();
    let old = client.entries();
    server_cut.inject(omit("HEADER.FIELDS", 1120));
    cut_off(
        &server_cut,
        Fault::new("UID FETCH", Action::Drop)
            .containing("BODY.PEEK[1]")
            .after(1),
    );

    let ended = client.try_sync(&server_cut, SyncOptions::default());

    assert!(matches!(ended, Err(SyncError::Imap(_))), "{ended:?}");
    assert_eq!(entries_of(&client, "INBOX", 1), old);
    server_cut.clear_faults();
    server_cut.inject(omit("HEADER.FIELDS", 1120));
    let resumed = client.sync(&server_cut);
    assert_eq!(server_cut.pending_faults(), 0);
    assert_eq!(resumed.held, held("INBOX", 120, HoldReason::DownloadFailed));
    assert_eq!(entries_of(&client, "INBOX", 1), old);
    let last = client.sync(&server_cut);
    assert!(last.held.is_empty(), "{:?}", last.held);
    assert_eq!(without_rows(client.entries()), expected);
    assert_eq!((client.message_count(), client.pending()), (120, 0));
    client.assert_consistent();
}

#[test]
fn a_renumbered_mail_left_out_of_the_structure_and_the_fallback_answer_still_holds() {
    let (server, mut client) = renumbered_imap();
    let old = client.entries();
    server.inject(omit("BODYSTRUCTURE", 102));
    server.inject(omit("BODY.PEEK[]", 102));

    let summary = client.sync(&server);

    assert_eq!(server.pending_faults(), 0);
    assert_eq!((summary.gone, summary.left, summary.removed), (0, 1, 0));
    assert_eq!(summary.held, held("INBOX", 3, HoldReason::DownloadFailed));
    assert_eq!(entries_of(&client, "INBOX", 1), old);
    client.sync(&server);
    assert_eq!(positions(&client), inbox_at(7, [101, 102, 103]));
    assert_eq!(client.subjects(), subjects_of(1..=3));
    client.assert_consistent();
}

#[test]
fn a_renamed_folder_with_a_mail_that_did_not_arrive_keeps_the_old_copies_until_consent() {
    let refused = Fault::new("UID FETCH", Action::No(None))
        .containing("BODY")
        .for_uids([2]);
    for (fault, left, failed_total) in [(refused, 0, 1), (omit("HEADER.FIELDS", 2), 1, 0)] {
        let (server, mut client) = renamed(SyncLimit::Full);
        let old = entries_of(&client, "Old", 1);
        server.inject(fault.always());

        for run in 1..=2 {
            let summary = client.sync(&server);

            assert_eq!(
                (summary.left, summary.failed_total, summary.removed),
                (left, failed_total, 0),
                "run {run}"
            );
            assert_eq!(summary.held, held("Old", 3, HoldReason::DownloadFailed));
            assert_eq!(entries_of(&client, "Old", 1), old, "run {run}");
        }
        let allowed = client.allow_mass_delete(&server);

        assert_eq!(allowed.removed, 3);
        assert_eq!(allowed.removed_folders, ["Old"]);
        assert!(allowed.held.is_empty(), "{:?}", allowed.held);
        assert_eq!(client.subjects(), subjects_of([1, 2, 11, 13]));
        assert_eq!(client.message_count(), 4);
        client.assert_consistent();
    }
}

#[test]
fn a_renamed_folder_with_a_mail_left_out_once_is_replaced_by_the_next_run() {
    let (server, mut client) = renamed(SyncLimit::Full);
    server.inject(omit("HEADER.FIELDS", 2));

    let summary = client.sync(&server);

    assert_eq!(summary.held, held("Old", 3, HoldReason::DownloadFailed));
    let next = client.sync(&server);
    assert_eq!((next.downloaded, next.removed, next.left), (1, 3, 0));
    assert!(next.held.is_empty(), "{:?}", next.held);
    assert_eq!(client.subjects(), subjects_of([1, 2, 11, 12, 13]));
    assert_eq!(client.message_count(), 5);
    client.assert_consistent();
}

#[test]
fn an_old_failure_with_another_date_does_not_hold_a_deleted_folder() {
    let server = Server::start(inbox_of(2));
    let mut client = Client::new(AccountKind::Imap);
    server.inject(
        Fault::new("UID FETCH", Action::No(None))
            .containing("BODY")
            .for_uids([1])
            .always(),
    );
    assert_eq!(client.sync(&server).failed_total, 1);
    server.clear_faults();
    server.update(|store| {
        store.add_folder(Folder::new("Old"));
        fill(store, "Old", 11..=12);
    });
    client.sync(&server);

    server.update(|store| store.remove_folder("Old"));
    let summary = client.sync(&server);

    assert!(summary.held.is_empty(), "{:?}", summary.held);
    assert_eq!((summary.removed, summary.failed_total), (2, 1));
    assert_eq!(client.subjects(), subjects_of([2]));
    client.assert_consistent();
}

#[test]
fn a_short_list_of_a_renumbered_folder_removes_nothing_and_the_next_run_brings_the_rest() {
    let (server, mut client) = renumbered_imap();
    let old = client.entries();
    server.inject(Fault::new("UID SEARCH", Action::Omit).for_uids([102]));

    let summary = client.allow_mass_delete(&server);

    assert_eq!(server.pending_faults(), 0);
    assert_eq!(summary.removed, 0);
    assert_eq!(summary.held, held("INBOX", 3, HoldReason::IncompleteList));
    assert_eq!(entries_of(&client, "INBOX", 1), old);
    let next = client.sync(&server);
    assert_eq!(next.downloaded, 1);
    assert!(next.held.is_empty(), "{:?}", next.held);
    assert_eq!(positions(&client), inbox_at(7, [101, 102, 103]));
    assert_eq!(client.subjects(), subjects_of(1..=3));
    client.assert_consistent();
}

#[test]
fn a_short_list_of_a_renamed_folder_removes_nothing_and_the_next_run_brings_the_rest() {
    let (server, mut client) = renamed(SyncLimit::Full);
    let old = entries_of(&client, "Old", 1);
    server.inject(
        Fault::new("UID SEARCH", Action::Omit)
            .after(1)
            .for_uids([2]),
    );

    let summary = client.allow_mass_delete(&server);

    assert_eq!(server.pending_faults(), 0);
    assert_eq!((summary.downloaded, summary.removed), (2, 0));
    assert_eq!(summary.held, held("Old", 3, HoldReason::IncompleteList));
    assert_eq!(entries_of(&client, "Old", 1), old);
    let next = client.sync(&server);
    assert_eq!((next.downloaded, next.removed), (1, 3));
    assert_eq!(client.subjects(), subjects_of([1, 2, 11, 12, 13]));
    client.assert_consistent();
}

#[test]
fn a_renumbered_mail_whose_date_is_never_told_is_downloaded_under_since() {
    let server = Server::start(inbox_of(3));
    let mut client = Client::new(AccountKind::Imap);
    client.sync_limited(&server, since("2026-01-01"));
    server.update(|store| store.renumber("INBOX", 7, 101));
    server.inject(omit(DATES, 102).always());

    let summary = client.sync(&server);

    assert_eq!(summary.downloaded, 3);
    assert!(summary.held.is_empty(), "{:?}", summary.held);
    assert_eq!(positions(&client), inbox_at(7, [101, 102, 103]));
    assert_eq!(client.subjects(), subjects_of(1..=3));
    client.assert_consistent();
}

#[test]
fn a_renamed_mail_whose_date_is_never_told_is_downloaded_under_since() {
    let (server, mut client) = renamed(since("2026-01-01"));
    server.inject(omit(DATES, 2).always());

    let summary = client.sync(&server);

    assert_eq!((summary.downloaded, summary.removed), (3, 3));
    assert!(summary.held.is_empty(), "{:?}", summary.held);
    assert_eq!(client.subjects(), subjects_of([1, 2, 11, 12, 13]));
    client.assert_consistent();
}

#[test]
fn a_mail_left_out_before_a_second_new_uidvalidity_is_not_lost() {
    let (server, mut client) = renumbered_imap();
    let old = client.entries();
    server.inject(omit("HEADER.FIELDS", 102));
    client.sync(&server);
    server.update(|store| store.renumber("INBOX", 8, 201));
    server.inject(omit("HEADER.FIELDS", 202));

    let summary = client.sync(&server);

    assert_eq!(server.pending_faults(), 0);
    assert_eq!(summary.removed, 0);
    assert_eq!(summary.held, held("INBOX", 5, HoldReason::DownloadFailed));
    assert_eq!(entries_of(&client, "INBOX", 1), old);
    let next = client.sync(&server);
    assert!(next.held.is_empty(), "{:?}", next.held);
    assert_eq!(positions(&client), inbox_at(8, [201, 202, 203]));
    assert_eq!(client.message_count(), 3);
    assert_eq!(client.subjects(), subjects_of(1..=3));
    client.assert_consistent();
}
