//! The two tools that write. Every answer, also a refusal, says that nothing was sent and what is
//! on the mail server.

use std::path::Path;

use mailroost_daemon::client::ClientError;
use mailroost_daemon::protocol::wire::WireError;
use mailroost_daemon::protocol::{
    DraftSaved, DraftStart, OldDraft, Request, Response, SCHEMA, TOO_MANY_AGENTS,
    UNREADABLE_REQUEST,
};
use serde::Serialize;

use crate::arguments::Arguments;
use crate::call::{connect, unexpected};
use crate::result;

/// For a call that never reached the daemon.
pub(crate) fn not_asked(sentence: &str) -> String {
    format!("{sentence}; nothing was sent, and nothing on the server was changed")
}

pub(crate) async fn create(socket: &Path, arguments: &Arguments) -> Result<String, String> {
    let request = new_draft(arguments).map_err(|sentence| not_asked(&sentence))?;
    save(socket, request).await
}

pub(crate) async fn update(socket: &Path, arguments: &Arguments) -> Result<String, String> {
    let request = changes(arguments).map_err(|sentence| not_asked(&sentence))?;
    save(socket, request).await
}

fn new_draft(arguments: &Arguments) -> Result<Request, String> {
    let account = arguments.string("account")?;
    let reply = arguments.number("reply_to_id")?;
    let subject = arguments.string("subject")?;
    let start = match (account, reply) {
        (Some(account), None) => DraftStart::New {
            account: account.to_owned(),
            subject: subject.unwrap_or_default().to_owned(),
        },
        (None, Some(id)) if subject.is_none() => DraftStart::Reply { id },
        (None, Some(_)) => {
            return Err("an answer takes its subject from the message; leave `subject` out".into());
        }
        _ => {
            return Err(
                "give `account` for a new mail or `reply_to_id` for an answer, one of the two"
                    .into(),
            );
        }
    };
    Ok(Request::CreateDraft {
        start,
        to: arguments.people("to")?,
        cc: arguments.people("cc")?.unwrap_or_default(),
        bcc: arguments.people("bcc")?.unwrap_or_default(),
        text: arguments
            .string("text")?
            .ok_or("give `text` with the text of the mail")?
            .to_owned(),
    })
}

fn changes(arguments: &Arguments) -> Result<Request, String> {
    Ok(Request::UpdateDraft {
        id: arguments.id()?,
        to: arguments.people("to")?,
        cc: arguments.people("cc")?,
        bcc: arguments.people("bcc")?,
        subject: arguments.string("subject")?.map(str::to_owned),
        text: arguments.string("text")?.map(str::to_owned),
    })
}

async fn save(socket: &Path, request: Request) -> Result<String, String> {
    let mut client = connect(socket)
        .await
        .map_err(|sentence| not_asked(&sentence))?;
    match client.call(&request).await {
        Ok(Response::Draft(saved)) => written(saved),
        Ok(_) => Err(unknown(&unexpected())),
        // why: said before the daemon knew that it was a change of a draft
        Err(ClientError::Failed(failure))
            if [UNREADABLE_REQUEST, TOO_MANY_AGENTS].contains(&failure.message.as_str()) =>
        {
            Err(not_asked(&failure.message))
        }
        // why: the daemon's words already tell what is on the server
        Err(ClientError::Failed(failure)) => Err(failure.message),
        // why: a line that is too long is not written at all
        Err(error @ ClientError::Wire(WireError::TooLong)) => Err(not_asked(&error.to_string())),
        Err(error) => Err(unknown(&error.to_string())),
    }
}

/// For a request that may have reached the daemon and got no answer.
fn unknown(sentence: &str) -> String {
    format!(
        "{sentence}; nothing was sent; whether a draft was saved or replaced is not known, so look \
         in the drafts folder before trying again"
    )
}

#[derive(Serialize)]
struct Written {
    schema: u32,
    /// Always false: a draft is not sent.
    sent: bool,
    account: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    id: Option<i64>,
    message_id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    old_version: Option<OldDraft>,
    note: String,
}

fn written(saved: DraftSaved) -> Result<String, String> {
    let mut note = "Nothing was sent. The draft is saved in the drafts folder on the server; only \
                    the user can send it, from their mail program."
        .to_owned();
    if let Some(old) = saved.old_version {
        note.push_str(match old {
            OldDraft::MovedToTrash => " The old version was moved to the trash.",
            OldDraft::StillInDrafts => {
                " The old version could not be moved and is still in the drafts folder beside the \
                 new one; tell the user that there are two."
            }
            OldDraft::ChangedMeanwhile => {
                " The old version was changed or removed on the server meanwhile and was not moved; \
                 tell the user to compare what is in the drafts folder."
            }
            OldDraft::Unknown => {
                " What became of the old version is not known: it is not confirmed to be in the \
                 trash. It may still be in the drafts folder, or the user's mail program may have \
                 replaced, deleted or sent it meanwhile. Tell the user to look in the drafts, \
                 trash and sent folders before sending the new draft."
            }
        });
    }
    note.push_str(if saved.id.is_some() {
        " `id` is the number of this version."
    } else {
        " It has no number yet: it gets one with a later synchronization, when search_messages can \
         find it. Do not save it again."
    });
    let answer = Written {
        schema: SCHEMA,
        sent: false,
        account: saved.account,
        id: saved.id,
        message_id: saved.message_id,
        old_version: saved.old_version,
        note,
    };
    // why: the draft is saved, so an answer that cannot be written still has to say so
    result::fitting(&answer)?.ok_or_else(|| {
        "nothing was sent; the draft is saved on the server, but the answer is too large".to_owned()
    })
}
