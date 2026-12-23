//! Read-only access to an IMAP server.

mod date;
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

use crate::secret_store::Secret;

pub use error::{Command, ImapError, ImapErrorKind, ServerCode};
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
        let (connection, responses) = task
            .await
            .map_err(|_| ImapError::new(command, ImapErrorKind::Panic))?;
        let responses = responses?;
        if command != Command::Logout {
            self.connection = Some(connection);
        }
        Ok(responses)
    }

    /// Closes the session when a successful answer does not hold what it has to.
    fn require<T>(&mut self, command: Command, value: Option<T>) -> Result<T, ImapError> {
        value.ok_or_else(|| {
            self.connection = None;
            ImapError::new(command, ImapErrorKind::Protocol)
        })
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
