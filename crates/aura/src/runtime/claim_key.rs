//! The key the runtime hashes claim tokens under.

use aura_events::claim::{ClaimToken, ClaimTokenHash};
use hmac::{Hmac, KeyInit, Mac};
use sha2::Sha256;

/// A random 32-byte HMAC-SHA256 key, held in memory only.
pub(super) struct ClaimKey([u8; 32]);

impl ClaimKey {
    /// A new key made of two random (version 4) UUIDs. Six bits of each
    /// UUID are its version and variant, so the key holds 244 random bits.
    pub(super) fn new() -> Self {
        let mut key = [0_u8; 32];
        key[..16].copy_from_slice(uuid::Uuid::new_v4().as_bytes());
        key[16..].copy_from_slice(uuid::Uuid::new_v4().as_bytes());
        Self(key)
    }

    /// The HMAC-SHA256 of the token's 16 bytes under this key.
    pub(super) fn hash(&self, token: &ClaimToken) -> ClaimTokenHash {
        let mut mac =
            Hmac::<Sha256>::new_from_slice(&self.0).expect("HMAC takes a key of any length");
        mac.update(token.as_bytes());
        ClaimTokenHash::from_bytes(mac.finalize().into_bytes().into())
    }
}

impl std::fmt::Debug for ClaimKey {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("ClaimKey(..)")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_token_hashes_the_same_under_one_key_and_differently_under_another() {
        let key = ClaimKey::new();
        let token = ClaimToken::mint();
        assert_eq!(key.hash(&token), key.hash(&token));
        assert_ne!(key.hash(&token), key.hash(&ClaimToken::mint()));
        assert_ne!(key.hash(&token), ClaimKey::new().hash(&token));
    }
}
