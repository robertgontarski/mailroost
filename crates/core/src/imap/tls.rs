//! TLS from the first byte, with the certificate always verified.

use std::io;
use std::sync::Arc;

use rustls::ClientConfig;
use rustls::pki_types::{CertificateDer, ServerName};
use rustls_platform_verifier::Verifier;
use tokio::net::TcpStream;
use tokio_rustls::TlsConnector;
use tokio_rustls::client::TlsStream;

use super::error::ImapErrorKind;

pub(super) async fn connect(
    host: &str,
    port: u16,
    extra_roots: &[Vec<u8>],
) -> Result<TlsStream<TcpStream>, ImapErrorKind> {
    let name = ServerName::try_from(host.to_owned()).map_err(|_| ImapErrorKind::InvalidInput)?;
    let config = configuration(extra_roots).map_err(|_| ImapErrorKind::CertificateRefused)?;
    let tcp = TcpStream::connect((host, port))
        .await
        .map_err(|error| ImapErrorKind::Network(error.kind()))?;
    TlsConnector::from(Arc::new(config))
        .connect(name, tcp)
        .await
        .map_err(|error| handshake_failure(&error))
}

fn configuration(extra_roots: &[Vec<u8>]) -> Result<ClientConfig, rustls::Error> {
    let provider = Arc::new(rustls::crypto::aws_lc_rs::default_provider());
    let verifier = if extra_roots.is_empty() {
        Verifier::new(Arc::clone(&provider))?
    } else {
        Verifier::new_with_extra_roots(
            extra_roots.iter().cloned().map(CertificateDer::from),
            Arc::clone(&provider),
        )?
    };
    Ok(ClientConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()?
        // why: the only way to hand rustls the verifier of the operating system
        .dangerous()
        .with_custom_certificate_verifier(Arc::new(verifier))
        .with_no_client_auth())
}

fn handshake_failure(error: &io::Error) -> ImapErrorKind {
    match error
        .get_ref()
        .and_then(|inner| inner.downcast_ref::<rustls::Error>())
    {
        Some(rustls::Error::InvalidCertificate(_)) => ImapErrorKind::CertificateRefused,
        _ if error.kind() == io::ErrorKind::UnexpectedEof => ImapErrorKind::Disconnected,
        _ => ImapErrorKind::Network(error.kind()),
    }
}
