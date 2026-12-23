//! What the daemon synchronizes on its own.

use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex, OnceLock};
use std::time::Duration;

use mailroost_core::secret_store::{
    InMemorySecretStore, Secret, SecretError, SecretKey, SecretStore,
};
use mailroost_daemon::protocol::{AccountState, DaemonState, HoldReason, Response, Role};
use mailroost_daemon::server::Timings;
use mailroost_testkit::{Action, Fault, Folder, Message};

use crate::rig::{Daemon, Proxy, Server, distinct, eventually, quiet, store_with, sync_request};

fn periodic_full_runs() -> Timings {
    Timings {
        full_interval: Duration::from_millis(100),
        full_gap: Duration::ZERO,
        ..quiet()
    }
}

fn arrive(server: &Server, subject: &str) {
    server.update(|store| {
        store.add("INBOX", Message::plain(subject, "weekly"));
    });
}

#[test]
fn new_mail_announced_in_idle_reaches_the_database() {
    let server = Server::start(store_with(&["first"]));
    let daemon = Daemon::started(&[&server], quiet());
    daemon.add(&server);
    daemon.sync();
    eventually("the daemon waits in IDLE", || server.idling() == 1);

    arrive(&server, "second");

    eventually("the new mail is stored", || daemon.holds("second"));
}

#[test]
fn without_idle_the_periodic_check_brings_new_mail() {
    let mut store = store_with(&["first"]);
    store.idle = false;
    let server = Server::start(store);
    let timings = Timings {
        quick_interval: Duration::from_millis(100),
        ..quiet()
    };
    let daemon = Daemon::started(&[&server], timings);
    daemon.add(&server);
    daemon.sync();

    arrive(&server, "second");

    eventually("the new mail is stored", || daemon.holds("second"));
    assert_eq!(server.count("IDLE"), 0);
}

#[test]
fn a_broken_idle_is_taken_up_again_and_no_message_is_stored_twice() {
    let server = Server::start(store_with(&["first"]));
    let daemon = Daemon::started(&[&server], quiet());
    daemon.add(&server);
    server.inject(Fault::new("IDLE", Action::DropAfter(1)));
    daemon.sync();
    eventually("the daemon waits in IDLE", || server.idling() == 1);

    arrive(&server, "lost-with-the-connection");
    eventually("the mail of the broken wait is stored", || {
        daemon.holds("lost-with-the-connection")
    });
    eventually("the daemon waits again", || server.idling() == 1);
    arrive(&server, "after");
    eventually("the new mail is stored", || daemon.holds("after"));

    assert_eq!(server.pending_faults(), 0);
    assert!(server.count("IDLE") >= 2);
    let subjects = daemon.subjects();
    assert_eq!(
        (subjects.len(), distinct(&subjects)),
        (3, 3),
        "{subjects:?}"
    );
}

#[test]
fn a_folder_that_a_quick_pass_cannot_take_brings_a_full_run_forward() {
    let server = Server::start(store_with(&["first"]));
    let timings = Timings {
        full_gap: Duration::ZERO,
        ..quiet()
    };
    let daemon = Daemon::started(&[&server], timings);
    daemon.add(&server);
    daemon.sync();
    eventually("the daemon waits in IDLE", || server.idling() == 1);

    server.update(|store| {
        store.add_folder(Folder::new("Archive"));
        store.add("Archive", Message::plain("in-a-new-folder", "weekly"));
    });
    arrive(&server, "announced");

    eventually("the mail of the new folder is stored", || {
        daemon.holds("in-a-new-folder")
    });
}

#[test]
fn a_new_account_downloads_nothing_before_its_first_sync() {
    let synchronized = Server::start(store_with(&["first"]));
    let new = Server::start(store_with(&["not-yet"]));
    let daemon = Daemon::started(&[&synchronized, &new], periodic_full_runs());
    daemon.add(&synchronized);
    daemon.sync();
    let added = daemon.add(&new).number();
    let runs = synchronized.count("LIST");

    eventually("the other account had several runs", || {
        synchronized.count("LIST") >= runs + 5
    });

    assert_eq!(new.count("LIST") + new.count("EXAMINE"), 0);
    assert_eq!(daemon.subjects(), ["first"]);
    assert!(daemon.account_status(added).state == AccountState::AwaitingFirstSync);
}

#[test]
fn a_mass_disappearance_is_held_back_by_the_runs_in_the_background() {
    let subjects: Vec<String> = (1..=20).map(|n| format!("report-{n:02}")).collect();
    let subjects: Vec<&str> = subjects.iter().map(String::as_str).collect();
    let server = Server::start(store_with(&subjects));
    let daemon = Daemon::started(&[&server], periodic_full_runs());
    let account = daemon.add(&server).number();
    daemon.sync();

    server.update(|store| {
        for uid in 1..=10 {
            store.expunge("INBOX", uid);
        }
    });
    eventually("a run in the background holds the removal back", || {
        !daemon.account_status(account).held.is_empty()
    });
    let runs = server.count("LIST");
    eventually("more runs follow", || server.count("LIST") >= runs + 3);

    let held = daemon.account_status(account).held;
    assert_eq!(
        (held[0].messages, held[0].reason),
        (10, HoldReason::TooMany)
    );
    assert_eq!(daemon.subjects().len(), 20);
    assert!(daemon.log().contains("removal held back"));
}

#[test]
fn a_refused_password_stops_the_account_until_a_sync_by_hand() {
    let refusing = Server::start(store_with(&["first"]));
    let working = Server::start(store_with(&["other"]));
    let daemon = Daemon::started(&[&working, &refusing], periodic_full_runs());
    let account = daemon.add(&refusing).number();
    daemon.add(&working);
    daemon.sync();
    let logins = refusing.count("LOGIN");
    refusing.inject(Fault::new("LOGIN", Action::No(Some("AUTHENTICATIONFAILED"))).always());

    eventually("the password is refused", || {
        daemon.account_status(account).state == AccountState::PasswordRefused
    });
    let refused_at = refusing.count("LOGIN");
    let runs = working.count("LIST");
    eventually("the other account goes on", || {
        working.count("LIST") >= runs + 5
    });

    // why: the watching connection and a pass can each be refused once before both hear of it
    assert!(refused_at - logins <= 2, "{}", refused_at - logins);
    assert_eq!(refusing.count("LOGIN"), refused_at);

    refusing.clear_faults();
    daemon.sync();

    assert!(daemon.account_status(account).state != AccountState::PasswordRefused);
}

#[test]
fn a_passing_refusal_of_the_login_is_tried_again_and_any_other_is_not() {
    let refusing = Server::start(store_with(&["first"]));
    let working = Server::start(store_with(&["other"]));
    let daemon = Daemon::started(&[&working, &refusing], periodic_full_runs());
    let account = daemon.add(&refusing).number();
    daemon.add(&working);
    daemon.sync();
    let logins = refusing.count("LOGIN");
    refusing.inject(Fault::new("LOGIN", Action::No(Some("UNAVAILABLE"))).always());

    eventually("the login is tried again and again", || {
        refusing.count("LOGIN") >= logins + 5
    });
    assert!(daemon.account_status(account).state != AccountState::PasswordRefused);

    for code in [None, Some("CONTACTADMIN"), Some("X-UNKNOWN")] {
        refusing.clear_faults();
        daemon.sync();
        let logins = refusing.count("LOGIN");
        refusing.inject(Fault::new("LOGIN", Action::No(code)).always());

        eventually("the password is refused", || {
            daemon.account_status(account).state == AccountState::PasswordRefused
        });
        let refused_at = refusing.count("LOGIN");
        let runs = working.count("LIST");
        eventually("the other account goes on", || {
            working.count("LIST") >= runs + 5
        });

        assert!(
            refused_at - logins <= 2,
            "{code:?}: {}",
            refused_at - logins
        );
        assert_eq!(refusing.count("LOGIN"), refused_at, "{code:?}");
    }
}

#[test]
fn a_sync_by_hand_during_a_run_in_the_background_waits_and_ends_as_usual() {
    let server = Server::start(store_with(&["first"]));
    let proxy = Proxy::start(&server);
    let daemon = Daemon::started(&[&server], periodic_full_runs());
    let account = daemon.add_on(proxy.port).number();
    daemon.sync();
    proxy.close();
    eventually("a run in the background is held", || {
        daemon.synchronizing(account)
    });

    let mut by_hand = daemon.connect(Role::User);
    by_hand.send(&sync_request());
    let first = by_hand.receive();
    assert!(
        matches!(first, Ok(Response::SyncWaiting)),
        "it did not wait"
    );
    proxy.open();
    let responses = by_hand.until_done();

    let finished = responses
        .iter()
        .filter(|response| matches!(response, Response::SyncFinished(_)))
        .count();
    let failed = responses
        .iter()
        .any(|response| matches!(response, Response::AccountFailed { .. }));
    assert!(finished == 1 && !failed);
}

#[test]
fn new_mail_arrives_while_a_full_run_of_another_account_is_under_way() {
    let watched = Server::start(store_with(&["first"]));
    let subjects: Vec<String> = (1..=300).map(|n| format!("old-{n:03}")).collect();
    let subjects: Vec<&str> = subjects.iter().map(String::as_str).collect();
    let large = Server::start(store_with(&subjects));
    let proxy = Proxy::start(&large);
    let daemon = Daemon::started(&[&watched, &large], quiet());
    daemon.add(&watched);
    daemon.sync();
    eventually("the daemon waits in IDLE", || watched.idling() == 1);
    let account = daemon.add_on(proxy.port).number();
    proxy.close();
    let mut by_hand = daemon.connect(Role::User);
    by_hand.send(&sync_request());
    eventually("the download of the large account is under way", || {
        proxy.step();
        large.count("UID FETCH") >= 2
    });

    arrive(&watched, "during-the-run");

    eventually("the new mail is stored", || {
        proxy.step();
        daemon.holds("during-the-run")
    });
    let stored = daemon.search(Role::User, Some(1000)).results.len();
    assert!(daemon.synchronizing(account), "the full run had ended");
    assert!(stored < 302, "the full run had ended: {stored}");
    proxy.open();
    by_hand.until_done();
    assert_eq!(daemon.search(Role::User, Some(1000)).results.len(), 302);
}

/// A keychain that answers only once the test lets it, as one that shows a dialog.
struct Dialog {
    inner: Arc<InMemorySecretStore>,
    answered: (Mutex<bool>, Condvar),
}

impl Dialog {
    fn answer(&self) {
        *self.answered.0.lock().expect("the lock") = true;
        self.answered.1.notify_all();
    }
}

impl SecretStore for Dialog {
    fn get(&self, key: &SecretKey) -> Result<Secret, SecretError> {
        let answered = self.answered.0.lock().expect("the lock");
        drop(
            self.answered
                .1
                .wait_while(answered, |answered| !*answered)
                .expect("the lock"),
        );
        self.inner.get(key)
    }

    fn set(&self, key: &SecretKey, secret: &Secret) -> Result<(), SecretError> {
        self.inner.set(key, secret)
    }

    fn delete(&self, key: &SecretKey) -> Result<(), SecretError> {
        self.inner.delete(key)
    }
}

#[test]
fn status_says_that_the_daemon_waits_for_the_keychain() {
    let mut daemon = Daemon::new(&[]);
    let dialog = Arc::new(Dialog {
        inner: Arc::clone(&daemon.secrets),
        answered: (Mutex::new(false), Condvar::new()),
    });
    daemon.start_with(Arc::clone(&dialog) as Arc<dyn SecretStore>, quiet());

    let waiting = daemon.status(Role::User).state;
    dialog.answer();

    assert!(waiting == DaemonState::WaitingForKeychain);
    eventually("the database opens", || {
        daemon.status(Role::User).state == DaemonState::Ready
    });
}

/// A keychain that, while the dialog is open, keeps the request for one password waiting: that of
/// the first account that was added.
#[derive(Default)]
struct OneDialog {
    inner: Arc<InMemorySecretStore>,
    held: OnceLock<SecretKey>,
    open: (Mutex<bool>, Condvar),
    asked: AtomicUsize,
    showing: AtomicBool,
}

impl OneDialog {
    fn show(&self) {
        self.showing.store(true, Ordering::SeqCst);
        *self.open.0.lock().expect("the lock") = true;
    }

    fn answer(&self) {
        *self.open.0.lock().expect("the lock") = false;
        self.open.1.notify_all();
    }

    fn asked(&self) -> usize {
        self.asked.load(Ordering::SeqCst)
    }
}

impl SecretStore for OneDialog {
    fn get(&self, key: &SecretKey) -> Result<Secret, SecretError> {
        if self.showing.load(Ordering::SeqCst) && self.held.get() == Some(key) {
            self.asked.fetch_add(1, Ordering::SeqCst);
            let open = self.open.0.lock().expect("the lock");
            drop(
                self.open
                    .1
                    .wait_while(open, |open| *open)
                    .expect("the lock"),
            );
        }
        self.inner.get(key)
    }

    fn set(&self, key: &SecretKey, secret: &Secret) -> Result<(), SecretError> {
        if matches!(key, SecretKey::ImapPassword(_)) {
            self.held.get_or_init(|| key.clone());
        }
        self.inner.set(key, secret)
    }

    fn delete(&self, key: &SecretKey) -> Result<(), SecretError> {
        self.inner.delete(key)
    }
}

/// Answers the dialog also when a test fails, as the daemon cannot stop before.
struct Answered(Arc<OneDialog>);

impl Drop for Answered {
    fn drop(&mut self) {
        self.0.answer();
    }
}

#[test]
fn a_dialog_about_one_password_holds_up_no_other_account() {
    let held = Server::start(store_with(&["held"]));
    let free = Server::start(store_with(&["free"]));
    let mut daemon = Daemon::new(&[&held, &free]);
    let dialog = Arc::new(OneDialog {
        inner: Arc::clone(&daemon.secrets),
        ..OneDialog::default()
    });
    daemon.start_with(Arc::clone(&dialog) as Arc<dyn SecretStore>, quiet());
    daemon.add(&held);
    daemon.add(&free);
    daemon.sync();
    daemon.stop();
    dialog.show();
    let timings = Timings {
        quick_interval: Duration::from_millis(100),
        ..periodic_full_runs()
    };
    daemon.start_with(Arc::clone(&dialog) as Arc<dyn SecretStore>, timings);
    // why: dropped before the daemon
    let answered = Answered(Arc::clone(&dialog));

    eventually("the status shows the wait", || {
        daemon.status(Role::User).state == DaemonState::WaitingForKeychain
    });
    arrive(&free, "during-the-wait");
    eventually("the other account gets new mail", || {
        daemon.holds("during-the-wait")
    });

    let mut by_hand = daemon.connect(Role::User);
    by_hand.send(&sync_request());
    while !matches!(
        by_hand.receive().expect("an answer"),
        Response::SyncStarted(_)
    ) {}
    arrive(&free, "during-the-sync-by-hand");
    eventually("the other account gets new mail all the same", || {
        daemon.holds("during-the-sync-by-hand")
    });
    assert_eq!(dialog.asked(), 1);

    drop(answered);
    let responses = by_hand.until_done();

    let finished = responses
        .iter()
        .filter(|response| matches!(response, Response::SyncFinished(_)))
        .count();
    let failed = responses
        .iter()
        .any(|response| matches!(response, Response::AccountFailed { .. }));
    assert!(finished == 2 && !failed, "{finished} {failed}");
    assert_eq!(dialog.asked(), 1);
}
