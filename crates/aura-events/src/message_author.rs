//! Who wrote a message of a run's conversation, as the run's caller names
//! them.

use serde::{Deserialize, Serialize};

/// The name of who wrote a message: 1 to [`MessageAuthor::MAX_CHARS`]
/// characters, not all of them white space, none of them a control
/// character or a line break.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub struct MessageAuthor(String);

impl MessageAuthor {
    pub const MAX_CHARS: usize = 64;

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl std::fmt::Display for MessageAuthor {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

/// Text that is not a message's author.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum InvalidMessageAuthor {
    Empty,
    /// The text's length in characters.
    TooLong(usize),
    ControlCharacter,
}

impl std::fmt::Display for InvalidMessageAuthor {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Empty => f.write_str("a message's `name` is empty or blank"),
            Self::TooLong(chars) => write!(
                f,
                "a message's `name` is {chars} characters, more than {}",
                MessageAuthor::MAX_CHARS
            ),
            Self::ControlCharacter => {
                f.write_str("a message's `name` holds a control character or a line break")
            }
        }
    }
}

impl std::error::Error for InvalidMessageAuthor {}

impl TryFrom<String> for MessageAuthor {
    type Error = InvalidMessageAuthor;

    fn try_from(text: String) -> Result<Self, InvalidMessageAuthor> {
        let chars = text.chars().count();
        if text.trim().is_empty() {
            return Err(InvalidMessageAuthor::Empty);
        }
        if chars > Self::MAX_CHARS {
            return Err(InvalidMessageAuthor::TooLong(chars));
        }
        // U+2028 and U+2029 break a line without being control characters.
        if text
            .chars()
            .any(|c| c.is_control() || matches!(c, '\u{2028}' | '\u{2029}'))
        {
            return Err(InvalidMessageAuthor::ControlCharacter);
        }
        Ok(Self(text))
    }
}

impl std::str::FromStr for MessageAuthor {
    type Err = InvalidMessageAuthor;

    fn from_str(text: &str) -> Result<Self, InvalidMessageAuthor> {
        Self::try_from(text.to_owned())
    }
}

impl From<MessageAuthor> for String {
    fn from(author: MessageAuthor) -> Self {
        author.0
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_author_is_1_to_64_characters_with_no_control_character_or_line_break() {
        let at_the_limit = "\u{e9}".repeat(MessageAuthor::MAX_CHARS);
        for text in [
            "U1",
            "Ada Lovelace",
            "ada@example.com",
            at_the_limit.as_str(),
        ] {
            let parsed: MessageAuthor = text.parse().expect("an author");
            assert_eq!(parsed.as_str(), text);
        }
        for blank in ["", " ", "\u{a0}\u{3000}"] {
            assert_eq!(
                blank.parse::<MessageAuthor>(),
                Err(InvalidMessageAuthor::Empty),
                "{blank:?} is blank"
            );
        }
        assert_eq!(
            "\u{e9}".repeat(65).parse::<MessageAuthor>(),
            Err(InvalidMessageAuthor::TooLong(65))
        );
        for text in [
            "U1\nU2",
            "U1\r",
            "\tU1",
            "U1\u{7}",
            "U1\u{2028}",
            "U1\u{85}",
        ] {
            assert_eq!(
                text.parse::<MessageAuthor>(),
                Err(InvalidMessageAuthor::ControlCharacter),
                "{text:?}"
            );
        }
    }

    #[test]
    fn an_author_serializes_as_its_name_and_reads_back_only_when_valid() {
        let author: MessageAuthor = "U1".parse().unwrap();
        let json = serde_json::to_string(&author).unwrap();
        assert_eq!(json, "\"U1\"");
        assert_eq!(
            serde_json::from_str::<MessageAuthor>(&json).unwrap(),
            author
        );
        assert!(serde_json::from_str::<MessageAuthor>("\"\"").is_err());
        assert!(serde_json::from_str::<MessageAuthor>("5").is_err());
    }
}
