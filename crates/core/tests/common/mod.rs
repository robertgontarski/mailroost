use std::collections::{BTreeMap, BTreeSet};
use std::num::NonZeroU16;

use mailroost_core::db::accounts::{AccountKind, AccountRowId, NewAccount, SyncLimit};
use mailroost_core::db::messages::{BodyState, Message, MessageText};
use mailroost_core::secret_store::AccountId;

pub fn new_account(login: &str) -> NewAccount {
    NewAccount {
        uuid: AccountId::random().expect("random account id"),
        kind: AccountKind::Imap,
        host: "imap.example.test".to_owned(),
        port: NonZeroU16::new(993).expect("non-zero port"),
        login: login.to_owned(),
        limit: SyncLimit::Full,
    }
}

pub fn message(account: AccountRowId, text: MessageText) -> Message {
    Message {
        account,
        gmail: None,
        message_id: None,
        in_reply_to: None,
        references: None,
        internal_date: None,
        sent_date: None,
        size: 0,
        body_state: BodyState::Complete,
        text,
        html: None,
        addresses: BTreeMap::new(),
        labels: BTreeSet::new(),
        attachments: Vec::new(),
    }
}
