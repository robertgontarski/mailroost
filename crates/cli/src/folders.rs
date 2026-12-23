//! `folders`: asks the server, so that it works before the first synchronization and never shows a
//! stale list. It stores nothing.

use std::io::Write;

use mailroost_core::db::accounts::Account;
use mailroost_core::db::mailboxes::MailboxRole;
use mailroost_core::imap::{ImapError, ListedMailbox, MailSource as _};
use mailroost_core::sync::{SkipReason, classify};

use crate::account::{connect, kind_name, runtime, server, stored_password};
use crate::failure::{self, Failure};
use crate::terminal;
use crate::{Context, Exit};

pub(crate) fn run(context: &mut Context<'_>) -> Result<Exit, Failure> {
    let database = crate::open(context)?;
    let mut exit = Exit::Success;
    for account in crate::all_accounts(&database)? {
        let name = terminal::line(&format!("{} on {}", account.login, account.host));
        match list(context, &account) {
            Ok(folders) => print(context.out, &name, &account, &folders)?,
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

fn list(context: &Context<'_>, account: &Account) -> Result<Vec<ListedMailbox>, Failure> {
    let password = stored_password(context, account)?;
    let server = server(context, &account.host, account.port);
    let folders = runtime()?.block_on(async {
        let mut source = connect(&server, &account.login, &password).await?;
        let folders = source.list().await?;
        // why: the list is complete, so a failed goodbye changes nothing
        let _ = source.logout().await;
        Ok::<_, ImapError>(folders)
    })?;
    Ok(folders)
}

fn print(
    out: &mut dyn Write,
    name: &str,
    account: &Account,
    listed: &[ListedMailbox],
) -> Result<(), Failure> {
    writeln!(
        out,
        "{name} ({}), folders on the server now:",
        kind_name(account.kind)
    )?;
    for folder in classify(account.kind, listed) {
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
            .listing
            .role
            .map_or_else(String::new, |role| format!(" [{}]", role_name(role)));
        writeln!(
            out,
            "  {}{role} - {state}",
            terminal::line(&folder.listing.name)
        )?;
    }
    Ok(())
}

fn role_name(role: MailboxRole) -> &'static str {
    match role {
        MailboxRole::All => "all mail",
        MailboxRole::Archive => "archive",
        MailboxRole::Drafts => "drafts",
        MailboxRole::Flagged => "flagged",
        MailboxRole::Important => "important",
        MailboxRole::Inbox => "inbox",
        MailboxRole::Junk => "junk",
        MailboxRole::Sent => "sent",
        MailboxRole::Trash => "trash",
    }
}
