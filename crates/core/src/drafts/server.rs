//! The changes on the server: saving the new version and moving the old one, each confirmed.

use super::{DraftsError, Old, OldVersion};
use crate::imap::{
    DraftError, DraftKey, DraftRefusal, DraftStore, DraftUid, ImapError, ImapErrorKind,
};
use crate::mime;
use crate::mime::compose::Composed;

/// Tries of one `APPEND` whose connection is lost.
const APPEND_TRIES: u32 = 2;

pub(super) struct Server<D, C> {
    connect: C,
    store: D,
}

impl<D: DraftStore, C: AsyncFnMut() -> Result<D, DraftError>> Server<D, C> {
    pub(super) async fn connect(mut connect: C) -> Result<Self, DraftsError> {
        let store = connect().await?;
        Ok(Self { connect, store })
    }

    pub(super) fn store(&mut self) -> &mut D {
        &mut self.store
    }

    // why: after a failed or unknown request a session takes nothing but a new login
    async fn reconnect(&mut self) -> Result<(), DraftError> {
        self.store = (self.connect)().await?;
        Ok(())
    }

    /// Saves the draft. It succeeds only when the server said `OK` or shows the draft.
    pub(super) async fn append(&mut self, composed: &Composed) -> Result<(), DraftsError> {
        let mut unknown = false;
        let mut tries = 1;
        loop {
            let (error, sent) = match self.store.append(&composed.content).await {
                Ok(_) => return Ok(()),
                Err(DraftError::Refused(refusal)) => {
                    return Err(DraftError::Refused(refusal).into());
                }
                Err(DraftError::Failed(error)) => (error, false),
                Err(DraftError::Unknown(error)) => (error, true),
            };
            unknown |= sent;
            let gave_up = |unknown| {
                if unknown {
                    DraftsError::Unconfirmed(error)
                } else {
                    DraftsError::Server(error)
                }
            };
            if !sent && !lost(error) {
                return Err(gave_up(unknown));
            }
            match self.look_for(&composed.message_id).await {
                Ok(found) if !found.is_empty() => return Ok(()),
                // why: a server that is silent may still save the draft later, and a second try
                // would then make two
                Ok(_) if tries < APPEND_TRIES && lost(error) => tries += 1,
                _ => return Err(gave_up(unknown)),
            }
        }
    }

    async fn look_for(&mut self, message_id: &str) -> Result<Vec<DraftUid>, DraftError> {
        self.reconnect().await?;
        self.store.find(DraftKey::MessageId(message_id)).await
    }

    /// Moves the old version to the trash, once the new one shows and the old one is still the one
    /// that was compared, with the bytes `content`.
    ///
    /// What IMAP leaves open: between the last check and `UID MOVE` someone can change the draft.
    /// A UID never gets another content, so the change has a new UID, which is not moved: both that
    /// version and the new one stay.
    pub(super) async fn retire(
        &mut self,
        old: &Old,
        new_message_id: &str,
        content: &[u8],
    ) -> OldVersion {
        match self.store.find(DraftKey::MessageId(new_message_id)).await {
            Ok(found) if found.iter().any(|&at| at != old.at) => {}
            Ok(_) => return OldVersion::StillThere,
            // why: nothing was asked to move yet, so the old version is where it was
            Err(_) => {
                if self
                    .look_for(new_message_id)
                    .await
                    .map_or(true, |found| found.is_empty())
                {
                    return OldVersion::StillThere;
                }
            }
        }
        match self.unchanged(old, content).await {
            Ok(true) => {}
            Ok(false) => return OldVersion::ChangedMeanwhile,
            Err(_) => return OldVersion::StillThere,
        }
        match self.store.move_to_trash(old.at).await {
            Ok(Some(_)) => OldVersion::Moved,
            // why: a server without `UIDPLUS` does not say what it moved
            Ok(None) => {
                self.after_move(old.at, OldVersion::Moved, OldVersion::Unknown)
                    .await
            }
            Err(DraftError::Refused(
                DraftRefusal::NoSuchDraft
                | DraftRefusal::FolderRenumbered
                | DraftRefusal::NotADraft,
            )) => OldVersion::ChangedMeanwhile,
            Err(DraftError::Refused(_)) => OldVersion::StillThere,
            // why: nothing was moved by this request, so a missing draft was taken by someone else
            Err(DraftError::Failed(_)) => {
                self.after_move(old.at, OldVersion::ChangedMeanwhile, OldVersion::StillThere)
                    .await
            }
            Err(DraftError::Unknown(_)) => {
                let fate = self
                    .after_move(old.at, OldVersion::Moved, OldVersion::Unknown)
                    .await;
                // why: without an `OK` a missing draft proves nothing: the person's mail program
                // may have replaced, deleted or sent it
                if fate == OldVersion::Moved && !self.trashed(old, content).await {
                    OldVersion::Unknown
                } else {
                    fate
                }
            }
        }
    }

    /// Whether the trash is seen to hold the old version, byte for byte.
    async fn trashed(&mut self, old: &Old, content: &[u8]) -> bool {
        let header = mime::parse_header(content);
        let key = match (old.gmail_id, header.message_id.as_deref()) {
            (Some(id), _) => DraftKey::GmailId(id),
            (None, Some(id)) => DraftKey::MessageId(id),
            (None, None) => return false,
        };
        self.store.in_trash(key, content).await.unwrap_or(false)
    }

    async fn unchanged(&mut self, old: &Old, content: &[u8]) -> Result<bool, DraftError> {
        if let Some(gmail_id) = old.gmail_id
            && self.store.find(DraftKey::GmailId(gmail_id)).await? != [old.at]
        {
            return Ok(false);
        }
        match self.store.fetch(old.at).await {
            Ok(current) => Ok(current.is_some_and(|current| current.content == content)),
            Err(DraftError::Refused(DraftRefusal::FolderRenumbered)) => Ok(false),
            Err(error) => Err(error),
        }
    }

    /// What the drafts folder says about the old version after a move that did not tell.
    async fn after_move(
        &mut self,
        at: DraftUid,
        gone: OldVersion,
        unanswered: OldVersion,
    ) -> OldVersion {
        let mut found = self.store.fetch(at).await;
        if matches!(found, Err(DraftError::Failed(_) | DraftError::Unknown(_)))
            && self.reconnect().await.is_ok()
        {
            found = self.store.fetch(at).await;
        }
        match found {
            Ok(Some(_)) => OldVersion::StillThere,
            Ok(None) => gone,
            Err(_) => unanswered,
        }
    }

    pub(super) async fn logout(&mut self) {
        // why: everything is confirmed by now, so a failed goodbye changes nothing
        self.store.logout().await.ok();
    }
}

/// The connection was lost, and the server is not merely slow.
fn lost(error: ImapError) -> bool {
    matches!(
        error.kind,
        ImapErrorKind::Disconnected | ImapErrorKind::Bye | ImapErrorKind::Network(_)
    )
}
