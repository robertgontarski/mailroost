//! Creating and replacing drafts: who may, what is refused before the server is asked, and what
//! the answer says about the server. Nothing here sends mail.
//!
//! A request is checked in the task of its connection, which also gets the password; the change
//! itself runs on the thread of its account, which checks the rights again and does not depend on
//! the client any more. No answer repeats anything the client sent.

use std::cell::OnceCell;
use std::sync::Arc;
use std::time::Duration;

use mailroost_core::db::Database;
use mailroost_core::db::accounts::{Account, AccountKind, AgentLevel};
use mailroost_core::db::actions::Outcome;
use mailroost_core::db::messages::{self, Address, MessageId};
use mailroost_core::drafts::{self, DraftChanges, DraftsError, OldVersion, Refusal, Writer};
use mailroost_core::imap::{DraftError, DraftStore as _, ImapDrafts};
use mailroost_core::mime::compose::{self, Draft, DraftFields, ThreadHeaders};
use mailroost_core::secret_store::Secret;
use tokio::sync::oneshot;
use tokio::time;

use crate::journal::{self, Ticket};
use crate::log::Event;
use crate::protocol::{DraftSaved, DraftStart, Failure, FailureKind, OldDraft, Person, Role};
use crate::request::{missing, owner};
use crate::schedule::{Schedule, Shared};
use crate::state::{State, addressed_account, permit, visible_accounts};

/// How long a request waits for the keychain before it says so.
const KEY_PATIENCE: Duration = Duration::from_secs(2);

const UNCHANGED: &str = "nothing was sent, and nothing on the server was changed";

const UNKNOWN: &str = "nothing was sent; whether a draft was saved or replaced is not known, so look \
                       in the drafts folder before trying again";

/// A change that was asked for. It has no `Debug`, because it is mail content.
pub(crate) enum Wanted {
    Create {
        start: DraftStart,
        to: Option<Vec<Address>>,
        cc: Vec<Address>,
        bcc: Vec<Address>,
        text: String,
    },
    Update {
        message: MessageId,
        changes: DraftChanges,
    },
}

fn addresses(people: Vec<Person>) -> Vec<Address> {
    people
        .into_iter()
        .map(|person| Address {
            name: person.name,
            address: person.address,
        })
        .collect()
}

impl Wanted {
    pub(crate) fn create(
        start: DraftStart,
        to: Option<Vec<Person>>,
        cc: Vec<Person>,
        bcc: Vec<Person>,
        text: String,
    ) -> Self {
        Self::Create {
            start,
            to: to.map(addresses),
            cc: addresses(cc),
            bcc: addresses(bcc),
            text,
        }
    }

    pub(crate) fn update(
        id: i64,
        to: Option<Vec<Person>>,
        cc: Option<Vec<Person>>,
        bcc: Option<Vec<Person>>,
        subject: Option<String>,
        text: Option<String>,
    ) -> Self {
        Self::Update {
            message: MessageId(id),
            changes: DraftChanges {
                to: to.map(addresses),
                cc: cc.map(addresses),
                bcc: bcc.map(addresses),
                subject,
                text,
            },
        }
    }

    /// Refuses what the request alone shows to be wrong, the limits of a draft among it.
    fn check(&self) -> Result<(), Failure> {
        let fields = match self {
            Self::Create {
                start,
                to,
                cc,
                bcc,
                text,
            } => DraftFields {
                to: to.clone().unwrap_or_default(),
                cc: cc.clone(),
                bcc: bcc.clone(),
                subject: match start {
                    DraftStart::New { subject, .. } => subject.clone(),
                    DraftStart::Reply { .. } => String::new(),
                },
                text: text.clone(),
                ..DraftFields::default()
            },
            Self::Update { changes, .. } => {
                if *changes == DraftChanges::default() {
                    return Err(refused(FailureKind::Usage, "there is nothing to change"));
                }
                DraftFields {
                    to: changes.to.clone().unwrap_or_default(),
                    cc: changes.cc.clone().unwrap_or_default(),
                    bcc: changes.bcc.clone().unwrap_or_default(),
                    subject: changes.subject.clone().unwrap_or_default(),
                    text: changes.text.clone().unwrap_or_default(),
                    ..DraftFields::default()
                }
            }
        };
        Draft::new(fields, ThreadHeaders::default())
            .map(drop)
            .map_err(|error| refused(FailureKind::Usage, error))
    }

    /// The account the change is for, if `role` may know of it and do with it what needs `needed`.
    // why: a closed account and what is in it answer exactly like what does not exist, so the level
    // is looked at only after the account was found among the visible ones
    fn permitted_account(
        &self,
        database: &Database,
        role: Role,
        needed: AgentLevel,
    ) -> Result<Account, Failure> {
        let account = self.account(database, role)?;
        permit(&account, role, needed).map_err(unchanged)?;
        Ok(account)
    }

    fn account(&self, database: &Database, role: Role) -> Result<Account, Failure> {
        let (message, login) = match self {
            Self::Create {
                start: DraftStart::New { account, .. },
                ..
            } => (None, account.clone()),
            Self::Create {
                start: DraftStart::Reply { id },
                ..
            } => {
                let message = MessageId(*id);
                (
                    Some(message),
                    owner(database, role, message).map_err(unchanged)?,
                )
            }
            Self::Update { message, .. } => (
                Some(*message),
                owner(database, role, *message).map_err(unchanged)?,
            ),
        };
        let row = match message {
            Some(message) => {
                messages::read(database.connection(), message)
                    .map_err(|error| unchanged(error.into()))?
                    .ok_or_else(|| unchanged(missing(message)))?
                    .account
            }
            None => {
                let visible = visible_accounts(database, role).map_err(unchanged)?;
                return addressed_account(visible, &login).map_err(unchanged);
            }
        };
        visible_accounts(database, role)
            .map_err(unchanged)?
            .into_iter()
            .find(|account| account.row_id == row)
            .ok_or_else(|| refused(FailureKind::NotFound, "there is no such account"))
    }
}

/// A failure before anything was asked of the server.
fn refused(kind: FailureKind, reason: impl std::fmt::Display) -> Failure {
    Failure::new(kind, format!("{reason}; {UNCHANGED}"))
}

fn unchanged(failure: Failure) -> Failure {
    refused(failure.kind, failure.message)
}

fn paused() -> Failure {
    refused(
        FailureKind::Authentication,
        "the account is paused because the server refused its password; the user has to check it \
         and run `mailroost sync`",
    )
}

fn waiting_for_keychain() -> Failure {
    refused(
        FailureKind::Database,
        "the daemon is waiting for the user to answer a dialog of the keychain; try again after that",
    )
}

/// Waits a short while for the database, which after a failure is opened again here and can wait on
/// the keychain.
pub(crate) async fn database_within_patience(state: &Arc<State>) -> Result<(), Failure> {
    time::timeout(KEY_PATIENCE, state.database())
        .await
        .map_err(|_| waiting_for_keychain())?
        .map_err(unchanged)?;
    Ok(())
}

/// One change on its way to the thread of its account.
pub(crate) struct DraftJob {
    role: Role,
    needed: AgentLevel,
    wanted: Wanted,
    password: Secret,
    answer: oneshot::Sender<Result<DraftSaved, Failure>>,
    /// The entry in the log of a change that an agent asked for.
    entry: Option<Ticket>,
}

impl DraftJob {
    /// Whether nobody waits for this change any more, so it will not be made.
    pub(crate) fn abandoned(&self) -> bool {
        self.answer.is_closed()
    }

    /// Ends a change that was not started.
    pub(crate) fn refuse(self, failure: Failure) {
        if let Some(entry) = self.entry {
            entry.not_run(failure.kind);
        }
        // why: a client that left needs no answer
        let _ = self.answer.send(Err(unchanged(failure)));
    }
}

/// Checks the request, gets the password, queues the change and waits for its end.
pub(crate) async fn answer(
    state: &Arc<State>,
    schedule: &Schedule,
    (role, needed): (Role, AgentLevel),
    wanted: Wanted,
    entry: &mut Option<Ticket>,
) -> Result<DraftSaved, Failure> {
    wanted.check()?;
    database_within_patience(state).await?;
    // why: what is inside says already that nothing was changed, what is outside does not
    let (wanted, account) = state
        .query_as(role, move |database| {
            Ok(wanted
                .permitted_account(database, role, needed)
                .map(|account| (wanted, account)))
        })
        .await
        .map_err(unchanged)??;
    if schedule.is_refused(account.row_id) {
        return Err(paused());
    }
    let password = schedule
        .password_within(&account, KEY_PATIENCE)
        .await
        .ok_or_else(waiting_for_keychain)?
        .map_err(unchanged)?;
    let (answer, answered) = oneshot::channel();
    let job = DraftJob {
        role,
        needed,
        wanted,
        password,
        answer,
        entry: entry.take(),
    };
    if !schedule.draft(&account, job) {
        return Err(refused(
            FailureKind::Other,
            "too many changes of drafts are waiting",
        ));
    }
    answered
        .await
        .unwrap_or_else(|_| Err(Failure::new(FailureKind::Other, UNKNOWN)))
}

/// The part that runs on the thread of the account.
pub(crate) async fn run(shared: &Arc<Shared>, writer: Writer<'_, '_>, job: DraftJob) {
    let DraftJob {
        role,
        needed,
        wanted,
        password,
        answer,
        mut entry,
    } = job;
    // why: nothing has begun, so what nobody waits for is not done
    if answer.is_closed() {
        return;
    }
    if let Some(entry) = &mut entry {
        entry.started();
    }
    let mut unclear = false;
    let asked = (role, needed, wanted);
    let result = change(shared, writer, asked, &password, &mut unclear).await;
    // why: recorded before the answer, so that whoever got it finds the entry
    if let Some(entry) = entry {
        let outcome = match &result {
            _ if unclear => None,
            Ok(_) => Some(Outcome::Done),
            Err(failure) => Some(journal::outcome_of(failure.kind)),
        };
        // why: only the entry of a read can refuse an answer
        let _ = entry.finish(outcome).await;
    }
    // why: a client that left needs no answer
    let _ = answer.send(result);
}

async fn change(
    shared: &Arc<Shared>,
    writer: Writer<'_, '_>,
    (role, needed, wanted): (Role, AgentLevel, Wanted),
    password: &Secret,
    unclear: &mut bool,
) -> Result<DraftSaved, Failure> {
    let database: &Database = match &writer {
        Writer::Database(database) => database,
        Writer::Paused(paused) => paused.database(),
    };
    // why: access may have been taken away, or the draft replaced, since the request came
    let account = wanted.permitted_account(database, role, needed)?;
    let id = account.row_id;
    if shared.is_refused(id) {
        return Err(paused());
    }
    let server = shared.state.server(&account.host, account.port);
    let gmail = account.kind == AccountKind::Gmail;
    let connect_drafts = async || {
        let mut store = ImapDrafts::new(server.clone(), gmail);
        let (login, password) = (account.login.clone(), password.clone());
        let logged_in = shared.log_in(id, async move {
            match store.login(&login, &password).await {
                Ok(()) => Ok(Ok(store)),
                Err(DraftError::Failed(error) | DraftError::Unknown(error)) => Err(error),
                Err(refused) => Ok(Err(refused)),
            }
        });
        logged_in.await.map_err(DraftError::Failed)?
    };
    // why: the quick pass after a saved draft holds the thread as any other does
    let until = OnceCell::new();
    let connect_mail = async || {
        let until = *until.get_or_init(|| time::Instant::now() + shared.timings.quick_limit);
        shared.connect_until(&account, password, until).await
    };

    let done = match wanted {
        Wanted::Create {
            start,
            to,
            cc,
            bcc,
            text,
        } => {
            let (reply_to, subject, thread) = match start {
                DraftStart::New { subject, .. } => (Vec::new(), subject, ThreadHeaders::default()),
                DraftStart::Reply { id } => {
                    let message = MessageId(id);
                    let answered = messages::read(database.connection(), message)
                        .map_err(|error| unchanged(error.into()))?
                        .ok_or_else(|| unchanged(missing(message)))?;
                    let reply = compose::reply(&answered);
                    (reply.to, reply.subject, reply.thread)
                }
            };
            let fields = DraftFields {
                from: compose::login_sender(&account.login),
                reply_to: Vec::new(),
                to: to.unwrap_or(reply_to),
                cc,
                bcc,
                subject,
                text,
            };
            let draft =
                Draft::new(fields, thread).map_err(|error| refused(FailureKind::Usage, error))?;
            drafts::create(writer, id, connect_drafts, connect_mail, &draft)
                .await
                .map(|saved| (saved, None))
        }
        Wanted::Update { message, changes } => {
            drafts::update(writer, message, connect_drafts, connect_mail, &changes)
                .await
                .map(|replaced| (replaced.new, Some(replaced.old)))
        }
    };

    match done {
        Ok((saved, old)) => {
            *unclear = old == Some(OldVersion::Unknown);
            shared.state.log.write(match old {
                None => Event::DraftSaved(id),
                Some(old) => Event::DraftReplaced(id, old),
            });
            Ok(DraftSaved {
                account: account.login.clone(),
                id: saved.number.map(|number| number.0),
                message_id: saved.message_id,
                old_version: old.map(|old| match old {
                    OldVersion::Moved => OldDraft::MovedToTrash,
                    OldVersion::StillThere => OldDraft::StillInDrafts,
                    OldVersion::ChangedMeanwhile => OldDraft::ChangedMeanwhile,
                    OldVersion::Unknown => OldDraft::Unknown,
                }),
            })
        }
        Err(error) => {
            *unclear = matches!(error, DraftsError::Unconfirmed(_));
            if let DraftsError::Server(error) | DraftsError::Unconfirmed(error) = error
                && error.refuses_password()
            {
                shared.refused(id);
            }
            let failure = failure(error);
            shared.state.log.write(Event::DraftFailed(id, failure.kind));
            Err(failure)
        }
    }
}

fn failure(error: DraftsError) -> Failure {
    match error {
        DraftsError::Refused(refusal) => {
            let kind = match refusal {
                Refusal::NoSuchAccount | Refusal::NoSuchMessage => FailureKind::NotFound,
                Refusal::Compose(_) => FailureKind::Usage,
                Refusal::Server(_) => FailureKind::Server,
                _ => FailureKind::Other,
            };
            refused(kind, refusal)
        }
        DraftsError::Server(error) => unchanged(error.into()),
        DraftsError::Unconfirmed(error) => {
            let failure = Failure::from(error);
            Failure::new(
                failure.kind,
                format!(
                    "{}; nothing was sent; the new version may or may not be in the drafts folder \
                     on the server, and an older version was not touched, so look there before \
                     trying again",
                    failure.message
                ),
            )
        }
        DraftsError::Db(error) => unchanged(error.into()),
    }
}
