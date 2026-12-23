//! `agent log`: what agents did through MCP, as the daemon recorded it.

use mailroost_daemon::protocol::{
    ActionName, ActionResult, AgentAction, AgentLog, Request, Response,
};

use crate::args::LogArgs;
use crate::connection::{self, Daemon};
use crate::failure::Failure;
use crate::output;
use crate::terminal;
use crate::{Context, Exit};

pub(crate) fn log(context: &mut Context<'_>, arguments: &LogArgs) -> Result<Exit, Failure> {
    let request = Request::AgentLog { max: arguments.max };
    let Response::AgentLog(log) = Daemon::connect(context)?.call(&request)? else {
        return Err(connection::unexpected());
    };
    if arguments.json {
        output::json(context.out, &log)?;
    } else {
        print(context, &log)?;
    }
    Ok(Exit::Success)
}

fn print(context: &mut Context<'_>, log: &AgentLog) -> Result<(), Failure> {
    for entry in &log.actions {
        writeln!(context.out, "{}", line(entry))?;
    }
    if log.actions.is_empty() {
        writeln!(context.err, "No actions of agents are recorded.")?;
    } else if log.truncated {
        context.out.flush()?;
        writeln!(
            context.err,
            "There are older entries; --max shows more of them."
        )?;
    }
    Ok(())
}

fn line(entry: &AgentAction) -> String {
    let mut line = format!(
        "{}  {}",
        output::shown_date(entry.time.as_deref()),
        action_name(entry.action)
    );
    if let Some(account) = &entry.account {
        line.push_str("  ");
        line.push_str(&terminal::line(account));
    }
    if let Some(message) = entry.message_id {
        line.push_str(&format!("  message {message}"));
    }
    line.push_str("  ");
    line.push_str(result_name(entry.result));
    if entry.count > 1 {
        line.push_str(&format!(" ({} times)", entry.count));
    }
    line
}

fn action_name(action: ActionName) -> &'static str {
    match action {
        ActionName::ListAccounts => "list accounts",
        ActionName::Search => "search",
        ActionName::Read => "read message",
        ActionName::Thread => "read thread",
        ActionName::Status => "status",
        ActionName::CreateDraft => "create draft",
        ActionName::UpdateDraft => "update draft",
        ActionName::CheckAccount => "check account",
        ActionName::AddAccount => "add account",
        ActionName::SetAgentAccess => "set agent access",
        ActionName::Folders => "list folders",
        ActionName::Sync => "synchronize",
        ActionName::ReadLog => "read this log",
        ActionName::Unreadable => "unreadable request",
    }
}

fn result_name(result: ActionResult) -> &'static str {
    match result {
        ActionResult::Ok => "ok",
        ActionResult::Failed => "failed",
        ActionResult::Usage => "wrong usage",
        ActionResult::NotFound => "not found",
        ActionResult::Authentication => "login refused",
        ActionResult::Server => "server failure",
        ActionResult::Database => "database failure",
        ActionResult::Refused => "refused",
        ActionResult::Unknown => "result unknown",
    }
}
