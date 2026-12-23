//! A server whose certificate is not good never sees a command, and so never the password.

use mailroost_core::db::accounts::AccountKind;
use mailroost_core::imap::ImapErrorKind;
use mailroost_core::sync::{SyncError, SyncOptions};
use mailroost_testkit::CertificateKind;

use crate::rig::{Client, Server, inbox_of};

#[test]
fn an_unknown_authority_a_wrong_host_name_and_an_expired_certificate_are_refused() {
    for kind in [
        CertificateKind::UnknownAuthority,
        CertificateKind::WrongHost,
        CertificateKind::Expired,
    ] {
        let server = Server::start_with(inbox_of(1), kind);
        let mut client = Client::new(AccountKind::Imap);

        let ended = client.try_sync(&server, SyncOptions::default());

        let Err(SyncError::Imap(error)) = ended else {
            panic!("{kind:?}: {ended:?}");
        };
        assert_eq!(error.kind, ImapErrorKind::CertificateRefused, "{kind:?}");
        assert!(server.commands().is_empty(), "{kind:?}");
        assert_eq!(client.message_count(), 0);
    }
}
