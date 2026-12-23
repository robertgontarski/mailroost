//! Access to an IMAP server. [`MailSource`] changes nothing there; the only changes are those of
//! [`DraftStore`].

mod date;
mod drafts;
mod error;
mod guard;
mod names;
mod request;
mod response;
mod session;
mod tls;

use std::collections::BTreeSet;
use std::num::NonZeroU16;
use std::time::Duration;

use tokio::task::AbortHandle;

use crate::secret_store::Secret;

pub use drafts::{
    DraftError, DraftKey, DraftMessage, DraftRefusal, DraftStore, DraftUid, ImapDrafts, TrashUid,
};
pub use error::{Command, ImapError, ImapErrorKind, ServerCode};
pub(crate) use names::{USUAL_TRASH, is_one_of, usual_leaf};
pub use request::{FetchRequest, MailboxName, PartNumber, SearchCriteria, Section, Uid, UidSet};
pub use response::{
    BodyPart, Capabilities, ExaminedMailbox, Fetched, FetchedMessage, ListedMailbox,
    MailboxAttribute, MessageError, MessageFlags, TransferEncoding,
};

use session::Connection;

/// Everything a caller can do with a mail server; none of it changes anything there.
///
/// An error of a sent request closes the session, and `login` opens a new one. A folder has to be
/// examined again after that.
pub trait MailSource: Send {
    /// Connects and authenticates, replacing any open session.
    fn login(
        &mut self,
        user: &str,
        password: &Secret,
    ) -> impl Future<Output = Result<(), ImapError>> + Send;

    fn capabilities(&mut self) -> impl Future<Output = Result<Capabilities, ImapError>> + Send;

    fn list(&mut self) -> impl Future<Output = Result<Vec<ListedMailbox>, ImapError>> + Send;

    fn examine(
        &mut self,
        mailbox: &MailboxName,
    ) -> impl Future<Output = Result<ExaminedMailbox, ImapError>> + Send;

    fn search(
        &mut self,
        criteria: &SearchCriteria,
    ) -> impl Future<Output = Result<BTreeSet<Uid>, ImapError>> + Send;

    fn fetch(
        &mut self,
        request: &FetchRequest,
    ) -> impl Future<Output = Result<Fetched, ImapError>> + Send;

    fn logout(&mut self) -> impl Future<Output = Result<(), ImapError>> + Send;
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Timeouts {
    /// TCP connection and TLS handshake together.
    pub connect: Duration,
    /// Silence while an answer is awaited, counted from the last bytes received.
    pub idle: Duration,
    /// One command from start to finish.
    pub command: Duration,
}

impl Default for Timeouts {
    fn default() -> Self {
        Self {
            connect: Duration::from_secs(30),
            idle: Duration::from_secs(60),
            command: Duration::from_secs(600),
        }
    }
}

/// The durations of one `IDLE`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct IdleTimings {
    /// How long one `IDLE` lasts before it is ended to be started again. Also the longest a dead
    /// connection goes unnoticed, `reply` aside.
    pub renewal: Duration,
    /// Each answer the server owes: to the start of `IDLE` and to `DONE`.
    pub reply: Duration,
}

impl Default for IdleTimings {
    fn default() -> Self {
        Self {
            renewal: Duration::from_secs(9 * 60),
            reply: Duration::from_secs(30),
        }
    }
}

/// Why a wait for changes ended. The session stays open in every case.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum IdleOutcome {
    /// The server announced that the examined folder changed.
    Changed,
    /// Nothing happened for `IdleTimings::renewal`; wait again.
    RenewalDue,
    /// The caller asked to stop. `changed` keeps an announcement that arrived all the same.
    Stopped { changed: bool },
    /// The server cannot `IDLE`; the folder has to be looked at from time to time.
    Unsupported,
}

/// How much memory the server can make this client use.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Limits {
    /// One response, its literals included.
    pub response_bytes: usize,
    /// All untagged responses of one command.
    pub command_bytes: usize,
}

impl Default for Limits {
    fn default() -> Self {
        Self {
            response_bytes: 64 * 1024 * 1024,
            command_bytes: 256 * 1024 * 1024,
        }
    }
}

/// Where to connect. TLS starts with the connection; there is no unencrypted path.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ServerConfig {
    pub host: String,
    pub port: NonZeroU16,
    /// Certificate authorities in DER form, trusted besides those of the system.
    pub extra_roots: Vec<Vec<u8>>,
    pub timeouts: Timeouts,
    pub limits: Limits,
}

impl ServerConfig {
    pub const DEFAULT_PORT: NonZeroU16 = NonZeroU16::new(993).expect("993 is not zero");

    pub fn new(host: impl Into<String>, port: NonZeroU16) -> Self {
        Self {
            host: host.into(),
            port,
            extra_roots: Vec::new(),
            timeouts: Timeouts::default(),
            limits: Limits::default(),
        }
    }
}

/// An IMAP server. Each request runs in its own `tokio` task, so a panic of the parser loses the
/// session and nothing else.
pub struct ImapSource {
    config: ServerConfig,
    connection: Option<Connection>,
}

impl ImapSource {
    pub fn new(config: ServerConfig) -> Self {
        Self {
            config,
            connection: None,
        }
    }

    async fn run(
        &mut self,
        command: Command,
        line: String,
    ) -> Result<Vec<response::Untagged>, ImapError> {
        // why: taken out, so that an error, a panic or a dropped future leaves no session behind
        let mut connection = self
            .connection
            .take()
            .ok_or(ImapError::new(command, ImapErrorKind::NotConnected))?;
        let task = tokio::spawn(async move {
            let responses = connection.run(command, &line).await;
            (connection, responses)
        });
        // why: nothing is changed by a request of this source, and a caller that gave up would
        // otherwise leave the connection open for as long as a command may take
        let _abort = AbortOnDrop(task.abort_handle());
        let (connection, responses) = task
            .await
            .map_err(|_| ImapError::new(command, ImapErrorKind::Panic))?;
        let responses = responses?;
        if command != Command::Logout {
            self.connection = Some(connection);
        }
        Ok(responses)
    }

    /// Waits until the examined folder changes, the renewal is due or `stop` completes.
    ///
    /// Call it right after `examine`, and again after each wait: announcements that arrived in
    /// between are reported by the next call. `stop` is watched only until the wait is over, so
    /// its cause has to stay visible to the caller. Dropping the returned future closes the
    /// session.
    pub async fn idle(
        &mut self,
        timings: IdleTimings,
        stop: impl Future<Output = ()> + Send + 'static,
    ) -> Result<IdleOutcome, ImapError> {
        let command = Command::Idle;
        let mut connection = self
            .connection
            .take()
            .ok_or(ImapError::new(command, ImapErrorKind::NotConnected))?;
        let task = tokio::spawn(async move {
            let outcome = connection.idle(timings, stop).await;
            (connection, outcome)
        });
        // why: a wait lasts minutes, too long to leave running for a caller that gave up
        let _abort = AbortOnDrop(task.abort_handle());
        let (connection, outcome) = task
            .await
            .map_err(|_| ImapError::new(command, ImapErrorKind::Panic))?;
        let outcome = outcome?;
        self.connection = Some(connection);
        Ok(outcome)
    }

    /// Closes the session when a successful answer does not hold what it has to.
    fn require<T>(&mut self, command: Command, value: Option<T>) -> Result<T, ImapError> {
        value.ok_or_else(|| {
            self.connection = None;
            ImapError::new(command, ImapErrorKind::Protocol)
        })
    }
}

struct AbortOnDrop(AbortHandle);

impl Drop for AbortOnDrop {
    fn drop(&mut self) {
        self.0.abort();
    }
}

impl MailSource for ImapSource {
    async fn login(&mut self, user: &str, password: &Secret) -> Result<(), ImapError> {
        self.connection = None;
        let refused = ImapError::new(Command::Login, ImapErrorKind::InvalidInput);
        let password = str::from_utf8(password.expose()).map_err(|_| refused)?;
        if !request::sendable(user) || !request::sendable(password) {
            return Err(refused);
        }
        let config = self.config.clone();
        let user = user.to_owned();
        let password = password.to_owned();
        let task = tokio::spawn(async move { Connection::open(&config, &user, &password).await });
        let connection = task
            .await
            .map_err(|_| ImapError::new(Command::Login, ImapErrorKind::Panic))??;
        self.connection = Some(connection);
        Ok(())
    }

    async fn capabilities(&mut self) -> Result<Capabilities, ImapError> {
        let command = Command::Capability;
        let responses = self.run(command, "CAPABILITY".to_owned()).await?;
        self.require(command, response::capabilities(responses))
    }

    async fn list(&mut self) -> Result<Vec<ListedMailbox>, ImapError> {
        let command = Command::List;
        let responses = self.run(command, "LIST \"\" \"*\"".to_owned()).await?;
        self.require(command, response::mailboxes(responses))
    }

    async fn examine(&mut self, mailbox: &MailboxName) -> Result<ExaminedMailbox, ImapError> {
        let command = Command::Examine;
        let line = format!("EXAMINE {}", request::quoted(mailbox.raw()));
        let responses = self.run(command, line).await?;
        self.require(command, response::examined(&responses))
    }

    async fn search(&mut self, criteria: &SearchCriteria) -> Result<BTreeSet<Uid>, ImapError> {
        let command = Command::Search;
        let responses = self.run(command, criteria.command()).await?;
        let wanted = match criteria {
            SearchCriteria::All => None,
            SearchCriteria::Uids(uids) => Some(uids),
        };
        self.require(command, response::search_result(&responses, wanted))
    }

    async fn fetch(&mut self, request: &FetchRequest) -> Result<Fetched, ImapError> {
        let command = Command::Fetch;
        let line = request
            .command()
            .ok_or(ImapError::new(command, ImapErrorKind::InvalidInput))?;
        let responses = self.run(command, line).await?;
        self.require(command, response::collect(responses, request))
    }

    async fn logout(&mut self) -> Result<(), ImapError> {
        self.run(Command::Logout, "LOGOUT".to_owned()).await?;
        Ok(())
    }
}
