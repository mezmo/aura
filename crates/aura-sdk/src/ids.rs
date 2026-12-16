//! Ids and names, each checked once when it is made.

use std::fmt;
use std::num::NonZeroU64;

use serde::{Deserialize, Serialize};

use crate::error::{IdError, IdKind, LaneSessionError, SequenceError, SessionIdError};

/// Declares a text newtype: its derives, `AsRef<str>`, `Display`, the way
/// back to `String`, and `FromStr` and `TryFrom<&str>` through the type's
/// own `TryFrom<String>`, which each type writes for itself and which
/// returns the given error.
macro_rules! text_value {
    ($(#[$meta:meta])* $name:ident: $error:ty) => {
        $(#[$meta])*
        #[derive(
            Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, ::serde::Serialize, ::serde::Deserialize,
        )]
        #[serde(try_from = "String", into = "String")]
        pub struct $name(String);

        impl AsRef<str> for $name {
            fn as_ref(&self) -> &str {
                &self.0
            }
        }

        impl ::std::fmt::Display for $name {
            fn fmt(&self, f: &mut ::std::fmt::Formatter<'_>) -> ::std::fmt::Result {
                f.write_str(&self.0)
            }
        }

        impl From<$name> for String {
            fn from(value: $name) -> Self {
                value.0
            }
        }

        impl ::std::str::FromStr for $name {
            type Err = $error;

            fn from_str(text: &str) -> Result<Self, $error> {
                Self::try_from(text.to_owned())
            }
        }

        impl TryFrom<&str> for $name {
            type Error = $error;

            fn try_from(text: &str) -> Result<Self, $error> {
                Self::try_from(text.to_owned())
            }
        }
    };
}

pub(crate) use text_value;

text_value! {
    /// A run's id, as AURA minted it.
    RunId: IdError
}

text_value! {
    /// A session's id, as AURA gives it: `cs_` for a session started by
    /// name or fresh, or `cl_` for a chat lane's session, then 32 lowercase
    /// hex digits.
    SessionId: SessionIdError
}

text_value! {
    /// An event's id on its session's stream.
    EventId: IdError
}

text_value! {
    /// The agent that sent an event within a run: `main` for a single
    /// agent, `coordinator` or a worker's name under orchestration.
    AgentId: IdError
}

text_value! {
    /// A loaded agent's alias, or its name when it has none.
    AgentName: IdError
}

text_value! {
    /// Any name for a session. AURA turns it into a [`SessionId`], and the
    /// same name always gives the same id.
    SessionName: IdError
}

text_value! {
    /// The id of one tool call within a run.
    ToolCallId: IdError
}

text_value! {
    /// The name of the tool a run called, as its events give it: an MCP
    /// server's tools carry the server's name before a `:`.
    ToolName: IdError
}

text_value! {
    /// Where a parked run can be resumed from, as AURA names it.
    CheckpointRef: IdError
}

text_value! {
    /// The id of one approval a run waits on, as its `approval_pending`
    /// event gives it.
    DecisionId: IdError
}

impl TryFrom<String> for RunId {
    type Error = IdError;

    /// Behaviour rule B4, values refused before sending (`BEHAVIOUR.md`).
    fn try_from(text: String) -> Result<Self, IdError> {
        refuse_blank(text, IdError::blank(IdKind::RunId)).map(Self)
    }
}

impl TryFrom<String> for SessionId {
    type Error = SessionIdError;

    /// Behaviour rule B4, values refused before sending (`BEHAVIOUR.md`).
    fn try_from(text: String) -> Result<Self, SessionIdError> {
        let digits = text
            .strip_prefix("cs_")
            .or_else(|| text.strip_prefix("cl_"))
            .ok_or(SessionIdError)?;
        let lowercase_hex = |byte: u8| matches!(byte, b'0'..=b'9' | b'a'..=b'f');
        if digits.len() == 32 && digits.bytes().all(lowercase_hex) {
            Ok(Self(text))
        } else {
            Err(SessionIdError)
        }
    }
}

impl TryFrom<String> for EventId {
    type Error = IdError;

    /// Behaviour rule B4, values refused before sending (`BEHAVIOUR.md`).
    fn try_from(text: String) -> Result<Self, IdError> {
        refuse_blank(text, IdError::blank(IdKind::EventId)).map(Self)
    }
}

impl TryFrom<String> for AgentId {
    type Error = IdError;

    /// Behaviour rule B4, values refused before sending (`BEHAVIOUR.md`).
    fn try_from(text: String) -> Result<Self, IdError> {
        refuse_blank(text, IdError::blank(IdKind::AgentId)).map(Self)
    }
}

impl TryFrom<String> for AgentName {
    type Error = IdError;

    /// Behaviour rule B4, values refused before sending (`BEHAVIOUR.md`).
    fn try_from(text: String) -> Result<Self, IdError> {
        refuse_blank(text, IdError::blank(IdKind::AgentName)).map(Self)
    }
}

impl TryFrom<String> for SessionName {
    type Error = IdError;

    /// Behaviour rule B4, values refused before sending (`BEHAVIOUR.md`).
    fn try_from(text: String) -> Result<Self, IdError> {
        refuse_blank(text, IdError::blank(IdKind::SessionName)).map(Self)
    }
}

impl TryFrom<String> for ToolCallId {
    type Error = IdError;

    /// Behaviour rule B4, values refused before sending (`BEHAVIOUR.md`).
    fn try_from(text: String) -> Result<Self, IdError> {
        refuse_blank(text, IdError::blank(IdKind::ToolCallId)).map(Self)
    }
}

impl TryFrom<String> for ToolName {
    type Error = IdError;

    /// Behaviour rule B4, values refused before sending (`BEHAVIOUR.md`).
    fn try_from(text: String) -> Result<Self, IdError> {
        refuse_blank(text, IdError::blank(IdKind::ToolName)).map(Self)
    }
}

impl TryFrom<String> for CheckpointRef {
    type Error = IdError;

    /// Behaviour rule B4, values refused before sending (`BEHAVIOUR.md`).
    fn try_from(text: String) -> Result<Self, IdError> {
        refuse_blank(text, IdError::blank(IdKind::CheckpointRef)).map(Self)
    }
}

impl TryFrom<String> for DecisionId {
    type Error = IdError;

    /// Behaviour rule B4, values refused before sending (`BEHAVIOUR.md`).
    fn try_from(text: String) -> Result<Self, IdError> {
        refuse_blank(text, IdError::blank(IdKind::DecisionId)).map(Self)
    }
}

/// The UUID namespace AURA hashes a session name under.
const SESSION_NAME_NAMESPACE: uuid::Uuid =
    uuid::Uuid::from_u128(0x8832_e28e_2d5c_4439_928d_4307_5c0a_00b2);

impl SessionId {
    /// The id AURA makes from a session name, the same for the same name.
    ///
    /// Behaviour rule B24, finding a program's runs again after it restarts
    /// (`BEHAVIOUR.md`).
    ///
    /// ASCII letters are lower-cased first and every other character is
    /// kept. Then `cs_` and 32 hex digits is the id as it is, 32 hex digits
    /// alone get `cs_`, and a hyphenated UUID, 36 characters, gives `cs_`
    /// and its 32 hex digits. Any other name, a lane's `cl_` id included, is
    /// hashed into a version 5 UUID.
    pub fn from_name(name: &SessionName) -> Self {
        let is_32_hex_digits =
            |text: &str| text.len() == 32 && text.bytes().all(|byte| byte.is_ascii_hexdigit());
        let mut name = name.0.clone();
        name.make_ascii_lowercase();
        let digits = match name.strip_prefix("cs_") {
            Some(digits) if is_32_hex_digits(digits) => return Self(name),
            _ if is_32_hex_digits(&name) => name,
            _ => (name.len() == 36)
                .then(|| uuid::Uuid::try_parse(&name).ok())
                .flatten()
                .unwrap_or_else(|| uuid::Uuid::new_v5(&SESSION_NAME_NAMESPACE, name.as_bytes()))
                .simple()
                .to_string(),
        };
        Self(format!("cs_{digits}"))
    }
}

impl TryFrom<SessionId> for SessionName {
    type Error = LaneSessionError;

    /// Behaviour rule B4, values refused before sending (`BEHAVIOUR.md`).
    ///
    /// AURA keeps a `cs_` name as the id it is. Any other name it hashes,
    /// so a lane's `cl_` id would name another session.
    fn try_from(id: SessionId) -> Result<Self, LaneSessionError> {
        if id.0.starts_with("cs_") {
            Ok(Self(id.0))
        } else {
            Err(LaneSessionError)
        }
    }
}

/// The given text, or the given error when the text is empty or only
/// whitespace.
pub(crate) fn refuse_blank<E>(text: String, blank: E) -> Result<String, E> {
    if text.trim().is_empty() {
        Err(blank)
    } else {
        Ok(text)
    }
}

/// An event's place on its session's stream, counted from 1.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(transparent)]
pub struct Sequence(NonZeroU64);

impl Sequence {
    pub fn new(number: NonZeroU64) -> Self {
        Self(number)
    }

    pub fn get(self) -> NonZeroU64 {
        self.0
    }
}

impl TryFrom<u64> for Sequence {
    type Error = SequenceError;

    fn try_from(number: u64) -> Result<Self, SequenceError> {
        NonZeroU64::new(number).map(Self).ok_or(SequenceError)
    }
}

impl fmt::Display for Sequence {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.0.fmt(f)
    }
}

/// The last event a reader has seen: its id and its sequence number, which
/// AURA reads only together.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct Position {
    pub event: EventId,
    pub sequence: Sequence,
}
