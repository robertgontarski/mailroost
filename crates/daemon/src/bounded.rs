//! A mail session that may not outlast a point in time. Past it every request fails as one whose
//! answer did not come, which synchronization takes like a lost connection: what was not stored is
//! asked for again and no message is counted as tried.

use std::collections::BTreeSet;

use mailroost_core::imap::{
    Capabilities, Command, ExaminedMailbox, FetchRequest, Fetched, ImapError, ImapErrorKind,
    ImapSource, ListedMailbox, MailSource, MailboxName, SearchCriteria, Uid,
};
use mailroost_core::secret_store::Secret;
use tokio::time::{self, Instant};

pub(crate) struct Bounded {
    pub(crate) source: ImapSource,
    pub(crate) until: Instant,
}

/// `request`, or a timeout when `until` comes first. A request is not begun after it.
pub(crate) async fn within<T>(
    until: Instant,
    command: Command,
    request: impl Future<Output = Result<T, ImapError>>,
) -> Result<T, ImapError> {
    let late = ImapError {
        command,
        kind: ImapErrorKind::Timeout,
        code: None,
    };
    if Instant::now() >= until {
        return Err(late);
    }
    time::timeout_at(until, request).await.unwrap_or(Err(late))
}

impl MailSource for Bounded {
    async fn login(&mut self, user: &str, password: &Secret) -> Result<(), ImapError> {
        within(
            self.until,
            Command::Login,
            self.source.login(user, password),
        )
        .await
    }

    async fn capabilities(&mut self) -> Result<Capabilities, ImapError> {
        within(self.until, Command::Capability, self.source.capabilities()).await
    }

    async fn list(&mut self) -> Result<Vec<ListedMailbox>, ImapError> {
        within(self.until, Command::List, self.source.list()).await
    }

    async fn examine(&mut self, mailbox: &MailboxName) -> Result<ExaminedMailbox, ImapError> {
        within(self.until, Command::Examine, self.source.examine(mailbox)).await
    }

    async fn search(&mut self, criteria: &SearchCriteria) -> Result<BTreeSet<Uid>, ImapError> {
        within(self.until, Command::Search, self.source.search(criteria)).await
    }

    async fn fetch(&mut self, request: &FetchRequest) -> Result<Fetched, ImapError> {
        within(self.until, Command::Fetch, self.source.fetch(request)).await
    }

    async fn logout(&mut self) -> Result<(), ImapError> {
        within(self.until, Command::Logout, self.source.logout()).await
    }
}
