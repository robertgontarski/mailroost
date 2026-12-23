//! What a confirmed change does to the database, under the lock of synchronization of the account.
//!
//! None of it can fail a change that the server has confirmed: what cannot be written now, a later
//! synchronization writes.

use std::time::Duration;

use rusqlite::TransactionBehavior;

use super::{Saved, Writer};
use crate::db::accounts::AccountRowId;
use crate::db::mailboxes::MailboxUid;
use crate::db::messages::{self, MessageId};
use crate::db::{Database, DbError};
use crate::imap::{ImapError, MailSource};
use crate::sync::{SyncError, lock_account, quick_sync_account};

// why: long enough for a quick pass of someone else to end, not for a full run
const LOCK_TRIES: u32 = 20;
const LOCK_PAUSE: Duration = Duration::from_millis(250);

/// Runs a quick pass, so that the new draft is stored like any other mail, and returns its number.
pub(super) async fn saved<S: MailSource>(
    writer: &mut Writer<'_, '_>,
    account: AccountRowId,
    mut connect: impl AsyncFnMut() -> Result<S, ImapError>,
    message_id: String,
) -> Saved {
    for _ in 0..LOCK_TRIES {
        // why: a pass that fails is made good by a later one
        let passed = match writer {
            Writer::Database(database) => quick_sync_account(database, account, &mut connect).await,
            Writer::Paused(paused) => paused.quick_sync(account, &mut connect).await,
        };
        if !matches!(passed, Err(SyncError::AlreadyRunning))
            || find(writer.database(), account, &message_id).is_some()
        {
            break;
        }
        tokio::time::sleep(LOCK_PAUSE).await;
    }
    let number = find(writer.database(), account, &message_id);
    Saved { message_id, number }
}

fn find(database: &Database, account: AccountRowId, message_id: &str) -> Option<MessageId> {
    // why: the draft is on the server whether or not the database can be read now
    messages::find_by_message_id(database.connection(), account, message_id)
        .ok()
        .flatten()
}

/// Removes the position the old version was moved from, and the message when that was its last one.
/// `None` removes every position.
pub(super) async fn forget(
    writer: &mut Writer<'_, '_>,
    account: AccountRowId,
    message: MessageId,
    position: Option<MailboxUid>,
) {
    for _ in 0..LOCK_TRIES {
        let locked = match writer {
            Writer::Database(database) => lock_account(database, account).map(Some),
            Writer::Paused(paused) => paused.lock_for(account),
        };
        match locked {
            Ok(_lock) => {
                let database = match writer {
                    Writer::Database(database) => &mut **database,
                    Writer::Paused(paused) => paused.database_mut(),
                };
                // why: a full run finds the position gone and removes it
                remove(database, message, position).ok();
                return;
            }
            Err(SyncError::AlreadyRunning) => tokio::time::sleep(LOCK_PAUSE).await,
            Err(_) => return,
        }
    }
}

fn remove(
    database: &mut Database,
    message: MessageId,
    position: Option<MailboxUid>,
) -> Result<(), DbError> {
    let transaction = database
        .connection_mut()
        .transaction_with_behavior(TransactionBehavior::Immediate)?;
    let positions: Vec<MailboxUid> = match position {
        Some(position) => vec![position],
        None => messages::positions_of(&transaction, message)?
            .into_iter()
            .map(|(position, _)| position)
            .collect(),
    };
    messages::remove_locations(&transaction, &positions)?;
    if messages::location_count(&transaction, message)? == 0 {
        messages::delete(&transaction, &[message])?;
    }
    transaction.commit()?;
    Ok(())
}
