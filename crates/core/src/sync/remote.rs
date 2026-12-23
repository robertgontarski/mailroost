//! The server as synchronization uses it: a session that is replaced after every failure.

use std::collections::BTreeSet;
use std::time::Duration;

use super::SyncError;
use crate::db::mailboxes::UidValidity;
use crate::imap::{
    ExaminedMailbox, FetchRequest, Fetched, FetchedMessage, ImapError, ImapErrorKind,
    ListedMailbox, MailSource, MailboxName, SearchCriteria, ServerCode, Uid, UidSet,
};

const CONNECT_TRIES: u32 = 3;
const CONNECT_PAUSE: Duration = Duration::from_millis(250);
/// Tries of one request whose connection is lost.
const TRIES: u32 = 3;
const BATCH: usize = 1000;
/// Failed requests in a row; halving a batch down to one message takes about ten.
const MAX_BATCH_FAILURES: u32 = 30;

#[derive(Debug)]
pub(super) enum Failure {
    /// The run cannot go on.
    Fatal(SyncError),
    /// One request failed; the next one gets a new session.
    Request(ImapError),
    /// The folder no longer has the `UIDVALIDITY` the request was made for.
    Changed,
}

/// Why a repeated request gave up.
pub(super) enum Stop {
    Changed,
    End(SyncError),
}

/// The connection was lost, as opposed to the server answering something unusable.
pub(super) fn lost(error: ImapError) -> bool {
    matches!(
        error.kind,
        ImapErrorKind::Disconnected
            | ImapErrorKind::Timeout
            | ImapErrorKind::Bye
            | ImapErrorKind::Network(_)
    )
}

/// What ends the run at once, because repeating it would not help or would make it worse.
fn fatal(error: ImapError) -> Option<SyncError> {
    use ServerCode as C;
    // why: whatever code a server adds to it, a refused login is not something to wait out
    if error.kind == ImapErrorKind::LoginRefused {
        return Some(SyncError::Imap(error));
    }
    if matches!(
        error.code,
        Some(
            C::Alert
                | C::ContactAdmin
                | C::Limit
                | C::OverQuota
                | C::Throttled
                | C::Unavailable
                | C::WebAlert
        )
    ) {
        return Some(SyncError::ServerRefused(error));
    }
    matches!(
        error.kind,
        ImapErrorKind::CertificateRefused
            | ImapErrorKind::InvalidInput
            | ImapErrorKind::NotConnected
    )
    .then_some(SyncError::Imap(error))
}

fn failure(error: ImapError) -> Failure {
    fatal(error).map_or(Failure::Request(error), Failure::Fatal)
}

struct Session<S> {
    source: S,
    examined: Option<(MailboxName, ExaminedMailbox)>,
}

pub(super) struct Remote<S, C> {
    connect: C,
    // why: taken out for each request, so that a failed one leaves no session behind
    session: Option<Session<S>>,
}

impl<S: MailSource, C: AsyncFnMut() -> Result<S, ImapError>> Remote<S, C> {
    pub(super) fn new(connect: C) -> Self {
        Self {
            connect,
            session: None,
        }
    }

    pub(super) fn connected(&self) -> bool {
        self.session.is_some()
    }

    async fn session(&mut self) -> Result<Session<S>, Failure> {
        if let Some(session) = self.session.take() {
            return Ok(session);
        }
        let mut tries = 1;
        loop {
            match (self.connect)().await {
                Ok(source) => {
                    return Ok(Session {
                        source,
                        examined: None,
                    });
                }
                Err(error) => {
                    if let Some(end) = fatal(error) {
                        return Err(Failure::Fatal(end));
                    }
                    if tries >= CONNECT_TRIES {
                        return Err(Failure::Fatal(SyncError::Imap(error)));
                    }
                    tokio::time::sleep(CONNECT_PAUSE * tries).await;
                    tries += 1;
                }
            }
        }
    }

    pub(super) async fn has_capability(&mut self, name: &str) -> Result<bool, Failure> {
        let mut session = self.session().await?;
        let capabilities = session.source.capabilities().await.map_err(failure)?;
        self.session = Some(session);
        Ok(capabilities.has(name))
    }

    pub(super) async fn list(&mut self) -> Result<Vec<ListedMailbox>, Failure> {
        let mut session = self.session().await?;
        let folders = session.source.list().await.map_err(failure)?;
        self.session = Some(session);
        Ok(folders)
    }

    /// Opens the folder, unless the session has it open already.
    pub(super) async fn examine(
        &mut self,
        folder: &MailboxName,
    ) -> Result<ExaminedMailbox, Failure> {
        let mut session = self.session().await?;
        let examined = match &session.examined {
            Some((open, examined)) if open == folder => *examined,
            _ => {
                let examined = session.source.examine(folder).await.map_err(failure)?;
                session.examined = Some((folder.clone(), examined));
                examined
            }
        };
        self.session = Some(session);
        Ok(examined)
    }

    // why: a new session opens the folder again, and its UIDs may have changed meaning meanwhile
    async fn examine_unchanged(
        &mut self,
        folder: &MailboxName,
        uidvalidity: UidValidity,
    ) -> Result<(), Failure> {
        if self.examine(folder).await?.uid_validity == uidvalidity {
            Ok(())
        } else {
            Err(Failure::Changed)
        }
    }

    pub(super) async fn search(
        &mut self,
        folder: &MailboxName,
        uidvalidity: UidValidity,
        criteria: &SearchCriteria,
    ) -> Result<BTreeSet<Uid>, Failure> {
        self.examine_unchanged(folder, uidvalidity).await?;
        let mut session = self.session().await?;
        let uids = session.source.search(criteria).await.map_err(failure)?;
        self.session = Some(session);
        Ok(uids)
    }

    pub(super) async fn fetch(
        &mut self,
        folder: &MailboxName,
        uidvalidity: UidValidity,
        request: &FetchRequest,
    ) -> Result<Fetched, Failure> {
        self.examine_unchanged(folder, uidvalidity).await?;
        let mut session = self.session().await?;
        let fetched = session.source.fetch(request).await.map_err(failure)?;
        self.session = Some(session);
        Ok(fetched)
    }

    pub(super) async fn logout(&mut self) {
        if let Some(mut session) = self.session.take() {
            // why: everything is stored by now, so a failed goodbye changes nothing
            session.source.logout().await.ok();
        }
    }
}

/// Repeats a request whose connection was lost.
pub(super) async fn retried<T>(
    mut request: impl AsyncFnMut() -> Result<T, Failure>,
) -> Result<T, Stop> {
    let mut tries = 1;
    loop {
        match request().await {
            Ok(value) => return Ok(value),
            Err(Failure::Changed) => return Err(Stop::Changed),
            Err(Failure::Fatal(error)) => return Err(Stop::End(error)),
            Err(Failure::Request(error)) if lost(error) && tries < TRIES => tries += 1,
            Err(Failure::Request(error)) => return Err(Stop::End(SyncError::Imap(error))),
        }
    }
}

/// Fetches metadata of many messages, halving a batch that fails. `answered` gets `None` for a
/// message that cannot be read, and nothing for one the server leaves out of an `OK` answer.
pub(super) async fn fetch_each<S: MailSource, C: AsyncFnMut() -> Result<S, ImapError>>(
    remote: &mut Remote<S, C>,
    folder: &MailboxName,
    uidvalidity: UidValidity,
    uids: &[Uid],
    wanted: impl Fn(UidSet) -> FetchRequest,
    mut answered: impl FnMut(Uid, Option<FetchedMessage>),
    mut between: impl AsyncFnMut() -> Result<(), SyncError>,
) -> Result<(), Stop> {
    let mut work: Vec<(&[Uid], u32)> = uids.chunks(BATCH).map(|batch| (batch, 0)).collect();
    let mut failures = 0;
    while let Some((batch, losses)) = work.pop() {
        let Some(set) = UidSet::new(batch.iter().copied()) else {
            continue;
        };
        match remote.fetch(folder, uidvalidity, &wanted(set)).await {
            Ok(mut fetched) => {
                failures = 0;
                for &uid in batch {
                    if let Some(answer) = fetched.remove(&uid) {
                        answered(uid, answer.ok());
                    }
                }
            }
            Err(Failure::Changed) => return Err(Stop::Changed),
            Err(Failure::Fatal(error)) => return Err(Stop::End(error)),
            Err(Failure::Request(error)) => {
                failures += 1;
                if failures > MAX_BATCH_FAILURES {
                    return Err(Stop::End(SyncError::TooManyFailures));
                }
                if batch.len() > 1 {
                    let (low, high) = batch.split_at(batch.len() / 2);
                    work.push((low, 0));
                    work.push((high, 0));
                } else if lost(error) && losses + 1 < TRIES {
                    work.push((batch, losses + 1));
                } else if lost(error) {
                    return Err(Stop::End(SyncError::Imap(error)));
                } else if let [uid] = batch {
                    answered(*uid, None);
                }
            }
        }
        if !work.is_empty() {
            between().await.map_err(Stop::End)?;
        }
    }
    Ok(())
}

/// [`fetch_each`], then once more for the UIDs left out, as one omission can be a passing fault.
/// Returns those left out both times.
pub(super) async fn fetch_each_asking_again<
    S: MailSource,
    C: AsyncFnMut() -> Result<S, ImapError>,
>(
    remote: &mut Remote<S, C>,
    folder: &MailboxName,
    uidvalidity: UidValidity,
    uids: &[Uid],
    wanted: impl Fn(UidSet) -> FetchRequest,
    mut answered: impl FnMut(Uid, Option<FetchedMessage>),
) -> Result<BTreeSet<Uid>, Stop> {
    let mut left: BTreeSet<Uid> = uids.iter().copied().collect();
    for _ in 0..2 {
        let asked: Vec<Uid> = left.iter().copied().collect();
        fetch_each(
            remote,
            folder,
            uidvalidity,
            &asked,
            &wanted,
            |uid, message| {
                left.remove(&uid);
                answered(uid, message);
            },
            async || Ok(()),
        )
        .await?;
    }
    Ok(left)
}
