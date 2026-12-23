//! The passwords of the accounts, asked for once, and the logins made with them, one at a time
//! for each account.

use std::future::Future;
use std::sync::Arc;
use std::time::Instant;

use mailroost_core::db::accounts::{Account, AccountRowId};
use mailroost_core::imap::{Command as ImapCommand, ImapError, ImapErrorKind, ImapSource};
use mailroost_core::secret_store::Secret;
use tokio::sync::watch;
use tokio::time;

use super::{Shared, lock};
use crate::bounded::{Bounded, within};
use crate::log::Event;
use crate::protocol::{Failure, FailureKind};
use crate::state::connect;

/// One request for a password; it holds `None` while the secret store has not answered.
pub(super) type Asked = watch::Receiver<Option<Result<Secret, Failure>>>;

impl Shared {
    // why: asked in a task of its own, so that a dialog about one account holds up nothing else,
    // and kept, so that an account is asked about only once
    pub(super) fn ask_password(self: &Arc<Self>, account: &Account) -> Asked {
        let id = account.row_id;
        let mut passwords = lock(&self.passwords);
        if let Some(asked) = passwords.get(&id) {
            return asked.clone();
        }
        let (answer, asked) = watch::channel(None);
        passwords.insert(id, asked.clone());
        self.planner().awaiting(id, true);
        let (shared, account) = (Arc::clone(self), account.clone());
        tokio::spawn(async move {
            let password = shared.state.password(&account).await;
            answer.send_replace(Some(password));
            shared.planner().awaiting(id, false);
            shared.wake(id);
        });
        asked
    }

    /// The password, or `None` while the secret store keeps the request waiting.
    pub(super) fn password_now(
        self: &Arc<Self>,
        account: &Account,
    ) -> Option<Result<Secret, Failure>> {
        let asked = self.ask_password(account);
        self.answered(account.row_id, &asked)
    }

    /// What `asked` holds. A failure is given out and dropped, so that the next try asks again.
    pub(super) fn answered(
        &self,
        id: AccountRowId,
        asked: &Asked,
    ) -> Option<Result<Secret, Failure>> {
        let answer = asked.borrow().clone()?;
        if answer.is_err() {
            let mut passwords = lock(&self.passwords);
            if passwords
                .get(&id)
                .is_some_and(|kept| kept.same_channel(asked))
            {
                passwords.remove(&id);
            }
        }
        Some(answer)
    }

    /// Has the next pass read the password again. A request that is still waiting stays.
    pub(super) fn forget_password(&self, id: AccountRowId) {
        let mut passwords = lock(&self.passwords);
        if passwords
            .get(&id)
            .is_some_and(|asked| asked.borrow().is_some())
        {
            passwords.remove(&id);
        }
    }

    /// For a task that can wait. An account thread cannot: see [`Self::ask_password`].
    pub(crate) async fn password(self: &Arc<Self>, account: &Account) -> Result<Secret, Failure> {
        let mut asked = self.ask_password(account);
        // why: an error is a request that was cut off, which the missing answer below covers
        let _ = asked.wait_for(Option::is_some).await;
        self.answered(account.row_id, &asked)
            .unwrap_or_else(|| Err(Failure::new(FailureKind::Other, "the daemon is stopping")))
    }

    pub(crate) fn is_refused(&self, account: AccountRowId) -> bool {
        self.planner().is_refused(account)
    }

    pub(crate) fn refused(&self, account: AccountRowId) {
        {
            let mut planner = self.planner();
            // why: a refusal is seen where the login was made and again where its pass ends
            if planner.is_refused(account) {
                return;
            }
            planner.refused(account, Instant::now());
        }
        self.state.log.write(Event::PasswordRefused(account));
        self.forget_password(account);
        self.watching.notify_one();
    }

    /// Runs `login` when its turn comes, or refuses without sending anything when the password
    /// of the account was refused meanwhile.
    // why: the watching connection and a pass would otherwise both send a password before either
    // has the answer, and a server locks an account after a few refused ones
    pub(crate) async fn log_in<T: Send + 'static>(
        self: &Arc<Self>,
        account: AccountRowId,
        login: impl Future<Output = Result<T, ImapError>> + Send + 'static,
    ) -> Result<T, ImapError> {
        let turn = Arc::clone(lock(&self.logins).entry(account).or_default());
        let shared = Arc::clone(self);
        let failed = |kind| ImapError {
            command: ImapCommand::Login,
            kind,
            code: None,
        };
        let waiting = Arc::new(());
        let caller = Arc::downgrade(&waiting);
        // why: a task of its own, as a password that is on its way is answered also when the
        // caller is dropped, and the turn lasts until then
        let done = tokio::spawn(async move {
            let _turn = turn.lock().await;
            // why: logins nobody waits for would queue up behind a very slow server
            if caller.strong_count() == 0 {
                return Err(failed(ImapErrorKind::NotConnected));
            }
            if shared.is_refused(account) {
                return Err(failed(ImapErrorKind::LoginRefused));
            }
            let done = login.await;
            if done.as_ref().is_err_and(ImapError::refuses_password) {
                shared.refused(account);
            }
            done
        })
        .await
        .unwrap_or_else(|_| Err(failed(ImapErrorKind::Panic)));
        drop(waiting);
        done
    }

    /// A new session of the account, logged in when its turn comes.
    pub(crate) async fn connect(
        self: &Arc<Self>,
        account: &Account,
        password: &Secret,
    ) -> Result<ImapSource, ImapError> {
        let server = self.state.server(&account.host, account.port);
        let (login, password) = (account.login.clone(), password.clone());
        self.log_in(account.row_id, async move {
            connect(&server, &login, &password).await
        })
        .await
    }

    /// [`Self::connect`] for a pass that has to end by `until`.
    pub(crate) async fn connect_until(
        self: &Arc<Self>,
        account: &Account,
        password: &Secret,
        until: time::Instant,
    ) -> Result<Bounded, ImapError> {
        let source = within(until, ImapCommand::Login, self.connect(account, password)).await?;
        Ok(Bounded { source, until })
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::time::Duration;

    use mailroost_core::secret_store::InMemorySecretStore;
    use tempfile::TempDir;
    use tokio::sync::oneshot;
    use tokio::task::{self, JoinHandle};

    use super::*;
    use crate::due::Timings;
    use crate::state::State;

    const ACCOUNT: AccountRowId = AccountRowId(1);

    // why: without the schedule, which would forget an account that the database does not hold
    fn shared(directory: &TempDir) -> Arc<Shared> {
        let secrets = Arc::new(InMemorySecretStore::default());
        Shared::new(
            State::new(directory.path().to_owned(), secrets, Vec::new()),
            Timings::default(),
        )
    }

    // why: on a runtime of one thread this lets every task go as far as it can
    async fn settle() {
        for _ in 0..32 {
            task::yield_now().await;
        }
    }

    /// A login that waits for the test and is then refused, with its caller.
    async fn held_login(
        shared: &Arc<Shared>,
    ) -> (JoinHandle<Result<(), ImapError>>, oneshot::Sender<()>) {
        let (answer, answered) = oneshot::channel::<()>();
        let shared = Arc::clone(shared);
        let caller = tokio::spawn(async move {
            shared
                .log_in(ACCOUNT, async move {
                    let _ = answered.await;
                    Err(ImapError {
                        command: ImapCommand::Login,
                        kind: ImapErrorKind::LoginRefused,
                        code: None,
                    })
                })
                .await
        });
        settle().await;
        (caller, answer)
    }

    fn next_login(
        shared: &Arc<Shared>,
        sent: &Arc<AtomicBool>,
    ) -> JoinHandle<Result<(), ImapError>> {
        let (shared, sent) = (Arc::clone(shared), Arc::clone(sent));
        tokio::spawn(async move {
            shared
                .log_in(ACCOUNT, async move {
                    sent.store(true, Ordering::SeqCst);
                    Ok(())
                })
                .await
        })
    }

    async fn assert_never_sent(
        next: JoinHandle<Result<(), ImapError>>,
        answer: oneshot::Sender<()>,
        sent: &AtomicBool,
    ) {
        settle().await;
        assert!(
            !sent.load(Ordering::SeqCst),
            "sent before the first had its answer"
        );
        answer.send(()).expect("the first login is still waiting");
        let refused = time::timeout(Duration::from_secs(30), next)
            .await
            .expect("an end in time")
            .expect("the caller");
        assert!(refused.is_err_and(|error| error.refuses_password()));
        assert!(!sent.load(Ordering::SeqCst), "sent after the refusal");
    }

    #[tokio::test]
    async fn a_login_that_waits_for_its_turn_is_not_sent_after_a_refusal() {
        let directory = TempDir::new().expect("a temporary directory");
        let shared = shared(&directory);
        let (_first, answer) = held_login(&shared).await;
        let sent = Arc::default();

        let next = next_login(&shared, &sent);

        assert_never_sent(next, answer, &sent).await;
    }

    #[tokio::test]
    async fn a_caller_that_is_dropped_keeps_the_turn_until_the_server_answered() {
        let directory = TempDir::new().expect("a temporary directory");
        let shared = shared(&directory);
        let (first, answer) = held_login(&shared).await;
        first.abort();
        assert!(first.await.is_err_and(|error| error.is_cancelled()));
        let sent = Arc::default();

        let next = next_login(&shared, &sent);

        assert_never_sent(next, answer, &sent).await;
    }

    #[tokio::test]
    async fn a_login_whose_caller_left_before_its_turn_is_not_sent() {
        let directory = TempDir::new().expect("a temporary directory");
        let shared = shared(&directory);
        let (answer, answered) = oneshot::channel::<()>();
        let first = Arc::clone(&shared);
        let first = tokio::spawn(async move {
            first
                .log_in(ACCOUNT, async move {
                    let _ = answered.await;
                    Ok(())
                })
                .await
        });
        settle().await;
        let sent = Arc::default();
        let gone = next_login(&shared, &sent);
        settle().await;
        gone.abort();
        assert!(gone.await.is_err_and(|error| error.is_cancelled()));

        answer.send(()).expect("the first login is still waiting");
        assert!(first.await.expect("the caller").is_ok());
        settle().await;

        assert!(!sent.load(Ordering::SeqCst), "sent for nobody");
    }
}
