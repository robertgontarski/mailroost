//! What `APPEND` and `UID MOVE` do to the mailbox.

use crate::command::Token;
use crate::mime::Entity;
use crate::server::{Answer, Status};
use crate::store::{Message, Store};

/// Whether messages can be put into this folder, and the refusal when they cannot.
pub(crate) fn destination(store: &Store, name: &str) -> Result<(), Answer> {
    match store.find(name) {
        Some(folder) if folder.selectable() => Ok(()),
        _ => Err(Answer::refused("TRYCREATE")),
    }
}

/// `mailbox [(flags)] ["date-time"] {content}`; the caller has checked that a literal ends it.
pub(crate) fn append(store: &mut Store, arguments: &[Token]) -> Answer {
    let [name, rest @ .., Token::String(content)] = arguments else {
        return Answer::new(Status::Bad);
    };
    let name = name.text();
    if let Err(refusal) = destination(store, &name) {
        return refusal;
    }
    let (flags, rest) = match rest.split_first() {
        Some((Token::Open, inside)) => {
            let Some(close) = inside.iter().position(|token| *token == Token::Close) else {
                return Answer::new(Status::Bad);
            };
            (&inside[..close], &inside[close + 1..])
        }
        _ => (&rest[..0], rest),
    };
    let date = match rest {
        [] => None,
        [Token::String(date)] => match date_time(date) {
            Some(date) => Some(date),
            None => return Answer::new(Status::Bad),
        },
        _ => return Answer::new(Status::Bad),
    };
    let known = ["\\Answered", "\\Flagged", "\\Deleted", "\\Seen", "\\Draft"];
    let mut message = Message::new("");
    for flag in flags {
        let flag = flag.text();
        // why: keywords are the client's to choose, system flags are not
        let system = known.iter().find(|name| name.eq_ignore_ascii_case(&flag));
        match system {
            Some(&system) => message.flags.insert(system.to_owned()),
            None if flag.starts_with('\\') => return Answer::new(Status::Bad),
            None => message.flags.insert(flag),
        };
    }
    if content.is_empty() {
        return Answer::new(Status::No);
    }
    // why: set here, so that the bytes stay as they arrived
    message.content.clone_from(content);
    if date.is_some() {
        message.internal_date = date;
    }
    if store.gmail {
        message.gmail_thread_id = thread_of(store, content).unwrap_or(0);
        if message.flags.contains("\\Draft") {
            message.labels.push("\\Draft".to_owned());
        }
    }
    let uid = store.add(&name, message);
    if store.gmail {
        show_in_all_mail(store, &name, uid);
    }
    let code = store
        .uidplus
        .then(|| format!("APPENDUID {} {uid}", store.folder(&name).uid_validity));
    let mut answer = Answer::ok(Vec::new());
    answer.code = code;
    answer
}

/// `dd-Mon-yyyy hh:mm:ss +zzzz`, the day padded with a space or a zero.
fn date_time(text: &[u8]) -> Option<String> {
    const SHAPE: &[u8] = b"_0-aaa-0000 00:00:00 +0000";
    let fits = text.len() == SHAPE.len()
        && text.iter().zip(SHAPE).all(|(&byte, &shape)| match shape {
            b'_' => byte == b' ' || byte.is_ascii_digit(),
            b'0' => byte.is_ascii_digit(),
            b'a' => byte.is_ascii_alphabetic(),
            b'+' => byte == b'+' || byte == b'-',
            _ => byte == shape,
        });
    fits.then(|| String::from_utf8_lossy(text).into_owned())
}

/// The Gmail thread of a message that this one answers.
fn thread_of(store: &Store, content: &[u8]) -> Option<u64> {
    let header = Entity::parse(content);
    let answered: Vec<u8> = ["In-Reply-To", "References"]
        .iter()
        .filter_map(|name| header.field(name))
        .flat_map(|value| [value, b" ".to_vec()].concat())
        .collect();
    let answered: Vec<&[u8]> = answered
        .split(u8::is_ascii_whitespace)
        .filter(|id| !id.is_empty())
        .collect();
    store
        .folders
        .iter()
        .flat_map(|folder| &folder.messages)
        .find(|message| {
            Entity::parse(&message.content)
                .field("Message-ID")
                .is_some_and(|id| answered.contains(&id.as_slice()))
        })
        .map(|message| message.gmail_thread_id)
}

/// `\All` of Gmail holds everything that is neither in the trash nor junk.
fn show_in_all_mail(store: &mut Store, folder: &str, uid: u32) {
    let Some(all) = store.all_mail() else {
        return;
    };
    if all == folder || discards(store, folder) {
        return;
    }
    let message = store.message(folder, uid).clone();
    if store.gmail_all_delayed {
        store.deferred.push(message);
    } else {
        store.add(&all, message);
    }
}

fn discards(store: &Store, folder: &str) -> bool {
    let folder = store.folder(folder);
    folder.has_attribute("\\Trash") || folder.has_attribute("\\Junk")
}

/// Moves existing messages and returns their UIDs in the destination, in the same order.
pub(crate) fn move_messages(store: &mut Store, from: &str, to: &str, uids: &[u32]) -> Vec<u32> {
    let mut copied = Vec::with_capacity(uids.len());
    for &uid in uids {
        let message = store.message(from, uid).clone();
        let gmail_id = message.gmail_message_id;
        store.expunge(from, uid);
        copied.push(store.add(to, message));
        if store.gmail && discards(store, to) {
            store
                .deferred
                .retain(|message| message.gmail_message_id != gmail_id);
            let Some(all) = store.all_mail() else {
                continue;
            };
            let gone: Vec<u32> = store
                .folder(&all)
                .messages
                .iter()
                .filter(|message| message.gmail_message_id == gmail_id)
                .map(|message| message.uid)
                .collect();
            for uid in gone {
                store.expunge(&all, uid);
            }
        }
    }
    copied
}
