//! The command line. No argument takes a password.

use std::num::{NonZeroU16, NonZeroU32};

use clap::{Args, Parser, Subcommand};
use mailroost_core::db::accounts::SinceDate;
use mailroost_core::search::MaxResults;

const EXIT_CODES: &str = "\
Exit codes:
  0  success
  1  other failure
  2  wrong usage
  3  not found
  4  the server refused the login
  5  network or server failure
  6  database, key or stored password
  7  a removal of stored mail was held back
  8  synchronization is incomplete";

#[derive(Parser)]
#[command(name = "mailroost", version, about, after_help = EXIT_CODES)]
pub(crate) struct Cli {
    #[command(subcommand)]
    pub(crate) command: Command,
}

#[derive(Subcommand)]
pub(crate) enum Command {
    /// Manage accounts
    Account {
        #[command(subcommand)]
        command: AccountCommand,
    },
    /// List the folders on the server and which of them are synchronized
    Folders,
    /// Download mail from every account; nothing changes on the server
    Sync(SyncArgs),
    /// Search the stored mail, without a network
    Search(SearchArgs),
    /// Show one stored message; it is not marked as read
    Read(ReadArgs),
}

#[derive(Subcommand)]
pub(crate) enum AccountCommand {
    /// Add a Gmail or IMAP account; the password is asked for or read from standard input
    Add(AddArgs),
}

#[derive(Args)]
pub(crate) struct AddArgs {
    /// IMAP server, such as imap.gmail.com
    #[arg(long)]
    pub(crate) host: Option<String>,
    /// IMAP port with TLS [default: 993]
    #[arg(long)]
    pub(crate) port: Option<NonZeroU16>,
    /// Login, usually the e-mail address
    #[arg(long)]
    pub(crate) login: Option<String>,
}

#[derive(Args)]
pub(crate) struct SyncArgs {
    /// Keep the newest N messages of each account; remembered for later runs
    #[arg(long, value_name = "N", conflicts_with_all = ["since", "full"])]
    pub(crate) limit: Option<NonZeroU32>,
    /// Keep mail received since this date (YYYY-MM-DD, 00:00 UTC); remembered for later runs
    #[arg(long, value_name = "DATE", value_parser = date, conflicts_with = "full")]
    pub(crate) since: Option<SinceDate>,
    /// Keep the whole history; remembered for later runs
    #[arg(long)]
    pub(crate) full: bool,
    /// Delete local copies whose removal was held back, in every folder of every account
    #[arg(long)]
    pub(crate) allow_mass_delete: bool,
}

#[derive(Args)]
pub(crate) struct SearchArgs {
    /// Words to find; text between double quotes is matched as written
    #[arg(value_name = "TEXT")]
    pub(crate) text: Option<String>,
    /// Only mail from this exact address
    #[arg(long, value_name = "ADDRESS")]
    pub(crate) from: Option<String>,
    /// Show at most N messages [default: 50]
    #[arg(long, value_name = "N", value_parser = max_results)]
    pub(crate) max: Option<MaxResults>,
    /// Print JSON
    #[arg(long)]
    pub(crate) json: bool,
}

#[derive(Args)]
pub(crate) struct ReadArgs {
    /// Id of the message, as `search` shows it
    #[arg(value_parser = clap::value_parser!(i64).range(1..))]
    pub(crate) id: i64,
    /// Print JSON
    #[arg(long)]
    pub(crate) json: bool,
}

fn date(text: &str) -> Result<SinceDate, &'static str> {
    SinceDate::parse(text).ok_or("expected a date such as 2026-01-31")
}

fn max_results(text: &str) -> Result<MaxResults, String> {
    text.parse()
        .ok()
        .and_then(MaxResults::new)
        .ok_or_else(|| format!("expected a number from 1 to {}", MaxResults::LARGEST))
}
