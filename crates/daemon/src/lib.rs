//! The daemon of Mailroost: its server on a local socket, what goes over that socket, and the
//! client that the command line and the MCP server talk to it with.

mod account;
mod bounded;
pub mod client;
mod draft;
mod due;
mod journal;
mod keys;
mod log;
pub mod protocol;
mod request;
mod schedule;
pub mod server;
mod socket;
mod state;
mod watch;
