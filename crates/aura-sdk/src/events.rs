//! A run's events, as a program reads them.

use std::borrow::Cow;
use std::collections::BTreeSet;
use std::fmt;
use std::future::Future;
use std::mem;
use std::pin::Pin;
use std::str::FromStr;
use std::task::{Context, Poll, ready};
use std::time::Duration;

use aura_runtime_proto::aura::runtime::v1 as pb;
use aura_runtime_proto::aura::runtime::v1::__buffa::oneof::{
    agent_event, follow_run_response, lifecycle_event, session_event,
};
use connectrpc::client::{ClientTransport, HttpClient, ServerStream};
use connectrpc::{ConnectError, ErrorCode};
use futures_core::Stream;
use serde::{Deserialize, Serialize};
use tokio::time::{Instant, Sleep};

use crate::client::{Aura, never_reached_aura};
use crate::error::{EventTypeNameError, RunStreamError, TransportError};
use crate::ids::{
    AgentId, CheckpointRef, DecisionId, EventId, Position, RunId, Sequence, ToolCallId, ToolName,
};

/// An event's wire type name, such as `text_delta` or `finished`, as a
/// program names it in a filter or a webhook: lower snake case ASCII.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct EventType(Cow<'static, str>);

impl EventType {
    pub const QUEUED: Self = Self(Cow::Borrowed("queued"));
    pub const TEXT_DELTA: Self = Self(Cow::Borrowed("text_delta"));
    pub const REASONING: Self = Self(Cow::Borrowed("reasoning"));
    pub const TOOL_START: Self = Self(Cow::Borrowed("tool_start"));
    pub const TOOL_COMPLETE: Self = Self(Cow::Borrowed("tool_complete"));
    pub const APPROVAL_PENDING: Self = Self(Cow::Borrowed("approval_pending"));
    pub const COMPLETED: Self = Self(Cow::Borrowed("completed"));
    pub const FINISHED: Self = Self(Cow::Borrowed("finished"));
    pub const CANCELLED: Self = Self(Cow::Borrowed("cancelled"));
    pub const FAILED: Self = Self(Cow::Borrowed("failed"));
    pub const PARKED: Self = Self(Cow::Borrowed("parked"));
}

impl TryFrom<String> for EventType {
    type Error = EventTypeNameError;

    /// Behaviour rule B4, values refused before sending (`BEHAVIOUR.md`).
    fn try_from(text: String) -> Result<Self, EventTypeNameError> {
        let lower_snake_case = |byte: u8| matches!(byte, b'a'..=b'z' | b'0'..=b'9' | b'_');
        if text.is_empty() || !text.bytes().all(lower_snake_case) {
            return Err(EventTypeNameError);
        }
        Ok(Self(Cow::Owned(text)))
    }
}

impl FromStr for EventType {
    type Err = EventTypeNameError;

    fn from_str(text: &str) -> Result<Self, EventTypeNameError> {
        Self::try_from(text.to_owned())
    }
}

impl AsRef<str> for EventType {
    fn as_ref(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for EventType {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

/// A set of event type names: at least one.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EventTypes(BTreeSet<EventType>);

impl EventTypes {
    pub fn new(first: EventType) -> Self {
        Self(BTreeSet::from([first]))
    }

    /// These types and one more.
    pub fn with(mut self, event_type: EventType) -> Self {
        self.0.insert(event_type);
        self
    }

    pub fn contains(&self, event_type: &EventType) -> bool {
        self.0.contains(event_type)
    }

    pub fn iter(&self) -> impl Iterator<Item = &EventType> {
        self.0.iter()
    }
}

/// Which events of a stream a reader asks AURA for, by type.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) enum EventTypeFilter {
    #[default]
    Every,
    Only(EventTypes),
    AllBut(EventTypes),
}

impl EventTypeFilter {
    /// Behaviour rule B11.5 (`BEHAVIOUR.md`): the types for the contract's
    /// `include_types`, empty unless the filter names the only types to send.
    pub(crate) fn include_types(&self) -> Vec<String> {
        match self {
            Self::Only(types) => type_names(types),
            Self::Every | Self::AllBut(_) => Vec::new(),
        }
    }

    /// Behaviour rule B11.5 (`BEHAVIOUR.md`): the types for the contract's
    /// `skip_types`, empty unless the filter names types to leave out.
    pub(crate) fn skip_types(&self) -> Vec<String> {
        match self {
            Self::AllBut(types) => type_names(types),
            Self::Every | Self::Only(_) => Vec::new(),
        }
    }
}

fn type_names(types: &EventTypes) -> Vec<String> {
    types.iter().map(ToString::to_string).collect()
}

/// The type name AURA gave an event kind newer than this client: any text,
/// empty included.
#[derive(Debug, Clone, Default, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct UnknownEventType(String);

impl From<String> for UnknownEventType {
    fn from(text: String) -> Self {
        Self(text)
    }
}

impl AsRef<str> for UnknownEventType {
    fn as_ref(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for UnknownEventType {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

/// Tokens a run used, as the provider billed them.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash)]
pub struct Usage {
    prompt_tokens: u64,
    completion_tokens: u64,
    total_tokens: u64,
}

impl Usage {
    pub(crate) fn from_proto(usage: &pb::Usage) -> Self {
        Self {
            prompt_tokens: usage.prompt_tokens,
            completion_tokens: usage.completion_tokens,
            total_tokens: usage.total_tokens,
        }
    }

    pub fn prompt_tokens(&self) -> u64 {
        self.prompt_tokens
    }

    pub fn completion_tokens(&self) -> u64 {
        self.completion_tokens
    }

    pub fn total_tokens(&self) -> u64 {
        self.total_tokens
    }
}

/// What stopped a cancelled run.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum CancelCause {
    /// The run outlived its timeout.
    Deadline,
    /// A client cancelled it.
    External,
    /// Nobody held the session's claim, under the `cancel` liveness policy.
    Unclaimed,
    /// The server stopped serving runs.
    Shutdown,
    /// A cause newer than this client, with AURA's word for it. Diagnostic
    /// only.
    Unknown(String),
}

/// How a run ended.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Ending {
    Finished {
        usage: Usage,
    },
    Cancelled {
        cause: CancelCause,
        /// The reason the stop gave, as AURA recorded it. Diagnostic only:
        /// any client may have written it.
        reason: Option<String>,
        usage: Usage,
    },
    Failed {
        /// AURA's words for the failure. Diagnostic only: its text is for a
        /// log.
        message: String,
        usage: Usage,
    },
    /// The run stopped to wait, and can be resumed from its checkpoint.
    Parked {
        checkpoint: CheckpointRef,
        usage: Usage,
    },
}

impl Ending {
    pub fn is_finished(&self) -> bool {
        matches!(self, Self::Finished { .. })
    }

    pub fn usage(&self) -> Usage {
        match self {
            Self::Finished { usage }
            | Self::Cancelled { usage, .. }
            | Self::Failed { usage, .. }
            | Self::Parked { usage, .. } => *usage,
        }
    }
}

impl fmt::Display for Ending {
    /// Behaviour rule B18, how an ending reads (`BEHAVIOUR.md`):
    /// `finished`, `cancelled (external): user left`, `failed: provider
    /// returned 500`, `parked`.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Finished { .. } => f.write_str("finished"),
            Self::Cancelled {
                cause,
                reason: Some(reason),
                ..
            } => write!(f, "cancelled ({}): {reason}", cause_word(cause)),
            Self::Cancelled {
                cause,
                reason: None,
                ..
            } => write!(f, "cancelled ({})", cause_word(cause)),
            Self::Failed { message, .. } => write!(f, "failed: {message}"),
            Self::Parked { .. } => f.write_str("parked"),
        }
    }
}

/// A cancel cause in the word AURA gives it.
fn cause_word(cause: &CancelCause) -> &str {
    match cause {
        CancelCause::Deadline => "deadline",
        CancelCause::External => "external",
        CancelCause::Unclaimed => "unclaimed",
        CancelCause::Shutdown => "shutdown",
        CancelCause::Unknown(word) => word,
    }
}

/// How a tool call came out.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ToolOutcome {
    Succeeded {
        result: String,
    },
    Failed {
        error: String,
    },
    /// An outcome newer than this client, with AURA's word for it.
    /// Diagnostic only.
    Unknown(String),
}

/// An event of a kind the contract knows and the SDK does not read for a
/// program, kept whole.
#[derive(Debug, Clone, PartialEq)]
pub struct OtherEvent {
    event_type: EventType,
    event: Box<pb::SessionEvent>,
}

impl OtherEvent {
    pub(crate) fn new(event_type: EventType, event: pb::SessionEvent) -> Self {
        Self {
            event_type,
            event: Box::new(event),
        }
    }

    /// The event's wire type name, such as `worker_phase`.
    pub fn event_type(&self) -> &EventType {
        &self.event_type
    }

    /// The event as the contract's own message, with every field it holds.
    pub fn as_proto(&self) -> &pb::SessionEvent {
        &self.event
    }
}

/// One event of a run, as a program reads it.
#[derive(Debug, Clone, PartialEq)]
pub enum RunEvent {
    /// The run waits behind the session's other runs, and starts once they
    /// have ended.
    Queued,
    /// A piece of the answer as it is written.
    Text {
        agent: AgentId,
        text: String,
    },
    /// A piece of an agent's reasoning.
    Reasoning {
        agent: AgentId,
        text: String,
    },
    ToolStarted {
        agent: AgentId,
        call: ToolCallId,
        tool: ToolName,
    },
    ToolFinished {
        agent: AgentId,
        call: ToolCallId,
        tool: ToolName,
        outcome: ToolOutcome,
        duration: Duration,
    },
    /// A tool call that waits for a person to allow or deny it.
    ApprovalPending {
        agent: AgentId,
        decision: DecisionId,
        tool: ToolName,
        /// The MCP server the tool came from, as AURA names it.
        mcp_server: Option<String>,
        /// The arguments the call would run with.
        arguments: serde_json::Map<String, serde_json::Value>,
        /// When the approval expires, as AURA wrote it: an RFC 3339 time.
        expires_at: String,
    },
    Ended(Ending),
    /// Events AURA no longer holds were skipped here.
    Gap,
    /// A kind this contract knows that the SDK does not read for a program.
    Other(OtherEvent),
    /// A kind newer than this client: its type name and the event's JSON.
    Unknown {
        event_type: UnknownEventType,
        json: String,
    },
}

impl RunEvent {
    /// Behaviour rules B12, B27.3 and B35.2, reading an event, a queued
    /// run's events and a reset of a session's observers (`BEHAVIOUR.md`).
    ///
    /// The kinds a program reads are taken out of the event, and an event of
    /// any other kind the contract knows is kept whole.
    pub(crate) fn from_session_event(mut event: pb::SessionEvent) -> Result<Self, TransportError> {
        let reading = match &mut event.payload {
            None => return Err(unexpected("an event holds no payload")),
            Some(session_event::Payload::Unknown(unknown)) => {
                PayloadReading::Event(unknown_event(unknown))
            }
            Some(session_event::Payload::Agent(agent)) => read_agent_event(agent)?,
            Some(session_event::Payload::Lifecycle(lifecycle)) => read_lifecycle_event(lifecycle)?,
        };
        Ok(match reading {
            PayloadReading::Event(read) => read,
            PayloadReading::KeptWhole(event_type) => {
                Self::Other(OtherEvent::new(event_type, event))
            }
        })
    }
}

/// A payload as the SDK reads it: an event for a program, or the type name
/// of a kind it keeps whole.
enum PayloadReading {
    Event(RunEvent),
    KeptWhole(EventType),
}

/// A message from AURA that does not hold what the contract says it holds.
fn unexpected(diagnostic: &'static str) -> TransportError {
    TransportError::unexpected_response(diagnostic)
}

/// Behaviour rule B12, reading an event (`BEHAVIOUR.md`): a kind newer than
/// the client, whatever its type name.
fn unknown_event(unknown: &mut pb::UnknownEvent) -> RunEvent {
    RunEvent::Unknown {
        event_type: UnknownEventType::from(mem::take(&mut unknown.r#type)),
        json: mem::take(&mut unknown.json),
    }
}

/// The type name of a kind kept whole, which every kind this contract knows
/// has as a valid [`EventType`]. The refusal's words are fixed, since AURA
/// may echo a secret back (B19.5).
fn kept_type(type_name: &str) -> Result<PayloadReading, TransportError> {
    type_name
        .parse()
        .map(PayloadReading::KeptWhole)
        .map_err(|_refusal| unexpected("an event's type name is not an event type"))
}

/// Behaviour rule B12, reading an event (`BEHAVIOUR.md`), for an agent's
/// event. Moves the text of a kind it reads out of the event.
fn read_agent_event(agent: &mut pb::AgentEvent) -> Result<PayloadReading, TransportError> {
    let event = match &mut agent.kind {
        None => return Err(unexpected("an agent event holds no kind")),
        Some(agent_event::Kind::Unknown(unknown)) => unknown_event(unknown),
        Some(agent_event::Kind::TextDelta(delta)) => RunEvent::Text {
            agent: agent_id(&mut agent.agent_id)?,
            text: mem::take(&mut delta.content),
        },
        Some(agent_event::Kind::Reasoning(reasoning)) => RunEvent::Reasoning {
            agent: agent_id(&mut agent.agent_id)?,
            text: mem::take(&mut reasoning.content),
        },
        Some(agent_event::Kind::ToolStart(start)) => RunEvent::ToolStarted {
            agent: agent_id(&mut agent.agent_id)?,
            call: tool_call_id(&mut start.tool_call_id)?,
            tool: tool_name(&mut start.tool_name)?,
        },
        Some(agent_event::Kind::ToolComplete(complete)) => RunEvent::ToolFinished {
            agent: agent_id(&mut agent.agent_id)?,
            call: tool_call_id(&mut complete.tool_call_id)?,
            tool: tool_name(&mut complete.tool_name)?,
            outcome: tool_outcome(complete)?,
            duration: Duration::from_millis(complete.duration_ms),
        },
        Some(agent_event::Kind::ApprovalPending(pending)) => RunEvent::ApprovalPending {
            agent: agent_id(&mut agent.agent_id)?,
            decision: DecisionId::try_from(mem::take(&mut pending.decision_id))
                .map_err(|_refusal| unexpected("an approval's decision id is blank"))?,
            tool: tool_name(&mut pending.tool_name)?,
            mcp_server: pending.tool_namespace.take(),
            arguments: approval_arguments(pending.arguments.as_option())?,
            expires_at: mem::take(&mut pending.expires_at),
        },
        Some(
            agent_event::Kind::SessionInfo(_)
            | agent_event::Kind::McpStatus(_)
            | agent_event::Kind::ToolRequested(_)
            | agent_event::Kind::UsageRecorded(_)
            | agent_event::Kind::ToolUsage(_)
            | agent_event::Kind::Completed(_)
            | agent_event::Kind::Usage(_)
            | agent_event::Kind::ContextUsage(_)
            | agent_event::Kind::ScratchpadUsage(_)
            | agent_event::Kind::PlanCreated(_)
            | agent_event::Kind::TaskStarted(_)
            | agent_event::Kind::TaskCompleted(_)
            | agent_event::Kind::Synthesizing(_)
            | agent_event::Kind::DirectAnswer(_)
            | agent_event::Kind::IterationComplete(_)
            | agent_event::Kind::SkillsRehydrated(_)
            | agent_event::Kind::ToolProgress(_)
            | agent_event::Kind::WorkerPhase(_)
            | agent_event::Kind::ApprovalRequested(_)
            | agent_event::Kind::ApprovalCompleted(_)
            | agent_event::Kind::ClarificationNeeded(_)
            | agent_event::Kind::TaskBlocked(_)
            | agent_event::Kind::RunParked(_)
            | agent_event::Kind::ReplanStarted(_),
        ) => return kept_type(&agent.r#type),
    };
    Ok(PayloadReading::Event(event))
}

/// Behaviour rules B12, B27 and B35, reading an event, queueing a start and
/// a session's observers starting over (`BEHAVIOUR.md`), for a lifecycle
/// event: `queued` and the four endings are read, every other kind kept
/// whole, `observers_reset` among them.
fn read_lifecycle_event(
    lifecycle: &mut pb::LifecycleEvent,
) -> Result<PayloadReading, TransportError> {
    let ending = match &mut lifecycle.kind {
        None => return Err(unexpected("a lifecycle event holds no kind")),
        Some(lifecycle_event::Kind::Unknown(unknown)) => {
            return Ok(PayloadReading::Event(unknown_event(unknown)));
        }
        Some(lifecycle_event::Kind::Queued(_)) => {
            return Ok(PayloadReading::Event(RunEvent::Queued));
        }
        Some(lifecycle_event::Kind::Finished(finished)) => Ending::Finished {
            usage: Usage::from_proto(&finished.usage),
        },
        Some(lifecycle_event::Kind::Cancelled(cancelled)) => Ending::Cancelled {
            cause: cancel_cause(mem::take(&mut cancelled.cause)),
            reason: cancelled.reason.take(),
            usage: Usage::from_proto(&cancelled.usage),
        },
        Some(lifecycle_event::Kind::Failed(failed)) => Ending::Failed {
            message: mem::take(&mut failed.error),
            usage: Usage::from_proto(&failed.usage),
        },
        Some(lifecycle_event::Kind::Parked(parked)) => Ending::Parked {
            checkpoint: CheckpointRef::try_from(mem::take(&mut parked.checkpoint))
                .map_err(|_refusal| unexpected("a parked run's checkpoint is blank"))?,
            usage: Usage::from_proto(&parked.usage),
        },
        Some(
            lifecycle_event::Kind::Accepted(_)
            | lifecycle_event::Kind::Started(_)
            | lifecycle_event::Kind::StopRequested(_)
            | lifecycle_event::Kind::ObserverAttached(_)
            | lifecycle_event::Kind::ObserverDetached(_)
            | lifecycle_event::Kind::ClaimsExhausted(_)
            | lifecycle_event::Kind::ObserversReset(_)
            | lifecycle_event::Kind::LivenessDecided(_),
        ) => return kept_type(&lifecycle.r#type),
    };
    Ok(PayloadReading::Event(RunEvent::Ended(ending)))
}

fn agent_id(text: &mut String) -> Result<AgentId, TransportError> {
    AgentId::try_from(mem::take(text))
        .map_err(|_refusal| unexpected("an agent event's agent id is blank"))
}

fn tool_call_id(text: &mut String) -> Result<ToolCallId, TransportError> {
    ToolCallId::try_from(mem::take(text))
        .map_err(|_refusal| unexpected("a tool event's call id is blank"))
}

fn tool_name(text: &mut String) -> Result<ToolName, TransportError> {
    ToolName::try_from(mem::take(text))
        .map_err(|_refusal| unexpected("a tool event's tool name is blank"))
}

/// Behaviour rule B33, answering an approval (`BEHAVIOUR.md`): an
/// approval's arguments as a JSON object, an empty one when AURA gives none.
fn approval_arguments(
    arguments: Option<&impl Serialize>,
) -> Result<serde_json::Map<String, serde_json::Value>, TransportError> {
    match arguments.map(serde_json::to_value) {
        None => Ok(serde_json::Map::new()),
        Some(Ok(serde_json::Value::Object(object))) => Ok(object),
        Some(_) => Err(unexpected("an approval's arguments are not a JSON object")),
    }
}

/// Behaviour rule B12, reading an event (`BEHAVIOUR.md`): `success` holds
/// the tool's result and `failure` its error, and an outcome word newer than
/// the client is kept with the word.
fn tool_outcome(complete: &mut pb::ToolComplete) -> Result<ToolOutcome, TransportError> {
    match complete.outcome.as_str() {
        "success" => complete
            .result
            .take()
            .map(|result| ToolOutcome::Succeeded { result })
            .ok_or_else(|| unexpected("a tool call that succeeded holds no result")),
        "failure" => complete
            .error
            .take()
            .map(|error| ToolOutcome::Failed { error })
            .ok_or_else(|| unexpected("a tool call that failed holds no error")),
        _ => Ok(ToolOutcome::Unknown(mem::take(&mut complete.outcome))),
    }
}

/// Behaviour rule B12, reading an event (`BEHAVIOUR.md`): a cause word newer
/// than the client is kept with the word.
fn cancel_cause(word: String) -> CancelCause {
    match word.as_str() {
        "deadline" => CancelCause::Deadline,
        "external" => CancelCause::External,
        "unclaimed" => CancelCause::Unclaimed,
        "shutdown" => CancelCause::Shutdown,
        _ => CancelCause::Unknown(word),
    }
}

/// Where an event sits on its session's stream: its id and its number.
pub(crate) fn event_position(event: &pb::SessionEvent) -> Result<Position, TransportError> {
    Ok(Position {
        event: EventId::try_from(event.id.as_str())
            .map_err(|_refusal| unexpected("an event's id is blank"))?,
        sequence: Sequence::try_from(event.seq)
            .map_err(|_refusal| unexpected("an event's number is zero"))?,
    })
}

/// Where a reader of one run's events is: the run, and the last event read,
/// if any. A program saves it to read on later from the same place.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct ResumePoint {
    pub run: RunId,
    pub after: Option<Position>,
}

/// A run's events from a position on, read again after a dropped
/// connection.
pub struct RunEvents {
    aura: Aura,
    run: RunId,
    position: Option<Position>,
    filter: EventTypeFilter,
    connection: Connection,
    reopen_wait: ReopenWait,
    /// When AURA last served this read.
    aura_served_at: Instant,
}

/// How long a stream may send nothing, heartbeats included, before it is
/// taken as dropped: three of AURA's 15s heartbeats.
pub(crate) const SILENCE_LIMIT: Duration = Duration::from_secs(45);

/// The wait before the first try to open a stream again.
const FIRST_REOPEN_WAIT: Duration = Duration::from_secs(1);

/// The longest wait between two tries to open a stream again.
const LONGEST_REOPEN_WAIT: Duration = Duration::from_secs(30);

/// The wait before the next try to open a stream again.
pub(crate) struct ReopenWait(Duration);

impl ReopenWait {
    pub(crate) fn first() -> Self {
        Self(FIRST_REOPEN_WAIT)
    }

    /// Behaviour rule B9.2 (`BEHAVIOUR.md`): the wait before this try, and
    /// twice that, up to 30s, before the one after it.
    pub(crate) fn next(&mut self) -> Duration {
        let wait = self.0;
        self.0 = (wait * 2).min(LONGEST_REOPEN_WAIT);
        wait
    }
}

/// A timer that fires once a stream has sent nothing for [`SILENCE_LIMIT`].
pub(crate) fn silence_timer() -> Pin<Box<Sleep>> {
    Box::pin(tokio::time::sleep(SILENCE_LIMIT))
}

/// A future boxed so the stream that holds it is `Unpin`.
pub(crate) type Pending<T> = Pin<Box<dyn Future<Output = T> + Send>>;

/// An open stream of a run's events, as the transport reads it.
type FollowStream = ServerStream<
    <HttpClient as ClientTransport>::ResponseBody,
    pb::__buffa::view::FollowRunResponseView<'static>,
>;

/// One read of an open stream: the stream, to read on, and what it gave.
struct MessageRead {
    stream: FollowStream,
    message: Result<Option<pb::FollowRunResponse>, ConnectError>,
}

/// Where a reader of a run's events is with its stream from AURA.
enum Connection {
    NotOpened,
    /// Waiting to open the stream again.
    Waiting(Pin<Box<Sleep>>),
    Opening {
        open: Pending<Result<FollowStream, ConnectError>>,
        silence: Pin<Box<Sleep>>,
    },
    Reading {
        read: Pending<MessageRead>,
        silence: Pin<Box<Sleep>>,
        opened: StreamOpened,
    },
    Ended,
}

/// When the stream being read opened, and when AURA had last served the
/// read before it.
#[derive(Debug, Clone, Copy)]
struct StreamOpened {
    at: Instant,
    aura_served_before: Instant,
}

/// Why a stream stopped before AURA ended it cleanly.
enum StreamStop {
    /// The call failed, or the stream broke off.
    Failed(ConnectError),
    /// The stream sent nothing for [`SILENCE_LIMIT`].
    Silent,
    /// AURA closed the stream on purpose, naming where to reopen.
    Closing(pb::StreamClosing),
}

impl RunEvents {
    pub(crate) fn new(
        aura: Aura,
        run: RunId,
        position: Option<Position>,
        filter: EventTypeFilter,
    ) -> Self {
        Self {
            aura,
            run,
            position,
            filter,
            connection: Connection::NotOpened,
            reopen_wait: ReopenWait::first(),
            aura_served_at: Instant::now(),
        }
    }

    /// Opens the stream, with a new timer for its silence.
    fn start_opening(&mut self) {
        self.connection = Connection::Opening {
            open: self.open(),
            silence: silence_timer(),
        };
    }

    /// Opens the run's stream after the reader's position, with its filter.
    ///
    /// Behaviour rules B8, positions in pairs, and B11.5, a filter by type
    /// (`BEHAVIOUR.md`): the event's id and number go together, or neither
    /// does, and every open, a reopen included, sends the same filter.
    fn open(&self) -> Pending<Result<FollowStream, ConnectError>> {
        let request = pb::FollowRunRequest {
            run_id: self.run.to_string(),
            after: self
                .position
                .as_ref()
                .map(|position| pb::EventRef {
                    id: position.event.to_string(),
                    seq: position.sequence.get().get(),
                    ..Default::default()
                })
                .into(),
            include_types: self.filter.include_types(),
            skip_types: self.filter.skip_types(),
            ..Default::default()
        };
        let aura = self.aura.clone();
        Box::pin(async move { aura.rpc().follow_run(request).await })
    }

    /// Behaviour rules B22.1 and B22.5 (`BEHAVIOUR.md`): notes that AURA
    /// served the read with the given message, unless it closes a stream that
    /// opened less than 45s ago. Such a stream was not served, so the read
    /// goes back to when AURA last served it before the stream opened.
    fn note_served(&mut self, message: &pb::FollowRunResponse, opened: StreamOpened) {
        self.aura_served_at = match message.item {
            Some(follow_run_response::Item::Closing(_)) if opened.at.elapsed() < SILENCE_LIMIT => {
                opened.aura_served_before
            }
            _ => Instant::now(),
        };
    }

    /// Behaviour rules B8, B10, B11 and B12 (`BEHAVIOUR.md`): one message of
    /// the stream, as the item it gives the program, if any.
    ///
    /// An event read moves the reader's position to it. A heartbeat gives
    /// nothing, and so does a message of a kind newer than the client,
    /// which reads with no item (B10.3). An event that cannot be read ends
    /// the stream with the error.
    fn read_message(&mut self, message: pb::FollowRunResponse) -> Option<<Self as Stream>::Item> {
        match message.item {
            None => None,
            Some(follow_run_response::Item::Event(event)) => {
                match event_position(&event).and_then(|position| {
                    RunEvent::from_session_event(*event).map(|read| (position, read))
                }) {
                    Ok((position, read)) => {
                        self.position = Some(position);
                        Some(Ok(read))
                    }
                    Err(error) => self.end_with(error.into()),
                }
            }
            Some(follow_run_response::Item::Gap(_)) => Some(Ok(RunEvent::Gap)),
            Some(follow_run_response::Item::Heartbeat(_)) => None,
            Some(follow_run_response::Item::Closing(closing)) => {
                self.stopped(StreamStop::Closing(*closing))
            }
        }
    }

    /// The stream stopped: it reopens, or ends with the error no try can
    /// change.
    fn stopped(&mut self, stop: StreamStop) -> Option<<Self as Stream>::Item> {
        self.reopen_or_refuse(stop)
            .and_then(|error| self.end_with(error))
    }

    /// Behaviour rules B9 to B11 (`BEHAVIOUR.md`): after a stream that broke
    /// off or that AURA closed, sets the reader to open it again after its
    /// position, or gives the refusal that ends it.
    ///
    /// A stream AURA closed reopens after the event its closing names, or
    /// after the reader's position when it names none. A silent stream
    /// reopens as a dropped one does.
    fn reopen_or_refuse(&mut self, stop: StreamStop) -> Option<RunStreamError> {
        match stop {
            StreamStop::Failed(error) => {
                if let Some(refusal) = stream_refusal(&error) {
                    return Some(refusal);
                }
            }
            StreamStop::Silent => {}
            StreamStop::Closing(closing) => {
                if let Some(resume_after) = closing.resume_after.into_option() {
                    match position_from_ref(&resume_after) {
                        Ok(position) => self.position = Some(position),
                        Err(error) => return Some(error.into()),
                    }
                }
            }
        }
        self.connection =
            Connection::Waiting(Box::pin(tokio::time::sleep(self.reopen_wait.next())));
        None
    }

    /// Ends the stream with the given error, as the last item it gives.
    fn end_with(&mut self, error: RunStreamError) -> Option<<Self as Stream>::Item> {
        self.connection = Connection::Ended;
        Some(Err(error))
    }

    pub fn run(&self) -> &RunId {
        &self.run
    }

    /// When AURA last served this read: sent a message on its stream, or
    /// when the read was made, if it has sent none.
    pub(crate) fn aura_served_at(&self) -> Instant {
        self.aura_served_at
    }

    /// The last event read, or the position the stream opened after.
    pub fn position(&self) -> Option<&Position> {
        self.position.as_ref()
    }

    /// The run and the last event read, for [`Aura::resume`].
    pub fn resume_point(&self) -> ResumePoint {
        ResumePoint {
            run: self.run.clone(),
            after: self.position.clone(),
        }
    }
}

impl Stream for RunEvents {
    type Item = Result<RunEvent, RunStreamError>;

    /// Behaviour rules B8 to B12 and B22 (`BEHAVIOUR.md`): positions in
    /// pairs, reopening, silence, closing and gaps, reading an event, and
    /// when AURA last served the read.
    ///
    /// Opens the stream on the first poll and reads it message by message.
    /// A stream AURA ends cleanly ends the reader. One that fails, that
    /// sends nothing for 45s, or that AURA closes, goes to
    /// `reopen_or_refuse`. Each message restarts the silence timer and goes
    /// to `note_served`, and an item for the program puts the wait before a
    /// reopen back to 1s.
    fn poll_next(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        let this = self.get_mut();
        loop {
            let stop = match &mut this.connection {
                Connection::NotOpened => {
                    this.start_opening();
                    continue;
                }
                Connection::Waiting(wait) => {
                    ready!(wait.as_mut().poll(cx));
                    this.start_opening();
                    continue;
                }
                Connection::Opening { open, silence } => {
                    match ready!(poll_unless_silent(open, silence, cx)) {
                        Some(Ok(stream)) => {
                            this.connection = Connection::Reading {
                                read: next_message(stream),
                                silence: silence_timer(),
                                opened: StreamOpened {
                                    at: Instant::now(),
                                    aura_served_before: this.aura_served_at,
                                },
                            };
                            continue;
                        }
                        Some(Err(error)) => StreamStop::Failed(error),
                        None => StreamStop::Silent,
                    }
                }
                Connection::Reading {
                    read,
                    silence,
                    opened,
                } => match ready!(poll_unless_silent(read, silence, cx)) {
                    Some(MessageRead {
                        stream,
                        message: Ok(Some(message)),
                    }) => {
                        *read = next_message(stream);
                        silence.as_mut().reset(Instant::now() + SILENCE_LIMIT);
                        let opened = *opened;
                        this.note_served(&message, opened);
                        match this.read_message(message) {
                            Some(Ok(event)) => {
                                this.reopen_wait = ReopenWait::first();
                                return Poll::Ready(Some(Ok(event)));
                            }
                            Some(Err(error)) => return Poll::Ready(Some(Err(error))),
                            None => continue,
                        }
                    }
                    Some(MessageRead {
                        message: Ok(None), ..
                    }) => {
                        this.connection = Connection::Ended;
                        continue;
                    }
                    Some(MessageRead {
                        message: Err(error),
                        ..
                    }) => StreamStop::Failed(error),
                    None => StreamStop::Silent,
                },
                Connection::Ended => return Poll::Ready(None),
            };
            if let Some(item) = this.stopped(stop) {
                return Poll::Ready(Some(item));
            }
        }
    }
}

/// Polls a stream's pending work, or gives `None` once its silence timer
/// has fired first.
pub(crate) fn poll_unless_silent<T>(
    work: &mut Pending<T>,
    silence: &mut Pin<Box<Sleep>>,
    cx: &mut Context<'_>,
) -> Poll<Option<T>> {
    if let Poll::Ready(done) = work.as_mut().poll(cx) {
        return Poll::Ready(Some(done));
    }
    silence.as_mut().poll(cx).map(|()| None)
}

/// Behaviour rule B9.3 (`BEHAVIOUR.md`): the refusal that ends a run's
/// stream, or `None` for a failure a later try can get past.
///
/// A refusal is read by its code alone: over gRPC one sent before the
/// stream's first message carries no `ErrorDetail`. A call that never
/// reached AURA, and AURA's `UNAVAILABLE` (shutting down, or its store),
/// are tried again. A refusal keeps none of AURA's words (B19.4).
fn stream_refusal(error: &ConnectError) -> Option<RunStreamError> {
    if never_reached_aura(error) {
        return None;
    }
    match error.code {
        ErrorCode::Unavailable => None,
        ErrorCode::NotFound => Some(RunStreamError::RunNotFound),
        ErrorCode::InvalidArgument => Some(RunStreamError::Refused),
        code => Some(RunStreamError::Internal {
            code: code.as_str(),
        }),
    }
}

/// The position a closing names to reopen after.
pub(crate) fn position_from_ref(event: &pb::EventRef) -> Result<Position, TransportError> {
    Ok(Position {
        event: EventId::try_from(event.id.as_str())
            .map_err(|_refusal| unexpected("a closing's event id is blank"))?,
        sequence: Sequence::try_from(event.seq)
            .map_err(|_refusal| unexpected("a closing's event number is zero"))?,
    })
}

/// Reads the next message of an open stream.
fn next_message(mut stream: FollowStream) -> Pending<MessageRead> {
    Box::pin(async move {
        let message = stream
            .message::<pb::FollowRunResponse>()
            .await
            .map(|read| read.map(|message| message.to_owned_message()));
        MessageRead { stream, message }
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn events_after(position: Option<Position>) -> RunEvents {
        let aura = Aura::builder("http://127.0.0.1:1".parse().expect("a base URL"))
            .build()
            .expect("a client");
        let run = RunId::try_from("01a26c27-6715-78c0-b5c4-cfbcdeffeec5").expect("a run id");
        RunEvents::new(aura, run, position, EventTypeFilter::Every)
    }

    fn position_at(id: &str, number: u64) -> Position {
        Position {
            event: EventId::try_from(id).expect("an event id"),
            sequence: Sequence::try_from(number).expect("a sequence number"),
        }
    }

    #[test]
    fn the_position_is_where_the_read_opened_until_an_event_is_read() {
        let opened_after = position_at("01a26c27-6d49-7640-a747-446bd3f53db1", 4);
        let mut events = events_after(Some(opened_after.clone()));
        assert_eq!(events.position(), Some(&opened_after));

        let heartbeat = pb::FollowRunResponse {
            item: Some(follow_run_response::Item::Heartbeat(Box::default())),
            ..Default::default()
        };
        assert!(events.read_message(heartbeat).is_none());
        assert_eq!(events.position(), Some(&opened_after));

        let text = pb::SessionEvent {
            session_id: "cs_17da359a8f64504a9a8460d7dd8b6450".to_owned(),
            run_id: Some("01a26c27-6715-78c0-b5c4-cfbcdeffeec5".to_owned()),
            id: "01a26c27-73d6-7be0-b285-526cc5ba9d44".to_owned(),
            seq: 5,
            payload: Some(session_event::Payload::Agent(Box::new(pb::AgentEvent {
                agent_id: "main".to_owned(),
                r#type: "text_delta".to_owned(),
                kind: Some(agent_event::Kind::TextDelta(Box::new(pb::TextDelta {
                    content: "The".to_owned(),
                    ..Default::default()
                }))),
                ..Default::default()
            }))),
            ..Default::default()
        };
        let read = events.read_message(pb::FollowRunResponse {
            item: Some(follow_run_response::Item::Event(Box::new(text))),
            ..Default::default()
        });
        assert!(matches!(read, Some(Ok(RunEvent::Text { .. }))), "{read:?}");
        let after_the_event = position_at("01a26c27-73d6-7be0-b285-526cc5ba9d44", 5);
        assert_eq!(events.position(), Some(&after_the_event));
        assert_eq!(events.resume_point().after, Some(after_the_event));
    }

    /// A transport failure the client library raises itself, such as its own
    /// timeout, carries its cause as a source whatever its code.
    fn raised_by_the_transport(code: ErrorCode) -> ConnectError {
        ConnectError::new(code, "the request timed out")
            .with_source(std::io::Error::from(std::io::ErrorKind::TimedOut))
    }

    #[test]
    fn a_follow_that_never_reached_aura_is_tried_again_whatever_its_code() {
        for code in [
            ErrorCode::DeadlineExceeded,
            ErrorCode::Internal,
            ErrorCode::NotFound,
        ] {
            assert!(
                stream_refusal(&raised_by_the_transport(code)).is_none(),
                "{code:?} raised by the transport"
            );
        }
        assert!(matches!(
            stream_refusal(&ConnectError::new(ErrorCode::Internal, "refused")),
            Some(RunStreamError::Internal { code: "internal" })
        ));
        assert!(matches!(
            stream_refusal(&ConnectError::new(ErrorCode::NotFound, "refused")),
            Some(RunStreamError::RunNotFound)
        ));
    }
}
