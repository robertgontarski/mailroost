//! The mailbox the server answers from.

use std::collections::BTreeSet;
use std::fmt;

/// How `X-GM-LABELS` are written.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum LabelForm {
    /// An atom where the label allows it, as in `\Inbox`, and a quoted string otherwise.
    #[default]
    Atom,
    Quoted,
    Literal,
}

/// What the server sends as `BODYSTRUCTURE` of a message.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub enum Structure {
    /// Derived from the content.
    #[default]
    Derived,
    /// One part whose media type is `NIL`.
    DamagedFlat,
    /// A multipart whose second part is cut short.
    DamagedNested,
    /// This text, as it is.
    Raw(String),
}

#[derive(Clone)]
pub struct Message {
    /// Given by the folder when the message is added.
    pub uid: u32,
    /// Such as `\Seen`.
    pub flags: BTreeSet<String>,
    /// An IMAP `date-time`; `None` is sent as `NIL`.
    pub internal_date: Option<String>,
    pub content: Vec<u8>,
    /// `RFC822.SIZE`; `None` for the length of the content.
    pub size: Option<u32>,
    /// Zero until the message is added, unless the test chose one.
    pub gmail_message_id: u64,
    pub gmail_thread_id: u64,
    /// As they travel, so non-ASCII labels are written in modified UTF-7.
    pub labels: Vec<String>,
    pub modseq: u64,
    pub structure: Structure,
}

impl Message {
    /// A bare line feed becomes CRLF, as a server would send it.
    pub fn new(content: impl AsRef<[u8]>) -> Self {
        let mut normalized = Vec::with_capacity(content.as_ref().len());
        let mut previous = 0;
        for &byte in content.as_ref() {
            if byte == b'\n' && previous != b'\r' {
                normalized.push(b'\r');
            }
            normalized.push(byte);
            previous = byte;
        }
        Self {
            uid: 0,
            flags: BTreeSet::new(),
            internal_date: Some("15-Jun-2026 12:00:00 +0000".to_owned()),
            content: normalized,
            size: None,
            gmail_message_id: 0,
            gmail_thread_id: 0,
            labels: Vec::new(),
            modseq: 0,
            structure: Structure::Derived,
        }
    }

    /// A UTF-8 text message.
    pub fn plain(subject: &str, body: &str) -> Self {
        Self::new(format!(
            "From: Sender <sender@example.test>\n\
             To: user@example.test\n\
             Subject: {subject}\n\
             Date: Mon, 15 Jun 2026 12:00:00 +0000\n\
             MIME-Version: 1.0\n\
             Content-Type: text/plain; charset=utf-8\n\
             Content-Transfer-Encoding: 8bit\n\
             \n\
             {body}\n"
        ))
    }

    pub fn flags<'a>(mut self, flags: impl IntoIterator<Item = &'a str>) -> Self {
        self.flags = flags.into_iter().map(str::to_owned).collect();
        self
    }

    pub fn labels<'a>(mut self, labels: impl IntoIterator<Item = &'a str>) -> Self {
        self.labels = labels.into_iter().map(str::to_owned).collect();
        self
    }

    /// Noon UTC of that day.
    pub fn received_on(mut self, year: u32, month: u32, day: u32) -> Self {
        const MONTHS: [&str; 12] = [
            "Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec",
        ];
        let month = MONTHS[month as usize - 1];
        self.internal_date = Some(format!("{day:02}-{month}-{year:04} 12:00:00 +0000"));
        self
    }

    pub fn without_internal_date(mut self) -> Self {
        self.internal_date = None;
        self
    }

    pub fn gmail_ids(mut self, message: u64, thread: u64) -> Self {
        self.gmail_message_id = message;
        self.gmail_thread_id = thread;
        self
    }

    pub fn structure(mut self, structure: Structure) -> Self {
        self.structure = structure;
        self
    }
}

#[derive(Clone)]
pub struct Folder {
    /// The name as it travels, such as `Wys&AUI-ane`.
    pub name: String,
    /// Such as `\All`, `\Junk` or `\Noselect`; empty for a server without roles.
    pub attributes: Vec<String>,
    pub delimiter: Option<char>,
    pub uid_validity: u32,
    pub uid_next: u32,
    pub highest_modseq: u64,
    /// In ascending UID order.
    pub messages: Vec<Message>,
}

impl Folder {
    pub fn new(name: impl Into<String>) -> Self {
        Self {
            name: name.into(),
            attributes: Vec::new(),
            delimiter: Some('/'),
            uid_validity: 1,
            uid_next: 1,
            highest_modseq: 1,
            messages: Vec::new(),
        }
    }

    pub fn attribute(mut self, attribute: &str) -> Self {
        self.attributes.push(attribute.to_owned());
        self
    }

    pub fn uid_validity(mut self, value: u32) -> Self {
        self.uid_validity = value;
        self
    }

    pub(crate) fn has_attribute(&self, wanted: &str) -> bool {
        self.attributes
            .iter()
            .any(|attribute| attribute.eq_ignore_ascii_case(wanted))
    }

    pub(crate) fn selectable(&self) -> bool {
        !self.attributes.iter().any(|attribute| {
            attribute.eq_ignore_ascii_case("\\Noselect")
                || attribute.eq_ignore_ascii_case("\\NonExistent")
        })
    }
}

/// The account a [`FakeServer`](crate::FakeServer) serves. Methods panic on a folder or UID that
/// does not exist, because that is a mistake of the test.
#[derive(Clone)]
pub struct Store {
    pub(crate) user: String,
    pub(crate) password: String,
    /// Announces `X-GM-EXT-1` and answers the `X-GM-*` items.
    pub gmail: bool,
    pub condstore: bool,
    /// Announces and accepts `IDLE`.
    pub idle: bool,
    /// Announces `UIDPLUS` and sends `APPENDUID` and `COPYUID`.
    pub uidplus: bool,
    /// Announces and accepts `MOVE`.
    pub uid_move: bool,
    /// Keeps an appended Gmail message out of `\All` until [`publish_to_all`](Self::publish_to_all).
    pub gmail_all_delayed: bool,
    pub(crate) deferred: Vec<Message>,
    pub label_form: LabelForm,
    /// Sends `NIL` instead of `()` for a message without labels.
    pub nil_for_no_labels: bool,
    pub folders: Vec<Folder>,
    last_modseq: u64,
    last_gmail_id: u64,
}

impl fmt::Debug for Store {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "Store {{ folders: {} }}", self.folders.len())
    }
}

impl Store {
    pub fn new(user: impl Into<String>, password: impl Into<String>) -> Self {
        Self {
            user: user.into(),
            password: password.into(),
            gmail: false,
            condstore: false,
            idle: true,
            uidplus: true,
            uid_move: true,
            gmail_all_delayed: false,
            deferred: Vec::new(),
            label_form: LabelForm::Atom,
            nil_for_no_labels: false,
            folders: Vec::new(),
            last_modseq: 1,
            last_gmail_id: 1_000_000,
        }
    }

    pub fn add_folder(&mut self, folder: Folder) {
        self.folders.push(folder);
    }

    pub fn remove_folder(&mut self, name: &str) {
        let at = self.position(name);
        self.folders.remove(at);
    }

    pub fn folder(&self, name: &str) -> &Folder {
        &self.folders[self.position(name)]
    }

    pub fn folder_mut(&mut self, name: &str) -> &mut Folder {
        let at = self.position(name);
        &mut self.folders[at]
    }

    /// Returns the UID of the message.
    pub fn add(&mut self, folder: &str, mut message: Message) -> u32 {
        self.last_modseq += 1;
        if message.gmail_message_id == 0 {
            self.last_gmail_id += 1;
            message.gmail_message_id = self.last_gmail_id;
        }
        if message.gmail_thread_id == 0 {
            message.gmail_thread_id = message.gmail_message_id;
        }
        message.modseq = self.last_modseq;
        let modseq = self.last_modseq;
        let folder = self.folder_mut(folder);
        let uid = folder.uid_next;
        message.uid = uid;
        folder.uid_next += 1;
        folder.highest_modseq = modseq;
        folder.messages.push(message);
        uid
    }

    pub fn message(&self, folder: &str, uid: u32) -> &Message {
        self.folder(folder)
            .messages
            .iter()
            .find(|message| message.uid == uid)
            .expect("the folder has this UID")
    }

    /// For changes that leave `MODSEQ` alone, such as damaging the structure.
    pub fn message_mut(&mut self, folder: &str, uid: u32) -> &mut Message {
        self.folder_mut(folder)
            .messages
            .iter_mut()
            .find(|message| message.uid == uid)
            .expect("the folder has this UID")
    }

    pub fn set_flags(&mut self, folder: &str, uid: u32, flags: &[&str]) {
        let modseq = self.touch(folder);
        let message = self.message_mut(folder, uid);
        message.flags = flags.iter().map(|&flag| flag.to_owned()).collect();
        message.modseq = modseq;
    }

    pub fn set_labels(&mut self, folder: &str, uid: u32, labels: &[&str]) {
        let modseq = self.touch(folder);
        let message = self.message_mut(folder, uid);
        message.labels = labels.iter().map(|&label| label.to_owned()).collect();
        message.modseq = modseq;
    }

    pub fn expunge(&mut self, folder: &str, uid: u32) {
        self.message(folder, uid);
        self.touch(folder);
        self.folder_mut(folder)
            .messages
            .retain(|message| message.uid != uid);
    }

    /// A new `UIDVALIDITY` with new UIDs for the same messages, in the same order. The first of
    /// them is `first_uid`, so a test can make old and new UIDs overlap or not.
    pub fn renumber(&mut self, folder: &str, uid_validity: u32, first_uid: u32) {
        self.touch(folder);
        let folder = self.folder_mut(folder);
        folder.uid_validity = uid_validity;
        folder.uid_next = first_uid;
        for message in &mut folder.messages {
            message.uid = folder.uid_next;
            folder.uid_next += 1;
        }
    }

    /// Lets the messages held back by `gmail_all_delayed` appear in `\All`.
    pub fn publish_to_all(&mut self) {
        let Some(all) = self.all_mail() else {
            return;
        };
        for message in std::mem::take(&mut self.deferred) {
            self.add(&all, message);
        }
    }

    pub(crate) fn all_mail(&self) -> Option<String> {
        self.folders
            .iter()
            .find(|folder| folder.has_attribute("\\All"))
            .map(|folder| folder.name.clone())
    }

    fn touch(&mut self, folder: &str) -> u64 {
        self.last_modseq += 1;
        let modseq = self.last_modseq;
        self.folder_mut(folder).highest_modseq = modseq;
        modseq
    }

    pub(crate) fn find(&self, name: &str) -> Option<&Folder> {
        self.folders.iter().find(|folder| folder.name == name)
    }

    fn position(&self, name: &str) -> usize {
        self.folders
            .iter()
            .position(|folder| folder.name == name)
            .expect("the store has this folder")
    }
}
