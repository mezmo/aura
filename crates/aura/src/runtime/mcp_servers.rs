//! MCP servers a start connects for its run alone: how a start names them,
//! how the agent's allowlist admits them, and how they join the config the
//! run's agent is prepared from.

use std::borrow::Cow;
use std::collections::{BTreeMap, HashMap};

use aura_config::{Config, GlobPattern, McpConfig, McpServerConfig};
use aura_events::ToolName;
use aura_events::mcp_servers::{McpServerName, McpServerOfRun};
use serde::de::{MapAccess, Visitor};
use serde::{Deserialize, Deserializer};
use url::Url;

use crate::mcp::McpServersForRun;

/// An MCP server a start connects for its run alone.
#[derive(Clone, PartialEq, Eq, Deserialize)]
#[serde(try_from = "RequestedMcpServerFields")]
pub struct RequestedMcpServer {
    name: McpServerName,
    url: Url,
    headers: McpServerHeaders,
    tools: Vec<ToolName>,
}

/// An MCP server as a start names it, before its URL, headers and tools are
/// read.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RequestedMcpServerFields {
    name: McpServerName,
    url: String,
    #[serde(default)]
    headers: HeaderPairs,
    #[serde(default)]
    tools: Vec<String>,
}

/// The headers a start gives one of its MCP servers, each name and value in
/// the order the body gives them, a repeated name included.
#[derive(Default)]
struct HeaderPairs(Vec<(String, String)>);

/// The headers a start gives one of its MCP servers, by lowercase name.
#[derive(Clone, Default, PartialEq, Eq)]
pub struct McpServerHeaders(BTreeMap<String, String>);

/// The headers of each MCP server a start names, by the server's name.
pub(crate) type HeadersByMcpServer = BTreeMap<McpServerName, McpServerHeaders>;

/// Why a start's MCP servers cannot be read.
#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
pub enum InvalidMcpServerRequest {
    #[error("a start names at most {max} MCP servers, and this one names {count}", max = RequestedMcpServers::MAX)]
    TooMany { count: usize },
    #[error("the start names MCP server `{0}` more than once")]
    NameTwice(McpServerName),
    #[error("MCP server `{name}`'s `url` is not a URL: {reason}")]
    Url { name: McpServerName, reason: String },
    #[error("MCP server `{name}`'s `url` is not an `http` or `https` URL with a host")]
    NotHttp { name: McpServerName },
    #[error(
        "MCP server `{name}`'s `url` carries a user or password; send credentials in `headers`"
    )]
    CredentialsInUrl { name: McpServerName },
    #[error("MCP server `{name}` has a header name `{header}` that HTTP does not take")]
    HeaderName { name: McpServerName, header: String },
    #[error("MCP server `{name}`'s header `{header}` has a value that HTTP does not take")]
    HeaderValue { name: McpServerName, header: String },
    #[error("MCP server `{name}` has the header `{header}` more than once")]
    HeaderTwice { name: McpServerName, header: String },
    #[error("MCP server `{name}` names a blank tool")]
    BlankTool { name: McpServerName },
}

/// Why the agent a start runs does not connect one of the MCP servers the
/// start names.
#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
pub enum McpServerNotAllowed {
    #[error(
        "agent `{agent}` connects no MCP servers a start names: its config sets no \
         `[agent].mcp_server_allowlist`"
    )]
    NoAllowlist { agent: String },
    #[error(
        "MCP server `{name}`'s origin `{origin}` matches no pattern in agent `{agent}`'s \
         `mcp_server_allowlist`"
    )]
    UrlNotAllowed {
        agent: String,
        name: McpServerName,
        origin: String,
    },
    #[error("agent `{agent}` has its own MCP server named `{name}`")]
    NameTaken { agent: String, name: McpServerName },
}

impl RequestedMcpServer {
    /// The given server, once its URL is an `http` or `https` URL with a
    /// host and no user or password, its headers are HTTP headers named
    /// once each whatever their case, and none of its tools is blank.
    pub fn new(
        name: McpServerName,
        url: &str,
        headers: impl IntoIterator<Item = (String, String)>,
        tools: impl IntoIterator<Item = String>,
    ) -> Result<Self, InvalidMcpServerRequest> {
        let url = Url::parse(url).map_err(|error| InvalidMcpServerRequest::Url {
            name: name.clone(),
            reason: error.to_string(),
        })?;
        if !matches!(url.scheme(), "http" | "https")
            || url.host_str().is_none()
            || url.port_or_known_default().is_none()
        {
            return Err(InvalidMcpServerRequest::NotHttp { name });
        }
        if !url.username().is_empty() || url.password().is_some() {
            return Err(InvalidMcpServerRequest::CredentialsInUrl { name });
        }
        let mut by_lowercase_name = BTreeMap::new();
        for (header, value) in headers {
            if http::HeaderName::from_bytes(header.as_bytes()).is_err() {
                return Err(InvalidMcpServerRequest::HeaderName { name, header });
            }
            if http::HeaderValue::from_str(&value).is_err() {
                return Err(InvalidMcpServerRequest::HeaderValue { name, header });
            }
            if by_lowercase_name
                .insert(header.to_ascii_lowercase(), value)
                .is_some()
            {
                return Err(InvalidMcpServerRequest::HeaderTwice { name, header });
            }
        }
        let tools = tools
            .into_iter()
            .map(|tool| {
                if tool.trim().is_empty() {
                    Err(InvalidMcpServerRequest::BlankTool { name: name.clone() })
                } else {
                    Ok(ToolName::new(tool))
                }
            })
            .collect::<Result<Vec<_>, _>>()?;
        Ok(Self {
            name,
            url,
            headers: McpServerHeaders(by_lowercase_name),
            tools,
        })
    }

    pub fn name(&self) -> &McpServerName {
        &self.name
    }

    pub fn url(&self) -> &Url {
        &self.url
    }

    /// The server as the run's `Accepted` records it, without its headers.
    pub fn of_run(&self) -> McpServerOfRun {
        McpServerOfRun {
            name: self.name.clone(),
            url: self.url.to_string(),
            tools: self.tools.clone(),
        }
    }
}

impl TryFrom<RequestedMcpServerFields> for RequestedMcpServer {
    type Error = InvalidMcpServerRequest;

    fn try_from(fields: RequestedMcpServerFields) -> Result<Self, Self::Error> {
        Self::new(fields.name, &fields.url, fields.headers.0, fields.tools)
    }
}

impl<'de> Deserialize<'de> for HeaderPairs {
    /// Reads a JSON object's entries as they come, so a name the object
    /// repeats exactly reaches [`RequestedMcpServer::new`] twice and is
    /// refused there, as a name repeated in another case is, rather than
    /// one value silently replacing the other.
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct HeaderPairsVisitor;

        impl<'de> Visitor<'de> for HeaderPairsVisitor {
            type Value = HeaderPairs;

            fn expecting(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                formatter.write_str("an object of header names to values")
            }

            fn visit_map<A: MapAccess<'de>>(self, mut entries: A) -> Result<HeaderPairs, A::Error> {
                let mut pairs = Vec::new();
                while let Some(pair) = entries.next_entry()? {
                    pairs.push(pair);
                }
                Ok(HeaderPairs(pairs))
            }
        }

        deserializer.deserialize_map(HeaderPairsVisitor)
    }
}

impl std::fmt::Debug for RequestedMcpServer {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RequestedMcpServer")
            .field("name", &self.name)
            .field("url", &self.url.as_str())
            .field("headers", &self.headers)
            .field("tools", &self.tools)
            .finish()
    }
}

impl std::fmt::Debug for McpServerHeaders {
    /// Prints the headers' names, never their values, which may be
    /// credentials.
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_set().entries(self.0.keys()).finish()
    }
}

/// The MCP servers a start connects for its run alone: at most
/// [`RequestedMcpServers::MAX`], each with a name of its own.
#[derive(Clone, Debug, Default, PartialEq, Eq, Deserialize)]
#[serde(try_from = "Vec<RequestedMcpServer>")]
pub struct RequestedMcpServers(Vec<RequestedMcpServer>);

impl RequestedMcpServers {
    pub const MAX: usize = 8;

    /// The given servers, once there are at most [`Self::MAX`] of them and
    /// no two share a name.
    pub fn new(servers: Vec<RequestedMcpServer>) -> Result<Self, InvalidMcpServerRequest> {
        if servers.len() > Self::MAX {
            return Err(InvalidMcpServerRequest::TooMany {
                count: servers.len(),
            });
        }
        let mut names = std::collections::BTreeSet::new();
        for server in &servers {
            if !names.insert(server.name.clone()) {
                return Err(InvalidMcpServerRequest::NameTwice(server.name.clone()));
            }
        }
        Ok(Self(servers))
    }

    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    pub fn len(&self) -> usize {
        self.0.len()
    }

    pub fn iter(&self) -> impl Iterator<Item = &RequestedMcpServer> {
        self.0.iter()
    }

    /// The servers as the run's `Accepted` records them, without their
    /// headers.
    pub fn of_run(&self) -> Vec<McpServerOfRun> {
        self.0.iter().map(RequestedMcpServer::of_run).collect()
    }

    /// Each server's headers, by the server's name.
    pub(crate) fn headers(&self) -> HeadersByMcpServer {
        self.0
            .iter()
            .map(|server| (server.name.clone(), server.headers.clone()))
            .collect()
    }

    /// The servers a run's `Accepted` records, each with the headers kept
    /// for it in memory, or none when none were kept.
    pub(crate) fn from_accepted(
        servers: Vec<McpServerOfRun>,
        mut headers: HeadersByMcpServer,
    ) -> Result<Self, InvalidMcpServerRequest> {
        let servers = servers
            .into_iter()
            .map(|server| {
                let McpServerHeaders(server_headers) =
                    headers.remove(&server.name).unwrap_or_default();
                RequestedMcpServer::new(
                    server.name,
                    &server.url,
                    server_headers,
                    server.tools.into_iter().map(ToolName::into_string),
                )
            })
            .collect::<Result<Vec<_>, _>>()?;
        Self::new(servers)
    }

    /// Each server's name with the tools the run may call from it.
    pub(crate) fn for_run(&self) -> McpServersForRun {
        McpServersForRun::new(
            self.0
                .iter()
                .map(|server| (server.name.to_string(), server.tools.clone())),
        )
    }

    /// Checks that the agent of the given config connects these servers:
    /// its `[agent].mcp_server_allowlist` has a pattern matching each one's
    /// scheme, host and port, and none has the name of one of the agent's
    /// own MCP servers. No servers need no allowlist.
    pub(crate) fn check_allowed_for(&self, config: &Config) -> Result<(), McpServerNotAllowed> {
        if self.0.is_empty() {
            return Ok(());
        }
        let agent = config.agent_id();
        let allowlist = &config.agent.mcp_server_allowlist;
        if allowlist.is_empty() {
            return Err(McpServerNotAllowed::NoAllowlist {
                agent: agent.to_owned(),
            });
        }
        let own_servers = config.mcp.as_ref().map(|mcp| &mcp.servers);
        for server in &self.0 {
            if own_servers.is_some_and(|own| own.contains_key(server.name.as_str())) {
                return Err(McpServerNotAllowed::NameTaken {
                    agent: agent.to_owned(),
                    name: server.name.clone(),
                });
            }
            let url = &server.url;
            let allowed = match (url.host_str(), url.port_or_known_default()) {
                (Some(host), Some(port)) => allowlist
                    .iter()
                    .any(|pattern| pattern.matches(url.scheme(), host, port)),
                _ => false,
            };
            // The refusal names the origin the allowlist matched against and
            // not the whole URL, so a query string never reaches a log.
            if !allowed {
                return Err(McpServerNotAllowed::UrlNotAllowed {
                    agent: agent.to_owned(),
                    name: server.name.clone(),
                    origin: url.origin().ascii_serialization(),
                });
            }
        }
        Ok(())
    }
}

impl TryFrom<Vec<RequestedMcpServer>> for RequestedMcpServers {
    type Error = InvalidMcpServerRequest;

    fn try_from(servers: Vec<RequestedMcpServer>) -> Result<Self, Self::Error> {
        Self::new(servers)
    }
}

/// The config a run's agent is prepared from: the given config with each
/// of the given servers added as an `http_streamable` MCP server under its
/// name, with its headers. Every `mcp_filter` that is set, the agent's and
/// each worker's, also gets `<name>:*` for each server, so the run's agents
/// all see its servers' tools; which of a server's tools the run may call is
/// [`RequestedMcpServers::for_run`]'s. With no servers, the config as it is.
pub(super) fn config_with_mcp_servers<'a>(
    config: &'a Config,
    servers: &RequestedMcpServers,
) -> Cow<'a, Config> {
    if servers.is_empty() {
        return Cow::Borrowed(config);
    }
    let mut config = config.clone();
    let mcp = config.mcp.get_or_insert_with(McpConfig::default);
    for server in servers.iter() {
        mcp.servers.insert(
            server.name.to_string(),
            McpServerConfig::HttpStreamable {
                url: server.url.to_string(),
                headers: server.headers.0.clone().into_iter().collect(),
                description: None,
                headers_from_request: HashMap::new(),
                scratchpad: aura_config::ScratchpadRules::default(),
                user_agent: None,
            },
        );
    }
    let patterns: Vec<GlobPattern> = servers
        .iter()
        .map(|server| {
            GlobPattern::new(format!("{}:*", server.name))
                .expect("a server's name is a glob pattern's namespace")
        })
        .collect();
    if let Some(filter) = config.agent.mcp_filter.as_mut() {
        filter.extend(patterns.iter().cloned());
    }
    if let Some(orchestration) = config.orchestration.as_mut() {
        for worker in orchestration.workers.values_mut() {
            if let Some(filter) = worker.mcp_filter.as_mut() {
                filter.extend(patterns.iter().cloned());
            }
        }
    }
    Cow::Owned(config)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn name(text: &str) -> McpServerName {
        text.parse().unwrap()
    }

    fn server(text: &str, url: &str) -> RequestedMcpServer {
        RequestedMcpServer::new(name(text), url, [], []).unwrap()
    }

    fn config_with_allowlist(extra: &str) -> Config {
        aura_config::load_config_from_str(&format!(
            r#"
[agent]
name = "solo"
system_prompt = "You answer."
{extra}

[agent.llm]
provider = "openai"
api_key = "test-key"
model = "gpt-4o-mini"

[mcp.servers.own]
transport = "http_streamable"
url = "https://own.example.com/mcp"
"#
        ))
        .unwrap()
    }

    #[test]
    fn a_start_names_mcp_servers_as_json() {
        let servers: RequestedMcpServers = serde_json::from_value(serde_json::json!([
            {
                "name": "tickets",
                "url": "https://MCP.example.com/mcp",
                "headers": { "Authorization": "Bearer secret" },
                "tools": ["open_ticket"]
            },
            { "name": "docs", "url": "http://127.0.0.1:9000" }
        ]))
        .unwrap();
        assert_eq!(
            servers.of_run(),
            [
                McpServerOfRun {
                    name: name("tickets"),
                    url: "https://mcp.example.com/mcp".to_owned(),
                    tools: vec!["open_ticket".into()],
                },
                McpServerOfRun {
                    name: name("docs"),
                    url: "http://127.0.0.1:9000/".to_owned(),
                    tools: Vec::new(),
                },
            ]
        );
        let debug = format!("{servers:?}");
        assert!(debug.contains("authorization"), "{debug}");
        assert!(!debug.contains("secret"), "{debug}");
    }

    #[test]
    fn a_start_with_a_bad_mcp_server_is_refused_as_it_is_read() {
        for (body, why) in [
            (
                serde_json::json!([{ "name": "a:b", "url": "https://mcp.example.com" }]),
                "takes only letters",
            ),
            (
                serde_json::json!([{ "name": "a", "url": "not a url" }]),
                "is not a URL",
            ),
            (
                serde_json::json!([{ "name": "a", "url": "ftp://mcp.example.com" }]),
                "is not an `http` or `https` URL",
            ),
            (
                serde_json::json!([{ "name": "a", "url": "https://u:p@mcp.example.com" }]),
                "carries a user or password",
            ),
            (
                serde_json::json!([{
                    "name": "a",
                    "url": "https://mcp.example.com",
                    "headers": { "x-a": "1", "X-A": "2" }
                }]),
                "more than once",
            ),
            (
                serde_json::json!([{
                    "name": "a",
                    "url": "https://mcp.example.com",
                    "headers": { "bad header": "1" }
                }]),
                "that HTTP does not take",
            ),
            (
                serde_json::json!([{
                    "name": "a",
                    "url": "https://mcp.example.com",
                    "headers": { "x-a": "secret\nvalue" }
                }]),
                "has a value that HTTP does not take",
            ),
            (
                serde_json::json!([{ "name": "a", "url": "https://mcp.example.com", "tools": [" "] }]),
                "names a blank tool",
            ),
            (
                serde_json::json!([{ "name": "a", "url": "https://mcp.example.com", "transport": "sse" }]),
                "unknown field",
            ),
            (
                serde_json::json!([
                    { "name": "a", "url": "https://one.example.com" },
                    { "name": "a", "url": "https://two.example.com" }
                ]),
                "more than once",
            ),
        ] {
            let error = serde_json::from_value::<RequestedMcpServers>(body.clone())
                .expect_err(&body.to_string());
            assert!(error.to_string().contains(why), "{body}: {error}");
            assert!(!error.to_string().contains("secret"), "{body}: {error}");
        }
        let too_many: Vec<_> = (0..=RequestedMcpServers::MAX)
            .map(|n| serde_json::json!({ "name": format!("s{n}"), "url": "https://mcp.example.com" }))
            .collect();
        let error = serde_json::from_value::<RequestedMcpServers>(serde_json::json!(too_many))
            .expect_err("nine servers");
        assert!(error.to_string().contains("at most 8"), "{error}");
    }

    #[test]
    fn an_agent_connects_a_starts_servers_only_when_its_allowlist_matches_each() {
        let servers = |url: &str| RequestedMcpServers::new(vec![server("tickets", url)]).unwrap();

        let without_allowlist = config_with_allowlist("");
        assert_eq!(
            servers("https://mcp.example.com").check_allowed_for(&without_allowlist),
            Err(McpServerNotAllowed::NoAllowlist {
                agent: "solo".to_owned()
            })
        );
        assert_eq!(
            RequestedMcpServers::default().check_allowed_for(&without_allowlist),
            Ok(())
        );

        let allowing = config_with_allowlist(r#"mcp_server_allowlist = ["https://*.example.com"]"#);
        assert_eq!(
            servers("https://mcp.example.com/mcp").check_allowed_for(&allowing),
            Ok(())
        );
        for url in [
            "http://mcp.example.com/mcp",
            "https://mcp.example.com:8443/mcp",
            "https://example.com/mcp",
            "https://mcp.example.com.evil.io/mcp",
        ] {
            assert!(
                matches!(
                    servers(url).check_allowed_for(&allowing),
                    Err(McpServerNotAllowed::UrlNotAllowed { .. })
                ),
                "{url}"
            );
        }
        let taken =
            RequestedMcpServers::new(vec![server("own", "https://mcp.example.com")]).unwrap();
        assert_eq!(
            taken.check_allowed_for(&allowing),
            Err(McpServerNotAllowed::NameTaken {
                agent: "solo".to_owned(),
                name: name("own"),
            })
        );
    }

    #[test]
    fn a_starts_servers_join_the_config_and_every_filter_that_is_set() {
        let config = config_with_allowlist(r#"mcp_filter = ["own:*"]"#);
        let servers = RequestedMcpServers::new(vec![
            RequestedMcpServer::new(
                name("tickets"),
                "https://mcp.example.com/mcp",
                [("Authorization".to_owned(), "Bearer t".to_owned())],
                ["open_ticket".to_owned()],
            )
            .unwrap(),
        ])
        .unwrap();
        let joined = config_with_mcp_servers(&config, &servers);
        let mcp = joined.mcp.as_ref().unwrap();
        assert!(mcp.servers.contains_key("own"));
        let McpServerConfig::HttpStreamable { url, headers, .. } = &mcp.servers["tickets"] else {
            panic!("a start's server is http_streamable");
        };
        assert_eq!(url, "https://mcp.example.com/mcp");
        assert_eq!(
            headers.get("authorization").map(String::as_str),
            Some("Bearer t")
        );
        let filter: Vec<_> = joined
            .agent
            .mcp_filter
            .as_ref()
            .unwrap()
            .iter()
            .map(GlobPattern::as_str)
            .collect();
        assert_eq!(filter, ["own:*", "tickets:*"]);

        let unfiltered = config_with_allowlist("");
        let joined = config_with_mcp_servers(&unfiltered, &servers);
        assert!(joined.agent.mcp_filter.is_none());
        assert!(matches!(
            config_with_mcp_servers(&config, &RequestedMcpServers::default()),
            Cow::Borrowed(_)
        ));
    }

    #[test]
    fn servers_read_back_from_an_accepted_with_their_headers_equal_the_starts() {
        let servers = RequestedMcpServers::new(vec![
            RequestedMcpServer::new(
                name("tickets"),
                "https://mcp.example.com/mcp",
                [("x-key".to_owned(), "k".to_owned())],
                ["open_ticket".to_owned()],
            )
            .unwrap(),
            server("docs", "https://docs.example.com"),
        ])
        .unwrap();
        let read_back =
            RequestedMcpServers::from_accepted(servers.of_run(), servers.headers()).unwrap();
        assert_eq!(read_back, servers);
    }
}
