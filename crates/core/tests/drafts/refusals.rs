use mailroost_core::db::messages::MessageId;
use mailroost_core::drafts::{DraftsError, OldVersion, Refusal};
use mailroost_core::mime::compose::NotRebuildable;
use mailroost_testkit::{FakeServer, Message, Store};

use crate::rig::{Client, DRAFTS, Server, TRASH, new_text, store, written_by_hand};

fn set_up_with(mail: Store, subject: &str) -> (Server, Client, MessageId) {
    let server = Server::start(mail);
    let mut client = Client::new(&server);
    client.sync(&server);
    server.clear_commands();
    let number = client.number(subject);
    (server, client, number)
}

fn set_up() -> (Server, Client, MessageId) {
    let mut mail = store();
    mail.add(DRAFTS, written_by_hand("plan", "first words"));
    set_up_with(mail, "plan")
}

/// The refusal of an update, after which nothing on the server or in the database is different.
#[track_caller]
fn refused(server: &Server, client: &mut Client, number: MessageId, case: &str) -> Refusal {
    let before = server.mailbox();
    let stored = client.stored().keys().copied().collect::<Vec<_>>();

    let error = client
        .update(server, number, &new_text("second words"))
        .err()
        .unwrap_or_else(|| panic!("{case}: replaced"));

    assert_eq!(server.mailbox(), before, "{case}");
    assert!(
        server.changes().is_empty(),
        "{case}: {:?}",
        server.changes()
    );
    assert_eq!(client.stored().keys().copied().collect::<Vec<_>>(), stored);
    match error {
        DraftsError::Refused(refusal) => refusal,
        other => panic!("{case}: {other}"),
    }
}

/// Puts other bytes under the same UID, which no real server does.
fn rewrite(store: &mut Store, find: &str, replace: &str) {
    let message = store.message_mut(DRAFTS, 1);
    let content = String::from_utf8(message.content.clone()).expect("text");
    assert!(content.contains(find), "{find}");
    message.content = content.replacen(find, replace, 1).into_bytes();
}

#[test]
fn a_draft_that_changed_on_the_server_is_refused_with_nothing_changed() {
    type Edit = fn(&mut Store);
    let cases: [(&str, Edit); 9] = [
        ("another text", |s| rewrite(s, "first words", "other words")),
        ("another subject", |s| {
            rewrite(s, "Subject: plan", "Subject: plans");
        }),
        ("another recipient", |s| {
            rewrite(s, "anna@example.com", "adam@example.com");
        }),
        ("one more recipient", |s| {
            rewrite(s, "Subject:", "Cc: eve@example.com\r\nSubject:");
        }),
        ("another date", |s| rewrite(s, "12:00:00", "13:00:00")),
        ("saved again under a new UID", |s| {
            s.expunge(DRAFTS, 1);
            s.add(DRAFTS, written_by_hand("plan", "first words, and more"));
        }),
        ("removed", |s| s.expunge(DRAFTS, 1)),
        ("sent", |s| {
            s.expunge(DRAFTS, 1);
            s.add("INBOX", Message::plain("sent", "first words"));
        }),
        ("a renumbered folder", |s| s.renumber(DRAFTS, 9, 1)),
    ];

    for (case, edit) in cases {
        let (server, mut client, number) = set_up();
        server.update(edit);

        let refusal = refused(&server, &mut client, number, case);

        assert_eq!(refusal, Refusal::ChangedOnServer, "{case}");
    }
}

#[test]
fn a_draft_with_an_attachment_is_refused_with_nothing_changed() {
    let mut mail = store();
    mail.add(
        DRAFTS,
        Message::new(
            "From: user@example.test\n\
             To: anna@example.com\n\
             Subject: plan\n\
             MIME-Version: 1.0\n\
             Content-Type: multipart/mixed; boundary=b\n\
             \n\
             --b\n\
             Content-Type: text/plain\n\
             \n\
             first words\n\
             --b\n\
             Content-Type: application/pdf; name=a.pdf\n\
             Content-Disposition: attachment; filename=a.pdf\n\
             Content-Transfer-Encoding: base64\n\
             \n\
             SGVsbG8=\n\
             --b--\n",
        )
        .flags(["\\Draft"]),
    );
    let (server, mut client, number) = set_up_with(mail, "plan");

    let refusal = refused(&server, &mut client, number, "attachment");

    assert_eq!(refusal, Refusal::Attachment);
    assert!(server.lines().is_empty(), "{:?}", server.lines());
}

#[test]
fn a_message_that_is_not_a_draft_is_refused_with_nothing_changed() {
    type Prepare = fn(&mut Store);
    let cases: [(&str, Prepare, &str); 3] = [
        ("ordinary mail", |_| {}, "ordinary"),
        (
            "mail elsewhere with the draft flag",
            |s| {
                s.add("INBOX", written_by_hand("flagged", "weekly"));
            },
            "flagged",
        ),
        (
            "mail in the drafts folder without the flag",
            |s| {
                s.add(DRAFTS, written_by_hand("unflagged", "weekly").flags([]));
            },
            "unflagged",
        ),
    ];

    for (case, prepare, subject) in cases {
        let mut mail = store();
        prepare(&mut mail);
        let (server, mut client, number) = set_up_with(mail, subject);

        let refusal = refused(&server, &mut client, number, case);

        assert_eq!(refusal, Refusal::NotADraft, "{case}");
    }
}

#[test]
fn a_draft_whose_flag_was_taken_away_on_the_server_is_refused() {
    let (server, mut client, number) = set_up();
    server.update(|s| s.set_flags(DRAFTS, 1, &[]));

    let refusal = refused(&server, &mut client, number, "unflagged on the server");

    assert_eq!(refusal, Refusal::NotADraft);
}

#[test]
fn a_draft_edited_while_the_new_version_is_saved_is_not_moved() {
    type Edit = fn(&FakeServer);
    let cases: [(&str, Edit, Option<&str>); 3] = [
        (
            "other bytes under the same UID",
            |server| server.update(|s| rewrite(s, "first words", "the person's words")),
            Some("the person's words"),
        ),
        (
            "saved again under a new UID",
            |server| {
                server.update(|s| {
                    s.expunge(DRAFTS, 1);
                    s.add(DRAFTS, written_by_hand("plan", "the person's words"));
                });
            },
            Some("the person's words"),
        ),
        (
            "removed",
            |server| server.update(|s| s.expunge(DRAFTS, 1)),
            None,
        ),
    ];

    for (case, edit, theirs) in cases {
        let (server, mut client, number) = set_up();

        let replaced = client
            .update_meddled(
                &server,
                number,
                &new_text("second words"),
                Some(Box::new(edit)),
            )
            .unwrap_or_else(|error| panic!("{case}: {error}"));

        assert_eq!(replaced.old, OldVersion::ChangedMeanwhile, "{case}");
        assert_eq!(server.count("UID MOVE"), 0, "{case}");
        assert!(server.contents(TRASH).is_empty(), "{case}");
        let drafts = server.contents(DRAFTS);
        assert!(drafts.iter().any(|d| d.contains("second words")), "{case}");
        assert_eq!(drafts.len(), 1 + usize::from(theirs.is_some()), "{case}");
        if let Some(theirs) = theirs {
            assert!(drafts.iter().any(|d| d.contains(theirs)), "{case}");
        }
    }
}

/// A draft written by hand, with one more header field.
fn with_field(field: &str) -> (Server, Client, MessageId) {
    let mut marked = written_by_hand("plan", "first words");
    let content = [format!("{field}\r\n").into_bytes(), marked.content].concat();
    marked.content = content;
    let mut mail = store();
    mail.add(DRAFTS, marked);
    set_up_with(mail, "plan")
}

#[test]
fn a_draft_with_a_field_a_person_set_is_refused_with_nothing_changed() {
    let cases = [
        "Importance: high",
        "X-Priority: 1",
        "Disposition-Notification-To: user@example.test",
    ];

    for field in cases {
        let (server, mut client, number) = with_field(field);

        let refusal = refused(&server, &mut client, number, field);

        assert_eq!(
            refusal,
            Refusal::NotRebuildable(NotRebuildable::Headers),
            "{field}"
        );
    }
}

#[test]
fn a_draft_whose_importance_and_priority_are_the_normal_ones_is_replaced() {
    let cases = [
        "Importance: Normal",
        "X-Priority: 3",
        "X-Priority: 3 (Normal)",
        "Priority: normal",
    ];

    for field in cases {
        let (server, mut client, number) = with_field(field);

        let replaced = client
            .update(&server, number, &new_text("second words"))
            .unwrap_or_else(|error| panic!("{field}: {error}"));

        assert_eq!(replaced.old, OldVersion::Moved, "{field}");
    }
}
