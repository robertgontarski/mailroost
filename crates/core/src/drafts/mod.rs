//! Creates drafts and replaces them; owns the order of the changes on the server and in the
//! database. Nothing here sends mail.
//!
//! A replacement goes through these states. The old version is only ever moved by the last change,
//! and only after the new one is on the server.
//!
//! | Step | A break, a death or a `NO` here leaves | Answer |
//! | --- | --- | --- |
//! | checks of the stored message, the folders and the server's copy | nothing changed | refused or server error |
//! | `APPEND` | the old version, and maybe the new one; after a lost connection it is looked for by `Message-ID` before one more try | server error, or unconfirmed |
//! | the old version is read again | both | replaced, old version changed meanwhile or not moved |
//! | `UID MOVE` | both, or the new one only; after a lost answer the old one is looked for in the drafts folder and the trash | replaced, with what became of the old one |
//! | the old row is removed | a row for a draft that is gone, until the next full run | replaced |
//! | a quick pass gives the new one a number | a new draft without a row, until the next pass | replaced, without a number |
//!
//! The database is written only under the lock of synchronization of the account, and a new draft
//! is stored only by a quick pass, exactly as any other mail: so no row of it can be doubled, and it
//! has positions only in synchronized folders (on Gmail the one with all mail). Whatever a death of
//! the program leaves behind, the next runs repair.

mod compare;
mod error;
mod local;
mod server;

use crate::db::Database;
use crate::db::accounts::{self, AccountKind, AccountRowId};
use crate::db::mailboxes::{self, MailboxUid};
use crate::db::messages::{self, Address, BodyState, Message, MessageId};
use crate::imap::{DraftError, DraftKey, DraftStore, DraftUid, ImapError, MailSource};
use crate::mime::compose::{self, Composed, Draft, DraftFields};
use crate::sync::Paused;

pub use error::{DraftsError, Refusal};

use server::Server;

/// Where a change writes what the server has confirmed.
pub enum Writer<'a, 'run> {
    /// The lock of synchronization of the account is taken for each write.
    Database(&'a mut Database),
    /// A full run that is paused between two batches and holds the lock of its account; for
    /// another account the lock of that one is taken.
    Paused(&'a mut Paused<'run>),
}

impl Writer<'_, '_> {
    fn database(&self) -> &Database {
        match self {
            Self::Database(database) => database,
            Self::Paused(paused) => paused.database(),
        }
    }
}

impl<'a> From<&'a mut Database> for Writer<'a, '_> {
    fn from(database: &'a mut Database) -> Self {
        Self::Database(database)
    }
}

impl<'a, 'run> From<&'a mut Paused<'run>> for Writer<'a, 'run> {
    fn from(paused: &'a mut Paused<'run>) -> Self {
        Self::Paused(paused)
    }
}

/// A version of a draft that the server has confirmed. It has no `Debug`, because a `Message-ID` is
/// part of a mail.
#[derive(Clone, PartialEq, Eq)]
pub struct Saved {
    /// `<id>`, as written into the draft.
    pub message_id: String,
    /// `None` when the draft is not stored yet; a later synchronization gives it a number.
    pub number: Option<MessageId>,
}

/// What became of the version that was to be replaced. Unless it is `Moved`, its stored message is
/// kept.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OldVersion {
    /// Moved to the trash: it is no longer in the drafts folder.
    Moved,
    /// Still in the drafts folder, beside the new one.
    StillThere,
    /// It was changed or removed on the server while the new one was saved, and was not moved.
    ChangedMeanwhile,
    /// The answer to the move was lost, and the old version is not seen to be in the drafts folder
    /// or in the trash: it may have been moved, or replaced, deleted or sent by another program.
    Unknown,
}

/// It has no `Debug`, as [`Saved`] has none.
#[derive(Clone, PartialEq, Eq)]
pub struct Replaced {
    pub new: Saved,
    pub old: OldVersion,
}

/// What a replacement changes; `None` keeps what the draft has. The sender, `Reply-To` and the
/// thread headers are always kept. It has no `Debug`, because it is mail content.
#[derive(Clone, Default, PartialEq, Eq)]
pub struct DraftChanges {
    pub to: Option<Vec<Address>>,
    pub cc: Option<Vec<Address>>,
    pub bcc: Option<Vec<Address>>,
    pub subject: Option<String>,
    pub text: Option<String>,
}

/// Saves `draft` as a new draft of the account and tries to give it a number.
///
/// `connect_drafts` and `connect_mail` return logged-in sessions; each is called again after a
/// failed request. Dropping the future leaves at most a draft that a later synchronization takes.
pub async fn create<'a, 'run: 'a, D: DraftStore, S: MailSource>(
    writer: impl Into<Writer<'a, 'run>>,
    account: AccountRowId,
    connect_drafts: impl AsyncFnMut() -> Result<D, DraftError>,
    connect_mail: impl AsyncFnMut() -> Result<S, ImapError>,
    draft: &Draft,
) -> Result<Saved, DraftsError> {
    let writer = writer.into();
    if !accounts::list(writer.database().connection())?
        .iter()
        .any(|found| found.row_id == account)
    {
        return Err(Refusal::NoSuchAccount.into());
    }
    let composed = compose::compose(draft).map_err(Refusal::Compose)?;
    let mut server = Server::connect(connect_drafts).await?;
    server.append(&composed).await?;
    server.logout().await;
    let mut writer = writer;
    Ok(local::saved(&mut writer, account, connect_mail, composed.message_id).await)
}

/// Replaces the draft stored as `message` with a new version and moves the old one to the trash.
///
/// Refused, with nothing changed, unless the draft on the server says exactly what the stored
/// message says. `connect_drafts` and `connect_mail` are as for [`create`].
pub async fn update<'a, 'run: 'a, D: DraftStore, S: MailSource>(
    writer: impl Into<Writer<'a, 'run>>,
    message: MessageId,
    connect_drafts: impl AsyncFnMut() -> Result<D, DraftError>,
    connect_mail: impl AsyncFnMut() -> Result<S, ImapError>,
    changes: &DraftChanges,
) -> Result<Replaced, DraftsError> {
    let mut writer = writer.into();
    let database = writer.database();
    let stored = messages::read(database.connection(), message)?.ok_or(Refusal::NoSuchMessage)?;
    let account = accounts::list(database.connection())?
        .into_iter()
        .find(|found| found.row_id == stored.account)
        .ok_or(Refusal::NoSuchAccount)?;
    if !stored.attachments.is_empty() {
        return Err(Refusal::Attachment.into());
    }
    if stored.body_state != BodyState::Complete {
        return Err(Refusal::NotFullyDownloaded.into());
    }

    let mut server = Server::connect(connect_drafts).await?;
    server.store().check_replacement()?;
    let gmail = account.kind == AccountKind::Gmail;
    let old = locate(database, &mut server, gmail, message, &stored).await?;
    let (composed, content) = rebuild(&mut server, &old, &stored, changes).await?;

    server.append(&composed).await?;
    let fate = server.retire(&old, &composed.message_id, &content).await;
    server.logout().await;

    if fate == OldVersion::Moved {
        local::forget(&mut writer, account.row_id, message, old.position).await;
    }
    let new = local::saved(
        &mut writer,
        account.row_id,
        connect_mail,
        composed.message_id,
    )
    .await;
    Ok(Replaced { new, old: fate })
}

/// The version of a draft that is to be replaced.
struct Old {
    at: DraftUid,
    /// Gmail only.
    gmail_id: Option<u64>,
    /// Its stored position in the drafts folder; `None` on Gmail, where the stored position is in
    /// the folder with all mail, which a draft in the trash leaves.
    position: Option<MailboxUid>,
}

/// Finds the stored draft in the drafts folder of the server.
async fn locate<D: DraftStore, C: AsyncFnMut() -> Result<D, DraftError>>(
    database: &Database,
    server: &mut Server<D, C>,
    gmail: bool,
    message: MessageId,
    stored: &Message,
) -> Result<Old, DraftsError> {
    let positions = messages::positions_of(database.connection(), message)?;
    let marked = positions.iter().any(|(_, flags)| flags.draft);
    if gmail {
        let gmail_id = stored.gmail.ok_or(Refusal::Uncertain)?.message;
        let found = server.store().find(DraftKey::GmailId(gmail_id)).await?;
        return match found.as_slice() {
            &[at] => Ok(Old {
                at,
                gmail_id: Some(gmail_id),
                position: None,
            }),
            [] if marked => Err(Refusal::ChangedOnServer.into()),
            [] => Err(Refusal::NotADraft.into()),
            _ => Err(Refusal::Uncertain.into()),
        };
    }
    let folder = server.store().drafts_folder()?;
    let drafts = mailboxes::list(database.connection(), stored.account)?
        .into_iter()
        .find(|mailbox| mailbox.listing.name_raw == folder);
    let position = drafts
        .and_then(|drafts| {
            positions
                .iter()
                .find(|(position, _)| position.mailbox == drafts.id)
        })
        .map(|&(position, _)| position)
        .ok_or(Refusal::NotADraft)?;
    Ok(Old {
        at: DraftUid {
            uid_validity: position.uidvalidity,
            uid: position.uid,
        },
        gmail_id: None,
        position: Some(position),
    })
}

/// Reads the draft from the server, checks that it is what is stored and builds the new version.
/// Returns also the bytes of the old one.
async fn rebuild<D: DraftStore, C: AsyncFnMut() -> Result<D, DraftError>>(
    server: &mut Server<D, C>,
    old: &Old,
    stored: &Message,
    changes: &DraftChanges,
) -> Result<(Composed, Vec<u8>), DraftsError> {
    let current = server
        .store()
        .fetch(old.at)
        .await?
        .ok_or(Refusal::ChangedOnServer)?;
    if !current.flags.draft {
        return Err(Refusal::NotADraft.into());
    }
    if current.gmail_message_id != old.gmail_id {
        return Err(Refusal::ChangedOnServer.into());
    }
    let existing = compose::read_draft(&current.content).map_err(Refusal::NotRebuildable)?;
    if !compare::same(&current.content, stored) {
        return Err(Refusal::ChangedOnServer.into());
    }
    // why: the stored text is that of the HTML when the plain version beside it is blank, and
    // keeping the plain one would drop what was read
    if changes.text.is_none()
        && existing.fields.text.trim().is_empty()
        && !stored.text.body.trim().is_empty()
    {
        return Err(Refusal::Uncertain.into());
    }

    let kept = existing.fields;
    let fields = DraftFields {
        from: kept.from,
        reply_to: kept.reply_to,
        to: changes.to.clone().unwrap_or(kept.to),
        cc: changes.cc.clone().unwrap_or(kept.cc),
        bcc: changes.bcc.clone().unwrap_or(kept.bcc),
        subject: changes.subject.clone().unwrap_or(kept.subject),
        text: changes.text.clone().unwrap_or(kept.text),
    };
    let draft = Draft::new(fields, existing.thread).map_err(Refusal::Compose)?;
    let composed = compose::compose(&draft).map_err(Refusal::Compose)?;
    Ok((composed, current.content))
}
