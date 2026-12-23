use std::error::Error;
use std::fmt::{self, Write as _};
use std::io;
use std::str::FromStr;

use crate::random;

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct AccountId(String);

impl AccountId {
    /// A new random (version 4) UUID; the error is the failure to read the system generator.
    pub fn random() -> Result<Self, io::ErrorKind> {
        let mut bytes = [0; 16];
        random::fill(&mut bytes)?;
        // why: RFC 9562 fixes the version and variant bits of a random UUID
        bytes[6] = (bytes[6] & 0x0f) | 0x40;
        bytes[8] = (bytes[8] & 0x3f) | 0x80;

        let mut text = String::with_capacity(36);
        for (index, byte) in bytes.iter().enumerate() {
            if matches!(index, 4 | 6 | 8 | 10) {
                text.push('-');
            }
            // why: writing into a String cannot fail
            let _ = write!(text, "{byte:02x}");
        }
        Ok(Self(text))
    }

    pub fn parse(text: &str) -> Result<Self, InvalidAccountId> {
        let hyphenated_uuid = text.len() == 36
            && text.bytes().enumerate().all(|(index, byte)| match index {
                8 | 13 | 18 | 23 => byte == b'-',
                _ => byte.is_ascii_hexdigit(),
            });
        if hyphenated_uuid {
            // why: one account must map to one keychain entry whatever case the caller used
            Ok(Self(text.to_ascii_lowercase()))
        } else {
            Err(InvalidAccountId)
        }
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl FromStr for AccountId {
    type Err = InvalidAccountId;

    fn from_str(text: &str) -> Result<Self, Self::Err> {
        Self::parse(text)
    }
}

// why: the rejected text is not kept, because it may be an e-mail address or a password
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct InvalidAccountId;

impl fmt::Display for InvalidAccountId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("the account id is not a hyphenated UUID")
    }
}

impl Error for InvalidAccountId {}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum SecretKey {
    DatabaseKeyV1,
    ImapPassword(AccountId),
}

impl SecretKey {
    pub fn entry_name(&self) -> String {
        match self {
            Self::DatabaseKeyV1 => "db-key:v1".to_owned(),
            Self::ImapPassword(account) => format!("imap:{}", account.as_str()),
        }
    }
}
