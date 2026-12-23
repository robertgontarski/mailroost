//! Synchronization against the fake IMAP server and a real SQLCipher database. Every server is
//! started through `rig`, which checks at the end that nothing was sent that could change it.

mod accounts;
mod certificates;
mod changes;
mod folders;
mod log_leak;
mod omitted;
mod quick;
mod resume;
mod rig;
mod selection;
mod threads;
mod uidvalidity;
