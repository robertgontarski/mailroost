use std::collections::BTreeSet;
use std::num::{NonZeroU16, NonZeroU32};
use std::ops::{ControlFlow, Deref, DerefMut};
use std::sync::Arc;
use std::time::Duration;

use mailroost_core::db::Database;
use mailroost_core::db::accounts::{
    self, AccountKind, AccountRowId, NewAccount, SinceDate, SyncLimit,
};
use mailroost_core::db::mailboxes;
use mailroost_core::db::messages::{self, BodyState};
use mailroost_core::db::queue::{self, QueueState};
use mailroost_core::imap::{ImapError, ImapSource, MailSource, ServerConfig, Timeouts};
use mailroost_core::secret_store::{AccountId, InMemorySecretStore, Secret};
use mailroost_core::sync::{
    Paused, Progress, QuickSummary, SyncError, SyncOptions, SyncSummary, quick_sync_account,
    sync_account, sync_account_pausing,
};
use mailroost_testkit::{
    Action, CertificateKind, FakeServer, Fault, Folder, Message, Received, Store,
};
use tempfile::TempDir;

pub const USER: &str = "user@example.test";
pub const PASSWORD: &str = "sentinel-password-4hd92";

/// Commands that leave a mailbox as it is. `EXAMINE` opens a folder read-only.
const HARMLESS: [&str; 7] = [
    "CAPABILITY",
    "LOGIN",
    "LIST",
    "EXAMINE",
    "UID SEARCH",
    "UID FETCH",
    "LOGOUT",
];

pub fn changes_the_server(line: &str) -> bool {
    let line = line.to_ascii_uppercase();
    let known = HARMLESS
        .iter()
        .any(|verb| line == *verb || line.starts_with(&format!("{verb} ")));
    let fetches_without_peek = line.starts_with("UID FETCH")
        && (line.contains("BODY[")
            || line
                .split([' ', '(', ')'])
                .any(|item| matches!(item, "RFC822" | "RFC822.TEXT" | "RFC822.HEADER")));
    !known || fetches_without_peek
}

/// A server, stopped and checked when it goes out of scope.
pub struct Server(FakeServer);

impl Server {
    pub fn start(store: Store) -> Self {
        Self(FakeServer::start(store))
    }

    pub fn start_with(store: Store, certificate: CertificateKind) -> Self {
        Self(FakeServer::start_with(store, certificate))
    }

    pub fn assert_read_only(&self) {
        let changing: Vec<Received> = self
            .0
            .commands()
            .into_iter()
            .filter(|received| changes_the_server(&received.line))
            .collect();
        assert!(changing.is_empty(), "sent to the server: {changing:?}");
    }

    /// The commands so far, which are checked before they are forgotten.
    pub fn take_commands(&self) -> Vec<String> {
        self.assert_read_only();
        let lines = self.0.commands().into_iter().map(|c| c.line).collect();
        self.0.clear_commands();
        lines
    }
}

impl Deref for Server {
    type Target = FakeServer;

    fn deref(&self) -> &FakeServer {
        &self.0
    }
}

impl DerefMut for Server {
    fn deref_mut(&mut self) -> &mut FakeServer {
        &mut self.0
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        if !std::thread::panicking() {
            self.assert_read_only();
        }
    }
}

/// One stored message at one position, without row ids, so that two databases can be compared.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub struct Entry {
    pub folder: String,
    pub uid: u32,
    pub uidvalidity: u32,
    pub row: i64,
    pub seen: bool,
    pub subject: String,
    pub body: String,
    pub addresses: String,
    pub labels: Vec<String>,
    pub attachments: Vec<String>,
    pub complete: bool,
    pub internal_date: Option<i64>,
    pub size: u64,
    pub gmail: Option<u64>,
}

pub fn without_rows(entries: Vec<Entry>) -> Vec<Entry> {
    entries
        .into_iter()
        .map(|entry| Entry { row: 0, ..entry })
        .collect()
}

/// A new logged-in session for each call, as the synchronization asks for one.
pub fn connector(server: &Server) -> impl AsyncFnMut() -> Result<ImapSource, ImapError> + use<> {
    let mut config = ServerConfig::new(
        server.host(),
        NonZeroU16::new(server.port()).expect("a port"),
    );
    config.extra_roots = vec![server.ca_der()];
    let password = Secret::new(PASSWORD);
    async move || {
        let mut source = ImapSource::new(config.clone());
        source.login(USER, &password).await?;
        Ok(source)
    }
}

pub struct Client {
    directory: Arc<TempDir>,
    secrets: Arc<InMemorySecretStore>,
    pub database: Database,
    pub account: AccountRowId,
}

impl Client {
    pub fn new(kind: AccountKind) -> Self {
        let directory = TempDir::new().expect("a temporary directory");
        let secrets = InMemorySecretStore::new();
        let database = Database::open(directory.path(), &secrets).expect("open the database");
        let account = accounts::insert(
            database.connection(),
            &NewAccount {
                uuid: AccountId::random().expect("a random id"),
                kind,
                host: "localhost".to_owned(),
                port: NonZeroU16::new(993).expect("non-zero"),
                login: USER.to_owned(),
                limit: SyncLimit::Full,
            },
        )
        .expect("add the account");
        Self {
            directory: Arc::new(directory),
            secrets: Arc::new(secrets),
            database,
            account,
        }
    }

    /// Another account of the same database, on a connection of its own.
    pub fn another_account(&self) -> Self {
        let mut other = self.open_again();
        other.account = accounts::insert(
            other.database.connection(),
            &NewAccount {
                uuid: AccountId::random().expect("a random id"),
                kind: AccountKind::Imap,
                host: "localhost".to_owned(),
                port: NonZeroU16::new(993).expect("non-zero"),
                login: "second@example.test".to_owned(),
                limit: SyncLimit::Full,
            },
        )
        .expect("add the account");
        other
    }

    /// The same account in the same data directory, as another process would open it.
    pub fn open_again(&self) -> Self {
        let database = Database::open(self.directory.path(), self.secrets.as_ref())
            .expect("open the database again");
        Self {
            directory: Arc::clone(&self.directory),
            secrets: Arc::clone(&self.secrets),
            database,
            account: self.account,
        }
    }

    pub fn quick(&mut self, server: &Server) -> QuickSummary {
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("a runtime")
            .block_on(quick_sync_account(
                &mut self.database,
                self.account,
                connector(server),
            ))
            .expect("a quick pass")
    }

    /// A full run that calls `between` each time it pauses.
    pub fn sync_pausing(
        &mut self,
        server: &Server,
        between: impl AsyncFnMut(Paused<'_>) -> ControlFlow<()>,
    ) -> SyncSummary {
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("a runtime")
            .block_on(sync_account_pausing(
                &mut self.database,
                self.account,
                connector(server),
                &SyncOptions::default(),
                |_| {},
                between,
            ))
            .expect("sync")
    }

    pub fn try_sync_as(
        &mut self,
        server: &Server,
        password: &str,
        options: SyncOptions,
    ) -> Result<SyncSummary, SyncError> {
        self.try_sync_through(server, password, options, |source| source, |_| {})
    }

    /// `wrap` puts something of the test between synchronization and each new session.
    pub fn try_sync_through<S: MailSource>(
        &mut self,
        server: &Server,
        password: &str,
        options: SyncOptions,
        mut wrap: impl FnMut(ImapSource) -> S,
        progress: impl FnMut(Progress),
    ) -> Result<SyncSummary, SyncError> {
        let mut config = ServerConfig::new(
            server.host(),
            NonZeroU16::new(server.port()).expect("a port"),
        );
        config.extra_roots = vec![server.ca_der()];
        config.timeouts = Timeouts {
            connect: Duration::from_secs(10),
            idle: Duration::from_secs(10),
            command: Duration::from_secs(30),
        };
        let password = Secret::new(password);
        let connect = async || -> Result<S, ImapError> {
            let mut source = ImapSource::new(config.clone());
            source.login(USER, &password).await?;
            Ok(wrap(source))
        };
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("a runtime")
            .block_on(sync_account(
                &mut self.database,
                self.account,
                connect,
                &options,
                progress,
            ))
    }

    pub fn try_sync(
        &mut self,
        server: &Server,
        options: SyncOptions,
    ) -> Result<SyncSummary, SyncError> {
        self.try_sync_as(server, PASSWORD, options)
    }

    pub fn sync(&mut self, server: &Server) -> SyncSummary {
        self.try_sync(server, SyncOptions::default()).expect("sync")
    }

    pub fn sync_limited(&mut self, server: &Server, limit: SyncLimit) -> SyncSummary {
        self.try_sync(server, limited(limit)).expect("sync")
    }

    pub fn allow_mass_delete(&mut self, server: &Server) -> SyncSummary {
        let options = SyncOptions {
            allow_mass_delete: true,
            ..SyncOptions::default()
        };
        self.try_sync(server, options).expect("sync")
    }

    /// Every stored position with its message, ordered by folder and UID.
    pub fn entries(&self) -> Vec<Entry> {
        let connection = self.database.connection();
        let mut entries = Vec::new();
        for mailbox in mailboxes::list(connection, self.account).expect("folders") {
            for (position, id, flags) in
                messages::locations(connection, mailbox.id).expect("locations")
            {
                let message = messages::read(connection, id)
                    .expect("read")
                    .expect("a location points at a message");
                entries.push(Entry {
                    folder: mailbox.listing.name.clone(),
                    uid: position.uid.get(),
                    uidvalidity: position.uidvalidity.get(),
                    row: id.0,
                    seen: flags.seen,
                    subject: message.text.subject,
                    body: message.text.body,
                    addresses: format!("{} | {}", message.text.sender, message.text.recipients),
                    labels: message.labels.into_iter().collect(),
                    attachments: message
                        .attachments
                        .into_iter()
                        .map(|a| format!("{} {:?} {}", a.part_number, a.name, a.mime_type))
                        .collect(),
                    complete: message.body_state == BodyState::Complete,
                    internal_date: message.internal_date,
                    size: message.size,
                    gmail: message.gmail.map(|ids| ids.message),
                });
            }
        }
        entries.sort();
        entries
    }

    pub fn subjects(&self) -> BTreeSet<String> {
        self.entries().into_iter().map(|e| e.subject).collect()
    }

    pub fn folder_names(&self) -> BTreeSet<String> {
        mailboxes::list(self.database.connection(), self.account)
            .expect("folders")
            .into_iter()
            .map(|mailbox| mailbox.listing.name)
            .collect()
    }

    /// Stored messages, those without a location included.
    pub fn message_count(&self) -> u64 {
        self.database
            .connection()
            .query_row("SELECT count(*) FROM message", [], |row| {
                row.get::<_, i64>(0)
            })
            .expect("count")
            .unsigned_abs()
    }

    pub fn pending(&self) -> u64 {
        queue::count(
            self.database.connection(),
            self.account,
            QueueState::Pending,
        )
        .expect("count the queue")
    }

    /// The search index agrees with the stored text, and no message is left without a folder.
    pub fn assert_consistent(&self) {
        let connection = self.database.connection();
        connection
            .execute(
                "INSERT INTO message_fts (message_fts, rank) VALUES ('integrity-check', 1)",
                [],
            )
            .expect("the search index is consistent");
        let orphans =
            messages::without_location(connection, self.account).expect("messages without folder");
        assert!(orphans.is_empty(), "messages without a folder: {orphans:?}");
    }
}

pub fn limited(limit: SyncLimit) -> SyncOptions {
    SyncOptions {
        limit: Some(limit),
        ..SyncOptions::default()
    }
}

pub fn newest(count: u32) -> SyncLimit {
    SyncLimit::Newest(NonZeroU32::new(count).expect("non-zero"))
}

pub fn since(date: &str) -> SyncLimit {
    SyncLimit::Since(SinceDate::parse(date).expect("a date"))
}

pub fn store() -> Store {
    Store::new(USER, PASSWORD)
}

pub fn gmail_store() -> Store {
    let mut store = store();
    store.gmail = true;
    store.add_folder(Folder::new("INBOX"));
    store.add_folder(Folder::new("[Gmail]/All Mail").attribute("\\All"));
    store
}

pub const ALL_MAIL: &str = "[Gmail]/All Mail";

/// Message `n`, whose date grows with `n`.
pub fn numbered(n: u32) -> Message {
    let mut message = Message::plain(&format!("message-{n:05}"), &format!("body of message {n}"));
    message.internal_date = Some(format!(
        "{:02}-Jan-2026 {:02}:{:02}:00 +0000",
        1 + n / 1440,
        n / 60 % 24,
        n % 60
    ));
    message
}

pub fn fill(store: &mut Store, folder: &str, numbers: impl IntoIterator<Item = u32>) {
    for n in numbers {
        store.add(folder, numbered(n));
    }
}

pub fn inbox_of(count: u32) -> Store {
    let mut store = store();
    store.add_folder(Folder::new("INBOX"));
    fill(&mut store, "INBOX", 1..=count);
    store
}

pub fn subjects_of(numbers: impl IntoIterator<Item = u32>) -> BTreeSet<String> {
    numbers
        .into_iter()
        .map(|n| format!("message-{n:05}"))
        .collect()
}

/// Lets the first login through, makes `fault` happen once, and refuses every later connection,
/// so that the run cannot repair what the fault did.
pub fn cut_off(server: &Server, fault: Fault) {
    server.inject(fault);
    server.inject(Fault::new("LOGIN", Action::Drop).after(1).always());
}

#[test]
fn the_read_only_check_catches_every_command_that_changes_a_mailbox() {
    for line in [
        "SELECT \"INBOX\"",
        "UID STORE 1 +FLAGS (\\Seen)",
        "STORE 1 +FLAGS (\\Seen)",
        "EXPUNGE",
        "APPEND \"INBOX\" <content>",
        "UID COPY 1 Archive",
        "UID MOVE 1 Archive",
        "CREATE Archive",
        "UID FETCH 1 (UID BODY[])",
        "UID FETCH 1 (UID BODY[1.MIME])",
        "UID FETCH 1 (UID RFC822)",
    ] {
        assert!(changes_the_server(line), "{line}");
    }
    for line in [
        "EXAMINE \"INBOX\"",
        "UID SEARCH ALL",
        "UID FETCH 1 (UID RFC822.SIZE BODY.PEEK[1] BODYSTRUCTURE)",
        "LOGOUT",
    ] {
        assert!(!changes_the_server(line), "{line}");
    }
}
