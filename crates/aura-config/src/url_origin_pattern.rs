//! Patterns for the origins of URLs: a scheme, a host glob and a port.

use std::fmt::Debug;

use globset::{GlobBuilder, GlobMatcher};
use serde::{Deserialize, Serialize};

/// A pattern for the origin of a URL: `scheme://host[:port]`.
///
/// The scheme is `http` or `https`. The host is a glob over its DNS labels:
/// letters, digits, `-`, and the wildcards `*` and `?`, which never match a
/// `.`. Without a port, the pattern has the scheme's default port. Letters
/// are compared without regard to case.
#[derive(Clone)]
pub struct UrlOriginPattern {
    source: String,
    scheme: UrlScheme,
    host: GlobMatcher,
    port: u16,
}

/// The schemes a URL origin pattern takes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum UrlScheme {
    Http,
    Https,
}

impl UrlScheme {
    fn default_port(self) -> u16 {
        match self {
            Self::Http => 80,
            Self::Https => 443,
        }
    }

    fn as_str(self) -> &'static str {
        match self {
            Self::Http => "http",
            Self::Https => "https",
        }
    }
}

/// Why text is not a URL origin pattern.
#[derive(Debug, thiserror::Error)]
pub enum UrlOriginPatternError {
    #[error("URL origin pattern `{0}` has no `://` after its scheme")]
    NoScheme(String),
    #[error("URL origin pattern `{0}` has a scheme other than `http` or `https`")]
    Scheme(String),
    #[error(
        "URL origin pattern `{0}` has more than `scheme://host[:port]`; it takes no path, \
         user or IPv6 address"
    )]
    MoreThanHostAndPort(String),
    #[error("URL origin pattern `{0}` has a port that is not a number from 1 to 65535")]
    Port(String),
    #[error(
        "URL origin pattern `{0}` has a host label that is empty, uses `**`, or has a \
         character other than a letter, a digit, `-`, `*` or `?`"
    )]
    HostLabel(String),
    #[error("URL origin pattern `{source_text}` failed to compile: {error}")]
    Glob {
        source_text: String,
        error: globset::Error,
    },
}

impl UrlOriginPattern {
    /// Parses a pattern from its text.
    pub fn new(source: impl Into<String>) -> Result<Self, UrlOriginPatternError> {
        let source = source.into();
        let (scheme, rest) = source
            .split_once("://")
            .ok_or_else(|| UrlOriginPatternError::NoScheme(source.clone()))?;
        let scheme = match scheme.to_ascii_lowercase().as_str() {
            "http" => UrlScheme::Http,
            "https" => UrlScheme::Https,
            _ => return Err(UrlOriginPatternError::Scheme(source)),
        };
        if rest.contains(['/', '#', '@', '[', ']']) {
            return Err(UrlOriginPatternError::MoreThanHostAndPort(source));
        }
        let (host, port) = match rest.split_once(':') {
            Some((host, port_text)) => {
                // Compared with its text again, so `:080` and `:+80` are
                // refused.
                let port = port_text
                    .parse::<u16>()
                    .ok()
                    .filter(|port| *port != 0 && port.to_string() == port_text)
                    .ok_or_else(|| UrlOriginPatternError::Port(source.clone()))?;
                (host, port)
            }
            None => (rest, scheme.default_port()),
        };
        let host = host.to_ascii_lowercase();
        let label_is_valid = |label: &str| {
            !label.is_empty()
                && !label.contains("**")
                && label
                    .chars()
                    .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '*' | '?'))
        };
        if !host.split('.').all(label_is_valid) {
            return Err(UrlOriginPatternError::HostLabel(source));
        }
        // Labels become path components, so a wildcard that may not match
        // the path separator cannot match a `.`.
        let host = GlobBuilder::new(&host.replace('.', "/"))
            .literal_separator(true)
            .build()
            .map_err(|error| UrlOriginPatternError::Glob {
                source_text: source.clone(),
                error,
            })?
            .compile_matcher();
        Ok(Self {
            source,
            scheme,
            host,
            port,
        })
    }

    /// The pattern's text.
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.source
    }

    /// Whether a URL with the given scheme, host and port matches: the same
    /// scheme and port, and a host the glob matches, label by label. The
    /// port is the URL's own, or its scheme's default when it names none.
    #[must_use]
    pub fn matches(&self, scheme: &str, host: &str, port: u16) -> bool {
        scheme.eq_ignore_ascii_case(self.scheme.as_str())
            && port == self.port
            && !host.contains('/')
            && self
                .host
                .is_match(host.to_ascii_lowercase().replace('.', "/"))
    }
}

impl PartialEq for UrlOriginPattern {
    fn eq(&self, other: &Self) -> bool {
        self.source == other.source
    }
}

impl Debug for UrlOriginPattern {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_tuple("UrlOriginPattern")
            .field(&self.source)
            .finish()
    }
}

impl Serialize for UrlOriginPattern {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(&self.source)
    }
}

impl<'de> Deserialize<'de> for UrlOriginPattern {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let source = String::deserialize(deserializer)?;
        Self::new(source).map_err(serde::de::Error::custom)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pattern(text: &str) -> UrlOriginPattern {
        UrlOriginPattern::new(text).unwrap_or_else(|error| panic!("{text}: {error}"))
    }

    #[test]
    fn a_pattern_matches_the_scheme_the_host_label_by_label_and_the_port() {
        let internal = pattern("https://*.internal.example.com");
        assert!(internal.matches("https", "api.internal.example.com", 443));
        assert!(internal.matches("HTTPS", "API.Internal.Example.com", 443));
        assert!(!internal.matches("http", "api.internal.example.com", 443));
        assert!(!internal.matches("https", "api.internal.example.com", 8443));
        assert!(!internal.matches("https", "internal.example.com", 443));
        assert!(!internal.matches("https", "a.b.internal.example.com", 443));
        assert!(!internal.matches("https", "api.internal.example.com.evil.io", 443));

        let exact = pattern("http://127.0.0.1:8080");
        assert!(exact.matches("http", "127.0.0.1", 8080));
        assert!(!exact.matches("http", "127.0.0.1", 80));
        assert!(!exact.matches("http", "127.0.0.2", 8080));

        let partial = pattern("https://api-?.example.com:9000");
        assert!(partial.matches("https", "api-1.example.com", 9000));
        assert!(!partial.matches("https", "api-12.example.com", 9000));

        assert!(pattern("http://localhost").matches("http", "localhost", 80));
    }

    #[test]
    fn a_pattern_without_a_port_has_its_schemes_default() {
        assert!(pattern("http://api.example.com").matches("http", "api.example.com", 80));
        assert!(pattern("https://api.example.com").matches("https", "api.example.com", 443));
        assert!(!pattern("https://api.example.com").matches("https", "api.example.com", 80));
    }

    #[test]
    fn text_that_is_not_scheme_host_and_port_is_refused() {
        for (text, why) in [
            ("api.example.com", "no `://`"),
            ("ftp://api.example.com", "a scheme other"),
            ("https://api.example.com/path", "no path"),
            ("https://user@api.example.com", "no path"),
            ("https://[::1]:8080", "no path"),
            ("https://api.example.com?x=1", "host label"),
            ("https://api.example.com:0", "port"),
            ("https://api.example.com:70000", "port"),
            ("https://api.example.com:080", "port"),
            ("https://api.example.com:", "port"),
            ("https://", "host label"),
            ("https://api..example.com", "host label"),
            ("https://**.example.com", "host label"),
            ("https://api_1.example.com", "host label"),
            ("https://{a,b}.example.com", "host label"),
        ] {
            let error = UrlOriginPattern::new(text).expect_err(text);
            assert!(error.to_string().contains(why), "{text}: {error}");
        }
    }

    #[test]
    fn a_pattern_serializes_as_its_text_and_reads_back_only_when_valid() {
        let parsed: UrlOriginPattern =
            serde_json::from_str("\"https://*.example.com\"").expect("a pattern");
        assert_eq!(parsed.as_str(), "https://*.example.com");
        assert_eq!(
            serde_json::to_string(&parsed).unwrap(),
            "\"https://*.example.com\""
        );
        assert!(serde_json::from_str::<UrlOriginPattern>("\"*.example.com\"").is_err());
    }
}
