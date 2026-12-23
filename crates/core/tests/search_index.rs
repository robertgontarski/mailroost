mod common;

use mailroost_core::db::messages::{self, Address, AddressRole, Message, MessageId, MessageText};
use mailroost_core::db::{Database, accounts};
use mailroost_core::secret_store::InMemorySecretStore;
use rusqlite::{Connection, params};
use tempfile::TempDir;

fn matches(connection: &Connection, word: &str) -> Vec<MessageId> {
    connection
        .prepare("SELECT rowid FROM message_fts WHERE message_fts MATCH ?1 ORDER BY rowid")
        .expect("search statement")
        .query_map([word], |row| row.get(0).map(MessageId))
        .expect("search")
        .collect::<Result<_, _>>()
        .expect("search rows")
}

/// Compares the index with the text it is built from and fails on any difference.
fn assert_index_is_consistent(connection: &Connection) {
    connection
        .execute(
            "INSERT INTO message_fts (message_fts, rank) VALUES ('integrity-check', 1)",
            [],
        )
        .expect("the search index matches the stored text");
}

fn to_several(account: accounts::AccountRowId, body: &str, recipients: &[&str]) -> Message {
    let mut message = common::message(
        account,
        MessageText {
            subject: "meeting".to_owned(),
            sender: "boss".to_owned(),
            recipients: recipients.join(", "),
            body: body.to_owned(),
        },
    );
    message.addresses.insert(
        AddressRole::To,
        recipients
            .iter()
            .map(|name| Address {
                name: Some((*name).to_owned()),
                address: "team@example.test".to_owned(),
            })
            .collect(),
    );
    message
}

#[test]
fn the_index_follows_messages_with_several_recipients_being_added_saved_again_and_removed() {
    let directory = TempDir::new().expect("temporary directory");
    let secrets = InMemorySecretStore::new();
    let database = Database::open(directory.path(), &secrets).expect("create the database");
    let connection = database.connection();
    let account =
        accounts::insert(connection, &common::new_account("user")).expect("insert account");

    let first = messages::insert(
        connection,
        &to_several(account, "agenda", &["Łukasz", "Marta", "Piotr"]),
    )
    .expect("insert first");
    let second = messages::insert(
        connection,
        &to_several(account, "minutes", &["Marta", "Zofia"]),
    )
    .expect("insert second");

    assert_eq!(matches(connection, "lukasz"), [first]);
    assert_eq!(matches(connection, "marta"), [first, second]);
    assert_index_is_consistent(connection);

    connection
        .execute(
            "INSERT INTO message_text (message_id, subject, sender, recipients, body)
             VALUES (?1, 'meeting', 'boss', 'Marta, Łucja', 'corrected')
             ON CONFLICT (message_id) DO UPDATE
                SET recipients = excluded.recipients, body = excluded.body",
            params![first.0],
        )
        .expect("save the text again");

    assert_index_is_consistent(connection);
    assert_eq!(matches(connection, "lukasz"), []);
    assert_eq!(matches(connection, "piotr"), []);
    assert_eq!(matches(connection, "agenda"), []);
    assert_eq!(matches(connection, "lucja"), [first]);
    assert_eq!(matches(connection, "marta"), [first, second]);

    messages::delete(connection, &[first]).expect("delete first");

    assert_index_is_consistent(connection);
    assert_eq!(matches(connection, "corrected"), []);
    assert_eq!(matches(connection, "lucja"), []);
    assert_eq!(matches(connection, "marta"), [second]);

    messages::delete(connection, &[second]).expect("delete second");

    assert_index_is_consistent(connection);
    assert_eq!(matches(connection, "meeting"), []);
}
