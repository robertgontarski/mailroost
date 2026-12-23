use mailroost_core::db::accounts::AccountRowId;
use mailroost_core::drafts::{self, DraftsError, Refusal};
use mailroost_core::mime::compose::{self, Draft, DraftFields};
use mailroost_core::sync::quick_sync_account;
use mailroost_testkit::{Action, Fault, Message};

use crate::rig::{
    Client, DRAFTS, Server, USER, draft, drafts_connector, mail_connector, person, store,
};

fn set_up() -> (Server, Client) {
    let server = Server::start(store());
    let mut client = Client::new(&server);
    client.sync(&server);
    server.clear_commands();
    (server, client)
}

#[test]
fn a_new_draft_is_saved_once_with_the_draft_flag_and_gets_its_number() {
    let (server, mut client) = set_up();

    let saved = client
        .create(&server, &draft("plan", "first words"))
        .unwrap_or_else(|error| panic!("{error}"));

    let drafts: Vec<_> = server
        .mailbox()
        .into_iter()
        .filter(|(folder, ..)| folder == DRAFTS)
        .collect();
    assert_eq!(drafts.len(), 1);
    assert_eq!(drafts[0].3, ["\\Draft"]);
    assert!(String::from_utf8_lossy(&drafts[0].4).contains(&saved.message_id));
    assert_eq!(server.changes(), ["APPEND \"Drafts\" <content>"]);
    assert!(saved.number == Some(client.number("plan")));
}

#[test]
fn a_connection_lost_around_the_append_leaves_exactly_one_draft() {
    let append = |action| Fault::new("APPEND", action);
    let cases = [
        ("closed before the content", append(Action::Drop), 2),
        (
            "closed inside the content",
            append(Action::DropInContent),
            2,
        ),
        (
            "closed after the server took it",
            append(Action::Drop).applied(true),
            1,
        ),
        (
            "closed before the tagged OK",
            append(Action::DropBeforeOk),
            1,
        ),
        (
            "BYE after the server took it",
            append(Action::Bye(None)).applied(true),
            1,
        ),
        (
            "silent after the server took it",
            append(Action::Silence).applied(true),
            1,
        ),
    ];

    for (case, fault, appends) in cases {
        let (server, mut client) = set_up();
        server.inject(fault);

        let saved = client
            .create(&server, &draft("plan", "first words"))
            .unwrap_or_else(|error| panic!("{case}: {error}"));

        assert_eq!(server.contents(DRAFTS).len(), 1, "{case}");
        assert!(
            server.contents(DRAFTS)[0].contains(&saved.message_id),
            "{case}"
        );
        assert_eq!(server.count("APPEND"), appends, "{case}");
        assert!(saved.number == Some(client.number("plan")), "{case}");
    }
}

#[test]
fn a_draft_the_server_never_keeps_is_an_error_after_at_most_two_tries() {
    let cases = [
        ("closed before the content", Action::Drop, 2, false),
        ("closed inside the content", Action::DropInContent, 2, true),
        // why: a silent server may still save the draft, and a second try would make two
        ("silent", Action::Silence, 1, false),
    ];

    for (case, action, appends, unconfirmed) in cases {
        let (server, mut client) = set_up();
        let before = server.mailbox();
        server.inject(Fault::new("APPEND", action).always());

        let error = client
            .create(&server, &draft("plan", "first words"))
            .err()
            .unwrap_or_else(|| panic!("{case}: saved"));

        assert_eq!(
            matches!(error, DraftsError::Unconfirmed(_)),
            unconfirmed,
            "{case}: {error}"
        );
        assert_eq!(server.count("APPEND"), appends, "{case}");
        assert_eq!(server.mailbox(), before, "{case}");
    }
}

#[test]
fn a_silent_server_after_the_content_gets_no_second_try() {
    let (server, mut client) = set_up();
    let before = server.mailbox();
    server.inject(Fault::new("APPEND", Action::DropInContent));
    server.inject(Fault::new("UID SEARCH", Action::Silence).always());

    let error = client
        .create(&server, &draft("plan", "first words"))
        .err()
        .expect("an error");

    assert!(matches!(error, DraftsError::Unconfirmed(_)), "{error}");
    assert_eq!(server.count("APPEND"), 1);
    assert_eq!(server.mailbox(), before);
}

#[test]
fn a_refused_append_changes_nothing() {
    let (server, mut client) = set_up();
    let before = server.mailbox();
    server.inject(Fault::new("APPEND", Action::No(Some("OVERQUOTA"))));

    let error = client
        .create(&server, &draft("plan", "first words"))
        .err()
        .expect("an error");

    assert!(matches!(error, DraftsError::Server(_)), "{error}");
    assert_eq!(server.mailbox(), before);
    assert_eq!(server.count("APPEND"), 1);
    assert!(client.stored().values().all(|m| m.text.subject != "plan"));
}

#[test]
fn a_draft_for_an_account_that_does_not_exist_reaches_no_server() {
    let (server, mut client) = set_up();
    let before = server.mailbox();
    client.account = AccountRowId(client.account.0 + 1);

    let error = client
        .create(&server, &draft("plan", "first words"))
        .err()
        .expect("an error");

    assert_eq!(error, DraftsError::Refused(Refusal::NoSuchAccount));
    assert!(server.lines().is_empty(), "{:?}", server.lines());
    assert_eq!(server.mailbox(), before);
}

#[test]
fn a_quick_pass_at_the_same_time_as_a_create_stores_the_draft_once() {
    for round in 0..10 {
        let (server, mut client) = set_up();
        let mut other = client.open_again();
        let account = client.account;
        let new = draft("plan", "first words");

        let saved = runtime().block_on(async {
            let create = drafts::create(
                &mut client.database,
                account,
                drafts_connector(&server, None),
                mail_connector(&server),
                &new,
            );
            let pass = async {
                for _ in 0..3 {
                    // why: one of the two may find the lock of synchronization taken
                    quick_sync_account(&mut other, account, mail_connector(&server))
                        .await
                        .ok();
                }
            };
            let (saved, ()) = tokio::join!(create, pass);
            saved.unwrap_or_else(|error| panic!("round {round}: {error}"))
        });
        client.quick(&server);

        assert_eq!(server.contents(DRAFTS).len(), 1, "round {round}");
        let number = client.number("plan");
        assert!(saved.number.is_none_or(|found| found == number));
    }
}

#[test]
fn hostile_headers_of_an_answered_mail_never_become_a_header_or_a_second_recipient() {
    let cases = [
        (
            "an address that closes its bracket",
            "Reply-To: \"a@example.com>, <eve@example.com\" <b@example.com>",
        ),
        (
            "a quoted address that closes its bracket",
            "From: <\"a@example.com>, <eve\"@example.com>",
        ),
        (
            "an encoded line break in a name",
            "From: =?utf-8?B?eA0KQmNjOiBldmVAZXhhbXBsZS5jb20=?= <b@example.com>",
        ),
        (
            "an encoded line break in an address",
            "From: <=?utf-8?B?YUBiLmMNCkJjYzogZXZlQGV4YW1wbGUuY29t?=>",
        ),
        (
            "an encoded line break in the subject",
            "Subject: =?utf-8?B?aGkNCkJjYzogZXZlQGV4YW1wbGUuY29t?=",
        ),
        (
            "an encoded word hidden in another",
            "Subject: =?utf-8?B?PT91dGYtOD9CP2VBMEtRbU5qT2lCbGRtVT0/PQ==?=",
        ),
        (
            "a line break inside a Message-ID",
            "Message-ID: <a\r\n Bcc: eve@example.com>",
        ),
        (
            "a bare carriage return in References",
            "References: <a@example.com>\rBcc: eve@example.com",
        ),
        (
            "an encoded word in References",
            "References: <=?utf-8?B?YQ0KQmNjOiBldmU=?=@x>",
        ),
        (
            "two Message-IDs and a stray bracket",
            "In-Reply-To: <a@example.com> >Bcc: eve@example.com<",
        ),
    ];

    for (case, header) in cases {
        let mut mail = store();
        mail.add(
            "INBOX",
            Message::new(format!("{header}\r\nX-Case: hostile\r\n\r\nweekly\r\n")),
        );
        let server = Server::start(mail);
        let mut client = Client::new(&server);
        client.sync(&server);
        let answered = client
            .stored()
            .into_values()
            .find(|message| message.text.body.trim() == "weekly")
            .expect("the hostile mail");
        let reply = compose::reply(&answered);
        let fields = DraftFields {
            from: compose::login_sender(USER),
            to: reply.to,
            subject: reply.subject,
            text: "answer".to_owned(),
            ..DraftFields::default()
        };
        let reply =
            Draft::new(fields, reply.thread).unwrap_or_else(|error| panic!("{case}: {error}"));

        client
            .create(&server, &reply)
            .unwrap_or_else(|error| panic!("{case}: {error}"));

        let saved = server.contents(DRAFTS).remove(0);
        let (header, body) = saved.split_once("\r\n\r\n").expect("a header");
        assert!(!header.replace("\r\n", "").contains(['\r', '\n']), "{case}");
        let allowed = [
            "Message-ID",
            "From",
            "To",
            "Subject",
            "Date",
            "In-Reply-To",
            "References",
            "MIME-Version",
            "Content-Type",
            "Content-Transfer-Encoding",
        ];
        for line in header.split("\r\n") {
            if !line.starts_with([' ', '\t']) {
                let name = line.split_once(':').expect("a field").0;
                assert!(allowed.contains(&name), "{case}: {line}");
            }
        }
        let written = compose::read_draft(saved.as_bytes())
            .unwrap_or_else(|error| panic!("{case}: {error}"))
            .fields;
        assert!(written.to.len() <= 1, "{case}: {}", written.to.len());
        assert!(written.cc.is_empty() && written.bcc.is_empty(), "{case}");
        assert!(
            written.to.iter().all(|to| to.address != "eve@example.com"),
            "{case}"
        );
        assert_eq!(body.trim_end(), "answer", "{case}");
    }
}

#[test]
fn an_answer_carries_the_thread_of_the_mail_it_answers() {
    let mut mail = store();
    mail.add(
        "INBOX",
        Message::new(
            "From: Anna <anna@example.com>\n\
             Subject: question\n\
             Message-ID: <two@example.com>\n\
             References: <one@example.com>\n\
             \n\
             weekly\n",
        ),
    );
    let server = Server::start(mail);
    let mut client = Client::new(&server);
    client.sync(&server);
    let number = client.number("question");
    let answered = client.stored().remove(&number.0).expect("the mail");
    let reply = compose::reply(&answered);
    let fields = DraftFields {
        to: reply.to,
        subject: reply.subject,
        ..DraftFields::default()
    };
    let new = Draft::new(fields, reply.thread).unwrap_or_else(|error| panic!("{error}"));

    client
        .create(&server, &new)
        .unwrap_or_else(|error| panic!("{error}"));

    let saved = server.contents(DRAFTS).remove(0);
    assert!(
        saved.contains("In-Reply-To: <two@example.com>\r\n"),
        "{saved}"
    );
    let references: String = saved
        .split_once("References:")
        .expect("references")
        .1
        .split_inclusive("\r\n")
        .enumerate()
        .take_while(|(n, line)| *n == 0 || line.starts_with([' ', '\t']))
        .map(|(_, line)| line)
        .collect();
    assert_eq!(
        references.split_whitespace().collect::<Vec<_>>(),
        ["<one@example.com>", "<two@example.com>"]
    );
    assert!(saved.contains("Subject: Re: question\r\n"), "{saved}");
    assert!(reply_goes_to(&saved, &person("anna@example.com").address));
}

fn reply_goes_to(saved: &str, address: &str) -> bool {
    saved
        .split("\r\n")
        .any(|line| line.starts_with("To:") && line.contains(address))
}

fn runtime() -> tokio::runtime::Runtime {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("a runtime")
}

#[test]
fn an_answer_to_a_mail_with_hidden_characters_is_saved_without_them_in_its_header() {
    // "\u{202e}eve\u{200b}" as the name and "in\u{202e}voi\u{200b}ce" as the subject
    let subject = "Subject: =?utf-8?B?aW7igK52b2nigItjZQ==?=";
    let cases = [
        (
            "a hostile name",
            "Reply-To: =?utf-8?B?4oCuZXZl4oCL?= <b@example.com>",
            Some("b@example.com"),
        ),
        (
            "a hostile address",
            "Reply-To: <b\u{202e}c@example.com>",
            None,
        ),
    ];

    for (case, reply_to, recipient) in cases {
        let mut mail = store();
        mail.add(
            "INBOX",
            Message::new(format!(
                "From: a@example.com\n{reply_to}\n{subject}\n\nweekly\n"
            )),
        );
        let server = Server::start(mail);
        let mut client = Client::new(&server);
        client.sync(&server);
        let answered = client
            .stored()
            .into_values()
            .find(|message| message.text.body.trim() == "weekly")
            .expect("the hostile mail");

        let reply = compose::reply(&answered);
        let fields = DraftFields {
            to: reply.to,
            subject: reply.subject,
            text: "kept \u{202e}\u{200b}".to_owned(),
            ..DraftFields::default()
        };
        let new =
            Draft::new(fields, reply.thread).unwrap_or_else(|error| panic!("{case}: {error}"));
        client
            .create(&server, &new)
            .unwrap_or_else(|error| panic!("{case}: {error}"));

        let saved = server.contents(DRAFTS).remove(0);
        let written = compose::read_draft(saved.as_bytes())
            .unwrap_or_else(|error| panic!("{case}: {error}"))
            .fields;
        let to: Vec<(Option<&str>, &str)> = written
            .to
            .iter()
            .map(|to| (to.name.as_deref(), to.address.as_str()))
            .collect();
        let expected: Vec<(Option<&str>, &str)> =
            recipient.iter().map(|&address| (None, address)).collect();
        assert_eq!(to, expected, "{case}");
        assert_eq!(written.subject, "Re: invoice", "{case}");
        assert_eq!(written.text.trim_end(), "kept \u{202e}\u{200b}", "{case}");
    }
}
