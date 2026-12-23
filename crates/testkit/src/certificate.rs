//! A certificate authority made for one server, and the certificates a client has to refuse.

use std::time::{Duration, SystemTime};

use rcgen::{
    BasicConstraints, CertificateParams, DnType, ExtendedKeyUsagePurpose, IsCa, Issuer, KeyPair,
    KeyUsagePurpose,
};

const DAY: Duration = Duration::from_secs(24 * 60 * 60);

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum CertificateKind {
    #[default]
    Valid,
    /// Signed by an authority other than the one in [`Identity::ca_der`].
    UnknownAuthority,
    /// Issued for `wrong.example.test` only.
    WrongHost,
    Expired,
}

/// The certificate of a server for `localhost` and `127.0.0.1`, and the authority to trust.
pub struct Identity {
    pub ca_der: Vec<u8>,
    pub ca_pem: String,
    pub certificate_der: Vec<u8>,
    pub certificate_pem: String,
    pub key_der: Vec<u8>,
    pub key_pem: String,
}

impl Identity {
    pub fn new(kind: CertificateKind) -> Self {
        let now = SystemTime::now();
        let (trusted, trusted_pem, trusted_issuer) = authority("Mailroost test authority", now);
        let issuer = match kind {
            CertificateKind::UnknownAuthority => authority("Unknown test authority", now).2,
            _ => trusted_issuer,
        };
        let names: &[&str] = match kind {
            CertificateKind::WrongHost => &["wrong.example.test"],
            _ => &["localhost", "127.0.0.1"],
        };
        let names: Vec<String> = names.iter().map(|&name| name.to_owned()).collect();
        let mut params = CertificateParams::new(names).expect("the names are valid");
        params.extended_key_usages = vec![ExtendedKeyUsagePurpose::ServerAuth];
        let (from, to) = match kind {
            CertificateKind::Expired => (now - 60 * DAY, now - 30 * DAY),
            _ => (now - DAY, now + 365 * DAY),
        };
        params.not_before = from.into();
        params.not_after = to.into();
        let key = KeyPair::generate().expect("a key can be generated");
        let certificate = params
            .signed_by(&key, &issuer)
            .expect("the certificate can be signed");
        Self {
            ca_der: trusted,
            ca_pem: trusted_pem,
            certificate_der: certificate.der().to_vec(),
            certificate_pem: certificate.pem(),
            key_der: key.serialize_der(),
            key_pem: key.serialize_pem(),
        }
    }
}

fn authority(name: &str, now: SystemTime) -> (Vec<u8>, String, Issuer<'static, KeyPair>) {
    let key = KeyPair::generate().expect("a key can be generated");
    let mut params = CertificateParams::new(Vec::<String>::new()).expect("no names to check");
    params.is_ca = IsCa::Ca(BasicConstraints::Unconstrained);
    params.distinguished_name.push(DnType::CommonName, name);
    params.key_usages = vec![KeyUsagePurpose::KeyCertSign, KeyUsagePurpose::CrlSign];
    params.not_before = (now - 90 * DAY).into();
    params.not_after = (now + 730 * DAY).into();
    let certificate = params
        .self_signed(&key)
        .expect("the authority can be signed");
    (
        certificate.der().to_vec(),
        certificate.pem(),
        Issuer::new(params, key),
    )
}
