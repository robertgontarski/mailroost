//! `account add`, `account list` and `account agent-access`.

use std::num::NonZeroU16;

use mailroost_core::imap::ServerConfig;
use mailroost_daemon::protocol::{
    AccessLevel, AccountInfo, AccountKind, Password, Request, Response, SCHEMA,
};
use serde::Serialize;

use crate::args::{Access, AddArgs, AgentAccessArgs, ListArgs, Switch};
use crate::connection::{self, Daemon};
use crate::failure::Failure;
use crate::output;
use crate::terminal;
use crate::{Context, Exit};

pub(crate) fn add(context: &mut Context<'_>, arguments: AddArgs) -> Result<Exit, Failure> {
    let interactive = context.input.interactive();
    // why: with piped input a missing host would take the line that holds the password, and errors
    // repeat the host
    if !interactive && (arguments.host.is_none() || arguments.login.is_none()) {
        return Err(Failure::new(
            Exit::Usage,
            "--host and --login are required when standard input is not a terminal",
        ));
    }
    let host = match arguments.host {
        Some(host) => host,
        None => ask(context, "IMAP server: ")?,
    };
    let port = match arguments.port {
        Some(port) => port,
        None if interactive => ask_port(context)?,
        None => ServerConfig::DEFAULT_PORT,
    };
    let login = match arguments.login {
        Some(login) => login,
        None => ask(context, "Login: ")?,
    };
    let (host, login) = (host.trim().to_owned(), login.trim().to_owned());
    if host.is_empty() || login.is_empty() {
        return Err(Failure::new(
            Exit::Usage,
            "the server and the login cannot be empty",
        ));
    }

    // why: a missing daemon or an account that is there already is told before a password is typed.
    // The connection is not kept, as the daemon closes one that waits for a person too long
    let check = Request::AccountCheck {
        host: host.clone(),
        port,
        login: login.clone(),
    };
    let Response::Done = Daemon::connect(context)?.call(&check)? else {
        return Err(connection::unexpected());
    };

    let typed = context
        .input
        .password("Password: ")
        .map_err(|error| Failure::input(&error))?;
    if typed.is_empty() {
        return Err(Failure::new(Exit::Usage, "the password is empty"));
    }
    let request = Request::AccountAdd {
        host,
        port,
        login,
        password: Password::new(typed),
    };
    let Response::AccountAdded(account) = Daemon::connect(context)?.call(&request)? else {
        return Err(connection::unexpected());
    };

    writeln!(
        context.out,
        "Added {} on {} ({}). Run `mailroost sync` to download the mail.",
        terminal::line(&account.login),
        terminal::line(&account.host),
        kind_name(account.kind),
    )?;
    Ok(Exit::Success)
}

/// What `account list --json` prints.
#[derive(Serialize)]
struct AccountList {
    schema: u32,
    accounts: Vec<AccountInfo>,
}

pub(crate) fn list(context: &mut Context<'_>, arguments: &ListArgs) -> Result<Exit, Failure> {
    let Response::Accounts(accounts) = Daemon::connect(context)?.call(&Request::AccountList)?
    else {
        return Err(connection::unexpected());
    };
    if arguments.json {
        let list = AccountList {
            schema: SCHEMA,
            accounts,
        };
        output::json(context.out, &list)?;
    } else if accounts.is_empty() {
        writeln!(
            context.err,
            "There is no account yet; add one with `mailroost account add`."
        )?;
    } else {
        for account in &accounts {
            writeln!(
                context.out,
                "{}  {} on {}:{} ({})  agent access: {}, organize: {}",
                account.number(),
                terminal::line(&account.login),
                terminal::line(&account.host),
                account.port,
                kind_name(account.kind),
                access_name(account.agent_level),
                switch_name(account.agent_organize),
            )?;
        }
    }
    Ok(Exit::Success)
}

pub(crate) fn agent_access(
    context: &mut Context<'_>,
    arguments: &AgentAccessArgs,
) -> Result<Exit, Failure> {
    let request = Request::AgentAccess {
        account: arguments.account,
        level: arguments.access.map(level),
        organize: arguments.organize.map(|organize| organize == Switch::On),
    };
    let Response::AgentAccessSet(account) = Daemon::connect(context)?.call(&request)? else {
        return Err(connection::unexpected());
    };
    writeln!(
        context.out,
        "Agent access is now {}, organize {}, for account {}, {} on {}.",
        access_name(account.agent_level),
        switch_name(account.agent_organize),
        account.number(),
        terminal::line(&account.login),
        terminal::line(&account.host),
    )?;
    Ok(Exit::Success)
}

fn level(access: Access) -> AccessLevel {
    match access {
        Access::Off => AccessLevel::Off,
        Access::Read => AccessLevel::Read,
        Access::Draft | Access::On => AccessLevel::Draft,
        Access::Send => AccessLevel::Send,
    }
}

fn access_name(level: AccessLevel) -> &'static str {
    match level {
        AccessLevel::Off => "off",
        AccessLevel::Read => "on (read)",
        AccessLevel::Draft => "on (draft)",
        AccessLevel::Send => "on (send)",
    }
}

fn switch_name(on: bool) -> &'static str {
    if on { "on" } else { "off" }
}

fn ask(context: &mut Context<'_>, prompt: &str) -> Result<String, Failure> {
    write!(context.err, "{prompt}")?;
    context.err.flush()?;
    context.input.line().map_err(|error| Failure::input(&error))
}

fn ask_port(context: &mut Context<'_>) -> Result<NonZeroU16, Failure> {
    let typed = ask(context, "Port [993]: ")?;
    match typed.trim() {
        "" => Ok(ServerConfig::DEFAULT_PORT),
        port => port
            .parse()
            .map_err(|_| Failure::new(Exit::Usage, "the port is a number from 1 to 65535")),
    }
}

pub(crate) fn kind_name(kind: AccountKind) -> &'static str {
    match kind {
        AccountKind::Gmail => "Gmail",
        AccountKind::Imap => "IMAP",
    }
}
