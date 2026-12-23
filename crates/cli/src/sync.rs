//! `sync`: progress on the error stream, a summary for each account on the output.

use std::io::{self, Write};

use mailroost_core::db::Database;
use mailroost_core::db::accounts::{Account, AccountKind, SyncLimit};
use mailroost_core::sync::{
    Held, HoldReason, Progress, SkipReason, SyncError, SyncOptions, SyncSummary, sync_account,
};

use crate::account::{connect, runtime, server, stored_password};
use crate::args::SyncArgs;
use crate::failure::{self, Failure};
use crate::terminal;
use crate::{Context, Exit};

const PROGRESS_LINES: u64 = 20;
const PROGRESS_STEP: u64 = 50;

pub(crate) fn run(context: &mut Context<'_>, arguments: &SyncArgs) -> Result<Exit, Failure> {
    let options = SyncOptions {
        limit: limit(arguments),
        allow_mass_delete: arguments.allow_mass_delete,
    };
    let mut database = crate::open(context)?;
    let mut exit = Exit::Success;
    for account in crate::all_accounts(&database)? {
        let name = terminal::line(&format!("{} on {}", account.login, account.host));
        // why: the synchronization goes on when nobody reads its progress
        let _ = writeln!(context.err, "Synchronizing {name}");
        match account_run(context, &mut database, &account, &options) {
            Ok(summary) => {
                exit = exit.worse(outcome(&summary));
                if let Err(error) = print(context.out, &name, account.kind, &summary)
                    && error.kind() != io::ErrorKind::BrokenPipe
                {
                    return Err(error.into());
                }
            }
            Err(Failure::Command {
                exit: failed,
                message,
            }) => {
                failure::report(context.err, &format!("{name}: {message}"));
                exit = exit.worse(failed);
            }
            Err(error) => return Err(error),
        }
    }
    Ok(exit)
}

fn limit(arguments: &SyncArgs) -> Option<SyncLimit> {
    if let Some(count) = arguments.limit {
        Some(SyncLimit::Newest(count))
    } else if let Some(date) = arguments.since {
        Some(SyncLimit::Since(date))
    } else {
        arguments.full.then_some(SyncLimit::Full)
    }
}

fn account_run(
    context: &mut Context<'_>,
    database: &mut Database,
    account: &Account,
    options: &SyncOptions,
) -> Result<SyncSummary, Failure> {
    let password = stored_password(context, account)?;
    let server = server(context, &account.host, account.port);
    let connect = async || connect(&server, &account.login, &password).await;
    let err = &mut *context.err;
    let mut handled = None;
    let mut next_line = 0;
    let mut reconnecting = false;
    let progress = |progress| {
        let line = match progress {
            Progress::Listing { folder } => {
                Some(format!("reading folder {}", terminal::line(&folder)))
            }
            Progress::Queued { total } => {
                handled = Some((0, total));
                Some(format!("messages to download: {total}"))
            }
            Progress::Downloaded { done, total } => {
                handled = Some((done, total));
                (done >= next_line || done == total).then(|| {
                    next_line = done + (total / PROGRESS_LINES).max(PROGRESS_STEP);
                    format!("downloaded {done} of {total}")
                })
            }
            // why: halving a failing batch reconnects many times in a row, and once says it
            Progress::Reconnecting => (!reconnecting).then(|| "connecting again".to_owned()),
        };
        if let Some(line) = line {
            reconnecting = line == "connecting again";
            // why: a failed write of a progress line must not stop the download
            let _ = writeln!(err, "  {line}");
        }
    };
    let result = runtime()?.block_on(sync_account(
        database,
        account.row_id,
        connect,
        options,
        progress,
    ));
    result.map_err(|error: SyncError| {
        if let Some((done, total)) = handled {
            let _ = writeln!(
                context.err,
                "  stopped after {done} of {total} queued messages; what was stored is kept"
            );
        }
        error.into()
    })
}

fn outcome(summary: &SyncSummary) -> Exit {
    let incomplete = summary.failed > 0
        || summary.left > 0
        || !summary.unopened_folders.is_empty()
        || !summary.changed_folders.is_empty();
    if incomplete {
        Exit::Partial
    } else if summary.held.is_empty() {
        Exit::Success
    } else {
        Exit::Held
    }
}

fn print(
    out: &mut dyn Write,
    name: &str,
    kind: AccountKind,
    summary: &SyncSummary,
) -> io::Result<()> {
    writeln!(
        out,
        "{name}: {} downloaded, {} updated, {} removed",
        summary.downloaded, summary.updated, summary.removed
    )?;
    let counts = [
        ("downloaded but not readable in full", summary.partial),
        ("positions linked to mail already stored", summary.linked),
        ("queued but no longer on the server", summary.gone),
        ("could not be downloaded in this run", summary.failed),
        ("still waiting, run sync again", summary.left),
        ("stored but not checked for new flags", summary.unchecked),
    ];
    for (meaning, count) in counts {
        if count > 0 {
            writeln!(out, "  {meaning}: {count}")?;
        }
    }
    if summary.failed_total > 0 {
        writeln!(
            out,
            "  given up and missing here: {}. To try them again, run sync with --limit, --since \
             or --full; the one you use is remembered for later runs.",
            summary.failed_total
        )?;
    }
    for (folder, reason) in &summary.skipped_folders {
        let why = match reason {
            SkipReason::Junk => "junk mail",
            SkipReason::Trash => "trash",
            SkipReason::NotSelectable => "it cannot be opened",
            SkipReason::PartOfAllMail => "its mail comes from the folder with all mail",
        };
        writeln!(out, "  skipped folder {}: {why}", terminal::line(folder))?;
    }
    let folders = [
        (
            &summary.removed_folders,
            "removed, as it is gone from the server",
        ),
        (
            &summary.rebuilt_folders,
            "was renumbered by the server and read again",
        ),
        (
            &summary.changed_folders,
            "was renumbered during the run; run sync again",
        ),
        (&summary.unopened_folders, "could not be opened"),
    ];
    for (names, meaning) in folders {
        for folder in names {
            writeln!(out, "  folder {} {meaning}", terminal::line(folder))?;
        }
    }
    held(out, kind, &summary.held)
}

fn held(out: &mut dyn Write, kind: AccountKind, held: &[Held]) -> io::Result<()> {
    if held.is_empty() {
        return Ok(());
    }
    writeln!(
        out,
        "  Some mail is gone from the server, or seems to be, and its local copies were KEPT:"
    )?;
    for held in held {
        let why = match held.reason {
            HoldReason::EmptyList => {
                "the server listed nothing. An empty answer can also be a fault of the server, so \
                 check the mailbox there first"
            }
            HoldReason::TooMany => "this is too many to remove without your consent",
            HoldReason::IncompleteList => {
                "the server's list was shorter than it said, or a message on it could not be \
                 identified; run sync again"
            }
            HoldReason::DownloadPending => {
                "messages that may replace them are still waiting; run sync again"
            }
            HoldReason::DownloadFailed => {
                "some messages that should replace them could not be downloaded"
            }
        };
        writeln!(
            out,
            "    {} (messages kept: {}), because {why}.",
            terminal::line(&held.folder),
            held.messages
        )?;
    }
    if kind == AccountKind::Imap {
        writeln!(
            out,
            "  A folder renamed on the server looks like this too: its mail is downloaded again \
             under the new name, and what is kept are the copies under the old name."
        )?;
    }
    if held.iter().any(|held| held.reason.can_be_allowed()) {
        writeln!(
            out,
            "  To delete the local copies for good, run `mailroost sync --allow-mass-delete`. It \
             applies to every folder of every account. Nothing changes on the server."
        )?;
    }
    Ok(())
}
