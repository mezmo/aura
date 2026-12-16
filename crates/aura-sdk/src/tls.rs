//! TLS for an `https` URL.

use std::sync::Arc;

use rustls::RootCertStore;
use rustls::crypto::aws_lc_rs;

use crate::error::ClientBuildError;

/// A TLS client config that checks AURA's certificate against the
/// platform's root store.
///
/// Behaviour rule B25, reaching AURA over TLS (`BEHAVIOUR.md`).
///
/// `rustls-native-certs` reads the operating system's store, or only the
/// file and directories `SSL_CERT_FILE` and `SSL_CERT_DIR` name when either
/// is set. A certificate that does not load or parse is skipped, as an
/// unreadable file in the store is, so the client trusts what does. A
/// store left with no certificate is refused here, since every call over it
/// would fail. The crypto provider is named rather than taken from the
/// process, so a program that installs none still gets one.
pub(crate) fn client_config_with_platform_roots()
-> Result<Arc<rustls::ClientConfig>, ClientBuildError> {
    let platform_store = rustls_native_certs::load_native_certs();
    let mut roots = RootCertStore::empty();
    let (added, _unparsable) = roots.add_parsable_certificates(platform_store.certs);
    if added == 0 {
        let reason = match platform_store.errors.first() {
            Some(error) => format!("the platform's root store holds no certificate: {error}"),
            None => "the platform's root store holds no certificate".to_owned(),
        };
        return Err(ClientBuildError::Tls(reason));
    }
    let config =
        rustls::ClientConfig::builder_with_provider(Arc::new(aws_lc_rs::default_provider()))
            .with_safe_default_protocol_versions()
            .map_err(|error| ClientBuildError::Tls(error.to_string()))?
            .with_root_certificates(roots)
            .with_no_client_auth();
    Ok(Arc::new(config))
}

/// The fixed name of the TLS failure a call met, or `None` when it met none.
///
/// Behaviour rule B25.4 (`BEHAVIOUR.md`). The name is all that is kept: a
/// certificate error can carry text from AURA's certificate, such as the
/// names it was issued for.
pub(crate) fn tls_failure_kind(error: &(dyn std::error::Error + 'static)) -> Option<&'static str> {
    let mut next = Some(error);
    while let Some(error) = next {
        if let Some(tls_error) = rustls_error_inside(error) {
            return Some(kind_name(tls_error));
        }
        next = error.source();
    }
    None
}

/// The `rustls::Error` an error is, or carries inside an `io::Error`, whose
/// `source()` skips the error it wraps.
fn rustls_error_inside<'a>(
    error: &'a (dyn std::error::Error + 'static),
) -> Option<&'a rustls::Error> {
    if let Some(tls_error) = error.downcast_ref::<rustls::Error>() {
        return Some(tls_error);
    }
    let wrapped = error.downcast_ref::<std::io::Error>()?.get_ref()?;
    rustls_error_inside(wrapped)
}

fn kind_name(error: &rustls::Error) -> &'static str {
    use rustls::CertificateError as Certificate;
    match error {
        rustls::Error::InvalidCertificate(certificate) => match certificate {
            Certificate::NotValidForName | Certificate::NotValidForNameContext { .. } => {
                "invalid certificate: not valid for name"
            }
            Certificate::UnknownIssuer => "invalid certificate: unknown issuer",
            Certificate::Expired | Certificate::ExpiredContext { .. } => {
                "invalid certificate: expired"
            }
            Certificate::NotValidYet | Certificate::NotValidYetContext { .. } => {
                "invalid certificate: not valid yet"
            }
            Certificate::Revoked => "invalid certificate: revoked",
            Certificate::BadSignature => "invalid certificate: bad signature",
            Certificate::BadEncoding => "invalid certificate: bad encoding",
            Certificate::InvalidPurpose | Certificate::InvalidPurposeContext { .. } => {
                "invalid certificate: invalid purpose"
            }
            _ => "invalid certificate",
        },
        rustls::Error::NoCertificatesPresented => "no certificate presented",
        rustls::Error::AlertReceived(_) => "the server sent an alert",
        rustls::Error::NoApplicationProtocol => "no protocol in common",
        rustls::Error::PeerIncompatible(_) => "the server is incompatible",
        rustls::Error::PeerMisbehaved(_) => "the server misbehaved",
        _ => "a failure of another kind",
    }
}
