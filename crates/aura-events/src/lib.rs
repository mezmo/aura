//! Shared wire types for the aura HTTP surface: SSE event types and
//! introspection response bodies.
//!
//! This crate defines the types produced by the aura web server and
//! consumed by the aura CLI. It is intentionally lightweight — no agent,
//! MCP, or provider dependencies — so both producer and consumer crates
//! can depend on it without pulling in the full aura stack.
//!
//! # Event Types
//!
//! - [`AuraStreamEvent`] — Base aura events (tool lifecycle, usage, reasoning, progress)
//! - [`OrchestrationStreamEvent`] — Multi-agent orchestration events
//! - [`agent::AgentEvent`] — What a running agent emits, before any wire projection
//! - [`run::SessionEvent`] — One session's ordered stream: its agents' events and its runs' lifecycle
//!
//! All derive `Serialize + Deserialize` so they can be used for
//! producing SSE (server) and parsing SSE (client) with the same types.

pub mod agent;
pub mod claim;
pub mod client_tools;
pub mod duration_ms;
pub mod env_flags;
pub mod error_response;
pub mod event_names;
pub mod event_types;
pub mod events_stream;
pub mod header_names;
pub mod idempotency;
pub mod instructions;
pub mod mcp_servers;
pub mod message_author;
pub mod orchestration;
pub mod run;
pub mod run_turns;
pub mod webhooks;

use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

// When the `rmcp-types` feature is enabled, use rmcp's ProgressToken directly
// for zero-cost interop with the aura crate. Otherwise, define a compatible
// local type so aura-cli doesn't need the heavy rmcp dependency.
#[cfg(feature = "rmcp-types")]
pub use rmcp::model::{NumberOrString, ProgressToken};

#[cfg(not(feature = "rmcp-types"))]
pub use self::progress_token::{NumberOrString, ProgressToken};

#[cfg(not(feature = "rmcp-types"))]
mod progress_token {
    use serde::{Deserialize, Serialize};

    /// A flexible identifier type that can be either a number or a string.
    /// Wire-compatible with `rmcp::model::NumberOrString`.
    #[derive(Debug, Clone, Eq, PartialEq, Hash, Serialize, Deserialize)]
    #[serde(untagged)]
    pub enum NumberOrString {
        Number(i64),
        String(String),
    }

    /// MCP progress token. Compatible with `rmcp::model::ProgressToken`.
    #[derive(Debug, Clone, Eq, PartialEq, Hash, Serialize, Deserialize)]
    #[serde(transparent)]
    pub struct ProgressToken(pub NumberOrString);
}

/// Format any serializable type as an SSE event with a named event field.
///
/// Returns a string in the format:
/// ```text
/// event: {event_name}
/// data: {json}
///
/// ```
pub fn format_named_sse(event_name: &str, data: &impl Serialize) -> String {
    let json = serde_json::to_string(data).unwrap_or_else(|_| "{}".to_string());
    format!("event: {event_name}\ndata: {json}\n\n")
}

// --- Domain value types -----------------------------------------------------
//
// The building blocks shared by the agent schema ([`agent::AgentEventPayload`])
// and the wire schema below. Opaque newtypes reached through canonical
// conversion traits; each serializes as its inner value.

/// Generates the surface every string newtype shares: borrowing, display, and
/// comparison against the string types.
macro_rules! string_newtype_surface {
    ($name:ident) => {
        impl $name {
            pub fn as_str(&self) -> &str {
                &self.0
            }

            pub fn into_string(self) -> String {
                self.0
            }
        }

        impl std::fmt::Display for $name {
            fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                f.write_str(&self.0)
            }
        }

        impl AsRef<str> for $name {
            fn as_ref(&self) -> &str {
                &self.0
            }
        }

        impl PartialEq<str> for $name {
            fn eq(&self, other: &str) -> bool {
                self.0 == other
            }
        }

        impl PartialEq<&str> for $name {
            fn eq(&self, other: &&str) -> bool {
                self.0 == *other
            }
        }

        impl PartialEq<String> for $name {
            fn eq(&self, other: &String) -> bool {
                &self.0 == other
            }
        }
    };
}

/// Generates the shared surface of a string newtype: construction, borrowing,
/// display, and comparison against the string types.
macro_rules! string_newtype {
    ($(#[$meta:meta])* $name:ident) => {
        $(#[$meta])*
        #[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
        #[serde(transparent)]
        pub struct $name(String);

        impl $name {
            pub fn new(value: impl Into<String>) -> Self {
                Self(value.into())
            }
        }

        impl From<String> for $name {
            fn from(value: String) -> Self {
                Self(value)
            }
        }

        impl From<&str> for $name {
            fn from(value: &str) -> Self {
                Self(value.to_owned())
            }
        }

        $crate::string_newtype_surface!($name);
    };
}

/// Generates a string newtype that rejects blank values (empty or only
/// whitespace) in its constructor, its `TryFrom` impls, and deserialization.
macro_rules! nonempty_string_newtype {
    ($(#[$meta:meta])* $name:ident) => {
        $(#[$meta])*
        #[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
        #[serde(try_from = "String", into = "String")]
        pub struct $name(String);

        impl $name {
            pub fn new(value: impl Into<String>) -> Result<Self, $crate::EmptyId> {
                let value = value.into();
                if value.trim().is_empty() {
                    Err($crate::EmptyId {
                        id: stringify!($name),
                    })
                } else {
                    Ok(Self(value))
                }
            }

            /// Like `new`, but returns `None` for a blank value instead of an
            /// error. Use it where a blank value should count as missing.
            pub fn non_empty(value: impl Into<String>) -> Option<Self> {
                Self::new(value).ok()
            }
        }

        impl TryFrom<String> for $name {
            type Error = $crate::EmptyId;

            fn try_from(value: String) -> Result<Self, Self::Error> {
                Self::new(value)
            }
        }

        impl TryFrom<&str> for $name {
            type Error = $crate::EmptyId;

            fn try_from(value: &str) -> Result<Self, Self::Error> {
                Self::new(value)
            }
        }

        impl From<$name> for String {
            fn from(id: $name) -> Self {
                id.0
            }
        }

        $crate::string_newtype_surface!($name);
    };
}

/// Generates a UUID newtype and its error type: minting, display, conversion
/// back to a `uuid::Uuid`, and `TryFrom`, `FromStr` and deserialization that
/// refuse the nil UUID with the message `$nil`.
macro_rules! uuid_newtype {
    ($(#[$meta:meta])* $name:ident, $error:ident, $nil:literal) => {
        $(#[$meta])*
        #[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
        #[serde(try_from = "uuid::Uuid", into = "uuid::Uuid")]
        pub struct $name(uuid::Uuid);

        impl $name {
            /// A fresh id. Version 7, so the ids one process mints order by
            /// when they were minted.
            pub fn mint() -> Self {
                Self(uuid::Uuid::now_v7())
            }

            pub fn as_uuid(&self) -> &uuid::Uuid {
                &self.0
            }
        }

        #[doc = concat!("Why a value is not a [`", stringify!($name), "`].")]
        #[derive(Debug, Clone, PartialEq, Eq)]
        pub enum $error {
            /// Not a UUID.
            Malformed(uuid::Error),
            /// The nil UUID.
            Nil,
        }

        impl std::fmt::Display for $error {
            fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                match self {
                    Self::Malformed(err) => err.fmt(f),
                    Self::Nil => f.write_str($nil),
                }
            }
        }

        impl std::error::Error for $error {
            fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
                match self {
                    Self::Malformed(err) => Some(err),
                    Self::Nil => None,
                }
            }
        }

        impl TryFrom<uuid::Uuid> for $name {
            type Error = $error;

            fn try_from(uuid: uuid::Uuid) -> Result<Self, Self::Error> {
                if uuid.is_nil() {
                    Err($error::Nil)
                } else {
                    Ok(Self(uuid))
                }
            }
        }

        impl From<$name> for uuid::Uuid {
            fn from(id: $name) -> Self {
                id.0
            }
        }

        impl std::str::FromStr for $name {
            type Err = $error;

            fn from_str(s: &str) -> Result<Self, Self::Err> {
                uuid::Uuid::from_str(s)
                    .map_err($error::Malformed)?
                    .try_into()
            }
        }

        impl std::fmt::Display for $name {
            fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                self.0.fmt(f)
            }
        }
    };
}

// Path-based so submodules can invoke them regardless of declaration order.
pub(crate) use {nonempty_string_newtype, string_newtype_surface};

/// An identifier given as a blank string.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct EmptyId {
    /// The identifier's type name.
    pub id: &'static str,
}

impl std::fmt::Display for EmptyId {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{} cannot be blank", self.id)
    }
}

impl std::error::Error for EmptyId {}

/// Identifier for a session: a nonblank key of at most 255 characters.
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub struct SessionId(String);

impl SessionId {
    pub const MAX_CHARS: usize = 255;

    pub fn new(value: impl Into<String>) -> Result<Self, InvalidSessionId> {
        let value = value.into();
        if value.trim().is_empty() {
            return Err(InvalidSessionId::Blank);
        }
        if value.chars().count() > Self::MAX_CHARS {
            return Err(InvalidSessionId::TooLong);
        }
        Ok(Self(value))
    }

    pub fn non_empty(value: impl Into<String>) -> Option<Self> {
        Self::new(value).ok()
    }
}

/// An invalid session key.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InvalidSessionId {
    Blank,
    TooLong,
}

impl std::fmt::Display for InvalidSessionId {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Blank => f.write_str("SessionId cannot be blank"),
            Self::TooLong => write!(f, "SessionId exceeds {} characters", SessionId::MAX_CHARS),
        }
    }
}

impl std::error::Error for InvalidSessionId {}

impl TryFrom<String> for SessionId {
    type Error = InvalidSessionId;

    fn try_from(value: String) -> Result<Self, Self::Error> {
        Self::new(value)
    }
}

impl TryFrom<&str> for SessionId {
    type Error = InvalidSessionId;

    fn try_from(value: &str) -> Result<Self, Self::Error> {
        Self::new(value)
    }
}

impl From<SessionId> for String {
    fn from(id: SessionId) -> Self {
        id.0
    }
}

string_newtype_surface!(SessionId);

/// The UUID namespace for session ids made from a name.
const SESSION_NAME_NAMESPACE: uuid::Uuid =
    uuid::Uuid::from_u128(0x8832_e28e_2d5c_4439_928d_4307_5c0a_00b2);

/// The UUID namespace for the session ids of a conversation's lanes.
const LANE_NAME_NAMESPACE: uuid::Uuid =
    uuid::Uuid::from_u128(0x0b7a_e3ce_4278_4739_ba2d_9651_784f_27f3);

impl SessionId {
    /// A new session's id: `cs_` and the 32 hex digits of a random UUID.
    pub fn mint() -> Self {
        Self(format!("cs_{}", uuid::Uuid::new_v4().simple()))
    }

    /// Turns a session name into a session id of the form `cs_` plus 32
    /// lowercase hex digits, the same form [`SessionId::mint`] makes.
    ///
    /// ASCII letters are lowercased first, so `Nightly` and `nightly` give
    /// the same id. Other characters are kept as they are. Then:
    ///
    /// - `cs_` plus 32 hex digits is already an id, and is kept.
    /// - 32 hex digits on their own get `cs_` added.
    /// - A hyphenated UUID drops its hyphens and gets `cs_` added, so it
    ///   gives the same id as its 32 hex digits.
    /// - Anything else is hashed into a version 5 UUID under
    ///   `SESSION_NAME_NAMESPACE`.
    ///
    /// The same name always gives the same id, and an id passed back in
    /// comes out unchanged.
    pub fn from_name(name: Self) -> Self {
        let is_32_hex_digits =
            |text: &str| text.len() == 32 && text.bytes().all(|byte| byte.is_ascii_hexdigit());
        // 36 characters is the hyphenated form alone: the parser also reads
        // the braced and `urn:uuid:` forms, which are longer.
        let hyphenated_uuid = |text: &str| {
            (text.len() == 36)
                .then(|| uuid::Uuid::try_parse(text).ok())
                .flatten()
        };
        let mut name = name.0;
        name.make_ascii_lowercase();
        match name.strip_prefix("cs_") {
            Some(digits) if is_32_hex_digits(digits) => Self(name),
            _ if is_32_hex_digits(&name) => Self(format!("cs_{name}")),
            _ => {
                let uuid = hyphenated_uuid(&name).unwrap_or_else(|| {
                    uuid::Uuid::new_v5(&SESSION_NAME_NAMESPACE, name.as_bytes())
                });
                Self(format!("cs_{}", uuid.simple()))
            }
        }
    }

    /// The session id of a conversation's lane: `cl_` and the 32 hex digits
    /// of a version 5 UUID of the lane's name under `LANE_NAME_NAMESPACE`.
    ///
    /// The name is hashed as given, with no letters folded. The `cl_` prefix
    /// tells a lane from every other session by its id alone, and since
    /// [`SessionId::from_name`] keeps only a `cs_` id as it is, no session
    /// name gives a lane's id.
    pub fn from_lane_name(lane_name: &str) -> Self {
        let uuid = uuid::Uuid::new_v5(&LANE_NAME_NAMESPACE, lane_name.as_bytes());
        Self(format!("cl_{}", uuid.simple()))
    }
}

uuid_newtype! {
    /// Identifier for one run: a unit of work within a session, from a prompt
    /// to a terminal state. It is not [`EmittingAgent::agent_id`], which
    /// attributes an event *within* a run.
    RunId, InvalidRunId, "the nil UUID is not a valid run id"
}

uuid_newtype! {
    /// Identifier for one event on a session's stream. The event's position
    /// in the stream is its [`SequenceNumber`].
    SessionEventId, InvalidSessionEventId, "the nil UUID is not a valid event id"
}

string_newtype! {
    /// The id a model assigns to one tool call.
    ToolCallId
}

string_newtype! {
    ToolName
}

string_newtype! {
    /// The `[mcp.servers.<key>]` config key of the server exposing a tool.
    ToolNamespace
}

/// Tokens as reported by a model provider, never counted locally.
#[derive(
    Debug, Clone, Copy, Default, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize,
)]
#[serde(transparent)]
pub struct TokenCount(u64);

impl TokenCount {
    pub fn new(tokens: u64) -> Self {
        Self(tokens)
    }

    pub fn get(self) -> u64 {
        self.0
    }
}

impl From<u64> for TokenCount {
    fn from(tokens: u64) -> Self {
        Self(tokens)
    }
}

impl From<TokenCount> for u64 {
    fn from(count: TokenCount) -> Self {
        count.0
    }
}

impl std::fmt::Display for TokenCount {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        self.0.fmt(f)
    }
}

/// One provider-billed token measurement.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct TokenUsage {
    pub prompt_tokens: TokenCount,
    pub completion_tokens: TokenCount,
    /// Total as the provider reported it, not a sum of the other two fields.
    pub total_tokens: TokenCount,
}

/// How far along an operation is, in whatever unit the reporter chose.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct Progress {
    pub current: f64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub total: Option<f64>,
}

impl Progress {
    pub fn ratio(current: f64, total: f64) -> Self {
        Self {
            current,
            total: Some(total),
        }
    }

    pub fn indeterminate(current: f64) -> Self {
        Self {
            current,
            total: None,
        }
    }

    /// A zero total counts as complete.
    #[allow(
        clippy::cast_possible_truncation,
        clippy::cast_sign_loss,
        reason = "a float-to-int `as` saturates, and min(100.0) bounds it above"
    )]
    pub fn percent(&self) -> Option<u8> {
        self.total.map(|total| {
            if total == 0.0 {
                100
            } else {
                ((self.current / total) * 100.0).min(100.0) as u8
            }
        })
    }
}

impl std::fmt::Display for Progress {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self.total {
            Some(total) => write!(f, "{}/{total}", self.current),
            None => write!(f, "{}", self.current),
        }
    }
}

/// An instant as Unix time in milliseconds.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(transparent)]
pub struct Timestamp(u64);

impl Timestamp {
    pub fn from_unix_millis(millis: u64) -> Self {
        Self(millis)
    }

    pub fn unix_millis(self) -> u64 {
        self.0
    }

    /// The current instant. A clock set before the Unix epoch reads as the
    /// epoch itself.
    pub fn now() -> Self {
        let since_epoch = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default();
        Self(duration_ms::whole_millis(since_epoch))
    }
}

impl std::fmt::Display for Timestamp {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        self.0.fmt(f)
    }
}

/// A position in a sequence that starts at 1 and counts every item.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(try_from = "u64", into = "u64")]
pub struct SequenceNumber(std::num::NonZeroU64);

impl SequenceNumber {
    /// The first position.
    pub const FIRST: Self = Self(std::num::NonZeroU64::MIN);

    pub fn get(self) -> u64 {
        self.0.get()
    }

    /// The position after this one.
    pub fn next(self) -> Self {
        Self(self.0.saturating_add(1))
    }

    /// Whether this is the position immediately after `previous`. `false`
    /// means the stream did not advance by exactly one: a position was
    /// missed, this one was delivered again, or it arrived out of order.
    pub fn follows(self, previous: Self) -> bool {
        self.0 == previous.0.saturating_add(1)
    }
}

impl std::fmt::Display for SequenceNumber {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        self.0.fmt(f)
    }
}

/// A sequence number of zero, which no sequence uses.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ZeroSequenceNumber;

impl std::fmt::Display for ZeroSequenceNumber {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("sequence numbers start at 1")
    }
}

impl std::error::Error for ZeroSequenceNumber {}

impl TryFrom<u64> for SequenceNumber {
    type Error = ZeroSequenceNumber;

    fn try_from(value: u64) -> Result<Self, Self::Error> {
        std::num::NonZeroU64::new(value)
            .map(Self)
            .ok_or(ZeroSequenceNumber)
    }
}

impl From<SequenceNumber> for u64 {
    fn from(seq: SequenceNumber) -> Self {
        seq.get()
    }
}

/// The agent id of an orchestrated run's coordinator. Workers name it as their
/// parent, so it defines the agent hierarchy and every producer spells it the
/// same way.
pub const COORDINATOR_AGENT_ID: &str = "coordinator";

/// The agent id of the conversation itself: a lone agent, or an orchestrated
/// run's conversation-level context. Distinct from [`COORDINATOR_AGENT_ID`],
/// the coordinator's place in the agent hierarchy.
pub const CONVERSATION_AGENT_ID: &str = "main";

/// The agent that emitted an event.
///
/// For single-agent deployments, use `EmittingAgent::single_agent()` which sets
/// `agent_id: "main"`. For multi-agent orchestrators, populate `parent_agent_id`
/// to establish the agent hierarchy.
///
/// Note: `EmittingAgent::default()` gives an empty `agent_id` - use `single_agent()`
/// for the lone agent of a single-agent run.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct EmittingAgent {
    /// Unique identifier for this agent (e.g., "main", "log_worker", "rca_worker")
    #[serde(default)]
    pub agent_id: String,
    /// Human-readable name for display (e.g., "Aura Agent", "Log Analysis Worker")
    #[serde(skip_serializing_if = "Option::is_none")]
    pub agent_name: Option<String>,
    /// Parent agent ID for hierarchical multi-agent setups
    #[serde(skip_serializing_if = "Option::is_none")]
    pub parent_agent_id: Option<String>,
}

impl EmittingAgent {
    /// The lone agent of an unorchestrated run, identified as
    /// [`CONVERSATION_AGENT_ID`].
    pub fn single_agent() -> Self {
        Self {
            agent_id: CONVERSATION_AGENT_ID.to_string(),
            agent_name: None,
            parent_agent_id: None,
        }
    }

    /// The agent that plans an orchestrated run and synthesises its answer.
    /// Workers name it as their parent.
    pub fn coordinator() -> Self {
        Self {
            agent_id: COORDINATOR_AGENT_ID.to_string(),
            agent_name: None,
            parent_agent_id: None,
        }
    }

    /// The lone agent of an unorchestrated run, with a display name.
    pub fn single_agent_with_name(name: impl Into<String>) -> Self {
        Self {
            agent_id: CONVERSATION_AGENT_ID.to_string(),
            agent_name: Some(name.into()),
            parent_agent_id: None,
        }
    }

    /// Whether this is the lone agent of an unorchestrated run.
    ///
    /// Several payload variants are emitted by both modes, so the projection
    /// that turns an event into a frame reads this rather than the variant.
    /// An orchestration run names its coordinator-owned calls
    /// [`CONVERSATION_AGENT_ID`] too, so the parent is what separates them.
    pub fn is_single_agent(&self) -> bool {
        self.agent_id == CONVERSATION_AGENT_ID && self.parent_agent_id.is_none()
    }

    /// A worker, naming the agent above it in the hierarchy.
    pub fn worker(
        id: impl Into<String>,
        name: Option<String>,
        parent_id: impl Into<String>,
    ) -> Self {
        Self {
            agent_id: id.into(),
            agent_name: name,
            parent_agent_id: Some(parent_id.into()),
        }
    }

    /// An agent of an orchestrated run, with the coordinator as its parent.
    pub fn orchestrated(id: impl Into<String>) -> Self {
        Self::worker(id, None, COORDINATOR_AGENT_ID)
    }
}

/// Correlation context for OTEL/Phoenix tracing and session grouping.
///
/// All Aura events include this context to enable:
/// - Session grouping: All events in a conversation share `session_id`
/// - Trace correlation: Link SSE events to Phoenix/OTEL traces via `trace_id`
#[derive(Clone, Debug, Serialize, Deserialize, Default)]
pub struct CorrelationContext {
    /// Chat session ID (from request handler or X-Chat-Session-Id header)
    pub session_id: String,
    /// OTEL trace ID (from tracing::Span) for Phoenix correlation
    #[serde(skip_serializing_if = "Option::is_none")]
    pub trace_id: Option<String>,
}

impl CorrelationContext {
    /// Create correlation context with explicit values (for testing or custom setups)
    pub fn new(session_id: impl Into<String>, trace_id: Option<String>) -> Self {
        Self {
            session_id: session_id.into(),
            trace_id,
        }
    }
}

/// Marker the `aura` crate prepends to an HTTP status when an MCP transport
/// fails (e.g. `"server returned HTTP 404 Not Found"`), surfaced in
/// [`McpServerStatus::reason`].
///
/// Defined here, in the shared wire crate, so the producer (`aura`'s transport
/// layer) and consumers (the CLI, which condenses the reason for display) match
/// on a single source of truth rather than duplicated literals. Note the
/// trailing space — callers format `"{HTTP_STATUS_MARKER}{status}"`.
pub const HTTP_STATUS_MARKER: &str = "server returned HTTP ";

/// Connection status of a single configured MCP server.
///
/// Wire projection of the aura crate's `ConnectionStatus`/`ServerInfo`. Kept as
/// plain primitives so this lightweight crate stays free of agent/MCP deps.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct McpServerStatus {
    /// Configured server name (e.g. "pagerduty").
    pub server_name: String,
    /// Transport kind: "http_streamable", "sse", or "stdio".
    pub transport: String,
    /// Connection outcome: "connected", "failed", or "not_attempted".
    pub status: String,
    /// Number of tools discovered (0 for failed or genuinely empty servers).
    pub tools_count: usize,
    /// Failure reason when `status == "failed"`; omitted otherwise.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
}

/// One orchestration worker row suitable for client display.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct WorkerOverview {
    pub name: String,
    pub description: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
}

/// Behavior hints for one MCP tool.
///
/// Mirrors `ToolAnnotations` from the MCP 2026-07-28 specification, declared
/// locally so this crate keeps its serde-only dependency set. Field names
/// serialize in the spec's camelCase (`readOnlyHint`), unlike the snake_case
/// used elsewhere in this crate.
#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct McpToolAnnotations {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub read_only_hint: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub destructive_hint: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub idempotent_hint: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub open_world_hint: Option<bool>,
}

/// One MCP tool as exposed to the agent.
///
/// Mirrors `Tool` from the MCP 2026-07-28 specification, minus `icons`
/// (display metadata with no bearing on capability introspection), declared
/// locally so this crate keeps its serde-only dependency set. Field names
/// serialize in the spec's camelCase (`inputSchema`), unlike the snake_case
/// used elsewhere in this crate.
///
/// The spec requires `inputSchema`; it is optional here only so the same type
/// can carry a reduced summary projection.
#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct McpToolOverview {
    pub name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub input_schema: Option<serde_json::Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub output_schema: Option<serde_json::Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub annotations: Option<McpToolAnnotations>,
    #[serde(rename = "_meta", default, skip_serializing_if = "Option::is_none")]
    pub meta: Option<serde_json::Value>,
}

/// Credential-free view of one configured MCP server for `GET /aura/info`,
/// tagged by `transport` to mirror the `[mcp.servers.<name>]` config.
///
/// `tools` is the server's discovered tool list.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
#[serde(tag = "transport", rename_all = "snake_case")]
#[non_exhaustive]
pub enum McpServerOverview {
    Stdio {
        /// Executable basename only — never the full command line.
        command: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        description: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        tools: Option<Vec<McpToolOverview>>,
    },
    HttpStreamable {
        url: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        description: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        tools: Option<Vec<McpToolOverview>>,
    },
    Sse {
        url: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        description: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        tools: Option<Vec<McpToolOverview>>,
    },
    /// A value this version of the crate does not know.
    #[serde(other, skip_serializing)]
    Unknown,
}

/// One agent entry in the `GET /aura/info` response.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct AgentInfo {
    /// Agent identifier — matches the `id` field in `/v1/models` (alias or name).
    pub id: String,
    /// Stable per-instance UUID derived from agent config and host identity.
    ///
    /// Absent when the response comes from a server that predates this field.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub instance_id: Option<String>,
    /// Short human-readable summary of what the agent does.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    /// LLM model name (e.g., "gpt-4o").
    pub model: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub workers: Vec<WorkerOverview>,
    /// Configured MCP servers keyed by name — the config view, no connection state.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mcp_servers: Option<BTreeMap<String, McpServerOverview>>,
    /// Tools the server itself executes for the agent, beside its MCP tools.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub tools: Vec<NativeToolOverview>,
}

/// One tool the server itself executes for an agent.
#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct NativeToolOverview {
    pub name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
}

/// Response body for `GET /aura/info`.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct ServerInfo {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub default_agent: Option<String>,
    pub agents: Vec<AgentInfo>,
}

/// Worker phase for multi-agent orchestration.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WorkerPhase {
    /// Worker is planning its approach
    Planning,
    /// Worker is executing tools
    Executing,
    /// Worker is analyzing results
    Analyzing,
    /// A value this version of the crate does not know.
    #[serde(other, skip_serializing)]
    Unknown,
}

/// Aura-specific streaming events sent via SSE `event:` field.
///
/// Derives both `Serialize` (for producing SSE on the server) and
/// `Deserialize` (for parsing SSE on the client).
///
/// The `#[serde(untagged)]` attribute means the event type is determined
/// by the SSE `event:` field, not by a JSON discriminator. When deserializing,
/// serde tries each variant in declaration order — variant ordering matters.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(untagged)]
pub enum AuraStreamEvent {
    /// Emitted at stream start with model and context limit information.
    /// UI can use this for context window percentage calculation.
    SessionInfo {
        /// The model name (e.g., "gpt-4o", "claude-3-opus")
        model: String,
        /// Context limit for this model (in tokens), if known
        #[serde(skip_serializing_if = "Option::is_none")]
        model_context_limit: Option<u64>,
        #[serde(flatten)]
        correlation: CorrelationContext,
    },
    /// Emitted at stream start when skill invocations recorded in prior turns
    /// of this session were re-inserted into the conversation context.
    ///
    /// `skills` holds one human-readable label per rehydrated invocation. Its
    /// unique required `skills` field keeps `#[serde(untagged)]`
    /// deserialization unambiguous.
    SkillsRehydrated {
        skills: Vec<String>,
        #[serde(flatten)]
        correlation: CorrelationContext,
    },
    /// Emitted when the LLM decides to call a tool (immediate UI feedback).
    /// This is sent as soon as we know a tool will be called, before MCP execution.
    ToolRequested {
        tool_id: String,
        tool_name: String,
        arguments: serde_json::Value,
        #[serde(flatten)]
        agent: EmittingAgent,
        #[serde(flatten)]
        correlation: CorrelationContext,
    },
    /// Emitted when a tool call completes (success or failure).
    ///
    /// Note: Must be ordered BEFORE `ToolStart` in this enum because
    /// `#[serde(untagged)]` tries variants in declaration order. `ToolStart`
    /// has fewer required fields and would match `ToolComplete` JSON prematurely.
    ToolComplete {
        tool_id: String,
        tool_name: String,
        duration_ms: u64,
        success: bool,
        /// The actual tool result content (for success) or error message (for failure)
        #[serde(skip_serializing_if = "Option::is_none")]
        result: Option<String>,
        #[serde(skip_serializing_if = "Option::is_none")]
        error: Option<String>,
        #[serde(flatten)]
        agent: EmittingAgent,
        #[serde(flatten)]
        correlation: CorrelationContext,
    },
    /// Emitted when MCP tool execution actually begins.
    /// Contains progress_token for correlating with aura.progress events.
    ToolStart {
        tool_id: String,
        tool_name: String,
        /// Progress token for correlating with aura.progress events from MCP server
        #[serde(skip_serializing_if = "Option::is_none")]
        progress_token: Option<ProgressToken>,
        #[serde(flatten)]
        agent: EmittingAgent,
        #[serde(flatten)]
        correlation: CorrelationContext,
    },
    /// Emitted for LLM reasoning content (Anthropic extended thinking).
    Reasoning {
        content: String,
        #[serde(flatten)]
        agent: EmittingAgent,
        #[serde(flatten)]
        correlation: CorrelationContext,
    },
    /// Emitted for initialization/discovery progress updates.
    /// Contains progress_token for correlating with the aura.tool_start event.
    Progress {
        message: String,
        phase: String,
        #[serde(skip_serializing_if = "Option::is_none")]
        percent: Option<u8>,
        /// Token linking this progress to the tool that generated it (from aura.tool_start)
        #[serde(skip_serializing_if = "Option::is_none")]
        progress_token: Option<ProgressToken>,
        #[serde(flatten)]
        agent: EmittingAgent,
        #[serde(flatten)]
        correlation: CorrelationContext,
    },
    /// Emitted for multi-agent worker phase transitions.
    WorkerPhase {
        phase: WorkerPhase,
        #[serde(skip_serializing_if = "Option::is_none")]
        task_id: Option<String>,
        #[serde(flatten)]
        agent: EmittingAgent,
        #[serde(flatten)]
        correlation: CorrelationContext,
    },
    /// Emitted when usage information becomes available, associating tools with usage snapshot.
    /// This is emitted from the `on_stream_completion_response_finish` hook.
    ///
    /// Note: Must be ordered BEFORE `Usage` in the enum because `#[serde(untagged)]`
    /// tries variants in order — `Usage` would match prematurely since it has a
    /// subset of `ToolUsage`'s fields. `tool_ids` acts as the discriminator.
    ToolUsage {
        /// Tool IDs completed since the last usage event
        tool_ids: Vec<String>,
        /// Prompt tokens (context size at this point)
        prompt_tokens: u64,
        /// Completion tokens generated
        completion_tokens: u64,
        /// Total tokens used
        total_tokens: u64,
        #[serde(flatten)]
        agent: EmittingAgent,
        #[serde(flatten)]
        correlation: CorrelationContext,
    },
    /// Emitted at stream end with final usage information.
    /// UI uses `prompt_tokens` to calculate context window percentage:
    /// `percentage = (prompt_tokens / model_context_limit) * 100`
    Usage {
        /// Prompt tokens (final context size for % calculation)
        prompt_tokens: u64,
        /// Completion tokens generated in final response
        completion_tokens: u64,
        /// Total tokens used
        total_tokens: u64,
        /// Prompt tokens served from the provider's prompt cache
        /// (a subset of `prompt_tokens`).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        cache_read_input_tokens: Option<u64>,
        /// Prompt tokens written to the provider's prompt cache
        /// (a subset of `prompt_tokens`).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        cache_creation_input_tokens: Option<u64>,
        #[serde(flatten)]
        correlation: CorrelationContext,
    },
    /// Emitted after an agent (single-agent or orchestration worker) completes
    /// with scratchpad activity. Reports how much raw tool output was diverted
    /// to disk vs extracted back into context.
    ScratchpadUsage {
        /// Tokens of raw tool output diverted to scratchpad by this agent.
        tokens_intercepted: usize,
        /// Tokens extracted from scratchpad back into context by this agent.
        tokens_extracted: usize,
        #[serde(flatten)]
        agent: EmittingAgent,
        #[serde(flatten)]
        correlation: CorrelationContext,
    },
    /// Per-agent context-window occupancy: the provider-reported input and
    /// output of that agent's final LLM turn.
    ContextUsage {
        /// Provider-reported input tokens of the agent's final turn.
        context_tokens: u64,
        /// Provider-reported output tokens of the agent's final turn.
        response_tokens: u64,
        /// Model context-window limit in tokens.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        context_window: Option<u64>,
        #[serde(flatten)]
        agent: EmittingAgent,
        #[serde(flatten)]
        correlation: CorrelationContext,
    },
    /// Emitted when a HITL approval request is raised.
    ApprovalRequested(ApprovalRequested),
    /// Emitted when a HITL approval is awaiting an attended decision.
    ApprovalPending(ApprovalPending),
    /// Emitted when a HITL approval reaches a terminal outcome.
    ApprovalCompleted(ApprovalCompleted),
    /// Emitted at stream start with the connection status of every configured
    /// MCP server. Lets clients distinguish between "server connected", "server has no tools"
    /// "server is configured but unavailable", (auth failure, connection refused), etc...
    ///
    /// Placed last in the enum: its unique required `servers` field keeps
    /// `#[serde(untagged)]` deserialization unambiguous regardless of order.
    McpStatus {
        servers: Vec<McpServerStatus>,
        #[serde(flatten)]
        correlation: CorrelationContext,
    },
}

impl AuraStreamEvent {
    /// Get the SSE event name for this event type.
    pub fn event_name(&self) -> &'static str {
        match self {
            Self::SessionInfo { .. } => event_names::SESSION_INFO,
            Self::SkillsRehydrated { .. } => event_names::SKILLS_REHYDRATED,
            Self::ToolRequested { .. } => event_names::TOOL_REQUESTED,
            Self::ToolStart { .. } => event_names::TOOL_START,
            Self::ToolComplete { .. } => event_names::TOOL_COMPLETE,
            Self::Reasoning { .. } => event_names::REASONING,
            Self::Progress { .. } => event_names::PROGRESS,
            Self::WorkerPhase { .. } => event_names::WORKER_PHASE,
            Self::ToolUsage { .. } => event_names::TOOL_USAGE,
            Self::Usage { .. } => event_names::USAGE,
            Self::ScratchpadUsage { .. } => event_names::SCRATCHPAD_USAGE,
            Self::ContextUsage { .. } => event_names::CONTEXT_USAGE,
            Self::ApprovalRequested(_) => event_names::APPROVAL_REQUESTED,
            Self::ApprovalPending(_) => event_names::APPROVAL_PENDING,
            Self::ApprovalCompleted(_) => event_names::APPROVAL_COMPLETED,
            Self::McpStatus { .. } => event_names::MCP_STATUS,
        }
    }

    /// Format this event as an SSE message with the event: field.
    pub fn format_sse(&self) -> String {
        format_named_sse(self.event_name(), self)
    }

    /// Create a ToolRequested event.
    pub fn tool_requested(
        tool_id: impl Into<String>,
        tool_name: impl Into<String>,
        arguments: serde_json::Value,
        agent: EmittingAgent,
        correlation: CorrelationContext,
    ) -> Self {
        Self::ToolRequested {
            tool_id: tool_id.into(),
            tool_name: tool_name.into(),
            arguments,
            agent,
            correlation,
        }
    }

    /// Create a ToolStart event.
    pub fn tool_start(
        tool_id: impl Into<String>,
        tool_name: impl Into<String>,
        progress_token: Option<ProgressToken>,
        agent: EmittingAgent,
        correlation: CorrelationContext,
    ) -> Self {
        Self::ToolStart {
            tool_id: tool_id.into(),
            tool_name: tool_name.into(),
            progress_token,
            agent,
            correlation,
        }
    }

    /// Create a ToolComplete event for successful execution.
    pub fn tool_complete_success(
        tool_id: impl Into<String>,
        tool_name: impl Into<String>,
        duration_ms: u64,
        result: impl Into<String>,
        agent: EmittingAgent,
        correlation: CorrelationContext,
    ) -> Self {
        Self::ToolComplete {
            tool_id: tool_id.into(),
            tool_name: tool_name.into(),
            duration_ms,
            success: true,
            result: Some(result.into()),
            error: None,
            agent,
            correlation,
        }
    }

    /// Create a ToolComplete event for failed execution.
    pub fn tool_complete_failure(
        tool_id: impl Into<String>,
        tool_name: impl Into<String>,
        duration_ms: u64,
        error: impl Into<String>,
        agent: EmittingAgent,
        correlation: CorrelationContext,
    ) -> Self {
        Self::ToolComplete {
            tool_id: tool_id.into(),
            tool_name: tool_name.into(),
            duration_ms,
            success: false,
            result: None,
            error: Some(error.into()),
            agent,
            correlation,
        }
    }

    /// Create a Reasoning event.
    pub fn reasoning(
        content: impl Into<String>,
        agent: EmittingAgent,
        correlation: CorrelationContext,
    ) -> Self {
        Self::Reasoning {
            content: content.into(),
            agent,
            correlation,
        }
    }

    /// Create a Progress event with optional progress_token for tool correlation.
    pub fn progress(
        message: impl Into<String>,
        phase: impl Into<String>,
        percent: Option<u8>,
        progress_token: Option<ProgressToken>,
        agent: EmittingAgent,
        correlation: CorrelationContext,
    ) -> Self {
        Self::Progress {
            message: message.into(),
            phase: phase.into(),
            percent,
            progress_token,
            agent,
            correlation,
        }
    }

    /// Create a SessionInfo event (emitted at stream start).
    pub fn session_info(
        model: impl Into<String>,
        model_context_limit: Option<u64>,
        correlation: CorrelationContext,
    ) -> Self {
        Self::SessionInfo {
            model: model.into(),
            model_context_limit,
            correlation,
        }
    }

    /// Create a SkillsRehydrated event (emitted at stream start).
    pub fn skills_rehydrated(skills: Vec<String>, correlation: CorrelationContext) -> Self {
        Self::SkillsRehydrated {
            skills,
            correlation,
        }
    }

    /// Create a ToolUsage event (emitted when usage becomes available).
    pub fn tool_usage(
        tool_ids: Vec<String>,
        prompt_tokens: u64,
        completion_tokens: u64,
        total_tokens: u64,
        agent: EmittingAgent,
        correlation: CorrelationContext,
    ) -> Self {
        Self::ToolUsage {
            tool_ids,
            prompt_tokens,
            completion_tokens,
            total_tokens,
            agent,
            correlation,
        }
    }

    /// Create a Usage event (emitted at stream end). `cache_usage` is the
    /// provider-reported prompt-cache split as `(read, creation)` tokens, if
    /// any.
    pub fn usage(
        prompt_tokens: u64,
        completion_tokens: u64,
        total_tokens: u64,
        cache_usage: Option<(u64, u64)>,
        correlation: CorrelationContext,
    ) -> Self {
        Self::Usage {
            prompt_tokens,
            completion_tokens,
            total_tokens,
            cache_read_input_tokens: cache_usage.map(|(read, _)| read),
            cache_creation_input_tokens: cache_usage.map(|(_, creation)| creation),
            correlation,
        }
    }

    /// Create an McpStatus event (emitted at stream start).
    pub fn mcp_status(servers: Vec<McpServerStatus>, correlation: CorrelationContext) -> Self {
        Self::McpStatus {
            servers,
            correlation,
        }
    }

    /// Create a ScratchpadUsage event.
    pub fn scratchpad_usage(
        tokens_intercepted: usize,
        tokens_extracted: usize,
        agent: EmittingAgent,
        correlation: CorrelationContext,
    ) -> Self {
        Self::ScratchpadUsage {
            tokens_intercepted,
            tokens_extracted,
            agent,
            correlation,
        }
    }

    /// Create a ContextUsage event (per-agent context-window occupancy).
    pub fn context_usage(
        context_tokens: u64,
        response_tokens: u64,
        context_window: Option<u64>,
        agent: EmittingAgent,
        correlation: CorrelationContext,
    ) -> Self {
        Self::ContextUsage {
            context_tokens,
            response_tokens,
            context_window,
            agent,
            correlation,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn percent_needs_a_total() {
        assert_eq!(Progress::ratio(50.0, 100.0).percent(), Some(50));
        assert_eq!(Progress::indeterminate(50.0).percent(), None);
    }

    /// A server reporting `0/0` has nothing left to do, so it reads as done
    /// rather than as a division by zero.
    #[test]
    fn a_zero_total_is_complete() {
        assert_eq!(Progress::ratio(0.0, 0.0).percent(), Some(100));
    }

    #[test]
    fn percent_is_capped_at_a_hundred() {
        assert_eq!(Progress::ratio(150.0, 100.0).percent(), Some(100));
    }

    /// Clients read these keys off the `agent` field of every event.
    #[test]
    fn an_emitting_agent_serializes_to_the_agent_keys_clients_read() {
        assert_eq!(
            serde_json::to_value(EmittingAgent::single_agent()).unwrap(),
            serde_json::json!({ "agent_id": "main" }),
        );
        assert_eq!(
            serde_json::to_value(EmittingAgent::worker(
                "log_worker",
                Some("Log Worker".to_string()),
                "coordinator",
            ))
            .unwrap(),
            serde_json::json!({
                "agent_id": "log_worker",
                "agent_name": "Log Worker",
                "parent_agent_id": "coordinator",
            }),
        );
    }

    /// An orchestrated agent named `main`, as the coordinator's own readings
    /// are, is not taken for a single agent, because it has a parent.
    #[test]
    fn an_orchestrated_agent_has_the_coordinator_as_its_parent() {
        let agent = EmittingAgent::orchestrated(CONVERSATION_AGENT_ID);
        assert_eq!(agent.parent_agent_id.as_deref(), Some(COORDINATOR_AGENT_ID));
        assert!(!agent.is_single_agent());
    }

    #[test]
    fn a_string_newtype_serializes_as_its_bare_string() {
        let json = serde_json::to_value(ToolCallId::new("call_abc")).unwrap();
        assert_eq!(json, serde_json::json!("call_abc"));
        assert_eq!(
            serde_json::from_value::<ToolCallId>(json).unwrap(),
            "call_abc"
        );
    }

    /// `TokenUsage` flattens into the event variants that carry it, so the
    /// grouping stays invisible on the wire.
    #[test]
    fn token_usage_flattens_to_bare_counts() {
        #[derive(Serialize)]
        struct Carrier {
            #[serde(flatten)]
            usage: TokenUsage,
        }

        let json = serde_json::to_value(Carrier {
            usage: TokenUsage {
                prompt_tokens: TokenCount::new(10),
                completion_tokens: TokenCount::new(5),
                total_tokens: TokenCount::new(15),
            },
        })
        .unwrap();

        assert_eq!(
            json,
            serde_json::json!({
                "prompt_tokens": 10,
                "completion_tokens": 5,
                "total_tokens": 15
            })
        );
    }

    #[test]
    fn agent_info_mcp_servers_backward_compatible() {
        // An older server omits the field entirely → None, and None serializes
        // back to an absent field (never `"mcp_servers": null`).
        let old: ServerInfo = serde_json::from_value(serde_json::json!({
            "default_agent": "orch",
            "agents": [{
                "id": "orch",
                "model": "gpt-4o"
            }]
        }))
        .unwrap();
        let unknown = &old.agents[0];
        assert_eq!(unknown.mcp_servers, None);
        assert_eq!(unknown.description, None);
        let serialized = serde_json::to_value(unknown).unwrap();
        assert!(serialized.get("mcp_servers").is_none());
        assert!(serialized.get("description").is_none());

        // A populated config view round-trips through the standard keyed-map
        // shape; `description` is omitted when absent.
        let mut servers = BTreeMap::new();
        servers.insert(
            "logs".to_string(),
            McpServerOverview::HttpStreamable {
                url: "https://logs.example.com/mcp".to_string(),
                description: Some("Search logs.".to_string()),
                tools: None,
            },
        );
        servers.insert(
            "fs".to_string(),
            McpServerOverview::Stdio {
                command: "fs-server".to_string(),
                description: None,
                tools: None,
            },
        );
        let mut known = unknown.clone();
        known.mcp_servers = Some(servers);

        let json = serde_json::to_value(&known).unwrap();
        assert_eq!(
            json["mcp_servers"]["logs"],
            serde_json::json!({
                "transport": "http_streamable",
                "url": "https://logs.example.com/mcp",
                "description": "Search logs."
            })
        );
        assert_eq!(
            json["mcp_servers"]["fs"],
            serde_json::json!({
                "transport": "stdio",
                "command": "fs-server"
            })
        );
        assert_eq!(serde_json::from_value::<AgentInfo>(json).unwrap(), known);

        // An empty map is distinct from omission on the wire: it serializes as
        // `{}` (known-zero), not an absent field (unknown).
        let mut empty = unknown.clone();
        empty.mcp_servers = Some(BTreeMap::new());
        assert_eq!(
            serde_json::to_value(&empty).unwrap()["mcp_servers"],
            serde_json::json!({})
        );
    }

    fn sample_tool() -> McpToolOverview {
        McpToolOverview {
            name: "list_incidents".to_string(),
            title: Some("List Incidents".to_string()),
            description: Some("List open incidents".to_string()),
            input_schema: Some(serde_json::json!({
                "type": "object",
                "properties": { "limit": { "type": "integer" } }
            })),
            output_schema: Some(serde_json::json!({ "type": "object" })),
            annotations: Some(McpToolAnnotations {
                read_only_hint: Some(true),
                destructive_hint: Some(false),
                ..McpToolAnnotations::default()
            }),
            meta: Some(serde_json::json!({ "vendor/tier": "gold" })),
        }
    }

    /// Tools go on the wire in the MCP spec's own camelCase, so a consumer
    /// written against the spec can read them without translation.
    #[test]
    fn mcp_tool_overview_uses_spec_field_names() {
        let json = serde_json::to_value(sample_tool()).unwrap();
        assert_eq!(
            json,
            serde_json::json!({
                "name": "list_incidents",
                "title": "List Incidents",
                "description": "List open incidents",
                "inputSchema": {
                    "type": "object",
                    "properties": { "limit": { "type": "integer" } }
                },
                "outputSchema": { "type": "object" },
                "annotations": { "readOnlyHint": true, "destructiveHint": false },
                "_meta": { "vendor/tier": "gold" }
            })
        );
        assert_eq!(
            serde_json::from_value::<McpToolOverview>(json).unwrap(),
            sample_tool()
        );
    }

    /// The summary projection drops every field the spec marks optional; the
    /// spec-required `name` survives regardless.
    #[test]
    fn mcp_tool_overview_summary_keeps_only_name_and_description() {
        let summary = McpToolOverview {
            name: "list_incidents".to_string(),
            description: Some("List open incidents".to_string()),
            ..McpToolOverview::default()
        };
        assert_eq!(
            serde_json::to_value(summary).unwrap(),
            serde_json::json!({
                "name": "list_incidents",
                "description": "List open incidents"
            })
        );
    }

    #[test]
    fn mcp_server_overview_round_trips_discovered_tools() {
        let server = McpServerOverview::HttpStreamable {
            url: "https://mcp.example.com".to_string(),
            description: None,
            tools: Some(vec![sample_tool()]),
        };
        let json = serde_json::to_value(&server).unwrap();
        assert_eq!(json["transport"], "http_streamable");
        assert_eq!(json["tools"][0]["name"], "list_incidents");
        assert_eq!(
            serde_json::from_value::<McpServerOverview>(json).unwrap(),
            server
        );

        // A server that reported no tools is distinct from one carrying none:
        // `[]` on the wire versus an absent field.
        let known_empty = McpServerOverview::Sse {
            url: "https://mcp.example.com".to_string(),
            description: None,
            tools: Some(Vec::new()),
        };
        assert_eq!(
            serde_json::to_value(&known_empty).unwrap()["tools"],
            serde_json::json!([])
        );
        assert!(serde_json::to_value(McpServerOverview::Stdio {
            command: "fs-server".to_string(),
            description: None,
            tools: None,
        })
        .unwrap()
        .get("tools")
        .is_none());
    }

    /// A peer that predates the field still deserializes.
    #[test]
    fn mcp_server_overview_without_tools_deserializes() {
        let server: McpServerOverview = serde_json::from_value(serde_json::json!({
            "transport": "stdio",
            "command": "fs-server"
        }))
        .unwrap();
        assert_eq!(
            server,
            McpServerOverview::Stdio {
                command: "fs-server".to_string(),
                description: None,
                tools: None,
            }
        );
    }

    /// A transport added by a newer server keeps the `/aura/info` response
    /// around it, so an older reader does not lose every agent's overview.
    #[test]
    fn an_unknown_mcp_transport_reads_as_unknown_and_keeps_the_server_info() {
        let info: ServerInfo = serde_json::from_value(serde_json::json!({
            "agents": [{
                "id": "ops",
                "model": "gpt-4o",
                "mcp_servers": {
                    "future": {
                        "transport": "websocket",
                        "url": "wss://mcp.example.com",
                        "tools": [{"name": "list_incidents"}]
                    },
                    "local": {"transport": "stdio", "command": "fs-server"}
                }
            }]
        }))
        .expect("an unknown transport should not fail the response");

        let servers = info.agents[0].mcp_servers.as_ref().unwrap();
        assert_eq!(servers["future"], McpServerOverview::Unknown);
        assert_eq!(
            servers["local"],
            McpServerOverview::Stdio {
                command: "fs-server".to_string(),
                description: None,
                tools: None,
            }
        );
        assert!(serde_json::to_value(&servers["future"]).is_err());
    }

    #[test]
    fn tool_complete_roundtrip() {
        let event = AuraStreamEvent::tool_complete_success(
            "call_1",
            "Shell",
            1500,
            "output",
            EmittingAgent::single_agent(),
            CorrelationContext::new("s1", None),
        );
        let json = serde_json::to_string(&event).unwrap();
        eprintln!("JSON: {}", json);
        let parsed: AuraStreamEvent = serde_json::from_str(&json).unwrap();
        match parsed {
            AuraStreamEvent::ToolComplete {
                tool_name,
                duration_ms,
                ..
            } => {
                assert_eq!(tool_name, "Shell");
                assert_eq!(duration_ms, 1500);
            }
            other => panic!("expected ToolComplete, got {:?}", other),
        }
    }

    #[test]
    fn usage_roundtrip() {
        let event = AuraStreamEvent::usage(100, 50, 150, None, CorrelationContext::new("s1", None));
        let json = serde_json::to_string(&event).unwrap();
        assert!(
            !json.contains("cache_read_input_tokens"),
            "absent cache usage must not serialize"
        );
        let parsed: AuraStreamEvent = serde_json::from_str(&json).unwrap();
        match parsed {
            AuraStreamEvent::Usage {
                prompt_tokens,
                completion_tokens,
                cache_read_input_tokens,
                ..
            } => {
                assert_eq!(prompt_tokens, 100);
                assert_eq!(completion_tokens, 50);
                assert_eq!(cache_read_input_tokens, None);
            }
            other => panic!("expected Usage, got {:?}", other),
        }
    }

    #[test]
    fn usage_roundtrip_with_cache() {
        let event = AuraStreamEvent::usage(
            100,
            50,
            150,
            Some((80, 20)),
            CorrelationContext::new("s1", None),
        );
        let json = serde_json::to_string(&event).unwrap();
        let parsed: AuraStreamEvent = serde_json::from_str(&json).unwrap();
        match parsed {
            AuraStreamEvent::Usage {
                prompt_tokens,
                cache_read_input_tokens,
                cache_creation_input_tokens,
                ..
            } => {
                assert_eq!(prompt_tokens, 100);
                assert_eq!(cache_read_input_tokens, Some(80));
                assert_eq!(cache_creation_input_tokens, Some(20));
            }
            other => panic!("expected Usage, got {:?}", other),
        }
    }

    #[test]
    fn context_usage_roundtrip_and_event_name() {
        let event = AuraStreamEvent::context_usage(
            12_000,
            340,
            Some(200_000),
            EmittingAgent::worker("log-analyst", None, "orchestrator"),
            CorrelationContext::new("s1", None),
        );
        assert_eq!(event.event_name(), "aura.context_usage");
        let json = serde_json::to_string(&event).unwrap();
        let parsed: AuraStreamEvent = serde_json::from_str(&json).unwrap();
        match parsed {
            AuraStreamEvent::ContextUsage {
                context_tokens,
                response_tokens,
                context_window,
                agent,
                ..
            } => {
                assert_eq!(context_tokens, 12_000);
                assert_eq!(response_tokens, 340);
                assert_eq!(context_window, Some(200_000));
                assert_eq!(agent.agent_id, "log-analyst");
            }
            other => panic!("expected ContextUsage, got {:?}", other),
        }
    }

    #[test]
    fn mcp_status_roundtrip_and_event_name() {
        let event = AuraStreamEvent::mcp_status(
            vec![
                McpServerStatus {
                    server_name: "pagerduty".to_string(),
                    transport: "http_streamable".to_string(),
                    status: "failed".to_string(),
                    tools_count: 0,
                    reason: Some("authentication failed (401 Unauthorized)".to_string()),
                },
                McpServerStatus {
                    server_name: "mezmo".to_string(),
                    transport: "http_streamable".to_string(),
                    status: "connected".to_string(),
                    tools_count: 7,
                    reason: None,
                },
            ],
            CorrelationContext::new("s1", None),
        );
        assert_eq!(event.event_name(), "aura.mcp_status");

        let sse = event.format_sse();
        assert!(sse.starts_with("event: aura.mcp_status\n"));
        // A connected server omits the reason field entirely.
        assert!(sse.contains("\"status\":\"connected\""));
        assert!(sse.contains("\"reason\":\"authentication failed (401 Unauthorized)\""));

        let json = serde_json::to_string(&event).unwrap();
        let parsed: AuraStreamEvent = serde_json::from_str(&json).unwrap();
        match parsed {
            AuraStreamEvent::McpStatus { servers, .. } => {
                assert_eq!(servers.len(), 2);
                assert_eq!(servers[0].server_name, "pagerduty");
                assert_eq!(servers[0].status, "failed");
                assert_eq!(servers[1].tools_count, 7);
                assert_eq!(servers[1].reason, None);
            }
            other => panic!("expected McpStatus, got {:?}", other),
        }
    }

    #[test]
    fn tool_requested_roundtrip() {
        let event = AuraStreamEvent::tool_requested(
            "call_1",
            "Shell",
            serde_json::json!({"cmd": "ls"}),
            EmittingAgent::single_agent(),
            CorrelationContext::new("s1", None),
        );
        let json = serde_json::to_string(&event).unwrap();
        let parsed: AuraStreamEvent = serde_json::from_str(&json).unwrap();
        match parsed {
            AuraStreamEvent::ToolRequested { tool_name, .. } => assert_eq!(tool_name, "Shell"),
            other => panic!("expected ToolRequested, got {:?}", other),
        }
    }

    /// Each approval event a newer producer extends keeps its identity, so an
    /// older reader can still show it, and refuses to serialize back.
    #[test]
    fn unknown_approval_kinds_read_as_unknown_and_keep_the_event() {
        let requested: ApprovalRequested = serde_json::from_value(serde_json::json!({
            "decision_id": "d-1",
            "tool_name": "deploy",
            "origin": {"kind": "policy_engine", "rule": "r1"},
            "scope": {"kind": "subagent", "depth": 2},
        }))
        .expect("an unknown origin or scope should not fail approval_requested");
        assert_eq!(requested.decision_id, "d-1");
        assert!(matches!(requested.origin, ApprovalOriginWire::Unknown));
        assert!(matches!(requested.scope, AgentScopeWire::Unknown));
        assert!(serde_json::to_value(&requested).is_err());

        let pending: ApprovalPending = serde_json::from_value(serde_json::json!({
            "decision_id": "d-1",
            "tool_name": "deploy",
            "arguments": {},
            "origin": {"kind": "policy_engine"},
            "scope": {"kind": "subagent"},
            "expires_at": "2026-11-04T00:00:00Z",
        }))
        .expect("an unknown origin or scope should not fail approval_pending");
        assert!(matches!(pending.origin, ApprovalOriginWire::Unknown));
        assert!(matches!(pending.scope, AgentScopeWire::Unknown));
        assert!(serde_json::to_value(&pending).is_err());

        let completed: ApprovalCompleted = serde_json::from_value(serde_json::json!({
            "decision_id": "d-1",
            "outcome": {"kind": "deferred", "until": "later"},
            "duration_ms": 7,
            "scope": {"kind": "coordinator", "run_id": "r1"},
        }))
        .expect("an unknown outcome should not fail approval_completed");
        assert!(matches!(completed.outcome, ApprovalOutcomeWire::Unknown));
        assert!(serde_json::to_value(&completed).is_err());
    }

    #[test]
    fn an_unknown_cancel_reason_keeps_the_cancelled_outcome() {
        let outcome: ApprovalOutcomeWire = serde_json::from_value(serde_json::json!({
            "kind": "cancelled",
            "reason": "policy_revoked",
        }))
        .expect("an unknown cancel reason should not fail the outcome");
        assert!(matches!(
            outcome,
            ApprovalOutcomeWire::Cancelled {
                reason: CancelReasonWire::Unknown
            }
        ));
        assert!(serde_json::to_value(&outcome).is_err());
    }

    #[test]
    fn a_decision_without_a_reason_or_items_is_only_its_verdict() {
        let approved = ApprovalDecisionWire {
            approved: true,
            reason: None,
            decisions: None,
        };
        assert_eq!(
            serde_json::to_string(&approved).unwrap(),
            r#"{"approved":true}"#
        );
        let denied = ApprovalDecisionWire {
            approved: false,
            reason: Some("not on prod".into()),
            decisions: None,
        };
        let read: ApprovalDecisionWire =
            serde_json::from_str(&serde_json::to_string(&denied).unwrap()).unwrap();
        assert!(!read.approved);
        assert_eq!(read.reason.as_deref(), Some("not on prod"));
        assert!(
            serde_json::from_str::<ApprovalDecisionWire>(r#"{"approved":true,"extra":1}"#).is_err(),
            "a field the body does not have is refused"
        );
    }

    #[test]
    fn approval_completed_error_roundtrip_and_event_name() {
        let event = AuraStreamEvent::ApprovalCompleted(ApprovalCompleted {
            decision_id: "019edead-beef-7000-8000-000000000001".to_string(),
            outcome: ApprovalOutcomeWire::Errored {
                message: "approval webhook returned status 500".to_string(),
            },
            duration_ms: 42,
            scope: AgentScopeWire::Worker {
                run_id: "019edead-beef-7000-8000-000000000002".to_string(),
                task_id: 3,
                worker: Some("ops".to_string()),
                session_id: None,
            },
        });

        assert_eq!(event.event_name(), "aura.approval_completed");
        let sse = event.format_sse();
        assert!(sse.starts_with("event: aura.approval_completed\n"));
        assert!(sse.contains("\"kind\":\"errored\""));

        let json = serde_json::to_string(&event).unwrap();
        let parsed: AuraStreamEvent = serde_json::from_str(&json).unwrap();
        match parsed {
            AuraStreamEvent::ApprovalCompleted(completed) => {
                assert_eq!(
                    completed.decision_id,
                    "019edead-beef-7000-8000-000000000001"
                );
                assert_eq!(completed.duration_ms, 42);
                assert!(matches!(
                    completed.outcome,
                    ApprovalOutcomeWire::Errored { .. }
                ));
            }
            other => panic!("expected ApprovalCompleted, got {:?}", other),
        }
    }

    /// A session's sequence starts at 1, so a zero is refused rather than
    /// read as an event before the first.
    #[test]
    fn a_zero_sequence_number_is_refused() {
        assert_eq!(SequenceNumber::try_from(0), Err(ZeroSequenceNumber));
        assert!(serde_json::from_value::<SequenceNumber>(serde_json::json!(0)).is_err());
        assert_eq!(
            serde_json::from_value::<SequenceNumber>(serde_json::json!(1)).unwrap(),
            SequenceNumber::FIRST
        );
    }

    /// Dense numbering is what lets a consumer tell a missed event from a
    /// quiet stream: the next number is always exactly one more.
    #[test]
    fn sequence_numbers_are_dense() {
        let first = SequenceNumber::FIRST;
        assert_eq!(first.get(), 1);

        let second = first.next();
        assert!(second.follows(first));
        assert!(!second.next().follows(first), "a skipped number is a gap");
        assert!(!first.follows(second), "order matters");
        assert!(!first.follows(first), "a repeat is not a successor");
    }

    #[test]
    fn the_maximum_sequence_stays_nonzero_and_preserves_its_wire_format() {
        let maximum = SequenceNumber::try_from(u64::MAX).unwrap();
        assert_eq!(maximum.get(), u64::MAX);
        assert_eq!(maximum.next(), maximum);
        assert_eq!(u64::from(maximum), u64::MAX);
        assert_eq!(
            serde_json::to_value(maximum).unwrap(),
            serde_json::json!(u64::MAX)
        );
        assert_eq!(
            serde_json::from_value::<SequenceNumber>(serde_json::json!(u64::MAX)).unwrap(),
            maximum
        );
    }

    #[test]
    fn a_sequence_number_serializes_as_a_bare_integer() {
        let json = serde_json::to_value(SequenceNumber::FIRST.next()).unwrap();
        assert_eq!(json, serde_json::json!(2));
        assert_eq!(
            serde_json::from_value::<SequenceNumber>(json).unwrap(),
            SequenceNumber::try_from(2).unwrap()
        );
    }

    #[test]
    fn a_timestamp_is_unix_milliseconds() {
        let at = Timestamp::from_unix_millis(1_700_000_000_000);
        assert_eq!(
            serde_json::to_value(at).unwrap(),
            serde_json::json!(1_700_000_000_000_u64)
        );
        assert_eq!(at.unix_millis(), 1_700_000_000_000);

        let now = Timestamp::now();
        assert!(
            now > at,
            "now ({now}) should be after November 2023 ({at}) on any sane clock"
        );
    }

    /// Both string newtype macros share one surface, so a non-empty id
    /// compares against every string type a plain one does.
    #[test]
    fn a_nonempty_id_has_the_same_surface_as_a_plain_one() {
        let plain = ToolName::new("s");
        let nonempty = run::ObserverId::new("s").unwrap();
        assert_eq!(plain, "s");
        assert_eq!(nonempty, "s");
        assert_eq!(plain, String::from("s"));
        assert_eq!(nonempty, String::from("s"));
        assert_eq!(nonempty.as_str(), plain.as_str());
        assert_eq!(nonempty.to_string(), plain.into_string());
    }

    fn session_id(id: &str) -> SessionId {
        SessionId::new(id).expect("a session id")
    }

    /// The id `SessionId::from_name` gives for the given name.
    fn id_for(name: &str) -> String {
        SessionId::from_name(session_id(name)).into()
    }

    /// Whether the given id is `cs_` and 32 lowercase hex digits.
    fn is_in_the_minted_form(id: &str) -> bool {
        id.strip_prefix("cs_").is_some_and(|digits| {
            digits.len() == 32
                && digits
                    .bytes()
                    .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
        })
    }

    #[test]
    fn a_minted_id_is_cs_and_32_lowercase_hex_digits_and_each_is_new() {
        let first = SessionId::mint();
        let second = SessionId::mint();
        assert_ne!(first, second);
        for id in [&first, &second] {
            assert!(is_in_the_minted_form(id.as_str()), "{id}");
        }
    }

    #[test]
    fn a_minted_id_is_itself_as_a_name() {
        let minted = SessionId::mint();
        assert_eq!(SessionId::from_name(minted.clone()), minted);
    }

    /// Each row is a name and the id it turns into.
    #[test]
    fn a_name_that_is_an_id_or_its_digits_stands_for_that_id_in_lower_case() {
        for (name, id) in [
            (
                "cs_0123456789abcdef0123456789abcdef",
                "cs_0123456789abcdef0123456789abcdef",
            ),
            (
                "CS_0123456789ABCDEF0123456789abcdef",
                "cs_0123456789abcdef0123456789abcdef",
            ),
            (
                "cs_0123456789AbCdEf0123456789aBcDeF",
                "cs_0123456789abcdef0123456789abcdef",
            ),
            (
                "0123456789ABCDEF0123456789ABCDEF",
                "cs_0123456789abcdef0123456789abcdef",
            ),
            (
                "0123456789abcdef0123456789abcdef",
                "cs_0123456789abcdef0123456789abcdef",
            ),
            (
                "01234567-89ab-cdef-0123-456789abcdef",
                "cs_0123456789abcdef0123456789abcdef",
            ),
            (
                "01234567-89AB-CDEF-0123-456789ABCDEF",
                "cs_0123456789abcdef0123456789abcdef",
            ),
        ] {
            assert_eq!(id_for(name), id, "{name}");
        }
    }

    /// The expected id for `foobar` was worked out by hand, not with this
    /// code. If the namespace or the hashing changes, every hashed name
    /// would point at a different session, and this test catches that.
    #[test]
    fn other_text_is_hashed_with_its_ascii_letters_in_lower_case() {
        assert_eq!(id_for("foobar"), "cs_4687a6a039fb57c4bb29818011c25f6c");
        assert_eq!(id_for("Foobar"), id_for("foobar"));
        assert_eq!(id_for("FOOBAR"), id_for("foobar"));
        assert_eq!(id_for("foobar"), id_for("foobar"));
        assert_ne!(id_for("nightly-report"), id_for("foobar"));
        assert!(is_in_the_minted_form(&id_for("nightly-report")));
    }

    #[test]
    fn only_ascii_letters_are_folded() {
        assert_ne!(id_for("É"), id_for("é"));
        assert_ne!(id_for("AΣ"), id_for("aσ"));
        for name in ["É", "é", "AΣ", "aσ"] {
            assert_eq!(id_for(name), id_for(name), "{name}");
            assert!(is_in_the_minted_form(&id_for(name)), "{name}");
        }
    }

    /// These are all hashed like plain text, and none is used as an id
    /// directly:
    ///
    /// - `cs_` followed by something other than 32 hex digits.
    /// - A UUID written any way but hyphenated or as 32 hex digits.
    /// - A hyphenated UUID with a hyphen out of place or a letter past `f`.
    /// - Text shaped like a lane's name.
    #[test]
    fn a_name_not_in_the_minted_form_is_hashed() {
        let id_from_the_uuid = "cs_0123456789abcdef0123456789abcdef";
        for name in [
            "{01234567-89ab-cdef-0123-456789abcdef}",
            "urn:uuid:01234567-89ab-cdef-0123-456789abcdef",
            "cs_01234567-89ab-cdef-0123-456789abcdef",
            "012345678-9ab-cdef-0123-456789abcdef",
            "01234567-89ab-cdef-0123-456789abcdeg",
        ] {
            assert_ne!(id_for(name), id_from_the_uuid, "{name}");
            assert!(is_in_the_minted_form(&id_for(name)), "{name}");
        }
        for name in [
            "cs_",
            "cs_0123456789abcdef0123456789abcde",
            "cs_0123456789abcdef0123456789abcdef0",
            "cs_0123456789abcdef0123456789abcdeg",
            "cs-0123456789abcdef0123456789abcdef",
            "0123456789abcdef0123456789abcde",
            "cs_0123456789abcdef0123456789abcdef:solo:0",
            "chat:solo:0",
        ] {
            let id = id_for(name);
            assert!(is_in_the_minted_form(&id), "{name}: {id}");
            assert_ne!(id, name.to_ascii_lowercase(), "{name}");
            assert_ne!(id, format!("cs_{}", name.to_ascii_lowercase()), "{name}");
        }
    }

    #[test]
    fn the_id_a_name_gives_stands_for_itself() {
        for name in [
            "foobar",
            "Foobar",
            "É",
            "aσ",
            "01234567-89ab-cdef-0123-456789abcdef",
            "0123456789ABCDEF0123456789ABCDEF",
            "CS_0123456789ABCDEF0123456789ABCDEF",
            "chat:solo:0",
        ] {
            let once = SessionId::from_name(session_id(name));
            let twice = SessionId::from_name(once.clone());
            assert_eq!(twice, once, "{name}");
        }
    }

    /// The expected id was worked out with Python's `uuid.uuid5`, not with
    /// this code. If the namespace or the hashing changes, every lane would
    /// point at a different session, and this test catches that.
    #[test]
    fn a_lane_name_is_hashed_as_given_into_the_lane_form() {
        let id = |name: &str| SessionId::from_lane_name(name).into_string();
        assert_eq!(id("chat-1:0"), "cl_5242bbcf4cc7518ba598e13acaec6fad");
        assert_eq!(id("chat-1:0"), id("chat-1:0"));
        assert_ne!(id("chat-1:1"), id("chat-1:0"));
        assert_ne!(id("Chat-1:0"), id("chat-1:0"));
        for name in ["chat-1:0", "Chat-1:0", "é:a%3Ab:3"] {
            let lane = id(name);
            let digits = lane.strip_prefix("cl_").expect("a lane id starts with cl_");
            assert!(is_in_the_minted_form(&format!("cs_{digits}")), "{name}");
            assert_ne!(lane, id_for(name), "{name}");
            assert_ne!(
                id_for(&lane),
                lane,
                "a start naming {lane} is not on the lane"
            );
        }
    }
}

// ---------------------------------------------------------------------------
// HITL approval SSE DTOs
// ---------------------------------------------------------------------------
//
// Serde-only wire mirrors for the HITL approval lifecycle. No behavior; the
// `aura` crate's `hitl::events` module is the single boundary that converts the
// domain types into these.

/// Why this approval was raised.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum ApprovalOriginWire {
    ConfigGate {
        matched_pattern: String,
        #[serde(default)]
        agent_name: String,
    },
    AgentRequested {
        reason: String,
        #[serde(default)]
        agent_name: String,
    },
    /// A value this version of the crate does not know.
    #[serde(other, skip_serializing)]
    Unknown,
}

/// Which agent surface is asking for approval.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum AgentScopeWire {
    Single {
        #[serde(skip_serializing_if = "Option::is_none")]
        session_id: Option<String>,
    },
    Worker {
        run_id: String,
        task_id: usize,
        #[serde(skip_serializing_if = "Option::is_none")]
        worker: Option<String>,
        #[serde(skip_serializing_if = "Option::is_none")]
        session_id: Option<String>,
    },
    Coordinator {
        run_id: String,
    },
    /// A value this version of the crate does not know.
    #[serde(other, skip_serializing)]
    Unknown,
}

/// The terminal outcome of an approval.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum ApprovalOutcomeWire {
    Approved,
    Denied {
        #[serde(skip_serializing_if = "Option::is_none")]
        reason: Option<String>,
    },
    TimedOut {
        waited_ms: u64,
    },
    Cancelled {
        reason: CancelReasonWire,
    },
    Errored {
        message: String,
    },
    /// A value this version of the crate does not know.
    #[serde(other, skip_serializing)]
    Unknown,
}

/// Why a pending approval was cancelled rather than decided or timed out.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CancelReasonWire {
    ClientDisconnected,
    Shutdown,
    SenderDropped,
    /// A value this version of the crate does not know.
    #[serde(other, skip_serializing)]
    Unknown,
}

/// `approval_requested`: an approval was raised (emitted on both routes).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ApprovalRequested {
    pub decision_id: String,
    pub tool_name: String,
    /// The MCP server (config key) `tool_name` came from.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tool_namespace: Option<String>,
    pub origin: ApprovalOriginWire,
    pub scope: AgentScopeWire,
}

/// `approval_pending`: the attended prompt; conversational route only.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ApprovalPending {
    pub decision_id: String,
    pub tool_name: String,
    /// The MCP server (config key) `tool_name` came from.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tool_namespace: Option<String>,
    pub arguments: serde_json::Value,
    pub origin: ApprovalOriginWire,
    pub scope: AgentScopeWire,
    /// RFC3339 instant after which the pending approval expires.
    pub expires_at: String,
}

/// `approval_completed`: terminal outcome (both routes; the outcome enum
/// includes timeout / cancelled, not just approve/deny).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ApprovalCompleted {
    pub decision_id: String,
    pub outcome: ApprovalOutcomeWire,
    pub duration_ms: u64,
    pub scope: AgentScopeWire,
}

/// Wire form of a single decision: the `{ "approved": bool, "reason": ... }`
/// body shared by the webhook response (Route A) and the decision ingress
/// (Route B, `POST /v1/approvals/{decision_id}`).
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ApprovalDecisionWire {
    pub approved: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    /// The receiver's verdict on each item of the request.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub decisions: Option<Vec<ItemDecisionWire>>,
}

/// Wire form of one item's verdict inside [`ApprovalDecisionWire::decisions`].
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ItemDecisionWire {
    /// The item's `id` as it was sent in the request.
    pub id: u64,
    pub approved: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
}
