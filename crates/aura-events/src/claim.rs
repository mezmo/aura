//! The token a client holds a session's claim with, and the hash of it a
//! session's stream records.

use serde::{Deserialize, Deserializer, Serialize, Serializer};
use uuid::Uuid;

/// The token a client presents to hold a session's claim: a UUID of any
/// version.
///
/// It has no `Serialize`, `Display` or digits in its `Debug`, so it reaches
/// no stream or log by accident. [`hyphenated`](Self::hyphenated) is the
/// one way to write it out.
#[derive(Clone, PartialEq, Eq)]
pub struct ClaimToken(Uuid);

impl ClaimToken {
    /// A new random token, a version 4 UUID.
    pub fn mint() -> Self {
        Self(Uuid::new_v4())
    }

    /// The token's 16 bytes.
    pub fn as_bytes(&self) -> &[u8; 16] {
        self.0.as_bytes()
    }

    /// The token in its hyphenated form, as a client sends it.
    pub fn hyphenated(&self) -> String {
        self.0.hyphenated().to_string()
    }
}

impl std::fmt::Debug for ClaimToken {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("ClaimToken(..)")
    }
}

/// Text that is not a claim token.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct MalformedClaimToken;

impl std::fmt::Display for MalformedClaimToken {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("a claim token is a UUID in its hyphenated form, 8-4-4-4-12 hex digits")
    }
}

impl std::error::Error for MalformedClaimToken {}

impl std::str::FromStr for ClaimToken {
    type Err = MalformedClaimToken;

    /// Reads a UUID in its hyphenated form only. `Uuid::try_parse` also
    /// reads the simple, braced and URN forms, so the shape is checked
    /// first.
    fn from_str(text: &str) -> Result<Self, MalformedClaimToken> {
        let hyphenated_shape = text.len() == 36
            && text.char_indices().all(|(at, character)| match at {
                8 | 13 | 18 | 23 => character == '-',
                _ => character.is_ascii_hexdigit(),
            });
        if !hyphenated_shape {
            return Err(MalformedClaimToken);
        }
        Uuid::try_parse(text)
            .map(Self)
            .map_err(|_| MalformedClaimToken)
    }
}

/// A keyed hash of a [`ClaimToken`]: 32 bytes, written as 64 lowercase hex
/// digits.
///
/// It has no digits in its `Debug`, so it reaches no log by accident.
/// [`to_hex`](Self::to_hex) and its serialized form are the ways to write
/// it out.
#[derive(Clone, Copy, PartialEq, Eq, Hash)]
pub struct ClaimTokenHash([u8; 32]);

impl ClaimTokenHash {
    pub fn from_bytes(bytes: [u8; 32]) -> Self {
        Self(bytes)
    }

    /// The hash as 64 lowercase hex digits.
    pub fn to_hex(&self) -> String {
        const DIGITS: &[u8; 16] = b"0123456789abcdef";
        self.0
            .iter()
            .flat_map(|byte| [byte >> 4, byte & 0x0f])
            .map(|nibble| char::from(DIGITS[usize::from(nibble)]))
            .collect()
    }

    /// Reads 64 hex digits, in either case.
    fn from_hex(text: &str) -> Option<Self> {
        if text.len() != 64 {
            return None;
        }
        let mut bytes = [0_u8; 32];
        for (byte, pair) in bytes.iter_mut().zip(text.as_bytes().chunks_exact(2)) {
            let pair = std::str::from_utf8(pair).ok()?;
            *byte = u8::from_str_radix(pair, 16).ok()?;
        }
        Some(Self(bytes))
    }
}

impl std::fmt::Debug for ClaimTokenHash {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("ClaimTokenHash(..)")
    }
}

impl Serialize for ClaimTokenHash {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(&self.to_hex())
    }
}

impl<'de> Deserialize<'de> for ClaimTokenHash {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let text = String::deserialize(deserializer)?;
        Self::from_hex(&text)
            .ok_or_else(|| serde::de::Error::custom("a claim token hash is 64 hex digits"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const TOKEN: &str = "0191e8c0-1111-7000-8000-00000000abcd";

    #[test]
    fn a_token_reads_only_from_its_hyphenated_form() {
        let token: ClaimToken = TOKEN.parse().expect("a hyphenated UUID is a token");
        assert_eq!(token.hyphenated(), TOKEN);
        let upper: ClaimToken = TOKEN
            .to_ascii_uppercase()
            .parse()
            .expect("hex digits in either case");
        assert_eq!(upper, token);
        for malformed in [
            "0191e8c011117000800000000000abcd",
            "{0191e8c0-1111-7000-8000-00000000abcd}",
            "urn:uuid:0191e8c0-1111-7000-8000-00000000abcd",
            "0191e8c0-1111-7000-8000-00000000abcg",
            "0191e8c0-11117-000-8000-00000000abcd",
            "",
            "not a token",
        ] {
            assert_eq!(
                malformed.parse::<ClaimToken>(),
                Err(MalformedClaimToken),
                "`{malformed}`"
            );
        }
    }

    #[test]
    fn a_token_of_any_version_reads() {
        let seeded = Uuid::new_v5(&Uuid::NAMESPACE_OID, b"a client's seed");
        let token: ClaimToken = seeded.hyphenated().to_string().parse().unwrap();
        assert_eq!(token.as_bytes(), seeded.as_bytes());
    }

    #[test]
    fn a_tokens_debug_form_prints_no_digits() {
        let token: ClaimToken = TOKEN.parse().unwrap();
        let printed = format!("{token:?} {:?}", ClaimToken::mint());
        assert!(
            !printed.chars().any(|character| character.is_ascii_digit()),
            "{printed}"
        );
    }

    #[test]
    fn a_minted_token_is_a_version_4_uuid() {
        let token = ClaimToken::mint();
        assert_eq!(Uuid::from_bytes(*token.as_bytes()).get_version_num(), 4);
    }

    #[test]
    fn a_hashs_debug_form_prints_no_digits() {
        let hash = ClaimTokenHash::from_bytes([0x12; 32]);
        let printed = format!("{hash:?}");
        assert!(
            !printed.chars().any(|character| character.is_ascii_digit()),
            "{printed}"
        );
    }

    #[test]
    fn a_hash_round_trips_as_hex() {
        let mut bytes = [0_u8; 32];
        for (at, byte) in bytes.iter_mut().enumerate() {
            *byte = u8::try_from(at * 7).unwrap();
        }
        let hash = ClaimTokenHash::from_bytes(bytes);
        let json = serde_json::to_string(&hash).unwrap();
        assert_eq!(json, format!("\"{}\"", hash.to_hex()));
        assert_eq!(hash.to_hex().len(), 64);
        assert_eq!(serde_json::from_str::<ClaimTokenHash>(&json).unwrap(), hash);
        assert!(serde_json::from_str::<ClaimTokenHash>("\"abc\"").is_err());
    }
}
