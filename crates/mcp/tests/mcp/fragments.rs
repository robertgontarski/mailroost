//! Results longer than one answer: the parts, joined as the tools describe, are the original.

use std::fmt::Write as _;

use mailroost_testkit::{FakeServer, Message};
use serde_json::{Map, Value, json};

use crate::rig::{Daemon, LIMIT, Mcp, inbox};

fn text(value: &Value) -> &str {
    value.as_str().expect("a string")
}

fn empty(value: &Value) -> bool {
    value.is_null() || value == "" || value == &json!([])
}

/// The rest of an entry that the part before ended in.
fn join_entry(whole: &mut Value, rest: &Value) {
    let Some(rest) = rest.as_object() else {
        let joined = format!("{}{}", text(whole), text(rest));
        *whole = Value::String(joined);
        return;
    };
    let whole = whole.as_object_mut().expect("an entry");
    for (name, value) in rest {
        match whole.get_mut(name) {
            None => {
                whole.insert(name.clone(), value.clone());
            }
            Some(start) if start.is_string() && value.is_string() => {
                *start = Value::String(format!("{}{}", text(start), text(value)));
            }
            Some(start) => assert_eq!(start, value, "{name} was given twice"),
        }
    }
}

/// Adds the content of one part of a message to what came before.
fn join(content: &mut Map<String, Value>, part: &Value) {
    let continued = part.get("continued").and_then(Value::as_str);
    for (name, value) in part["untrusted_content"].as_object().expect("content") {
        let Some(start) = content.get_mut(name) else {
            content.insert(name.clone(), value.clone());
            continue;
        };
        if continued != Some(name) {
            // why: an empty value can be on two parts, anything else must not be
            assert!(empty(value) && empty(start), "{name} was given twice");
            continue;
        }
        if let (Some(start), Some(value)) = (start.as_array_mut(), value.as_array()) {
            let mut rest = value.iter();
            if part.get("continued_entry") == Some(&Value::Bool(true)) {
                let last = start.last_mut().expect("an entry to go on with");
                join_entry(last, rest.next().expect("the rest of the entry"));
            }
            start.extend(rest.cloned());
        } else {
            *start = Value::String(format!("{}{}", text(start), text(value)));
        }
    }
}

#[track_caller]
fn assert_same(joined: &Map<String, Value>, whole: &Value) {
    let whole = whole["untrusted_content"].as_object().expect("content");
    let names: Vec<&String> = joined.keys().collect();
    assert_eq!(names, whole.keys().collect::<Vec<_>>());
    for (name, value) in whole {
        // why: not `assert_eq!`, which would print hundreds of thousands of characters
        assert!(
            joined[name] == *value,
            "{name}: {} characters instead of {}",
            joined[name].to_string().len(),
            value.to_string().len()
        );
    }
}

fn read_in_parts(mcp: &mut Mcp, daemon: &Daemon, id: i64) -> usize {
    let parts = mcp.parts("read_message", &json!({"id": id}));
    let whole = daemon.whole(id);
    let mut content = Map::new();
    for part in &parts {
        for name in ["id", "received", "size", "state"] {
            assert_eq!(part[name], whole[name], "{name}");
        }
        join(&mut content, part);
    }
    assert_same(&content, &whole);
    parts.len()
}

/// Lines of multi-byte characters, quotes, backslashes and control characters, none of them alike.
fn difficult_body(lines: usize) -> String {
    (0..lines).fold(String::new(), |mut body, line| {
        let _ = writeln!(
            body,
            "{line} zażółć 🦀 \"quoted\" \\back\\ \t \u{1}\u{1b}\u{7f} \u{202e}end"
        );
        body
    })
}

#[test]
fn a_long_body_is_read_in_parts_to_the_end() {
    let body = difficult_body(4000);
    assert!(body.chars().count() > 3 * LIMIT);
    let server = FakeServer::start(inbox([Message::plain("long", &body)]));
    let daemon = Daemon::open(&server);
    let id = daemon.id_of("long");
    let stored = daemon.whole(id);
    let stored = text(&stored["untrusted_content"]["body"]).replace("\r\n", "\n");
    assert_eq!(stored.trim_end(), body.trim_end());
    let mut mcp = Mcp::connect(&daemon);

    let parts = read_in_parts(&mut mcp, &daemon, id);

    assert!(parts > 3, "{parts}");
    mcp.close();
}

#[test]
fn very_many_recipients_and_values_longer_than_a_part_are_read_to_the_end() {
    let many = |field: &str, count: usize| {
        (0..count)
            .map(|n| format!("\"Person {n} żółć\" <{field}{n}@example.test>"))
            .collect::<Vec<_>>()
            .join(",\n ")
    };
    let endless = "ę\\\"".repeat(8_000);
    let name = "n".repeat(50_000);
    let message = Message::new(format!(
        "From: sender@example.test\n\
         Reply-To: \"{endless}\" <long@example.test>\n\
         To: {}\n\
         Cc: {}\n\
         Bcc: {}\n\
         Subject: crowd {}\n\
         MIME-Version: 1.0\n\
         Content-Type: multipart/mixed; boundary=edge\n\
         \n\
         --edge\n\
         Content-Type: text/plain; charset=utf-8\n\
         \n\
         short body\n\
         --edge\n\
         Content-Type: application/pdf\n\
         Content-Disposition: attachment; filename=\"{name}.pdf\"\n\
         \n\
         data\n\
         --edge--\n",
        many("to", 1300),
        many("cc", 1300),
        many("bcc", 1300),
        "s".repeat(45_000),
    ));
    let server = FakeServer::start(inbox([message]));
    let daemon = Daemon::open(&server);
    let id = daemon.id_of("crowd");
    let stored = daemon.whole(id);
    let content = &stored["untrusted_content"];
    for field in ["to", "cc", "bcc"] {
        let people = content[field].as_array().expect("people");
        assert_eq!(people.len(), 1300, "{field}");
    }
    assert!(text(&content["reply_to"][0]["name"]).chars().count() > 2000);
    assert!(text(&content["attachments"][0]["name"]).len() > LIMIT);
    let mut mcp = Mcp::connect(&daemon);

    let parts = read_in_parts(&mut mcp, &daemon, id);

    assert!(parts > 6, "{parts}");
    mcp.close();
}

#[test]
fn a_thread_longer_than_one_answer_is_read_to_the_end_in_order() {
    let reply = |n: u32, body: &str| {
        Message::new(format!(
            "From: sender@example.test\n\
             Subject: talk {n}\n\
             Message-ID: <{n}@example.test>\n\
             References: <1@example.test>\n\
             \n\
             {body}\n"
        ))
        .received_on(2026, 1, n)
    };
    let messages = (1..=28).map(|n| match n {
        14 => reply(n, &difficult_body(2000)),
        _ => reply(n, &difficult_body(n as usize * 3)),
    });
    let server = FakeServer::start(inbox(messages));
    let daemon = Daemon::open(&server);
    let ids: Vec<i64> = (1..=28)
        .map(|n| daemon.id_of(&format!("\"talk {n}\"")))
        .collect();
    let mut mcp = Mcp::connect(&daemon);

    let parts = mcp.parts("read_thread", &json!({"id": ids[20]}));

    let mut joined: Vec<(Value, Value, Map<String, Value>)> = Vec::new();
    for part in &parts {
        assert_eq!(part["message_count"], 28);
        assert_eq!(part["truncated"], false);
        for entry in part["messages"].as_array().expect("messages") {
            if joined.last().is_none_or(|(id, _, _)| *id != entry["id"]) {
                joined.push((entry["id"].clone(), entry["position"].clone(), Map::new()));
            }
            join(&mut joined.last_mut().expect("a message").2, entry);
        }
    }
    assert!(parts.len() > 3, "{}", parts.len());
    assert_eq!(joined.len(), 28);
    for (index, (id, position, content)) in joined.iter().enumerate() {
        assert_eq!(*id, ids[index]);
        assert_eq!(*position, index + 1);
        assert_same(content, &daemon.whole(ids[index]));
    }
    mcp.close();
}

#[test]
fn many_found_messages_come_in_parts_each_of_them_once() {
    let subject = "é\\\"".repeat(400);
    let messages = (0..90).map(|n| Message::plain(&format!("{n} {subject}"), "weekly"));
    let server = FakeServer::start(inbox(messages));
    let daemon = Daemon::open(&server);
    let mut mcp = Mcp::connect(&daemon);

    let parts = mcp.parts("search_messages", &json!({"text": "weekly", "max": 80}));

    let results: Vec<&Value> = parts
        .iter()
        .flat_map(|part| part["results"].as_array().expect("results"))
        .collect();
    let mut ids: Vec<i64> = results
        .iter()
        .map(|result| result["id"].as_i64().expect("a number"))
        .collect();
    ids.sort_unstable();
    ids.dedup();
    assert!(parts.len() > 1);
    assert_eq!((results.len(), ids.len()), (80, 80));
    for part in &parts {
        assert_eq!(part["truncated"], true);
    }
    for result in results {
        assert_eq!(result["cut"], json!(["subject"]));
        assert_eq!(
            text(&result["untrusted_content"]["subject"])
                .chars()
                .count(),
            500
        );
    }
    mcp.close();
}
