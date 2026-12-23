//! Which folders of an account are synchronized.

use crate::db::accounts::AccountKind;
use crate::db::mailboxes::{MailboxListing, MailboxRole};
use crate::imap::{ListedMailbox, MailboxAttribute, MailboxName};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SkipReason {
    Junk,
    Trash,
    /// The server says it cannot be opened.
    NotSelectable,
    /// Gmail: its mail is in the folder with all mail.
    PartOfAllMail,
}

/// One folder of the server's list and what synchronization does with it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Folder {
    pub name: MailboxName,
    pub listing: MailboxListing,
    /// `None` for a folder that is synchronized.
    pub skip: Option<SkipReason>,
}

/// Junk and trash are told by their role. When the server gives one of these two roles to no
/// folder, the usual names decide for it, at the top level or directly under `INBOX`.
pub fn classify(kind: AccountKind, listed: &[ListedMailbox]) -> Vec<Folder> {
    let has = |wanted: &MailboxAttribute| {
        listed
            .iter()
            .any(|folder| folder.attributes.contains(wanted))
    };
    let junk_marked = has(&MailboxAttribute::Junk);
    let trash_marked = has(&MailboxAttribute::Trash);

    listed
        .iter()
        .map(|folder| {
            let name = folder.name.display();
            let usual = usual_name(&name, folder.delimiter.as_deref());
            let attributes = &folder.attributes;
            let role = if name.eq_ignore_ascii_case("INBOX") {
                Some(MailboxRole::Inbox)
            } else {
                attributes.iter().find_map(role_of).or(match usual {
                    Some(MailboxRole::Junk) if !junk_marked => usual,
                    Some(MailboxRole::Trash) if !trash_marked => usual,
                    _ => None,
                })
            };
            let skip = skip_reason(kind, folder.selectable(), role);
            Folder {
                listing: MailboxListing {
                    name_raw: folder.name.raw().to_owned(),
                    name,
                    role,
                    selectable: folder.selectable(),
                },
                name: folder.name.clone(),
                skip,
            }
        })
        .collect()
}

// why: rustc 1.100.1 at opt-level 2 and 3 miscompiles this decision when it is inlined into
// `classify`, and then skips every Gmail folder, the one with all mail included
#[inline(never)]
fn skip_reason(
    kind: AccountKind,
    selectable: bool,
    role: Option<MailboxRole>,
) -> Option<SkipReason> {
    if !selectable {
        return Some(SkipReason::NotSelectable);
    }
    match role {
        Some(MailboxRole::Junk) => Some(SkipReason::Junk),
        Some(MailboxRole::Trash) => Some(SkipReason::Trash),
        Some(MailboxRole::All) => None,
        _ if kind == AccountKind::Gmail => Some(SkipReason::PartOfAllMail),
        _ => None,
    }
}

fn role_of(attribute: &MailboxAttribute) -> Option<MailboxRole> {
    use MailboxAttribute as A;
    match attribute {
        A::All => Some(MailboxRole::All),
        A::Archive => Some(MailboxRole::Archive),
        A::Drafts => Some(MailboxRole::Drafts),
        A::Flagged => Some(MailboxRole::Flagged),
        A::Important => Some(MailboxRole::Important),
        A::Junk => Some(MailboxRole::Junk),
        A::Sent => Some(MailboxRole::Sent),
        A::Trash => Some(MailboxRole::Trash),
        _ => None,
    }
}

fn usual_name(name: &str, delimiter: Option<&str>) -> Option<MailboxRole> {
    let leaf = delimiter
        .and_then(|delimiter| name.split_once(delimiter))
        .filter(|(parent, _)| parent.eq_ignore_ascii_case("INBOX"))
        .map_or(name, |(_, leaf)| leaf);
    let is = |wanted: &str| leaf.eq_ignore_ascii_case(wanted);
    if is("Junk") || is("Spam") {
        Some(MailboxRole::Junk)
    } else if is("Trash") || is("Kosz") {
        Some(MailboxRole::Trash)
    } else {
        None
    }
}
