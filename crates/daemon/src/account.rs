//! Adding an account and changing who may see it.

use std::num::NonZeroU16;
use std::sync::Arc;

use mailroost_core::db::accounts::{
    self, Account, AccountKind, AccountRowId, AgentLevel, NewAccount, SyncLimit,
};
use mailroost_core::db::{Database, DbError};
use mailroost_core::imap::{ImapError, ImapErrorKind, MailSource as _, ServerConfig};
use mailroost_core::secret_store::{AccountId, Secret, SecretKey, SecretStore as _};

use crate::protocol::{AccountInfo, Failure, FailureKind, Password};
use crate::schedule::Schedule;
use crate::state::{State, connect, no_account};

const GMAIL_HOSTS: [&str; 2] = ["imap.gmail.com", "imap.googlemail.com"];
const APP_PASSWORD_LETTERS: usize = 16;

pub(crate) async fn check(
    state: &Arc<State>,
    host: &str,
    port: NonZeroU16,
    login: &str,
) -> Result<(), Failure> {
    let (host, login) = named(host, login)?;
    state
        .query(move |database| not_added(database, &host, port, &login))
        .await
}

pub(crate) async fn add(
    state: &Arc<State>,
    schedule: &Schedule,
    host: &str,
    port: NonZeroU16,
    login: &str,
    password: Password,
) -> Result<AccountInfo, Failure> {
    let (host, login) = named(host, login)?;
    if password.as_str().is_empty() {
        return Err(Failure::new(FailureKind::Usage, "the password is empty"));
    }
    check(state, &host, port, &login).await?;

    let gmail_host = GMAIL_HOSTS
        .iter()
        .any(|known| host.trim_end_matches('.').eq_ignore_ascii_case(known));
    let password = normalized(password, gmail_host);
    let server = state.server(&host, port);
    let gmail = prove(&server, &login, &password)
        .await
        .map_err(|error| login_failure(error, gmail_host, &password))?;

    let account = NewAccount {
        uuid: AccountId::random().map_err(|kind| {
            Failure::new(
                FailureKind::Other,
                format!("cannot generate an account id: {kind}"),
            )
        })?,
        kind: if gmail {
            AccountKind::Gmail
        } else {
            AccountKind::Imap
        },
        host,
        port,
        login,
        limit: SyncLimit::Full,
    };
    // why: a task of its own, so that a client that leaves cannot stop between the password and the
    // row, which would leave an entry in the keychain that nothing uses
    let (state, schedule) = (Arc::clone(state), schedule.clone());
    tokio::spawn(async move {
        let added = save(&state, account, password).await;
        if added.is_ok() {
            schedule.accounts_changed();
        }
        added
    })
    .await
    .map_err(|_| Failure::new(FailureKind::Other, "the account was not added"))?
}

pub(crate) async fn set_agent_access(
    state: &Arc<State>,
    account: i64,
    level: Option<AgentLevel>,
    organize: Option<bool>,
) -> Result<AccountInfo, Failure> {
    if level.is_none() && organize.is_none() {
        return Err(Failure::new(
            FailureKind::Usage,
            "there is nothing to change",
        ));
    }
    state
        .query(move |database| {
            let id = AccountRowId(account);
            accounts::set_agent_permissions(database.connection(), id, level, organize).map_err(
                |error| match error {
                    DbError::RowMissing => no_account(account),
                    error => error.into(),
                },
            )?;
            accounts::list(database.connection())?
                .into_iter()
                .find(|found| found.row_id == id)
                .map(AccountInfo::from)
                .ok_or_else(|| no_account(account))
        })
        .await
}

fn named(host: &str, login: &str) -> Result<(String, String), Failure> {
    let (host, login) = (host.trim().to_owned(), login.trim().to_owned());
    if host.is_empty() || login.is_empty() {
        return Err(Failure::new(
            FailureKind::Usage,
            "the server and the login cannot be empty",
        ));
    }
    Ok((host, login))
}

fn not_added(
    database: &Database,
    host: &str,
    port: NonZeroU16,
    login: &str,
) -> Result<(), Failure> {
    if accounts::find(database.connection(), host, port, login)?.is_some() {
        return Err(Failure::new(
            FailureKind::Other,
            format!("the account {login} on {host}:{port} is already added"),
        ));
    }
    Ok(())
}

/// Logs in once; returns whether the server is Gmail.
async fn prove(server: &ServerConfig, login: &str, password: &Secret) -> Result<bool, ImapError> {
    let mut source = connect(server, login, password).await?;
    let capabilities = source.capabilities().await?;
    // why: the login is proven, so a failed goodbye changes nothing
    let _ = source.logout().await;
    Ok(capabilities.has("X-GM-EXT-1"))
}

// why: the password is stored first and taken back when there is no row for it, so no account can
// be left without one, and no transaction is open while the keychain asks the user
async fn save(
    state: &Arc<State>,
    account: NewAccount,
    password: Secret,
) -> Result<AccountInfo, Failure> {
    let key = SecretKey::ImapPassword(account.uuid.clone());
    let stored = key.clone();
    state
        .keys
        .in_turn(move |keys| keys.set(&stored, &password))
        .await?;
    let added = state
        .query(move |database| {
            // why: another connection may have added it since the first look
            not_added(database, &account.host, account.port, &account.login)?;
            let id = accounts::insert(database.connection(), &account)?;
            Ok(AccountInfo::from(Account {
                row_id: id,
                uuid: account.uuid,
                kind: account.kind,
                host: account.host,
                port: account.port,
                login: account.login,
                limit: account.limit,
                agent_level: AgentLevel::None,
                agent_organize: false,
            }))
        })
        .await;
    if added.is_err() {
        // why: the failure of the database is what the user has to hear about
        let _ = state.keys.in_turn(move |keys| keys.delete(&key)).await;
    }
    added
}

/// Google shows an app password in groups with spaces that are not part of it.
fn normalized(password: Password, gmail_host: bool) -> Secret {
    let joined: String = password.as_str().split_whitespace().collect();
    let app_password = joined.len() == APP_PASSWORD_LETTERS
        && joined.bytes().all(|byte| byte.is_ascii_alphabetic());
    if gmail_host && app_password {
        Secret::new(joined)
    } else {
        password.into_secret()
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
    let kind = match error.kind {
        ImapErrorKind::LoginRefused => FailureKind::Authentication,
        ImapErrorKind::InvalidInput => FailureKind::Usage,
        _ => FailureKind::Server,
    };
    Failure::new(kind, format!("{error}{hint}; the account was not added"))
}
