//! Drafts against the fake IMAP server and a real SQLCipher database. Every server is started
//! through `rig`, which checks at the end that nothing but a draft was changed on it.

mod create;
mod gmail;
mod refusals;
mod rig;
mod update;
