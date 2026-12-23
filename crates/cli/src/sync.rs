//! `sync`: progress on the error stream, a summary for each account on the output.

use std::collections::BTreeMap;
use std::io::{self, Write};

use mailroost_core::db::accounts;
use mailroost_daemon::protocol::{
    AccountKind, Held, HoldReason, Progress, Request, Response, SkipReason, SyncLimit, SyncSummary,
};

use crate::args::SyncArgs;
use crate::connection::{self, Daemon};
use crate::failure::{self, Failure};
use crate::terminal;
use crate::{Context, Exit};

const PROGRESS_LINES: u64 = 20;
const PROGRESS_STEP: u64 = 50;

pub(crate) fn run(context: &mut Context<'_>, arguments: &SyncArgs) -> Result<Exit, Failure> {
    let request = Request::Sync {
        account: arguments.account,
        limit: limit(arguments),
        allow_mass_delete: arguments.allow_mass_delete,
    };
    let mut daemon = Daemon::connect(context)?;
    daemon.send(&request)?;
    let mut exit = Exit::Success;
    // why: the accounts whose runs are under way, each between its start and its outcome
    let mut running: BTreeMap<i64, Running> = BTreeMap::new();
    loop {
        let response = match daemon.receive() {
            Ok(response) => response,
            Err(error) => {
                for run in running.values() {
                    run.shown.stopped(context.err, &run.label);
                }
                return Err(error);
            }
        };
        match response {
            Response::SyncStarted { account, several } => {
                let number = account.number();
                let name = terminal::line(&format!("{} on {}", account.login, account.host));
                let label = label(number, several);
                let suffix = if several {
                    format!(" [{number}]")
                } else {
                    String::new()
                };
                // why: the synchronization goes on when nobody reads its progress
                let _ = writeln!(context.err, "Synchronizing {name}{suffix}");
                let run = Running {
                    name,
                    label,
                    kind: account.kind,
                    shown: Shown::default(),
                };
                running.insert(number, run);
            }
            Response::SyncWaiting { account, several } => {
                let _ = writeln!(
                    context.err,
                    "  {}waiting for a synchronization that is under way",
                    label(account, several)
                );
            }
            Response::SyncProgress { account, progress } => {
                if let Some(run) = running.get_mut(&account) {
                    run.shown.progress(context.err, &run.label, progress);
                }
            }
            Response::SyncFinished { account, summary } => {
                let Some(run) = running.remove(&account) else {
                    return Err(connection::unexpected());
                };
                exit = exit.worse(outcome(&summary));
                let chosen = arguments.account;
                if let Err(error) = print(context.out, &run.name, run.kind, chosen, &summary)
                    && error.kind() != io::ErrorKind::BrokenPipe
                {
                    return Err(error.into());
                }
            }
            Response::AccountFailed { account, failure } => {
                let Some(run) = running.remove(&account.number()) else {
                    return Err(connection::unexpected());
                };
                run.shown.stopped(context.err, &run.label);
                if let Failure::Command {
                    exit: failed,
                    message,
                } = failure.into()
                {
                    let (label, name) = (&run.label, &run.name);
                    failure::report(context.err, &format!("{label}{name}: {message}"));
                    exit = exit.worse(failed);
                }
            }
            Response::Done => {
                // why: an account that was started and has no outcome was not synchronized
                return if running.is_empty() {
                    Ok(exit)
                } else {
                    Err(Failure::new(
                        Exit::Failure,
                        "the synchronization was stopped before it finished",
                    ))
                };
            }
            _ => return Err(connection::unexpected()),
        }
    }
}

fn limit(arguments: &SyncArgs) -> Option<SyncLimit> {
    let limit = if let Some(count) = arguments.limit {
        Some(accounts::SyncLimit::Newest(count))
    } else if let Some(date) = arguments.since {
        Some(accounts::SyncLimit::Since(date))
    } else {
        arguments.full.then_some(accounts::SyncLimit::Full)
    };
    limit.map(SyncLimit::from)
}

/// The run of one account that is under way.
struct Running {
    name: String,
    /// What each of its progress lines starts with.
    label: String,
    kind: AccountKind,
    shown: Shown,
}

/// Empty for the only account of a run, whose lines need no telling apart.
fn label(account: i64, several: bool) -> String {
    if several {
        format!("[{account}] ")
    } else {
        String::new()
    }
}

/// What the progress lines of one account have said so far.
#[derive(Default)]
struct Shown {
    handled: Option<(u64, u64)>,
    next_line: u64,
    reconnecting: bool,
}

impl Shown {
    fn progress(&mut self, err: &mut dyn Write, label: &str, progress: Progress) {
        let line = match progress {
            Progress::Listing { folder } => {
                Some(format!("reading folder {}", terminal::line(&folder)))
            }
            Progress::Queued { total } => {
                self.handled = Some((0, total));
                Some(format!("messages to download: {total}"))
            }
            Progress::Downloaded { done, total } => {
                self.handled = Some((done, total));
                (done >= self.next_line || done == total).then(|| {
                    self.next_line = done + (total / PROGRESS_LINES).max(PROGRESS_STEP);
                    format!("downloaded {done} of {total}")
                })
            }
            // why: halving a failing batch reconnects many times in a row, and once says it
            Progress::Reconnecting => (!self.reconnecting).then(|| "connecting again".to_owned()),
        };
        if let Some(line) = line {
            self.reconnecting = line == "connecting again";
            // why: a failed write of a progress line must not stop the download
            let _ = writeln!(err, "  {label}{line}");
        }
    }

    fn stopped(&self, err: &mut dyn Write, label: &str) {
        if let Some((done, total)) = self.handled {
            let _ = writeln!(
                err,
                "  {label}stopped after {done} of {total} queued messages; what was stored is kept"
            );
        }
    }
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
    chosen: Option<i64>,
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
    held(out, kind, chosen, &summary.held)
}

/// `chosen` is the account the user named with `--account`.
fn held(
    out: &mut dyn Write,
    kind: AccountKind,
    chosen: Option<i64>,
    held: &[Held],
) -> io::Result<()> {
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
        let (named, scope) = match chosen {
            Some(number) => (format!(" --account {number}"), "that account"),
            None => (String::new(), "every account"),
        };
        writeln!(
            out,
            "  To delete the local copies for good, run `mailroost sync{named} \
             --allow-mass-delete`. It applies to every folder of {scope}. Nothing changes on the \
             server."
        )?;
    }
    Ok(())
}
