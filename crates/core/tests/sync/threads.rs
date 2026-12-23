use std::collections::BTreeSet;

use mailroost_core::db::accounts::AccountKind;
use mailroost_core::db::messages::MessageId;
use mailroost_core::db::threads;
use mailroost_testkit::{Folder, Message};

use crate::rig::{ALL_MAIL, Client, Server, gmail_store, store};

fn mail(subject: &str, identifying_headers: &str) -> Message {
    Message::new(format!(
        "From: sender@example.test\n\
         Subject: {subject}\n\
         {identifying_headers}\n\
         \n\
         body\n"
    ))
}

fn thread_subjects(client: &Client, subject: &str) -> BTreeSet<String> {
    let entry = client
        .entries()
        .into_iter()
        .find(|entry| entry.subject == subject)
        .expect("the message was downloaded");
    threads::read(client.database.connection(), MessageId(entry.row))
        .expect("read the thread")
        .expect("the message exists")
        .messages
        .into_iter()
        .map(|message| message.subject)
        .collect()
}

fn subjects(names: &[&str]) -> BTreeSet<String> {
    names.iter().map(|&name| name.to_owned()).collect()
}

#[test]
fn downloaded_replies_join_an_original_that_arrives_in_a_later_run() {
    let mut source = store();
    source.add_folder(Folder::new("INBOX"));
    source.add_folder(Folder::new("Sent"));
    source.add(
        "INBOX",
        mail(
            "reply",
            "Message-ID: <c@example.test>\n\
             In-Reply-To: <b@example.test>\n\
             References: <a@example.test>\n <b@example.test>",
        ),
    );
    source.add("INBOX", mail("unrelated", "Message-ID: <z@example.test>"));
    let server = Server::start(source);
    let mut client = Client::new(AccountKind::Imap);
    client.sync(&server);

    server.update(|store| {
        store.add("Sent", mail("original", "Message-ID: <a@example.test>"));
    });
    client.sync(&server);

    assert_eq!(
        thread_subjects(&client, "original"),
        subjects(&["original", "reply"])
    );
    assert_eq!(
        thread_subjects(&client, "unrelated"),
        subjects(&["unrelated"])
    );
}

#[test]
fn downloaded_gmail_messages_are_threaded_by_x_gm_thrid() {
    let mut source = gmail_store();
    source.add(
        ALL_MAIL,
        mail("first", "Message-ID: <a@example.test>").gmail_ids(1, 50),
    );
    source.add(
        ALL_MAIL,
        mail("same number", "Message-ID: <b@example.test>").gmail_ids(2, 50),
    );
    source.add(
        ALL_MAIL,
        mail("other number", "In-Reply-To: <a@example.test>").gmail_ids(3, 51),
    );
    let server = Server::start(source);
    let mut client = Client::new(AccountKind::Gmail);
    client.sync(&server);

    assert_eq!(
        thread_subjects(&client, "first"),
        subjects(&["first", "same number"])
    );
    assert_eq!(
        thread_subjects(&client, "other number"),
        subjects(&["other number"])
    );
}
