//! `read`: shows a stored message. It does not connect, so nothing gets marked as read.

use std::io::Write;

use mailroost_core::db::accounts;
use mailroost_core::db::messages::{self, Address, AddressRole, BodyState, Message, MessageId};
use serde::Serialize;

use crate::args::ReadArgs;
use crate::failure::Failure;
use crate::output::{self, SCHEMA};
use crate::terminal;
use crate::{Context, Exit};

#[derive(Serialize)]
struct Shown<'a> {
    schema: u32,
    id: i64,
    account: &'a str,
    received: Option<String>,
    size: u64,
    state: &'static str,
    untrusted_content: Untrusted<'a>,
}

#[derive(Serialize)]
struct Untrusted<'a> {
    subject: &'a str,
    date: Option<String>,
    from: Vec<Person<'a>>,
    sender: Vec<Person<'a>>,
    reply_to: Vec<Person<'a>>,
    to: Vec<Person<'a>>,
    cc: Vec<Person<'a>>,
    bcc: Vec<Person<'a>>,
    message_id: Option<&'a str>,
    in_reply_to: Option<&'a str>,
    references: Option<&'a str>,
    labels: Vec<&'a str>,
    attachments: Vec<File<'a>>,
    body: &'a str,
}

#[derive(Serialize)]
struct Person<'a> {
    name: Option<&'a str>,
    address: &'a str,
}

#[derive(Serialize)]
struct File<'a> {
    part: &'a str,
    name: Option<&'a str>,
    #[serde(rename = "type")]
    mime_type: &'a str,
    size: Option<u64>,
}

pub(crate) fn run(context: &mut Context<'_>, arguments: &ReadArgs) -> Result<Exit, Failure> {
    let database = crate::open(context)?;
    let id = arguments.id;
    let Some(message) = messages::read(database.connection(), MessageId(id))? else {
        return Err(Failure::new(
            Exit::NotFound,
            format!("there is no message with id {id}"),
        ));
    };
    let login = accounts::list(database.connection())?
        .into_iter()
        .find(|account| account.row_id == message.account)
        .map(|account| account.login)
        .unwrap_or_default();
    if arguments.json {
        output::json(context.out, &shown(id, &login, &message))?;
    } else {
        print(context.out, id, &login, &message)?;
    }
    Ok(Exit::Success)
}

fn addresses(message: &Message, role: AddressRole) -> &[Address] {
    message.addresses.get(&role).map_or(&[], Vec::as_slice)
}

fn shown<'a>(id: i64, login: &'a str, message: &'a Message) -> Shown<'a> {
    let people = |role| {
        addresses(message, role)
            .iter()
            .map(|address| Person {
                name: address.name.as_deref(),
                address: &address.address,
            })
            .collect()
    };
    Shown {
        schema: SCHEMA,
        id,
        account: login,
        received: output::json_date(message.internal_date),
        size: message.size,
        state: match message.body_state {
            BodyState::Complete => "complete",
            BodyState::Partial => "partial",
            BodyState::NotDownloaded => "not_downloaded",
        },
        untrusted_content: Untrusted {
            subject: &message.text.subject,
            date: output::json_date(message.sent_date),
            from: people(AddressRole::From),
            sender: people(AddressRole::Sender),
            reply_to: people(AddressRole::ReplyTo),
            to: people(AddressRole::To),
            cc: people(AddressRole::Cc),
            bcc: people(AddressRole::Bcc),
            message_id: message.message_id.as_deref(),
            in_reply_to: message.in_reply_to.as_deref(),
            references: message.references.as_deref(),
            labels: message.labels.iter().map(String::as_str).collect(),
            attachments: message
                .attachments
                .iter()
                .map(|attachment| File {
                    part: &attachment.part_number,
                    name: attachment.name.as_deref(),
                    mime_type: &attachment.mime_type,
                    size: attachment.size,
                })
                .collect(),
            body: &message.text.body,
        },
    }
}

/// Everything the program says itself comes before the body, so a body cannot pass for it.
fn print(out: &mut dyn Write, id: i64, login: &str, message: &Message) -> Result<(), Failure> {
    writeln!(out, "Message {id} of {}", terminal::line(login))?;
    match message.body_state {
        BodyState::Complete => {}
        BodyState::Partial => writeln!(
            out,
            "INCOMPLETE: some of this message could not be read, so text or attachments may be \
             missing."
        )?,
        BodyState::NotDownloaded => writeln!(
            out,
            "NOT DOWNLOADED: the content of this message is not stored here."
        )?,
    }
    writeln!(
        out,
        "Received: {}",
        output::shown_date(message.internal_date)
    )?;
    writeln!(out, "Date: {}", output::shown_date(message.sent_date))?;
    let roles = [
        (AddressRole::From, "From"),
        (AddressRole::ReplyTo, "Reply-To"),
        (AddressRole::To, "To"),
        (AddressRole::Cc, "Cc"),
        (AddressRole::Bcc, "Bcc"),
    ];
    for (role, title) in roles {
        let people: Vec<String> = addresses(message, role).iter().map(person).collect();
        if !people.is_empty() {
            writeln!(out, "{title}: {}", people.join(", "))?;
        }
    }
    writeln!(out, "Subject: {}", terminal::line(&message.text.subject))?;
    if !message.labels.is_empty() {
        let labels: Vec<String> = message
            .labels
            .iter()
            .map(|label| terminal::line(label))
            .collect();
        writeln!(out, "Labels: {}", labels.join(", "))?;
    }
    if !message.attachments.is_empty() {
        writeln!(out, "Attachments (listed only, not downloaded):")?;
        for attachment in &message.attachments {
            let name = attachment
                .name
                .as_deref()
                .map_or_else(|| "(no name)".to_owned(), terminal::line);
            let size = attachment
                .size
                .map_or_else(String::new, |size| format!(", {size} bytes as sent"));
            writeln!(
                out,
                "  - {name} ({}{size})",
                terminal::line(&attachment.mime_type)
            )?;
        }
    }
    writeln!(out)?;
    writeln!(out, "{}", terminal::block(&message.text.body))?;
    Ok(())
}

fn person(address: &Address) -> String {
    let mail = terminal::line(&address.address);
    match address.name.as_deref() {
        Some(name) if !name.is_empty() => format!("{} <{mail}>", terminal::line(name)),
        _ => mail,
    }
}
