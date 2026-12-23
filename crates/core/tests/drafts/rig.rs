//! The server with a drafts folder and a trash, the checks of its command log and its mailbox, a
//! client with its database, and a store that lets a test change the mailbox between two steps.

use std::collections::BTreeMap;
use std::num::NonZeroU16;
use std::ops::Deref;
use std::time::Duration;

use mailroost_core::db::Database;
use mailroost_core::db::accounts::{
    self, AccountKind, AccountRowId, NewAccount, SyncLimit as Limit,
};
use mailroost_core::db::mailboxes;
use mailroost_core::db::messages::{self, Address, Message as Stored, MessageId};
use mailroost_core::drafts::{self, DraftChanges, DraftsError, Replaced, Saved};
use mailroost_core::imap::{
    DraftError, DraftKey, DraftMessage, DraftStore, DraftUid, ImapDrafts, ImapError, ImapSource,
    MailSource as _, ServerConfig, Timeouts, TrashUid,
};
use mailroost_core::mime::compose::{Draft, DraftFields, ThreadHeaders};
use mailroost_core::secret_store::{AccountId, InMemorySecretStore, Secret};
use mailroost_core::sync::{SyncOptions, SyncSummary, quick_sync_account, sync_account};
use mailroost_testkit::{FakeServer, Folder, Message, Store};
use tempfile::TempDir;
use tokio::runtime::Runtime;

pub const USER: &str = "user@example.test";
pub const PASSWORD: &str = "sentinel-password-4hd92";

pub const DRAFTS: &str = "Drafts";
pub const TRASH: &str = "Trash";
pub const ALL_MAIL: &str = "[Gmail]/All Mail";
pub const GMAIL_DRAFTS: &str = "[Gmail]/Drafts";
pub const GMAIL_TRASH: &str = "[Gmail]/Trash";

pub fn store() -> Store {
    let mut store = Store::new(USER, PASSWORD);
    store.add_folder(Folder::new("INBOX"));
    store.add_folder(Folder::new(DRAFTS).attribute("\\Drafts"));
    store.add_folder(Folder::new(TRASH).attribute("\\Trash"));
    store.add("INBOX", Message::plain("ordinary", "not a draft"));
    store
}

pub fn gmail_store() -> Store {
    let mut store = Store::new(USER, PASSWORD);
    store.gmail = true;
    store.add_folder(Folder::new("INBOX"));
    store.add_folder(Folder::new(ALL_MAIL).attribute("\\All"));
    store.add_folder(Folder::new(GMAIL_DRAFTS).attribute("\\Drafts"));
    store.add_folder(Folder::new(GMAIL_TRASH).attribute("\\Trash"));
    for n in 0..3 {
        store.add(ALL_MAIL, Message::plain(&format!("ordinary {n}"), "mail"));
    }
    store
}

/// A draft as a mail program of the user leaves it.
pub fn written_by_hand(subject: &str, text: &str) -> Message {
    Message::new(format!(
        "From: User <{USER}>\n\
         To: Anna <anna@example.com>\n\
         Subject: {subject}\n\
         Message-ID: <{subject}@example.test>\n\
         Date: Mon, 15 Jun 2026 12:00:00 +0000\n\
         MIME-Version: 1.0\n\
         Content-Type: text/plain; charset=utf-8\n\
         Content-Transfer-Encoding: 8bit\n\
         \n\
         {text}\n"
    ))
    .flags(["\\Draft"])
}

pub fn person(address: &str) -> Address {
    Address {
        name: None,
        address: address.to_owned(),
    }
}

pub fn draft(subject: &str, text: &str) -> Draft {
    let fields = DraftFields {
        from: Some(person(USER)),
        to: vec![person("anna@example.com")],
        subject: subject.to_owned(),
        text: text.to_owned(),
        ..DraftFields::default()
    };
    Draft::new(fields, ThreadHeaders::default()).unwrap_or_else(|error| panic!("{error}"))
}

pub fn new_text(text: &str) -> DraftChanges {
    DraftChanges {
        text: Some(text.to_owned()),
        ..DraftChanges::default()
    }
}

/// The folder, `UIDVALIDITY`, UID, flags and bytes of one message of the server.
pub type Kept = (String, u32, u32, Vec<String>, Vec<u8>);

/// A server, checked when it goes out of scope.
pub struct Server(FakeServer);

impl Server {
    pub fn start(store: Store) -> Self {
        Self(FakeServer::start(store))
    }

    pub fn mailbox(&self) -> Vec<Kept> {
        self.0.update(|store| {
            store
                .folders
                .iter()
                .flat_map(|folder| {
                    folder.messages.iter().map(|message| {
                        (
                            folder.name.clone(),
                            folder.uid_validity,
                            message.uid,
                            message.flags.iter().cloned().collect(),
                            message.content.clone(),
                        )
                    })
                })
                .collect()
        })
    }

    /// The messages of one folder, as text.
    pub fn contents(&self, folder: &str) -> Vec<String> {
        self.0.update(|store| {
            store
                .folder(folder)
                .messages
                .iter()
                .map(|message| String::from_utf8_lossy(&message.content).into_owned())
                .collect()
        })
    }

    pub fn lines(&self) -> Vec<String> {
        self.0.commands().into_iter().map(|c| c.line).collect()
    }

    pub fn count(&self, verb: &str) -> usize {
        self.lines()
            .iter()
            .filter(|line| line.starts_with(verb))
            .count()
    }

    /// The commands that can change a mailbox, in order, without the folder that was opened.
    pub fn changes(&self) -> Vec<String> {
        self.lines()
            .into_iter()
            .filter(|line| {
                ["APPEND", "SELECT", "UID MOVE"]
                    .iter()
                    .any(|verb| line.starts_with(verb))
            })
            .collect()
    }

    /// Only `APPEND` to the drafts folder, `SELECT` of it and `UID MOVE` of one message out of it
    /// to the trash may change anything.
    pub fn assert_only_drafts_changed(&self) {
        let gmail = self.0.update(|store| store.gmail);
        let (drafts, trash) = if gmail {
            (GMAIL_DRAFTS, GMAIL_TRASH)
        } else {
            (DRAFTS, TRASH)
        };
        let harmless = [
            "CAPABILITY",
            "LOGIN",
            "LIST",
            "EXAMINE",
            "UID SEARCH",
            "UID FETCH",
            "LOGOUT",
        ];
        let mut selected = BTreeMap::new();
        for received in self.0.commands() {
            let line = received.line.as_str();
            let connection = received.connection;
            if line.starts_with("SELECT ") || line.starts_with("EXAMINE ") {
                selected.insert(connection, line.to_owned());
            }
            let marks_read = line.starts_with("UID FETCH") && line.contains("BODY[");
            let known = harmless
                .iter()
                .any(|verb| line == *verb || line.starts_with(&format!("{verb} ")));
            let allowed = if let Some(moved) = line.strip_prefix("UID MOVE ") {
                let (uid, destination) = moved.split_once(' ').expect("a destination");
                uid.parse::<u32>().is_ok()
                    && destination == format!("\"{trash}\"")
                    && selected.get(&connection) == Some(&format!("SELECT \"{drafts}\""))
            } else {
                known && !marks_read
                    || line == format!("SELECT \"{drafts}\"")
                    || line == format!("APPEND \"{drafts}\" <content>")
            };
            assert!(allowed, "sent to the server: {line}");
        }
    }
}

impl Deref for Server {
    type Target = FakeServer;

    fn deref(&self) -> &FakeServer {
        &self.0
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        if !std::thread::panicking() {
            self.assert_only_drafts_changed();
        }
    }
}

fn config(server: &Server) -> ServerConfig {
    let mut config = ServerConfig::new(
        server.host(),
        NonZeroU16::new(server.port()).expect("a port"),
    );
    config.extra_roots = vec![server.ca_der()];
    config.timeouts = Timeouts {
        connect: Duration::from_secs(10),
        idle: Duration::from_secs(10),
        command: Duration::from_secs(3),
    };
    config
}

pub fn mail_connector(
    server: &Server,
) -> impl AsyncFnMut() -> Result<ImapSource, ImapError> + use<> {
    let config = config(server);
    async move || {
        let mut source = ImapSource::new(config.clone());
        source.login(USER, &Secret::new(PASSWORD)).await?;
        Ok(source)
    }
}

/// What a test does to the mailbox after a command of the drafts session.
type Hook<'a> = Box<dyn FnOnce(&FakeServer) + Send + 'a>;

/// The drafts session of the program, with a change of the mailbox after its `APPEND`, as another
/// mail program could make it at that moment.
pub struct Meddled<'a> {
    inner: ImapDrafts,
    server: &'a FakeServer,
    after_append: Option<Hook<'a>>,
    after_move: Option<Hook<'a>>,
}

impl DraftStore for Meddled<'_> {
    async fn login(&mut self, user: &str, password: &Secret) -> Result<(), DraftError> {
        self.inner.login(user, password).await
    }

    fn check_replacement(&self) -> Result<(), DraftError> {
        self.inner.check_replacement()
    }

    fn drafts_folder(&self) -> Result<&str, DraftError> {
        self.inner.drafts_folder()
    }

    async fn append(&mut self, content: &[u8]) -> Result<Option<DraftUid>, DraftError> {
        let appended = self.inner.append(content).await;
        if let Some(meddle) = self.after_append.take() {
            meddle(self.server);
        }
        appended
    }

    async fn find(&mut self, key: DraftKey<'_>) -> Result<Vec<DraftUid>, DraftError> {
        self.inner.find(key).await
    }

    async fn fetch(&mut self, at: DraftUid) -> Result<Option<DraftMessage>, DraftError> {
        self.inner.fetch(at).await
    }

    async fn in_trash(&mut self, key: DraftKey<'_>, content: &[u8]) -> Result<bool, DraftError> {
        self.inner.in_trash(key, content).await
    }

    async fn move_to_trash(&mut self, at: DraftUid) -> Result<Option<TrashUid>, DraftError> {
        let moved = self.inner.move_to_trash(at).await;
        if let Some(meddle) = self.after_move.take() {
            meddle(self.server);
        }
        moved
    }

    async fn logout(&mut self) -> Result<(), DraftError> {
        self.inner.logout().await
    }
}

pub fn drafts_connector<'a>(
    server: &'a Server,
    after_append: Option<Hook<'a>>,
) -> impl AsyncFnMut() -> Result<Meddled<'a>, DraftError> {
    meddled_connector(server, after_append, None)
}

fn meddled_connector<'a>(
    server: &'a Server,
    after_append: Option<Hook<'a>>,
    after_move: Option<Hook<'a>>,
) -> impl AsyncFnMut() -> Result<Meddled<'a>, DraftError> {
    let config = config(server);
    let gmail = server.update(|store| store.gmail);
    let mut after_append = after_append;
    let mut after_move = after_move;
    async move || {
        let mut inner = ImapDrafts::new(config.clone(), gmail);
        inner.login(USER, &Secret::new(PASSWORD)).await?;
        Ok(Meddled {
            inner,
            server: &server.0,
            after_append: after_append.take(),
            after_move: after_move.take(),
        })
    }
}

pub struct Client {
    directory: TempDir,
    secrets: InMemorySecretStore,
    pub database: Database,
    pub account: AccountRowId,
    runtime: Runtime,
}

impl Client {
    pub fn new(server: &Server) -> Self {
        let directory = TempDir::new().expect("a temporary directory");
        let secrets = InMemorySecretStore::new();
        let database = Database::open(directory.path(), &secrets).expect("open the database");
        let account = accounts::insert(
            database.connection(),
            &NewAccount {
                uuid: AccountId::random().expect("a random id"),
                kind: if server.update(|store| store.gmail) {
                    AccountKind::Gmail
                } else {
                    AccountKind::Imap
                },
                host: "localhost".to_owned(),
                port: NonZeroU16::new(server.port()).expect("a port"),
                login: USER.to_owned(),
                limit: Limit::Full,
            },
        )
        .expect("add the account");
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("a runtime");
        Self {
            directory,
            secrets,
            database,
            account,
            runtime,
        }
    }

    /// The same data directory, as another process would open it.
    pub fn open_again(&self) -> Database {
        Database::open(self.directory.path(), &self.secrets).expect("open the database again")
    }

    pub fn sync(&mut self, server: &Server) -> SyncSummary {
        self.runtime
            .block_on(sync_account(
                &mut self.database,
                self.account,
                mail_connector(server),
                &SyncOptions::default(),
                |_| {},
            ))
            .expect("sync")
    }

    pub fn quick(&mut self, server: &Server) {
        self.runtime
            .block_on(quick_sync_account(
                &mut self.database,
                self.account,
                mail_connector(server),
            ))
            .expect("a quick pass");
    }

    pub fn create(&mut self, server: &Server, draft: &Draft) -> Result<Saved, DraftsError> {
        self.runtime.block_on(drafts::create(
            &mut self.database,
            self.account,
            drafts_connector(server, None),
            mail_connector(server),
            draft,
        ))
    }

    pub fn update(
        &mut self,
        server: &Server,
        message: MessageId,
        changes: &DraftChanges,
    ) -> Result<Replaced, DraftsError> {
        self.update_meddled(server, message, changes, None)
    }

    pub fn update_meddled(
        &mut self,
        server: &Server,
        message: MessageId,
        changes: &DraftChanges,
        after_append: Option<Hook<'_>>,
    ) -> Result<Replaced, DraftsError> {
        self.runtime.block_on(drafts::update(
            &mut self.database,
            message,
            drafts_connector(server, after_append),
            mail_connector(server),
            changes,
        ))
    }

    /// [`Self::update`] with a change of the mailbox right after the `UID MOVE` was tried.
    pub fn update_meddled_at_move(
        &mut self,
        server: &Server,
        message: MessageId,
        changes: &DraftChanges,
        after_move: Hook<'_>,
    ) -> Result<Replaced, DraftsError> {
        self.runtime.block_on(drafts::update(
            &mut self.database,
            message,
            meddled_connector(server, None, Some(after_move)),
            mail_connector(server),
            changes,
        ))
    }

    /// Every stored message that has a position, once each.
    pub fn stored(&self) -> BTreeMap<i64, Stored> {
        let connection = self.database.connection();
        let mut stored = BTreeMap::new();
        for mailbox in mailboxes::list(connection, self.account).expect("folders") {
            for (_, id, _) in messages::locations(connection, mailbox.id).expect("locations") {
                let message = messages::read(connection, id)
                    .expect("read")
                    .expect("a location points at a message");
                stored.insert(id.0, message);
            }
        }
        stored
    }

    /// The number of the only stored message with this subject.
    pub fn number(&self, subject: &str) -> MessageId {
        let found: Vec<i64> = self
            .stored()
            .into_iter()
            .filter(|(_, message)| message.text.subject == subject)
            .map(|(id, _)| id)
            .collect();
        assert_eq!(found.len(), 1, "{subject}");
        MessageId(found[0])
    }

    pub fn exists(&self, message: MessageId) -> bool {
        messages::read(self.database.connection(), message)
            .expect("read")
            .is_some()
    }
}
