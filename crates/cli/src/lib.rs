//! The `mailroost` command as a function, so that it can run against any secret store, data
//! directory and streams. The binary passes the real ones and offers no way to change them.

mod account;
mod args;
mod failure;
mod folders;
mod output;
mod read;
mod search;
mod sync;
mod terminal;

use std::ffi::OsString;
use std::io::{self, BufRead, Write};
use std::path::Path;
use std::process::ExitCode;

use clap::Parser as _;
use clap::error::ErrorKind;
use mailroost_core::db::Database;
use mailroost_core::db::accounts::{self, Account};
use mailroost_core::secret_store::SecretStore;

use args::{AccountCommand, Cli, Command};
use failure::Failure;

/// Everything a command takes from its surroundings.
pub struct Context<'a> {
    pub data_dir: &'a Path,
    pub secrets: &'a dyn SecretStore,
    /// Certificate authorities in DER form, trusted besides those of the system.
    pub extra_roots: &'a [Vec<u8>],
    pub input: &'a mut dyn Input,
    pub out: &'a mut dyn Write,
    pub err: &'a mut dyn Write,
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
}

impl Exit {
    /// The one that says more, for a run over several accounts.
    fn worse(self, other: Self) -> Self {
        let rank = |exit| match exit {
            Self::Success => 0,
            Self::Held => 1,
            Self::Partial => 2,
            Self::Failure | Self::Usage | Self::NotFound => 3,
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
        Command::Account {
            command: AccountCommand::Add(arguments),
        } => account::add(&mut context, arguments),
        Command::Folders => folders::run(&mut context),
        Command::Sync(arguments) => sync::run(&mut context, &arguments),
        Command::Search(arguments) => search::run(&mut context, &arguments),
        Command::Read(arguments) => read::run(&mut context, &arguments),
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
    let subcommand = args.iter().skip(1).find(|argument| {
        ["account", "folders", "sync", "search", "read"]
            .iter()
            .any(|name| argument.as_os_str() == *name)
    });
    let text = if subcommand.is_some_and(|name| name == "account") {
        "error: the command is `mailroost account add [--host HOST] [--port PORT] [--login LOGIN]`\n\
         The password is asked for, or read from standard input; never pass it as an argument.\n"
            .to_owned()
    } else {
        text
    };
    let _ = context.err.write_all(text.as_bytes());
    Exit::Usage
}

fn open(context: &Context<'_>) -> Result<Database, Failure> {
    Ok(Database::open(context.data_dir, context.secrets)?)
}

/// The accounts, of which there has to be at least one.
fn all_accounts(database: &Database) -> Result<Vec<Account>, Failure> {
    let accounts = accounts::list(database.connection())?;
    if accounts.is_empty() {
        return Err(Failure::new(
            Exit::NotFound,
            "there is no account yet; add one with `mailroost account add`",
        ));
    }
    Ok(accounts)
}
