//! The key a client gives a start so it can send the start again without
//! starting a second run.

use serde::{Deserialize, Serialize};

/// A start's idempotency key: 1 to 255 visible ASCII characters, `!`
/// through `~`.
///
/// It is not a secret, but it has no `Display`, so it reaches a log only
/// through its `Debug`.
#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub struct IdempotencyKey(String);

impl IdempotencyKey {
    /// The most characters a key has.
    pub const MAX_CHARS: usize = 255;

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

/// Text that is not an idempotency key.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct MalformedIdempotencyKey;

impl std::fmt::Display for MalformedIdempotencyKey {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "an idempotency key is 1 to {} visible ASCII characters, with no spaces",
            IdempotencyKey::MAX_CHARS
        )
    }
}

impl std::error::Error for MalformedIdempotencyKey {}

impl std::str::FromStr for IdempotencyKey {
    type Err = MalformedIdempotencyKey;

    fn from_str(text: &str) -> Result<Self, MalformedIdempotencyKey> {
        let visible_ascii = (1..=Self::MAX_CHARS).contains(&text.len())
            && text.bytes().all(|byte| byte.is_ascii_graphic());
        if !visible_ascii {
            return Err(MalformedIdempotencyKey);
        }
        Ok(Self(text.to_owned()))
    }
}

impl TryFrom<String> for IdempotencyKey {
    type Error = MalformedIdempotencyKey;

    fn try_from(text: String) -> Result<Self, MalformedIdempotencyKey> {
        text.parse()
    }
}

impl From<IdempotencyKey> for String {
    fn from(key: IdempotencyKey) -> Self {
        key.0
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_key_is_1_to_255_visible_ascii_characters() {
        for key in ["k", "retry-0191e8c0", "!~", &"x".repeat(255)] {
            let parsed: IdempotencyKey = key.parse().expect("a key");
            assert_eq!(parsed.as_str(), key);
        }
        for malformed in [
            "",
            " ",
            "with space",
            "tab\there",
            "line\nbreak",
            "caf\u{e9}",
            "\u{7f}",
            &"x".repeat(256),
        ] {
            assert_eq!(
                malformed.parse::<IdempotencyKey>(),
                Err(MalformedIdempotencyKey),
                "`{malformed}`"
            );
        }
    }

    #[test]
    fn a_key_serializes_as_its_text_and_reads_back_only_when_well_formed() {
        let key: IdempotencyKey = "retry-1".parse().unwrap();
        let json = serde_json::to_string(&key).unwrap();
        assert_eq!(json, "\"retry-1\"");
        assert_eq!(serde_json::from_str::<IdempotencyKey>(&json).unwrap(), key);
        assert!(serde_json::from_str::<IdempotencyKey>("\"has space\"").is_err());
        assert!(serde_json::from_str::<IdempotencyKey>("\"\"").is_err());
    }
}
