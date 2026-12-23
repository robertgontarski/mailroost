//! `search`: reads the database only.

use std::io::Write;

use mailroost_core::search::{Hit, Results, SearchOutcome, SearchRequest, search};
use serde::Serialize;

use crate::args::SearchArgs;
use crate::failure::Failure;
use crate::output::{self, SCHEMA};
use crate::terminal;
use crate::{Context, Exit};

#[derive(Serialize)]
struct Found<'a> {
    schema: u32,
    truncated: bool,
    results: Vec<Entry<'a>>,
}

#[derive(Serialize)]
struct Entry<'a> {
    id: i64,
    date: Option<String>,
    account: &'a str,
    seen: bool,
    untrusted_content: Untrusted<'a>,
}

#[derive(Serialize)]
struct Untrusted<'a> {
    sender: &'a str,
    subject: &'a str,
}

pub(crate) fn run(context: &mut Context<'_>, arguments: &SearchArgs) -> Result<Exit, Failure> {
    let database = crate::open(context)?;
    crate::all_accounts(&database)?;
    let request = SearchRequest {
        text: arguments.text.as_deref().unwrap_or_default(),
        from: arguments.from.as_deref(),
        max: arguments.max.unwrap_or_default(),
    };
    let results = match search(database.connection(), &request)? {
        SearchOutcome::Found(results) => results,
        SearchOutcome::NothingAsked => {
            return Err(Failure::new(Exit::Usage, "give a text to find or --from"));
        }
        SearchOutcome::NoWords => {
            return Err(Failure::new(
                Exit::Usage,
                "the text has no letter or digit, so there is no word to find",
            ));
        }
    };
    if arguments.json {
        json(context.out, &results)?;
    } else {
        print(context, &results)?;
    }
    Ok(Exit::Success)
}

fn json(out: &mut dyn Write, results: &Results) -> Result<(), Failure> {
    let found = Found {
        schema: SCHEMA,
        truncated: results.truncated,
        results: results.hits.iter().map(result).collect(),
    };
    output::json(out, &found)
}

fn result(hit: &Hit) -> Entry<'_> {
    Entry {
        id: hit.id.0,
        date: output::json_date(hit.date),
        account: &hit.account_login,
        seen: hit.seen,
        untrusted_content: Untrusted {
            sender: &hit.sender,
            subject: &hit.subject,
        },
    }
}

fn print(context: &mut Context<'_>, results: &Results) -> Result<(), Failure> {
    for hit in &results.hits {
        writeln!(
            context.out,
            "{}  {}  {}{}",
            hit.id.0,
            output::shown_date(hit.date),
            terminal::line(&hit.account_login),
            if hit.seen { "" } else { "  unread" },
        )?;
        writeln!(context.out, "    From: {}", terminal::line(&hit.sender))?;
        writeln!(context.out, "    Subject: {}", terminal::line(&hit.subject))?;
    }
    if results.hits.is_empty() {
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
