//! `read`: shows a stored message. Nothing connects to the server, so nothing gets marked as read.

use std::io::Write;

use mailroost_daemon::protocol::{BodyState, Person, Request, Response, ShownMessage};

use crate::args::ReadArgs;
use crate::connection::{self, Daemon};
use crate::failure::Failure;
use crate::output;
use crate::terminal;
use crate::{Context, Exit};

pub(crate) fn run(context: &mut Context<'_>, arguments: &ReadArgs) -> Result<Exit, Failure> {
    let request = Request::Read { id: arguments.id };
    let Response::Message(message) = Daemon::connect(context)?.call(&request)? else {
        return Err(connection::unexpected());
    };
    if arguments.json {
        output::json(context.out, &message)?;
    } else {
        print(context.out, &message)?;
    }
    Ok(Exit::Success)
}

/// Everything the program says itself comes before the body, so a body cannot pass for it.
fn print(out: &mut dyn Write, message: &ShownMessage) -> Result<(), Failure> {
    let content = &message.untrusted_content;
    writeln!(
        out,
        "Message {} of {}",
        message.id,
        terminal::line(&message.account)
    )?;
    match message.state {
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
        output::shown_date(message.received.as_deref())
    )?;
    writeln!(out, "Date: {}", output::shown_date(content.date.as_deref()))?;
    let roles = [
        (&content.from, "From"),
        (&content.reply_to, "Reply-To"),
        (&content.to, "To"),
        (&content.cc, "Cc"),
        (&content.bcc, "Bcc"),
    ];
    for (people, title) in roles {
        let people: Vec<String> = people.iter().map(person).collect();
        if !people.is_empty() {
            writeln!(out, "{title}: {}", people.join(", "))?;
        }
    }
    writeln!(out, "Subject: {}", terminal::line(&content.subject))?;
    if !content.labels.is_empty() {
        let labels: Vec<String> = content
            .labels
            .iter()
            .map(|label| terminal::line(label))
            .collect();
        writeln!(out, "Labels: {}", labels.join(", "))?;
    }
    if !content.attachments.is_empty() {
        writeln!(out, "Attachments (listed only, not downloaded):")?;
        for attachment in &content.attachments {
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
    writeln!(out, "{}", terminal::block(&content.body))?;
    Ok(())
}

fn person(address: &Person) -> String {
    let mail = terminal::line(&address.address);
    match address.name.as_deref() {
        Some(name) if !name.is_empty() => format!("{} <{mail}>", terminal::line(name)),
        _ => mail,
    }
}
