//! Changes of drafts over the socket: what is refused before the server is asked, and what becomes
//! of one whose client left or that arrives during a full run.

use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread;
use std::time::Duration;

use mailroost_core::secret_store::{Secret, SecretError, SecretKey, SecretStore};
use mailroost_daemon::client::ClientError;
use mailroost_daemon::protocol::{
    AccessLevel, DraftStart, FailureKind, OldDraft, Person, Request, Response, Role,
};
use mailroost_daemon::server::Timings;
use mailroost_testkit::{Action, Fault, Message, Store};

use crate::rig::{
    Daemon, Proxy, Server, USER, drafts_store, eventually, hold_a_run, quiet, sync_request,
};

fn draft_of_a_person() -> Message {
    Message::new(format!(
        "From: {USER}\n\
         To: anna@example.com\n\
         Subject: plan\n\
         Message-ID: <plan@example.test>\n\
         \n\
         weekly first words\n"
    ))
    .flags(["\\Draft"])
}

fn with_draft() -> Store {
    let mut store = drafts_store(&["first"]);
    store.add("Drafts", draft_of_a_person());
    store
}

fn new_draft(recipients: usize, text: String) -> Request {
    let to = (0..recipients)
        .map(|n| Person {
            name: None,
            address: format!("r{n}@example.com"),
        })
        .collect();
    Request::CreateDraft {
        start: DraftStart::New {
            account: USER.to_owned(),
            subject: "plan".to_owned(),
        },
        to: Some(to),
        cc: Vec::new(),
        bcc: Vec::new(),
        text,
    }
}

fn new_text(id: i64) -> Request {
    Request::UpdateDraft {
        id,
        to: None,
        cc: None,
        bcc: None,
        subject: None,
        text: Some("weekly second words".to_owned()),
    }
}

fn number_of(daemon: &Daemon, subject: &str) -> i64 {
    daemon
        .search(Role::User, None)
        .results
        .into_iter()
        .find(|found| found.untrusted_content.subject == subject)
        .expect("the message")
        .id
}

fn assert_replaced(server: &Server) {
    server.update(|store| {
        let drafts = &store.folder("Drafts").messages;
        assert_eq!(drafts.len(), 1);
        assert!(String::from_utf8_lossy(&drafts[0].content).contains("second words"));
        let trash = &store.folder("Trash").messages;
        assert_eq!(trash.len(), 1);
        assert!(String::from_utf8_lossy(&trash[0].content).contains("first words"));
    });
}

#[test]
fn a_text_or_a_list_of_recipients_over_its_limit_is_refused_before_the_server_is_asked() {
    let server = Server::start_for_drafts(drafts_store(&["first"]));
    let daemon = Daemon::started(&[&server], quiet());
    daemon.add(&server);
    daemon.sync();

    let refused = [
        new_draft(1, "a".repeat(1024 * 1024 + 1)),
        new_draft(101, "weekly".to_owned()),
    ]
    .map(|request| match daemon.call(Role::User, &request) {
        Err(ClientError::Failed(failure)) => failure,
        _ => panic!("accepted"),
    });

    for failure in refused {
        assert_eq!(failure.kind, FailureKind::Usage, "{}", failure.message);
        assert!(failure.message.contains("nothing was sent"));
    }
    assert_eq!((server.count("APPEND"), server.count("SELECT")), (0, 0));
    assert!(server.update(|store| store.folder("Drafts").messages.is_empty()));
}

#[test]
fn a_draft_for_an_account_paused_for_its_password_is_refused_without_a_login() {
    let server = Server::start(drafts_store(&["first"]));
    let daemon = Daemon::started(&[&server], quiet());
    daemon.add(&server);
    server.inject(Fault::new("LOGIN", Action::No(Some("AUTHENTICATIONFAILED"))).always());
    let mut run = daemon.connect(Role::User);
    run.send(&sync_request());
    run.until_done();
    let logins = server.count("LOGIN");

    let answer = daemon.call(Role::User, &new_draft(1, "weekly".to_owned()));

    let Err(ClientError::Failed(failure)) = answer else {
        panic!("accepted");
    };
    assert_eq!(failure.kind, FailureKind::Authentication);
    assert!(
        failure.message.contains("paused") && failure.message.contains("nothing was sent"),
        "{}",
        failure.message
    );
    assert_eq!(server.count("LOGIN"), logins);
}

#[test]
fn a_change_whose_client_left_after_the_append_began_is_finished() {
    let server = Server::start_for_drafts(with_draft());
    let proxy = Proxy::start(&server);
    let daemon = Daemon::started(&[&server], quiet());
    daemon.add_on(proxy.port);
    daemon.sync();
    let id = number_of(&daemon, "plan");
    proxy.close();
    let mut session = daemon.connect(Role::User);
    session.send(&new_text(id));
    eventually("the new version is sent", || {
        proxy.step();
        server.count("APPEND") == 1
    });
    assert_eq!(server.count("UID MOVE"), 0);

    drop(session);
    proxy.open();

    eventually("the old version is moved", || {
        server.update(|store| !store.folder("Trash").messages.is_empty())
    });
    eventually("the old version leaves the database", || {
        daemon.log().contains("draft replaced old=moved") && number_of(&daemon, "plan") != id
    });
    assert_replaced(&server);
    assert_eq!(server.count("APPEND"), 1);
    assert_eq!(daemon.subjects(), ["first", "plan"]);
}

#[test]
fn a_change_that_is_under_way_when_the_daemon_stops_is_finished() {
    let server = Server::start_for_drafts(with_draft());
    let proxy = Proxy::start(&server);
    // why: far longer than the change needs, so that only a change that is cut off stays unfinished
    let timings = Timings {
        stop_patience: Duration::from_secs(20),
        ..quiet()
    };
    let mut daemon = Daemon::started(&[&server], timings);
    daemon.add_on(proxy.port);
    daemon.sync();
    let id = number_of(&daemon, "plan");
    proxy.close();
    let mut session = daemon.connect(Role::User);
    session.send(&new_text(id));
    eventually("the new version is sent", || {
        proxy.step();
        server.count("APPEND") == 1
    });
    assert_eq!(server.count("UID MOVE"), 0);

    thread::scope(|scope| {
        scope.spawn(|| {
            // why: the rest of the change is let through only once the daemon is stopping
            thread::sleep(Duration::from_millis(500));
            proxy.open();
        });
        daemon.stop();
    });

    assert_eq!(server.count("UID MOVE"), 1);
    assert_replaced(&server);
}

#[test]
fn a_draft_replaced_during_a_full_run_is_replaced_once_and_the_run_ends_well() {
    let server = Server::start_for_drafts(with_draft());
    let proxy = Proxy::start(&server);
    let daemon = Daemon::started(&[&server], quiet());
    let account = daemon.add_on(proxy.port).number();
    daemon.sync();
    let id = number_of(&daemon, "plan");
    eventually("the daemon waits in IDLE", || server.idling() == 1);
    proxy.close();
    let mut run = daemon.connect(Role::User);
    run.send(&sync_request());
    hold_a_run(&daemon, &server, &proxy, account);
    // why: added once the run is held, so that no quick pass takes what the run is to download
    server.update(|store| {
        for n in 0..1500 {
            store.add("INBOX", Message::plain(&format!("later {n}"), "other"));
        }
    });
    proxy.pass_new();
    let mut session = daemon.connect(Role::User);
    session.send(&new_text(id));
    eventually("the run pauses and the new version is saved", || {
        proxy.step();
        server.count("APPEND") == 1
    });

    let answer = session.receive();
    let ran_meanwhile = daemon.synchronizing(account);
    proxy.open();
    run.until_done();

    assert!(ran_meanwhile, "the change waited for the end of the run");
    let Ok(Response::Draft(saved)) = answer else {
        panic!("the draft was not replaced");
    };
    assert_eq!(saved.old_version, Some(OldDraft::MovedToTrash));
    assert_replaced(&server);
    assert_eq!(daemon.subjects().iter().filter(|s| *s == "plan").count(), 1);
    assert!(Some(number_of(&daemon, "plan")) == saved.id);
}

/// A keychain that fails the first read and then does not answer until the test is over.
#[derive(Default)]
struct Stuck {
    asked: AtomicUsize,
    released: (Mutex<bool>, Condvar),
}

impl SecretStore for Stuck {
    fn get(&self, _: &SecretKey) -> Result<Secret, SecretError> {
        if self.asked.fetch_add(1, Ordering::SeqCst) > 0 {
            let released = self.released.0.lock().expect("the lock");
            drop(
                self.released
                    .1
                    .wait_while(released, |released| !*released)
                    .expect("the lock"),
            );
        }
        Err(SecretError::Backend { status: None })
    }

    fn set(&self, _: &SecretKey, _: &Secret) -> Result<(), SecretError> {
        Err(SecretError::Backend { status: None })
    }

    fn delete(&self, _: &SecretKey) -> Result<(), SecretError> {
        Ok(())
    }
}

/// Releases the keychain also when a test fails, as the daemon cannot stop before.
struct Released(Arc<Stuck>);

impl Drop for Released {
    fn drop(&mut self) {
        *self.0.released.0.lock().expect("the lock") = true;
        self.0.released.1.notify_all();
    }
}

#[test]
fn a_change_of_a_draft_is_answered_while_a_database_that_failed_waits_for_the_keychain() {
    let mut daemon = Daemon::new(&[]);
    let stuck = Arc::new(Stuck::default());
    daemon.start_with(Arc::clone(&stuck) as Arc<dyn SecretStore>, quiet());
    // why: dropped before the daemon
    let _released = Released(Arc::clone(&stuck));
    eventually("the database is opened again", || {
        stuck.asked.load(Ordering::SeqCst) >= 2
    });
    let requests = [new_draft(1, "weekly".to_owned()), new_text(1)];

    for request in &requests {
        for role in [Role::User, Role::Agent] {
            // why: `receive` fails the test when no answer comes in time
            let answer = daemon.call(role, request);

            let Err(ClientError::Failed(failure)) = answer else {
                panic!("accepted");
            };
            assert!(
                failure.message.contains("keychain")
                    && failure.message.contains("nothing was sent"),
                "{}",
                failure.message
            );
        }
    }
}

#[test]
fn a_draft_is_answered_without_a_number_when_the_pass_after_the_append_gets_no_answer() {
    let server = Server::start_for_drafts(drafts_store(&["first"]));
    let timings = Timings {
        quick_limit: Duration::from_secs(1),
        ..quiet()
    };
    let daemon = Daemon::started(&[&server], timings);
    daemon.add(&server);
    daemon.sync();
    server.inject(
        Fault::new("UID FETCH", Action::Silence)
            .containing("BODYSTRUCTURE")
            .always(),
    );

    // why: `call` fails the test long before the server's own time limit of a command
    let answer = daemon.call(Role::User, &new_draft(1, "weekly".to_owned()));

    let Ok(Response::Draft(saved)) = answer else {
        panic!("the draft was not saved");
    };
    assert!(saved.id.is_none());
    assert_eq!(server.count("APPEND"), 1);
    assert_eq!(
        server.update(|store| store.folder("Drafts").messages.len()),
        1
    );
}

/// Ends the loops of the agents, also when the test fails.
struct Stop<'a>(&'a AtomicBool);

impl Drop for Stop<'_> {
    fn drop(&mut self) {
        self.0.store(true, Ordering::SeqCst);
    }
}

#[test]
fn a_sync_by_hand_ends_while_agents_keep_asking_for_drafts() {
    let server = Server::start_for_drafts(drafts_store(&["first"]));
    let daemon = Daemon::started(&[&server], quiet());
    let account = daemon.add(&server).number();
    daemon.sync();
    let open = Request::AgentAccess {
        account,
        level: Some(AccessLevel::Draft),
        organize: None,
    };
    assert!(matches!(
        daemon.call(Role::User, &open),
        Ok(Response::AgentAccessSet(_))
    ));
    let stop = AtomicBool::new(false);
    let made = AtomicUsize::new(0);

    thread::scope(|scope| {
        let _stop = Stop(&stop);
        for _ in 0..4 {
            scope.spawn(|| {
                while !stop.load(Ordering::SeqCst) {
                    let answer = daemon.call(Role::Agent, &new_draft(1, "weekly".to_owned()));
                    assert!(matches!(answer, Ok(Response::Draft(_))), "not saved");
                    made.fetch_add(1, Ordering::SeqCst);
                }
            });
        }
        eventually("drafts are waiting", || made.load(Ordering::SeqCst) >= 8);

        // why: it fails the test when the run does not end in time
        daemon.sync();
    });
}
