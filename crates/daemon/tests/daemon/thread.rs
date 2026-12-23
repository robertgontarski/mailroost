//! The thread request: its numbers in order, and what each role gets.

use mailroost_daemon::client::ClientError;
use mailroost_daemon::protocol::{AccessLevel, FailureKind, Request, Response, Role, ThreadIds};
use mailroost_testkit::{Folder, Message, Store};

use crate::rig::{Daemon, PASSWORD, Server, USER, quiet};

fn mail(subject: &str, identifying_headers: &str, day: u32) -> Message {
    Message::new(format!(
        "From: sender@example.test\n\
         Subject: {subject}\n\
         {identifying_headers}\n\
         \n\
         weekly\n"
    ))
    .received_on(2026, 1, day)
}

fn thread(daemon: &Daemon, role: Role, id: i64) -> Result<ThreadIds, ClientError> {
    daemon
        .call(role, &Request::Thread { id })
        .map(|response| match response {
            Response::Thread(thread) => thread,
            _ => panic!("an unexpected answer"),
        })
}

#[test]
fn a_thread_is_listed_oldest_first_and_is_missing_for_an_agent_until_the_account_is_opened() {
    let mut store = Store::new(USER, PASSWORD);
    store.add_folder(Folder::new("INBOX"));
    store.add("INBOX", mail("reply", "In-Reply-To: <a@example.test>", 2));
    store.add(
        "INBOX",
        mail("unrelated", "Message-ID: <z@example.test>", 3),
    );
    store.add("INBOX", mail("original", "Message-ID: <a@example.test>", 1));
    let server = Server::start(store);
    let daemon = Daemon::started(&[&server], quiet());
    let account = daemon.add(&server).number();
    daemon.sync();
    let id_of = |subject: &str| {
        daemon
            .search(Role::User, None)
            .results
            .into_iter()
            .find(|found| found.untrusted_content.subject == subject)
            .expect("stored")
            .id
    };
    let (original, reply) = (id_of("original"), id_of("reply"));

    let of_user = thread(&daemon, Role::User, reply).expect("a thread");
    let closed = thread(&daemon, Role::Agent, reply);
    let allow = Request::AgentAccess {
        account,
        level: Some(AccessLevel::Draft),
        organize: None,
    };
    daemon.call(Role::User, &allow).expect("allowed");
    let opened = thread(&daemon, Role::Agent, reply).expect("a thread");

    for listed in [of_user, opened] {
        assert_eq!(listed.messages, [original, reply]);
        assert!(!listed.truncated);
        assert_eq!(listed.account, USER);
    }
    match closed {
        Err(ClientError::Failed(failure)) => {
            assert_eq!(failure.kind, FailureKind::NotFound);
            assert_eq!(
                failure.message,
                format!("there is no message with id {reply}")
            );
        }
        _ => panic!("a closed account was read"),
    }
}
