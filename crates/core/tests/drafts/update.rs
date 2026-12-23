use mailroost_core::db::messages::{AddressRole, MessageId};
use mailroost_core::drafts::{DraftsError, OldVersion, Refusal};
use mailroost_core::imap::DraftRefusal;
use mailroost_testkit::{Action, FakeServer, Fault, Store};

use crate::rig::{Client, DRAFTS, Server, TRASH, new_text, store, written_by_hand};

/// The draft to replace, with another draft on each side of it in the folder.
fn three_drafts() -> Store {
    let mut mail = store();
    mail.add(DRAFTS, written_by_hand("earlier", "not this one"));
    mail.add(DRAFTS, written_by_hand("plan", "first words"));
    mail.add(DRAFTS, written_by_hand("later", "nor this one"));
    mail
}

fn set_up_with(mail: Store) -> (Server, Client, MessageId) {
    let server = Server::start(mail);
    let mut client = Client::new(&server);
    client.sync(&server);
    server.clear_commands();
    let number = client.number("plan");
    (server, client, number)
}

fn set_up() -> (Server, Client, MessageId) {
    set_up_with(three_drafts())
}

/// Whether the drafts folder holds the two bystanders and the old version, and the new one.
fn assert_both_versions(server: &Server, case: &str) {
    let drafts = server.contents(DRAFTS);
    assert_eq!(drafts.len(), 4, "{case}");
    assert!(drafts[1].contains("first words"), "{case}");
    assert!(drafts[3].contains("second words"), "{case}");
    assert!(server.contents(TRASH).is_empty(), "{case}");
}

/// Whether only the new version and the bystanders are drafts, and the old one is in the trash.
fn assert_replaced(server: &Server, case: &str) {
    let drafts = server.contents(DRAFTS);
    assert_eq!(drafts.len(), 3, "{case}");
    assert!(drafts[0].contains("not this one"), "{case}");
    assert!(drafts[1].contains("nor this one"), "{case}");
    assert!(drafts[2].contains("second words"), "{case}");
    let trash = server.contents(TRASH);
    assert_eq!(trash.len(), 1, "{case}");
    assert!(trash[0].contains("first words"), "{case}");
}

#[test]
fn a_replaced_draft_leaves_its_number_and_the_new_one_works() {
    let (server, mut client, old) = set_up();

    let replaced = client
        .update(&server, old, &new_text("second words"))
        .unwrap_or_else(|error| panic!("{error}"));

    assert_eq!(replaced.old, OldVersion::Moved);
    assert_replaced(&server, "replaced");
    assert_eq!(
        server.changes(),
        [
            "APPEND \"Drafts\" <content>",
            "SELECT \"Drafts\"",
            "UID MOVE 2 \"Trash\""
        ]
    );
    let new = replaced.new.number.expect("a number");
    assert!(new != old);
    assert!(!client.exists(old));
    assert!(client.number("plan") == new);
    let stored = client.stored().remove(&new.0).expect("the new version");
    assert_eq!(stored.text.body.trim_end(), "second words");
    assert_eq!(
        stored.addresses[&AddressRole::To][0].address,
        "anna@example.com"
    );

    server.clear_commands();
    let before = server.mailbox();
    let again = client.update(&server, old, &new_text("third words"));
    assert!(again.err() == Some(DraftsError::Refused(Refusal::NoSuchMessage)));
    assert!(server.lines().is_empty());
    assert_eq!(server.mailbox(), before);

    let replaced = client
        .update(&server, new, &new_text("third words"))
        .unwrap_or_else(|error| panic!("{error}"));
    assert_eq!(replaced.old, OldVersion::Moved);
    assert!(server.contents(DRAFTS)[2].contains("third words"));
}

#[test]
fn a_no_to_the_append_changes_nothing() {
    let (server, mut client, old) = set_up();
    let before = server.mailbox();
    server.inject(Fault::new("APPEND", Action::No(None)));

    let error = client
        .update(&server, old, &new_text("second words"))
        .err()
        .expect("an error");

    assert!(matches!(error, DraftsError::Server(_)), "{error}");
    assert_eq!(server.mailbox(), before);
    assert_eq!(server.changes(), ["APPEND \"Drafts\" <content>"]);
    assert!(client.exists(old));
}

#[test]
fn a_no_or_a_lost_connection_at_the_select_or_the_move_keeps_both_versions() {
    let cases = [
        ("NO to SELECT", Fault::new("SELECT", Action::No(None))),
        ("NO to UID MOVE", Fault::new("UID MOVE", Action::No(None))),
        ("lost at SELECT", Fault::new("SELECT", Action::Drop)),
        ("lost before UID MOVE", Fault::new("UID MOVE", Action::Drop)),
        (
            "BYE before UID MOVE",
            Fault::new("UID MOVE", Action::Bye(None)),
        ),
    ];

    for (case, fault) in cases {
        let (server, mut client, old) = set_up();
        server.inject(fault);

        let replaced = client
            .update(&server, old, &new_text("second words"))
            .unwrap_or_else(|error| panic!("{case}: {error}"));

        assert_eq!(replaced.old, OldVersion::StillThere, "{case}");
        assert_both_versions(&server, case);
        assert!(client.exists(old), "{case}");
        assert!(replaced.new.number.is_some_and(|new| new != old), "{case}");
    }
}

#[test]
fn a_connection_lost_around_the_append_still_replaces_with_exactly_one_new_version() {
    let append = |action| Fault::new("APPEND", action);
    let cases = [
        ("closed before the content", append(Action::Drop)),
        ("closed inside the content", append(Action::DropInContent)),
        (
            "closed after the server took it",
            append(Action::Drop).applied(true),
        ),
        ("closed before the tagged OK", append(Action::DropBeforeOk)),
    ];

    for (case, fault) in cases {
        let (server, mut client, old) = set_up();
        server.inject(fault);

        let replaced = client
            .update(&server, old, &new_text("second words"))
            .unwrap_or_else(|error| panic!("{case}: {error}"));

        assert_eq!(replaced.old, OldVersion::Moved, "{case}");
        assert_replaced(&server, case);
    }
}

#[test]
fn a_move_whose_answer_is_lost_is_looked_up_and_reported() {
    let (server, mut client, old) = set_up();
    server.inject(Fault::new("UID MOVE", Action::Drop).applied(true));

    let replaced = client
        .update(&server, old, &new_text("second words"))
        .unwrap_or_else(|error| panic!("{error}"));

    assert_eq!(replaced.old, OldVersion::Moved);
    assert_replaced(&server, "looked up");
    assert_eq!(server.count("UID MOVE"), 1);
    assert!(!client.exists(old));
}

#[test]
fn a_move_that_cannot_be_looked_up_is_unknown_and_keeps_the_stored_draft() {
    let (server, mut client, old) = set_up();
    server.inject(Fault::new("UID MOVE", Action::Drop).applied(true));
    // why: the login of the drafts session passes, every one after it is refused
    server.inject(Fault::new("LOGIN", Action::Drop).after(1).always());

    let replaced = client
        .update(&server, old, &new_text("second words"))
        .unwrap_or_else(|error| panic!("{error}"));

    assert_eq!(replaced.old, OldVersion::Unknown);
    assert!(replaced.new.number.is_none());
    assert_replaced(&server, "unknown");
    assert!(client.exists(old));
}

#[test]
fn a_server_that_does_not_say_where_it_put_things_still_replaces() {
    let mut mail = three_drafts();
    mail.uidplus = false;
    let (server, mut client, old) = set_up_with(mail);

    let replaced = client
        .update(&server, old, &new_text("second words"))
        .unwrap_or_else(|error| panic!("{error}"));

    assert_eq!(replaced.old, OldVersion::Moved);
    assert_replaced(&server, "without UIDPLUS");
}

#[test]
fn a_server_without_move_is_refused_before_the_append() {
    let mut mail = three_drafts();
    mail.uid_move = false;
    let (server, mut client, old) = set_up_with(mail);
    let before = server.mailbox();

    let error = client
        .update(&server, old, &new_text("second words"))
        .err()
        .expect("a refusal");

    assert_eq!(
        error,
        DraftsError::Refused(Refusal::Server(DraftRefusal::MoveUnsupported))
    );
    assert!(server.changes().is_empty(), "{:?}", server.changes());
    assert_eq!(server.mailbox(), before);
}

/// [`three_drafts`] with an older version of the draft in the trash, under the same `Message-ID`.
fn with_an_older_version_in_the_trash() -> Store {
    let mut mail = three_drafts();
    mail.add(TRASH, written_by_hand("plan", "older words"));
    mail
}

#[test]
fn a_lost_answer_to_a_move_that_did_not_happen_is_unknown_when_the_person_took_the_draft() {
    type Edit = fn(&FakeServer);
    let cases: [(&str, Edit); 3] = [
        ("replaced", |server| {
            server.update(|s| {
                s.expunge(DRAFTS, 2);
                s.add(DRAFTS, written_by_hand("plan", "the person's words"));
            });
        }),
        ("deleted", |server| server.update(|s| s.expunge(DRAFTS, 2))),
        ("sent", |server| {
            server.update(|s| {
                s.expunge(DRAFTS, 2);
                s.add("INBOX", written_by_hand("plan", "first words").flags([]));
            });
        }),
    ];

    for (case, edit) in cases {
        let (server, mut client, old) = set_up_with(with_an_older_version_in_the_trash());
        server.inject(Fault::new("UID MOVE", Action::Drop));

        let replaced = client
            .update_meddled_at_move(&server, old, &new_text("second words"), Box::new(edit))
            .unwrap_or_else(|error| panic!("{case}: {error}"));

        assert_eq!(replaced.old, OldVersion::Unknown, "{case}");
        assert!(client.exists(old), "{case}");
        assert_eq!(server.count("UID MOVE"), 1, "{case}");
        assert_eq!(server.contents(TRASH).len(), 1, "{case}");
    }
}

#[test]
fn a_lost_answer_to_a_move_that_happened_is_moved_beside_an_older_version_in_the_trash() {
    let (server, mut client, old) = set_up_with(with_an_older_version_in_the_trash());
    server.inject(Fault::new("UID MOVE", Action::Drop).applied(true));

    let replaced = client
        .update(&server, old, &new_text("second words"))
        .unwrap_or_else(|error| panic!("{error}"));

    assert_eq!(replaced.old, OldVersion::Moved);
    assert!(!client.exists(old));
    assert_eq!(server.contents(TRASH).len(), 2);
}
