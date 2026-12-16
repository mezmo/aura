//! Watching what the runtime tells an operator: journals that keep
//! refusing an event their session owes them, and starts refused before
//! their run was admitted.

use std::collections::BTreeSet;
use std::mem;
use std::pin::Pin;
use std::task::{Context, Poll, ready};

use aura_runtime_proto::aura::runtime::v1 as pb;
use aura_runtime_proto::aura::runtime::v1::__buffa::oneof::{
    runtime_event, watch_runtime_response,
};
use connectrpc::client::{ClientTransport, HttpClient, ServerStream};
use connectrpc::{ConnectError, ErrorCode};
use futures_core::Stream;
use http::StatusCode;

use super::connection::{Connection, MessageRead, StreamOutcome};
use super::{MissedStretches, session_id, unexpected};
use crate::client::{Aura, never_reached_aura};
use crate::error::{RuntimeWatchError, TransportError};
use crate::events::{EventType, Pending, UnknownEventType};
use crate::ids::{AgentName, EventId, RunId, SessionId};

/// The type of a runtime event, as a program names it in a filter.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum RuntimeEventType {
    SessionJournalStalled,
    StartRefused,
}

impl RuntimeEventType {
    /// The type's name on the wire.
    fn as_str(self) -> &'static str {
        match self {
            Self::SessionJournalStalled => "session_journal_stalled",
            Self::StartRefused => "start_refused",
        }
    }
}

/// A set of runtime event types: at least one.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RuntimeEventTypes(BTreeSet<RuntimeEventType>);

impl RuntimeEventTypes {
    pub fn new(first: RuntimeEventType) -> Self {
        Self(BTreeSet::from([first]))
    }

    /// These types and one more.
    pub fn with(mut self, event_type: RuntimeEventType) -> Self {
        self.0.insert(event_type);
        self
    }

    pub fn contains(&self, event_type: RuntimeEventType) -> bool {
        self.0.contains(&event_type)
    }

    fn names(&self) -> Vec<String> {
        self.0.iter().map(|kind| kind.as_str().to_owned()).collect()
    }
}

/// Which runtime events the watch asks AURA for, by type.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub enum RuntimeEventFilter {
    #[default]
    Every,
    Only(RuntimeEventTypes),
    AllBut(RuntimeEventTypes),
}

impl RuntimeEventFilter {
    /// Behaviour rule B40.1 (`BEHAVIOUR.md`): the request that opens the
    /// watch, the filter's types as `include_types` or `skip_types`, never
    /// both.
    fn request(&self) -> pb::WatchRuntimeRequest {
        let (include_types, skip_types) = match self {
            Self::Every => (Vec::new(), Vec::new()),
            Self::Only(types) => (types.names(), Vec::new()),
            Self::AllBut(types) => (Vec::new(), types.names()),
        };
        pb::WatchRuntimeRequest {
            include_types,
            skip_types,
            ..Default::default()
        }
    }
}

/// The kind of a journal store's refusal, as AURA names it.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum StoreRefusalClass {
    BackendUnavailable,
    InvalidUrl,
    Connect,
    ConnectTimeout,
    Request,
    /// A refusal a later try can get through.
    Recoverable,
    Decode,
    /// Another writer appended to the session's journal.
    Conflict,
    /// A class newer than this client, with AURA's word for it. Diagnostic
    /// only.
    Unknown(String),
}

impl StoreRefusalClass {
    /// Behaviour rule B40.4 (`BEHAVIOUR.md`): a word newer than the client
    /// is kept with the word.
    fn from_word(word: String) -> Self {
        match word.as_str() {
            "backend_unavailable" => Self::BackendUnavailable,
            "invalid_url" => Self::InvalidUrl,
            "connect" => Self::Connect,
            "connect_timeout" => Self::ConnectTimeout,
            "request" => Self::Request,
            "recoverable" => Self::Recoverable,
            "decode" => Self::Decode,
            "conflict" => Self::Conflict,
            _ => Self::Unknown(word),
        }
    }
}

/// Where a refused start came in.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum StartIngress {
    /// `POST /aura/runs`.
    RunsApi,
    /// A chat completion.
    ChatCompletions,
    /// `StartRun` on the runtime contract, as this SDK starts runs.
    RuntimeService,
    /// An ingress newer than this client, with AURA's word for it.
    /// Diagnostic only.
    Unknown(String),
}

impl StartIngress {
    /// Behaviour rule B40.4 (`BEHAVIOUR.md`): a word newer than the client
    /// is kept with the word.
    fn from_word(word: String) -> Self {
        match word.as_str() {
            "runs_api" => Self::RunsApi,
            "chat_completions" => Self::ChatCompletions,
            "runtime_service" => Self::RuntimeService,
            _ => Self::Unknown(word),
        }
    }
}

/// Why AURA refused a start before its run was admitted.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum RefusedStartReason {
    /// The request does not parse, or is not a start AURA takes.
    InvalidRequest,
    AgentNotFound,
    /// Several agents are loaded, and the start named none.
    AgentRequired,
    /// The session, or every lane of the conversation, has a run going.
    SessionBusy,
    /// The session's claim is held with another token.
    SessionClaimed,
    /// The session's newest run is another agent's.
    AgentMismatch,
    /// The start offers client tools to an agent that takes none.
    ClientToolsNotTaken,
    /// The agent does not connect an MCP server the start names.
    McpServerNotAllowed,
    /// The agent cannot honour the liveness policy the start asks for.
    LivenessPolicyUnsupported,
    ShuttingDown,
    /// The session store refused a write the start needed.
    StoreUnavailable,
    InternalError,
    /// A reason newer than this client, with AURA's word for it.
    /// Diagnostic only.
    Unknown(String),
}

impl RefusedStartReason {
    /// Behaviour rule B40.4 (`BEHAVIOUR.md`): a word newer than the client
    /// is kept with the word.
    fn from_word(word: String) -> Self {
        match word.as_str() {
            "invalid_request" => Self::InvalidRequest,
            "agent_not_found" => Self::AgentNotFound,
            "agent_required" => Self::AgentRequired,
            "session_busy" => Self::SessionBusy,
            "session_claimed" => Self::SessionClaimed,
            "agent_mismatch" => Self::AgentMismatch,
            "client_tools_not_taken" => Self::ClientToolsNotTaken,
            "mcp_server_not_allowed" => Self::McpServerNotAllowed,
            "liveness_policy_unsupported" => Self::LivenessPolicyUnsupported,
            "shutting_down" => Self::ShuttingDown,
            "store_unavailable" => Self::StoreUnavailable,
            "internal_error" => Self::InternalError,
            _ => Self::Unknown(word),
        }
    }
}

/// A journal store refused, again, an event a session owes its journal.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SessionJournalStalled {
    session: SessionId,
    run: Option<RunId>,
    event: EventId,
    event_type: Option<EventType>,
    attempt: u32,
    refusal_class: StoreRefusalClass,
}

impl SessionJournalStalled {
    /// Behaviour rules B40.2, B40.4 and B40.6 (`BEHAVIOUR.md`): the stall as
    /// AURA sent it, its ids and its event type read as a program's are,
    /// and its refusal class kept whatever its word.
    fn from_proto(stalled: &mut pb::SessionJournalStalled) -> Result<Self, TransportError> {
        Ok(Self {
            session: session_id(&stalled.session_id)?,
            run: stalled
                .run_id
                .as_deref()
                .map(|run| {
                    RunId::try_from(run)
                        .map_err(|_refusal| unexpected("a stalled journal's run is not a run id"))
                })
                .transpose()?,
            event: EventId::try_from(mem::take(&mut stalled.event_id))
                .map_err(|_refusal| unexpected("a stalled journal's event is not an event id"))?,
            event_type: stalled
                .event_type
                .take()
                .map(|name| {
                    EventType::try_from(name).map_err(|_refusal| {
                        unexpected("a stalled journal's event type is not an event type")
                    })
                })
                .transpose()?,
            attempt: stalled.attempt,
            refusal_class: StoreRefusalClass::from_word(mem::take(&mut stalled.refusal_class)),
        })
    }

    pub fn session(&self) -> &SessionId {
        &self.session
    }

    /// The run the refused event belongs to.
    pub fn run(&self) -> Option<&RunId> {
        self.run.as_ref()
    }

    /// The id the refused event has once it lands on the session's stream.
    pub fn event(&self) -> &EventId {
        &self.event
    }

    /// The refused event's type.
    pub fn event_type(&self) -> Option<&EventType> {
        self.event_type.as_ref()
    }

    /// The try's number among the event's tries, from 1.
    pub fn attempt(&self) -> u32 {
        self.attempt
    }

    pub fn refusal_class(&self) -> &StoreRefusalClass {
        &self.refusal_class
    }
}

/// A start AURA refused before its run was admitted.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RefusedStart {
    ingress: StartIngress,
    session: Option<SessionId>,
    agent: Option<AgentName>,
    reason: RefusedStartReason,
    status: StatusCode,
}

impl RefusedStart {
    /// Behaviour rules B40.3 to B40.6 (`BEHAVIOUR.md`): the refused start as
    /// AURA sent it, its words kept whatever they are, a blank agent read as
    /// none, and its status as an HTTP status.
    fn from_proto(refused: &mut pb::StartRefused) -> Result<Self, TransportError> {
        let status = u16::try_from(refused.status)
            .ok()
            .and_then(|status| StatusCode::from_u16(status).ok())
            .ok_or_else(|| unexpected("a refused start's status is not an HTTP status"))?;
        Ok(Self {
            ingress: StartIngress::from_word(mem::take(&mut refused.ingress)),
            session: refused.session_id.as_deref().map(session_id).transpose()?,
            agent: refused
                .agent
                .take()
                .and_then(|agent| AgentName::try_from(agent).ok()),
            reason: RefusedStartReason::from_word(mem::take(&mut refused.reason)),
            status,
        })
    }

    pub fn ingress(&self) -> &StartIngress {
        &self.ingress
    }

    /// The session the start named.
    pub fn session(&self) -> Option<&SessionId> {
        self.session.as_ref()
    }

    /// The agent the start named, or on a chat completion the model it
    /// named.
    pub fn agent(&self) -> Option<&AgentName> {
        self.agent.as_ref()
    }

    pub fn reason(&self) -> &RefusedStartReason {
        &self.reason
    }

    /// The HTTP status the refusal was answered with, or for a start on the
    /// runtime contract the one `POST /aura/runs` answers the same refusal
    /// with.
    pub fn status(&self) -> StatusCode {
        self.status
    }
}

/// What the runtime tells an operator.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RuntimeEvent {
    SessionJournalStalled(SessionJournalStalled),
    StartRefused(RefusedStart),
    /// A kind newer than this client: its type name and the event's JSON.
    Unknown {
        event_type: UnknownEventType,
        json: String,
    },
}

impl RuntimeEvent {
    /// Behaviour rules B40.2, B40.3 and B40.7 (`BEHAVIOUR.md`): one runtime
    /// event, of a kind this client reads or a newer one.
    fn from_proto(mut event: pb::RuntimeEvent) -> Result<Self, TransportError> {
        match &mut event.kind {
            None => Err(unexpected("a runtime event holds no kind")),
            Some(runtime_event::Kind::SessionJournalStalled(stalled)) => Ok(
                Self::SessionJournalStalled(SessionJournalStalled::from_proto(stalled)?),
            ),
            Some(runtime_event::Kind::StartRefused(refused)) => {
                Ok(Self::StartRefused(RefusedStart::from_proto(refused)?))
            }
            Some(runtime_event::Kind::Unknown(unknown)) => Ok(Self::Unknown {
                event_type: UnknownEventType::from(mem::take(&mut unknown.r#type)),
                json: mem::take(&mut unknown.json),
            }),
        }
    }
}

/// What the runtime watch read next.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RuntimeActivity {
    Event(RuntimeEvent),
    /// Runtime events were skipped here, and how many, as far as AURA
    /// counted them.
    Missed {
        missed_events: Option<u64>,
    },
}

/// What the runtime tells an operator, from the moment the watch opens.
pub struct RuntimeWatch {
    aura: Aura,
    filter: RuntimeEventFilter,
    connection: Connection<RuntimeStream, pb::WatchRuntimeResponse>,
    missed: MissedStretches<RuntimeActivity>,
}

impl RuntimeWatch {
    pub(crate) fn new(aura: Aura, filter: RuntimeEventFilter) -> Self {
        Self {
            aura,
            filter,
            connection: Connection::new(),
            missed: MissedStretches::new(),
        }
    }

    /// Behaviour rules B40.7, B40.8 and B40.10 (`BEHAVIOUR.md`): one message
    /// of the stream, as the item it gives the program, if any.
    ///
    /// An event gives the event, and a `resync` gives `Missed` with AURA's
    /// count. A heartbeat gives nothing, and so does a message of a kind
    /// newer than the client, which reads with no item. A message that
    /// cannot be read ends the watch with the error.
    fn read_message(
        &mut self,
        message: pb::WatchRuntimeResponse,
    ) -> Option<<Self as Stream>::Item> {
        self.missed.message_read();
        let activity = match message.item {
            None => return None,
            Some(watch_runtime_response::Item::Event(event)) => {
                RuntimeEvent::from_proto(*event).map(RuntimeActivity::Event)
            }
            Some(watch_runtime_response::Item::Resync(resync)) => Ok(RuntimeActivity::Missed {
                missed_events: Some(resync.missed_events),
            }),
            Some(watch_runtime_response::Item::Heartbeat(_)) => return None,
            Some(watch_runtime_response::Item::Closing(_)) => return self.stopped(None),
        };
        match activity {
            Ok(activity) => {
                self.connection.item_given();
                Some(Ok(self.missed.give(
                    activity,
                    RuntimeActivity::Missed {
                        missed_events: None,
                    },
                )))
            }
            Err(error) => {
                self.connection.end();
                Some(Err(error.into()))
            }
        }
    }

    /// Behaviour rules B40.11 and B40.12 (`BEHAVIOUR.md`): after a stream
    /// that stopped, sets the watch to open it again, or gives the refusal
    /// that ends it.
    fn stopped(&mut self, failure: Option<ConnectError>) -> Option<<Self as Stream>::Item> {
        if let Some(refusal) = failure.and_then(|error| runtime_watch_refusal(&error)) {
            self.connection.end();
            return Some(Err(refusal));
        }
        self.missed.stream_stopped();
        self.connection.reopen();
        None
    }
}

impl Stream for RuntimeWatch {
    type Item = Result<RuntimeActivity, RuntimeWatchError>;

    /// Behaviour rule B40 (`BEHAVIOUR.md`): reading the runtime's events,
    /// reopening, silence, closing and falling behind.
    fn poll_next(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        let this = self.get_mut();
        if let Some(item) = this.missed.take_waiting() {
            return Poll::Ready(Some(Ok(item)));
        }
        loop {
            let item = match ready!(this.connection.poll_message(
                cx,
                || open_runtime_watch(&this.aura, &this.filter),
                next_runtime_message,
            )) {
                StreamOutcome::Message(message) => this.read_message(message),
                StreamOutcome::Stopped(failure) => this.stopped(failure),
                StreamOutcome::Ended => return Poll::Ready(None),
            };
            if let Some(item) = item {
                return Poll::Ready(Some(item));
            }
        }
    }
}

/// Behaviour rule B40.12 (`BEHAVIOUR.md`): the refusal that ends the
/// runtime watch, or `None` for a failure a later try can get past.
///
/// A refusal is read by its code alone. A call that never reached AURA, and
/// AURA's `UNAVAILABLE`, are tried again. `INVALID_ARGUMENT` refuses the
/// watch's filter, and every other code is AURA's own failure. A refusal
/// keeps none of AURA's words (B19.4).
fn runtime_watch_refusal(error: &ConnectError) -> Option<RuntimeWatchError> {
    if never_reached_aura(error) {
        return None;
    }
    match error.code {
        ErrorCode::Unavailable => None,
        ErrorCode::InvalidArgument => Some(RuntimeWatchError::Refused),
        code => Some(RuntimeWatchError::Internal {
            code: code.as_str(),
        }),
    }
}

/// An open stream of the runtime watch, as the transport reads it.
type RuntimeStream = ServerStream<
    <HttpClient as ClientTransport>::ResponseBody,
    pb::__buffa::view::WatchRuntimeResponseView<'static>,
>;

/// Behaviour rule B40.1 (`BEHAVIOUR.md`): opens the runtime watch with its
/// filter, the same on every open, a reopen included.
fn open_runtime_watch(
    aura: &Aura,
    filter: &RuntimeEventFilter,
) -> Pending<Result<RuntimeStream, ConnectError>> {
    let request = filter.request();
    let aura = aura.clone();
    Box::pin(async move { aura.rpc().watch_runtime(request).await })
}

/// Reads the next message of an open runtime watch.
fn next_runtime_message(
    mut stream: RuntimeStream,
) -> Pending<MessageRead<RuntimeStream, pb::WatchRuntimeResponse>> {
    Box::pin(async move {
        let message = stream
            .message::<pb::WatchRuntimeResponse>()
            .await
            .map(|read| read.map(|message| message.to_owned_message()));
        MessageRead { stream, message }
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_filter_sends_its_types_as_one_list_or_none() {
        let both = RuntimeEventTypes::new(RuntimeEventType::StartRefused)
            .with(RuntimeEventType::SessionJournalStalled);
        assert_eq!(
            RuntimeEventFilter::Every.request(),
            pb::WatchRuntimeRequest::default()
        );
        let only = RuntimeEventFilter::Only(both.clone()).request();
        assert_eq!(
            only.include_types,
            ["session_journal_stalled", "start_refused"]
        );
        assert!(only.skip_types.is_empty());
        let all_but = RuntimeEventFilter::AllBut(both).request();
        assert!(all_but.include_types.is_empty());
        assert_eq!(
            all_but.skip_types,
            ["session_journal_stalled", "start_refused"]
        );
    }

    #[test]
    fn a_word_newer_than_the_client_is_kept() {
        assert_eq!(
            StoreRefusalClass::from_word("full".to_owned()),
            StoreRefusalClass::Unknown("full".to_owned())
        );
        assert_eq!(
            StartIngress::from_word("a2a".to_owned()),
            StartIngress::Unknown("a2a".to_owned())
        );
        assert_eq!(
            RefusedStartReason::from_word("quota".to_owned()),
            RefusedStartReason::Unknown("quota".to_owned())
        );
    }
}
