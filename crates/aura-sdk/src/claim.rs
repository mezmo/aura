//! Claiming a session: the token a claim is held with, and the tokens a
//! client keeps for the sessions it has claimed.

use std::collections::BTreeMap;
use std::fmt;
use std::str::FromStr;
use std::sync::{Arc, Mutex, PoisonError};

use aura_runtime_proto::CLAIM_TOKEN_HEADER;

use crate::error::{ClaimTokenError, TransportError};
use crate::ids::SessionId;

/// The token a session's claim is held with: a UUID of any version. Every
/// client that presents one token is one claimant.
///
/// It is a secret: [`ClaimToken::hyphenated`] is the one way to write it
/// out.
#[derive(Clone, PartialEq, Eq)]
pub struct ClaimToken(uuid::Uuid);

impl ClaimToken {
    /// A new random token, a version 4 UUID.
    pub fn random() -> Self {
        Self(uuid::Uuid::new_v4())
    }

    /// The token in its hyphenated form, in lower case, as the SDK sends it.
    pub fn hyphenated(&self) -> String {
        self.0.hyphenated().to_string()
    }

    /// The token as the value of `x-aura-claim-token`, marked sensitive, so
    /// the transport never indexes it.
    pub(crate) fn header_value(&self) -> http::HeaderValue {
        let mut value = http::HeaderValue::from_str(&self.hyphenated())
            .expect("a hyphenated UUID is visible ASCII, which any header value can hold");
        value.set_sensitive(true);
        value
    }
}

impl From<uuid::Uuid> for ClaimToken {
    /// Any UUID is a token, such as a version 5 one derived from a seed, so
    /// that a program can make the same token again after a restart.
    fn from(uuid: uuid::Uuid) -> Self {
        Self(uuid)
    }
}

impl FromStr for ClaimToken {
    type Err = ClaimTokenError;

    /// Behaviour rule B20, claiming a session (`BEHAVIOUR.md`).
    ///
    /// Reads a UUID in its hyphenated form only, hex digits in either case,
    /// as AURA does. `Uuid::try_parse` also reads the simple, braced and URN
    /// forms, so the shape is checked first.
    fn from_str(text: &str) -> Result<Self, ClaimTokenError> {
        let hyphenated_shape = text.len() == 36
            && text.char_indices().all(|(at, character)| match at {
                8 | 13 | 18 | 23 => character == '-',
                _ => character.is_ascii_hexdigit(),
            });
        if !hyphenated_shape {
            return Err(ClaimTokenError);
        }
        uuid::Uuid::try_parse(text)
            .map(Self)
            .map_err(|_refusal| ClaimTokenError)
    }
}

impl TryFrom<&str> for ClaimToken {
    type Error = ClaimTokenError;

    fn try_from(text: &str) -> Result<Self, ClaimTokenError> {
        text.parse()
    }
}

impl TryFrom<String> for ClaimToken {
    type Error = ClaimTokenError;

    fn try_from(text: String) -> Result<Self, ClaimTokenError> {
        text.parse()
    }
}

impl fmt::Debug for ClaimToken {
    /// Behaviour rule B19, secrets never print (`BEHAVIOUR.md`).
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("ClaimToken(<redacted>)")
    }
}

/// The claim token a client keeps for each session it has claimed, shared
/// by the client's clones.
#[derive(Clone, Default)]
pub(crate) struct ClaimTokens(Arc<Mutex<BTreeMap<SessionId, ClaimToken>>>);

impl ClaimTokens {
    /// The token the client keeps for the given session.
    pub(crate) fn token_for_session(&self, session: &SessionId) -> Option<ClaimToken> {
        self.0
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .get(session)
            .cloned()
    }

    /// Keeps the given token for the given session, in place of any the
    /// client kept for it.
    pub(crate) fn keep(&self, session: SessionId, token: ClaimToken) {
        self.0
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .insert(session, token);
    }
}

impl fmt::Debug for ClaimTokens {
    /// Behaviour rule B19, secrets never print (`BEHAVIOUR.md`): the
    /// sessions only.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let tokens = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        f.debug_set().entries(tokens.keys()).finish()
    }
}

/// Behaviour rule B20.4 (`BEHAVIOUR.md`): the token a granted claim's answer
/// names in `x-aura-claim-token`. An answer with no such header, with it
/// more than once, or with text that is not a token, is an unexpected
/// response, whose words repeat none of it (B19.5).
pub(crate) fn token_from_answer(headers: &http::HeaderMap) -> Result<ClaimToken, TransportError> {
    let mut values = headers.get_all(CLAIM_TOKEN_HEADER).iter();
    let token = match (values.next(), values.next()) {
        (Some(value), None) => value.to_str().ok().and_then(|text| text.parse().ok()),
        _ => None,
    };
    token.ok_or_else(|| {
        TransportError::unexpected_response(
            "a granted claim's answer names no claim token in `x-aura-claim-token`",
        )
    })
}
