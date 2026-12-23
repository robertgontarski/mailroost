use std::error::Error;
use std::fmt;

// why: no variant holds a library error, because those can carry the secret itself
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SecretError {
    Missing,
    Locked,
    AccessRefused,
    Backend { status: Option<i32> },
}

impl fmt::Display for SecretError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Missing => f.write_str("the secret store has no such entry"),
            Self::Locked => f.write_str(
                "the keychain cannot show a prompt, most likely because it is locked; unlock it \
                 and try again",
            ),
            // why: a denied prompt, a cancelled unlock window and a refused overwrite cannot be
            // told apart reliably, so the message does not pick one
            Self::AccessRefused => f.write_str(
                "access to the keychain entry was not granted: the request was denied or \
                 cancelled, or the keychain stayed locked",
            ),
            Self::Backend { status: None } => f.write_str("the secret store failed"),
            Self::Backend {
                status: Some(status),
            } => write!(f, "the secret store failed (system status {status})"),
        }
    }
}

impl Error for SecretError {}
