//! `folders`: asks the server, so that it works before the first synchronization and never shows a
//! stale list. It stores nothing.

use std::io::Write;

use mailroost_daemon::protocol::{AccountInfo, Folder, FolderRole, Request, Response, SkipReason};

use crate::account::kind_name;
use crate::args::FoldersArgs;
use crate::connection::{self, Daemon};
use crate::failure::{self, Failure};
use crate::terminal;
use crate::{Context, Exit};

pub(crate) fn run(context: &mut Context<'_>, arguments: &FoldersArgs) -> Result<Exit, Failure> {
    let mut daemon = Daemon::connect(context)?;
    daemon.send(&Request::Folders {
        account: arguments.account,
    })?;
    let mut exit = Exit::Success;
    loop {
        match daemon.receive()? {
            Response::Folders { account, folders } => print(context.out, &account, &folders)?,
            Response::AccountFailed { account, failure } => {
                let name = terminal::line(&format!("{} on {}", account.login, account.host));
                if let Failure::Command {
                    exit: failed,
                    message,
                } = failure.into()
                {
                    failure::report(context.err, &format!("{name}: {message}"));
                    exit = exit.worse(failed);
                }
            }
            Response::Done => return Ok(exit),
            _ => return Err(connection::unexpected()),
        }
    }
}

fn print(out: &mut dyn Write, account: &AccountInfo, folders: &[Folder]) -> Result<(), Failure> {
    writeln!(
        out,
        "{} ({}), folders on the server now:",
        terminal::line(&format!("{} on {}", account.login, account.host)),
        kind_name(account.kind)
    )?;
    for folder in folders {
        let state = match folder.skip {
            None => "synchronized",
            Some(SkipReason::Junk) => "skipped: junk mail",
            Some(SkipReason::Trash) => "skipped: trash",
            Some(SkipReason::NotSelectable) => "skipped: the server says it cannot be opened",
            Some(SkipReason::PartOfAllMail) => {
                "not read on its own: its mail comes from the folder with all mail"
            }
        };
        let role = folder
            .role
            .map_or_else(String::new, |role| format!(" [{}]", role_name(role)));
        writeln!(out, "  {}{role} - {state}", terminal::line(&folder.name))?;
    }
    Ok(())
}

fn role_name(role: FolderRole) -> &'static str {
    match role {
        FolderRole::All => "all mail",
        FolderRole::Archive => "archive",
        FolderRole::Drafts => "drafts",
        FolderRole::Flagged => "flagged",
        FolderRole::Important => "important",
        FolderRole::Inbox => "inbox",
        FolderRole::Junk => "junk",
        FolderRole::Sent => "sent",
        FolderRole::Trash => "trash",
    }
}
