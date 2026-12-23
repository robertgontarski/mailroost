//! Synchronization against a real Dovecot in Docker:
//! `cargo nextest run -p mailroost-core --test dovecot --run-ignored only`.
//!
//! The mailbox is prepared and inspected through a connection of the test's own, which shares
//! nothing with the client under test but the server.

use std::collections::BTreeSet;
use std::net::Ipv4Addr;
use std::num::NonZeroU16;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use imap_proto::{AttributeValue, Response, Status};
use mailroost_core::db::Database;
use mailroost_core::db::accounts::{self, AccountKind, AccountRowId, NewAccount, SyncLimit};
use mailroost_core::db::mailboxes;
use mailroost_core::db::messages;
use mailroost_core::drafts::{self, DraftChanges, OldVersion};
use mailroost_core::imap::{
    DraftError, DraftStore as _, IdleOutcome, IdleTimings, ImapDrafts, ImapError, ImapSource,
    MailSource as _, MailboxName, ServerConfig,
};
use mailroost_core::mime::compose::{Draft, DraftFields, ThreadHeaders};
use mailroost_core::secret_store::{AccountId, InMemorySecretStore, Secret};
use mailroost_core::sync::{SyncOptions, SyncSummary, sync_account};
use mailroost_testkit::{CertificateKind, Identity};
use rustls::pki_types::{CertificateDer, ServerName};
use tempfile::TempDir;
use testcontainers::core::IntoContainerPort as _;
use testcontainers::runners::AsyncRunner as _;
use testcontainers::{ContainerAsync, CopyTargetOptions, GenericImage, ImageExt as _};
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
use tokio::net::{TcpListener, TcpStream};
use tokio_rustls::TlsConnector;
use tokio_rustls::client::TlsStream;

const IMAGE: &str = "dovecot/dovecot";
const TAG: &str = "2.4.5@sha256:9d18926dae1304cc7daff288c62bb85dbb438375bfa52ee025c47d6eed1863bd";
const PORT: u16 = 31993;
const USER: &str = "tester";

type Session = async_imap::Session<TlsStream<TcpStream>>;

struct Dovecot {
    container: ContainerAsync<GenericImage>,
    port: NonZeroU16,
    ca: Vec<u8>,
    password: String,
}

impl Dovecot {
    async fn start() -> Self {
        let identity = Identity::new(CertificateKind::Valid);
        let password = format!(
            "generated-{}",
            AccountId::random().expect("random bytes").as_str()
        );
        // why: the server runs as its own user in the container and has to read both files
        let file = |path: &str| CopyTargetOptions::new(path).with_mode(0o644);
        let container = GenericImage::new(IMAGE, TAG)
            .with_exposed_port(PORT.tcp())
            .with_env_var("USER_PASSWORD", format!("{{PLAIN}}{password}"))
            .with_copy_to(
                file("/etc/dovecot/ssl/tls.crt"),
                identity.certificate_pem.into_bytes(),
            )
            .with_copy_to(
                file("/etc/dovecot/ssl/tls.key"),
                identity.key_pem.into_bytes(),
            )
            .start()
            .await
            .expect("Docker has to run the Dovecot container");
        let port = container
            .get_host_port_ipv4(PORT.tcp())
            .await
            .expect("the published port");
        let dovecot = Self {
            container,
            port: NonZeroU16::new(port).expect("a port"),
            ca: identity.ca_der,
            password,
        };

        let started = Instant::now();
        while dovecot.connect().await.is_err() {
            assert!(
                started.elapsed() < Duration::from_secs(60),
                "Dovecot did not start"
            );
            // why: nothing announces readiness but a login that works
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        dovecot
    }

    /// The connection of the test: it prepares the mailbox and looks at it from outside.
    async fn connect(&self) -> Result<Session, String> {
        let mut roots = rustls::RootCertStore::empty();
        roots
            .add(CertificateDer::from(self.ca.clone()))
            .expect("the authority");
        let provider = Arc::new(rustls::crypto::aws_lc_rs::default_provider());
        let config = rustls::ClientConfig::builder_with_provider(provider)
            .with_safe_default_protocol_versions()
            .expect("protocols")
            .with_root_certificates(roots)
            .with_no_client_auth();
        let tcp = TcpStream::connect((Ipv4Addr::LOCALHOST, self.port.get()))
            .await
            .map_err(|error| error.to_string())?;
        let tls = TlsConnector::from(Arc::new(config))
            .connect(ServerName::try_from("127.0.0.1").expect("a name"), tcp)
            .await
            .map_err(|error| error.to_string())?;
        let mut client = async_imap::Client::new(tls);
        client
            .read_response()
            .await
            .map_err(|error| error.to_string())?
            .ok_or("no greeting")?;
        client
            .login(USER, &self.password)
            .await
            .map_err(|(error, _)| error.to_string())
    }
}

struct Client {
    _directory: TempDir,
    database: Database,
    account: AccountRowId,
}

impl Client {
    fn new(dovecot: &Dovecot) -> Self {
        let directory = TempDir::new().expect("a temporary directory");
        let database = Database::open(directory.path(), &InMemorySecretStore::new())
            .expect("open the database");
        let account = accounts::insert(
            database.connection(),
            &NewAccount {
                uuid: AccountId::random().expect("a random id"),
                kind: AccountKind::Imap,
                host: "127.0.0.1".to_owned(),
                port: dovecot.port,
                login: USER.to_owned(),
                limit: SyncLimit::Full,
            },
        )
        .expect("add the account");
        Self {
            _directory: directory,
            database,
            account,
        }
    }

    async fn sync(&mut self, dovecot: &Dovecot) -> SyncSummary {
        let mut config = ServerConfig::new("127.0.0.1", dovecot.port);
        config.extra_roots = vec![dovecot.ca.clone()];
        let password = Secret::new(dovecot.password.as_str());
        let connect = async || -> Result<ImapSource, ImapError> {
            let mut source = ImapSource::new(config.clone());
            source.login(USER, &password).await?;
            Ok(source)
        };
        sync_account(
            &mut self.database,
            self.account,
            connect,
            &SyncOptions::default(),
            |_| {},
        )
        .await
        .expect("sync")
    }

    /// Folder, subject, text and read state of every stored message.
    fn stored(&self) -> Vec<(String, String, String, bool)> {
        let connection = self.database.connection();
        let mut stored = Vec::new();
        for mailbox in mailboxes::list(connection, self.account).expect("folders") {
            for (_, id, flags) in messages::locations(connection, mailbox.id).expect("locations") {
                let message = messages::read(connection, id)
                    .expect("read")
                    .expect("the message");
                stored.push((
                    mailbox.listing.name.clone(),
                    message.text.subject,
                    message.text.body.trim_end().to_owned(),
                    flags.seen,
                ));
            }
        }
        stored.sort();
        stored
    }
}

fn entry(folder: &str, subject: &str, body: &str, seen: bool) -> (String, String, String, bool) {
    (folder.to_owned(), subject.to_owned(), body.to_owned(), seen)
}

const PLAIN: &str = "From: Anna <anna@example.com>\r\nTo: tester@example.com\r\n\
    Subject: pierwsza\r\nMIME-Version: 1.0\r\nContent-Type: text/plain; charset=utf-8\r\n\
    \r\nPierwsza.\r\n";

const POLISH: &str = "From: jan@example.com\r\nTo: tester@example.com\r\n\
    Subject: =?utf-8?B?xbzDs8WCdw==?=\r\nMIME-Version: 1.0\r\n\
    Content-Type: multipart/mixed; boundary=b\r\n\r\n\
    --b\r\nContent-Type: text/plain; charset=iso-8859-2\r\n\
    Content-Transfer-Encoding: quoted-printable\r\n\r\nZa=BF=F3=B3=E6.\r\n\
    --b\r\nContent-Type: application/pdf; name=\"a.pdf\"\r\n\
    Content-Disposition: attachment; filename=\"a.pdf\"\r\n\
    Content-Transfer-Encoding: base64\r\n\r\nSGVsbG8=\r\n--b--\r\n";

const ARCHIVED: &str = "From: ola@example.com\r\nSubject: archiwalna\r\n\r\nArchiwum.\r\n";

async fn append(session: &mut Session, folder: &str, message: &str) {
    session
        .append(folder, None, None, message)
        .await
        .expect("append");
}

/// The UIDs a second, independent connection sees as read.
async fn read_on_the_server(dovecot: &Dovecot, folder: &str) -> BTreeSet<u32> {
    let mut session = dovecot.connect().await.expect("a second connection");
    session.examine(folder).await.expect("examine");
    let seen = session.uid_search("SEEN").await.expect("search");
    session.logout().await.expect("logout");
    seen.into_iter().collect()
}

#[test]
#[ignore = "needs Docker"]
fn dovecot_full_run_unread_mail_deletion_and_a_new_uidvalidity() {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("a runtime");
    runtime.block_on(async {
        let dovecot = Dovecot::start().await;
        let mut setup = dovecot.connect().await.expect("connect");
        setup.create("Archive").await.expect("create");
        append(&mut setup, "INBOX", PLAIN).await;
        append(&mut setup, "INBOX", POLISH).await;
        append(&mut setup, "Archive", ARCHIVED).await;
        let mut client = Client::new(&dovecot);
        let everything = [
            entry("Archive", "archiwalna", "Archiwum.", false),
            entry("INBOX", "pierwsza", "Pierwsza.", false),
            entry("INBOX", "żółw", "Zażółć.", false),
        ];

        assert_eq!(client.sync(&dovecot).await.downloaded, 3);
        assert_eq!(client.stored(), everything);
        assert_eq!(client.sync(&dovecot).await.downloaded, 0);
        assert_eq!(client.stored(), everything);
        for folder in ["INBOX", "Archive"] {
            assert!(read_on_the_server(&dovecot, folder).await.is_empty());
        }

        setup.select("INBOX").await.expect("select");
        setup
            .run_command_and_check_ok("UID STORE 2 +FLAGS (\\Seen)")
            .await
            .expect("mark read");
        setup
            .run_command_and_check_ok("UID STORE 1 +FLAGS (\\Deleted)")
            .await
            .expect("mark deleted");
        setup
            .run_command_and_check_ok("EXPUNGE")
            .await
            .expect("expunge");
        let summary = client.sync(&dovecot).await;
        assert_eq!((summary.removed, summary.updated), (1, 1));
        assert_eq!(
            client.stored(),
            [
                entry("Archive", "archiwalna", "Archiwum.", false),
                entry("INBOX", "żółw", "Zażółć.", true),
            ]
        );

        let before = setup
            .examine("Archive")
            .await
            .expect("examine")
            .uid_validity;
        // why: Dovecot drops a session whose open folder is deleted
        setup.examine("INBOX").await.expect("leave the folder");
        setup.delete("Archive").await.expect("delete");
        setup.create("Archive").await.expect("create");
        append(&mut setup, "Archive", ARCHIVED).await;
        let after = setup
            .examine("Archive")
            .await
            .expect("examine")
            .uid_validity;
        assert_ne!(before, after);
        let summary = client.sync(&dovecot).await;
        assert_eq!(summary.rebuilt_folders, ["Archive"]);
        assert_eq!(
            client.stored(),
            [
                entry("Archive", "archiwalna", "Archiwum.", false),
                entry("INBOX", "żółw", "Zażółć.", true),
            ]
        );
        assert!(read_on_the_server(&dovecot, "Archive").await.is_empty());

        dovecot.container.rm().await.expect("remove the container");
    });
}

/// Passes connections on to the server and counts what the server sends.
async fn counting_proxy(target: NonZeroU16) -> (NonZeroU16, Arc<AtomicUsize>) {
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0))
        .await
        .expect("a local port");
    let port = listener.local_addr().expect("an address").port();
    let answers = Arc::new(AtomicUsize::new(0));
    let counted = Arc::clone(&answers);
    tokio::spawn(async move {
        while let Ok((client, _)) = listener.accept().await {
            let server = TcpStream::connect((Ipv4Addr::LOCALHOST, target.get()))
                .await
                .expect("the server");
            let counted = Arc::clone(&counted);
            tokio::spawn(async move {
                let (mut from_client, mut to_client) = client.into_split();
                let (mut from_server, mut to_server) = server.into_split();
                let upward = tokio::io::copy(&mut from_client, &mut to_server);
                let downward = async {
                    let mut buffer = vec![0; 16 * 1024];
                    while let Ok(read @ 1..) = from_server.read(&mut buffer).await {
                        if to_client.write_all(&buffer[..read]).await.is_err() {
                            break;
                        }
                        counted.fetch_add(1, Ordering::SeqCst);
                    }
                };
                tokio::select! {
                    _ = upward => {}
                    () = downward => {}
                }
            });
        }
    });
    (NonZeroU16::new(port).expect("a port"), answers)
}

#[test]
#[ignore = "needs Docker"]
fn dovecot_idle_announces_a_new_message() {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("a runtime");
    runtime.block_on(async {
        let dovecot = Dovecot::start().await;
        let (port, answers) = counting_proxy(dovecot.port).await;
        let mut config = ServerConfig::new("127.0.0.1", port);
        config.extra_roots = vec![dovecot.ca.clone()];
        let mut source = ImapSource::new(config);
        source
            .login(USER, &Secret::new(dovecot.password.as_str()))
            .await
            .expect("login");
        let inbox = MailboxName::new("INBOX").expect("a name");
        source.examine(&inbox).await.expect("examine");
        let timings = IdleTimings {
            renewal: Duration::from_secs(60),
            reply: Duration::from_secs(30),
        };
        // why: asks for the capabilities, so that the next wait sends `IDLE` and nothing else
        source
            .idle(timings, std::future::ready(()))
            .await
            .expect("a first wait");
        let mut setup = dovecot.connect().await.expect("connect");
        let before = answers.load(Ordering::SeqCst);

        let waiting =
            tokio::spawn(async move { source.idle(timings, std::future::pending::<()>()).await });
        let started = Instant::now();
        while answers.load(Ordering::SeqCst) == before {
            assert!(
                started.elapsed() < Duration::from_secs(30),
                "IDLE got no answer"
            );
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert!(
            !waiting.is_finished(),
            "the wait ended before the mail came"
        );
        append(&mut setup, "INBOX", PLAIN).await;
        let outcome = tokio::time::timeout(Duration::from_secs(45), waiting)
            .await
            .expect("the message is announced")
            .expect("the wait")
            .expect("IDLE");

        assert_eq!(outcome, IdleOutcome::Changed);
        dovecot.container.rm().await.expect("remove the container");
    });
}

/// The UID and the whole text of every message of a folder, seen by the connection of the test.
async fn bytes_of(session: &mut Session, folder: &str) -> Vec<(u32, bool, String)> {
    session.examine(folder).await.expect("examine");
    let uids = session.uid_search("ALL").await.expect("search");
    let mut found = Vec::new();
    for uid in uids {
        let tag = session
            .run_command(format!("UID FETCH {uid} (FLAGS BODY.PEEK[])"))
            .await
            .expect("fetch");
        let (mut draft, mut text) = (false, String::new());
        loop {
            let response = session
                .read_response()
                .await
                .expect("read")
                .expect("an answer");
            match response.parsed() {
                Response::Fetch(_, attributes) => {
                    for attribute in attributes {
                        match attribute {
                            AttributeValue::Flags(flags) => {
                                draft = flags.iter().any(|flag| flag == "\\Draft");
                            }
                            AttributeValue::BodySection {
                                data: Some(data), ..
                            } => text = String::from_utf8_lossy(data).into_owned(),
                            _ => {}
                        }
                    }
                }
                Response::Done {
                    tag: done, status, ..
                } if *done == tag => {
                    assert_eq!(*status, Status::Ok);
                    break;
                }
                _ => {}
            }
        }
        found.push((uid, draft, text));
    }
    found.sort();
    found
}

#[test]
#[ignore = "needs Docker"]
fn dovecot_creates_and_replaces_a_draft_and_the_old_version_goes_to_the_trash() {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("a runtime");
    runtime.block_on(async {
        let dovecot = Dovecot::start().await;
        let mut setup = dovecot.connect().await.expect("connect");
        for folder in ["Drafts", "Trash"] {
            // why: the image may have the folder already
            setup.create(folder).await.ok();
        }
        append(&mut setup, "INBOX", PLAIN).await;
        let mut client = Client::new(&dovecot);
        client.sync(&dovecot).await;
        let mut config = ServerConfig::new("127.0.0.1", dovecot.port);
        config.extra_roots = vec![dovecot.ca.clone()];
        let password = Secret::new(dovecot.password.as_str());
        let connect_drafts = async || -> Result<ImapDrafts, DraftError> {
            let mut store = ImapDrafts::new(config.clone(), false);
            store.login(USER, &password).await?;
            Ok(store)
        };
        let connect_mail = async || -> Result<ImapSource, ImapError> {
            let mut source = ImapSource::new(config.clone());
            source.login(USER, &password).await?;
            Ok(source)
        };
        let fields = DraftFields {
            subject: "szkic ze źródłem".to_owned(),
            text: "Pierwsza wersja: zażółć.".to_owned(),
            ..DraftFields::default()
        };
        let draft = Draft::new(fields, ThreadHeaders::default()).expect("a draft");

        let saved = drafts::create(
            &mut client.database,
            client.account,
            connect_drafts,
            connect_mail,
            &draft,
        )
        .await
        .unwrap_or_else(|error| panic!("create: {error}"));

        let number = saved.number.expect("a number");
        let created = bytes_of(&mut setup, "Drafts").await;
        assert_eq!(created.len(), 1);
        assert!(created[0].1, "the draft flag");
        assert!(created[0].2.contains(&saved.message_id));

        let changes = DraftChanges {
            text: Some("Druga wersja.".to_owned()),
            ..DraftChanges::default()
        };
        let replaced = drafts::update(
            &mut client.database,
            number,
            connect_drafts,
            connect_mail,
            &changes,
        )
        .await
        .unwrap_or_else(|error| panic!("update: {error}"));

        assert_eq!(replaced.old, OldVersion::Moved);
        let drafts = bytes_of(&mut setup, "Drafts").await;
        assert_eq!(drafts.len(), 1);
        assert!(drafts[0].1, "the draft flag");
        assert!(drafts[0].2.contains(&replaced.new.message_id));
        let trash = bytes_of(&mut setup, "Trash").await;
        assert_eq!(trash.len(), 1);
        assert_eq!(trash[0].2, created[0].2);
        assert!(replaced.new.number.is_some_and(|new| new != number));
        assert!(
            messages::read(client.database.connection(), number)
                .expect("read")
                .is_none()
        );
        assert!(read_on_the_server(&dovecot, "INBOX").await.is_empty());
        dovecot.container.rm().await.expect("remove the container");
    });
}
