//! The certificates of a TLS case, made for the case when it runs, so no
//! key is kept in the repository.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use rcgen::{
    BasicConstraints, Certificate, CertificateParams, DnType, IsCa, KeyPair, KeyUsagePurpose,
};
use tokio_rustls::rustls;
use tokio_rustls::rustls::pki_types::{PrivateKeyDer, PrivatePkcs8KeyDer};

use crate::case::{RootStore, Tls};

/// What a TLS case's server serves with, and the file that stands in for
/// the platform's root store on the case's client.
pub struct CaseCertificates {
    pub server_config: Arc<rustls::ServerConfig>,
    pub root_store_file: PathBuf,
}

/// A certificate authority that lives as long as one case: its
/// certificate and the key it signs with.
fn certificate_authority(name: &str) -> (Certificate, KeyPair) {
    let mut params = CertificateParams::new(Vec::<String>::new()).expect("a CA's parameters");
    params.is_ca = IsCa::Ca(BasicConstraints::Unconstrained);
    params.distinguished_name.push(DnType::CommonName, name);
    params.key_usages = vec![KeyUsagePurpose::KeyCertSign, KeyUsagePurpose::CrlSign];
    let key = KeyPair::generate().expect("a CA's key");
    let certificate = params.self_signed(&key).expect("a CA's certificate");
    (certificate, key)
}

impl CaseCertificates {
    /// A server certificate for the case's name, signed by a CA made for
    /// the case, the protocols the server offers by ALPN, and a root store
    /// file that holds that CA, another CA, or nothing, as the case's `tls`
    /// says.
    pub fn new(case_name: &str, tls: &Tls) -> Self {
        let (server_ca, server_ca_key) = certificate_authority("AURA SDK conformance CA");
        let server_key = KeyPair::generate().expect("the server's key");
        let server_certificate = CertificateParams::new(vec![tls.certificate_name.clone()])
            .expect("the server's certificate parameters")
            .signed_by(&server_key, &server_ca, &server_ca_key)
            .expect("the server's certificate");
        let root_store_pem = match tls.root_store {
            RootStore::Trusted => server_ca.pem(),
            RootStore::Untrusted => {
                let (another_ca, _) = certificate_authority("a CA the server does not use");
                another_ca.pem()
            }
            RootStore::Empty => String::new(),
        };
        let root_store_file =
            Path::new(env!("CARGO_TARGET_TMPDIR")).join(format!("{case_name}-root-store.pem"));
        std::fs::write(&root_store_file, root_store_pem)
            .unwrap_or_else(|error| panic!("writing {}: {error}", root_store_file.display()));

        let provider = Arc::new(rustls::crypto::aws_lc_rs::default_provider());
        let mut server_config = rustls::ServerConfig::builder_with_provider(provider)
            .with_safe_default_protocol_versions()
            .expect("the provider's protocol versions")
            .with_no_client_auth()
            .with_single_cert(
                vec![server_certificate.der().clone()],
                PrivateKeyDer::Pkcs8(PrivatePkcs8KeyDer::from(server_key.serialize_der())),
            )
            .expect("the server's certificate and key");
        server_config.alpn_protocols = tls
            .alpn
            .iter()
            .map(|protocol| protocol.as_bytes().to_vec())
            .collect();
        Self {
            server_config: Arc::new(server_config),
            root_store_file,
        }
    }
}
