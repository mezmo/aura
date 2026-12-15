//! The base URL of the server the CLI talks to in HTTP mode.

use reqwest::Url;

/// The server's base URL: an `http` or `https` URL that routes are added to.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ApiUrl(Url);

/// A server URL that is not an `http` or `https` URL.
#[derive(Debug, thiserror::Error)]
#[error("the server URL {given:?} is not an http:// or https:// URL")]
pub struct NotAnApiUrl {
    given: String,
}

impl ApiUrl {
    /// Parses the server URL `--api-url`, `AURA_API_URL` or `cli.toml` gave.
    ///
    /// Refuses text with no scheme, such as `localhost:8080`, which parses
    /// with `localhost` as its scheme, and any scheme but `http` or `https`.
    pub fn parse(text: &str) -> Result<Self, NotAnApiUrl> {
        Url::parse(text.trim())
            .ok()
            .filter(|url| {
                matches!(url.scheme(), "http" | "https")
                    && url.has_host()
                    && !url.cannot_be_a_base()
            })
            .map(Self)
            .ok_or_else(|| NotAnApiUrl {
                given: text.to_owned(),
            })
    }

    /// The URL as given, for messages.
    pub fn as_str(&self) -> &str {
        self.0.as_str()
    }

    /// The URL of the route at the given path segments under the base URL.
    /// Each segment is escaped, so one holding `/` or `%` stays one segment.
    pub fn route(&self, segments: &[&str]) -> Url {
        let mut url = self.0.clone();
        // `parse` keeps only URLs that can be a base, and those have path
        // segments.
        if let Ok(mut path) = url.path_segments_mut() {
            path.pop_if_empty().extend(segments);
        }
        url
    }

    /// `POST /v1/chat/completions`.
    pub fn chat_completions_url(&self) -> Url {
        self.route(&["v1", "chat", "completions"])
    }

    /// `GET /v1/models`.
    pub fn models_url(&self) -> Url {
        self.route(&["v1", "models"])
    }

    /// `POST /v1/approvals/{decision_id}`, the attended decision return path
    /// for the conversational HITL route.
    pub fn approvals_url(&self, decision_id: &str) -> Url {
        self.route(&["v1", "approvals", decision_id])
    }

    /// `GET /health`.
    pub fn health_url(&self) -> Url {
        self.route(&["health"])
    }

    /// `GET /aura/info`.
    pub fn info_url(&self) -> Url {
        self.route(&["aura", "info"])
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_url_with_no_scheme_is_refused() {
        for text in [
            "localhost:8080",
            "127.0.0.1:9000",
            "aura.example.com",
            "ftp://aura.example.com",
            "",
        ] {
            assert!(ApiUrl::parse(text).is_err(), "{text}");
        }
    }

    #[test]
    fn routes_go_under_the_base_path_with_or_without_a_trailing_slash() {
        for text in ["https://api.example.com", "https://api.example.com/"] {
            let api_url = ApiUrl::parse(text).expect("an https URL");
            assert_eq!(
                api_url.chat_completions_url().as_str(),
                "https://api.example.com/v1/chat/completions"
            );
            assert_eq!(
                api_url.models_url().as_str(),
                "https://api.example.com/v1/models"
            );
        }
        let behind_a_prefix = ApiUrl::parse("http://localhost:8080/aura/").expect("an http URL");
        assert_eq!(
            behind_a_prefix.health_url().as_str(),
            "http://localhost:8080/aura/health"
        );
    }

    #[test]
    fn a_segment_with_a_slash_stays_one_segment() {
        let api_url = ApiUrl::parse("http://localhost:8080/").expect("an http URL");
        assert_eq!(
            api_url
                .route(&["aura", "sessions", "cs_1:my%3Aagent:0", "events"])
                .as_str(),
            "http://localhost:8080/aura/sessions/cs_1:my%253Aagent:0/events"
        );
        assert_eq!(
            api_url.approvals_url("a/b").as_str(),
            "http://localhost:8080/v1/approvals/a%2Fb"
        );
    }
}
