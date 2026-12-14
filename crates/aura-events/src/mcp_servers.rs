//! MCP servers a start connects for its run alone, as the run's `Accepted`
//! records them.

use serde::{Deserialize, Serialize};

use crate::ToolName;

/// The name a start gives an MCP server it connects for its run: 1 to
/// [`McpServerName::MAX_CHARS`] of `A-Z a-z 0-9 _ -`. It is the namespace of
/// the server's tools on that run.
#[derive(Clone, Debug, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub struct McpServerName(String);

impl McpServerName {
    pub const MAX_CHARS: usize = 64;

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

/// Text that is not an MCP server's name.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum InvalidMcpServerName {
    Empty,
    /// The text's length in characters.
    TooLong(usize),
    /// The first character that is not a letter, a digit, `_` or `-`.
    Character(char),
}

impl std::fmt::Display for InvalidMcpServerName {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Empty => f.write_str("an MCP server's `name` is empty"),
            Self::TooLong(chars) => write!(
                f,
                "an MCP server's `name` is {chars} characters, more than the {} allowed",
                McpServerName::MAX_CHARS
            ),
            Self::Character(character) => write!(
                f,
                "an MCP server's `name` has {character:?}; it takes only letters, digits, `_` and `-`"
            ),
        }
    }
}

impl std::error::Error for InvalidMcpServerName {}

impl TryFrom<String> for McpServerName {
    type Error = InvalidMcpServerName;

    fn try_from(text: String) -> Result<Self, InvalidMcpServerName> {
        if text.is_empty() {
            return Err(InvalidMcpServerName::Empty);
        }
        if let Some(character) = text.chars().find(|character| {
            !(character.is_ascii_alphanumeric() || matches!(character, '_' | '-'))
        }) {
            return Err(InvalidMcpServerName::Character(character));
        }
        // Every character is ASCII by now, so bytes count characters.
        if text.len() > Self::MAX_CHARS {
            return Err(InvalidMcpServerName::TooLong(text.len()));
        }
        Ok(Self(text))
    }
}

impl std::str::FromStr for McpServerName {
    type Err = InvalidMcpServerName;

    fn from_str(text: &str) -> Result<Self, InvalidMcpServerName> {
        Self::try_from(text.to_owned())
    }
}

impl From<McpServerName> for String {
    fn from(name: McpServerName) -> Self {
        name.0
    }
}

impl std::fmt::Display for McpServerName {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

/// An MCP server a start connects for its run alone, as the run's `Accepted`
/// records it. Its headers are not part of it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct McpServerOfRun {
    pub name: McpServerName,
    /// The URL AURA dials.
    pub url: String,
    /// The names of the tools the run may call from the server.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub tools: Vec<ToolName>,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_name_is_1_to_64_letters_digits_underscores_and_hyphens() {
        let at_the_limit = "a".repeat(McpServerName::MAX_CHARS);
        for text in ["tickets", "Tickets_2", "a-b", at_the_limit.as_str()] {
            let name: McpServerName = text.parse().expect("a name");
            assert_eq!(name.as_str(), text);
        }
        assert_eq!(
            "".parse::<McpServerName>(),
            Err(InvalidMcpServerName::Empty)
        );
        assert_eq!(
            "a".repeat(McpServerName::MAX_CHARS + 1)
                .parse::<McpServerName>(),
            Err(InvalidMcpServerName::TooLong(McpServerName::MAX_CHARS + 1))
        );
        for (text, character) in [
            ("a:b", ':'),
            ("a b", ' '),
            ("a.b", '.'),
            ("a/b", '/'),
            ("caf\u{e9}", '\u{e9}'),
        ] {
            assert_eq!(
                text.parse::<McpServerName>(),
                Err(InvalidMcpServerName::Character(character)),
                "{text}"
            );
        }
    }

    #[test]
    fn a_server_of_a_run_serializes_without_tools_when_it_names_none() {
        let server = McpServerOfRun {
            name: "tickets".parse().unwrap(),
            url: "https://mcp.example.com/mcp".to_owned(),
            tools: Vec::new(),
        };
        let json = serde_json::to_value(&server).unwrap();
        assert_eq!(
            json,
            serde_json::json!({ "name": "tickets", "url": "https://mcp.example.com/mcp" })
        );
        assert_eq!(
            serde_json::from_value::<McpServerOfRun>(json).unwrap(),
            server
        );
        assert!(serde_json::from_value::<McpServerOfRun>(
            serde_json::json!({ "name": "a:b", "url": "https://mcp.example.com" })
        )
        .is_err());
    }
}
