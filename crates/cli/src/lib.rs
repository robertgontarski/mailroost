//! The `mailroost` command as a function, so that it can run against any data directory and
//! streams. The binary passes the real ones and offers no way to change them.
//!
//! Every command but those of the background program itself asks that program, which listens in the
//! data directory; this one opens neither the database nor the keychain nor a mail connection.

mod account;
mod agent;
mod args;
mod connection;
mod daemon;
mod failure;
mod folders;
mod mcp;
mod output;
mod read;
mod search;
mod sync;
mod terminal;

use std::ffi::OsString;
use std::io::{self, BufRead, Write};
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::sync::Arc;

use clap::Parser as _;
use clap::error::ErrorKind;
use mailroost_core::secret_store::SecretStore;

use args::{AccountCommand, AgentCommand, Cli, Command};
use failure::Failure;

/// Everything a command takes from its surroundings.
pub struct Context<'a> {
    pub data_dir: &'a Path,
    pub input: &'a mut dyn Input,
    pub out: &'a mut dyn Write,
    pub err: &'a mut dyn Write,
    /// Without it `daemon install`, `uninstall` and `run` do nothing.
    pub daemon: Option<DaemonHost>,
}

/// What installing and running the background program takes from its surroundings.
pub struct DaemonHost {
    /// The home directory, which holds `Library/LaunchAgents`.
    pub home: PathBuf,
    /// The secret store for the daemon, whose threads keep it for as long as it runs.
    pub secrets: Arc<dyn SecretStore>,
}

/// Where typed or piped input comes from.
pub trait Input {
    /// Whether a person can be asked for what is missing.
    fn interactive(&self) -> bool;

    /// The next line without its line end; empty at the end of the input.
    fn line(&mut self) -> io::Result<String>;

    /// A password, not shown while it is typed. Piped input gives its next line.
    fn password(&mut self, prompt: &str) -> io::Result<String>;
}

/// Input that is not a terminal.
pub struct PipedInput<R>(pub R);

impl<R: BufRead> Input for PipedInput<R> {
    fn interactive(&self) -> bool {
        false
    }

    fn line(&mut self) -> io::Result<String> {
        let mut line = String::new();
        self.0.read_line(&mut line)?;
        strip_line_end(&mut line);
        Ok(line)
    }

    fn password(&mut self, _prompt: &str) -> io::Result<String> {
        self.line()
    }
}

/// Removes one `\n` or `\r\n` from the end and nothing else, as a password may end in a space.
pub fn strip_line_end(line: &mut String) {
    if line.ends_with('\n') {
        line.pop();
        if line.ends_with('\r') {
            line.pop();
        }
    }
}

/// The exit code of the command.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Exit {
    Success = 0,
    Failure = 1,
    Usage = 2,
    NotFound = 3,
    Authentication = 4,
    /// The network or the server.
    Server = 5,
    /// The database, its key or a stored password.
    Database = 6,
    /// A removal was held back and waits for the user.
    Held = 7,
    /// A synchronization did not get everything.
    Partial = 8,
    /// Nothing listens where the background program would.
    DaemonDown = 9,
}

impl Exit {
    /// The one that says more, for a run over several accounts.
    fn worse(self, other: Self) -> Self {
        let rank = |exit| match exit {
            Self::Success => 0,
            Self::Held => 1,
            Self::Partial => 2,
            Self::Failure | Self::Usage | Self::NotFound | Self::DaemonDown => 3,
            Self::Server => 4,
            Self::Authentication => 5,
            Self::Database => 6,
        };
        if rank(other) > rank(self) {
            other
        } else {
            self
        }
    }
}

impl From<Exit> for ExitCode {
    fn from(exit: Exit) -> Self {
        Self::from(exit as u8)
    }
}

/// Runs one command. `args` starts with the program name.
pub fn run<I, T>(args: I, mut context: Context<'_>) -> Exit
where
    I: IntoIterator<Item = T>,
    T: Into<OsString> + Clone,
{
    let args: Vec<OsString> = args.into_iter().map(Into::into).collect();
    let cli = match Cli::try_parse_from(&args) {
        Ok(cli) => cli,
        Err(error) => return usage(&args, &error, &mut context),
    };
    let result = match cli.command {
        Command::Account { command } => match command {
            AccountCommand::Add(arguments) => account::add(&mut context, arguments),
            AccountCommand::List(arguments) => account::list(&mut context, &arguments),
            AccountCommand::AgentAccess(arguments) => {
                account::agent_access(&mut context, &arguments)
            }
        },
        Command::Folders(arguments) => folders::run(&mut context, &arguments),
        Command::Sync(arguments) => sync::run(&mut context, &arguments),
        Command::Search(arguments) => search::run(&mut context, &arguments),
        Command::Read(arguments) => read::run(&mut context, &arguments),
        Command::Daemon { command } => daemon::run(&mut context, &command),
        Command::Mcp => mcp::run(&context),
        Command::Agent { command } => match command {
            AgentCommand::Log(arguments) => agent::log(&mut context, &arguments),
        },
    };
    let result = result.and_then(|exit| {
        context.out.flush()?;
        Ok(exit)
    });
    match result {
        Ok(exit) => exit,
        Err(Failure::Output(error)) if error.kind() == io::ErrorKind::BrokenPipe => Exit::Success,
        Err(Failure::Output(error)) => {
            failure::report(
                context.err,
                &format!("cannot write the output: {}", error.kind()),
            );
            Exit::Failure
        }
        Err(Failure::Command { exit, message }) => {
            failure::report(context.err, &message);
            exit
        }
    }
}

fn usage(args: &[OsString], error: &clap::Error, context: &mut Context<'_>) -> Exit {
    let text = error.render().to_string();
    let shown = matches!(
        error.kind(),
        ErrorKind::DisplayHelp | ErrorKind::DisplayVersion
    );
    if shown {
        // why: there is nothing left to do when the help cannot be written
        let _ = context.out.write_all(text.as_bytes());
        return Exit::Success;
    }
    // why: clap repeats what it does not understand, and after `account` that can be a password
    let subcommand = args.iter().enumerate().skip(1).find(|(_, argument)| {
        [
            "account", "folders", "sync", "search", "read", "daemon", "mcp", "agent",
        ]
        .iter()
        .any(|name| argument.as_os_str() == *name)
    });
    let text = match subcommand {
        Some((index, name)) if name == "account" => {
            account_usage(args.get(index + 1).and_then(|next| next.to_str())).to_owned()
        }
        _ => text,
    };
    let _ = context.err.write_all(text.as_bytes());
    Exit::Usage
}

/// The usage of the `account` command that `next` names, without anything that was typed.
fn account_usage(next: Option<&str>) -> &'static str {
    match next {
        Some("list") => "error: the command is `mailroost account list [--json]`\n",
        Some("agent-access") => {
            "error: the command is `mailroost account agent-access <NUMBER> \
             [off|read|draft|send|on] [--organize on|off]`, with a level, `--organize` or both\n\
             `mailroost account list` shows the numbers.\n"
        }
        _ => {
            "error: the command is `mailroost account add [--host HOST] [--port PORT] \
             [--login LOGIN]`\n\
             The password is asked for, or read from standard input; never pass it as an \
             argument.\n"
        }
    }
}
