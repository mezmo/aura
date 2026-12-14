//! The queries and bodies of the runtime's routes.

use std::collections::BTreeSet;
use std::time::Duration;

use aura::RunSession;
use aura::hitl::DecisionId;
use aura::journal::Cursor;
use aura::runtime::{
    AgentState, AgentStateKind, Attach, ObserverCounts, OperatorEvent, OperatorEventType,
    PageLimit, RequestedMcpServers, RunPage, RunQuery, RunSnapshot, SessionPage, SessionQuery,
    SessionSnapshot, WhenBusy,
};
use aura::session_store::{RunDetails, RunStatus};
use aura_events::claim::ClaimToken;
use aura_events::client_tools::ClientTool;
use aura_events::event_types::{EventTypeFilter, InvalidEventTypes};
use aura_events::header_names::IDEMPOTENCY_KEY;
use aura_events::idempotency::{IdempotencyKey, MalformedIdempotencyKey};
use aura_events::instructions::RunInstructions;
use aura_events::message_author::{InvalidMessageAuthor, MessageAuthor};
use aura_events::run::{
    CheckpointRef, Liveness, LivenessPolicy, MetadataPairsError, RunMetadata, SessionEvent,
    SessionEventRef,
};
use aura_events::{RunId, SequenceNumber, SessionEventId, SessionId, Timestamp, TokenUsage};
use axum::http::HeaderMap;
use serde::{Deserialize, Serialize};

use crate::types::{ChatMessage, ClientToolDefinition, Role};

/// The request header that carries a run's metadata as `key:value` pairs.
/// The runtime keeps a run's metadata and shows it, values included, to
/// every reader of the runtime API, so it is no place for a secret.
pub const METADATA_HEADER: &str = "x-aura-metadata";

/// The id the client knows a run's session by: the chat id of the
/// conversation the run is on, or `None` for a run on a session that is not
/// a conversation's.
fn client_session_id(session: &RunSession) -> Option<&SessionId> {
    session.lane().map(|lane| lane.conversation().chat())
}

/// The query of `GET /aura/sessions`.
#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ListSessionsQuery {
    pub state: Option<AgentStateKind>,
    /// The agent of the session's newest run, by its `Config::agent_id`.
    pub agent: Option<String>,
    /// The id the client knows the session by.
    pub client_session_id: Option<SessionId>,
    pub limit: Option<PageLimit>,
    /// The `next_cursor` of the page before.
    pub cursor: Option<SessionId>,
}

impl From<ListSessionsQuery> for SessionQuery {
    fn from(query: ListSessionsQuery) -> Self {
        Self {
            state: query.state,
            agent: query.agent,
            chat: query.client_session_id,
            limit: query.limit.unwrap_or_default(),
            after: query.cursor,
        }
    }
}

/// The body of `GET /aura/sessions`.
#[derive(Debug, Serialize)]
pub struct ListSessionsResponse<'a> {
    sessions: Vec<SessionSummary<'a>>,
    next_cursor: Option<&'a SessionId>,
}

impl<'a> From<&'a SessionPage> for ListSessionsResponse<'a> {
    fn from(page: &'a SessionPage) -> Self {
        Self {
            sessions: page.sessions().iter().map(SessionSummary::from).collect(),
            next_cursor: page.next(),
        }
    }
}

/// One session, as `GET /aura/sessions` and `GET /aura/sessions/{id}` show it.
#[derive(Debug, Serialize)]
pub struct SessionSummary<'a> {
    /// The runtime's id for the session.
    session_id: SessionId,
    /// The id the client knows the session by. For a chat it is the chat
    /// session id, which the client sent or the server generated for it.
    client_session_id: Option<&'a SessionId>,
    /// The agent of the session's newest run, by its `Config::agent_id`.
    agent: &'a str,
    #[serde(flatten)]
    state: &'a AgentState,
    current_run: Option<RunId>,
    last_run: Option<RunId>,
    /// The newest event in the session's stream.
    latest_event: Option<SessionEventRef>,
    observers: ObserverCounts,
}

impl<'a> From<&'a SessionSnapshot> for SessionSummary<'a> {
    fn from(session: &'a SessionSnapshot) -> Self {
        Self {
            session_id: session.id(),
            client_session_id: client_session_id(session.run_session()),
            agent: session.agent(),
            state: session.state(),
            current_run: session.current_run(),
            last_run: session.last_ended_run(),
            latest_event: session.latest_event(),
            observers: session.observers(),
        }
    }
}

/// The query of `GET /aura/runs`.
#[derive(Debug, Default)]
pub struct ListRunsQuery {
    pub session_id: Option<SessionId>,
    /// The id the client knows the run's session by.
    pub client_session_id: Option<SessionId>,
    pub status: Option<RunStatus>,
    pub pending_approval: Option<bool>,
    /// Pairs the run's metadata holds every one of.
    pub metadata: RunMetadata,
    pub limit: Option<PageLimit>,
    /// The `next_cursor` of the page before.
    pub cursor: Option<RunId>,
}

/// A parameter of the query of `GET /aura/runs`, by its name.
#[derive(Deserialize)]
#[serde(field_identifier, rename_all = "snake_case")]
enum ListRunsQueryParameter {
    SessionId,
    ClientSessionId,
    Status,
    PendingApproval,
    Metadata,
    Limit,
    Cursor,
}

impl<'de> Deserialize<'de> for ListRunsQuery {
    /// Reads the query's parameters in turn. `metadata` may be given more
    /// than once, and every other parameter at most once. The `metadata`
    /// values are read together by [`metadata_from_lists`], so they follow
    /// the rules of `x-aura-metadata` headers. An unknown parameter is an
    /// error.
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        deserializer.deserialize_map(ListRunsQueryVisitor)
    }
}

struct ListRunsQueryVisitor;

impl<'de> serde::de::Visitor<'de> for ListRunsQueryVisitor {
    type Value = ListRunsQuery;

    fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("the query of a run listing")
    }

    fn visit_map<A: serde::de::MapAccess<'de>>(
        self,
        mut map: A,
    ) -> Result<ListRunsQuery, A::Error> {
        /// Puts the given parameter's value in its place, or fails when the
        /// parameter was given before.
        fn set_once<T, E: serde::de::Error>(
            place: &mut Option<T>,
            value: T,
            name: &'static str,
        ) -> Result<(), E> {
            match place.replace(value) {
                None => Ok(()),
                Some(_) => Err(E::duplicate_field(name)),
            }
        }

        let mut query = ListRunsQuery::default();
        let mut metadata_lists: Vec<String> = Vec::new();
        while let Some(parameter) = map.next_key()? {
            match parameter {
                ListRunsQueryParameter::SessionId => {
                    set_once(&mut query.session_id, map.next_value()?, "session_id")?;
                }
                ListRunsQueryParameter::ClientSessionId => set_once(
                    &mut query.client_session_id,
                    map.next_value()?,
                    "client_session_id",
                )?,
                ListRunsQueryParameter::Status => {
                    set_once(&mut query.status, map.next_value()?, "status")?;
                }
                ListRunsQueryParameter::PendingApproval => set_once(
                    &mut query.pending_approval,
                    map.next_value()?,
                    "pending_approval",
                )?,
                ListRunsQueryParameter::Metadata => metadata_lists.push(map.next_value()?),
                ListRunsQueryParameter::Limit => {
                    set_once(&mut query.limit, map.next_value()?, "limit")?;
                }
                ListRunsQueryParameter::Cursor => {
                    set_once(&mut query.cursor, map.next_value()?, "cursor")?;
                }
            }
        }
        query.metadata = metadata_from_lists(
            metadata_lists.iter().map(String::as_str),
            MetadataInput::Query,
        )
        .map_err(serde::de::Error::custom)?;
        Ok(query)
    }
}

impl From<ListRunsQuery> for RunQuery {
    fn from(query: ListRunsQuery) -> Self {
        Self {
            session: query.session_id,
            chat: query.client_session_id,
            status: query.status,
            pending_approval: query.pending_approval,
            metadata: query.metadata,
            limit: query.limit.unwrap_or_default(),
            after: query.cursor,
        }
    }
}

/// The body of `GET /aura/runs`.
#[derive(Debug, Serialize)]
pub struct ListRunsResponse<'a> {
    runs: Vec<RunSummary<'a>>,
    next_cursor: Option<RunId>,
}

impl<'a> From<&'a RunPage> for ListRunsResponse<'a> {
    fn from(page: &'a RunPage) -> Self {
        Self {
            runs: page.runs().iter().map(RunSummary::from).collect(),
            next_cursor: page.next(),
        }
    }
}

/// The data of a `sessions` message on the stream of `GET /aura/sessions`:
/// every session, each as the listing shows it.
#[derive(Debug, Serialize)]
pub struct SessionsMessage<'a> {
    sessions: Vec<SessionSummary<'a>>,
}

impl<'a> SessionsMessage<'a> {
    pub fn new(sessions: impl IntoIterator<Item = &'a SessionSnapshot>) -> Self {
        Self {
            sessions: sessions.into_iter().map(SessionSummary::from).collect(),
        }
    }
}

/// The data of a `lifecycle` message on the stream of `GET /aura/sessions`:
/// a lifecycle event, its session, and its run.
#[derive(Debug, Serialize)]
pub struct LifecycleMessage<'a> {
    event: &'a SessionEvent,
    #[serde(skip_serializing_if = "Option::is_none")]
    session: Option<SessionSummary<'a>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    run: Option<RunSummary<'a>>,
}

impl<'a> LifecycleMessage<'a> {
    pub fn new(
        event: &'a SessionEvent,
        session: Option<&'a SessionSnapshot>,
        run: Option<&'a RunSnapshot>,
    ) -> Self {
        Self {
            event,
            session: session.map(SessionSummary::from),
            run: run.map(RunSummary::from),
        }
    }
}

/// One run, as `GET /aura/runs`, `GET /aura/runs/{id}` and
/// `POST /aura/runs/{id}/cancel` show it.
#[derive(Debug, Serialize)]
pub struct RunSummary<'a> {
    run_id: RunId,
    /// The agent that runs, by its `Config::agent_id`.
    agent: &'a str,
    status: RunStatus,
    liveness: Liveness,
    started_at: Timestamp,
    ended_at: Option<Timestamp>,
    usage: TokenUsage,
    /// The run's `Accepted` event.
    first_event: SessionEventRef,
    /// The run's newest event.
    latest_event: SessionEventRef,
    pending_approvals: &'a [DecisionId],
    checkpoint: Option<&'a CheckpointRef>,
    /// The runtime's id for the session the run is on.
    session_id: SessionId,
    /// The id the client knows the run's session by, as on a
    /// [`SessionSummary`].
    client_session_id: Option<&'a SessionId>,
    /// The observers of the run's session.
    observers: ObserverCounts,
    /// The metadata the run's caller gave its start.
    metadata: &'a RunMetadata,
}

impl<'a> From<&'a RunSnapshot> for RunSummary<'a> {
    fn from(run: &'a RunSnapshot) -> Self {
        // The pattern names every field and has no `..`. A field added to
        // `RunDetails` then fails the build here until it is added to the
        // summary or ignored with `_`.
        let RunDetails {
            run_id,
            agent,
            status,
            liveness,
            started_at,
            ended_at,
            usage,
            first_event,
            latest_event,
            pending_approvals,
            checkpoint,
            metadata,
            // A key is not a secret, but no reader needs it on a summary.
            idempotency_key: _,
        } = run.facts().run();
        let session = run.facts().session();
        Self {
            run_id: *run_id,
            agent,
            status: *status,
            liveness: *liveness,
            started_at: *started_at,
            ended_at: *ended_at,
            usage: *usage,
            first_event: *first_event,
            latest_event: *latest_event,
            pending_approvals,
            checkpoint: checkpoint.as_ref(),
            session_id: session.id(),
            client_session_id: client_session_id(session),
            observers: run.observers(),
            metadata,
        }
    }
}

/// The query of `GET /aura/sessions/{id}/events`.
#[derive(Debug, Default, Deserialize)]
#[serde(try_from = "SessionEventsQueryOnWire")]
pub struct SessionEventsQuery {
    /// The last event the client saw on the session's stream.
    pub after: Option<SessionEventRef>,
    /// Whether the observer claims the session.
    pub claim: bool,
    /// Whether the client can answer a prompt.
    pub presence: bool,
    /// The types of event the client asks to be sent.
    pub event_types: EventTypeFilter,
}

/// A [`SessionEventsQuery`] as the client sends it.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct SessionEventsQueryOnWire {
    after_id: Option<SessionEventId>,
    after_seq: Option<SequenceNumber>,
    #[serde(default)]
    claim: bool,
    #[serde(default)]
    presence: bool,
    types: Option<String>,
    skip_types: Option<String>,
}

impl TryFrom<SessionEventsQueryOnWire> for SessionEventsQuery {
    type Error = InvalidEventsQuery;

    fn try_from(query: SessionEventsQueryOnWire) -> Result<Self, InvalidEventsQuery> {
        Ok(Self {
            after: event_from_after_pair(query.after_id, query.after_seq)?,
            claim: query.claim,
            presence: query.presence,
            event_types: EventTypeFilter::from_types_pair(
                query.types.as_deref(),
                query.skip_types.as_deref(),
            )?,
        })
    }
}

/// The query of `GET /aura/runs/{id}/events`.
#[derive(Debug, Default, Deserialize)]
#[serde(try_from = "RunEventsQueryOnWire")]
pub struct RunEventsQuery {
    /// The last event the client saw on the stream of the run's session.
    pub after: Option<SessionEventRef>,
    /// The types of event the client asks to be sent.
    pub event_types: EventTypeFilter,
}

/// A [`RunEventsQuery`] as the client sends it.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RunEventsQueryOnWire {
    after_id: Option<SessionEventId>,
    after_seq: Option<SequenceNumber>,
    types: Option<String>,
    skip_types: Option<String>,
}

impl TryFrom<RunEventsQueryOnWire> for RunEventsQuery {
    type Error = InvalidEventsQuery;

    fn try_from(query: RunEventsQueryOnWire) -> Result<Self, InvalidEventsQuery> {
        Ok(Self {
            after: event_from_after_pair(query.after_id, query.after_seq)?,
            event_types: EventTypeFilter::from_types_pair(
                query.types.as_deref(),
                query.skip_types.as_deref(),
            )?,
        })
    }
}

/// The query of `GET /aura/runs` read as a stream of every run's events.
#[derive(Debug, Default, Deserialize)]
#[serde(try_from = "EveryRunEventsQueryOnWire")]
pub struct EveryRunEventsQuery {
    /// The types of event the client asks to be sent.
    pub event_types: EventTypeFilter,
    /// The agent whose runs the client asks for, by its `Config::agent_id`.
    pub agent: Option<String>,
    /// The runtime session whose runs the client asks for.
    pub session_id: Option<SessionId>,
}

/// An [`EveryRunEventsQuery`] as the client sends it.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct EveryRunEventsQueryOnWire {
    types: Option<String>,
    skip_types: Option<String>,
    agent: Option<String>,
    session_id: Option<SessionId>,
}

impl TryFrom<EveryRunEventsQueryOnWire> for EveryRunEventsQuery {
    type Error = InvalidEventsQuery;

    /// Reads the type filter as the events routes read it. A blank `agent`
    /// names no agent, so it is refused rather than matching no run.
    fn try_from(query: EveryRunEventsQueryOnWire) -> Result<Self, InvalidEventsQuery> {
        if query
            .agent
            .as_deref()
            .is_some_and(|agent| agent.trim().is_empty())
        {
            return Err(InvalidEventsQuery::BlankAgent);
        }
        Ok(Self {
            event_types: EventTypeFilter::from_types_pair(
                query.types.as_deref(),
                query.skip_types.as_deref(),
            )?,
            agent: query.agent,
            session_id: query.session_id,
        })
    }
}

/// The query of `GET /aura/runtime`.
#[derive(Debug, Default, Deserialize)]
#[serde(try_from = "RuntimeEventsQueryOnWire")]
pub struct RuntimeEventsQuery {
    /// The types of operator event the client asks to be sent.
    pub event_types: OperatorEventTypeFilter,
}

/// A [`RuntimeEventsQuery`] as the client sends it.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RuntimeEventsQueryOnWire {
    types: Option<String>,
    skip_types: Option<String>,
}

impl TryFrom<RuntimeEventsQueryOnWire> for RuntimeEventsQuery {
    type Error = InvalidEventTypes;

    fn try_from(query: RuntimeEventsQueryOnWire) -> Result<Self, InvalidEventTypes> {
        Ok(Self {
            event_types: OperatorEventTypeFilter::from_types_pair(
                query.types.as_deref(),
                query.skip_types.as_deref(),
            )?,
        })
    }
}

/// Which operator events a reader of `GET /aura/runtime` is sent, by their
/// type.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub enum OperatorEventTypeFilter {
    /// Every event.
    #[default]
    Every,
    /// Only the events of these types (`types`).
    Only(BTreeSet<OperatorEventType>),
    /// Every event but those of these types (`skip_types`).
    AllBut(BTreeSet<OperatorEventType>),
}

impl OperatorEventTypeFilter {
    /// The filter that `types` and `skip_types` give, each a list of
    /// operator event types separated by commas, read as the events routes
    /// read theirs (see [`EventTypeFilter::from_types_pair`]): a reader gives
    /// one or neither, and both at once, an empty list and a name that is
    /// not an [`OperatorEventType`] are an error.
    pub fn from_types_pair(
        types: Option<&str>,
        skip_types: Option<&str>,
    ) -> Result<Self, InvalidEventTypes> {
        match (types, skip_types) {
            (None, None) => Ok(Self::Every),
            (Some(list), None) => Ok(Self::Only(operator_event_types_in_list("types", list)?)),
            (None, Some(list)) => Ok(Self::AllBut(operator_event_types_in_list(
                "skip_types",
                list,
            )?)),
            (Some(_), Some(_)) => Err(InvalidEventTypes::Both),
        }
    }

    /// Whether the filter sends the given event.
    pub fn sends(&self, event: &OperatorEvent) -> bool {
        match self {
            Self::Every => true,
            Self::Only(types) => types.contains(&event.event_type()),
            Self::AllBut(types) => !types.contains(&event.event_type()),
        }
    }
}

/// The operator event types in the given list, which the given parameter
/// sent, separated by commas.
fn operator_event_types_in_list(
    parameter: &'static str,
    list: &str,
) -> Result<BTreeSet<OperatorEventType>, InvalidEventTypes> {
    if list.is_empty() {
        return Err(InvalidEventTypes::Empty { parameter });
    }
    list.split(',')
        .map(|name| {
            OperatorEventType::from_name(name).ok_or_else(|| InvalidEventTypes::Unknown {
                parameter,
                name: name.to_owned(),
            })
        })
        .collect()
}

/// Why an events query does not parse.
#[derive(Debug, thiserror::Error)]
enum InvalidEventsQuery {
    #[error(transparent)]
    IncompleteAfter(#[from] IncompleteAfter),
    #[error(transparent)]
    EventTypes(#[from] InvalidEventTypes),
    #[error("`agent` cannot be blank")]
    BlankAgent,
}

/// An events query that gives one of `after_id` and `after_seq` without
/// the other.
#[derive(Debug, thiserror::Error)]
#[error("`after_id` and `after_seq` name the last event seen together: give both or neither")]
struct IncompleteAfter;

/// The last event the client saw, from the query's `after_id` and
/// `after_seq`. A query gives both or neither. One without the other is an
/// `IncompleteAfter` error.
fn event_from_after_pair(
    id: Option<SessionEventId>,
    seq: Option<SequenceNumber>,
) -> Result<Option<SessionEventRef>, IncompleteAfter> {
    match (id, seq) {
        (Some(id), Some(seq)) => Ok(Some(SessionEventRef { id, seq })),
        (None, None) => Ok(None),
        (Some(_), None) | (None, Some(_)) => Err(IncompleteAfter),
    }
}

impl SessionEventsQuery {
    /// The observer the query asks for, reading from the given cursor. It
    /// claims the session with the given token when `claim=true`, and only
    /// collects otherwise. It has presence when `presence=true`.
    pub fn attach(&self, from: Cursor, claim_token: ClaimToken) -> Attach {
        let observer = if self.claim {
            Attach::claiming(claim_token)
        } else {
            Attach::collecting()
        };
        let observer = if self.presence {
            observer.present()
        } else {
            observer
        };
        observer.from(from)
    }
}

/// The body of `POST /aura/runs/{id}/cancel`.
#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CancelRunRequest {
    /// Why the caller is cancelling the run, in its own words.
    pub reason: Option<String>,
}

/// The body of `POST /aura/runs`.
#[derive(Debug, Deserialize)]
#[serde(try_from = "StartRunRequestOnWire")]
pub struct StartRunRequest {
    /// The agent to run, by its `Config::agent_id`.
    pub agent: Option<String>,
    /// Whether the start requires the session's current agent.
    pub fail_on_agent_mismatch: bool,
    /// The run's liveness policy.
    pub liveness_policy: Option<StartLivenessPolicy>,
    /// Instructions for this run, beside its agent's own system prompt.
    pub instructions: Option<RunInstructions>,
    /// MCP servers to connect for this run alone, beside its agent's own.
    pub mcp_servers: RequestedMcpServers,
    /// Tools the client offers the run and runs itself.
    pub client_tools: Option<StartClientTools>,
    /// The run's prompt, and its history or where the history comes from.
    pub input: StartInput,
    /// The session to run on, by id or by any name.
    pub session_id: Option<SessionId>,
    /// How long the run may take.
    pub timeout_secs: Option<RunTimeout>,
    /// What the start does on a session with a run going.
    pub when_busy: Option<StartWhenBusy>,
}

/// The body of `POST /aura/runs` as it is sent.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct StartRunRequestOnWire {
    agent: Option<String>,
    #[serde(default)]
    fail_on_agent_mismatch: bool,
    liveness_policy: Option<StartLivenessPolicy>,
    instructions: Option<RunInstructions>,
    #[serde(default)]
    mcp_servers: RequestedMcpServers,
    client_tools: Option<StartClientTools>,
    messages: StartMessages,
    history: Option<StartHistorySource>,
    session_id: Option<SessionId>,
    timeout_secs: Option<RunTimeout>,
    when_busy: Option<StartWhenBusy>,
}

impl TryFrom<StartRunRequestOnWire> for StartRunRequest {
    type Error = InvalidMessagesForSessionHistory;

    /// With `history` `session`, `messages` is one user message, read as the
    /// new user message. Otherwise `messages` is the whole conversation.
    fn try_from(request: StartRunRequestOnWire) -> Result<Self, Self::Error> {
        let StartRunRequestOnWire {
            agent,
            fail_on_agent_mismatch,
            liveness_policy,
            instructions,
            mcp_servers,
            client_tools,
            messages,
            history,
            session_id,
            timeout_secs,
            when_busy,
        } = request;
        let input = match history.unwrap_or(StartHistorySource::Supplied) {
            StartHistorySource::Supplied => StartInput::Supplied(messages),
            StartHistorySource::Session => {
                StartInput::FromSession(NewUserMessage::try_from(messages)?)
            }
        };
        Ok(Self {
            agent,
            fail_on_agent_mismatch,
            liveness_policy,
            instructions,
            mcp_servers,
            client_tools,
            input,
            session_id,
            timeout_secs,
            when_busy,
        })
    }
}

/// A start's prompt, and its history or where the history comes from.
#[derive(Debug)]
pub enum StartInput {
    /// The whole conversation, ending with the prompt.
    Supplied(StartMessages),
    /// The prompt alone, whose history the session's journal holds.
    FromSession(NewUserMessage),
}

/// The one user message of a start whose history comes from its session.
#[derive(Debug)]
pub struct NewUserMessage {
    text: String,
    author: Option<MessageAuthor>,
}

impl NewUserMessage {
    /// The message's text and who wrote it.
    pub fn into_parts(self) -> (String, Option<MessageAuthor>) {
        (self.text, self.author)
    }
}

/// A start's `messages` that are not one user message, given `history`
/// `session`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, thiserror::Error)]
pub enum InvalidMessagesForSessionHistory {
    /// How many messages the start sends.
    #[error(
        "with `history` `session`, `messages` holds only the new user message, \
         since the session's journal holds the conversation; this start sends {0} messages"
    )]
    NotOneMessage(usize),
    /// The role of the one message the start sends.
    #[error(
        "with `history` `session`, `messages` holds only the new user message, \
         since the session's journal holds the conversation; this start's message is `{0}`"
    )]
    NotUserMessage(Role),
}

impl TryFrom<StartMessages> for NewUserMessage {
    type Error = InvalidMessagesForSessionHistory;

    /// The one message, when it is a user's. A message with no `content` has
    /// empty text, as the prompt of a start that supplies its history has.
    fn try_from(messages: StartMessages) -> Result<Self, Self::Error> {
        let count = messages.0.len();
        let [message] = <[StartMessage; 1]>::try_from(messages.0)
            .map_err(|_| InvalidMessagesForSessionHistory::NotOneMessage(count))?;
        if message.message.role != Role::User {
            return Err(InvalidMessagesForSessionHistory::NotUserMessage(
                message.message.role,
            ));
        }
        Ok(Self {
            text: message.message.content.unwrap_or_default(),
            author: message.author,
        })
    }
}

/// Where a start over HTTP takes its run's history from: its `messages`,
/// or the session's journal.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize)]
#[serde(try_from = "serde_json::Value")]
pub enum StartHistorySource {
    Supplied,
    Session,
}

/// A `history` value that isn't `supplied` or `session`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, thiserror::Error)]
#[error("`history` takes `supplied` or `session`")]
pub struct UnknownHistorySource;

impl TryFrom<serde_json::Value> for StartHistorySource {
    type Error = UnknownHistorySource;

    /// Accepts `supplied` or `session` in any case. Anything else, including
    /// a value that isn't a string, gets the same error listing the two
    /// valid words.
    fn try_from(value: serde_json::Value) -> Result<Self, Self::Error> {
        let word = value
            .as_str()
            .map(str::to_ascii_lowercase)
            .ok_or(UnknownHistorySource)?;
        match word.as_str() {
            "supplied" => Ok(Self::Supplied),
            "session" => Ok(Self::Session),
            _ => Err(UnknownHistorySource),
        }
    }
}

/// One message of a start's `messages`, and who wrote it.
#[derive(Debug, Deserialize)]
#[serde(try_from = "ChatMessage")]
pub struct StartMessage {
    message: ChatMessage,
    author: Option<MessageAuthor>,
}

impl StartMessage {
    pub fn author(&self) -> Option<&MessageAuthor> {
        self.author.as_ref()
    }
}

impl AsRef<ChatMessage> for StartMessage {
    fn as_ref(&self) -> &ChatMessage {
        &self.message
    }
}

/// A chat message that is not a message of a start.
#[derive(Clone, Copy, Debug, PartialEq, Eq, thiserror::Error)]
pub enum InvalidStartMessage {
    #[error(transparent)]
    Author(#[from] InvalidMessageAuthor),
    /// The role of the message that has a `name`.
    #[error(
        "a message's `name` says who wrote it, and only a user message names one; \
         this message is `{0}`"
    )]
    NameOffUserMessage(Role),
}

impl TryFrom<ChatMessage> for StartMessage {
    type Error = InvalidStartMessage;

    /// A user message's `name` is parsed as its author. A tool message's
    /// `name` is its tool's, as OpenAI has it, and is left on the message.
    /// Any other message with a `name` is refused.
    fn try_from(mut message: ChatMessage) -> Result<Self, InvalidStartMessage> {
        let author = match message.role {
            Role::User => message
                .name
                .take()
                .map(MessageAuthor::try_from)
                .transpose()?,
            Role::Tool => None,
            role if message.name.is_some() => {
                return Err(InvalidStartMessage::NameOffUserMessage(role));
            }
            _ => None,
        };
        Ok(Self { message, author })
    }
}

/// A start's `messages`, in which every `tool` message answers a tool call
/// of an assistant message before it.
#[derive(Debug, Deserialize)]
#[serde(try_from = "Vec<StartMessage>")]
pub struct StartMessages(Vec<StartMessage>);

impl StartMessages {
    pub fn as_slice(&self) -> &[StartMessage] {
        &self.0
    }
}

/// A `tool` message of a start that is not the answer to a tool call.
#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
pub enum InvalidToolExchange {
    #[error("a `tool` message has no `tool_call_id`, so it answers no tool call")]
    NoToolCallId,
    /// The `tool_call_id` of the message with no content.
    #[error("the `tool` message answering `{0}` has no `content`")]
    NoContent(String),
    /// The `tool_call_id` no earlier assistant message calls.
    #[error(
        "the `tool` message answering `{0}` follows no assistant message whose \
         `tool_calls` hold a call with that id"
    )]
    AnswersNoCall(String),
}

impl TryFrom<Vec<StartMessage>> for StartMessages {
    type Error = InvalidToolExchange;

    /// Each `tool` message has a `tool_call_id` and `content`, and its
    /// `tool_call_id` is the id of a call in the `tool_calls` of an
    /// assistant message before it. Chat completions skip such a message
    /// with a warning instead.
    fn try_from(messages: Vec<StartMessage>) -> Result<Self, InvalidToolExchange> {
        let mut ids_called = std::collections::HashSet::new();
        for message in messages.iter().map(AsRef::<ChatMessage>::as_ref) {
            match message.role {
                Role::Assistant => ids_called.extend(
                    message
                        .tool_calls
                        .iter()
                        .flatten()
                        .map(|call| call.id.as_str()),
                ),
                Role::Tool => {
                    let id = message
                        .tool_call_id
                        .as_deref()
                        .ok_or(InvalidToolExchange::NoToolCallId)?;
                    if message.content.is_none() {
                        return Err(InvalidToolExchange::NoContent(id.to_owned()));
                    }
                    if !ids_called.contains(id) {
                        return Err(InvalidToolExchange::AnswersNoCall(id.to_owned()));
                    }
                }
                _ => {}
            }
        }
        Ok(Self(messages))
    }
}

/// The tools a start's client offers its run and runs itself, each an
/// OpenAI function tool as chat completions' `tools` takes it.
#[derive(Debug, Deserialize)]
#[serde(try_from = "Vec<ClientToolDefinition>")]
pub struct StartClientTools(Vec<ClientTool>);

impl StartClientTools {
    pub fn into_tools(self) -> Vec<ClientTool> {
        self.0
    }
}

/// A `client_tools` entry that is not a client tool.
#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
pub enum InvalidClientTool {
    /// The entry's `type`.
    #[error("a client tool's `type` is `function`, not `{0}`")]
    NotFunction(String),
    #[error("a client tool's `function.name` is blank")]
    BlankName,
    /// The name given more than once.
    #[error("the client tool `{0}` is given more than once")]
    NamedTwice(String),
    /// The name of the tool whose `parameters` are not an object.
    #[error("the client tool `{0}`'s `function.parameters` is not a JSON object")]
    ParametersNotObject(String),
}

impl TryFrom<Vec<ClientToolDefinition>> for StartClientTools {
    type Error = InvalidClientTool;

    /// Each entry's `type` is `function`, its name is not blank and no other
    /// entry's, and its `parameters`, when it gives them, are a JSON object.
    /// Without them a tool takes `{}`, as chat completions read it.
    fn try_from(definitions: Vec<ClientToolDefinition>) -> Result<Self, InvalidClientTool> {
        let mut names = std::collections::HashSet::new();
        definitions
            .into_iter()
            .map(|definition| {
                if definition.tool_type != "function" {
                    return Err(InvalidClientTool::NotFunction(definition.tool_type));
                }
                let function = &definition.function;
                if function.name.trim().is_empty() {
                    return Err(InvalidClientTool::BlankName);
                }
                if !names.insert(function.name.clone()) {
                    return Err(InvalidClientTool::NamedTwice(function.name.clone()));
                }
                if function
                    .parameters
                    .as_ref()
                    .is_some_and(|parameters| !parameters.is_object())
                {
                    return Err(InvalidClientTool::ParametersNotObject(
                        function.name.clone(),
                    ));
                }
                Ok(ClientTool::from(&definition))
            })
            .collect::<Result<_, _>>()
            .map(Self)
    }
}

/// What a start over HTTP can do on a busy session: be refused, or queue
/// behind the session's runs.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize)]
#[serde(try_from = "serde_json::Value")]
pub enum StartWhenBusy {
    Refuse,
    Queue,
}

/// A `when_busy` value that isn't `refuse` or `queue`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, thiserror::Error)]
#[error("`when_busy` takes `refuse` or `queue`")]
pub struct UnknownWhenBusy;

impl TryFrom<serde_json::Value> for StartWhenBusy {
    type Error = UnknownWhenBusy;

    /// Accepts `refuse` or `queue` in any case. Anything else, including a
    /// value that isn't a string, gets the same error listing the two valid
    /// words.
    fn try_from(value: serde_json::Value) -> Result<Self, Self::Error> {
        let word = value
            .as_str()
            .map(str::to_ascii_lowercase)
            .ok_or(UnknownWhenBusy)?;
        match word.as_str() {
            "refuse" => Ok(Self::Refuse),
            "queue" => Ok(Self::Queue),
            _ => Err(UnknownWhenBusy),
        }
    }
}

impl From<StartWhenBusy> for WhenBusy {
    fn from(when_busy: StartWhenBusy) -> Self {
        match when_busy {
            StartWhenBusy::Refuse => Self::Refuse,
            StartWhenBusy::Queue => Self::Queue,
        }
    }
}

/// The liveness policies a start over HTTP can ask for.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize)]
#[serde(try_from = "serde_json::Value")]
pub enum StartLivenessPolicy {
    Cancel,
    Continue,
}

/// A `liveness_policy` value that isn't `cancel` or `continue`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, thiserror::Error)]
#[error("`liveness_policy` takes `cancel` or `continue`")]
pub struct UnknownLivenessPolicy;

impl TryFrom<serde_json::Value> for StartLivenessPolicy {
    type Error = UnknownLivenessPolicy;

    /// Accepts `cancel` or `continue` in any case. Anything else, including
    /// a value that isn't a string, gets the same error listing the two
    /// valid words.
    fn try_from(value: serde_json::Value) -> Result<Self, Self::Error> {
        let word = value
            .as_str()
            .map(str::to_ascii_lowercase)
            .ok_or(UnknownLivenessPolicy)?;
        match word.as_str() {
            "cancel" => Ok(Self::Cancel),
            "continue" => Ok(Self::Continue),
            _ => Err(UnknownLivenessPolicy),
        }
    }
}

impl From<StartLivenessPolicy> for LivenessPolicy {
    fn from(policy: StartLivenessPolicy) -> Self {
        match policy {
            StartLivenessPolicy::Cancel => Self::Cancel,
            StartLivenessPolicy::Continue => Self::Continue,
        }
    }
}

/// How long a run started over HTTP may take, in whole seconds from 1 to
/// [`RunTimeout::MAX_SECS`].
#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize)]
#[serde(try_from = "u64")]
pub struct RunTimeout(Duration);

impl RunTimeout {
    /// A day.
    pub const MAX_SECS: u64 = 86_400;
}

/// A `timeout_secs` value outside the allowed range.
#[derive(Clone, Copy, Debug, PartialEq, Eq, thiserror::Error)]
#[error(
    "`timeout_secs` takes a whole number of seconds from 1 to {max}, not {0}",
    max = RunTimeout::MAX_SECS
)]
pub struct RunTimeoutOutOfRange(u64);

impl TryFrom<u64> for RunTimeout {
    type Error = RunTimeoutOutOfRange;

    /// Rejects anything below 1 or above [`RunTimeout::MAX_SECS`]. The upper
    /// limit keeps the deadline (start time plus timeout) from overflowing.
    fn try_from(secs: u64) -> Result<Self, Self::Error> {
        if (1..=Self::MAX_SECS).contains(&secs) {
            Ok(Self(Duration::from_secs(secs)))
        } else {
            Err(RunTimeoutOutOfRange(secs))
        }
    }
}

impl From<RunTimeout> for Duration {
    fn from(timeout: RunTimeout) -> Self {
        timeout.0
    }
}

/// Where a request gives a run's metadata pairs.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MetadataInput {
    /// The `x-aura-metadata` headers of a start.
    Header,
    /// The `metadata` parameters of a run listing's query.
    Query,
}

impl std::fmt::Display for MetadataInput {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Header => write!(f, "`{METADATA_HEADER}`"),
            Self::Query => f.write_str("`metadata`"),
        }
    }
}

/// Why a request's metadata pairs are invalid. Messages may name a key but
/// never a value.
#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
pub enum RunMetadataError {
    #[error("`{header}` must be visible ASCII text", header = METADATA_HEADER)]
    NotText,
    #[error("{input} {pairs}")]
    Pairs {
        input: MetadataInput,
        pairs: MetadataPairsError,
    },
}

/// Reads every `x-aura-metadata` header into one set of pairs, by the rules
/// of [`RunMetadata::from_pair_lists`]. No header gives no pairs. A header
/// that isn't visible ASCII is an error.
pub fn metadata_from_headers(headers: &HeaderMap) -> Result<RunMetadata, RunMetadataError> {
    let lists = headers
        .get_all(METADATA_HEADER)
        .iter()
        .map(|header| header.to_str().map_err(|_| RunMetadataError::NotText))
        .collect::<Result<Vec<_>, _>>()?;
    metadata_from_lists(lists, MetadataInput::Header)
}

/// Reads the `Idempotency-Key` header. No header gives no key. A header
/// sent twice, or one that is not a key, is an error.
pub fn idempotency_key_from_headers(
    headers: &HeaderMap,
) -> Result<Option<IdempotencyKey>, MalformedIdempotencyKey> {
    let mut values = headers.get_all(IDEMPOTENCY_KEY).iter();
    let Some(value) = values.next() else {
        return Ok(None);
    };
    if values.next().is_some() {
        return Err(MalformedIdempotencyKey);
    }
    value
        .to_str()
        .map_err(|_| MalformedIdempotencyKey)?
        .parse()
        .map(Some)
}

/// Reads the given lists of pairs from the given input, naming the input
/// in an error.
fn metadata_from_lists<'a>(
    lists: impl IntoIterator<Item = &'a str>,
    input: MetadataInput,
) -> Result<RunMetadata, RunMetadataError> {
    RunMetadata::from_pair_lists(lists).map_err(|pairs| RunMetadataError::Pairs { input, pairs })
}

#[cfg(test)]
mod tests {
    use aura::journal::Cursor;
    use aura::runtime::{AgentStateKind, Attach, PageLimit, RunQuery, SessionQuery};
    use aura::session_store::RunStatus;
    use aura_events::claim::ClaimToken;
    use aura_events::run::SessionEventRef;
    use aura_events::{RunId, SequenceNumber, SessionEventId, SessionId};
    use axum::extract::Query;
    use axum::extract::rejection::QueryRejection;
    use axum::http::Uri;
    use serde::de::DeserializeOwned;

    use std::time::Duration;

    use aura_events::run::LivenessPolicy;
    use serde_json::json;

    use std::collections::BTreeSet;

    use aura_events::event_types::{EventType, EventTypeFilter};

    use super::{
        CancelRunRequest, ListRunsQuery, ListSessionsQuery, RunEventsQuery, RunMetadata,
        RunTimeout, RunTimeoutOutOfRange, SessionEventsQuery, StartInput, StartLivenessPolicy,
        StartRunRequest,
    };

    fn session_id(id: &str) -> SessionId {
        SessionId::new(id).expect("a session id")
    }

    fn seq(n: u64) -> SequenceNumber {
        SequenceNumber::try_from(n).expect("a sequence number")
    }

    /// Parses the given query string the way a route's `Query` extractor does.
    fn parsed<T: DeserializeOwned>(query: &str) -> Result<T, QueryRejection> {
        let uri: Uri = format!("/aura/route?{query}").parse().expect("a URI");
        Query::<T>::try_from_uri(&uri).map(|Query(parsed)| parsed)
    }

    fn session_query(query: &str) -> SessionQuery {
        SessionQuery::from(
            parsed::<ListSessionsQuery>(query)
                .unwrap_or_else(|error| panic!("`{query}` parses: {error}")),
        )
    }

    fn run_query(query: &str) -> RunQuery {
        RunQuery::from(
            parsed::<ListRunsQuery>(query)
                .unwrap_or_else(|error| panic!("`{query}` parses: {error}")),
        )
    }

    fn session_events_query(query: &str) -> SessionEventsQuery {
        parsed::<SessionEventsQuery>(query)
            .unwrap_or_else(|error| panic!("`{query}` parses: {error}"))
    }

    #[test]
    fn a_session_listing_query_moves_into_the_runtimes_query() {
        assert_eq!(
            session_query(
                "state=blocked&agent=sre&client_session_id=c1&limit=5&cursor=cs_8ddf74a55f0e5b3a9774bbf3fcabbcca"
            ),
            SessionQuery {
                state: Some(AgentStateKind::Blocked),
                agent: Some("sre".to_owned()),
                chat: Some(session_id("c1")),
                limit: PageLimit::from(5),
                after: Some(session_id("cs_8ddf74a55f0e5b3a9774bbf3fcabbcca")),
            }
        );
    }

    #[test]
    fn an_empty_session_listing_query_asks_for_the_first_page_of_100() {
        let query = session_query("");
        assert_eq!(query, SessionQuery::default());
        assert_eq!(query.limit.get(), 100);
    }

    #[test]
    fn each_state_parses_from_its_name() {
        for (name, kind) in [
            ("preparing", AgentStateKind::Preparing),
            ("running", AgentStateKind::Running),
            ("blocked", AgentStateKind::Blocked),
            ("stopping", AgentStateKind::Stopping),
            ("parked", AgentStateKind::Parked),
            ("done", AgentStateKind::Done),
        ] {
            assert_eq!(session_query(&format!("state={name}")).state, Some(kind));
        }
    }

    /// A limit below 1 is raised to 1, and one above 1000 is lowered to
    /// 1000. A limit that is not a `u32` at all is refused.
    #[test]
    fn a_limit_outside_the_bounds_is_held_to_them() {
        assert_eq!(session_query("limit=5000").limit, PageLimit::MAX);
        assert_eq!(session_query("limit=0").limit.get(), 1);
        assert_eq!(run_query("limit=5000").limit, PageLimit::MAX);
        assert_eq!(run_query("limit=0").limit.get(), 1);
        assert!(parsed::<ListSessionsQuery>("limit=4294967296").is_err());
        assert!(parsed::<ListRunsQuery>("limit=4294967296").is_err());
    }

    /// A cursor is a session id, which may hold `:` or `%` when a client
    /// sends one the server did not make. In a query each is percent-encoded
    /// once more, and the query decodes it once.
    #[test]
    fn a_cursor_is_decoded_once() {
        assert_eq!(
            session_query("cursor=c1%3Amy%253Aagent%3A0").after,
            Some(session_id("c1:my%3Aagent:0"))
        );
    }

    #[test]
    fn a_session_listing_query_refuses_what_it_cannot_parse() {
        for query in [
            "state=runing",
            "staet=running",
            "limit=abc",
            "limit=-1",
            "cursor=",
            "client_session_id=",
        ] {
            assert!(
                parsed::<ListSessionsQuery>(query).is_err(),
                "`{query}` is refused"
            );
        }
    }

    #[test]
    fn a_run_listing_query_moves_into_the_runtimes_query() {
        let cursor = RunId::mint();
        assert_eq!(
            run_query(&format!(
                "session_id=s1&client_session_id=c1&status=running&pending_approval=true&metadata=team%3Asre&limit=7&cursor={cursor}"
            )),
            RunQuery {
                session: Some(session_id("s1")),
                chat: Some(session_id("c1")),
                status: Some(RunStatus::Running),
                pending_approval: Some(true),
                metadata: metadata(&[("team", "sre")]),
                limit: PageLimit::from(7),
                after: Some(cursor),
            }
        );
        assert_eq!(run_query(""), RunQuery::default());
    }

    fn metadata(pairs: &[(&str, &str)]) -> RunMetadata {
        pairs
            .iter()
            .map(|(key, value)| ((*key).to_owned(), (*value).to_owned()))
            .collect()
    }

    /// `metadata` may be given more than once, and each value may hold
    /// several pairs joined by commas, as an `x-aura-metadata` header may.
    /// A value may hold a colon, and keys and values are trimmed.
    #[test]
    fn a_run_listing_query_reads_every_metadata_pair() {
        assert_eq!(
            run_query("metadata=team:sre&metadata=url:https://example.com:8443/a").metadata,
            metadata(&[("team", "sre"), ("url", "https://example.com:8443/a")])
        );
        assert_eq!(
            run_query("metadata=team%3Asre%2C%20ticket%3AINC-1").metadata,
            metadata(&[("team", "sre"), ("ticket", "INC-1")])
        );
        assert_eq!(
            run_query("metadata=+team+:+sre+&metadata=note:").metadata,
            metadata(&[("team", "sre"), ("note", "")])
        );
        assert_eq!(run_query("metadata=").metadata, RunMetadata::default());
    }

    /// A `metadata` value that an `x-aura-metadata` header could not carry
    /// is refused, with an error that names `metadata` and never a value.
    #[test]
    fn a_run_listing_query_refuses_metadata_that_is_not_pairs() {
        let seventeen: Vec<String> = (1..=17).map(|n| format!("key{n}:s3cret")).collect();
        for (query, words) in [
            ("metadata=s3cret".to_owned(), "no `:`"),
            ("metadata=team:sre&metadata=s3cret".to_owned(), "no `:`"),
            ("metadata=:s3cret".to_owned(), "empty key"),
            (
                "metadata=team:sre&metadata=team:s3cret".to_owned(),
                "`team` more than once",
            ),
            (format!("metadata={}", seventeen.join(",")), "more than 16"),
        ] {
            let error = parsed::<ListRunsQuery>(&query)
                .expect_err("the query is refused")
                .body_text();
            assert!(error.contains("`metadata`"), "{query}: {error}");
            assert!(error.contains(words), "{query}: {error}");
            assert!(!error.contains("s3cret"), "{query}: {error}");
        }
    }

    /// Every parameter but `metadata` may be given once.
    #[test]
    fn a_run_listing_query_refuses_a_parameter_given_twice() {
        for query in [
            "session_id=s1&session_id=s2",
            "status=running&status=finished",
            "limit=1&limit=2",
        ] {
            assert!(
                parsed::<ListRunsQuery>(query).is_err(),
                "`{query}` is refused"
            );
        }
    }

    #[test]
    fn a_run_listing_query_refuses_what_it_cannot_parse() {
        for query in [
            "status=nope",
            "pending_approval=yes",
            "cursor=nope",
            "limit=abc",
            "session_id=",
            "sesion_id=s1",
        ] {
            assert!(
                parsed::<ListRunsQuery>(query).is_err(),
                "`{query}` is refused"
            );
        }
    }

    /// `after_id` and `after_seq` given together are the last event seen. A
    /// query with neither has no last event.
    #[test]
    fn a_session_events_query_reads_after_claim_and_presence() {
        let read = session_events_query("");
        assert_eq!(read.after, None);
        assert!(!read.claim && !read.presence);

        let id = SessionEventId::mint();
        let read = session_events_query(&format!(
            "after_id={id}&after_seq=12&claim=true&presence=true"
        ));
        assert_eq!(read.after, Some(SessionEventRef { id, seq: seq(12) }));
        assert!(read.claim && read.presence);
    }

    /// `after_id` must be an event's id, so a number, the nil UUID and an
    /// empty value are refused. `after_seq` must be a number from 1. A case
    /// that sets one of them sets both, so the refusal is for the value and
    /// not for a missing half. `after` is an unknown field.
    #[test]
    fn a_session_events_query_refuses_what_it_cannot_parse() {
        let id = SessionEventId::mint();
        for query in [
            "after_id=x&after_seq=1".to_owned(),
            "after_id=12&after_seq=1".to_owned(),
            "after_id=00000000-0000-0000-0000-000000000000&after_seq=1".to_owned(),
            "after_id=&after_seq=1".to_owned(),
            format!("after_id={id}&after_seq=0"),
            format!("after_id={id}&after_seq=-1"),
            format!("after_id={id}&after_seq=x"),
            format!("after_id={id}&after_seq="),
            format!("after={id}"),
            "claim=yes".to_owned(),
            "presence=1x".to_owned(),
            "format=chat".to_owned(),
        ] {
            assert!(
                parsed::<SessionEventsQuery>(&query).is_err(),
                "`{query}` is refused"
            );
        }
    }

    /// One of `after_id` and `after_seq` without the other is refused on
    /// either events route, with a message that names both.
    #[test]
    fn an_events_query_with_one_half_of_after_is_refused_naming_both() {
        let id = SessionEventId::mint();
        for query in [format!("after_id={id}"), "after_seq=3".to_owned()] {
            for refusal in [
                parsed::<SessionEventsQuery>(&query).map(drop),
                parsed::<RunEventsQuery>(&query).map(drop),
            ] {
                let message = refusal
                    .expect_err(&format!("`{query}` is refused"))
                    .body_text();
                assert!(
                    message.contains("`after_id` and `after_seq`"),
                    "`{query}`: {message}"
                );
            }
        }
    }

    /// The given names as a set of event types. Panics on a name that is
    /// not one.
    fn event_types(names: &[&str]) -> BTreeSet<EventType> {
        names
            .iter()
            .map(|name| EventType::known(name).unwrap_or_else(|| panic!("`{name}` is a type")))
            .collect()
    }

    /// `types` and `skip_types` read on both events routes, as a list
    /// separated by commas, and a query with neither sends every event.
    #[test]
    fn an_events_query_reads_types_or_skip_types() {
        let only = EventTypeFilter::Only(event_types(&["reasoning", "finished"]));
        let all_but = EventTypeFilter::AllBut(event_types(&["text_delta"]));
        for (query, filter) in [
            ("", EventTypeFilter::Every),
            ("types=reasoning,finished", only),
            ("skip_types=text_delta", all_but),
        ] {
            let session = parsed::<SessionEventsQuery>(query).expect("the query parses");
            let run = parsed::<RunEventsQuery>(query).expect("the query parses");
            assert_eq!(session.event_types, filter, "`{query}`");
            assert_eq!(run.event_types, filter, "`{query}`");
        }
    }

    /// Both parameters at once, an empty list, an empty name in a list, a
    /// name no event has, and a parameter given twice are refused on both
    /// events routes, with a message that names the parameter.
    #[test]
    fn an_events_query_refuses_types_it_cannot_parse() {
        for (query, words) in [
            (
                "types=reasoning&skip_types=text_delta",
                "`types` and `skip_types`",
            ),
            ("types=", "`types` names no event type"),
            ("skip_types=", "`skip_types` names no event type"),
            ("types=reasoning,,finished", "`types` names ``"),
            ("skip_types=thinking", "`skip_types` names `thinking`"),
            ("types=unknown", "`types` names `unknown`"),
            ("types=Reasoning", "`types` names `Reasoning`"),
            ("types=reasoning&types=finished", "duplicate field `types`"),
        ] {
            for refusal in [
                parsed::<SessionEventsQuery>(query).map(drop),
                parsed::<RunEventsQuery>(query).map(drop),
            ] {
                let message = refusal
                    .expect_err(&format!("`{query}` is refused"))
                    .body_text();
                assert!(message.contains(words), "`{query}`: {message}");
            }
        }
    }

    /// `Attach` has no equality, so the observer each query asks for is
    /// compared by its debug form, which shows every field.
    #[test]
    fn a_session_events_query_asks_for_the_observer_its_claim_and_presence_say() {
        let from = Cursor::After(seq(3));
        for (query, expected) in [
            ("", Attach::collecting().from(from)),
            ("presence=true", Attach::collecting().present().from(from)),
            (
                "claim=true",
                Attach::claiming(ClaimToken::mint()).from(from),
            ),
            (
                "claim=true&presence=true",
                Attach::claiming(ClaimToken::mint()).present().from(from),
            ),
        ] {
            assert_eq!(
                format!(
                    "{:?}",
                    session_events_query(query).attach(from, ClaimToken::mint())
                ),
                format!("{expected:?}"),
                "`{query}`"
            );
        }
    }

    /// The run events route accepts only `after_id` and `after_seq`. Claim
    /// and presence belong to attaching to a session, so on this route
    /// either one is an unknown field, whatever its value.
    #[test]
    fn a_run_events_query_takes_after_and_nothing_else() {
        assert_eq!(
            parsed::<RunEventsQuery>("")
                .expect("an empty query parses")
                .after,
            None
        );
        let id = SessionEventId::mint();
        assert_eq!(
            parsed::<RunEventsQuery>(&format!("after_id={id}&after_seq=4"))
                .expect("`after_id` and `after_seq` parse")
                .after,
            Some(SessionEventRef { id, seq: seq(4) })
        );
        for query in [
            "claim=true".to_owned(),
            "claim=false".to_owned(),
            "presence=true".to_owned(),
            "presence=false".to_owned(),
            "after_id=x&after_seq=1".to_owned(),
            format!("after={id}"),
        ] {
            assert!(
                parsed::<RunEventsQuery>(&query).is_err(),
                "`{query}` is refused"
            );
        }
    }

    #[test]
    fn a_cancel_body_takes_a_reason_and_nothing_else() {
        let read = |body: &str| serde_json::from_str::<CancelRunRequest>(body);
        assert_eq!(read("{}").expect("an empty body parses").reason, None);
        assert_eq!(
            read(r#"{"reason":"the user asked"}"#)
                .expect("a reason parses")
                .reason
                .as_deref(),
            Some("the user asked")
        );
        assert!(read(r#"{"message":"x"}"#).is_err());
    }

    #[test]
    fn a_run_timeout_is_a_whole_number_of_seconds_from_one_to_a_day() {
        for secs in [1, 5, 900, RunTimeout::MAX_SECS] {
            assert_eq!(
                RunTimeout::try_from(secs).map(Duration::from),
                Ok(Duration::from_secs(secs)),
                "{secs}"
            );
        }
        for secs in [0, RunTimeout::MAX_SECS + 1, u64::MAX] {
            assert_eq!(
                RunTimeout::try_from(secs),
                Err(RunTimeoutOutOfRange(secs)),
                "{secs}"
            );
        }
    }

    /// The error for a bad body includes the allowed range.
    #[test]
    fn a_start_body_with_a_timeout_out_of_range_is_refused_with_the_bounds() {
        let read = |timeout: &str| {
            serde_json::from_str::<StartRunRequest>(&format!(
                r#"{{"messages":[{{"role":"user","content":"q"}}],"timeout_secs":{timeout}}}"#
            ))
        };
        assert_eq!(
            read("30").expect("a timeout in range parses").timeout_secs,
            Some(RunTimeout::try_from(30).expect("30 seconds is a timeout"))
        );
        for timeout in ["0", "86401"] {
            let refusal = read(timeout).expect_err("a timeout out of range is refused");
            assert!(
                refusal.to_string().contains(&format!(
                    "`timeout_secs` takes a whole number of seconds from 1 to 86400, not {timeout}"
                )),
                "{timeout}: {refusal}"
            );
        }
    }

    #[test]
    fn a_liveness_policy_is_cancel_or_continue_in_any_mix_of_case() {
        for (spelling, policy) in [
            ("cancel", LivenessPolicy::Cancel),
            ("CANCEL", LivenessPolicy::Cancel),
            ("Cancel", LivenessPolicy::Cancel),
            ("continue", LivenessPolicy::Continue),
            ("Continue", LivenessPolicy::Continue),
            ("cOnTiNuE", LivenessPolicy::Continue),
        ] {
            assert_eq!(
                serde_json::from_value::<StartLivenessPolicy>(json!(spelling))
                    .map(LivenessPolicy::from)
                    .map_err(|refusal| refusal.to_string()),
                Ok(policy),
                "{spelling}"
            );
        }
    }

    /// Whatever the bad value is, the error names the field and its two
    /// valid values.
    #[test]
    fn a_liveness_policy_other_than_cancel_or_continue_is_refused_with_the_words_it_takes() {
        for value in [
            json!("park"),
            json!("kill"),
            json!(""),
            json!(" cancel"),
            json!(1),
            json!(true),
        ] {
            let refusal = serde_json::from_value::<StartLivenessPolicy>(value.clone())
                .expect_err("the value is refused");
            assert_eq!(
                refusal.to_string(),
                "`liveness_policy` takes `cancel` or `continue`",
                "{value}"
            );
        }
    }

    #[test]
    fn a_start_body_without_a_liveness_policy_has_none() {
        let request = serde_json::from_str::<StartRunRequest>(
            r#"{"messages":[{"role":"user","content":"q"}]}"#,
        )
        .expect("a start body parses");
        assert_eq!(request.liveness_policy, None);
        let request = serde_json::from_str::<StartRunRequest>(
            r#"{"messages":[{"role":"user","content":"q"}],"liveness_policy":"Cancel"}"#,
        )
        .expect("a start body with a liveness policy parses");
        assert_eq!(request.liveness_policy, Some(StartLivenessPolicy::Cancel));
    }

    /// A start body without `history`, or with `supplied`, takes its
    /// messages as the whole conversation. With `session` in any case, its
    /// one user message is the new user message, with the author its `name`
    /// gives.
    #[test]
    fn a_start_body_reads_history_supplied_or_its_one_user_message_from_the_session() {
        for body in [
            r#"{"messages":[{"role":"user","content":"q"}]}"#,
            r#"{"messages":[{"role":"user","content":"q"}],"history":"Supplied"}"#,
            r#"{"messages":[{"role":"user","content":"q"}],"history":null}"#,
        ] {
            let request = serde_json::from_str::<StartRunRequest>(body).expect("a start body");
            assert!(
                matches!(&request.input, StartInput::Supplied(messages) if messages.as_slice().len() == 1),
                "{body}"
            );
        }
        for (body, author) in [
            (
                r#"{"messages":[{"role":"user","content":"q","name":"U1"}],"history":"session"}"#,
                Some("U1"),
            ),
            (
                r#"{"messages":[{"role":"user","content":"q"}],"history":"SESSION"}"#,
                None,
            ),
        ] {
            let request = serde_json::from_str::<StartRunRequest>(body).expect("a start body");
            let StartInput::FromSession(message) = request.input else {
                panic!("{body} takes its history from the session");
            };
            let (text, read_author) = message.into_parts();
            assert_eq!(text, "q");
            assert_eq!(
                read_author
                    .as_ref()
                    .map(aura_events::message_author::MessageAuthor::as_str),
                author
            );
        }
    }
}
