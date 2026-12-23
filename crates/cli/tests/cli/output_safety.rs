//! What a mail holds can neither act on the terminal nor leave `untrusted_content` in JSON.

use mailroost_testkit::{FakeServer, Message};
use serde_json::Value;

use crate::rig::{ALL_MAIL, Mailroost, gmail_store, results, text};

/// ESC, an OSC 52 sequence that writes the clipboard, the C1 control sequence introducer and the
/// right-to-left override.
const HOSTILE: &str = "\u{1b}[2J\u{1b}]52;c;cGF3bmVk\u{7}\u{9b}31m\u{202e}";

fn synced(message: Message) -> (FakeServer, Mailroost) {
    let mut store = gmail_store();
    store.add(ALL_MAIL, message);
    let server = FakeServer::start(store);
    let mut mailroost = Mailroost::new();
    mailroost.add(&server);
    mailroost.command(&["sync"]).ok();
    (server, mailroost)
}

/// A message with one text part and one attachment, whose name is percent-encoded.
fn mail(headers: &str, body: &str, file_name: &str, file_type: &str) -> Message {
    let encoded: String = file_name
        .bytes()
        .map(|byte| format!("%{byte:02X}"))
        .collect();
    Message::new(format!(
        "{headers}\
         MIME-Version: 1.0\n\
         Content-Type: multipart/mixed; boundary=sep\n\
         \n\
         --sep\n\
         Content-Type: text/plain; charset=utf-8\n\
         Content-Transfer-Encoding: 8bit\n\
         \n\
         {body}\n\
         --sep\n\
         Content-Type: {file_type}\n\
         Content-Disposition: attachment; filename*=utf-8''{encoded}\n\
         \n\
         data\n\
         --sep--\n"
    ))
}

fn assert_harmless(output: &str) {
    let acting: Vec<char> = output
        .chars()
        .filter(|&c| (c.is_control() && c != '\n' && c != '\t') || c == '\u{202e}')
        .collect();
    assert!(acting.is_empty(), "{acting:?} in {output:?}");
}

#[test]
fn control_sequences_in_a_subject_a_file_name_and_a_body_do_not_reach_the_terminal() {
    let message = mail(
        &format!(
            "From: \"Evil{HOSTILE}name\" <evil@example.test>\n\
             Subject: subject{HOSTILE}end\n"
        ),
        &format!("needle{HOSTILE}end\rforged line"),
        &format!("file{HOSTILE}.pdf"),
        "application/pdf",
    )
    .labels(["Label\u{202e}end"]);
    let (_server, mailroost) = synced(message);
    let id = mailroost.id_of("needle");

    let shown = mailroost.command(&["read", &id]).ok();
    let found = mailroost.command(&["search", "needle"]).ok();
    let shown_json = mailroost.command(&["read", &id, "--json"]).ok();
    let found_json = mailroost.command(&["search", "needle", "--json"]).ok();

    for run in [&shown, &found, &shown_json, &found_json] {
        assert_harmless(&run.out);
        assert_harmless(&run.err);
    }
    // why: the text around the sequences is still there, so the output was cleaned and not dropped
    for expected in [
        "subject[2J",
        "needle[2J",
        "file[2J",
        "Evil[2J",
        "\nforged line",
    ] {
        assert!(
            shown.out.contains(expected),
            "{expected:?}: {:?}",
            shown.out
        );
    }
    assert!(found.out.contains("subject[2J"), "{:?}", found.out);
    // why: JSON escapes the characters and loses none, so this also shows that the mail had them
    let content = &shown_json.json()["untrusted_content"];
    for value in [
        &content["subject"],
        &content["body"],
        &content["from"][0]["name"],
        &content["attachments"][0]["name"],
    ] {
        assert!(text(value).contains(HOSTILE), "{value}");
    }
}

fn without_untrusted(value: &mut Value) {
    match value {
        Value::Object(fields) => {
            fields.remove("untrusted_content");
            fields.values_mut().for_each(without_untrusted);
        }
        Value::Array(items) => items.iter_mut().for_each(without_untrusted),
        _ => {}
    }
}

#[test]
fn json_has_schema_1_and_nothing_from_a_mail_outside_untrusted_content() {
    let marked = [
        "mark-subject",
        "mark-from-name",
        "mark-from-address",
        "mark-sender",
        "mark-reply-to",
        "mark-to",
        "mark-cc",
        "mark-bcc",
        "mark-message-id",
        "mark-in-reply-to",
        "mark-references",
        "mark-body",
        "mark-file-name",
        "mark-file-type",
        "mark-label",
    ];
    let message = mail(
        "From: mark-from-name <mark-from-address@example.test>\n\
         Sender: mark-sender@example.test\n\
         Reply-To: mark-reply-to@example.test\n\
         To: mark-to@example.test\n\
         Cc: mark-cc@example.test\n\
         Bcc: mark-bcc@example.test\n\
         Message-ID: <mark-message-id@example.test>\n\
         In-Reply-To: <mark-in-reply-to@example.test>\n\
         References: <mark-references@example.test>\n\
         Subject: mark-subject\n",
        "mark-body",
        "mark-file-name.bin",
        "application/mark-file-type",
    )
    .labels(["mark-label"]);
    let (_server, mailroost) = synced(message);
    let id = mailroost.id_of("mark-body");

    let mut read = mailroost.command(&["read", &id, "--json"]).ok().json();
    let mut found = mailroost
        .command(&["search", "mark-body", "--json"])
        .ok()
        .json();

    let inside = read["untrusted_content"].to_string();
    for marker in marked {
        assert!(inside.contains(marker), "{marker} is not shown: {inside}");
    }
    assert_eq!(
        results(&found)[0]["untrusted_content"]["subject"],
        "mark-subject"
    );
    for document in [&mut read, &mut found] {
        assert_eq!(document["schema"], 1);
        without_untrusted(document);
        let outside = document.to_string();
        assert!(!outside.contains("mark-"), "{outside}");
    }
}
