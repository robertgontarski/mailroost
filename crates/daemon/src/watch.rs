//! The connection of one account that waits in `IDLE` on `INBOX`. Each announcement asks for a
//! quick pass, which covers every synchronized folder.

use std::future;
use std::sync::Arc;
use std::time::Instant;

use mailroost_core::db::accounts::Account;
use mailroost_core::imap::{IdleOutcome, MailSource as _, MailboxName};
use tokio::time;

use crate::protocol::Failure;
use crate::schedule::{Shared, random};
use crate::state::connect;

/// Runs until it is aborted, the password is refused or the server cannot `IDLE`.
pub(crate) async fn run(shared: Arc<Shared>, account: Account) {
    let mut failures = 0;
    loop {
        match session(&shared, &account, &mut failures).await {
            Ok(End::NothingToWait) => return,
            Ok(End::PasswordRefused) => {
                shared.refused(account.row_id);
                return;
            }
            // why: the status of the account is left to the passes, which fail on their own
            Err(_) => {
                failures += 1_u32;
                time::sleep(shared.timings.backoff(failures, random())).await;
            }
        }
    }
}

/// Why no further session follows.
enum End {
    /// There is nothing to wait with on this server.
    NothingToWait,
    PasswordRefused,
}

async fn session(
    shared: &Arc<Shared>,
    account: &Account,
    failures: &mut u32,
) -> Result<End, Failure> {
    let password = shared.password(account).await?;
    let server = shared.state.server(&account.host, account.port);
    let mut source = match connect(&server, &account.login, &password).await {
        Ok(source) => source,
        Err(error) if error.refuses_password() => return Ok(End::PasswordRefused),
        Err(error) => return Err(error.into()),
    };
    // why: a name the protocol reserves, the same on every server
    let Some(inbox) = MailboxName::new("INBOX") else {
        return Ok(End::NothingToWait);
    };
    source.examine(&inbox).await?;
    // why: mail may have arrived while no connection was waiting
    shared.announced(account.row_id, Instant::now());
    loop {
        match source
            .idle(shared.timings.idle, future::pending::<()>())
            .await?
        {
            IdleOutcome::Changed => {
                *failures = 0;
                shared.announced(account.row_id, Instant::now());
                // why: what arrives in this pause is reported by the next wait
                time::sleep(shared.timings.quick_gap).await;
            }
            IdleOutcome::RenewalDue | IdleOutcome::Stopped { .. } => *failures = 0,
            IdleOutcome::Unsupported => {
                // why: nothing follows on this connection, so a failed goodbye changes nothing
                let _ = source.logout().await;
                return Ok(End::NothingToWait);
            }
        }
    }
}
