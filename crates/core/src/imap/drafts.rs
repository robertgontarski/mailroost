//! The only code that changes a mailbox: `APPEND` of a draft, `SELECT` of the drafts folder and
//! `UID MOVE` of one draft to the trash. Nothing else here or elsewhere may change anything, and
//! synchronization has no way to reach it: it holds a [`MailSource`](super::MailSource), which
//! [`ImapDrafts`] is not.
//!
//! The folders are recognized here, from the list of the server, so no caller can name the folder
//! a message is taken from or put into.

use std::error::Error;
use std::fmt;
use std::future::Future;
use std::num::NonZeroU32;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use super::error::{Command, ImapError, ImapErrorKind};
use super::names::{self, USUAL_TRASH};
use super::request::{self, FetchRequest, MailboxName, Section, Uid, UidSet};
use super::response::{self, FetchedMessage, ListedMailbox, MailboxAttribute, Untagged};
use super::session::Connection;
use super::{MessageFlags, ServerConfig};
use crate::mime;
use crate::secret_store::Secret;

const USUAL_DRAFTS: [&str; 2] = ["Drafts", "Szkice"];

/// The longest line RFC 5322 allows, which no real `Message-ID` reaches.
const MAX_MESSAGE_ID_BYTES: usize = 998;

/// One message of the drafts folder. A UID never gets another content, so the same `DraftUid`
/// always means the same version of a draft.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct DraftUid {
    pub uid_validity: NonZeroU32,
    pub uid: Uid,
}

/// Where a moved draft lies in the trash.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TrashUid {
    pub uid_validity: NonZeroU32,
    pub uid: Uid,
}

/// How a draft is looked for. It has no `Debug`, because a `Message-ID` is part of a mail.
#[derive(Clone, Copy)]
pub enum DraftKey<'a> {
    /// With or without its angle brackets.
    MessageId(&'a str),
    /// `X-GM-MSGID`, Gmail only.
    GmailId(u64),
}

/// A draft as the server holds it now. It has no `Debug`, because it is mail content.
pub struct DraftMessage {
    pub at: DraftUid,
    pub flags: MessageFlags,
    /// Gmail only.
    pub gmail_message_id: Option<u64>,
    /// Gmail only.
    pub gmail_thread_id: Option<u64>,
    /// The whole message.
    pub content: Vec<u8>,
}

/// Why a request was turned down without changing anything.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DraftRefusal {
    NoDraftsFolder,
    SeveralDraftsFolders,
    NoTrashFolder,
    SeveralTrashFolders,
    /// The server has no `MOVE`, and there is no other way that keeps the old version safe.
    MoveUnsupported,
    /// The drafts folder has another `UIDVALIDITY`, so the UID may name another message.
    FolderRenumbered,
    NoSuchDraft,
    NotADraft,
    /// Empty, or with a `NUL`.
    InvalidContent,
    UnsafeMessageId,
    NotGmail,
    /// A message the search found could not be read, so whether it matches is not known.
    Unverified,
}

/// Neither variant holds a folder name, an identifier or anything of a mail.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DraftError {
    /// Nothing was changed; the session stays open.
    Refused(DraftRefusal),
    /// Nothing was changed, and the session is closed.
    Failed(ImapError),
    /// The change was sent and its outcome never arrived: it may or may not have happened. Look
    /// before trying again. The session is closed.
    Unknown(ImapError),
}

impl fmt::Display for DraftRefusal {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::NoDraftsFolder => "the server has no folder that is clearly the drafts folder",
            Self::SeveralDraftsFolders => "the server has several possible drafts folders",
            Self::NoTrashFolder => "the server has no folder that is clearly the trash",
            Self::SeveralTrashFolders => "the server has several possible trash folders",
            Self::MoveUnsupported => {
                "the server cannot move messages, so a draft cannot be changed"
            }
            Self::FolderRenumbered => "the drafts folder was renumbered on the server",
            Self::NoSuchDraft => "the draft is no longer in the drafts folder",
            Self::NotADraft => "the message is not a draft",
            Self::InvalidContent => "the draft cannot be sent to the server",
            Self::UnsafeMessageId => "the message identifier cannot be sent to the server",
            Self::NotGmail => "only a Gmail account can be searched by a Gmail identifier",
            Self::Unverified => "a draft the server found could not be read",
        })
    }
}

impl fmt::Display for DraftError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Refused(refusal) => refusal.fmt(f),
            Self::Failed(error) => error.fmt(f),
            Self::Unknown(error) => write!(f, "{error}; whether the change was made is not known"),
        }
    }
}

impl Error for DraftError {}

/// Everything that can be done with the drafts of an account.
///
/// After [`DraftError::Failed`] and [`DraftError::Unknown`] only `login` works.
pub trait DraftStore: Send {
    /// Connects, authenticates and recognizes the folders, replacing any open session.
    fn login(
        &mut self,
        user: &str,
        password: &Secret,
    ) -> impl Future<Output = Result<(), DraftError>> + Send;

    /// Whether a draft can be replaced. Ask before saving the new version: `move_to_trash`
    /// refuses for the same reasons, but by then there would be two.
    fn check_replacement(&self) -> Result<(), DraftError>;

    /// The drafts folder of the open session, by the name stored mailboxes have it under.
    fn drafts_folder(&self) -> Result<&str, DraftError>;

    /// Saves `content`, a whole message with CRLF line ends, as a new draft. `None` when the
    /// server does not say where it put it.
    fn append(
        &mut self,
        content: &[u8],
    ) -> impl Future<Output = Result<Option<DraftUid>, DraftError>> + Send;

    /// The drafts that have exactly this identifier, in ascending UID order.
    fn find(
        &mut self,
        key: DraftKey<'_>,
    ) -> impl Future<Output = Result<Vec<DraftUid>, DraftError>> + Send;

    /// `None` when the folder no longer holds this UID.
    fn fetch(
        &mut self,
        at: DraftUid,
    ) -> impl Future<Output = Result<Option<DraftMessage>, DraftError>> + Send;

    /// Whether the trash holds a message `key` names with exactly these bytes. It opens the trash
    /// with `EXAMINE` only.
    fn in_trash(
        &mut self,
        key: DraftKey<'_>,
        content: &[u8],
    ) -> impl Future<Output = Result<bool, DraftError>> + Send;

    /// Moves this one draft to the trash. `None` when the server does not say where it put it.
    ///
    /// It does not compare content: a UID keeps its content, so `fetch` of the same `DraftUid`
    /// has shown what is moved.
    fn move_to_trash(
        &mut self,
        at: DraftUid,
    ) -> impl Future<Output = Result<Option<TrashUid>, DraftError>> + Send;

    fn logout(&mut self) -> impl Future<Output = Result<(), DraftError>> + Send;
}

/// The drafts of one account on an IMAP server. Like [`ImapSource`](super::ImapSource) it runs
/// each request in its own `tokio` task. A change that was started is finished even when the
/// caller drops the future, and its outcome is then lost.
pub struct ImapDrafts {
    config: ServerConfig,
    gmail: bool,
    session: Option<Session>,
}

struct Session {
    connection: Connection,
    gmail: bool,
    drafts: Result<MailboxName, DraftRefusal>,
    trash: Result<MailboxName, DraftRefusal>,
    can_move: bool,
}

/// Whether the command that changes something has left this client.
type Sent = Arc<AtomicBool>;

impl ImapDrafts {
    /// `gmail` is the kind of the account: on Gmail only the attributes of folders count.
    pub fn new(config: ServerConfig, gmail: bool) -> Self {
        Self {
            config,
            gmail,
            session: None,
        }
    }

    /// Runs `work` in its own task. The session comes back only when it is still usable.
    async fn run<T, F>(
        &mut self,
        command: Command,
        work: impl FnOnce(Session, Sent) -> F,
    ) -> Result<T, DraftError>
    where
        T: Send + 'static,
        F: Future<Output = (Session, Result<T, DraftError>)> + Send + 'static,
    {
        let session = self.session.take().ok_or(not_connected(command))?;
        let sent = Sent::default();
        match tokio::spawn(work(session, Arc::clone(&sent))).await {
            Ok((session, result)) => {
                if matches!(result, Ok(_) | Err(DraftError::Refused(_))) {
                    self.session = Some(session);
                }
                result
            }
            Err(_) => Err(outcome(
                ImapError::new(command, ImapErrorKind::Panic),
                &sent,
            )),
        }
    }
}

fn not_connected(command: Command) -> DraftError {
    DraftError::Failed(ImapError::new(command, ImapErrorKind::NotConnected))
}

/// What a failed request means for a change. Only a tagged `NO` or `BAD` says that a change that
/// was sent did not happen.
fn outcome(error: ImapError, sent: &AtomicBool) -> DraftError {
    let refused = matches!(error.kind, ImapErrorKind::No | ImapErrorKind::Bad);
    if sent.load(Ordering::SeqCst) && !refused {
        DraftError::Unknown(error)
    } else {
        DraftError::Failed(error)
    }
}

fn broken(command: Command) -> DraftError {
    DraftError::Failed(ImapError::new(command, ImapErrorKind::Protocol))
}

/// The UID of an `APPENDUID`, or of the `COPYUID` of the message `source`.
fn placed(responses: &[Untagged], source: Option<Uid>) -> Option<(NonZeroU32, Uid)> {
    responses.iter().find_map(|response| match *response {
        Untagged::Placed {
            source: from,
            uid_validity,
            uid,
        } if from == source.map(Uid::get) => Some((NonZeroU32::new(uid_validity)?, Uid::new(uid)?)),
        _ => None,
    })
}

impl Session {
    async fn open(
        config: ServerConfig,
        gmail: bool,
        user: String,
        password: String,
    ) -> Result<Self, DraftError> {
        let mut connection = Connection::open(&config, &user, &password)
            .await
            .map_err(DraftError::Failed)?;
        let command = Command::Capability;
        let responses = connection
            .run(command, "CAPABILITY")
            .await
            .map_err(DraftError::Failed)?;
        let can_move = response::capabilities(responses)
            .ok_or(broken(command))?
            .has("MOVE");
        let command = Command::List;
        let responses = connection
            .run(command, "LIST \"\" \"*\"")
            .await
            .map_err(DraftError::Failed)?;
        let listed = response::mailboxes(responses).ok_or(broken(command))?;
        let (drafts, trash) = recognize(&listed, gmail);
        Ok(Self {
            connection,
            gmail,
            drafts,
            trash,
            can_move,
        })
    }

    async fn command(&mut self, command: Command, line: &str) -> Result<Vec<Untagged>, DraftError> {
        self.connection
            .run(command, line)
            .await
            .map_err(DraftError::Failed)
    }

    fn drafts(&self) -> Result<&MailboxName, DraftError> {
        self.drafts
            .as_ref()
            .map_err(|&refusal| DraftError::Refused(refusal))
    }

    /// The trash, once everything a replacement needs is there.
    fn replacement(&self) -> Result<&MailboxName, DraftError> {
        self.drafts()?;
        if !self.can_move {
            return Err(DraftError::Refused(DraftRefusal::MoveUnsupported));
        }
        self.trash
            .as_ref()
            .map_err(|&refusal| DraftError::Refused(refusal))
    }

    /// Opens the drafts folder with `EXAMINE` or `SELECT` and returns its `UIDVALIDITY`.
    async fn open_drafts(&mut self, command: Command) -> Result<NonZeroU32, DraftError> {
        let verb = if command == Command::Select {
            "SELECT"
        } else {
            "EXAMINE"
        };
        let line = format!("{verb} {}", request::quoted(self.drafts()?.raw()));
        self.opened(command, &line).await
    }

    async fn opened(&mut self, command: Command, line: &str) -> Result<NonZeroU32, DraftError> {
        let responses = self.command(command, line).await?;
        response::examined(&responses)
            .map(|folder| folder.uid_validity)
            .ok_or(broken(command))
    }

    /// The answer for each of these UIDs that the open folder still holds.
    async fn messages(&mut self, request: &FetchRequest) -> Result<response::Fetched, DraftError> {
        let command = Command::Fetch;
        let line = request.command().ok_or(broken(command))?;
        let responses = self.command(command, &line).await?;
        response::collect(responses, request).ok_or(broken(command))
    }

    async fn message(
        &mut self,
        request: &FetchRequest,
        uid: Uid,
    ) -> Result<Option<FetchedMessage>, DraftError> {
        self.messages(request)
            .await?
            .remove(&uid)
            .transpose()
            .map_err(|_| broken(Command::Fetch))
    }

    async fn append(
        &mut self,
        content: &[u8],
        sent: &AtomicBool,
    ) -> Result<Option<DraftUid>, DraftError> {
        if content.is_empty() || content.contains(&0) {
            return Err(DraftError::Refused(DraftRefusal::InvalidContent));
        }
        let line = format!("APPEND {} (\\Draft)", request::quoted(self.drafts()?.raw()));
        let responses = self
            .connection
            .run_with_literal(Command::Append, &line, content, sent)
            .await
            .map_err(|error| outcome(error, sent))?;
        Ok(placed(&responses, None).map(|(uid_validity, uid)| DraftUid { uid_validity, uid }))
    }

    async fn find(&mut self, key: Wanted) -> Result<Vec<DraftUid>, DraftError> {
        let line = self.search_line(&key)?;
        let uid_validity = self.open_drafts(Command::Examine).await?;
        let found = self.matching(&key, &line).await?;
        Ok(found
            .into_iter()
            .map(|uid| DraftUid { uid_validity, uid })
            .collect())
    }

    async fn in_trash(&mut self, key: Wanted, content: &[u8]) -> Result<bool, DraftError> {
        let line = self.search_line(&key)?;
        let trash = self
            .trash
            .as_ref()
            .map_err(|&refusal| DraftError::Refused(refusal))?;
        let examine = format!("EXAMINE {}", request::quoted(trash.raw()));
        self.opened(Command::Examine, &examine).await?;
        // why: older versions of the same draft may lie there too; the one just moved is the newest
        for uid in self.matching(&key, &line).await?.into_iter().rev() {
            let mut request = FetchRequest::new(UidSet::range(uid, uid));
            let whole = Section::Message { max_bytes: None };
            request.sections.push(whole.clone());
            let message = self.message(&request, uid).await?;
            if message.is_some_and(|message| message.section(&whole) == Some(content)) {
                return Ok(true);
            }
        }
        Ok(false)
    }

    fn search_line(&self, key: &Wanted) -> Result<String, DraftError> {
        Ok(match key {
            Wanted::MessageId(id) => {
                format!("UID SEARCH HEADER Message-ID {}", request::quoted(id))
            }
            Wanted::GmailId(id) => {
                if !self.gmail {
                    return Err(DraftError::Refused(DraftRefusal::NotGmail));
                }
                format!("UID SEARCH X-GM-MSGID {id}")
            }
        })
    }

    /// The messages of the open folder that have exactly this identifier.
    async fn matching(&mut self, key: &Wanted, line: &str) -> Result<Vec<Uid>, DraftError> {
        let command = Command::Search;
        let responses = self.command(command, line).await?;
        let found = response::search_result(&responses, None).ok_or(broken(command))?;
        let Some(uids) = UidSet::new(found.iter().copied()) else {
            return Ok(Vec::new());
        };

        let mut request = FetchRequest::new(uids);
        let header = Section::HeaderFields(vec!["Message-ID"]);
        match key {
            Wanted::MessageId(_) => request.sections.push(header.clone()),
            Wanted::GmailId(_) => request.gmail_message_id = true,
        }
        let mut answers = self.messages(&request).await?;
        let mut matching = Vec::new();
        for uid in found {
            let Some(Ok(message)) = answers.remove(&uid) else {
                return Err(DraftError::Refused(DraftRefusal::Unverified));
            };
            // why: a server matches any part of a header value
            let exact = match key {
                Wanted::MessageId(id) => message
                    .section(&header)
                    .is_some_and(|block| mime::parse_header(block).message_id.as_ref() == Some(id)),
                Wanted::GmailId(id) => message.gmail_message_id == Some(*id),
            };
            if exact {
                matching.push(uid);
            }
        }
        Ok(matching)
    }

    async fn fetch(&mut self, at: DraftUid) -> Result<Option<DraftMessage>, DraftError> {
        if self.open_drafts(Command::Examine).await? != at.uid_validity {
            return Err(DraftError::Refused(DraftRefusal::FolderRenumbered));
        }
        let mut request = FetchRequest::new(UidSet::range(at.uid, at.uid));
        request.flags = true;
        request.gmail_message_id = self.gmail;
        request.gmail_thread_id = self.gmail;
        let whole = Section::Message { max_bytes: None };
        request.sections.push(whole.clone());
        let Some(message) = self.message(&request, at.uid).await? else {
            return Ok(None);
        };
        let (Some(flags), Some(content)) = (message.flags, message.section(&whole)) else {
            return Err(broken(Command::Fetch));
        };
        Ok(Some(DraftMessage {
            at,
            flags,
            gmail_message_id: message.gmail_message_id,
            gmail_thread_id: message.gmail_thread_id,
            content: content.to_vec(),
        }))
    }

    async fn move_to_trash(
        &mut self,
        at: DraftUid,
        sent: &AtomicBool,
    ) -> Result<Option<TrashUid>, DraftError> {
        let trash = request::quoted(self.replacement()?.raw());
        if self.open_drafts(Command::Select).await? != at.uid_validity {
            return Err(DraftError::Refused(DraftRefusal::FolderRenumbered));
        }
        // why: `UID MOVE` of a UID that is gone answers `OK` and moves nothing
        let mut request = FetchRequest::new(UidSet::range(at.uid, at.uid));
        request.flags = true;
        let flags = self
            .message(&request, at.uid)
            .await?
            .ok_or(DraftError::Refused(DraftRefusal::NoSuchDraft))?
            .flags;
        if !flags.is_some_and(|flags| flags.draft) {
            return Err(DraftError::Refused(DraftRefusal::NotADraft));
        }
        let line = format!("UID MOVE {} {trash}", at.uid);
        sent.store(true, Ordering::SeqCst);
        let responses = self
            .connection
            .run(Command::Move, &line)
            .await
            .map_err(|error| outcome(error, sent))?;
        Ok(placed(&responses, Some(at.uid))
            .map(|(uid_validity, uid)| TrashUid { uid_validity, uid }))
    }
}

/// An owned `DraftKey` that was checked.
enum Wanted {
    /// With angle brackets, the form `mime::parse_header` gives.
    MessageId(String),
    GmailId(u64),
}

impl Wanted {
    fn new(key: DraftKey<'_>) -> Result<Self, DraftError> {
        Ok(match key {
            DraftKey::MessageId(id) => Self::MessageId(
                bracketed(id).ok_or(DraftError::Refused(DraftRefusal::UnsafeMessageId))?,
            ),
            DraftKey::GmailId(id) => Self::GmailId(id),
        })
    }
}

/// `<id>`, or `None` for an identifier that is not plain printable ASCII without white space.
fn bracketed(id: &str) -> Option<String> {
    let bare = id
        .strip_prefix('<')
        .and_then(|id| id.strip_suffix('>'))
        .unwrap_or(id);
    let plain = !bare.is_empty()
        && bare.len() <= MAX_MESSAGE_ID_BYTES
        && bare
            .bytes()
            .all(|byte| byte.is_ascii_graphic() && !matches!(byte, b'<' | b'>'));
    plain.then(|| format!("<{bare}>"))
}

type Recognized = Result<MailboxName, DraftRefusal>;

/// The drafts folder and the trash. A folder the server marks always wins over a usual name, and
/// on Gmail names do not count at all.
fn recognize(listed: &[ListedMailbox], gmail: bool) -> (Recognized, Recognized) {
    let drafts = folder(
        listed,
        &MailboxAttribute::Drafts,
        (!gmail).then_some(&USUAL_DRAFTS),
        DraftRefusal::NoDraftsFolder,
        DraftRefusal::SeveralDraftsFolders,
    );
    let trash = folder(
        listed,
        &MailboxAttribute::Trash,
        (!gmail).then_some(&USUAL_TRASH),
        DraftRefusal::NoTrashFolder,
        DraftRefusal::SeveralTrashFolders,
    );
    // why: a draft moved into its own folder would look replaced and not be
    let trash = match (&drafts, trash) {
        (Ok(drafts), Ok(trash)) if *drafts == trash => Err(DraftRefusal::NoTrashFolder),
        (_, trash) => trash,
    };
    (drafts, trash)
}

fn folder(
    listed: &[ListedMailbox],
    attribute: &MailboxAttribute,
    usual: Option<&[&str; 2]>,
    none: DraftRefusal,
    several: DraftRefusal,
) -> Recognized {
    let mut candidates: Vec<&ListedMailbox> = listed
        .iter()
        .filter(|folder| folder.attributes.contains(attribute))
        .collect();
    if candidates.is_empty()
        && let Some(usual) = usual
    {
        candidates = listed
            .iter()
            .filter(|folder| {
                let name = folder.name.display();
                let leaf = names::usual_leaf(&name, folder.delimiter.as_deref());
                names::is_one_of(leaf, usual) && !folder.attributes.iter().any(is_role)
            })
            .collect();
    }
    match candidates.as_slice() {
        [one] if one.selectable() => Ok(one.name.clone()),
        [] | [_] => Err(none),
        _ => Err(several),
    }
}

fn is_role(attribute: &MailboxAttribute) -> bool {
    use MailboxAttribute as A;
    matches!(
        attribute,
        A::All | A::Archive | A::Drafts | A::Flagged | A::Important | A::Junk | A::Sent | A::Trash
    )
}

impl DraftStore for ImapDrafts {
    async fn login(&mut self, user: &str, password: &Secret) -> Result<(), DraftError> {
        self.session = None;
        let command = Command::Login;
        let refused = DraftError::Failed(ImapError::new(command, ImapErrorKind::InvalidInput));
        let password = str::from_utf8(password.expose()).map_err(|_| refused)?;
        if !request::sendable(user) || !request::sendable(password) {
            return Err(refused);
        }
        let work = Session::open(
            self.config.clone(),
            self.gmail,
            user.to_owned(),
            password.to_owned(),
        );
        let session = tokio::spawn(work)
            .await
            .map_err(|_| DraftError::Failed(ImapError::new(command, ImapErrorKind::Panic)))??;
        self.session = Some(session);
        Ok(())
    }

    fn check_replacement(&self) -> Result<(), DraftError> {
        self.session
            .as_ref()
            .ok_or(not_connected(Command::Move))?
            .replacement()
            .map(|_| ())
    }

    fn drafts_folder(&self) -> Result<&str, DraftError> {
        self.session
            .as_ref()
            .ok_or(not_connected(Command::List))?
            .drafts()
            .map(MailboxName::raw)
    }

    async fn append(&mut self, content: &[u8]) -> Result<Option<DraftUid>, DraftError> {
        let content = content.to_vec();
        self.run(Command::Append, |mut session, sent| async move {
            let result = session.append(&content, &sent).await;
            (session, result)
        })
        .await
    }

    async fn find(&mut self, key: DraftKey<'_>) -> Result<Vec<DraftUid>, DraftError> {
        let key = Wanted::new(key)?;
        self.run(Command::Search, |mut session, _| async move {
            let result = session.find(key).await;
            (session, result)
        })
        .await
    }

    async fn in_trash(&mut self, key: DraftKey<'_>, content: &[u8]) -> Result<bool, DraftError> {
        let key = Wanted::new(key)?;
        let content = content.to_vec();
        self.run(Command::Search, |mut session, _| async move {
            let result = session.in_trash(key, &content).await;
            (session, result)
        })
        .await
    }

    async fn fetch(&mut self, at: DraftUid) -> Result<Option<DraftMessage>, DraftError> {
        self.run(Command::Fetch, |mut session, _| async move {
            let result = session.fetch(at).await;
            (session, result)
        })
        .await
    }

    async fn move_to_trash(&mut self, at: DraftUid) -> Result<Option<TrashUid>, DraftError> {
        self.run(Command::Move, |mut session, sent| async move {
            let result = session.move_to_trash(at, &sent).await;
            (session, result)
        })
        .await
    }

    async fn logout(&mut self) -> Result<(), DraftError> {
        let command = Command::Logout;
        let mut session = self.session.take().ok_or(not_connected(command))?;
        // why: `LOGOUT` leaves a selected folder as it is, which `CLOSE` would not
        let task = tokio::spawn(async move { session.command(command, "LOGOUT").await });
        task.await
            .map_err(|_| DraftError::Failed(ImapError::new(command, ImapErrorKind::Panic)))??;
        Ok(())
    }
}
