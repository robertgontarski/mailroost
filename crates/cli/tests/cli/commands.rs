//! The commands of `mailroost` from the account to reading, and their exit codes.

use std::fs;
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};

use mailroost_cli::Exit;
use mailroost_core::db::accounts::AccountKind;
use mailroost_core::secret_store::{SecretKey, SecretStore as _};
use mailroost_testkit::{Action, FakeServer, Fault, Folder, Message};

use crate::rig::{
    ALL_MAIL, Mailroost, PASSWORD, USER, gmail_store, inbox_of, results, run_in, store,
};

/// "Zażółć żółw w Łodzi" in ISO-8859-2.
const OLD_POLISH: &[u8] = b"Za\xbf\xf3\xb3\xe6 \xbf\xf3\xb3w w \xa3odzi";

fn old_polish_mail() -> Message {
    let mut content = b"From: Anna <anna@example.test>\n\
        To: user@example.test\n\
        Subject: =?iso-8859-2?Q?=AF=F3=B3w?=\n\
        MIME-Version: 1.0\n\
        Content-Type: text/plain; charset=iso-8859-2\n\
        Content-Transfer-Encoding: 8bit\n\
        \n"
    .to_vec();
    content.extend_from_slice(OLD_POLISH);
    Message::new(content).labels(["\\Inbox", "Work", "Family"])
}

/// What can be searched and read, in every form of the output.
fn everything_shown(mailroost: &Mailroost, id: &str) -> Vec<String> {
    let commands: [&[&str]; 6] = [
        &["search", "zolw"],
        &["search", "żółw", "--json"],
        &["search", "--from", "anna@example.test"],
        &["search", "lodzi", "--max", "1", "--json"],
        &["read", id],
        &["read", id, "--json"],
    ];
    commands
        .iter()
        .map(|args| mailroost.command(args).ok().out)
        .collect()
}

#[test]
fn after_a_sync_search_and_read_give_the_same_results_without_the_server_and_nothing_is_marked_read()
 {
    let mut store = gmail_store();
    store.add(ALL_MAIL, old_polish_mail());
    store.add(ALL_MAIL, Message::plain("other", "unrelated"));
    let mut server = FakeServer::start(store);
    let mut mailroost = Mailroost::new();
    mailroost.add(&server);
    assert_eq!(mailroost.accounts()[0].kind, AccountKind::Gmail);

    let first = mailroost.command(&["sync"]).ok();
    let second = mailroost.command(&["sync"]).ok();

    assert!(first.out.contains("2 downloaded"), "{}", first.out);
    assert!(second.out.contains("0 downloaded"), "{}", second.out);
    assert_eq!(mailroost.subjects(&["zolw"]), ["Żółw"]);
    assert_eq!(mailroost.subjects(&["żółw"]), ["Żółw"]);
    let id = mailroost.id_of("zolw");
    let online = everything_shown(&mailroost, &id);
    assert!(online[4].contains("Zażółć żółw w Łodzi"), "{}", online[4]);

    server.update(|store| {
        for message in &store.folder(ALL_MAIL).messages {
            assert!(message.flags.is_empty(), "{:?}", message.flags);
        }
    });
    let changing: Vec<_> = server
        .commands()
        .into_iter()
        .map(|received| received.line)
        .filter(|line| {
            let verbs = [
                "SELECT",
                "STORE",
                "UID STORE",
                "EXPUNGE",
                "APPEND",
                "UID COPY",
                "UID MOVE",
            ];
            verbs.iter().any(|verb| line.starts_with(verb))
                || (line.starts_with("UID FETCH") && line.contains("BODY["))
        })
        .collect();
    assert!(changing.is_empty(), "{changing:?}");

    server.stop();

    assert_eq!(everything_shown(&mailroost, &id), online);
    assert_eq!(mailroost.command(&["sync"]).exit, Exit::Server);
    assert_eq!(mailroost.command(&["folders"]).exit, Exit::Server);
    assert_eq!(everything_shown(&mailroost, &id), online);
}

#[test]
fn a_refused_or_unverified_login_stores_neither_an_account_nor_a_password() {
    let server = FakeServer::start(inbox_of(0));
    let mut mailroost = Mailroost::new();

    let untrusted = mailroost.add_with(&server, USER, PASSWORD);
    mailroost.roots.push(server.ca_der());
    let refused = mailroost.add_with(&server, USER, "wrong-password");

    assert_eq!(untrusted.exit, Exit::Server, "{}", untrusted.err);
    assert_eq!(refused.exit, Exit::Authentication, "{}", refused.err);
    assert!(mailroost.accounts().is_empty());
    assert_eq!(mailroost.command(&["sync"]).exit, Exit::NotFound);

    // why: the one key stored is that of the database, so no password was left behind
    assert_eq!(mailroost.secrets.stored(), [SecretKey::DatabaseKeyV1]);
}

#[test]
fn a_password_is_not_accepted_as_an_argument_and_not_repeated() {
    let server = FakeServer::start(inbox_of(0));
    let mailroost = Mailroost::new();
    let inline = format!("--password={PASSWORD}");
    let attempts: [&[&str]; 4] = [
        &["account", "add", "--password", PASSWORD],
        &["account", "add", &inline],
        &[
            "account",
            "add",
            "--host",
            "localhost",
            "--login",
            USER,
            PASSWORD,
        ],
        &["account", PASSWORD],
    ];

    for args in attempts {
        let run = mailroost.run(args, "");

        assert_eq!(run.exit, Exit::Usage, "{args:?}");
        assert!(!run.err.contains(PASSWORD), "{}", run.err);
        assert!(!run.out.contains(PASSWORD), "{}", run.out);
    }
    assert!(server.commands().is_empty());
}

#[test]
fn wrong_usage_is_refused_before_anything_is_contacted() {
    let server = FakeServer::start(inbox_of(1));
    let mut mailroost = Mailroost::new();
    mailroost.add(&server);
    server.clear_commands();
    let wrong: [&[&str]; 9] = [
        &["sync", "--limit", "1", "--since", "2026-01-01"],
        &["sync", "--limit", "1", "--full"],
        &["sync", "--since", "2026-01-01", "--full"],
        &["sync", "--limit", "0"],
        &["sync", "--since", "01.01.2026"],
        &["search", "word", "--max", "0"],
        &["search", "---"],
        &["search"],
        &["read", "0"],
    ];

    for args in wrong {
        let run = mailroost.command(args);

        assert_eq!(run.exit, Exit::Usage, "{args:?}: {}", run.err);
        assert!(run.out.is_empty(), "{args:?}: {}", run.out);
    }
    assert!(server.commands().is_empty());
    let help = mailroost.command(&["--help"]).ok();
    assert!(help.out.contains("Exit codes:"), "{}", help.out);
}

#[test]
fn what_is_missing_and_what_cannot_be_opened_have_their_own_exit_codes() {
    let server = FakeServer::start(inbox_of(1));
    let mut mailroost = Mailroost::new();
    assert_eq!(
        mailroost.command(&["search", "weekly"]).exit,
        Exit::NotFound
    );
    mailroost.add(&server);

    assert_eq!(mailroost.command(&["read", "999"]).exit, Exit::NotFound);
    assert_eq!(
        mailroost.add_with(&server, USER, PASSWORD).exit,
        Exit::Failure
    );

    let password = SecretKey::ImapPassword(mailroost.accounts()[0].uuid.clone());
    mailroost
        .secrets
        .delete(&password)
        .expect("the password was stored");
    assert_eq!(mailroost.command(&["sync"]).exit, Exit::Database);

    // why: a daemon that runs has the database open already; without the key is how one starts
    mailroost.stop_daemon();
    let database = mailroost.directory.path().to_owned();
    let files = || {
        let mut files: Vec<_> = fs::read_dir(&database)
            .expect("the data directory")
            .map(|entry| entry.expect("an entry"))
            // why: the socket, the lock and the log of the daemon are not the database
            .filter(|entry| !entry.file_name().to_string_lossy().starts_with("daemon."))
            .map(|entry| entry.path())
            .map(|path| (fs::read(&path).expect("a file"), path))
            .collect();
        files.sort();
        files
    };
    let before = files();
    mailroost.secrets = Arc::default();
    let without_key = mailroost.command(&["search", "weekly"]);

    mailroost.stop_daemon();

    assert_eq!(without_key.exit, Exit::Database, "{}", without_key.err);
    assert!(without_key.err.contains("key"), "{}", without_key.err);
    assert_eq!(files(), before);
    assert!(mailroost.secrets.get(&SecretKey::DatabaseKeyV1).is_err());
}

#[test]
fn limit_and_since_narrow_the_download_and_full_brings_the_rest() {
    for (narrow, expected) in [
        (["--limit", "2"], ["report-3", "report-2"].as_slice()),
        (["--since", "2026-01-03"], ["report-3"].as_slice()),
    ] {
        let server = FakeServer::start(inbox_of(3));
        let mut mailroost = Mailroost::new();
        mailroost.add(&server);

        mailroost.command(&["sync", narrow[0], narrow[1]]).ok();
        mailroost.settle(&server);

        assert_eq!(mailroost.subjects(&["weekly"]), expected, "{narrow:?}");
        mailroost.command(&["sync", "--full"]).ok();
        assert_eq!(
            mailroost.subjects(&["weekly"]),
            ["report-3", "report-2", "report-1"]
        );
        let cut = mailroost.command(&["search", "weekly", "--max", "2", "--json"]);
        assert_eq!(cut.ok().json()["truncated"], true);
    }
}

#[test]
fn an_incomplete_sync_says_so_and_the_next_one_finishes_it() {
    let server = FakeServer::start(inbox_of(3));
    let mut mailroost = Mailroost::new();
    mailroost.add(&server);
    server.inject(
        Fault::new("UID FETCH", Action::Drop)
            .containing("BODY")
            .for_uids([1])
            .always(),
    );

    let cut = mailroost.command(&["sync"]);
    mailroost.settle(&server);
    server.clear_faults();
    let finished = mailroost.command(&["sync"]).ok();

    assert_eq!(cut.exit, Exit::Partial, "{}{}", cut.out, cut.err);
    assert!(cut.out.contains("still waiting"), "{}", cut.out);
    assert!(finished.out.contains("1 downloaded"), "{}", finished.out);
    assert_eq!(mailroost.subjects(&["weekly"]).len(), 3);
}

#[test]
fn a_held_back_removal_is_explained_and_happens_only_with_consent() {
    let server = FakeServer::start(inbox_of(20));
    let mut mailroost = Mailroost::new();
    mailroost.add(&server);
    mailroost.command(&["sync"]).ok();
    mailroost.settle(&server);
    server.update(|store| {
        for uid in 1..=10 {
            store.expunge("INBOX", uid);
        }
    });

    let held = mailroost.command(&["sync"]);

    assert_eq!(held.exit, Exit::Held, "{}{}", held.out, held.err);
    for expected in [
        "KEPT",
        "INBOX (messages kept: 10), because this is too many",
        "\n  To delete the local copies for good, run `mailroost sync --allow-mass-delete`. It \
         applies to every folder of every account. Nothing changes on the server.\n",
    ] {
        assert!(held.out.contains(expected), "{expected}: {}", held.out);
    }
    assert_eq!(mailroost.subjects(&["weekly"]).len(), 20);

    let allowed = mailroost.command(&["sync", "--allow-mass-delete"]).ok();

    assert!(allowed.out.contains("10 removed"), "{}", allowed.out);
    let left = mailroost
        .command(&["search", "weekly", "--json"])
        .ok()
        .json();
    assert_eq!(results(&left).len(), 10);
}

#[test]
fn a_mail_left_out_of_a_renumbered_folder_is_reported_and_consent_is_offered() {
    let server = FakeServer::start(inbox_of(3));
    let mut mailroost = Mailroost::new();
    mailroost.add(&server);
    mailroost.command(&["sync"]).ok();
    mailroost.settle(&server);
    server.update(|store| store.renumber("INBOX", 7, 101));
    server.inject(
        Fault::new("UID FETCH", Action::Omit)
            .containing("HEADER.FIELDS")
            .for_uids([102])
            .always(),
    );

    let held = mailroost.command(&["sync"]);

    assert_eq!(held.exit, Exit::Partial, "{}{}", held.out, held.err);
    for expected in [
        "0 removed",
        "still waiting, run sync again: 1",
        "INBOX (messages kept: 3), because some messages that should replace them could not be \
         downloaded.",
        "mailroost sync --allow-mass-delete",
    ] {
        assert!(held.out.contains(expected), "{expected}: {}", held.out);
    }
    let allowed = mailroost.command(&["sync", "--allow-mass-delete"]);
    assert_eq!(
        allowed.exit,
        Exit::Partial,
        "{}{}",
        allowed.out,
        allowed.err
    );
    assert!(allowed.out.contains("1 removed"), "{}", allowed.out);
    assert!(!allowed.out.contains("KEPT"), "{}", allowed.out);
    server.clear_faults();
    let last = mailroost.command(&["sync"]).ok();
    assert!(last.out.contains("1 downloaded"), "{}", last.out);
}

#[test]
fn allow_mass_delete_is_not_suggested_when_it_cannot_help() {
    let server = FakeServer::start(inbox_of(10));
    let mut mailroost = Mailroost::new();
    mailroost.add(&server);
    mailroost.command(&["sync"]).ok();
    mailroost.settle(&server);
    server.inject(Fault::new("UID SEARCH", Action::Omit).for_uids([2]));

    let held = mailroost.command(&["sync"]);

    assert_eq!(held.exit, Exit::Held, "{}{}", held.out, held.err);
    assert!(held.out.contains("shorter than it said"), "{}", held.out);
    assert!(!held.out.contains("--allow-mass-delete"), "{}", held.out);
}

#[test]
fn one_unreachable_account_does_not_stop_the_others() {
    let mut gone = FakeServer::start(inbox_of(1));
    let mut other = store();
    other.add_folder(Folder::new("INBOX"));
    other.add("INBOX", Message::plain("from the second", "weekly"));
    let reachable = FakeServer::start(other);
    let mut mailroost = Mailroost::new();
    mailroost.add(&gone);
    mailroost.add(&reachable);
    gone.stop();

    let run = mailroost.command(&["sync"]);

    assert_eq!(run.exit, Exit::Server, "{}{}", run.out, run.err);
    assert_eq!(mailroost.subjects(&["weekly"]), ["from the second"]);
}

#[test]
fn folders_tells_which_folders_are_synchronized() {
    let mut store = inbox_of(0);
    store.add_folder(Folder::new("Bin").attribute("\\Trash"));
    let server = FakeServer::start(store);
    let mut mailroost = Mailroost::new();
    mailroost.add(&server);

    let run = mailroost.command(&["folders"]).ok();

    assert!(
        run.out.contains("INBOX [inbox] - synchronized"),
        "{}",
        run.out
    );
    assert!(
        run.out.contains("Bin [trash] - skipped: trash"),
        "{}",
        run.out
    );
}

#[test]
fn without_the_daemon_every_command_says_how_to_start_it_and_exits_with_9() {
    let mailroost = Mailroost::new();
    let add = ["account", "add", "--host", "localhost", "--login", USER];
    let mut commands: Vec<&[&str]> = vec![
        &add,
        &["account", "list"],
        &["account", "agent-access", "1", "on"],
        &["folders"],
        &["sync"],
        &["search", "weekly"],
        &["read", "1"],
    ];
    if cfg!(target_os = "macos") {
        commands.push(&["daemon", "status"]);
    }

    for args in commands {
        let run = mailroost.without_daemon(args, &format!("{PASSWORD}\n"));

        assert_eq!(run.exit, Exit::DaemonDown, "{args:?}: {}", run.err);
        assert!(run.err.contains("mailroost daemon install"), "{}", run.err);
        assert!(run.out.is_empty(), "{args:?}: {}", run.out);
    }
}

#[test]
fn search_and_read_answer_while_a_sync_is_under_way() {
    let mut server = FakeServer::start(inbox_of(1));
    let mut mailroost = Mailroost::new();
    mailroost.add(&server);
    mailroost.command(&["sync"]).ok();
    mailroost.settle(&server);
    server.update(|store| {
        store.add("INBOX", Message::plain("report-2", "weekly"));
    });
    server.inject(Fault::new("UID FETCH", Action::Silence).containing("BODY"));
    let data_dir = mailroost.directory.path().to_owned();
    let syncing = thread::spawn(move || run_in(&data_dir, &["sync"], ""));
    let started = Instant::now();
    while server.pending_faults() > 0 {
        assert!(started.elapsed() < Duration::from_secs(30), "no download");
        thread::sleep(Duration::from_millis(10));
    }

    let id = mailroost.id_of("report");
    let read = mailroost.command(&["read", &id]).ok();
    let still_syncing = !syncing.is_finished();
    server.stop();
    let ended = syncing.join().expect("the sync");

    assert!(still_syncing);
    assert!(read.out.contains("report-1"), "{}", read.out);
    assert_eq!(ended.exit, Exit::Server, "{}{}", ended.out, ended.err);
}

#[test]
fn accounts_are_listed_with_their_number_and_agent_access_is_switched_by_number() {
    let server = FakeServer::start(inbox_of(0));
    let mut mailroost = Mailroost::new();
    mailroost.add(&server);
    let id = mailroost.accounts()[0].row_id.0.to_string();
    let access = || {
        let listed = mailroost
            .command(&["account", "list", "--json"])
            .ok()
            .json();
        assert_eq!(listed["schema"], 1);
        listed["accounts"][0]["agent_access"].clone()
    };
    assert_eq!(access(), false);

    mailroost
        .command(&["account", "agent-access", &id, "on"])
        .ok();
    assert_eq!(access(), true);
    let listed = mailroost.command(&["account", "list"]).ok();
    mailroost
        .command(&["account", "agent-access", &id, "off"])
        .ok();
    let unknown = mailroost.command(&["account", "agent-access", "99", "on"]);

    assert!(
        listed
            .out
            .starts_with(&format!("{id}  {USER} on localhost:"))
            && listed.out.contains("agent access: on"),
        "{}",
        listed.out
    );
    assert_eq!(access(), false);
    assert_eq!(unknown.exit, Exit::NotFound, "{}", unknown.err);
}

/// A server whose inbox and one more folder hold this many messages.
fn two_folders(second: &str, inbox: u32, other: u32) -> FakeServer {
    let mut store = inbox_of(inbox);
    store.add_folder(Folder::new(second));
    for n in 1..=other {
        store.add(second, Message::plain(&format!("{second}-{n}"), "weekly"));
    }
    FakeServer::start(store)
}

#[test]
fn with_one_account_sync_prints_exactly_what_it_did_before_accounts_ran_side_by_side() {
    let server = two_folders("Alpha", 2, 1);
    let mut mailroost = Mailroost::new();
    mailroost.add(&server);

    let run = mailroost.command(&["sync"]).ok();

    assert_eq!(run.err, ONE_ACCOUNT_PROGRESS);
    assert_eq!(run.out, ONE_ACCOUNT_SUMMARY);
}

const ONE_ACCOUNT_PROGRESS: &str = "Synchronizing user@example.test on localhost\n  \
    reading folder INBOX\n  reading folder Alpha\n  messages to download: 3\n  \
    downloaded 1 of 3\n  downloaded 3 of 3\n";
const ONE_ACCOUNT_SUMMARY: &str =
    "user@example.test on localhost: 3 downloaded, 0 updated, 0 removed\n";

#[test]
fn with_two_accounts_every_line_of_progress_and_every_summary_names_its_own_account() {
    let first = two_folders("Alpha", 2, 1);
    let second = two_folders("Beta", 3, 2);
    let mut mailroost = Mailroost::new();
    mailroost.add(&first);
    mailroost.add(&second);

    let run = mailroost.command(&["sync"]).ok();

    let name = |server: &FakeServer| format!("{USER} on {}", server.host());
    let mut progress: [Vec<&str>; 2] = Default::default();
    let mut started = Vec::new();
    for line in run.err.lines() {
        if let Some(line) = line.strip_prefix("  [1] ") {
            progress[0].push(line);
        } else if let Some(line) = line.strip_prefix("  [2] ") {
            progress[1].push(line);
        } else {
            started.push(line.to_owned());
        }
    }
    started.sort();
    assert_eq!(
        started,
        [
            format!("Synchronizing {} [1]", name(&first)),
            format!("Synchronizing {} [2]", name(&second)),
        ],
        "{}",
        run.err
    );
    for (lines, own, other, total) in [
        (&progress[0], "Alpha", "Beta", 3),
        (&progress[1], "Beta", "Alpha", 5),
    ] {
        assert!(
            lines.contains(&format!("reading folder {own}").as_str()),
            "{}",
            run.err
        );
        assert!(
            !lines.iter().any(|line| line.contains(other)),
            "{}",
            run.err
        );
        assert!(
            lines
                .iter()
                .any(|line| *line == format!("messages to download: {total}")),
            "{}",
            run.err
        );
    }
    let downloaded: Vec<&str> = run
        .out
        .lines()
        .filter(|line| line.contains(" downloaded"))
        .collect();
    assert_eq!(downloaded.len(), 2, "{}", run.out);
    assert!(
        [3, 5].iter().all(|count| downloaded
            .iter()
            .any(|line| line.contains(&format!("{count} downloaded")))),
        "{}",
        run.out
    );
    mailroost.settle(&second);

    let alone = mailroost.command(&["sync", "--account", "2"]).ok();

    assert!(
        alone
            .err
            .starts_with(&format!("Synchronizing {}\n", name(&second))),
        "{}",
        alone.err
    );
    assert!(!alone.err.contains('['), "{}", alone.err);
    assert!(!alone.err.contains("Alpha"), "{}", alone.err);
}

#[test]
fn after_a_sync_of_one_account_the_hint_about_a_held_removal_names_that_account() {
    let server = FakeServer::start(inbox_of(20));
    let mut mailroost = Mailroost::new();
    mailroost.add(&server);
    mailroost.command(&["sync"]).ok();
    mailroost.settle(&server);
    server.update(|store| {
        for uid in 1..=10 {
            store.expunge("INBOX", uid);
        }
    });
    let id = mailroost.accounts()[0].row_id.0.to_string();

    let held = mailroost.command(&["sync", "--account", &id]);

    assert_eq!(held.exit, Exit::Held, "{}{}", held.out, held.err);
    let hint = format!(
        "\n  To delete the local copies for good, run `mailroost sync --account {id} \
         --allow-mass-delete`. It applies to every folder of that account. Nothing changes on the \
         server.\n"
    );
    assert!(held.out.contains(&hint), "{}", held.out);
    let allowed = mailroost
        .command(&["sync", "--account", &id, "--allow-mass-delete"])
        .ok();
    assert!(allowed.out.contains("10 removed"), "{}", allowed.out);
}

/// Two synchronized accounts, numbered 1 and 2, with a folder of their own each.
fn two_synchronized_accounts() -> (Mailroost, [FakeServer; 2]) {
    let servers = [two_folders("Alpha", 0, 1), two_folders("Beta", 0, 1)];
    let mut mailroost = Mailroost::new();
    for server in &servers {
        mailroost.add(server);
    }
    mailroost.command(&["sync"]).ok();
    for server in &servers {
        mailroost.settle(server);
    }
    let numbers: Vec<i64> = mailroost.accounts().iter().map(|a| a.row_id.0).collect();
    assert_eq!(numbers, [1, 2]);
    (mailroost, servers)
}

fn found(mailroost: &Mailroost, args: &[&str]) -> Vec<String> {
    let mut subjects = mailroost.subjects(args);
    subjects.sort();
    subjects
}

#[test]
fn search_with_an_account_finds_only_its_mail_and_a_missing_account_is_not_found() {
    let (mailroost, _servers) = two_synchronized_accounts();

    let first = found(&mailroost, &["weekly", "--account", "1"]);
    let second = found(&mailroost, &["weekly", "--account", "2"]);
    let both = found(&mailroost, &["weekly"]);
    let missing = mailroost.command(&["search", "weekly", "--account", "99"]);

    assert_eq!(first, ["Alpha-1"]);
    assert_eq!(second, ["Beta-1"]);
    assert_eq!(both, ["Alpha-1", "Beta-1"]);
    assert_eq!(missing.exit, Exit::NotFound, "{}", missing.err);
    assert!(missing.out.is_empty(), "{}", missing.out);
}

#[test]
fn folders_with_an_account_lists_only_its_folders_and_a_missing_account_is_not_found() {
    let (mailroost, _servers) = two_synchronized_accounts();

    let second = mailroost.command(&["folders", "--account", "2"]).ok();
    let missing = mailroost.command(&["folders", "--account", "99"]);

    assert!(second.out.contains("Beta"), "{}", second.out);
    assert!(!second.out.contains("Alpha"), "{}", second.out);
    assert_eq!(missing.exit, Exit::NotFound, "{}", missing.err);
    assert!(missing.out.is_empty(), "{}", missing.out);
}

#[test]
fn sync_with_an_account_downloads_only_its_mail_and_a_missing_account_is_not_found() {
    let (mailroost, servers) = two_synchronized_accounts();
    for (server, subject) in servers.iter().zip(["new-in-first", "new-in-second"]) {
        server.update(|store| {
            store.add("INBOX", Message::plain(subject, "weekly"));
        });
    }

    let missing = mailroost.command(&["sync", "--account", "99"]);
    let after_missing = found(&mailroost, &["weekly"]);
    let second = mailroost.command(&["sync", "--account", "2"]).ok();

    assert_eq!(missing.exit, Exit::NotFound, "{}", missing.err);
    assert!(missing.out.is_empty(), "{}", missing.out);
    assert_eq!(after_missing, ["Alpha-1", "Beta-1"]);
    assert!(second.out.contains("1 downloaded"), "{}", second.out);
    assert_eq!(
        found(&mailroost, &["weekly"]),
        ["Alpha-1", "Beta-1", "new-in-second"]
    );
}
