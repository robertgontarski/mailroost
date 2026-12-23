//! `search`: what the daemon finds in the stored mail.

use mailroost_daemon::protocol::{AccountChoice, Request, Response, SearchResults};

use crate::args::SearchArgs;
use crate::connection::{self, Daemon};
use crate::failure::Failure;
use crate::output;
use crate::terminal;
use crate::{Context, Exit};

pub(crate) fn run(context: &mut Context<'_>, arguments: &SearchArgs) -> Result<Exit, Failure> {
    let request = Request::Search {
        account: arguments.account.map(AccountChoice::Number),
        text: arguments.text.clone().unwrap_or_default(),
        from: arguments.from.clone(),
        max: arguments.max.map(|max| max.get()),
    };
    let Response::Found(results) = Daemon::connect(context)?.call(&request)? else {
        return Err(connection::unexpected());
    };
    if arguments.json {
        output::json(context.out, &results)?;
    } else {
        print(context, &results)?;
    }
    Ok(Exit::Success)
}

fn print(context: &mut Context<'_>, results: &SearchResults) -> Result<(), Failure> {
    for hit in &results.results {
        writeln!(
            context.out,
            "{}  {}  {}{}",
            hit.id,
            output::shown_date(hit.date.as_deref()),
            terminal::line(&hit.account),
            if hit.seen { "" } else { "  unread" },
        )?;
        writeln!(
            context.out,
            "    From: {}",
            terminal::line(&hit.untrusted_content.sender)
        )?;
        writeln!(
            context.out,
            "    Subject: {}",
            terminal::line(&hit.untrusted_content.subject)
        )?;
    }
    if results.results.is_empty() {
        writeln!(context.err, "No messages found.")?;
    } else if results.truncated {
        context.out.flush()?;
        writeln!(
            context.err,
            "There are more results; --max shows more of them."
        )?;
    }
    Ok(())
}
