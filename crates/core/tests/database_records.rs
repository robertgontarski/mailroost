mod common;

use std::collections::{BTreeMap, BTreeSet};
use std::num::{NonZeroU32, NonZeroU64};

use mailroost_core::db::accounts::{self, Account, AccountKind, AgentLevel, SinceDate, SyncLimit};
use mailroost_core::db::actions::{self, Action, Entry, NewEntry, Outcome};
use mailroost_core::db::mailboxes::{
    self, Mailbox, MailboxId, MailboxListing, MailboxProgress, MailboxRole, MailboxUid,
};
use mailroost_core::db::messages::{
    self, Address, AddressRole, Attachment, BodyState, Flags, GmailIds, Message, MessageText,
};
use mailroost_core::db::queue::{self, QueueErrorCode, QueueItem, QueueState};
use mailroost_core::db::{Database, DbError};
use mailroost_core::secret_store::InMemorySecretStore;
use tempfile::TempDir;

fn number(value: u32) -> NonZeroU32 {
    NonZeroU32::new(value).expect("non-zero")
}

fn position(mailbox: MailboxId, uid: u32) -> MailboxUid {
    MailboxUid {
        mailbox,
        uidvalidity: number(u32::MAX),
        uid: number(uid),
    }
}

fn folder(name_raw: &str, name: &str, role: Option<MailboxRole>) -> MailboxListing {
    MailboxListing {
        name_raw: name_raw.to_owned(),
        name: name.to_owned(),
        role,
        selectable: true,
    }
}

fn open(directory: &TempDir, secrets: &InMemorySecretStore) -> Database {
    Database::open(directory.path(), secrets).expect("open the database")
}

#[test]
fn accounts_and_folders_come_back_unchanged_after_reopening() {
    let (directory, secrets) = (
        TempDir::new().expect("temporary directory"),
        InMemorySecretStore::new(),
    );
    let database = open(&directory, &secrets);
    let connection = database.connection();
    let mut gmail = common::new_account("zażółć@example.test");
    gmail.kind = AccountKind::Gmail;
    gmail.limit = SyncLimit::Newest(number(500));
    let other = common::new_account("second");
    let gmail_id = accounts::insert(connection, &gmail).expect("insert");
    let other_id = accounts::insert(connection, &other).expect("insert");
    let since = SyncLimit::Since(SinceDate::parse("2024-02-29").expect("date"));
    accounts::set_sync_limit(connection, other_id, since).expect("change the limit");

    let listing = folder("&AUE-", "Ł", Some(MailboxRole::All));
    let mailbox = mailboxes::upsert(connection, gmail_id, &listing).expect("insert folder");
    let progress = MailboxProgress {
        uidvalidity: number(u32::MAX),
        highest_uid: u32::MAX,
        modseq: NonZeroU64::new(i64::MAX.unsigned_abs()),
    };
    mailboxes::set_progress(connection, mailbox, progress).expect("progress");
    let renamed = folder("&AUE-", "Archive", None);
    assert_eq!(
        mailboxes::upsert(connection, gmail_id, &renamed).expect("update folder"),
        mailbox
    );
    drop(database);

    let database = open(&directory, &secrets);
    let connection = database.connection();

    assert_eq!(
        accounts::list(connection).expect("accounts"),
        [
            Account {
                row_id: gmail_id,
                uuid: gmail.uuid,
                kind: AccountKind::Gmail,
                host: gmail.host,
                port: gmail.port,
                login: gmail.login,
                limit: SyncLimit::Newest(number(500)),
                agent_level: AgentLevel::None,
                agent_organize: false,
            },
            Account {
                row_id: other_id,
                uuid: other.uuid,
                kind: AccountKind::Imap,
                host: other.host,
                port: other.port,
                login: other.login,
                limit: since,
                agent_level: AgentLevel::None,
                agent_organize: false,
            },
        ]
    );
    assert_eq!(
        mailboxes::list(connection, gmail_id).expect("folders"),
        [Mailbox {
            id: mailbox,
            account: gmail_id,
            listing: renamed,
            progress: Some(progress),
        }]
    );
}

#[test]
fn messages_with_labels_and_attachments_come_back_unchanged_after_reopening() {
    let (directory, secrets) = (
        TempDir::new().expect("temporary directory"),
        InMemorySecretStore::new(),
    );
    let database = open(&directory, &secrets);
    let connection = database.connection();
    let account = accounts::insert(connection, &common::new_account("user")).expect("insert");
    let mailbox = mailboxes::upsert(connection, account, &folder("INBOX", "INBOX", None))
        .expect("insert folder");

    let attachment = |part: &str, name: Option<&str>, size| Attachment {
        part_number: part.to_owned(),
        name: name.map(str::to_owned),
        mime_type: "application/pdf".to_owned(),
        size,
    };
    let address = |name: Option<&str>, address: &str| Address {
        name: name.map(str::to_owned),
        address: address.to_owned(),
    };
    let full = Message {
        account,
        gmail: Some(GmailIds {
            message: u64::MAX,
            thread: Some(1 << 63),
        }),
        message_id: Some("<a@example.test>".to_owned()),
        in_reply_to: Some("<b@example.test>".to_owned()),
        references: Some("<c@example.test> <b@example.test>".to_owned()),
        internal_date: Some(1_700_000_000),
        sent_date: Some(-1),
        size: i64::MAX.unsigned_abs(),
        body_state: BodyState::Partial,
        text: MessageText {
            subject: "Żółw 🐢".to_owned(),
            sender: "Łukasz".to_owned(),
            recipients: "Marta, Piotr".to_owned(),
            body: "first line\r\n\0second line".to_owned(),
        },
        html: Some("<p>żółw</p>".to_owned()),
        addresses: BTreeMap::from([
            (
                AddressRole::From,
                vec![address(Some("Łukasz"), "l@example.test")],
            ),
            (
                AddressRole::To,
                vec![
                    address(Some("Piotr"), "p@example.test"),
                    address(None, "Marta@Example.test"),
                ],
            ),
        ]),
        labels: BTreeSet::from([
            "\\Inbox".to_owned(),
            "\\Important".to_owned(),
            "Praca/Łódź".to_owned(),
        ]),
        attachments: vec![
            attachment("1.2", Some("umowa.pdf"), Some(0)),
            attachment("2", None, None),
            attachment("10", Some("../x"), Some(7)),
        ],
    };
    let mut bare = common::message(account, MessageText::default());
    bare.body_state = BodyState::NotDownloaded;

    let full_id = messages::insert(connection, &full).expect("insert full");
    let bare_id = messages::insert(connection, &bare).expect("insert bare");
    let flags = Flags {
        seen: true,
        answered: false,
        flagged: true,
        draft: false,
        deleted: true,
    };
    messages::add_location(connection, position(mailbox, 1), full_id, flags).expect("location");
    drop(database);

    let database = open(&directory, &secrets);
    let connection = database.connection();

    for (id, expected) in [(full_id, &full), (bare_id, &bare)] {
        let stored = messages::read(connection, id)
            .expect("read")
            .expect("stored");
        assert!(stored == *expected, "message {id:?} changed");
    }
    assert_eq!(
        messages::find_by_gmail_id(connection, account, u64::MAX).expect("find"),
        Some(full_id)
    );
    assert_eq!(
        messages::find_by_location(connection, position(mailbox, 1)).expect("find"),
        Some(full_id)
    );
    assert_eq!(
        messages::without_location(connection, account).expect("orphans"),
        [bare_id]
    );
}

#[test]
fn the_queue_comes_back_after_reopening_newest_first_across_folders() {
    let (directory, secrets) = (
        TempDir::new().expect("temporary directory"),
        InMemorySecretStore::new(),
    );
    let database = open(&directory, &secrets);
    let connection = database.connection();
    let account = accounts::insert(connection, &common::new_account("user")).expect("insert");
    let [inbox, archive] = ["INBOX", "Archive"].map(|name| {
        mailboxes::upsert(connection, account, &folder(name, name, None)).expect("folder")
    });
    for (mailbox, uid, date) in [
        (inbox, 1, Some(100)),
        (inbox, 2, None),
        (inbox, 3, Some(300)),
        (archive, 4, Some(200)),
        (archive, 5, Some(100)),
        (archive, 6, Some(400)),
    ] {
        queue::enqueue(connection, position(mailbox, uid), date).expect("enqueue");
    }
    queue::raise_attempts(connection, &[position(inbox, 3)]).expect("attempt");
    queue::enqueue(connection, position(inbox, 3), Some(999)).expect("enqueue again");
    queue::mark_failed(connection, position(archive, 6), QueueErrorCode(7)).expect("give up");
    queue::remove(connection, &[position(archive, 4)]).expect("done");
    drop(database);

    let database = open(&directory, &secrets);
    let connection = database.connection();

    let item = |mailbox, uid, internal_date, attempts| QueueItem {
        position: position(mailbox, uid),
        internal_date,
        attempts,
    };
    assert_eq!(
        queue::next(connection, account, 10).expect("queue"),
        [
            item(inbox, 3, Some(300), 1),
            item(archive, 5, Some(100), 0),
            item(inbox, 1, Some(100), 0),
            item(inbox, 2, None, 0),
        ]
    );
    assert_eq!(
        queue::next(connection, account, 1).expect("queue"),
        [item(inbox, 3, Some(300), 1)]
    );
    assert_eq!(
        queue::count(connection, account, QueueState::Failed).expect("count"),
        1
    );
    assert_eq!(
        queue::mark_failed(connection, position(archive, 4), QueueErrorCode(7)),
        Err(DbError::RowMissing)
    );
}

fn log_entry(database: &mut Database, happened_at: i64, action: Action, outcome: Outcome) {
    let entry = NewEntry {
        happened_at,
        action,
        account: None,
        message: None,
        outcome: Some(outcome),
    };
    actions::add(database.connection_mut(), &entry).expect("an entry");
}

fn logged(database: &Database, action: Action) -> Vec<Entry> {
    let mut entries = actions::list(database.connection(), 0, u32::MAX).expect("the log");
    entries.retain(|entry| entry.action == action);
    entries
}

#[test]
fn cleaning_the_log_drops_old_entries_and_surplus_reads_but_no_recent_change_or_refusal() {
    let (directory, secrets) = (
        TempDir::new().expect("temporary directory"),
        InMemorySecretStore::new(),
    );
    let mut database = open(&directory, &secrets);
    let now = 1_000_000_000;
    let too_old = now - actions::KEPT_SECONDS - 1;
    log_entry(&mut database, too_old, Action::AddAccount, Outcome::Done);
    log_entry(&mut database, too_old, Action::Folders, Outcome::Refused);
    log_entry(&mut database, now - 100, Action::CreateDraft, Outcome::Done);
    log_entry(&mut database, now - 100, Action::Sync, Outcome::Refused);
    log_entry(&mut database, now - 99, Action::Thread, Outcome::Done);
    // why: as many newer reads as are kept, so that the one above is the one too many
    database
        .connection()
        .execute(
            "WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM n WHERE i < ?1)
             INSERT INTO agent_action (happened_at, action, is_change, result)
             SELECT ?2, 3, 0, 0 FROM n",
            [i64::from(actions::READS_KEPT), now - 10],
        )
        .expect("many reads");

    while actions::clean(database.connection(), now).expect("clean") {}

    for (action, left) in [
        (Action::AddAccount, 0),
        (Action::Folders, 0),
        (Action::CreateDraft, 1),
        (Action::Sync, 1),
        (Action::Thread, 0),
    ] {
        assert_eq!(logged(&database, action).len(), left, "{action:?}");
    }
    assert_eq!(
        logged(&database, Action::Read).len(),
        actions::READS_KEPT as usize
    );
}

#[test]
fn cleaning_the_log_drops_the_oldest_refusals_beyond_their_cap_and_nothing_else() {
    const SURPLUS: i64 = 1500;
    let (directory, secrets) = (
        TempDir::new().expect("temporary directory"),
        InMemorySecretStore::new(),
    );
    let mut database = open(&directory, &secrets);
    let now = 1_000_000_000;
    // why: older than every refusal, so an age limit shared with them would take these first
    for (action, outcome) in [
        (Action::CreateDraft, Some(Outcome::Done)),
        (Action::UpdateDraft, None),
        (Action::Thread, Some(Outcome::Done)),
    ] {
        let entry = NewEntry {
            happened_at: now - 200,
            action,
            account: None,
            message: None,
            outcome,
        };
        actions::add(database.connection_mut(), &entry).expect("an entry");
    }
    // why: the surplus is refused drafts for messages that do not exist, numbered to be told apart;
    // the kept ones are failed reads; the successful reads are newer than all of them
    for (count, happened_at, action, is_change, result, message) in [
        (SURPLUS, now - 100, 6, 1, 7, "i"),
        (i64::from(actions::REFUSALS_KEPT), now - 10, 3, 0, 1, "NULL"),
        (10, now - 1, 2, 0, 0, "NULL"),
    ] {
        database
            .connection()
            .execute(
                &format!(
                    "WITH RECURSIVE n(i) AS
                         (SELECT 1 UNION ALL SELECT i + 1 FROM n WHERE i < ?1)
                     INSERT INTO agent_action
                         (happened_at, action, is_change, result, message_id)
                     SELECT ?2, ?3, ?4, ?5, {message} FROM n"
                ),
                [count, happened_at, action, is_change, result],
            )
            .expect("many entries");
    }

    let more = actions::clean(database.connection(), now).expect("clean");
    while actions::clean(database.connection(), now).expect("clean") {}

    assert!(more, "one pass took the whole surplus");
    assert_eq!(logged(&database, Action::CreateDraft).len(), 1);
    assert_eq!(
        logged(&database, Action::CreateDraft)[0].outcome,
        Some(Outcome::Done)
    );
    assert_eq!(logged(&database, Action::UpdateDraft).len(), 1);
    assert_eq!(logged(&database, Action::Thread).len(), 1);
    assert_eq!(logged(&database, Action::Search).len(), 10);
    assert_eq!(
        logged(&database, Action::Read).len(),
        actions::REFUSALS_KEPT as usize
    );
}

#[test]
fn equal_refusals_are_counted_together_for_one_hour_from_the_first() {
    let (directory, secrets) = (
        TempDir::new().expect("temporary directory"),
        InMemorySecretStore::new(),
    );
    let mut database = open(&directory, &secrets);
    let first = 1_000_000;

    for later in [0, actions::REPEAT_SECONDS - 1, actions::REPEAT_SECONDS] {
        log_entry(&mut database, first + later, Action::Sync, Outcome::Refused);
    }

    let entries: Vec<(i64, u32)> = logged(&database, Action::Sync)
        .into_iter()
        .map(|entry| (entry.happened_at - first, entry.count))
        .collect();
    assert_eq!(entries, [(actions::REPEAT_SECONDS, 1), (0, 2)]);
}
