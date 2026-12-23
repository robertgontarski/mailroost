//! Two accounts of one database that are synchronized at the same time.

use std::sync::mpsc;
use std::thread;
use std::time::Duration;

use mailroost_core::db::accounts::AccountKind;
use mailroost_core::sync::{Progress, SyncOptions};

use crate::rig::{Client, PASSWORD, Server, inbox_of, subjects_of};

const MESSAGES: u32 = 1000;
const PATIENCE: Duration = Duration::from_secs(30);

#[test]
fn two_accounts_written_at_the_same_time_lose_nothing_and_neither_finds_the_database_locked() {
    let servers = [
        Server::start(inbox_of(MESSAGES)),
        Server::start(inbox_of(MESSAGES)),
    ];
    let first = Client::new(AccountKind::Imap);
    let second = first.another_account();
    let (to_second, from_first) = mpsc::channel();
    let (to_first, from_second) = mpsc::channel();
    let meetings = [(to_second, from_second), (to_first, from_first)];

    let done = thread::scope(|scope| {
        let runs: Vec<_> = [first, second]
            .into_iter()
            .zip(&servers)
            .zip(meetings)
            .map(|((mut client, server), meeting)| {
                scope.spawn(move || {
                    let mut meeting = Some(meeting);
                    let done = client.try_sync_through(
                        server,
                        PASSWORD,
                        SyncOptions::default(),
                        |source| source,
                        // why: once both have listed, their batches are written side by side
                        move |progress| {
                            if matches!(progress, Progress::Queued { .. })
                                && let Some((ready, other)) = meeting.take()
                            {
                                // why: a run that failed drops its ends, so neither waits for ever
                                let _ = ready.send(());
                                let _ = other.recv_timeout(PATIENCE);
                            }
                        },
                    );
                    (client, done)
                })
            })
            .collect();
        runs.into_iter()
            .map(|run| run.join().expect("a run"))
            .collect::<Vec<_>>()
    });

    for (client, done) in done {
        let summary = done.expect("no write found the database locked");
        assert_eq!(summary.downloaded, u64::from(MESSAGES));
        assert_eq!(client.subjects(), subjects_of(1..=MESSAGES));
        client.assert_consistent();
    }
}
