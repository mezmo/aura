//! Instructions a start gives one run, beside its agent's own system prompt.

use serde::{Deserialize, Serialize};

/// A run's own instructions: text that is not blank once trimmed, at most
/// [`RunInstructions::MAX_BYTES`] bytes of UTF-8.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub struct RunInstructions(String);

impl RunInstructions {
    /// 32 KiB.
    pub const MAX_BYTES: usize = 32 * 1024;

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

/// Text that is not a run's instructions.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum InvalidRunInstructions {
    Blank,
    /// The text's length in bytes.
    TooLong(usize),
}

impl std::fmt::Display for InvalidRunInstructions {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Blank => f.write_str("`instructions` is blank"),
            Self::TooLong(bytes) => write!(
                f,
                "`instructions` is {bytes} bytes, more than the {} allowed",
                RunInstructions::MAX_BYTES
            ),
        }
    }
}

impl std::error::Error for InvalidRunInstructions {}

impl TryFrom<String> for RunInstructions {
    type Error = InvalidRunInstructions;

    fn try_from(text: String) -> Result<Self, InvalidRunInstructions> {
        if text.trim().is_empty() {
            return Err(InvalidRunInstructions::Blank);
        }
        if text.len() > Self::MAX_BYTES {
            return Err(InvalidRunInstructions::TooLong(text.len()));
        }
        Ok(Self(text))
    }
}

impl std::str::FromStr for RunInstructions {
    type Err = InvalidRunInstructions;

    fn from_str(text: &str) -> Result<Self, InvalidRunInstructions> {
        Self::try_from(text.to_owned())
    }
}

impl From<RunInstructions> for String {
    fn from(instructions: RunInstructions) -> Self {
        instructions.0
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn instructions_are_text_that_is_not_blank_up_to_32_kib() {
        let at_the_limit = "x".repeat(RunInstructions::MAX_BYTES);
        for text in ["Answer in French.", "  padded  ", at_the_limit.as_str()] {
            let parsed: RunInstructions = text.parse().expect("instructions");
            assert_eq!(parsed.as_str(), text);
        }
        for blank in ["", " ", "\n\t "] {
            assert_eq!(
                blank.parse::<RunInstructions>(),
                Err(InvalidRunInstructions::Blank),
                "`{blank}`"
            );
        }
        let past_the_limit = "x".repeat(RunInstructions::MAX_BYTES + 1);
        assert_eq!(
            past_the_limit.parse::<RunInstructions>(),
            Err(InvalidRunInstructions::TooLong(
                RunInstructions::MAX_BYTES + 1
            ))
        );
        // The limit counts bytes, not characters.
        let wide = "\u{e9}".repeat(RunInstructions::MAX_BYTES / 2 + 1);
        assert!(wide.parse::<RunInstructions>().is_err());
    }

    #[test]
    fn instructions_serialize_as_their_text_and_read_back_only_when_valid() {
        let instructions: RunInstructions = "Answer in French.".parse().unwrap();
        let json = serde_json::to_string(&instructions).unwrap();
        assert_eq!(json, "\"Answer in French.\"");
        assert_eq!(
            serde_json::from_str::<RunInstructions>(&json).unwrap(),
            instructions
        );
        assert!(serde_json::from_str::<RunInstructions>("\"  \"").is_err());
        assert!(serde_json::from_str::<RunInstructions>("5").is_err());
    }
}
