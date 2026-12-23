//! Test support shared by the Mailroost crates. Only ever a dev-dependency.
//!
//! [`FakeServer`] is an IMAP server over TLS on `127.0.0.1` with a mailbox a test can change while
//! it runs. It shares no code and no parser with the client it tests. It runs on its own thread, so
//! it serves synchronous and asynchronous tests alike.
//!
//! ```
//! use mailroost_testkit::{FakeServer, Folder, Message, Store};
//!
//! let mut store = Store::new("user@example.test", "app password");
//! store.add_folder(Folder::new("INBOX"));
//! let uid = store.add("INBOX", Message::plain("Hello", "First message"));
//!
//! let server = FakeServer::start(store);
//! // connect to `server.host()`, `server.port()`, trusting `server.ca_der()`
//! server.update(|store| store.set_flags("INBOX", uid, &["\\Seen"]));
//! assert!(server.commands().is_empty());
//! ```

mod certificate;
mod command;
mod fault;
mod fetch;
mod mime;
mod server;
mod store;

pub use certificate::{CertificateKind, Identity};
pub use fault::{Action, Fault};
pub use server::{FakeServer, Received};
pub use store::{Folder, LabelForm, Message, Store, Structure};
