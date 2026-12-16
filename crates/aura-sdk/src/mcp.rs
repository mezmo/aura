//! MCP servers a start names for its run alone.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::str::FromStr;

use crate::client::secret_header_value;
use crate::error::{
    HeaderValueError, IdError, IdKind, McpServerNameError, McpServerUrlError, McpServersError,
};
use crate::ids::{ToolName, refuse_blank, text_value};
use crate::url::{RedactedUrl, parse_http_url};

text_value! {
    /// The namespace of an MCP server's tools on one run: 1 to 64 ASCII
    /// letters, digits, `_` and `-`.
    McpServerName: McpServerNameError
}

/// The longest name AURA takes for an MCP server, in characters.
const LONGEST_MCP_SERVER_NAME: usize = 64;

/// The most MCP servers AURA takes on one start.
const MOST_MCP_SERVERS: usize = 8;

impl TryFrom<String> for McpServerName {
    type Error = McpServerNameError;

    /// Behaviour rules B4 and B31, values refused before sending and MCP
    /// servers for one run (`BEHAVIOUR.md`).
    ///
    /// A name holds only ASCII by the time its length is checked, so its
    /// bytes count its characters.
    fn try_from(text: String) -> Result<Self, McpServerNameError> {
        if text.is_empty() {
            return Err(McpServerNameError::Empty);
        }
        let refused = text.chars().find(|character| {
            !(character.is_ascii_alphanumeric() || matches!(character, '_' | '-'))
        });
        if let Some(character) = refused {
            return Err(McpServerNameError::Character(character));
        }
        if text.len() > LONGEST_MCP_SERVER_NAME {
            return Err(McpServerNameError::TooLong { chars: text.len() });
        }
        Ok(Self(text))
    }
}

text_value! {
    /// One name in an MCP server's tool list, without the server's name.
    McpToolName: IdError
}

impl TryFrom<String> for McpToolName {
    type Error = IdError;

    /// Behaviour rule B4, values refused before sending (`BEHAVIOUR.md`).
    fn try_from(text: String) -> Result<Self, IdError> {
        refuse_blank(text, IdError::blank(IdKind::McpToolName)).map(Self)
    }
}

impl From<ToolName> for McpToolName {
    /// Behaviour rule B4, values refused before sending (`BEHAVIOUR.md`): a
    /// tool name is not blank, as an MCP tool name is not.
    fn from(name: ToolName) -> Self {
        Self(name.into())
    }
}

/// An MCP server's `http` or `https` URL, with no user or password.
#[derive(Clone, PartialEq, Eq, Hash)]
pub struct McpServerUrl(http::Uri);

impl McpServerUrl {
    pub(crate) fn uri(&self) -> &http::Uri {
        &self.0
    }
}

impl FromStr for McpServerUrl {
    type Err = McpServerUrlError;

    /// Behaviour rules B4 and B31, values refused before sending and MCP
    /// servers for one run (`BEHAVIOUR.md`): AURA refuses a user or a
    /// password in the URL, since credentials go in the server's headers.
    fn from_str(text: &str) -> Result<Self, McpServerUrlError> {
        let url = parse_http_url(text)?;
        if url
            .authority()
            .is_some_and(|authority| authority.as_str().contains('@'))
        {
            return Err(McpServerUrlError::Credentials);
        }
        Ok(Self(url))
    }
}

impl TryFrom<&str> for McpServerUrl {
    type Error = McpServerUrlError;

    fn try_from(text: &str) -> Result<Self, McpServerUrlError> {
        text.parse()
    }
}

impl fmt::Display for McpServerUrl {
    /// Behaviour rule B19, secrets never print (`BEHAVIOUR.md`).
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        RedactedUrl(&self.0).fmt(f)
    }
}

impl fmt::Debug for McpServerUrl {
    /// Behaviour rule B19, secrets never print (`BEHAVIOUR.md`).
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "McpServerUrl({})", RedactedUrl(&self.0))
    }
}

/// Secret headers sent to an MCP server on every call: names and UTF-8
/// values.
#[derive(Clone, Default, PartialEq, Eq)]
pub struct SecretHeaders(http::HeaderMap);

impl SecretHeaders {
    pub fn new() -> Self {
        Self::default()
    }

    /// Adds a header, or refuses its value and leaves the headers as they
    /// were.
    ///
    /// Behaviour rule B4, values refused before sending (`BEHAVIOUR.md`).
    ///
    /// A name given again replaces its value, since the start carries one
    /// value for each name.
    pub fn insert(&mut self, name: http::HeaderName, value: &str) -> Result<(), HeaderValueError> {
        self.0.insert(name, secret_header_value(value)?);
        Ok(())
    }

    pub fn iter(&self) -> impl Iterator<Item = (&http::HeaderName, &http::HeaderValue)> {
        self.0.iter()
    }
}

impl fmt::Debug for SecretHeaders {
    /// Behaviour rule B19, secrets never print (`BEHAVIOUR.md`).
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_set().entries(self.0.keys()).finish()
    }
}

/// The tool names a run may call on one MCP server: at least one.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ToolNames(BTreeSet<McpToolName>);

impl ToolNames {
    pub fn new(first: McpToolName) -> Self {
        Self(BTreeSet::from([first]))
    }

    /// These names and one more.
    pub fn with(mut self, name: McpToolName) -> Self {
        self.0.insert(name);
        self
    }

    pub fn iter(&self) -> impl Iterator<Item = &McpToolName> {
        self.0.iter()
    }
}

/// An MCP server one run may use, beside the agent's own.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct McpServer {
    name: McpServerName,
    url: McpServerUrl,
    headers: SecretHeaders,
    tools: Option<ToolNames>,
}

impl McpServer {
    /// A server whose every listed tool the run may call, with no headers.
    pub fn new(name: McpServerName, url: McpServerUrl) -> Self {
        Self {
            name,
            url,
            headers: SecretHeaders::new(),
            tools: None,
        }
    }

    /// This server with one more secret header.
    pub fn header(mut self, name: http::HeaderName, value: &str) -> Result<Self, HeaderValueError> {
        self.headers.insert(name, value)?;
        Ok(self)
    }

    /// This server with the given secret headers in place of its own.
    #[cfg(feature = "hosted-tools")]
    pub(crate) fn with_headers(mut self, headers: SecretHeaders) -> Self {
        self.headers = headers;
        self
    }

    /// Limits the run to these of the server's tools.
    pub fn tools(mut self, tools: ToolNames) -> Self {
        self.tools = Some(tools);
        self
    }

    pub fn name(&self) -> &McpServerName {
        &self.name
    }

    pub fn url(&self) -> &McpServerUrl {
        &self.url
    }

    pub fn headers(&self) -> &SecretHeaders {
        &self.headers
    }

    pub fn tool_names(&self) -> Option<&ToolNames> {
        self.tools.as_ref()
    }
}

/// The MCP servers one start names: at most 8, no name twice.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct McpServers(BTreeMap<McpServerName, McpServer>);

impl McpServers {
    pub fn new() -> Self {
        Self::default()
    }

    /// Adds a server, or refuses it and leaves the servers as they were.
    ///
    /// Behaviour rules B4 and B31, values refused before sending and MCP
    /// servers for one run (`BEHAVIOUR.md`).
    pub fn insert(&mut self, server: McpServer) -> Result<(), McpServersError> {
        if self.0.contains_key(&server.name) {
            return Err(McpServersError::DuplicateName(server.name));
        }
        if self.0.len() == MOST_MCP_SERVERS {
            return Err(McpServersError::TooMany);
        }
        self.0.insert(server.name.clone(), server);
        Ok(())
    }

    pub fn get(&self, name: &McpServerName) -> Option<&McpServer> {
        self.0.get(name)
    }

    pub fn iter(&self) -> impl Iterator<Item = &McpServer> {
        self.0.values()
    }

    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_header_value_read_back_never_prints() {
        let mut headers = SecretHeaders::default();
        headers
            .insert(http::header::AUTHORIZATION, "Bearer s3cret")
            .expect("a header value");
        let (_, value) = headers.iter().next().expect("one header");
        assert!(!format!("{value:?}").contains("s3cret"), "{value:?}");
        assert_eq!(value, "Bearer s3cret", "the value is sent whole");
    }

    #[test]
    fn servers_are_empty_until_one_is_added() {
        let mut servers = McpServers::new();
        assert!(servers.is_empty());
        let name = McpServerName::try_from("tickets").expect("a server name");
        let url: McpServerUrl = "https://mcp.example.com/tickets"
            .parse()
            .expect("a server URL");
        servers
            .insert(McpServer::new(name, url))
            .expect("the first server");
        assert!(!servers.is_empty());
    }
}
