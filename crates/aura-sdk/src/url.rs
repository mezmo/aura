//! The URL rules the SDK's URL types share.

use std::fmt;

use crate::error::UrlError;

/// An absolute `http` or `https` URL.
///
/// Behaviour rule B4, values refused before sending (`BEHAVIOUR.md`).
///
/// The scheme is read from the text before the URL is parsed, since a URL
/// of a scheme with no host, such as `file:///tmp`, does not parse.
pub(crate) fn parse_http_url(text: &str) -> Result<http::Uri, UrlError> {
    let (scheme, _) = text.split_once("://").ok_or(UrlError::NotAbsolute)?;
    if !(scheme.eq_ignore_ascii_case("http") || scheme.eq_ignore_ascii_case("https")) {
        return Err(UrlError::NotHttp);
    }
    text.parse().map_err(|_| UrlError::NotAbsolute)
}

/// A URL as it prints: its scheme, host, port and path, never its userinfo
/// or its query, either of which may hold a secret.
///
/// Behaviour rule B19, secrets never print (`BEHAVIOUR.md`).
pub(crate) struct RedactedUrl<'a>(pub(crate) &'a http::Uri);

impl fmt::Display for RedactedUrl<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if let Some(scheme) = self.0.scheme_str() {
            write!(f, "{scheme}://")?;
        }
        if let Some(host) = self.0.host() {
            f.write_str(host)?;
        }
        if let Some(port) = self.0.port_u16() {
            write!(f, ":{port}")?;
        }
        f.write_str(self.0.path())
    }
}
