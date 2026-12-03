//! Routes a plugin instance serves, and the requests and responses they carry.

/// An HTTP method a plugin route answers.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum HttpMethod {
    /// The `POST` method.
    Post,
}

impl HttpMethod {
    /// The method's name as HTTP writes it, such as `POST`.
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Post => "POST",
        }
    }
}

impl std::fmt::Display for HttpMethod {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

/// One method on one path, mounted under the instance's prefix
/// `/plugins/{name}/{instance key}/`, with the instance's
/// [name](crate#names).
///
/// An instance returns its routes from [`PluginInstance::routes`] and answers
/// them in [`PluginInstance::handle_http`]. A route serves on the plugin
/// listener, `--plugin-listen-addr` (`AURA_PLUGIN_LISTEN_ADDR`), or on the
/// server's API listener when no plugin listener runs.
/// [`PluginInstance::routes`] lists the checks that fail startup, and
/// [`PluginInstance::handle_http`] says which requests the host answers
/// itself.
///
/// [`PluginInstance::routes`]: crate::PluginInstance::routes
/// [`PluginInstance::handle_http`]: crate::PluginInstance::handle_http
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RouteSpec {
    /// The method the route answers.
    pub method: HttpMethod,
    /// The route's path below the prefix, such as `messages`.
    ///
    /// It is one or more segments of `[A-Za-z0-9._~-]` joined by `/`, with no
    /// leading or trailing `/` and no empty, `.` or `..` segment.
    pub path: String,
}

impl RouteSpec {
    /// Whether `path` meets the rule on [`path`](Self::path).
    #[must_use]
    pub fn is_valid_path(path: &str) -> bool {
        path.split('/').all(|segment| {
            !segment.is_empty()
                && segment != "."
                && segment != ".."
                && segment
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'~' | b'-'))
        })
    }

    /// The route that answers `method` on `path`.
    pub fn new(method: HttpMethod, path: impl Into<String>) -> Self {
        Self {
            method,
            path: path.into(),
        }
    }
}

/// A request to one of an instance's routes, as
/// [`PluginInstance::handle_http`] receives it.
///
/// [`PluginInstance::handle_http`]: crate::PluginInstance::handle_http
#[derive(Clone, PartialEq, Eq)]
pub struct HttpRequest {
    /// The request's method.
    pub method: HttpMethod,
    /// The path below the instance's prefix as received, not decoded.
    pub path: String,
    /// The query as received, not decoded, without its leading `?`.
    pub query: Option<String>,
    /// The request's headers as name and value pairs, with lowercase names
    /// and raw values. A name sent with several values appears once for
    /// each.
    pub headers: Vec<(String, Vec<u8>)>,
    /// The whole request body.
    pub body: Vec<u8>,
}

impl std::fmt::Debug for HttpRequest {
    /// Prints the headers' names alone and the query's and body's lengths,
    /// since header values, queries and bodies may carry credentials.
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let header_names: Vec<&str> = self.headers.iter().map(|(name, _)| name.as_str()).collect();
        f.debug_struct("HttpRequest")
            .field("method", &self.method)
            .field("path", &self.path)
            .field(
                "query",
                &format_args!("{} bytes", self.query.as_deref().map_or(0, str::len)),
            )
            .field("headers", &header_names)
            .field("body", &format_args!("{} bytes", self.body.len()))
            .finish()
    }
}

/// A plugin's answer to an [`HttpRequest`].
///
/// Build one with [`status`](Self::status) or [`not_found`](Self::not_found),
/// or set its fields directly.
pub struct HttpResponse {
    /// The status code.
    pub status: u16,
    /// The headers as name and value pairs, sent in this order.
    pub headers: Vec<(String, Vec<u8>)>,
    /// The whole body. The plugin writes its own framing.
    pub body: Vec<u8>,
}

impl std::fmt::Debug for HttpResponse {
    /// Prints the body's length and never its bytes.
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("HttpResponse")
            .field("status", &self.status)
            .field("headers", &self.headers)
            .field("body", &format_args!("{} bytes", self.body.len()))
            .finish()
    }
}

impl HttpResponse {
    /// A response with `status`, no headers and an empty body.
    #[must_use]
    pub fn status(status: u16) -> Self {
        Self {
            status,
            headers: Vec::new(),
            body: Vec::new(),
        }
    }

    /// A 404 with no headers and an empty body.
    #[must_use]
    pub fn not_found() -> Self {
        Self::status(404)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn each_method_prints_its_http_name() {
        assert_eq!(HttpMethod::Post.as_str(), "POST");
        assert_eq!(HttpMethod::Post.to_string(), "POST");
    }

    #[test]
    fn a_request_prints_its_header_names_and_lengths_but_not_their_contents() {
        let request = HttpRequest {
            method: HttpMethod::Post,
            path: "messages".to_owned(),
            query: Some("code=c0de".to_owned()),
            headers: vec![
                ("authorization".to_owned(), b"Bearer t0ken".to_vec()),
                ("x-tenant".to_owned(), b"acme".to_vec()),
            ],
            body: br#"{"password":"s3cret"}"#.to_vec(),
        };
        let printed = format!("{request:?}");
        assert!(
            printed.contains(r#"headers: ["authorization", "x-tenant"]"#),
            "{printed}"
        );
        assert!(printed.contains("query: 9 bytes"), "{printed}");
        assert!(printed.contains("body: 21 bytes"), "{printed}");
        for hidden in ["t0ken", "acme", "c0de", "s3cret"] {
            assert!(!printed.contains(hidden), "{printed}");
        }
    }

    #[test]
    fn not_found_is_a_bare_404() {
        let response = HttpResponse::not_found();
        assert_eq!(response.status, 404);
        assert!(response.headers.is_empty());
        assert!(response.body.is_empty());
    }

    #[test]
    fn a_response_prints_its_body_length_and_never_its_bytes() {
        let response = HttpResponse {
            body: b"s3cret".to_vec(),
            ..HttpResponse::status(200)
        };
        let printed = format!("{response:?}");
        assert!(printed.contains("body: 6 bytes"), "{printed}");
        assert!(!printed.contains("s3cret"), "{printed}");
    }

    #[test]
    fn route_paths_are_unreserved_segments() {
        for path in [
            "messages",
            "v1",
            "v2.1",
            ".well-known/probe.json",
            "a/b~c_d-e",
        ] {
            assert!(RouteSpec::is_valid_path(path), "{path}");
        }
        for path in [
            "", "/v1", "v1/", "a//b", "a/../b", ".", "v1:send", "a b", "{x}",
        ] {
            assert!(!RouteSpec::is_valid_path(path), "{path}");
        }
    }
}
