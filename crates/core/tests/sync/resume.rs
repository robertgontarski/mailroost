//! A run that is interrupted and repeated ends with the same messages as one that is not.

use mailroost_core::db::accounts::AccountKind;
use mailroost_core::db::queue;
use mailroost_core::sync::{FailureCode, Progress, SyncError, SyncOptions, SyncSummary};
use mailroost_testkit::{Action, Fault};

use crate::rig::{Client, Entry, PASSWORD, Server, cut_off, inbox_of, subjects_of, without_rows};

/// Three batches of 50.
const MESSAGES: u32 = 120;

/// Only the commands that download text parts.
const TEXT: &str = "BODY.PEEK[1]";

fn uninterrupted() -> Vec<Entry> {
    let server = Server::start(inbox_of(MESSAGES));
    let mut client = Client::new(AccountKind::Imap);
    client.sync(&server);
    let entries = without_rows(client.entries());
    assert_eq!(entries.len(), MESSAGES as usize);
    entries
}

fn assert_nothing_was_marked_read(server: &Server) {
    server.update(|store| {
        for message in &store.folder("INBOX").messages {
            assert!(!message.flags.contains("\\Seen"), "UID {}", message.uid);
        }
    });
}

/// Interrupts the second batch with `action`, then runs again without faults.
fn interrupted_and_repeated(action: Action, stored_at_the_cut: u64) {
    let server = Server::start(inbox_of(MESSAGES));
    let mut client = Client::new(AccountKind::Imap);
    let after = usize::from(action != Action::DropAfterOk);
    cut_off(
        &server,
        Fault::new("UID FETCH", action)
            .containing(TEXT)
            .after(after),
    );

    let ended = client.try_sync(&server, SyncOptions::default());

    assert!(matches!(ended, Err(SyncError::Imap(_))), "{ended:?}");
    assert_eq!(client.message_count(), stored_at_the_cut);
    assert_eq!(client.pending(), u64::from(MESSAGES) - stored_at_the_cut);

    server.clear_faults();
    let summary = client.sync(&server);

    assert_eq!(summary.downloaded, u64::from(MESSAGES) - stored_at_the_cut);
    assert_eq!(without_rows(client.entries()), uninterrupted());
    assert_eq!(client.message_count(), u64::from(MESSAGES));
    assert_eq!(client.pending(), 0);
    client.assert_consistent();
    assert_nothing_was_marked_read(&server);
}

#[test]
fn a_connection_lost_in_the_middle_of_a_body_is_made_up_for_by_the_next_run() {
    interrupted_and_repeated(Action::DropInLiteral, 50);
}

#[test]
fn a_connection_lost_between_two_batches_is_made_up_for_by_the_next_run() {
    interrupted_and_repeated(Action::DropAfterOk, 50);
}

#[test]
fn a_batch_without_its_final_ok_is_not_stored_and_is_fetched_by_the_next_run() {
    interrupted_and_repeated(Action::DropBeforeOk, 50);
}

#[test]
fn one_lost_connection_is_recovered_from_within_the_run() {
    for action in [
        Action::DropInLiteral,
        Action::DropAfterOk,
        Action::DropBeforeOk,
    ] {
        let server = Server::start(inbox_of(MESSAGES));
        let mut client = Client::new(AccountKind::Imap);
        server.inject(
            Fault::new("UID FETCH", action.clone())
                .containing(TEXT)
                .after(1),
        );

        let summary = client.sync(&server);

        assert_eq!(server.pending_faults(), 0, "{action:?} did not happen");
        assert_eq!(summary.downloaded, u64::from(MESSAGES), "{action:?}");
        assert_eq!(
            without_rows(client.entries()),
            uninterrupted(),
            "{action:?}"
        );
    }
}

/// Five messages queued, UID 3 as if the program had died `deaths` times while fetching it, and
/// then one healthy run. Returns the fetches of that run which name UID 3 alone.
fn after_deaths(deaths: u32) -> (Client, SyncSummary, Vec<String>) {
    let server = Server::start(inbox_of(5));
    let mut client = Client::new(AccountKind::Imap);
    cut_off(
        &server,
        Fault::new("UID FETCH", Action::Drop).containing("HEADER.FIELDS"),
    );
    let ended = client.try_sync(&server, SyncOptions::default());
    assert!(matches!(ended, Err(SyncError::Imap(_))), "{ended:?}");
    server.clear_faults();
    server.take_commands();

    let connection = client.database.connection();
    let queued = queue::next(connection, client.account, 10).expect("the queue");
    assert_eq!(queued.len(), 5);
    let third: Vec<_> = queued
        .iter()
        .map(|item| item.position)
        .filter(|position| position.uid.get() == 3)
        .collect();
    for _ in 0..deaths {
        queue::raise_attempts(connection, &third).expect("count an attempt");
    }

    let summary = client.sync(&server);

    let mut alone = server.take_commands();
    alone.retain(|line| line.starts_with("UID FETCH 3 ") && line.contains("BODY"));
    (client, summary, alone)
}

fn incomplete(client: &Client) -> Vec<u32> {
    client
        .entries()
        .iter()
        .filter(|entry| !entry.complete)
        .map(|entry| entry.uid)
        .collect()
}

#[test]
fn after_one_death_the_message_is_fetched_alone_in_the_normal_way() {
    let (client, summary, alone) = after_deaths(1);

    assert!(alone[0].contains("HEADER.FIELDS"), "{alone:?}");
    assert!(!alone.iter().any(|line| line.contains("BODY.PEEK[]")));
    assert_eq!((summary.downloaded, summary.partial), (5, 0));
    assert!(incomplete(&client).is_empty());
    assert_eq!(client.pending(), 0);
}

#[test]
fn after_two_deaths_the_message_is_fetched_the_fallback_way_and_stored_as_partial() {
    let (client, summary, alone) = after_deaths(2);

    assert_eq!(alone.len(), 1, "{alone:?}");
    assert!(alone[0].contains("BODY.PEEK[]"), "{alone:?}");
    assert_eq!((summary.downloaded, summary.partial), (5, 1));
    assert_eq!(incomplete(&client), [3]);
    assert_eq!(client.pending(), 0);
}

#[test]
fn after_three_deaths_the_message_is_given_up_and_the_rest_downloads() {
    let (client, summary, alone) = after_deaths(3);

    assert!(alone.is_empty(), "{alone:?}");
    assert_eq!((summary.downloaded, summary.failed), (4, 1));
    assert_eq!((summary.left, summary.failed_total), (0, 1));
    assert_eq!(client.subjects(), subjects_of([1, 2, 4, 5]));
    let code: u16 = client
        .database
        .connection()
        .query_row(
            "SELECT error_code FROM sync_queue WHERE uid = 3",
            [],
            |row| row.get(0),
        )
        .expect("the given up item");
    assert_eq!(code, FailureCode::Crashed as u16);
}

#[test]
fn a_second_run_in_the_same_data_directory_is_turned_away_until_the_first_ends() {
    let server = Server::start(inbox_of(3));
    let mut first = Client::new(AccountKind::Imap);
    let mut second = first.open_again();
    let mut meanwhile = None;

    let summary = first
        .try_sync_through(
            &server,
            PASSWORD,
            SyncOptions::default(),
            |source| source,
            |progress| {
                if matches!(progress, Progress::Queued { .. }) {
                    // why: a thread of its own, as a runtime cannot be started inside another
                    meanwhile = Some(std::thread::scope(|scope| {
                        scope
                            .spawn(|| second.try_sync(&server, SyncOptions::default()))
                            .join()
                            .expect("the second run")
                    }));
                }
            },
        )
        .expect("the first run");

    assert_eq!(meanwhile, Some(Err(SyncError::AlreadyRunning)));
    assert_eq!(summary.downloaded, 3);
    assert_eq!(second.sync(&server).downloaded, 0);
}
