use std::error::Error;
use std::fmt;
use std::io;

/// The request that failed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Command {
    Login,
    Capability,
    List,
    Examine,
    Search,
    Fetch,
    Idle,
    Append,
    Select,
    Move,
    Logout,
}

/// A response code this client knows by name. Any other code is dropped, because it is server text.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ServerCode {
    Alert,
    AuthenticationFailed,
    AuthorizationFailed,
    Cannot,
    ClientBug,
    ContactAdmin,
    Corruption,
    Expired,
    ExpungeIssued,
    InUse,
    Limit,
    NonExistent,
    NoPerm,
    OverQuota,
    Parse,
    PrivacyRequired,
    ServerBug,
    Throttled,
    TryCreate,
    Unavailable,
    WebAlert,
}

impl ServerCode {
    pub(super) fn from_token(token: &[u8]) -> Option<Self> {
        const KNOWN: [(&str, ServerCode); 21] = [
            ("ALERT", ServerCode::Alert),
            ("AUTHENTICATIONFAILED", ServerCode::AuthenticationFailed),
            ("AUTHORIZATIONFAILED", ServerCode::AuthorizationFailed),
            ("CANNOT", ServerCode::Cannot),
            ("CLIENTBUG", ServerCode::ClientBug),
            ("CONTACTADMIN", ServerCode::ContactAdmin),
            ("CORRUPTION", ServerCode::Corruption),
            ("EXPIRED", ServerCode::Expired),
            ("EXPUNGEISSUED", ServerCode::ExpungeIssued),
            ("INUSE", ServerCode::InUse),
            ("LIMIT", ServerCode::Limit),
            ("NONEXISTENT", ServerCode::NonExistent),
            ("NOPERM", ServerCode::NoPerm),
            ("OVERQUOTA", ServerCode::OverQuota),
            ("PARSE", ServerCode::Parse),
            ("PRIVACYREQUIRED", ServerCode::PrivacyRequired),
            ("SERVERBUG", ServerCode::ServerBug),
            ("THROTTLED", ServerCode::Throttled),
            ("TRYCREATE", ServerCode::TryCreate),
            ("UNAVAILABLE", ServerCode::Unavailable),
            ("WEBALERT", ServerCode::WebAlert),
        ];
        KNOWN
            .iter()
            .find(|(name, _)| token.eq_ignore_ascii_case(name.as_bytes()))
            .map(|&(_, code)| code)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ImapErrorKind {
    LoginRefused,
    /// Tagged `NO`.
    No,
    /// Tagged `BAD`.
    Bad,
    /// The server ended the session with `BYE`.
    Bye,
    /// The connection ended before the final `OK`.
    Disconnected,
    Timeout,
    /// A response that cannot be parsed, or nests deeper than this client accepts.
    Parse,
    ResponseTooLarge,
    /// The session task panicked.
    Panic,
    CertificateRefused,
    Network(io::ErrorKind),
    /// A well-formed response that does not belong where it arrived.
    Protocol,
    /// A request that was refused before anything was sent.
    InvalidInput,
    /// No session is open: there was no login, or an earlier failure closed it.
    NotConnected,
}

// why: nothing here holds text from the server or from a library, which can carry mail content
/// Every error of a sent request closes the session; log in again to continue.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ImapError {
    pub command: Command,
    pub kind: ImapErrorKind,
    pub code: Option<ServerCode>,
}

impl ImapError {
    /// Whether the server refused the password itself. A refused login with a code that names a
    /// passing trouble is worth another try; any other one, with no code or an unknown one, is
    /// not, so that the server does not lock the account.
    pub fn refuses_password(&self) -> bool {
        use ServerCode as C;
        self.kind == ImapErrorKind::LoginRefused
            && !matches!(
                self.code,
                Some(C::InUse | C::Limit | C::ServerBug | C::Throttled | C::Unavailable)
            )
    }

    pub(super) fn new(command: Command, kind: ImapErrorKind) -> Self {
        Self {
            command,
            kind,
            code: None,
        }
    }
}

impl fmt::Display for ImapError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let request = match self.command {
            Command::Login => "logging in",
            Command::Capability => "reading the server capabilities",
            Command::List => "listing folders",
            Command::Examine => "opening a folder",
            Command::Search => "searching a folder",
            Command::Fetch => "downloading messages",
            Command::Idle => "waiting for new mail",
            Command::Append => "saving a draft",
            Command::Select => "opening the drafts folder for a change",
            Command::Move => "moving a draft to the trash",
            Command::Logout => "logging out",
        };
        write!(f, "{request} failed: ")?;
        match self.kind {
            ImapErrorKind::LoginRefused => f.write_str("the server refused the login"),
            ImapErrorKind::No => f.write_str("the server refused the request"),
            ImapErrorKind::Bad => f.write_str("the server did not accept the command"),
            ImapErrorKind::Bye => f.write_str("the server closed the session"),
            ImapErrorKind::Disconnected => f.write_str("the connection was lost"),
            ImapErrorKind::Timeout => f.write_str("the server did not answer in time"),
            ImapErrorKind::Parse => f.write_str("the server response cannot be read"),
            ImapErrorKind::ResponseTooLarge => f.write_str("the server response is too large"),
            ImapErrorKind::Panic => f.write_str("reading the server response crashed"),
            ImapErrorKind::CertificateRefused => {
                f.write_str("the server certificate is not trusted")
            }
            ImapErrorKind::Network(kind) => write!(f, "network error: {kind}"),
            ImapErrorKind::Protocol => f.write_str("the server broke the protocol"),
            ImapErrorKind::InvalidInput => f.write_str("a value cannot be sent to the server"),
            ImapErrorKind::NotConnected => f.write_str("there is no open session"),
        }?;
        if let Some(code) = self.code {
            write!(f, " ({code:?})")?;
        }
        Ok(())
    }
}

impl Error for ImapError {}

#[cfg(test)]
mod tests {
    use super::*;

    fn refused_with(code: Option<&str>) -> bool {
        let mut error = ImapError::new(Command::Login, ImapErrorKind::LoginRefused);
        error.code = code.and_then(|code| ServerCode::from_token(code.as_bytes()));
        error.refuses_password()
    }

    #[test]
    fn a_passing_trouble_is_not_taken_for_a_refused_password() {
        for code in ["INUSE", "LIMIT", "SERVERBUG", "THROTTLED", "UNAVAILABLE"] {
            assert!(!refused_with(Some(code)), "{code}");
        }
    }

    #[test]
    fn any_other_refused_login_is_a_refused_password() {
        assert!(refused_with(None));
        for code in [
            "AUTHENTICATIONFAILED",
            "AUTHORIZATIONFAILED",
            "CONTACTADMIN",
            "EXPIRED",
            "PRIVACYREQUIRED",
            "X-UNKNOWN",
        ] {
            assert!(refused_with(Some(code)), "{code}");
        }
    }
}
