//! `account add`, and what the commands that connect share.

use std::num::NonZeroU16;

use mailroost_core::db::Database;
use mailroost_core::db::DbError;
use mailroost_core::db::accounts::{self, Account, AccountKind, NewAccount, SyncLimit};
use mailroost_core::imap::{ImapError, ImapErrorKind, ImapSource, MailSource as _, ServerConfig};
use mailroost_core::secret_store::{AccountId, Secret, SecretKey};
use tokio::runtime::Runtime;

use crate::args::AddArgs;
use crate::failure::Failure;
use crate::terminal;
use crate::{Context, Exit};

const GMAIL_HOSTS: [&str; 2] = ["imap.gmail.com", "imap.googlemail.com"];
const APP_PASSWORD_LETTERS: usize = 16;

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

    let mut database = crate::open(context)?;
    if accounts::find(database.connection(), &host, port, &login)?.is_some() {
        return Err(Failure::new(
            Exit::Failure,
            format!("the account {login} on {host}:{port} is already added"),
        ));
    }

    let typed = context
        .input
        .password("Password: ")
        .map_err(|error| Failure::input(&error))?;
    if typed.is_empty() {
        return Err(Failure::new(Exit::Usage, "the password is empty"));
    }
    let gmail_host = GMAIL_HOSTS
        .iter()
        .any(|known| host.trim_end_matches('.').eq_ignore_ascii_case(known));
    let password = Secret::new(normalized(typed, gmail_host));

    let server = server(context, &host, port);
    let gmail = runtime()?
        .block_on(async {
            let mut source = connect(&server, &login, &password).await?;
            let capabilities = source.capabilities().await?;
            // why: the login is proven, so a failed goodbye changes nothing
            let _ = source.logout().await;
            Ok(capabilities.has("X-GM-EXT-1"))
        })
        .map_err(|error: ImapError| login_failure(error, gmail_host, &password))?;

    let kind = if gmail {
        AccountKind::Gmail
    } else {
        AccountKind::Imap
    };
    let account = NewAccount {
        uuid: AccountId::random().map_err(|kind| {
            Failure::new(
                Exit::Failure,
                format!("cannot generate an account id: {kind}"),
            )
        })?,
        kind,
        host,
        port,
        login,
        limit: SyncLimit::Full,
    };
    save(context, &mut database, &account, &password)?;

    writeln!(
        context.out,
        "Added {} on {} ({}). Run `mailroost sync` to download the mail.",
        terminal::line(&account.login),
        terminal::line(&account.host),
        kind_name(kind),
    )?;
    Ok(Exit::Success)
}

// why: the row stays uncommitted until the password is stored, so no account can be left without
// one. A password that could not be committed is taken back; only a crash between the two leaves an
// unused entry, under an id that nothing else gets.
fn save(
    context: &Context<'_>,
    database: &mut Database,
    account: &NewAccount,
    password: &Secret,
) -> Result<(), Failure> {
    let key = SecretKey::ImapPassword(account.uuid.clone());
    let transaction = database
        .connection_mut()
        .transaction()
        .map_err(DbError::from)?;
    accounts::insert(&transaction, account)?;
    context.secrets.set(&key, password)?;
    if let Err(error) = transaction.commit() {
        // why: the failed commit is what the user has to hear about
        let _ = context.secrets.delete(&key);
        return Err(DbError::from(error).into());
    }
    Ok(())
}

/// Google shows an app password in groups with spaces that are not part of it.
fn normalized(password: String, gmail_host: bool) -> String {
    let joined: String = password.split_whitespace().collect();
    let app_password = joined.len() == APP_PASSWORD_LETTERS
        && joined.bytes().all(|byte| byte.is_ascii_alphabetic());
    if gmail_host && app_password {
        joined
    } else {
        password
    }
}

fn login_failure(error: ImapError, gmail_host: bool, password: &Secret) -> Failure {
    let hint = match error.kind {
        ImapErrorKind::LoginRefused if gmail_host => {
            "; Gmail takes an app password here, which needs 2-Step Verification, not the \
             password of the Google account"
        }
        ImapErrorKind::LoginRefused if password.expose().contains(&b' ') => {
            "; if this is a Gmail app password, type it without spaces"
        }
        ImapErrorKind::InvalidInput => "; check the server name",
        _ => "",
    };
    let exit = match error.kind {
        ImapErrorKind::LoginRefused => Exit::Authentication,
        ImapErrorKind::InvalidInput => Exit::Usage,
        _ => Exit::Server,
    };
    Failure::new(exit, format!("{error}{hint}; the account was not added"))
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

pub(crate) fn server(context: &Context<'_>, host: &str, port: NonZeroU16) -> ServerConfig {
    let mut server = ServerConfig::new(host, port);
    server.extra_roots = context.extra_roots.to_vec();
    server
}

pub(crate) async fn connect(
    server: &ServerConfig,
    login: &str,
    password: &Secret,
) -> Result<ImapSource, ImapError> {
    let mut source = ImapSource::new(server.clone());
    source.login(login, password).await?;
    Ok(source)
}

pub(crate) fn stored_password(context: &Context<'_>, account: &Account) -> Result<Secret, Failure> {
    let key = SecretKey::ImapPassword(account.uuid.clone());
    context.secrets.get(&key).map_err(|error| {
        Failure::new(
            Exit::Database,
            format!("cannot get the password of this account: {error}"),
        )
    })
}

pub(crate) fn runtime() -> Result<Runtime, Failure> {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|error| Failure::new(Exit::Failure, format!("cannot start: {}", error.kind())))
}
