use mailroost_core::drafts::{DraftsError, OldVersion, Refusal};
use mailroost_testkit::{Action, FakeServer, Fault, Message, Store};

use crate::rig::{
    ALL_MAIL, Client, GMAIL_DRAFTS, GMAIL_TRASH, Server, draft, gmail_store, new_text,
};

fn set_up_with(mail: Store) -> (Server, Client) {
    let server = Server::start(mail);
    let mut client = Client::new(&server);
    client.sync(&server);
    server.clear_commands();
    (server, client)
}

fn subjects(client: &Client) -> Vec<String> {
    let mut subjects: Vec<String> = client
        .stored()
        .into_values()
        .map(|message| message.text.subject)
        .collect();
    subjects.sort();
    subjects
}

const ORDINARY: [&str; 3] = ["ordinary 0", "ordinary 1", "ordinary 2"];

#[test]
fn a_draft_that_reaches_all_mail_late_gets_its_number_later_and_once() {
    let mut mail = gmail_store();
    mail.gmail_all_delayed = true;
    let (server, mut client) = set_up_with(mail);

    let saved = client
        .create(&server, &draft("plan", "first words"))
        .unwrap_or_else(|error| panic!("{error}"));

    assert!(saved.number.is_none());
    assert_eq!(subjects(&client), ORDINARY);

    server.update(Store::publish_to_all);
    client.quick(&server);
    client.sync(&server);

    let number = client.number("plan");
    let stored = client.stored().remove(&number.0).expect("the draft");
    assert!(stored.message_id == Some(saved.message_id));
    assert_eq!(client.stored().len(), 4);
    assert_eq!(server.contents(GMAIL_DRAFTS).len(), 1);
    assert_eq!(server.count("APPEND"), 1);
}

#[test]
fn a_replaced_draft_goes_to_the_trash_and_out_of_the_database() {
    let (server, mut client) = set_up_with(gmail_store());
    let old = client
        .create(&server, &draft("plan", "first words"))
        .unwrap_or_else(|error| panic!("{error}"))
        .number
        .expect("a number");

    let replaced = client
        .update(&server, old, &new_text("second words"))
        .unwrap_or_else(|error| panic!("{error}"));

    assert_eq!(replaced.old, OldVersion::Moved);
    let new = replaced.new.number.expect("a number");
    assert!(new != old);
    assert!(!client.exists(old));
    assert!(client.number("plan") == new);
    assert_eq!(server.contents(GMAIL_DRAFTS).len(), 1);
    assert!(server.contents(GMAIL_DRAFTS)[0].contains("second words"));
    assert_eq!(server.contents(GMAIL_TRASH).len(), 1);
    assert!(server.contents(GMAIL_TRASH)[0].contains("first words"));
}

#[test]
fn a_draft_removed_or_sent_on_the_server_leaves_the_database_with_the_full_run() {
    let cases = [("removed", false), ("sent", true)];

    for (case, sent) in cases {
        let (server, mut client) = set_up_with(gmail_store());
        let number = client
            .create(&server, &draft("plan", "first words"))
            .unwrap_or_else(|error| panic!("{error}"))
            .number
            .expect("a number");
        server.update(|store| {
            for folder in [GMAIL_DRAFTS, ALL_MAIL] {
                let uid = store
                    .folder(folder)
                    .messages
                    .iter()
                    .find(|message| message.flags.contains("\\Draft"))
                    .expect("the draft")
                    .uid;
                store.expunge(folder, uid);
            }
            if sent {
                store.add(ALL_MAIL, Message::plain("plan", "first words"));
            }
        });

        server.clear_commands();
        let before = server.mailbox();
        let error = client.update(&server, number, &new_text("second words"));

        assert!(
            matches!(
                error.err(),
                Some(DraftsError::Refused(Refusal::ChangedOnServer))
            ),
            "{case}"
        );
        assert!(server.changes().is_empty(), "{case}");
        assert_eq!(server.mailbox(), before, "{case}");

        client.sync(&server);

        assert!(!client.exists(number), "{case}");
        assert_eq!(client.stored().len(), 3 + usize::from(sent), "{case}");
    }
}

/// Takes the only draft away, as a mail program of the user does before it puts something else.
fn take_the_draft(store: &mut Store) {
    for folder in [GMAIL_DRAFTS, ALL_MAIL] {
        let uid = store
            .folder(folder)
            .messages
            .iter()
            .find(|message| message.flags.contains("\\Draft"))
            .expect("the draft")
            .uid;
        store.expunge(folder, uid);
    }
}

#[test]
fn a_lost_answer_to_a_move_is_moved_only_when_the_trash_of_gmail_holds_that_draft() {
    type Edit = fn(&FakeServer);
    let cases: [(&str, bool, Edit, OldVersion); 4] = [
        ("moved", true, |_| {}, OldVersion::Moved),
        (
            "replaced",
            false,
            |server| {
                server.update(|s| {
                    take_the_draft(s);
                    s.add(GMAIL_DRAFTS, Message::plain("plan", "the person's words"));
                });
            },
            OldVersion::Unknown,
        ),
        (
            "deleted",
            false,
            |server| server.update(take_the_draft),
            OldVersion::Unknown,
        ),
        (
            "sent",
            false,
            |server| {
                server.update(|s| {
                    take_the_draft(s);
                    s.add(ALL_MAIL, Message::plain("plan", "first words"));
                });
            },
            OldVersion::Unknown,
        ),
    ];

    for (case, applied, edit, expected) in cases {
        let (server, mut client) = set_up_with(gmail_store());
        let old = client
            .create(&server, &draft("plan", "first words"))
            .unwrap_or_else(|error| panic!("{case}: {error}"))
            .number
            .expect("a number");
        server.update(|store| {
            let kept = &store.folder(GMAIL_DRAFTS).messages[0].content;
            let older = String::from_utf8_lossy(kept).replace("first words", "older words");
            store.add(GMAIL_TRASH, Message::new(older));
        });
        server.inject(Fault::new("UID MOVE", Action::Drop).applied(applied));

        let replaced = client
            .update_meddled_at_move(&server, old, &new_text("second words"), Box::new(edit))
            .unwrap_or_else(|error| panic!("{case}: {error}"));

        assert_eq!(replaced.old, expected, "{case}");
        assert_eq!(
            client.exists(old),
            expected == OldVersion::Unknown,
            "{case}"
        );
        assert_eq!(
            server.contents(GMAIL_TRASH).len(),
            1 + usize::from(applied),
            "{case}"
        );
    }
}
