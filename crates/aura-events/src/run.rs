//! A session's event stream: what its agents did and what happened to its runs.
//!
//! [`AgentEvent`] says what an agent did. It says nothing about the run it
//! belongs to — that it started, who is watching, that it finished or was
//! cancelled and why. A [`SessionEvent`] is the envelope that carries both, so
//! a projection reads one ordered sequence and never correlates two.
//!
//! # Agent, session, run
//!
//! An agent is a config entry. A session is a conversation's identity over
//! time, and the key its stream is ordered under. It runs one agent at a time,
//! and the agent can change from one run to the next; each run's `Started`
//! names the agent that ran. A run is one unit of work in a session: a prompt
//! or headless start, through every inference and tool turn, to one terminal
//! state. One stream per session means a conversation's whole history loads as
//! one stream rather than as a composition of runs, and a run boundary is a
//! position in it.
//!
//! # Correlation lives on the envelope
//!
//! The session and run ids that [`AgentEvent`] deliberately omits are here,
//! applied once by whatever owns the session rather than by every observer.
//! Every event names its session. An event names a run when it belongs to
//! one; an observer attaching to an idle session belongs to none.
//!
//! A run has one id, a [`RunId`] minted once when the run starts.
//!
//! # Sequence numbers are dense
//!
//! Every event of a session carries a [`SequenceNumber`], starting at
//! [`SequenceNumber::FIRST`] and increasing by exactly one per event across
//! all of the session's runs. A consumer that sees a gap knows it missed
//! something rather than silently reading a partial stream. The number is
//! minted in one place — by whatever appends to the session's stream — never
//! by a relay or projection.
//!
//! Order by `seq`, never by `at`. The [`Timestamp`] is wall-clock time, for
//! display. It is Unix milliseconds, a number, where other instants on the wire,
//! such as an approval's `expires_at`, are RFC 3339 strings: it is stamped on
//! every event, and a consumer only displays it.
//!
//! # Tags and formats
//!
//! The payload is adjacently tagged: `kind` names the half, and the event sits
//! under `event`, so no field of any event can collide with the envelope's tag.
//! A lifecycle event is internally tagged by `type`, as
//! [`AgentEventPayload`](crate::agent::AgentEventPayload) is, so a lifecycle
//! field named `type` would collide with the tag. So would a field named
//! `cause` in [`LifecycleEvent::Cancelled`] or
//! [`LifecycleEvent::StopRequested`], since [`CancelCause`] is flattened
//! into both and is tagged by `cause`. The roundtrip test over every variant
//! catches such a collision.
//!
//! A reader older than its producer meets variants it does not know. Every
//! tagged enum here reads any other tag as its `Unknown` variant, so the event
//! still parses and its `seq` still counts. [`SessionEventPayload`] is the
//! exception: serde cannot fall back on an adjacent tag that carries content,
//! and its two kinds are not expected to grow. An `Unknown` cannot be written
//! back, so a relay forwards the bytes it received, never a re-encoded event.
//!
//! Internal tagging and `#[serde(flatten)]` need a self-describing format.
//! These types round-trip through JSON or MessagePack, not `bincode` or
//! `postcard`, and a store that persists them inherits that.
//!
//! # Lifecycle beside activity
//!
//! [`AgentEventPayload::RunParked`](crate::agent::AgentEventPayload::RunParked)
//! is an agent event: the orchestrator emits it from inside the run with its
//! iteration state. [`LifecycleEvent::Parked`] is the run owner's
//! acknowledgement and carries the checkpoint reference. Both appear in the
//! stream; a projection decides which it surfaces.
//!
//! [`LifecycleEvent::Started`] carries the prompt, not the history. History
//! is the run's input, too large to replay to every late observer.

use std::borrow::Cow;
use std::collections::BTreeMap;
use std::time::Duration;

use serde::{Deserialize, Serialize};

use crate::agent::AgentEvent;
use crate::claim::ClaimTokenHash;
use crate::client_tools::ClientTool;
use crate::idempotency::IdempotencyKey;
use crate::instructions::RunInstructions;
use crate::mcp_servers::McpServerOfRun;
use crate::message_author::MessageAuthor;
use crate::webhooks::Webhook;
use crate::{
    nonempty_string_newtype, RunId, SequenceNumber, SessionEventId, SessionId, Timestamp,
    TokenUsage,
};

nonempty_string_newtype! {
    /// Identifier for one observer of a session, unique among its observers.
    ObserverId
}

nonempty_string_newtype! {
    /// Locates a parked run's checkpoint, as the park machinery names it.
    CheckpointRef
}

/// What an observer's subscription does to the live run's lifetime.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[non_exhaustive]
pub enum ObserverKind {
    /// Reads the stream without a claim on any run.
    Collecting,
    /// Holds the live run's right to continue.
    Claiming,
    /// A value this version of the crate does not know.
    #[serde(other, skip_serializing)]
    Unknown,
}

/// One observer of a session.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Observer {
    pub id: ObserverId,
    pub kind: ObserverKind,
    /// Whether a human is at this observer.
    pub presence: bool,
}

/// Why an observer stopped observing.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[non_exhaustive]
pub enum DetachCause {
    /// The observer let go.
    Released,
    /// A lease held across a process boundary lapsed unrenewed.
    Expired,
    /// Another claimant took over.
    Displaced,
    /// A value this version of the crate does not know.
    #[serde(other, skip_serializing)]
    Unknown,
}

/// What a run does once nothing claims it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[non_exhaustive]
pub enum LivenessPolicy {
    /// End the run.
    Cancel,
    /// Run to completion unclaimed.
    Continue,
    /// Checkpoint and end the run resumable.
    Park,
    /// A value this version of the crate does not know.
    #[serde(other, skip_serializing)]
    Unknown,
}

/// How a run reacts to going unclaimed.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct Liveness {
    pub policy: LivenessPolicy,
    /// How long the run goes unclaimed before `policy` acts.
    #[serde(rename = "grace_ms", with = "crate::duration_ms")]
    pub grace: Duration,
}

impl Default for Liveness {
    /// Cancel at once: a run nobody claims spends provider turns for no one.
    fn default() -> Self {
        Self {
            policy: LivenessPolicy::Cancel,
            grace: Duration::ZERO,
        }
    }
}

/// A run's metadata: key-value pairs its caller gave the start, in key
/// order.
#[derive(Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(transparent)]
pub struct RunMetadata(BTreeMap<String, String>);

impl RunMetadata {
    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    /// The number of pairs.
    pub fn len(&self) -> usize {
        self.0.len()
    }

    /// The value of the given key.
    pub fn get(&self, key: &str) -> Option<&str> {
        self.0.get(key).map(String::as_str)
    }

    /// The pairs, in key order.
    pub fn iter(&self) -> impl Iterator<Item = (&str, &str)> {
        self.0
            .iter()
            .map(|(key, value)| (key.as_str(), value.as_str()))
    }

    /// Whether this metadata holds every pair of the given metadata, each
    /// with the same key and the same value. Any metadata holds every pair
    /// of empty metadata.
    pub fn holds_all_pairs(&self, pairs: &RunMetadata) -> bool {
        pairs
            .iter()
            .all(|(key, value)| self.get(key) == Some(value))
    }
}

impl std::fmt::Debug for RunMetadata {
    /// Prints only the keys. The values come straight from the caller and
    /// could hold anything, so they stay out of logs.
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_set().entries(self.0.keys()).finish()
    }
}

impl FromIterator<(String, String)> for RunMetadata {
    /// A key given more than once keeps its last value.
    fn from_iter<I: IntoIterator<Item = (String, String)>>(pairs: I) -> Self {
        Self(pairs.into_iter().collect())
    }
}

/// The most pairs a run's metadata read from lists of pairs may hold.
/// Matches the limit on OpenAI's `metadata` field.
pub const MAX_METADATA_PAIRS: usize = 16;

/// Why lists of `key:value` pairs are not a run's metadata. Each message
/// reads after the name of where the pairs came from, and may name a key
/// but never a value.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum MetadataPairsError {
    PairWithoutColon,
    EmptyKey,
    RepeatedKey(String),
    TooManyPairs,
}

impl std::fmt::Display for MetadataPairsError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::PairWithoutColon => f.write_str("takes `key:value` pairs, and one has no `:`"),
            Self::EmptyKey => f.write_str("has a pair with an empty key"),
            Self::RepeatedKey(key) => write!(f, "gives the key `{key}` more than once"),
            Self::TooManyPairs => write!(f, "gives more than {MAX_METADATA_PAIRS} pairs"),
        }
    }
}

impl std::error::Error for MetadataPairsError {}

impl RunMetadata {
    /// Reads the given lists of `key:value` pairs into one set of pairs.
    ///
    /// Parsing rules:
    ///
    /// - Pairs are separated by commas, because a proxy may join repeated
    ///   headers into one comma-separated line. So a value can't contain a
    ///   comma.
    /// - Each pair splits at its first colon, so a value can contain colons.
    ///   Keys and values are trimmed, and an empty value is allowed.
    /// - Empty entries (like `a:1,,b:2`) are skipped, per RFC 9110 section
    ///   5.6.1.
    ///
    /// Errors: a pair with no colon, an empty key, the same key twice (across
    /// all lists), or more than [`MAX_METADATA_PAIRS`] pairs.
    pub fn from_pair_lists<'a>(
        lists: impl IntoIterator<Item = &'a str>,
    ) -> Result<Self, MetadataPairsError> {
        let mut metadata = BTreeMap::new();
        for list in lists {
            for element in list.split(',').map(str::trim) {
                if element.is_empty() {
                    continue;
                }
                let (key, value) = element
                    .split_once(':')
                    .ok_or(MetadataPairsError::PairWithoutColon)?;
                let key = key.trim();
                if key.is_empty() {
                    return Err(MetadataPairsError::EmptyKey);
                }
                if metadata.contains_key(key) {
                    return Err(MetadataPairsError::RepeatedKey(key.to_owned()));
                }
                if metadata.len() == MAX_METADATA_PAIRS {
                    return Err(MetadataPairsError::TooManyPairs);
                }
                metadata.insert(key.to_owned(), value.trim().to_owned());
            }
        }
        Ok(Self(metadata))
    }
}

/// Why a run was ended.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "cause", rename_all = "snake_case")]
#[non_exhaustive]
pub enum CancelCause {
    /// The run outlived the bound it was started with.
    Deadline {
        #[serde(rename = "after_ms", with = "crate::duration_ms")]
        after: Duration,
    },
    /// Something outside the run cancelled it.
    External,
    /// Nothing claimed the run, and its liveness policy ended it.
    Unclaimed,
    /// The process stopped serving runs.
    Shutdown,
    /// A value this version of the crate does not know.
    #[serde(other, skip_serializing)]
    Unknown,
}

impl std::fmt::Display for CancelCause {
    /// Writes the cause's wire tag, such as `shutdown`. A deadline also
    /// shows its bound, as in `deadline after 30s`. A cause this version
    /// does not know shows as `unknown`.
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Deadline { after } => write!(f, "deadline after {after:?}"),
            Self::External => f.write_str("external"),
            Self::Unclaimed => f.write_str("unclaimed"),
            Self::Shutdown => f.write_str("shutdown"),
            Self::Unknown => f.write_str("unknown"),
        }
    }
}

/// One lane of a conversation, identified by the conversation's chat id and
/// the lane's number.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChatLane {
    /// The chat id the conversation runs under.
    pub chat: SessionId,
    /// The lane's place in its conversation, from 0.
    pub number: u8,
}

/// What happened to a session's run, or to the session itself, as distinct
/// from what its agent did.
///
/// `#[non_exhaustive]` because the vocabulary grows as the session's owner
/// learns to say more.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
#[non_exhaustive]
#[expect(
    clippy::large_enum_variant,
    reason = "one `Accepted` is written per run and read back behind `Arc`; boxing \
              its fields would churn every place that builds or matches one"
)]
pub enum LifecycleEvent {
    /// The runtime accepted the run.
    Accepted {
        /// The configured agent that runs, matching
        /// [`AgentInfo::id`](crate::AgentInfo::id).
        agent: String,
        liveness: Liveness,
        /// Which lane of a conversation the run's session is.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        lane: Option<ChatLane>,
        /// The metadata the run's caller gave the start.
        #[serde(default, skip_serializing_if = "RunMetadata::is_empty")]
        metadata: RunMetadata,
        /// The prompt the run answers.
        #[serde(default, skip_serializing_if = "String::is_empty")]
        prompt: String,
        /// Who wrote the prompt.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        prompt_author: Option<MessageAuthor>,
        /// The conversation before the prompt, as the start gave it.
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        history: Vec<HistoryMessage>,
        /// Where the run's history comes from.
        #[serde(default, skip_serializing_if = "HistorySource::is_supplied")]
        history_source: HistorySource,
        /// The key the run's caller gave its start.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        idempotency_key: Option<IdempotencyKey>,
        /// The instructions the start gave this run, beside its agent's own
        /// system prompt.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        instructions: Option<RunInstructions>,
        /// The MCP servers the start connected for this run alone.
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        mcp_servers: Vec<McpServerOfRun>,
        /// The tools the start's client offered the run, which the client
        /// runs itself.
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        client_tools: Vec<ClientTool>,
        /// The URLs the start asked AURA to post the run's events to.
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        webhooks: Vec<Webhook>,
    },

    /// The run waits for the session's runs ahead of it to end.
    Queued,

    Started {
        /// The configured agent running, matching
        /// [`AgentInfo::id`](crate::AgentInfo::id).
        agent: String,
        prompt: String,
        #[serde(
            rename = "timeout_ms",
            default,
            skip_serializing_if = "Option::is_none",
            with = "crate::duration_ms::option"
        )]
        timeout: Option<Duration>,
        #[serde(default, deserialize_with = "null_as_default")]
        liveness: Liveness,
    },

    ObserverAttached {
        observer: Observer,
        /// The hash of the token the observer holds the session's claim
        /// with.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        claim_token_hash: Option<ClaimTokenHash>,
    },

    ObserverDetached {
        observer: Observer,
        because: DetachCause,
    },

    /// The last claiming observer detached.
    ClaimsExhausted,

    /// No observer attached before this event is attached any more.
    ObserversReset,

    LivenessDecided {
        policy: LivenessPolicy,
    },

    /// The run was asked to stop.
    StopRequested {
        #[serde(flatten)]
        cause: CancelCause,
        /// Text from the caller, for diagnostics only.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        reason: Option<String>,
    },

    /// The run stopped resumable.
    Parked {
        checkpoint: CheckpointRef,
        /// The approvals the run waits on, by decision id.
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        decision_ids: Vec<String>,
        /// As [`Finished`](Self::Finished)'s.
        #[serde(flatten)]
        usage: TokenUsage,
    },

    /// The run completed its work.
    Finished {
        /// Cumulative provider-billed tokens across every turn.
        #[serde(flatten)]
        usage: TokenUsage,
    },

    /// The run was ended before completing.
    Cancelled {
        #[serde(flatten)]
        cause: CancelCause,
        /// The caller's own words.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        reason: Option<String>,
        /// As [`Finished`](Self::Finished)'s.
        #[serde(flatten)]
        usage: TokenUsage,
    },

    /// The run ended in an error.
    Failed {
        error: String,
        /// As [`Finished`](Self::Finished)'s.
        #[serde(flatten)]
        usage: TokenUsage,
    },

    /// A value this version of the crate does not know.
    #[serde(other, skip_serializing)]
    Unknown,
}

/// Where a run's history comes from.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum HistorySource {
    /// The start's messages.
    #[default]
    Supplied,
    /// The session's journal.
    Session,
}

impl HistorySource {
    pub fn is_supplied(&self) -> bool {
        *self == Self::Supplied
    }
}

/// One message of the conversation a run was started with, as JSON in the
/// shape the runtime's model client reads and writes, and who wrote it.
#[derive(Clone, Debug, PartialEq)]
pub struct HistoryMessage {
    message: serde_json::Value,
    author: Option<MessageAuthor>,
}

impl HistoryMessage {
    pub fn from_json(message: serde_json::Value) -> Self {
        Self {
            message,
            author: None,
        }
    }

    /// The given message, a JSON object, written by the given author.
    pub fn by_author(
        message: serde_json::Map<String, serde_json::Value>,
        author: MessageAuthor,
    ) -> Self {
        Self {
            message: serde_json::Value::Object(message),
            author: Some(author),
        }
    }

    /// The message, without its author.
    pub fn as_json(&self) -> &serde_json::Value {
        &self.message
    }

    pub fn author(&self) -> Option<&MessageAuthor> {
        self.author.as_ref()
    }
}

/// A message with no author is its JSON alone. An authored one is
/// `{"author", "message"}`, the message's JSON under `message`, so the
/// author never shares an object with the message's own keys.
impl Serialize for HistoryMessage {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        match &self.author {
            Some(author) => AuthoredHistoryMessage {
                author: author.clone(),
                message: self.message.clone(),
            }
            .serialize(serializer),
            None => self.message.serialize(serializer),
        }
    }
}

/// Reads the form [`Serialize`] writes. A model client's message always
/// has a `role` key, so an object with `message` and no `role` is an
/// authored message, and anything else is a message's JSON alone, kept
/// whole.
impl<'de> Deserialize<'de> for HistoryMessage {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let stored = serde_json::Value::deserialize(deserializer)?;
        let is_authored = stored
            .as_object()
            .is_some_and(|keys| keys.contains_key("message") && !keys.contains_key("role"));
        if is_authored {
            let AuthoredHistoryMessage { author, message } =
                serde_json::from_value(stored).map_err(serde::de::Error::custom)?;
            Ok(Self {
                message,
                author: Some(author),
            })
        } else {
            Ok(Self::from_json(stored))
        }
    }
}

/// The stored form of an authored [`HistoryMessage`].
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct AuthoredHistoryMessage {
    author: MessageAuthor,
    message: serde_json::Value,
}

/// Reads `null` as the field's default, as a missing field already is.
fn null_as_default<'de, D, T>(deserializer: D) -> Result<T, D::Error>
where
    D: serde::Deserializer<'de>,
    T: Default + Deserialize<'de>,
{
    Ok(Option::<T>::deserialize(deserializer)?.unwrap_or_default())
}

/// How a run ended. Each variant matches a terminal lifecycle event, minus
/// the usage that event carries on the stream.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum RunEnding {
    Finished,
    Parked,
    Cancelled {
        cause: CancelCause,
        /// Text from the caller, for diagnostics only.
        reason: Option<String>,
    },
    Failed {
        /// Text from the run describing the failure, for diagnostics only.
        error: String,
    },
}

impl LifecycleEvent {
    /// How this event ends its run, or `None` if it is not a terminal event.
    /// A terminal event ends only its run. The session's stream goes on past
    /// it.
    pub fn ending(&self) -> Option<RunEnding> {
        match self {
            Self::Finished { .. } => Some(RunEnding::Finished),
            Self::Parked { .. } => Some(RunEnding::Parked),
            Self::Cancelled { cause, reason, .. } => Some(RunEnding::Cancelled {
                cause: *cause,
                reason: reason.clone(),
            }),
            Self::Failed { error, .. } => Some(RunEnding::Failed {
                error: error.clone(),
            }),
            _ => None,
        }
    }

    /// Whether this ends its run. See [`ending`](Self::ending).
    pub fn ends_run(&self) -> bool {
        self.ending().is_some()
    }
}

/// Either half of what a session's stream carries.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(tag = "kind", content = "event", rename_all = "snake_case")]
#[non_exhaustive]
pub enum SessionEventPayload {
    Agent(AgentEvent),
    Lifecycle(LifecycleEvent),
}

/// One event in a session's ordered stream.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct SessionEvent {
    pub session_id: SessionId,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub run_id: Option<RunId>,
    pub id: SessionEventId,
    pub seq: SequenceNumber,
    pub at: Timestamp,
    pub payload: SessionEventPayload,
}

impl SessionEvent {
    /// The event as a client may read it: an `ObserverAttached` without its
    /// claim token hash, and any other event as it is.
    pub fn without_claim_token_hash(&self) -> Cow<'_, SessionEvent> {
        let SessionEventPayload::Lifecycle(LifecycleEvent::ObserverAttached {
            observer,
            claim_token_hash: Some(_),
        }) = &self.payload
        else {
            return Cow::Borrowed(self);
        };
        Cow::Owned(SessionEvent {
            session_id: self.session_id.clone(),
            run_id: self.run_id,
            id: self.id,
            seq: self.seq,
            at: self.at,
            payload: SessionEventPayload::Lifecycle(LifecycleEvent::ObserverAttached {
                observer: observer.clone(),
                claim_token_hash: None,
            }),
        })
    }

    /// The event without the idempotency key an `Accepted` keeps, and any
    /// other event as it is.
    pub fn without_idempotency_key(&self) -> Cow<'_, SessionEvent> {
        let SessionEventPayload::Lifecycle(
            accepted @ LifecycleEvent::Accepted {
                idempotency_key: Some(_),
                ..
            },
        ) = &self.payload
        else {
            return Cow::Borrowed(self);
        };
        let mut accepted = accepted.clone();
        if let LifecycleEvent::Accepted {
            idempotency_key, ..
        } = &mut accepted
        {
            *idempotency_key = None;
        }
        Cow::Owned(SessionEvent {
            session_id: self.session_id.clone(),
            run_id: self.run_id,
            id: self.id,
            seq: self.seq,
            at: self.at,
            payload: SessionEventPayload::Lifecycle(accepted),
        })
    }

    /// See [`LifecycleEvent::ends_run`].
    pub fn ends_run(&self) -> bool {
        match &self.payload {
            SessionEventPayload::Lifecycle(lifecycle) => lifecycle.ends_run(),
            _ => false,
        }
    }
}

/// A reference to one event on a session's stream: its id and its sequence
/// number.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionEventRef {
    pub id: SessionEventId,
    pub seq: SequenceNumber,
}

impl From<&SessionEvent> for SessionEventRef {
    fn from(event: &SessionEvent) -> Self {
        Self {
            id: event.id,
            seq: event.seq,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::agent::AgentEventPayload;
    use crate::{EmittingAgent, TokenCount};
    use serde_json::json;

    const RUN: &str = "0191e8c0-1111-7000-8000-000000000001";
    const EVENT: &str = "0191e8c0-2222-7000-8000-000000000001";

    fn run_id() -> RunId {
        RUN.parse().expect("a well-formed UUID")
    }

    fn event_id() -> SessionEventId {
        EVENT.parse().expect("a well-formed UUID")
    }

    fn envelope(seq: u64, run: Option<RunId>, payload: SessionEventPayload) -> SessionEvent {
        SessionEvent {
            session_id: SessionId::new("sess_1").unwrap(),
            run_id: run,
            id: event_id(),
            seq: SequenceNumber::try_from(seq).expect("a sequence starts at 1"),
            at: Timestamp::from_unix_millis(1_700_000_000_000),
            payload,
        }
    }

    fn lifecycle(seq: u64, event: LifecycleEvent) -> SessionEvent {
        envelope(seq, Some(run_id()), SessionEventPayload::Lifecycle(event))
    }

    fn roundtrip(event: &SessionEvent) -> SessionEvent {
        let json = serde_json::to_string(event).expect("session event should serialize");
        serde_json::from_str(&json)
            .unwrap_or_else(|err| panic!("session event should deserialize: {err}\n{json}"))
    }

    fn usage() -> TokenUsage {
        TokenUsage {
            prompt_tokens: TokenCount::new(10),
            completion_tokens: TokenCount::new(5),
            total_tokens: TokenCount::new(15),
        }
    }

    fn observer(kind: ObserverKind, presence: bool) -> Observer {
        Observer {
            id: ObserverId::new("obs_1").unwrap(),
            kind,
            presence,
        }
    }

    /// The correlation `AgentEvent` leaves off — session, run — sits on the
    /// envelope, beside the ordering a consumer needs, and the agent's own
    /// event is carried whole under `event` rather than reshaped.
    #[test]
    fn an_agent_event_travels_inside_the_envelope_untouched() {
        let event = envelope(
            3,
            Some(run_id()),
            SessionEventPayload::Agent(AgentEvent::single_agent(AgentEventPayload::TextDelta {
                content: "hi".to_string(),
            })),
        );
        let json = serde_json::to_value(&event).expect("should serialize");

        assert_eq!(
            json,
            json!({
                "session_id": "sess_1",
                "run_id": RUN,
                "id": EVENT,
                "seq": 3,
                "at": 1_700_000_000_000_u64,
                "payload": {
                    "kind": "agent",
                    "event": {
                        "agent": { "agent_id": "main" },
                        "payload": { "type": "text_delta", "content": "hi" }
                    }
                }
            })
        );

        let SessionEventPayload::Agent(inner) = roundtrip(&event).payload else {
            panic!("expected an agent event");
        };
        assert!(inner.agent.is_single_agent());
        assert!(matches!(inner.payload, AgentEventPayload::TextDelta { .. }));
    }

    /// A lifecycle event shares the envelope, told apart by `kind` and then
    /// by its own `type`, so a consumer switches on two tags and never on
    /// field presence.
    #[test]
    fn a_lifecycle_event_nests_under_its_kind() {
        let json = serde_json::to_value(lifecycle(
            1,
            LifecycleEvent::Started {
                agent: "sre".to_string(),
                prompt: "why is checkout slow".to_string(),
                timeout: Some(Duration::from_secs(300)),
                liveness: Liveness {
                    policy: LivenessPolicy::Continue,
                    grace: Duration::from_secs(30),
                },
            },
        ))
        .expect("should serialize");

        assert_eq!(
            json["payload"],
            json!({
                "kind": "lifecycle",
                "event": {
                    "type": "started",
                    "agent": "sre",
                    "prompt": "why is checkout slow",
                    "timeout_ms": 300_000,
                    "liveness": { "policy": "continue", "grace_ms": 30_000 }
                }
            })
        );
    }

    /// An observer attaching to a session with no live run belongs to no run,
    /// and the envelope says so by omission rather than with an empty id.
    #[test]
    fn an_event_outside_any_run_omits_the_run_id() {
        let event = envelope(
            1,
            None,
            SessionEventPayload::Lifecycle(LifecycleEvent::ObserverAttached {
                observer: observer(ObserverKind::Collecting, true),
                claim_token_hash: None,
            }),
        );

        let json = serde_json::to_value(&event).unwrap();
        assert!(json.get("run_id").is_none());
        assert_eq!(json["session_id"], "sess_1");
        assert_eq!(roundtrip(&event).run_id, None);
    }

    /// An `ObserverAttached` stored before it carried a claim token hash
    /// reads back with none.
    #[test]
    fn an_observer_attached_without_a_claim_token_hash_reads_with_none() {
        let json = json!({
            "session_id": "sess_1",
            "id": EVENT,
            "seq": 1,
            "at": 1_700_000_000_000_u64,
            "payload": {
                "kind": "lifecycle",
                "event": {
                    "type": "observer_attached",
                    "observer": { "id": "obs_1", "kind": "claiming", "presence": false }
                }
            }
        });
        let event: SessionEvent = serde_json::from_value(json).unwrap();
        let SessionEventPayload::Lifecycle(LifecycleEvent::ObserverAttached {
            observer,
            claim_token_hash,
        }) = event.payload
        else {
            panic!("expected an attach");
        };
        assert_eq!(observer.kind, ObserverKind::Claiming);
        assert_eq!(claim_token_hash, None);
    }

    /// The stored form keeps a claim's hash, and the form a client reads
    /// has none. Every other event reads the same in both.
    #[test]
    fn the_form_a_client_reads_has_no_claim_token_hash() {
        let hash = ClaimTokenHash::from_bytes([9; 32]);
        let claimed = lifecycle(
            1,
            LifecycleEvent::ObserverAttached {
                observer: observer(ObserverKind::Claiming, true),
                claim_token_hash: Some(hash),
            },
        );
        let stored = serde_json::to_string(&claimed).unwrap();
        assert!(stored.contains(&hash.to_hex()), "{stored}");

        let for_client = claimed.without_claim_token_hash();
        assert!(matches!(for_client, Cow::Owned(_)));
        let sent = serde_json::to_value(&*for_client).unwrap();
        assert_eq!(
            sent["payload"]["event"],
            json!({
                "type": "observer_attached",
                "observer": { "id": "obs_1", "kind": "claiming", "presence": true }
            })
        );
        assert_eq!(sent["seq"], 1);
        assert_eq!(sent["run_id"], RUN);

        let started = lifecycle(
            2,
            LifecycleEvent::Started {
                agent: "sre".to_string(),
                prompt: "hi".to_string(),
                timeout: None,
                liveness: Liveness::default(),
            },
        );
        assert!(matches!(
            started.without_claim_token_hash(),
            Cow::Borrowed(_)
        ));
    }

    /// An `Accepted` with no key writes no `idempotency_key` field. The
    /// stored form keeps a key, and the form a client reads has none.
    #[test]
    fn the_form_a_client_reads_has_no_idempotency_key() {
        let accepted = |idempotency_key| {
            lifecycle(
                1,
                LifecycleEvent::Accepted {
                    agent: "sre".to_string(),
                    liveness: Liveness::default(),
                    lane: None,
                    metadata: RunMetadata::default(),
                    prompt: "hi".to_string(),
                    prompt_author: None,
                    history: Vec::new(),
                    history_source: HistorySource::Supplied,
                    idempotency_key,
                    instructions: None,
                    mcp_servers: Vec::new(),
                    client_tools: Vec::new(),
                    webhooks: Vec::new(),
                },
            )
        };
        let unkeyed = accepted(None);
        let json = serde_json::to_value(&unkeyed).unwrap();
        assert!(
            json["payload"]["event"].get("idempotency_key").is_none(),
            "{json}"
        );
        assert!(matches!(
            unkeyed.without_idempotency_key(),
            Cow::Borrowed(_)
        ));

        let keyed = accepted(Some("retry-1".parse().unwrap()));
        let stored = serde_json::to_value(&keyed).unwrap();
        assert_eq!(stored["payload"]["event"]["idempotency_key"], "retry-1");
        let for_client = keyed.without_idempotency_key();
        assert!(matches!(for_client, Cow::Owned(_)));
        assert_eq!(serde_json::to_value(&*for_client).unwrap(), json);
    }

    /// Every lifecycle variant, every cancel cause and every detach cause
    /// survives a roundtrip. A field named after a tag — `type` on a lifecycle
    /// variant, `cause` beside a flattened cancel cause — serializes as a
    /// duplicate key and fails here.
    #[test]
    fn every_lifecycle_variant_survives_a_roundtrip() {
        let variants = vec![
            LifecycleEvent::Accepted {
                agent: "sre".to_string(),
                liveness: Liveness::default(),
                lane: None,
                metadata: RunMetadata::default(),
                prompt: String::new(),
                prompt_author: None,
                history: Vec::new(),
                history_source: HistorySource::Supplied,
                idempotency_key: None,
                instructions: None,
                mcp_servers: Vec::new(),
                client_tools: Vec::new(),
                webhooks: Vec::new(),
            },
            LifecycleEvent::Accepted {
                agent: "math".to_string(),
                liveness: Liveness {
                    policy: LivenessPolicy::Continue,
                    grace: Duration::from_secs(30),
                },
                lane: Some(ChatLane {
                    chat: SessionId::new("chat-1").unwrap(),
                    number: 2,
                }),
                metadata: RunMetadata::from_iter([
                    ("thread".to_owned(), "C1:1700000000.0001".to_owned()),
                    ("team".to_owned(), String::new()),
                ]),
                prompt: "and then?".to_string(),
                prompt_author: Some("U2".parse().unwrap()),
                history: vec![
                    HistoryMessage::by_author(
                        serde_json::Map::from_iter([
                            ("role".to_owned(), json!("user")),
                            ("content".to_owned(), json!("hi")),
                        ]),
                        "U1".parse().unwrap(),
                    ),
                    HistoryMessage::from_json(json!({"role": "assistant", "content": "hello"})),
                ],
                history_source: HistorySource::Supplied,
                idempotency_key: Some("retry-1".parse().unwrap()),
                instructions: Some("Answer in French.".parse().unwrap()),
                mcp_servers: vec![crate::mcp_servers::McpServerOfRun {
                    name: "tickets".parse().unwrap(),
                    url: "https://mcp.example.com/mcp".to_owned(),
                    tools: vec!["open_ticket".into()],
                }],
                client_tools: vec![crate::client_tools::ClientTool {
                    name: "Read".to_owned(),
                    description: "Reads a file.".to_owned(),
                    parameters: json!({ "type": "object" }),
                }],
                webhooks: vec![crate::webhooks::Webhook {
                    url: "https://hooks.example.com/aura".to_owned(),
                    events: ["finished", "failed"]
                        .into_iter()
                        .map(|name| {
                            crate::event_types::EventType::known(name).expect("an event type")
                        })
                        .collect(),
                }],
            },
            LifecycleEvent::Started {
                agent: "sre".to_string(),
                prompt: "hi".to_string(),
                timeout: None,
                liveness: Liveness::default(),
            },
            LifecycleEvent::ObserverAttached {
                observer: observer(ObserverKind::Claiming, true),
                claim_token_hash: Some(ClaimTokenHash::from_bytes([7; 32])),
            },
            LifecycleEvent::ObserverDetached {
                observer: observer(ObserverKind::Collecting, false),
                because: DetachCause::Released,
            },
            LifecycleEvent::ObserverDetached {
                observer: observer(ObserverKind::Claiming, false),
                because: DetachCause::Expired,
            },
            LifecycleEvent::ObserverDetached {
                observer: observer(ObserverKind::Claiming, true),
                because: DetachCause::Displaced,
            },
            LifecycleEvent::ClaimsExhausted,
            LifecycleEvent::ObserversReset,
            LifecycleEvent::Queued,
            LifecycleEvent::LivenessDecided {
                policy: LivenessPolicy::Park,
            },
            LifecycleEvent::StopRequested {
                cause: CancelCause::Deadline {
                    after: Duration::from_millis(1500),
                },
                reason: None,
            },
            LifecycleEvent::StopRequested {
                cause: CancelCause::External,
                reason: Some("operator stopped it".to_string()),
            },
            LifecycleEvent::Parked {
                checkpoint: CheckpointRef::new("memory/sess_1/parked/run_1.json").unwrap(),
                decision_ids: Vec::new(),
                usage: usage(),
            },
            LifecycleEvent::Parked {
                checkpoint: CheckpointRef::new("memory/sess_1/parked/run_1.json").unwrap(),
                decision_ids: vec![
                    "0191e8c0-3333-7000-8000-000000000001".to_string(),
                    "0191e8c0-3333-7000-8000-000000000002".to_string(),
                ],
                usage: usage(),
            },
            LifecycleEvent::Finished { usage: usage() },
            LifecycleEvent::Cancelled {
                cause: CancelCause::Deadline {
                    after: Duration::from_millis(1500),
                },
                reason: None,
                usage: usage(),
            },
            LifecycleEvent::Cancelled {
                cause: CancelCause::External,
                reason: Some("operator stopped it".to_string()),
                usage: usage(),
            },
            LifecycleEvent::Cancelled {
                cause: CancelCause::Unclaimed,
                reason: None,
                usage: usage(),
            },
            LifecycleEvent::Cancelled {
                cause: CancelCause::Shutdown,
                reason: None,
                usage: usage(),
            },
            LifecycleEvent::Failed {
                error: "provider returned 500".to_string(),
                usage: usage(),
            },
        ];

        for (i, variant) in variants.into_iter().enumerate() {
            let before = lifecycle(i as u64 + 1, variant);
            let before_json = serde_json::to_value(&before).unwrap();
            let after_json = serde_json::to_value(roundtrip(&before)).unwrap();
            assert_eq!(
                before_json, after_json,
                "variant {i} changed across a roundtrip"
            );
        }
    }

    /// The observer's `kind` sits inside the observer, inside the event, so
    /// it never meets the envelope's `kind`; the detach says why it left.
    #[test]
    fn a_detach_names_its_observer_and_why_it_left() {
        let json = serde_json::to_value(lifecycle(
            2,
            LifecycleEvent::ObserverDetached {
                observer: observer(ObserverKind::Claiming, true),
                because: DetachCause::Displaced,
            },
        ))
        .unwrap();

        assert_eq!(
            json["payload"],
            json!({
                "kind": "lifecycle",
                "event": {
                    "type": "observer_detached",
                    "observer": { "id": "obs_1", "kind": "claiming", "presence": true },
                    "because": "displaced"
                }
            })
        );
    }

    /// A unit variant under an internal tag is just its tag, so the event with
    /// nothing to say still parses.
    #[test]
    fn claims_exhausted_carries_only_its_tag() {
        let json = serde_json::to_value(lifecycle(2, LifecycleEvent::ClaimsExhausted)).unwrap();
        assert_eq!(
            json["payload"],
            json!({ "kind": "lifecycle", "event": { "type": "claims_exhausted" } })
        );

        let parsed: SessionEvent = serde_json::from_value(json).unwrap();
        assert!(matches!(
            parsed.payload,
            SessionEventPayload::Lifecycle(LifecycleEvent::ClaimsExhausted)
        ));
    }

    /// The reset of a session's observers is its tag alone, and names no
    /// run.
    #[test]
    fn observers_reset_carries_only_its_tag() {
        let reset = envelope(
            2,
            None,
            SessionEventPayload::Lifecycle(LifecycleEvent::ObserversReset),
        );
        let json = serde_json::to_value(&reset).unwrap();
        assert_eq!(
            json["payload"],
            json!({ "kind": "lifecycle", "event": { "type": "observers_reset" } })
        );
        assert_eq!(json.get("run_id"), None);

        let parsed: SessionEvent = serde_json::from_value(json).unwrap();
        assert!(matches!(
            parsed.payload,
            SessionEventPayload::Lifecycle(LifecycleEvent::ObserversReset)
        ));
        assert!(!parsed.ends_run());
    }

    /// The cancel cause flattens under the event the way a tool outcome
    /// flattens under `tool_complete`, and the caller's words ride beside it.
    #[test]
    fn a_cancel_cause_flattens_beside_the_callers_reason() {
        let json = serde_json::to_value(lifecycle(
            9,
            LifecycleEvent::Cancelled {
                cause: CancelCause::Deadline {
                    after: Duration::from_secs(300),
                },
                reason: Some("request timeout".to_string()),
                usage: usage(),
            },
        ))
        .unwrap();

        assert_eq!(
            json["payload"]["event"],
            json!({
                "type": "cancelled",
                "cause": "deadline",
                "after_ms": 300_000,
                "reason": "request timeout",
                "prompt_tokens": 10,
                "completion_tokens": 5,
                "total_tokens": 15
            })
        );

        for (cause, tag) in [
            (CancelCause::External, "external"),
            (CancelCause::Unclaimed, "unclaimed"),
            (CancelCause::Shutdown, "shutdown"),
        ] {
            let json = serde_json::to_value(lifecycle(
                9,
                LifecycleEvent::Cancelled {
                    cause,
                    reason: None,
                    usage: usage(),
                },
            ))
            .unwrap();
            assert_eq!(
                json["payload"]["event"],
                json!({
                    "type": "cancelled",
                    "cause": tag,
                    "prompt_tokens": 10,
                    "completion_tokens": 5,
                    "total_tokens": 15
                })
            );
        }
    }

    /// A cause displays as its wire tag. A deadline also shows its bound.
    #[test]
    fn a_cancel_cause_displays_as_its_wire_tag() {
        for (cause, shown) in [
            (
                CancelCause::Deadline {
                    after: Duration::from_secs(30),
                },
                "deadline after 30s",
            ),
            (CancelCause::External, "external"),
            (CancelCause::Unclaimed, "unclaimed"),
            (CancelCause::Shutdown, "shutdown"),
            (CancelCause::Unknown, "unknown"),
        ] {
            assert_eq!(cause.to_string(), shown);
        }
    }

    /// Durations go on the wire as whole milliseconds; anything finer is
    /// dropped, and nothing rounds up.
    #[test]
    fn a_duration_is_whole_milliseconds_on_the_wire() {
        let before = CancelCause::Deadline {
            after: Duration::from_micros(1_500_999),
        };
        let json = serde_json::to_value(before).unwrap();
        assert_eq!(json, json!({ "cause": "deadline", "after_ms": 1500 }));

        let after: CancelCause = serde_json::from_value(json).unwrap();
        assert_eq!(
            after,
            CancelCause::Deadline {
                after: Duration::from_millis(1500)
            }
        );
    }

    /// A start that omits its liveness parses, and reads as the default:
    /// cancel at once.
    #[test]
    fn a_start_without_liveness_reads_as_cancel_at_once() {
        let parsed: SessionEvent = serde_json::from_value(json!({
            "session_id": "sess_1",
            "run_id": RUN,
            "id": EVENT,
            "seq": 1,
            "at": 0,
            "payload": {
                "kind": "lifecycle",
                "event": { "type": "started", "agent": "sre", "prompt": "hi" }
            }
        }))
        .unwrap();

        let SessionEventPayload::Lifecycle(LifecycleEvent::Started { liveness, .. }) =
            parsed.payload
        else {
            panic!("expected a start");
        };
        assert_eq!(liveness, Liveness::default());
        assert_eq!(liveness.policy, LivenessPolicy::Cancel);
        assert_eq!(liveness.grace, Duration::ZERO);
    }

    /// A stored `accepted` or `started` that names a run it continues still
    /// reads, and the name is ignored.
    #[test]
    fn a_stored_start_naming_a_run_it_continues_still_reads() {
        let stored = |event: serde_json::Value| -> SessionEvent {
            serde_json::from_value(json!({
                "session_id": "sess_1",
                "run_id": RUN,
                "id": EVENT,
                "seq": 1,
                "at": 0,
                "payload": { "kind": "lifecycle", "event": event }
            }))
            .unwrap_or_else(|err| panic!("the stored event should read: {err}"))
        };

        let accepted = stored(json!({
            "type": "accepted",
            "agent": "sre",
            "liveness": { "policy": "cancel", "grace_ms": 0 },
            "continues": RUN
        }));
        let SessionEventPayload::Lifecycle(LifecycleEvent::Accepted { agent, .. }) =
            accepted.payload
        else {
            panic!("expected an accept");
        };
        assert_eq!(agent, "sre");

        let started = stored(json!({
            "type": "started",
            "agent": "sre",
            "prompt": "hi",
            "continues": RUN
        }));
        let SessionEventPayload::Lifecycle(LifecycleEvent::Started { agent, prompt, .. }) =
            started.payload
        else {
            panic!("expected a start");
        };
        assert_eq!((agent.as_str(), prompt.as_str()), ("sre", "hi"));
    }

    /// An `accepted` with no metadata writes no `metadata` field, and one
    /// stored without the field reads back with no metadata.
    #[test]
    fn an_accepted_without_metadata_has_no_metadata_field() {
        let accepted = LifecycleEvent::Accepted {
            agent: "sre".to_string(),
            liveness: Liveness::default(),
            lane: None,
            metadata: RunMetadata::default(),
            prompt: String::new(),
            prompt_author: None,
            history: Vec::new(),
            history_source: HistorySource::Supplied,
            idempotency_key: None,
            instructions: None,
            mcp_servers: Vec::new(),
            client_tools: Vec::new(),
            webhooks: Vec::new(),
        };
        let json = serde_json::to_value(&accepted).unwrap();
        assert!(json.get("metadata").is_none(), "{json}");

        let read: LifecycleEvent = serde_json::from_value(json!({
            "type": "accepted",
            "agent": "sre",
            "liveness": { "policy": "cancel", "grace_ms": 0 }
        }))
        .unwrap();
        let LifecycleEvent::Accepted { metadata, .. } = read else {
            panic!("expected an accept");
        };
        assert!(metadata.is_empty());
    }

    /// An `accepted` whose history the start supplied writes no
    /// `history_source` field, one stored before the field existed reads back
    /// as supplied, and one whose history comes from the session writes and
    /// reads back `session`.
    #[test]
    fn an_accepted_names_its_history_source_only_when_it_is_the_session() {
        let accepted = |history_source| LifecycleEvent::Accepted {
            agent: "sre".to_string(),
            liveness: Liveness::default(),
            lane: None,
            metadata: RunMetadata::default(),
            prompt: "hi".to_string(),
            prompt_author: None,
            history: Vec::new(),
            history_source,
            idempotency_key: None,
            instructions: None,
            mcp_servers: Vec::new(),
            client_tools: Vec::new(),
            webhooks: Vec::new(),
        };
        let supplied = serde_json::to_value(accepted(HistorySource::Supplied)).unwrap();
        assert!(supplied.get("history_source").is_none(), "{supplied}");

        let read: LifecycleEvent = serde_json::from_value(json!({
            "type": "accepted",
            "agent": "sre",
            "liveness": { "policy": "cancel", "grace_ms": 0 },
            "prompt": "hi"
        }))
        .unwrap();
        let LifecycleEvent::Accepted { history_source, .. } = read else {
            panic!("expected an accept");
        };
        assert_eq!(history_source, HistorySource::Supplied);

        let session = serde_json::to_value(accepted(HistorySource::Session)).unwrap();
        assert_eq!(session["history_source"], "session");
        let read: LifecycleEvent = serde_json::from_value(session).unwrap();
        let LifecycleEvent::Accepted { history_source, .. } = read else {
            panic!("expected an accept");
        };
        assert_eq!(history_source, HistorySource::Session);
    }

    /// An `accepted` with no instructions writes no `instructions` field,
    /// one stored before the field existed reads back with none, and one
    /// with instructions keeps them as their text.
    #[test]
    fn an_accepted_carries_instructions_only_when_the_start_gave_some() {
        let accepted = |instructions| LifecycleEvent::Accepted {
            agent: "sre".to_string(),
            liveness: Liveness::default(),
            lane: None,
            metadata: RunMetadata::default(),
            prompt: "hi".to_string(),
            prompt_author: None,
            history: Vec::new(),
            history_source: HistorySource::Supplied,
            idempotency_key: None,
            instructions,
            mcp_servers: Vec::new(),
            client_tools: Vec::new(),
            webhooks: Vec::new(),
        };
        let without = serde_json::to_value(accepted(None)).unwrap();
        assert!(without.get("instructions").is_none(), "{without}");

        let read: LifecycleEvent = serde_json::from_value(json!({
            "type": "accepted",
            "agent": "sre",
            "liveness": { "policy": "cancel", "grace_ms": 0 },
            "prompt": "hi"
        }))
        .unwrap();
        let LifecycleEvent::Accepted { instructions, .. } = read else {
            panic!("expected an accept");
        };
        assert_eq!(instructions, None);

        let with =
            serde_json::to_value(accepted(Some("Answer in French.".parse().unwrap()))).unwrap();
        assert_eq!(with["instructions"], "Answer in French.");
        let read: LifecycleEvent = serde_json::from_value(with).unwrap();
        let LifecycleEvent::Accepted { instructions, .. } = read else {
            panic!("expected an accept");
        };
        assert_eq!(
            instructions.as_ref().map(RunInstructions::as_str),
            Some("Answer in French.")
        );
    }

    /// An `accepted` whose start named no authors writes no `prompt_author`
    /// and no `author` on its history messages, so it is the same JSON as
    /// one stored before authors existed, which reads back with none. With
    /// authors, each is kept apart from its message's text and reads back.
    #[test]
    fn an_accepted_keeps_each_author_apart_from_its_messages_text() {
        let message = json!({"role": "user", "content": [{"type": "text", "text": "hi"}]});
        let stored_before_authors = json!({
            "type": "accepted",
            "agent": "sre",
            "liveness": { "policy": "cancel", "grace_ms": 0 },
            "prompt": "and then?",
            "history": [message.clone()]
        });
        let read: LifecycleEvent = serde_json::from_value(stored_before_authors.clone()).unwrap();
        let LifecycleEvent::Accepted {
            prompt_author,
            history,
            ..
        } = &read
        else {
            panic!("expected an accept");
        };
        assert_eq!(*prompt_author, None);
        assert_eq!(history[0].author(), None);
        assert_eq!(history[0].as_json(), &message);
        assert_eq!(serde_json::to_value(&read).unwrap(), stored_before_authors);

        let serde_json::Value::Object(keys) = message.clone() else {
            unreachable!("the message is an object");
        };
        let with = serde_json::to_value(LifecycleEvent::Accepted {
            agent: "sre".to_string(),
            liveness: Liveness::default(),
            lane: None,
            metadata: RunMetadata::default(),
            prompt: "and then?".to_string(),
            prompt_author: Some("U2".parse().unwrap()),
            history: vec![HistoryMessage::by_author(keys, "U1".parse().unwrap())],
            history_source: HistorySource::Supplied,
            idempotency_key: None,
            instructions: None,
            mcp_servers: Vec::new(),
            client_tools: Vec::new(),
            webhooks: Vec::new(),
        })
        .unwrap();
        assert_eq!(with["prompt"], "and then?");
        assert_eq!(with["prompt_author"], "U2");
        assert_eq!(
            with["history"][0],
            json!({"author": "U1", "message": {"role": "user", "content": [{"type": "text", "text": "hi"}]}})
        );
        let read: LifecycleEvent = serde_json::from_value(with).unwrap();
        let LifecycleEvent::Accepted {
            prompt_author,
            history,
            ..
        } = read
        else {
            panic!("expected an accept");
        };
        assert_eq!(
            prompt_author.as_ref().map(MessageAuthor::as_str),
            Some("U2")
        );
        assert_eq!(history[0].author().map(MessageAuthor::as_str), Some("U1"));
        assert_eq!(history[0].as_json(), &message);

        let bad_author = json!({"author": "", "message": {"role": "user", "content": "hi"}});
        assert!(serde_json::from_value::<HistoryMessage>(bad_author).is_err());

        // A message's own `author` key, should a model client ever write
        // one, stays part of the message and is no author.
        let own_author_key = json!({"role": "user", "content": "hi", "author": "U9"});
        let read: HistoryMessage = serde_json::from_value(own_author_key.clone()).unwrap();
        assert_eq!(read.author(), None);
        assert_eq!(read.as_json(), &own_author_key);
        assert_eq!(serde_json::to_value(&read).unwrap(), own_author_key);
    }

    /// An `accepted` with no MCP servers writes no `mcp_servers` field, one
    /// stored before the field existed reads back with none, and one with
    /// servers keeps each one's name, URL and tools.
    #[test]
    fn an_accepted_carries_mcp_servers_only_when_the_start_named_some() {
        use crate::mcp_servers::McpServerOfRun;

        let accepted = |mcp_servers| LifecycleEvent::Accepted {
            agent: "sre".to_string(),
            liveness: Liveness::default(),
            lane: None,
            metadata: RunMetadata::default(),
            prompt: "hi".to_string(),
            prompt_author: None,
            history: Vec::new(),
            history_source: HistorySource::Supplied,
            idempotency_key: None,
            instructions: None,
            mcp_servers,
            client_tools: Vec::new(),
            webhooks: Vec::new(),
        };
        let without = serde_json::to_value(accepted(Vec::new())).unwrap();
        assert!(without.get("mcp_servers").is_none(), "{without}");

        let read: LifecycleEvent = serde_json::from_value(json!({
            "type": "accepted",
            "agent": "sre",
            "liveness": { "policy": "cancel", "grace_ms": 0 },
            "prompt": "hi"
        }))
        .unwrap();
        let LifecycleEvent::Accepted { mcp_servers, .. } = read else {
            panic!("expected an accept");
        };
        assert!(mcp_servers.is_empty());

        let server = McpServerOfRun {
            name: "tickets".parse().unwrap(),
            url: "https://mcp.example.com/mcp".to_owned(),
            tools: vec!["open_ticket".into()],
        };
        let with = serde_json::to_value(accepted(vec![server.clone()])).unwrap();
        assert_eq!(
            with["mcp_servers"],
            json!([{
                "name": "tickets",
                "url": "https://mcp.example.com/mcp",
                "tools": ["open_ticket"]
            }])
        );
        let read: LifecycleEvent = serde_json::from_value(with).unwrap();
        let LifecycleEvent::Accepted { mcp_servers, .. } = read else {
            panic!("expected an accept");
        };
        assert_eq!(mcp_servers, [server]);
    }

    /// An `accepted` with no client tools writes no `client_tools` field,
    /// one stored before the field existed reads back with none, and one
    /// with client tools keeps each one's name, description and parameters.
    #[test]
    fn an_accepted_carries_client_tools_only_when_the_start_offered_some() {
        use crate::client_tools::ClientTool;

        let accepted = |client_tools| LifecycleEvent::Accepted {
            agent: "sre".to_string(),
            liveness: Liveness::default(),
            lane: None,
            metadata: RunMetadata::default(),
            prompt: "hi".to_string(),
            prompt_author: None,
            history: Vec::new(),
            history_source: HistorySource::Supplied,
            idempotency_key: None,
            instructions: None,
            mcp_servers: Vec::new(),
            client_tools,
            webhooks: Vec::new(),
        };
        let without = serde_json::to_value(accepted(Vec::new())).unwrap();
        assert!(without.get("client_tools").is_none(), "{without}");

        let read: LifecycleEvent = serde_json::from_value(json!({
            "type": "accepted",
            "agent": "sre",
            "liveness": { "policy": "cancel", "grace_ms": 0 },
            "prompt": "hi"
        }))
        .unwrap();
        let LifecycleEvent::Accepted { client_tools, .. } = read else {
            panic!("expected an accept");
        };
        assert!(client_tools.is_empty());

        let tool = ClientTool {
            name: "Read".to_owned(),
            description: "Reads a file.".to_owned(),
            parameters: json!({ "type": "object", "properties": { "path": { "type": "string" } } }),
        };
        let with = serde_json::to_value(accepted(vec![tool.clone()])).unwrap();
        assert_eq!(
            with["client_tools"],
            json!([{
                "name": "Read",
                "description": "Reads a file.",
                "parameters": { "type": "object", "properties": { "path": { "type": "string" } } }
            }])
        );
        let read: LifecycleEvent = serde_json::from_value(with).unwrap();
        let LifecycleEvent::Accepted { client_tools, .. } = read else {
            panic!("expected an accept");
        };
        assert_eq!(client_tools, [tool]);
    }

    /// An `accepted` with no webhooks writes no `webhooks` field, one stored
    /// before the field existed reads back with none, and one with webhooks
    /// keeps each one's URL and event types.
    #[test]
    fn an_accepted_carries_webhooks_only_when_the_start_named_some() {
        use crate::event_types::EventType;
        use crate::webhooks::Webhook;

        let accepted = |webhooks| LifecycleEvent::Accepted {
            agent: "sre".to_string(),
            liveness: Liveness::default(),
            lane: None,
            metadata: RunMetadata::default(),
            prompt: "hi".to_string(),
            prompt_author: None,
            history: Vec::new(),
            history_source: HistorySource::Supplied,
            idempotency_key: None,
            instructions: None,
            mcp_servers: Vec::new(),
            client_tools: Vec::new(),
            webhooks,
        };
        let without = serde_json::to_value(accepted(Vec::new())).unwrap();
        assert!(without.get("webhooks").is_none(), "{without}");

        let read: LifecycleEvent = serde_json::from_value(json!({
            "type": "accepted",
            "agent": "sre",
            "liveness": { "policy": "cancel", "grace_ms": 0 },
            "prompt": "hi"
        }))
        .unwrap();
        let LifecycleEvent::Accepted { webhooks, .. } = read else {
            panic!("expected an accept");
        };
        assert!(webhooks.is_empty());

        let webhook = Webhook {
            url: "https://hooks.example.com/aura?team=sre".to_owned(),
            events: ["finished", "tool_complete"]
                .into_iter()
                .map(|name| EventType::known(name).expect("an event type"))
                .collect(),
        };
        let with = serde_json::to_value(accepted(vec![webhook.clone()])).unwrap();
        assert_eq!(
            with["webhooks"],
            json!([{
                "url": "https://hooks.example.com/aura?team=sre",
                "events": ["finished", "tool_complete"]
            }])
        );
        let read: LifecycleEvent = serde_json::from_value(with).unwrap();
        let LifecycleEvent::Accepted { webhooks, .. } = read else {
            panic!("expected an accept");
        };
        assert_eq!(webhooks, [webhook]);
    }

    /// Metadata is a JSON object of its pairs, written in key order.
    #[test]
    fn an_accepteds_metadata_is_an_object_in_key_order() {
        let accepted = LifecycleEvent::Accepted {
            agent: "sre".to_string(),
            liveness: Liveness::default(),
            lane: None,
            metadata: RunMetadata::from_iter([
                ("b".to_owned(), "2".to_owned()),
                ("a".to_owned(), "1".to_owned()),
            ]),
            prompt: String::new(),
            prompt_author: None,
            history: Vec::new(),
            history_source: HistorySource::Supplied,
            idempotency_key: None,
            instructions: None,
            mcp_servers: Vec::new(),
            client_tools: Vec::new(),
            webhooks: Vec::new(),
        };
        let json = serde_json::to_string(&accepted).unwrap();
        assert!(json.contains(r#""metadata":{"a":"1","b":"2"}"#), "{json}");
    }

    #[test]
    fn metadata_holds_all_pairs_only_with_the_same_keys_and_values() {
        let pairs = |pairs: &[(&str, &str)]| {
            pairs
                .iter()
                .map(|(key, value)| ((*key).to_owned(), (*value).to_owned()))
                .collect::<RunMetadata>()
        };
        let run = pairs(&[("team", "sre"), ("thread", "t1")]);

        assert!(run.holds_all_pairs(&RunMetadata::default()));
        assert!(run.holds_all_pairs(&pairs(&[("team", "sre")])));
        assert!(run.holds_all_pairs(&run));
        assert!(!run.holds_all_pairs(&pairs(&[("team", "SRE")])));
        assert!(!run.holds_all_pairs(&pairs(&[("team", "sre"), ("thread", "t2")])));
        assert!(!run.holds_all_pairs(&pairs(&[("owner", "sre")])));
        assert!(!RunMetadata::default().holds_all_pairs(&run));
    }

    /// Lists of pairs join into one metadata: commas split pairs, the first
    /// colon splits a pair, keys and values are trimmed and empty entries
    /// skipped. A pair with no colon, an empty key, a repeated key and a
    /// seventeenth pair are refused, each message free of any value.
    #[test]
    fn metadata_reads_from_lists_of_pairs() {
        let read =
            RunMetadata::from_pair_lists([" team : sre ,, url:http://h:1", "note:"]).unwrap();
        assert_eq!(
            read.iter().collect::<Vec<_>>(),
            [("note", ""), ("team", "sre"), ("url", "http://h:1")]
        );
        assert!(RunMetadata::from_pair_lists([]).unwrap().is_empty());

        let seventeen: Vec<String> = (1..=17).map(|n| format!("key{n}:s3cret")).collect();
        for (lists, refused) in [
            (
                vec!["s3cret".to_owned()],
                MetadataPairsError::PairWithoutColon,
            ),
            (vec![":s3cret".to_owned()], MetadataPairsError::EmptyKey),
            (
                vec!["team:sre".to_owned(), "team:s3cret".to_owned()],
                MetadataPairsError::RepeatedKey("team".to_owned()),
            ),
            (vec![seventeen.join(",")], MetadataPairsError::TooManyPairs),
        ] {
            let error = RunMetadata::from_pair_lists(lists.iter().map(String::as_str)).unwrap_err();
            assert_eq!(error, refused);
            assert!(!error.to_string().contains("s3cret"), "{error}");
        }
    }

    /// Debug output names the keys and never the values.
    #[test]
    fn metadata_debug_prints_keys_only() {
        let metadata = RunMetadata::from_iter([("thread".to_owned(), "secret-value".to_owned())]);
        let printed = format!("{metadata:?}");
        assert!(printed.contains("thread"), "{printed}");
        assert!(!printed.contains("secret-value"), "{printed}");
    }

    /// Every terminal event carries the run's cumulative usage at the top
    /// level, as `Finished` does, so cost reads the same way off any of them.
    #[test]
    fn every_terminal_event_carries_usage_the_same_way() {
        let terminal = [
            LifecycleEvent::Parked {
                checkpoint: CheckpointRef::new("c").unwrap(),
                decision_ids: Vec::new(),
                usage: usage(),
            },
            LifecycleEvent::Finished { usage: usage() },
            LifecycleEvent::Cancelled {
                cause: CancelCause::External,
                reason: None,
                usage: usage(),
            },
            LifecycleEvent::Failed {
                error: "boom".to_string(),
                usage: usage(),
            },
        ];
        for event in terminal {
            assert!(event.ends_run());
            let json = serde_json::to_value(&event).unwrap();
            assert_eq!(json["prompt_tokens"], 10, "{json}");
            assert_eq!(json["completion_tokens"], 5, "{json}");
            assert_eq!(json["total_tokens"], 15, "{json}");
        }
    }

    /// A producer that writes an absent liveness as `null` gets the same
    /// default as one that omits it.
    #[test]
    fn a_start_with_a_null_liveness_reads_as_cancel_at_once() {
        let parsed: LifecycleEvent = serde_json::from_value(json!({
            "type": "started",
            "agent": "sre",
            "prompt": "hi",
            "timeout_ms": null,
            "liveness": null
        }))
        .unwrap();

        let LifecycleEvent::Started {
            liveness, timeout, ..
        } = parsed
        else {
            panic!("expected a start");
        };
        assert_eq!(liveness, Liveness::default());
        assert_eq!(timeout, None);
    }

    #[test]
    fn ids_serialize_as_bare_strings() {
        assert_eq!(serde_json::to_value(run_id()).unwrap(), json!(RUN));
        assert_eq!(
            serde_json::to_value(SessionId::new("sess_1").unwrap()).unwrap(),
            json!("sess_1")
        );
        assert_eq!(
            serde_json::to_value(ObserverId::new("obs_1").unwrap()).unwrap(),
            json!("obs_1")
        );
        assert_eq!(
            serde_json::to_value(CheckpointRef::new("parked/run_1.json").unwrap()).unwrap(),
            json!("parked/run_1.json")
        );
    }

    /// A run id is a UUID on the way in as well as out, so an id minted as
    /// anything else is refused at the boundary rather than carried along.
    #[test]
    fn a_run_id_that_is_not_a_uuid_is_refused() {
        assert!(serde_json::from_value::<RunId>(json!("req_1")).is_err());
        assert!("req_1".parse::<RunId>().is_err());
        assert_eq!(
            serde_json::from_value::<RunId>(json!(RUN)).unwrap(),
            run_id()
        );
    }

    /// The nil UUID is the UUID that names nothing, so it is refused on every
    /// path a run id can be built by.
    #[test]
    fn the_nil_uuid_is_not_a_run_id() {
        const NIL: &str = "00000000-0000-0000-0000-000000000000";

        assert_eq!(NIL.parse::<RunId>(), Err(crate::InvalidRunId::Nil));
        assert_eq!(
            RunId::try_from(uuid::Uuid::nil()),
            Err(crate::InvalidRunId::Nil)
        );
        let err = serde_json::from_value::<RunId>(json!(NIL)).unwrap_err();
        assert!(err.to_string().contains("nil UUID"), "got: {err}");
    }

    /// An event id refuses the nil UUID, as a run id does, whether it comes
    /// from a string, a `uuid::Uuid` or JSON.
    #[test]
    fn the_nil_uuid_is_not_a_session_event_id() {
        const NIL: &str = "00000000-0000-0000-0000-000000000000";

        assert_eq!(
            NIL.parse::<SessionEventId>(),
            Err(crate::InvalidSessionEventId::Nil)
        );
        assert_eq!(
            SessionEventId::try_from(uuid::Uuid::nil()),
            Err(crate::InvalidSessionEventId::Nil)
        );
        let err = serde_json::from_value::<SessionEventId>(json!(NIL)).unwrap_err();
        assert!(
            err.to_string()
                .contains("the nil UUID is not a valid event id"),
            "got: {err}"
        );
    }

    /// An event id goes on the wire as its UUID string and reads back as the
    /// same id.
    #[test]
    fn a_session_event_id_round_trips_as_a_uuid_string() {
        assert_eq!(serde_json::to_value(event_id()).unwrap(), json!(EVENT));
        assert_eq!(
            serde_json::from_value::<SessionEventId>(json!(EVENT)).unwrap(),
            event_id()
        );
        assert_eq!(event_id().to_string(), EVENT);

        let minted_id = SessionEventId::mint();
        assert_eq!(
            minted_id.to_string().parse::<SessionEventId>(),
            Ok(minted_id)
        );
        assert!(serde_json::from_value::<SessionEventId>(json!("evt_1")).is_err());
    }

    /// Every event carries its id on the wire, beside its number, and reads
    /// back with it.
    #[test]
    fn a_session_event_serializes_with_its_id() {
        let event = lifecycle(4, LifecycleEvent::ClaimsExhausted);
        let json = serde_json::to_value(&event).unwrap();

        assert_eq!(json["id"], EVENT);
        assert_eq!(json["seq"], 4);
        assert_eq!(roundtrip(&event).id, event_id());
    }

    /// An observer or checkpoint named by a blank string names nothing, so
    /// neither the constructor nor deserialization will build one. Whitespace
    /// is blank too, as it is for a chat session id.
    #[test]
    fn a_blank_observer_or_checkpoint_id_is_refused() {
        let err = ObserverId::new("").unwrap_err();
        assert_eq!(err.to_string(), "ObserverId cannot be blank");
        assert!(CheckpointRef::new(String::new()).is_err());
        assert!(ObserverId::try_from("").is_err());
        assert!(ObserverId::new("   ").is_err());
        assert!(CheckpointRef::try_from(" \t").is_err());

        assert!(serde_json::from_value::<ObserverId>(json!("")).is_err());
        assert!(serde_json::from_value::<CheckpointRef>(json!("")).is_err());
        assert!(serde_json::from_value::<ObserverId>(json!("  ")).is_err());
        assert_eq!(
            serde_json::from_value::<ObserverId>(json!("obs_1")).unwrap(),
            "obs_1"
        );
    }

    /// Like observer and checkpoint ids, a blank session id is rejected by
    /// both the constructor and deserialization.
    #[test]
    fn an_empty_session_id_is_refused() {
        let err = SessionId::new("").unwrap_err();
        assert_eq!(err.to_string(), "SessionId cannot be blank");
        assert!(SessionId::new("  ").is_err());
        assert!(SessionId::try_from(String::new()).is_err());
        assert!(serde_json::from_value::<SessionId>(json!("")).is_err());
        assert_eq!(
            serde_json::from_value::<SessionId>(json!("sess_1")).unwrap(),
            "sess_1"
        );
    }

    #[test]
    fn session_ids_enforce_the_character_bound_at_construction_and_deserialization() {
        let boundary = "é".repeat(SessionId::MAX_CHARS);
        let id = SessionId::new(boundary.clone()).unwrap();
        assert_eq!(id.as_str(), boundary);
        assert_eq!(serde_json::to_value(&id).unwrap(), json!(boundary));
        assert_eq!(
            serde_json::from_value::<SessionId>(json!(boundary)).unwrap(),
            id
        );

        for overlong in [
            format!("{boundary}a"),
            format!("a\0{}", "é".repeat(SessionId::MAX_CHARS - 1)),
        ] {
            assert_eq!(
                SessionId::new(overlong.clone()),
                Err(crate::InvalidSessionId::TooLong)
            );
            assert!(SessionId::try_from(overlong.as_str()).is_err());
            assert!(SessionId::try_from(overlong.clone()).is_err());
            assert!(serde_json::from_value::<SessionId>(json!(overlong)).is_err());
        }
    }

    #[test]
    fn non_empty_returns_none_for_a_blank() {
        assert_eq!(SessionId::non_empty(""), None);
        assert_eq!(SessionId::non_empty(String::new()), None);
        assert_eq!(SessionId::non_empty("  "), None);
        assert_eq!(
            SessionId::non_empty("sess_1"),
            Some(SessionId::new("sess_1").unwrap())
        );
        assert_eq!(
            Some("sess_1".to_string()).and_then(SessionId::non_empty),
            Some(SessionId::new("sess_1").unwrap())
        );
        assert_eq!(Some(String::new()).and_then(SessionId::non_empty), None);
    }

    /// The refusal reaches the envelope: an attach naming an empty observer
    /// does not parse into an event.
    #[test]
    fn an_event_naming_an_empty_observer_does_not_parse() {
        let parsed = serde_json::from_value::<SessionEvent>(json!({
            "session_id": "sess_1",
            "id": EVENT,
            "seq": 1,
            "at": 0,
            "payload": {
                "kind": "lifecycle",
                "event": {
                    "type": "observer_attached",
                    "observer": { "id": "", "kind": "collecting", "presence": false }
                }
            }
        }));
        assert!(parsed.is_err());
    }

    /// Version 7 puts the mint time in the leading bits, which is what lets
    /// ids order by when their runs started.
    #[test]
    fn a_minted_run_id_is_version_7() {
        assert_eq!(RunId::mint().as_uuid().get_version_num(), 7);
        assert_ne!(RunId::mint(), RunId::mint());
    }

    /// Each terminal event maps to its ending, with a cancel's cause and
    /// reason and a failure's error carried over. No other event has an
    /// ending.
    #[test]
    fn every_terminal_event_has_an_ending_and_no_other_does() {
        let expected = [
            (
                LifecycleEvent::Finished { usage: usage() },
                RunEnding::Finished,
            ),
            (
                LifecycleEvent::Parked {
                    checkpoint: CheckpointRef::new("c").unwrap(),
                    decision_ids: Vec::new(),
                    usage: usage(),
                },
                RunEnding::Parked,
            ),
            (
                LifecycleEvent::Cancelled {
                    cause: CancelCause::External,
                    reason: Some("operator stopped it".to_string()),
                    usage: usage(),
                },
                RunEnding::Cancelled {
                    cause: CancelCause::External,
                    reason: Some("operator stopped it".to_string()),
                },
            ),
            (
                LifecycleEvent::Failed {
                    error: "boom".to_string(),
                    usage: usage(),
                },
                RunEnding::Failed {
                    error: "boom".to_string(),
                },
            ),
        ];
        for (event, ending) in expected {
            assert_eq!(event.ending(), Some(ending), "{event:?}");
        }

        let ongoing = [
            LifecycleEvent::Accepted {
                agent: "sre".to_string(),
                liveness: Liveness::default(),
                lane: None,
                metadata: RunMetadata::default(),
                prompt: String::new(),
                prompt_author: None,
                history: Vec::new(),
                history_source: HistorySource::Supplied,
                idempotency_key: None,
                instructions: None,
                mcp_servers: Vec::new(),
                client_tools: Vec::new(),
                webhooks: Vec::new(),
            },
            LifecycleEvent::StopRequested {
                cause: CancelCause::External,
                reason: None,
            },
            LifecycleEvent::Started {
                agent: "sre".to_string(),
                prompt: "hi".to_string(),
                timeout: None,
                liveness: Liveness::default(),
            },
            LifecycleEvent::ObserverAttached {
                observer: observer(ObserverKind::Collecting, false),
                claim_token_hash: None,
            },
            LifecycleEvent::ObserverDetached {
                observer: observer(ObserverKind::Collecting, false),
                because: DetachCause::Released,
            },
            LifecycleEvent::ClaimsExhausted,
            LifecycleEvent::ObserversReset,
            LifecycleEvent::LivenessDecided {
                policy: LivenessPolicy::Continue,
            },
        ];
        for event in ongoing {
            assert_eq!(event.ending(), None, "{event:?}");
        }
    }

    /// A consumer that closes a run's view on its last event must agree with
    /// the vocabulary about which events those are.
    #[test]
    fn only_a_terminal_lifecycle_event_ends_a_run() {
        let ending = [
            LifecycleEvent::Parked {
                checkpoint: CheckpointRef::new("c").unwrap(),
                decision_ids: Vec::new(),
                usage: usage(),
            },
            LifecycleEvent::Finished { usage: usage() },
            LifecycleEvent::Cancelled {
                cause: CancelCause::External,
                reason: None,
                usage: usage(),
            },
            LifecycleEvent::Failed {
                error: "boom".to_string(),
                usage: usage(),
            },
        ];
        for event in ending {
            assert!(event.ends_run(), "{event:?} should end its run");
            assert!(lifecycle(1, event).ends_run());
        }

        let ongoing = [
            LifecycleEvent::Accepted {
                agent: "sre".to_string(),
                liveness: Liveness::default(),
                lane: None,
                metadata: RunMetadata::default(),
                prompt: String::new(),
                prompt_author: None,
                history: Vec::new(),
                history_source: HistorySource::Supplied,
                idempotency_key: None,
                instructions: None,
                mcp_servers: Vec::new(),
                client_tools: Vec::new(),
                webhooks: Vec::new(),
            },
            LifecycleEvent::StopRequested {
                cause: CancelCause::External,
                reason: None,
            },
            LifecycleEvent::Started {
                agent: "sre".to_string(),
                prompt: "hi".to_string(),
                timeout: None,
                liveness: Liveness::default(),
            },
            LifecycleEvent::ObserverAttached {
                observer: observer(ObserverKind::Collecting, false),
                claim_token_hash: None,
            },
            LifecycleEvent::ObserverDetached {
                observer: observer(ObserverKind::Collecting, false),
                because: DetachCause::Released,
            },
            LifecycleEvent::ClaimsExhausted,
            LifecycleEvent::ObserversReset,
            LifecycleEvent::Queued,
            LifecycleEvent::LivenessDecided {
                policy: LivenessPolicy::Continue,
            },
        ];
        for event in ongoing {
            assert!(!event.ends_run(), "{event:?} should not end its run");
        }

        let activity = envelope(
            1,
            Some(run_id()),
            SessionEventPayload::Agent(AgentEvent::new(
                EmittingAgent::single_agent(),
                AgentEventPayload::TextDelta {
                    content: "done".to_string(),
                },
            )),
        );
        assert!(
            !activity.ends_run(),
            "an agent saying it is done is not the run ending"
        );
    }

    /// The agent's `RunParked` and the lifecycle `Parked` both appear in a
    /// parked run's stream, and neither is mistaken for the other.
    #[test]
    fn the_agents_run_parked_and_the_lifecycle_parked_are_distinct() {
        let from_agent = envelope(
            7,
            Some(run_id()),
            SessionEventPayload::Agent(AgentEvent::new(
                EmittingAgent::coordinator(),
                AgentEventPayload::RunParked {
                    run_id: RUN.to_string(),
                    decision_ids: vec!["d1".to_string()],
                    expires_at: "2026-09-24T14:00:00Z".to_string(),
                    iteration: 2,
                },
            )),
        );
        let from_owner = lifecycle(
            8,
            LifecycleEvent::Parked {
                checkpoint: CheckpointRef::new("memory/sess_1/parked/run_1.json").unwrap(),
                decision_ids: Vec::new(),
                usage: usage(),
            },
        );

        let agent_json = serde_json::to_value(&from_agent).unwrap();
        let owner_json = serde_json::to_value(&from_owner).unwrap();
        assert_eq!(agent_json["payload"]["kind"], "agent");
        assert_eq!(
            agent_json["payload"]["event"]["payload"]["type"],
            "run_parked"
        );
        assert_eq!(owner_json["payload"]["kind"], "lifecycle");
        assert_eq!(owner_json["payload"]["event"]["type"], "parked");

        assert!(!from_agent.ends_run());
        assert!(from_owner.ends_run());
    }

    /// A reader older than its producer keeps the stream: a variant it does
    /// not know reads as `Unknown`, and the event's `seq` still counts.
    #[test]
    fn an_unknown_variant_reads_as_unknown_and_keeps_the_envelope() {
        let event: SessionEvent = serde_json::from_value(json!({
            "session_id": "sess_1",
            "run_id": RUN,
            "id": EVENT,
            "seq": 7,
            "at": 0,
            "payload": {
                "kind": "lifecycle",
                "event": { "type": "suspended", "until_ms": 5 }
            }
        }))
        .unwrap();
        assert_eq!(event.seq.get(), 7);
        assert!(matches!(
            event.payload,
            SessionEventPayload::Lifecycle(LifecycleEvent::Unknown)
        ));
        assert!(
            !event.ends_run(),
            "an unknown event is not known to end its run"
        );

        let cancelled: LifecycleEvent = serde_json::from_value(json!({
            "type": "cancelled",
            "cause": "preempted",
            "prompt_tokens": 10,
            "completion_tokens": 5,
            "total_tokens": 15
        }))
        .unwrap();
        assert!(matches!(
            cancelled,
            LifecycleEvent::Cancelled {
                cause: CancelCause::Unknown,
                reason: None,
                ..
            }
        ));

        let started: LifecycleEvent = serde_json::from_value(json!({
            "type": "started",
            "agent": "sre",
            "prompt": "hi",
            "liveness": { "policy": "hibernate", "grace_ms": 1 }
        }))
        .unwrap();
        assert!(matches!(
            started,
            LifecycleEvent::Started {
                liveness: Liveness {
                    policy: LivenessPolicy::Unknown,
                    ..
                },
                ..
            }
        ));

        let detached: LifecycleEvent = serde_json::from_value(json!({
            "type": "observer_detached",
            "observer": { "id": "obs_1", "kind": "mirroring", "presence": false },
            "because": "preempted"
        }))
        .unwrap();
        assert!(matches!(
            detached,
            LifecycleEvent::ObserverDetached {
                observer: Observer {
                    kind: ObserverKind::Unknown,
                    ..
                },
                because: DetachCause::Unknown
            }
        ));
    }

    /// An `Unknown` is read, never written: a relay forwards the bytes it
    /// received rather than re-encoding an event it could not read.
    #[test]
    fn an_unknown_variant_cannot_be_serialized() {
        assert!(serde_json::to_value(LifecycleEvent::Unknown).is_err());
        assert!(serde_json::to_value(CancelCause::Unknown).is_err());
        assert!(serde_json::to_value(LivenessPolicy::Unknown).is_err());
        assert!(serde_json::to_value(ObserverKind::Unknown).is_err());
        assert!(serde_json::to_value(DetachCause::Unknown).is_err());

        let event = envelope(
            7,
            Some(run_id()),
            SessionEventPayload::Lifecycle(LifecycleEvent::Unknown),
        );
        assert!(serde_json::to_value(&event).is_err());
    }

    /// The payload's `kind` is the one tag with no fallback.
    #[test]
    fn an_unknown_payload_kind_is_refused() {
        let parsed = serde_json::from_value::<SessionEvent>(json!({
            "session_id": "sess_1",
            "id": EVENT,
            "seq": 1,
            "at": 0,
            "payload": { "kind": "telemetry", "event": {} }
        }));
        assert!(parsed.is_err());
    }
}
