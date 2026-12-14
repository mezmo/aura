use a2a::VERSION;
use aura::RigBuilder;
use aura::{ResponseContent, StreamingAgent, UsageState};
use aura_events::claim::ClaimToken;
use aura_events::{AgentInfo, NativeToolOverview, ServerInfo};
use axum::Json;
use axum::body::Body;
use axum::extract::{Query, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use bytes::Bytes;
use chrono::Utc;
use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use tokio::sync::{mpsc, oneshot};
use tokio_stream::wrappers::ReceiverStream;
use tracing::{Instrument, error};
use uuid::Uuid;

use aura::journal::JournalItem;
use aura::runtime::{
    Admitted, Attach, AttachError, Caller, EarlierMessage, FailureAfterAccepted, FollowedRun,
    FollowedRunItem, RunHistory, RunTarget, StartError, StartRefusalReason, StartRun, WhenBusy,
};
use aura::session_store::SessionStoreError;
use aura_events::run::{
    CancelCause, LifecycleEvent, Liveness, LivenessPolicy, RunEnding, RunMetadata,
    SessionEventPayload,
};
use futures_util::StreamExt;
use futures_util::stream::BoxStream;

use crate::refused_starts::{RefusedStart, StartAdmission};
use crate::streaming::{
    CollectedRun, HEARTBEAT_INTERVAL, SseProjector, StoreRefusedRun, StreamConfig,
    StreamOtelContext, StreamOutcome, StreamTermination, StreamingCallbacks, Timeouts, TurnContext,
    collect_body, collect_stream_to_completion, process_sse_stream_full, sse_body,
};
use crate::types::*;
use aura::metrics::{AgentRole, Ingress, RunMeasure};

// ---------------------------------------------------------------------------
// The runtime-backed chat path.
// ---------------------------------------------------------------------------

/// A parsed and resolved chat completion request. It holds what a run needs
/// to start and what its response is built from.
pub(crate) struct ChatRequest {
    pub(crate) config: aura_config::Config,
    /// The request's chat id.
    pub(crate) chat: aura::SessionId,
    /// The headers of the request.
    pub(crate) headers: HashMap<String, String>,
    /// The turn the response renders: completion id, model, timestamp,
    /// `max_tokens`, correlation.
    pub(crate) turn: TurnContext,
    pub(crate) prompt: String,
    pub(crate) history: Vec<aura::Message>,
    /// The client-side tools the request defined.
    pub(crate) client_tools: Option<Vec<aura::builder::ClientTool>>,
    pub(crate) user: Option<String>,
    /// The request's `metadata`.
    pub(crate) metadata: RunMetadata,
}

impl ChatRequest {
    /// Whether the request defined client-side tools.
    pub(crate) fn has_client_tools(&self) -> bool {
        self.client_tools.is_some()
    }
}

/// A run started for a chat request. It holds the run as the request
/// follows it on the lane its run is on, and what the response still needs
/// from the request.
pub(crate) struct StartedRun {
    pub(crate) run_id: aura::RunId,
    /// The runtime session the run is on: one of the chat's lanes.
    pub(crate) session: aura::RunSession,
    pub(crate) followed_run: FollowedRun,
    /// The turn the response renders.
    pub(crate) turn: TurnContext,
    /// The request's chat id.
    pub(crate) chat: aura::SessionId,
}

/// A streaming completion served from the runtime: the SSE body and the ids
/// for its response headers.
pub struct ChatStream {
    /// The request's chat id.
    pub(crate) chat: aura::SessionId,
    /// The run that answers the request.
    pub(crate) run_id: aura::RunId,
    /// The runtime session the run is on.
    pub(crate) session_id: aura::SessionId,
    pub(crate) bytes: BoxStream<'static, Result<Bytes, std::io::Error>>,
}

impl ChatStream {
    /// The SSE body.
    pub fn into_bytes(self) -> BoxStream<'static, Result<Bytes, std::io::Error>> {
        self.bytes
    }
}

/// Why a run could not be started for a chat request.
#[derive(Debug, thiserror::Error)]
pub enum StartChatError {
    /// The runtime refused the start.
    #[error(transparent)]
    Start(#[from] StartError),
    /// The run failed before its `Started` event. `error` is the run's own
    /// error text.
    #[error("the run failed before it started: {error}")]
    FailedBeforeStart { error: String },
    #[error(
        "the run was cancelled before it started: {cause}{}",
        .reason.as_deref().map_or_else(String::new, |reason| format!(" ({reason})"))
    )]
    CancelledBeforeStart {
        cause: CancelCause,
        /// The reason the cancel came with.
        reason: Option<String>,
    },
    #[error("the session's stream ended before the run started")]
    EndedBeforeStart,
    /// The session store's refusal that stopped the run before its
    /// `Started`, or word that the run's ending was given up before it.
    #[error(
        "the session store refused a write before the run started{}",
        .refusal.as_ref().map_or_else(String::new, |refusal| format!(": {refusal}"))
    )]
    StoreRefusedStart {
        /// The store's refusal that stopped the run.
        refusal: Option<SessionStoreError>,
    },
    /// The session store's refusal, before the run's `Started`, of an
    /// event of the run's ending, which no later try can pass.
    #[error(
        "the session store refused an event of the run's ending before the run started, in a way no later try can pass: {refusal}"
    )]
    EndingUnavailable { refusal: SessionStoreError },
}

impl StartChatError {
    /// The HTTP response for the refusal, in the OpenAI error envelope:
    ///
    /// - 409 `session_busy` when every lane of the request's chat is busy,
    ///   with the reason each lane is busy. A start on one named session
    ///   gets 409 too when the session has a live run or another client
    ///   holds its claim. Each case has its own message.
    /// - 503 when the start is refused because the runtime is shutting down,
    ///   or the run is cancelled for a shutdown before `Started`.
    /// - 503 `service_unavailable` when the session store refused the start,
    ///   for example by refusing the run's `Accepted` or a write the run's
    ///   `Started` waited on, and a later try can land; 500 `internal_error`
    ///   when none can. Neither message names the store's error (see
    ///   [`store_refused_write_response`]).
    /// - 503 `service_unavailable` when the session store refused an event
    ///   of the run's ending before `Started`, with the message a request
    ///   gets for that refusal after `Started` (see
    ///   [`ChatError::into_http_response`]). The refusal is logged here.
    /// - 500 `internal_error` with a message that names no cause for a run
    ///   that ended before its `Accepted` with no refusal from the store.
    /// - 500 `internal_error` for everything else, with the refusal in the
    ///   message: a failure or any other cancel before `Started`, a stream
    ///   that ended before `Started`, and any refusal this crate does not
    ///   know.
    pub fn into_http_response(self) -> Response {
        match &self {
            Self::Start(busy @ StartError::ConversationBusy { .. }) => error_response(
                StatusCode::CONFLICT,
                format!("{busy}; wait for a lane to finish or use another chat_session_id"),
                "session_busy",
            ),
            Self::Start(StartError::RunInProgress(run)) => error_response(
                StatusCode::CONFLICT,
                format!(
                    "the session is already running {run}; wait for it or use another chat_session_id"
                ),
                "session_busy",
            ),
            Self::Start(
                StartError::AlreadyClaimed { by }
                | StartError::FailedAfterAccepted {
                    failure: FailureAfterAccepted::AttachRefused(AttachError::AlreadyClaimed { by }),
                    ..
                },
            ) => error_response(
                StatusCode::CONFLICT,
                format!(
                    "another client holds this session (observer {by}); wait for it or use another chat_session_id"
                ),
                "session_busy",
            ),
            Self::Start(
                StartError::ShuttingDown
                | StartError::FailedAfterAccepted {
                    failure: FailureAfterAccepted::AttachRefused(AttachError::ShuttingDown),
                    ..
                },
            )
            | Self::CancelledBeforeStart {
                cause: CancelCause::Shutdown,
                ..
            } => shutting_down_response(),
            Self::Start(
                StartError::Store(refusal)
                | StartError::BehindRefusedWrite { refusal }
                | StartError::FailedAfterAccepted {
                    failure:
                        FailureAfterAccepted::AttachRefused(
                            AttachError::Store(refusal)
                            | AttachError::BehindRefusedWrite { refusal },
                        ),
                    ..
                },
            )
            | Self::StoreRefusedStart {
                refusal: Some(refusal),
            } => store_refused_write_response(refusal),
            Self::EndingUnavailable { refusal } => {
                tracing::warn!(%refusal, "the session store refused the run's ending before the run started; answering 503");
                ending_unavailable_response()
            }
            Self::StoreRefusedStart { refusal: None } => {
                error!(
                    "the run settled before it started, and the session store did not record its ending"
                );
                error_response(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    STORE_FAILED_MESSAGE,
                    "internal_error",
                )
            }
            Self::Start(StartError::RunEndedBeforeAccepted { run }) => {
                error!(run_id = %run, "the run ended before its Accepted was journaled");
                error_response(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    "The run could not be started",
                    "internal_error",
                )
            }
            Self::Start(_)
            | Self::FailedBeforeStart { .. }
            | Self::CancelledBeforeStart { .. }
            | Self::EndedBeforeStart => error_response(
                StatusCode::INTERNAL_SERVER_ERROR,
                self.to_string(),
                "internal_error",
            ),
        }
    }
}

/// Why a chat completion could not be served.
#[derive(Debug)]
pub enum ChatError {
    Prepare(PrepareError),
    Start(StartChatError),
    /// The session store refused a write the run's response waited on.
    StoreRefused(StoreRefusedRun),
}

impl From<PrepareError> for ChatError {
    fn from(error: PrepareError) -> Self {
        Self::Prepare(error)
    }
}

impl From<StartChatError> for ChatError {
    fn from(error: StartChatError) -> Self {
        Self::Start(error)
    }
}

impl ChatError {
    /// The HTTP response for the error. A refusal by the session store
    /// names no store error:
    ///
    /// - 503 `service_unavailable` when the store refused one of the run's
    ///   events, which stopped the run, and a later try can land.
    /// - 500 `internal_error` when it cannot, and when the store will not
    ///   record the run's ending.
    /// - 503 `service_unavailable` when the store refused an event of the
    ///   run's ending in a way no later try can pass.
    pub fn into_http_response(self) -> Response {
        match self {
            Self::Prepare(error) => error.into_http_response(),
            Self::Start(error) => error.into_http_response(),
            Self::StoreRefused(StoreRefusedRun::StoppedByRefusal(refusal))
                if refusal.can_land_later() =>
            {
                error_response(
                    StatusCode::SERVICE_UNAVAILABLE,
                    "The session store is not taking writes, so this run stopped before it finished",
                    "service_unavailable",
                )
            }
            Self::StoreRefused(StoreRefusedRun::StoppedByRefusal(_)) => error_response(
                StatusCode::INTERNAL_SERVER_ERROR,
                STORE_FAILED_MESSAGE,
                "internal_error",
            ),
            Self::StoreRefused(StoreRefusedRun::EndingGivenUp) => error_response(
                StatusCode::INTERNAL_SERVER_ERROR,
                "The session store could not record the run's ending",
                "internal_error",
            ),
            Self::StoreRefused(StoreRefusedRun::EndingUnavailable(_)) => {
                ending_unavailable_response()
            }
        }
    }
}

impl ChatError {
    /// What the error says of the start of its run: refused before the run
    /// was admitted, with why and the given agent the request named, or
    /// admitted, once the run's `Accepted` landed. A chat names no runtime
    /// session, since the runtime picks its lane.
    fn start_admission(&self, agent: Option<String>) -> StartAdmission {
        let reason = match self {
            Self::Prepare(PrepareError::NotFound(_)) => StartRefusalReason::AgentNotFound,
            Self::Prepare(PrepareError::BadRequest(_)) => StartRefusalReason::InvalidRequest,
            Self::Prepare(PrepareError::Internal(_)) => StartRefusalReason::InternalError,
            Self::Start(StartChatError::Start(refused)) => match refused.refusal_before_admission()
            {
                Some(reason) => reason,
                None => return StartAdmission::Admitted,
            },
            Self::Start(_) | Self::StoreRefused(_) => return StartAdmission::Admitted,
        };
        StartAdmission::Refused(RefusedStart {
            reason,
            session_id: None,
            agent,
        })
    }
}

impl std::fmt::Display for ChatError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Prepare(error) => error.fmt(f),
            Self::Start(error) => error.fmt(f),
            Self::StoreRefused(StoreRefusedRun::StoppedByRefusal(refusal)) => write!(
                f,
                "the session store refused one of the run's events, which stopped the run: {refusal}"
            ),
            Self::StoreRefused(StoreRefusedRun::EndingGivenUp) => {
                f.write_str("the session store will not record the run's ending")
            }
            Self::StoreRefused(StoreRefusedRun::EndingUnavailable(refusal)) => write!(
                f,
                "the session store refused an event of the run's ending in a way no later try can pass: {refusal}"
            ),
        }
    }
}

impl std::error::Error for ChatError {}

/// Parses and resolves a chat completion request. It finds the agent the
/// request names, takes the prompt and history from its messages, collects
/// its client tools, and sets up the turn its response renders. It does not
/// build an agent.
///
/// The turn's correlation is read from the current span, so call this
/// inside the request's span.
pub(crate) fn parse_request(
    state: &AppState,
    req: ChatCompletionRequest,
    chat: aura::SessionId,
    headers: HashMap<String, String>,
) -> Result<ChatRequest, PrepareError> {
    let config = state.resolve_config(req.model.as_deref()).ok_or_else(|| {
        match req.model.as_deref().or(state.default_agent.as_deref()) {
            Some(name) => PrepareError::NotFound(name.to_owned()),
            None => PrepareError::BadRequest("you must provide a model parameter".to_owned()),
        }
    })?;
    let serves_skills = !config.agent.skills.local.is_empty();
    let (prompt, history) =
        convert_chat_messages(&req.messages, req.tools.is_some(), serves_skills)?;
    validate_hitl_delivery_mode(&config, &req)?;

    let (provider, model) = config.agent.llm.model_info();
    let turn = TurnContext::new(
        format!("chatcmpl-{}", Uuid::new_v4()),
        format!("{provider}/{model}"),
        u64::try_from(Utc::now().timestamp()).unwrap_or(0),
        req.max_tokens,
        chat.as_str(),
    );
    let turn = if config.orchestration_enabled() {
        turn.with_orchestration()
    } else {
        turn
    };
    let client_tools = req
        .tools
        .map(|tools| tools.iter().map(aura::builder::ClientTool::from).collect());

    Ok(ChatRequest {
        config,
        chat,
        headers,
        turn,
        prompt,
        history,
        client_tools,
        user: req.user,
        metadata: req.metadata.into_iter().flatten().collect(),
    })
}

/// Starts the run with the request's prompt, history and tools under
/// `liveness` on a lane of the request's chat id, attaches to that lane's
/// session as `attach` says, and
/// waits for the run's `Started` event before returning. A run that fails
/// before it starts comes back as an error, not as a stream.
///
/// `run_span` creates the run's `agent.stream` span, which declares
/// `run.id`. The span is handed to the runtime, which records the run on it
/// once the agent is prepared. If the start is refused, or the run ends
/// before `Started`, this function records the refusal on the span (see
/// [`record_refusal`]). For a run that ended before `Started`, it records
/// the run's id too.
///
/// A start refused before the runtime made a run leaves the span with no
/// `run.id`. The runs a busy chat's refusal names belong to other requests,
/// and its text already says which. A start that
/// [`start_attached`](aura::runtime::AgentRuntime::start_attached) refuses
/// after it made a run leaves on the span whatever the runtime recorded for
/// that run, beside the refusal.
///
/// The run's id also goes on the current (request) span as
/// `http.request_id`.
pub(crate) async fn start_run(
    state: &AppState,
    request: ChatRequest,
    attach: Attach,
    liveness: Liveness,
    run_span: impl FnOnce() -> tracing::Span,
) -> Result<StartedRun, StartChatError> {
    let ChatRequest {
        config,
        chat,
        headers,
        turn,
        prompt,
        history,
        client_tools,
        user,
        metadata,
    } = request;
    let span = run_span();
    let admitted = state
        .runtime
        .start_attached(
            StartRun {
                agent: Some(config.agent_id().to_owned()),
                fail_on_agent_mismatch: false,
                req_headers: Some(headers),
                client_tools,
                run_tools: state.run_tools(&config),
                target: RunTarget::Conversation { chat: chat.clone() },
                prompt,
                // A chat request's `name` on a message is not read as its
                // author.
                prompt_author: None,
                history: RunHistory::Supplied(
                    history.into_iter().map(EarlierMessage::from).collect(),
                ),
                // A chat request's system messages are its instructions.
                instructions: None,
                // A chat request connects only its agent's own MCP servers.
                mcp_servers: aura::runtime::RequestedMcpServers::default(),
                // A chat request's events go back on its own response.
                webhooks: Vec::new(),
                timeout: optional_secs(state.streaming_timeout_secs),
                liveness,
                // A chat request's `metadata` is the caller's, for the span:
                // OpenAI lets it hold text that `x-aura-metadata` pairs
                // cannot, so it is not the run's.
                metadata: RunMetadata::default(),
                caller: Some(Caller { user, metadata }),
                claim_token: None,
                idempotency_key: None,
                when_busy: WhenBusy::Refuse,
                span: span.clone(),
            },
            attach,
        )
        .await;
    let Admitted {
        run,
        session,
        subscription,
    } = match admitted {
        Ok(admitted) => admitted,
        Err(refused) => {
            let refused = StartChatError::from(refused);
            record_refusal(&span, &refused);
            return Err(refused);
        }
    };
    aura::logging::set_span_attribute(
        &tracing::Span::current(),
        "http.request_id",
        run.to_string(),
    );

    let mut followed_run = state.runtime.follow_run(&run, subscription);
    match read_to_started(&mut followed_run, run).await {
        Ok(()) => Ok(StartedRun {
            run_id: run,
            session,
            followed_run,
            turn,
            chat,
        }),
        Err(refused) => {
            error!(run_id = %run, "{refused}");
            span.record("run.id", tracing::field::display(run));
            record_refusal(&span, &refused);
            Err(refused)
        }
    }
}

/// Records on the run's `agent.stream` span why the run never started.
///
/// - A start the runtime refused goes to [`record_refused_start`].
/// - A run cancelled before `Started` is recorded as cancelled, with the
///   cancel's cause, the same way the runtime records it. A shutdown or a
///   client that left is not an error. The runtime may have recorded this
///   already.
/// - Anything else (the run failed, its stream ended, or the session store
///   refused the start) is recorded as an error with its message.
fn record_refusal(span: &tracing::Span, refused: &StartChatError) {
    match refused {
        StartChatError::Start(refused) => record_refused_start(span, refused),
        StartChatError::CancelledBeforeStart { cause, reason } => {
            aura::runtime::record_ending(
                span,
                &RunEnding::Cancelled {
                    cause: *cause,
                    reason: reason.clone(),
                },
            );
        }
        StartChatError::FailedBeforeStart { .. }
        | StartChatError::EndedBeforeStart
        | StartChatError::StoreRefusedStart { .. }
        | StartChatError::EndingUnavailable { .. } => {
            aura::logging::set_span_error(span, refused.to_string());
        }
    }
}

/// Records on a run's `agent.stream` span that the runtime refused to start
/// the run. A refusal because the server is shutting down is recorded as a
/// cancel for shutdown, not an error, the same way the runtime records it.
/// Any other refusal is recorded as an error with its message.
pub(crate) fn record_refused_start(span: &tracing::Span, refused: &StartError) {
    match refused {
        StartError::ShuttingDown
        | StartError::FailedAfterAccepted {
            failure: FailureAfterAccepted::AttachRefused(AttachError::ShuttingDown),
            ..
        } => aura::runtime::record_ending(
            span,
            &RunEnding::Cancelled {
                cause: CancelCause::Shutdown,
                reason: None,
            },
        ),
        other => aura::logging::set_span_error(span, other.to_string()),
    }
}

/// Reads the given followed run until its `Started` event is recorded. The
/// start counts as refused if the run ends first, or if the stream ends or
/// skips events before `Started` arrives:
///
/// - The run's ending, recorded or emitted, answers as the ending says
///   (see [`refusal_from_ending`]).
/// - A refusal by the session store that stopped the run answers with that
///   refusal.
/// - An ending the store gave up answers as a refusal by the store, with
///   no refusal to name.
/// - An ending the store refused in a way no later try can pass answers
///   with that refusal.
/// - A gap, a store that could not be read, or the end of the stream
///   answers that the stream ended before the run started.
async fn read_to_started(
    followed_run: &mut FollowedRun,
    run: aura::RunId,
) -> Result<(), StartChatError> {
    while let Some(item) = followed_run.next().await {
        let (run_of_event, payload) = match &item {
            FollowedRunItem::Journal(JournalItem::Recorded(event)) => {
                (event.run_id, &event.payload)
            }
            FollowedRunItem::Emitted(event) => (event.run_id, &event.payload),
            FollowedRunItem::StoppedByRefusal(refusal) => {
                return Err(StartChatError::StoreRefusedStart {
                    refusal: Some(refusal.clone()),
                });
            }
            FollowedRunItem::EndingGivenUp => {
                return Err(StartChatError::StoreRefusedStart { refusal: None });
            }
            FollowedRunItem::EndingUnavailable(refusal) => {
                return Err(StartChatError::EndingUnavailable {
                    refusal: refusal.clone(),
                });
            }
            FollowedRunItem::Journal(JournalItem::Gap { resumed_at }) => {
                tracing::warn!(run_id = %run, %resumed_at, "the session's stream skipped events before the run started");
                return Err(StartChatError::EndedBeforeStart);
            }
            FollowedRunItem::Journal(JournalItem::StoreUnreadable { from }) => {
                tracing::warn!(run_id = %run, %from, "the session's store could not be read before the run started");
                return Err(StartChatError::EndedBeforeStart);
            }
            FollowedRunItem::Journal(JournalItem::Unknown { .. }) => continue,
        };
        if run_of_event != Some(run) {
            continue;
        }
        let SessionEventPayload::Lifecycle(lifecycle) = payload else {
            continue;
        };
        if matches!(lifecycle, LifecycleEvent::Started { .. }) {
            return Ok(());
        }
        if let Some(refused_start) = refusal_from_ending(lifecycle) {
            return Err(refused_start);
        }
    }
    Err(StartChatError::EndedBeforeStart)
}

/// The refusal of a start whose run ended with the given event before its
/// `Started`, or `None` for an event that is not an ending.
fn refusal_from_ending(lifecycle: &LifecycleEvent) -> Option<StartChatError> {
    match lifecycle.ending()? {
        RunEnding::Failed { error } => Some(StartChatError::FailedBeforeStart { error }),
        RunEnding::Cancelled { cause, reason } => {
            Some(StartChatError::CancelledBeforeStart { cause, reason })
        }
        // A run finishes or parks only after it has streamed, and that
        // comes after `Started`. This arm is defensive, and it counts as a
        // stream that ended before the start.
        RunEnding::Finished | RunEnding::Parked => Some(StartChatError::EndedBeforeStart),
    }
}

/// The message of a 503 for a write the session store refused that a later
/// try can land.
const STORE_NOT_TAKING_WRITES_MESSAGE: &str =
    "The session store is not taking writes right now; try again later";

/// The message of a 500 for a write the session store refused that no later
/// try can land.
const STORE_FAILED_MESSAGE: &str = "The session store failed";

/// The message of a 503 for a run whose ending the session store refused.
const ENDING_UNAVAILABLE_MESSAGE: &str =
    "The session store is not taking writes, so this run's ending is not recorded";

/// The response to a run whose ending the session store refused, before
/// its `Started` or after.
fn ending_unavailable_response() -> Response {
    error_response(
        StatusCode::SERVICE_UNAVAILABLE,
        ENDING_UNAVAILABLE_MESSAGE,
        "service_unavailable",
    )
}

/// The response to a write the session store refused, with a message that
/// names no store error: a 503 when a later try can land, and a 500 when
/// none can. The refusal is logged here in full, at `warn!` for the 503 and
/// `error!` for the 500.
pub(crate) fn store_refused_write_response(refusal: &SessionStoreError) -> Response {
    if refusal.can_land_later() {
        tracing::warn!(%refusal, "the session store refused a write; answering 503");
        error_response(
            StatusCode::SERVICE_UNAVAILABLE,
            STORE_NOT_TAKING_WRITES_MESSAGE,
            "service_unavailable",
        )
    } else {
        tracing::error!(%refusal, "the session store refused a write that no later try can land; answering 500");
        error_response(
            StatusCode::INTERNAL_SERVER_ERROR,
            STORE_FAILED_MESSAGE,
            "internal_error",
        )
    }
}

/// The stream config for serving `request` from the runtime, built from
/// `state`'s settings.
fn runtime_stream_config(
    state: &AppState,
    request: &ChatRequest,
    emit_custom_events: bool,
    emit_reasoning: bool,
) -> StreamConfig {
    StreamConfig::new(
        emit_custom_events,
        emit_reasoning,
        state.tool_result_mode,
        state.tool_result_max_length,
    )
    .with_fallback_tool_parsing(request.config.is_fallback_tool_parsing_enabled())
    .with_client_tools(request.has_client_tools())
    .with_debug_provider_errors(state.debug_provider_errors)
}

/// Serves a streaming completion from the runtime. Returns the SSE body and
/// the chat id for its headers. The request claims the lane its run is
/// on, with presence, until the body has read the run's ending or the client
/// stops reading. `run_span` creates the run's `agent.stream` span, as
/// described on `start_run`.
pub async fn stream_chat(
    state: &AppState,
    req: ChatCompletionRequest,
    session: aura::SessionId,
    headers: HashMap<String, String>,
    run_span: impl FnOnce() -> tracing::Span,
) -> Result<ChatStream, ChatError> {
    let request = parse_request(state, req, session, headers)?;
    let config = runtime_stream_config(
        state,
        &request,
        state.aura_custom_events,
        state.aura_emit_reasoning,
    );
    let StartedRun {
        run_id,
        session: run_session,
        followed_run,
        turn,
        chat,
    } = start_run(
        state,
        request,
        // A chat request sends no claim token and is told none, so its lane
        // is claimed with a token nobody else holds.
        Attach::claiming(ClaimToken::mint()).present(),
        // Nobody else reads this run, so it stops once its client stops
        // reading.
        Liveness::default(),
        run_span,
    )
    .await?;
    let timeouts = Timeouts {
        first_chunk: optional_secs(state.first_chunk_timeout_secs),
        inactivity: optional_secs(state.stream_inactivity_timeout_secs),
        heartbeat: Some(HEARTBEAT_INTERVAL),
    };
    let bytes = sse_body(
        Arc::clone(&state.runtime),
        followed_run,
        SseProjector::new(config, turn, run_id),
        timeouts,
    );
    Ok(ChatStream {
        chat,
        run_id,
        session_id: run_session.id(),
        bytes,
    })
}

/// Serves a non-streaming completion from the runtime. The request claims
/// the lane its run is on, without presence, until the run ends. A client
/// that leaves before then lets go of the claim, and the run goes on to its
/// ending. `run_span` creates the run's `agent.stream` span, as described on
/// `start_run`.
pub async fn complete_chat(
    state: &AppState,
    req: ChatCompletionRequest,
    session: aura::SessionId,
    headers: HashMap<String, String>,
    run_span: impl FnOnce() -> tracing::Span,
) -> Result<ChatCompletionResponse, ChatError> {
    let request = parse_request(state, req, session, headers)?;
    let config = runtime_stream_config(state, &request, false, false);
    let StartedRun {
        run_id,
        followed_run,
        turn,
        chat,
        ..
    } = start_run(
        state,
        request,
        // Claimed with a token nobody else holds, as `stream_chat` claims.
        Attach::claiming(ClaimToken::mint()),
        // Nothing is sent until the run ends, so a proxy's idle timeout can
        // drop the connection partway through a long run. Stopping the run
        // then could leave a tool call with side effects half done.
        Liveness {
            policy: LivenessPolicy::Continue,
            grace: std::time::Duration::ZERO,
        },
        run_span,
    )
    .await?;
    let response_ctx = ResponseContext {
        completion_id: turn.completion_id.clone(),
        model_str: turn.model_str.clone(),
        created_timestamp: turn.created_timestamp,
        chat_session_id: chat,
    };
    let max_tokens = turn.max_tokens;
    let CollectedRun {
        outcome,
        billed_usage,
    } = collect_body(followed_run, SseProjector::new(config, turn, run_id))
        .await
        .map_err(|refusal| {
            refusal.log(run_id);
            ChatError::StoreRefused(refusal)
        })?;
    // `outcome.usage` is what the run's final response reported. A run that
    // ends without one reports what it billed, from its terminal event. With
    // no final response, that is the hook's totals, the same figure the
    // request-bound path reports. If the collection stopped before the run's
    // ending, at a gap or a closed stream, there is no terminal event to
    // read, so the response reports the usage in the run's facts so far, or
    // zero once the runtime no longer holds the run.
    let usage = outcome.usage.map_or_else(
        || {
            let billed = billed_usage
                .or_else(|| state.runtime.facts(&run_id).map(|facts| facts.run().usage))
                .unwrap_or_default();
            (
                billed.prompt_tokens.get(),
                billed.completion_tokens.get(),
                billed.total_tokens.get(),
            )
        },
        |usage| {
            (
                usage.prompt_tokens,
                usage.completion_tokens,
                usage.total_tokens,
            )
        },
    );
    Ok(completion_response(
        response_ctx,
        max_tokens,
        outcome.content,
        usage,
    ))
}

/// A new `agent.stream` span for a run. It starts its own trace, and its
/// `run.id` is left empty for the runtime to fill in.
pub(crate) fn agent_stream_span() -> tracing::Span {
    tracing::info_span!(parent: None, "agent.stream", run.id = tracing::field::Empty)
}

/// Serves a chat completion from the runtime. The request runs under the
/// same span the request-bound path opens for that kind of response
/// (`streaming_completion` or `non_streaming_completion`). The run's span
/// is [`agent_stream_span`].
async fn serve_from_runtime(
    state: &AppState,
    req: ChatCompletionRequest,
    session: aura::SessionId,
    headers: HashMap<String, String>,
) -> Response {
    let named_agent = req.model.clone();
    if req.stream == Some(true) {
        let request_span = tracing::info_span!("streaming_completion", session.id = %session);
        match stream_chat(state, req, session, headers, agent_stream_span)
            .instrument(request_span)
            .await
        {
            Ok(stream) => {
                let ChatStream {
                    chat,
                    run_id,
                    session_id,
                    bytes,
                } = stream;
                let run_id = run_id.to_string();
                (
                    StatusCode::OK,
                    [
                        (axum::http::header::CONTENT_TYPE, "text/event-stream"),
                        (axum::http::header::CACHE_CONTROL, "no-cache"),
                        (
                            axum::http::HeaderName::from_static("x-accel-buffering"),
                            "no",
                        ),
                        (
                            axum::http::HeaderName::from_static("x-chat-session-id"),
                            chat.as_str(),
                        ),
                        (
                            axum::http::HeaderName::from_static(aura_events::header_names::RUN_ID),
                            run_id.as_str(),
                        ),
                        (
                            axum::http::HeaderName::from_static(
                                aura_events::header_names::SESSION_ID,
                            ),
                            session_id.as_str(),
                        ),
                    ],
                    Body::from_stream(bytes),
                )
                    .into_response()
            }
            Err(error) => error
                .start_admission(named_agent)
                .on(error.into_http_response()),
        }
    } else {
        let request_span = tracing::info_span!("non_streaming_completion", session.id = %session);
        match complete_chat(state, req, session, headers, agent_stream_span)
            .instrument(request_span)
            .await
        {
            Ok(response) => Json(response).into_response(),
            Err(error) => error
                .start_admission(named_agent)
                .on(error.into_http_response()),
        }
    }
}

// ---------------------------------------------------------------------------
// The request-bound path.
// ---------------------------------------------------------------------------

/// Guard over a request's pending approvals.
struct RequestResourceGuard {
    request_id: String,
    pending_approvals: aura::hitl::PendingApprovals,
}

impl RequestResourceGuard {
    fn new(request_id: String, pending_approvals: aura::hitl::PendingApprovals) -> Self {
        Self {
            request_id,
            pending_approvals,
        }
    }
}

impl Drop for RequestResourceGuard {
    /// Cancels the request's approvals, on panic as well as on return.
    fn drop(&mut self) {
        // Synchronous so parked awaits cancel even when the runtime is
        // shutting down and the spawn below never polls.
        self.pending_approvals
            .cancel_request_local(&self.request_id);

        // Use try_current to avoid panic during runtime shutdown
        if let Ok(handle) = tokio::runtime::Handle::try_current() {
            let id = self.request_id.clone();
            let pending_approvals = self.pending_approvals.clone();
            // Instrument with the span current at drop so cleanup events
            // stay parented to the request's trace.
            let cleanup = tracing::Instrument::instrument(
                async move {
                    pending_approvals.cancel_request(&id).await;
                },
                tracing::Span::current(),
            );
            handle.spawn(cleanup);
        }
        // If no runtime, cleanup is best-effort (server is shutting down anyway)
    }
}

/// Framework-agnostic error returned by `prepare_request` and `build_agent_for_request`.
/// The axum handler layer converts this to a `Response`; other consumers (e.g. the CLI)
/// can convert it to their own error type without depending on axum.
#[derive(Debug)]
pub enum PrepareError {
    BadRequest(String),
    NotFound(String),
    Internal(String),
}

impl PrepareError {
    /// The human-readable error message.
    pub fn message(&self) -> &str {
        match self {
            PrepareError::BadRequest(msg) => msg,
            PrepareError::NotFound(msg) => msg,
            PrepareError::Internal(msg) => msg,
        }
    }

    /// Convert to an axum `Response` for the HTTP layer.
    pub fn into_http_response(self) -> Response {
        match self {
            PrepareError::BadRequest(msg) => {
                error_response(StatusCode::BAD_REQUEST, msg, "invalid_request_error")
            }
            PrepareError::NotFound(model_name) => (
                StatusCode::NOT_FOUND,
                Json(ChatCompletionErrorResponse::ModelNotFound(model_name)),
            )
                .into_response(),
            PrepareError::Internal(msg) => {
                error_response(StatusCode::INTERNAL_SERVER_ERROR, msg, "internal_error")
            }
        }
    }
}

impl std::fmt::Display for PrepareError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.message())
    }
}

/// Used by completion logic to determine how output should be delivered to the client.
/// Both streaming and non-streaming handlers delegate to the same core logic with different
/// delivery modes but the same observability instrumentation and stream processing.
pub struct CompletionConfig {
    pub request_id: String,
    pub timeout_duration: Option<std::time::Duration>,
    pub first_chunk_timeout: Option<std::time::Duration>,
    pub inactivity_timeout: Option<std::time::Duration>,
    pub stream_config: StreamConfig,
    pub turn_context: TurnContext,
    pub stream_shutdown_token: tokio_util::sync::CancellationToken,
    pub active_requests: Arc<ActiveRequestTracker>,
    // OTel values
    pub provider: String,
    pub model: String,
    pub query_for_otel: String,
    pub message_count: usize,
    pub response_content: ResponseContent,
    pub pending_approvals: aura::hitl::PendingApprovals,
}

/// Determines how stream output reaches the client.
pub enum DeliveryMode {
    /// Non-streaming: collect everything, send back via oneshot.
    Collect {
        result_tx: oneshot::Sender<CollectedResult>,
    },
    /// Streaming SSE: send chunks via mpsc.
    Sse {
        chunk_tx: mpsc::Sender<Result<Bytes, String>>,
        heartbeat_interval: std::time::Duration,
    },
}

/// Delivery channels after pre-startup setup. SSE receivers must exist before
/// orchestration can publish side-channel events.
enum DeliveryChannels {
    Collect {
        result_tx: oneshot::Sender<CollectedResult>,
    },
    Sse {
        chunk_tx: mpsc::Sender<Result<Bytes, String>>,
        heartbeat_interval: std::time::Duration,
        agent_events: Option<mpsc::Receiver<aura_events::agent::AgentEvent>>,
    },
}

/// Result sent back via oneshot for the non-streaming path.
pub struct CollectedResult {
    pub outcome: StreamOutcome,
    pub usage_state: UsageState,
}

/// Values needed to build the final JSON response (cloned before spawn).
struct ResponseContext {
    completion_id: String,
    model_str: String,
    created_timestamp: u64,
    chat_session_id: aura::SessionId,
}

/// Build a fresh agent for a request, applying headers_from_request mappings
/// and optionally registering additional tools (e.g., CLI tools in standalone mode)
/// or client-side passthrough tools.
async fn build_agent_for_request(
    builder: RigBuilder,
    req_headers: &HashMap<String, String>,
    additional_tools: Vec<Box<dyn aura::ToolDyn>>,
    client_tools: Option<&[ClientToolDefinition]>,
    run_id: aura::RunId,
    session_id: aura::SessionId,
) -> Result<Arc<aura::Agent>, PrepareError> {
    let client_tool_defs =
        client_tools.map(|tools| tools.iter().map(aura::builder::ClientTool::from).collect());
    let agent = builder
        .build_agent(
            Some(req_headers),
            additional_tools,
            client_tool_defs,
            Some(run_id),
            Some(session_id),
        )
        .await
        .map_err(|e| {
            error!("Failed to build agent: {}", e);
            PrepareError::Internal(format!("Failed to build agent: {e}"))
        })?;
    Ok(Arc::new(agent))
}

/// Shared request setup extracted from the incoming ChatCompletionRequest.
/// Used by both streaming and non-streaming handlers.
pub struct RequestSetup {
    pub query: String,
    pub chat_history: Vec<aura::Message>,
    pub streaming_agent: Arc<dyn StreamingAgent>,
    pub config: aura_config::Config,
    pub completion_id: String,
    pub model_str: String,
    pub created_timestamp: u64,
    pub chat_session_id: aura::SessionId,
    /// Whether the request includes client-side tool definitions and the
    /// server is configured to honor them. The streaming layer uses this to
    /// emit `finish_reason: "tool_calls"` instead of `"stop"` when the LLM
    /// invokes a passthrough tool.
    pub has_client_tools: bool,
    /// Request id (`req_…`) shared by the agent build and the completion stream.
    pub request_id: String,
    /// OpenAI-compatible `user` field, for the `user.id` span attribute.
    pub user_id: Option<String>,
    /// Request `metadata` serialized as a JSON object string, for the
    /// `metadata` span attribute.
    pub metadata_json: Option<String>,
    /// MCP tool schemas for the `llm.tools.{i}.tool.json_schema` span
    /// attributes.
    pub tools_json: Vec<String>,
    /// Labels of the skill invocations rehydrated into `chat_history`.
    pub rehydrated_skills: Vec<String>,
}

/// Extract query, chat history, and build agent -- shared across both code paths.
pub async fn prepare_request(
    data: &AppState,
    req: &mut ChatCompletionRequest,
    chat_session_id: &aura::SessionId,
    req_headers_map: &HashMap<String, String>,
) -> Result<RequestSetup, PrepareError> {
    // Client-side tools go only to a single agent whose config sets
    // `[agent].enable_client_tools`: the single-agent branch below checks the
    // opt-in, and `prepare_agent` applies `client_tool_filter`. An orchestrated
    // config gets none, since `build_streaming_agent_with_tools` drops them
    // with a warning. `has_client_tools` here is a *transport* flag — it tells
    // the streaming layer to keep assistant tool_calls in chat history and emit
    // `finish_reason: "tool_calls"` when one fires.
    let has_client_tools = req.tools.is_some();

    // The run's id, minted before the agent build (single-agent or
    // orchestration) so the build and the completion stream share one value.
    // Its string form is the request id; `RunContext::has_id` says how it is
    // spelled.
    let run_id = aura::RunId::mint();
    let request_id = run_id.to_string();

    // Find the matching config: single-config passthrough > explicit model > DEFAULT_AGENT
    // Single-config servers accept any model field value (clients like LibreChat always send one).
    // Multi-config servers require the model field to match an alias or agent name.
    // Resolved before the history conversion, which needs to know whether this
    // agent owns the skill-tool names.
    let config = if data.configs.len() == 1 {
        data.configs[0].clone()
    } else if let Some(model_name) = req.model.as_deref().or(data.default_agent.as_deref()) {
        data.configs
            .iter()
            .find(|c| c.agent.alias.as_deref().unwrap_or(&c.agent.name) == model_name)
            .cloned()
            .ok_or_else(|| PrepareError::NotFound(model_name.to_string()))?
    } else {
        return Err(PrepareError::BadRequest(
            "you must provide a model parameter".to_string(),
        ));
    };
    let serves_skills = !config.agent.skills.local.is_empty();

    // Single pass: pull the user query out of `messages` and convert the rest
    // into Aura/Rig history, with optional client-tool support (preserves
    // assistant `tool_calls` and `role: "tool"` follow-up results).
    let (query, mut chat_history) =
        convert_chat_messages(&req.messages, has_client_tools, serves_skills)?;

    validate_hitl_delivery_mode(&config, req)?;

    // Tools the server executes for the agent: the deployment's (CLI tools in
    // standalone mode) and the run's (Slack tools for an opted-in agent).
    let additional_tools = (data.additional_tools)();
    let run_tools = data.run_tools(&config);

    // Convert request-supplied client tool definitions once; both paths use them.
    let client_tools_vec: Option<Vec<aura::builder::ClientTool>> = req
        .tools
        .as_deref()
        .map(|tools| tools.iter().map(aura::builder::ClientTool::from).collect());

    // Skill invocations this turn record under the session and the serving
    // agent so later turns can rehydrate them. The agent half keeps a client
    // that switches agents mid-session from having the previous agent's
    // invocations replayed into the new agent's history, where a skill of the
    // same name would resolve against the new agent's content. The anchor
    // addresses the client-visible history frame: the converted history plus
    // this turn's user query message. Recording is unconditional — even a
    // server-generated session id is echoed back via `X-Chat-Session-Id`, so
    // the client may adopt it on its next request, and an id that is never
    // reused just leaves TTL-bounded orphan records.
    let skill_log =
        aura::session_store::SkillLogKey::new(chat_session_id.clone(), config.agent_id());
    let skill_recorder = (!config.agent.skills.local.is_empty()).then(|| {
        Arc::new(aura::skill_tool::SkillInvocationRecorder::new(
            data.session_store.skills(),
            skill_log.clone(),
            u32::try_from(chat_history.len())
                .unwrap_or(u32::MAX)
                .saturating_add(1),
        ))
    });

    // Build the appropriate agent type based on orchestration config
    let (streaming_agent, tools_json): (Arc<dyn StreamingAgent>, Vec<String>) =
        if config.orchestration_enabled() {
            // Orchestration path: build via streaming agent builder (returns Orchestrator).
            let builder = RigBuilder::new(config.clone(), data.pending_approvals.clone())
                .with_hitl_hmac(data.hitl_webhook_hmac.clone())
                .with_skill_recorder(skill_recorder.clone());
            let agent = builder
                .build_streaming_agent_with_tools(
                    Some(req_headers_map),
                    Some(chat_session_id.clone()),
                    client_tools_vec.clone(),
                    Some(run_id),
                    run_tools,
                )
                .await
                .map_err(|e| {
                    error!("Failed to build streaming agent: {}", e);
                    PrepareError::Internal(format!("Failed to build streaming agent: {e}"))
                })?;
            // Worker spans carry their own filtered tool lists.
            (agent, Vec::new())
        } else {
            // Standard path: build Agent with optional additional tools and client tools.
            // Only attach client tools if the agent opted in via [agent].enable_client_tools.
            let client_tools = if config.agent.enable_client_tools {
                req.tools.as_deref()
            } else {
                None
            };
            let builder = RigBuilder::new(config.clone(), data.pending_approvals.clone())
                .with_hitl_hmac(data.hitl_webhook_hmac.clone())
                .with_skill_recorder(skill_recorder.clone());
            let mut additional_tools = additional_tools;
            additional_tools.extend(run_tools());
            let agent = build_agent_for_request(
                builder,
                req_headers_map,
                additional_tools,
                client_tools,
                run_id,
                chat_session_id.clone(),
            )
            .await?;
            let tools_json = agent.otel_llm_tools();
            (agent as Arc<dyn StreamingAgent>, tools_json)
        };

    // Rehydrate this agent's recorded skill invocations for the session into
    // the history before streaming, replaying content against the skills the
    // agent just discovered. A store read failure only costs continuity — the
    // request itself proceeds.
    let rehydrated_skills = if skill_recorder.is_some() && !chat_history.is_empty() {
        match data.session_store.skills().list(&skill_log).await {
            Ok(records) => {
                aura::skill_rehydration::rehydrate_chat_history(
                    &mut chat_history,
                    records,
                    streaming_agent.skills(),
                )
                .await
            }
            Err(e) => {
                tracing::warn!("skipping skill rehydration: session store list failed: {e}");
                Vec::new()
            }
        }
    } else {
        Vec::new()
    };

    let (provider, model) = streaming_agent.get_provider_info();
    let model_str = format!("{provider}/{model}");
    let completion_id = format!("chatcmpl-{}", Uuid::new_v4());
    let created_timestamp = u64::try_from(Utc::now().timestamp()).unwrap_or(0);

    let user_id = req.user.clone().filter(|u| !u.is_empty());
    let metadata_json = req
        .metadata
        .as_ref()
        .filter(|m| !m.is_empty())
        .and_then(|m| serde_json::to_string(m).ok());

    Ok(RequestSetup {
        query,
        chat_history,
        streaming_agent,
        config,
        completion_id,
        model_str,
        created_timestamp,
        chat_session_id: chat_session_id.clone(),
        has_client_tools,
        request_id,
        user_id,
        metadata_json,
        tools_json,
        rehydrated_skills,
    })
}

fn validate_hitl_delivery_mode(
    config: &aura_config::Config,
    req: &ChatCompletionRequest,
) -> Result<(), PrepareError> {
    let uses_conversational_hitl = matches!(
        config.hitl.as_ref().map(|hitl| &hitl.route),
        Some(aura_config::DecisionRouteConfig::Conversational { .. })
    );
    if uses_conversational_hitl && req.stream != Some(true) {
        return Err(PrepareError::BadRequest(
            "conversational HITL requires streaming responses; set `stream: true` so approval prompts can be delivered over SSE"
                .to_string(),
        ));
    }
    Ok(())
}

/// Handle chat completions endpoint
#[tracing::instrument(name = "chat_completions", skip(state, req, headers), fields(otel.kind = "server"))]
pub async fn chat_completions(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Json(mut req): Json<ChatCompletionRequest>,
) -> Response {
    let invalid = |req: &ChatCompletionRequest| {
        StartAdmission::Refused(RefusedStart {
            reason: StartRefusalReason::InvalidRequest,
            session_id: None,
            agent: req.model.clone(),
        })
    };
    // Validate we have messages
    if req.messages.is_empty() {
        return invalid(&req).on(error_response(
            StatusCode::BAD_REQUEST,
            "No messages provided",
            "invalid_request_error",
        ));
    }

    let chat_session_id = match chat_session_id(req.metadata.as_ref(), &headers) {
        Ok(id) => id,
        Err(error) => {
            return invalid(&req).on(error_response(
                StatusCode::BAD_REQUEST,
                error.to_string(),
                "invalid_request_error",
            ));
        }
    };

    let req_headers_map = aura::headers_an_agent_may_see(&headers);

    if state.runtime_chat_completions {
        return serve_from_runtime(&state, req, chat_session_id, req_headers_map).await;
    }

    let setup = match prepare_request(&state, &mut req, &chat_session_id, &req_headers_map).await {
        Ok(s) => s,
        Err(e) => return e.into_http_response(),
    };

    if req.stream == Some(true) {
        handle_streaming_completion(state, setup, req.max_tokens).await
    } else {
        handle_non_streaming_completion(&state, setup, req.max_tokens).await
    }
}

/// A timeout flag as the window it configures, where zero means no window.
///
/// The streaming, first-chunk and inactivity flags each document zero as
/// disabling themselves and are each an `Option` downstream, so the sentinel is
/// resolved here rather than at every place that consults one. A flag whose
/// zero means something else must not use this.
pub(crate) fn optional_secs(secs: u64) -> Option<std::time::Duration> {
    (secs > 0).then(|| std::time::Duration::from_secs(secs))
}

/// Build configuration for the spawned completion task from AppState and RequestSetup.
pub fn build_completion_config(
    data: &AppState,
    setup: &RequestSetup,
    max_tokens: Option<u32>,
    emit_custom_events: bool,
    emit_reasoning: bool,
) -> CompletionConfig {
    let timeout_duration = optional_secs(data.streaming_timeout_secs);
    let first_chunk_timeout = optional_secs(data.first_chunk_timeout_secs);
    let inactivity_timeout = optional_secs(data.stream_inactivity_timeout_secs);
    let request_id = setup.request_id.clone();
    let fallback_tool_parsing = setup.config.is_fallback_tool_parsing_enabled();

    let stream_config = StreamConfig::new(
        emit_custom_events,
        emit_reasoning,
        data.tool_result_mode,
        data.tool_result_max_length,
    )
    .with_fallback_tool_parsing(fallback_tool_parsing)
    .with_client_tools(setup.has_client_tools)
    .with_debug_provider_errors(data.debug_provider_errors);

    let turn_context = {
        let ctx = TurnContext::new(
            setup.completion_id.clone(),
            setup.model_str.clone(),
            setup.created_timestamp,
            max_tokens,
            setup.chat_session_id.as_str(),
        );
        if setup.config.orchestration_enabled() {
            ctx.with_orchestration()
        } else {
            ctx
        }
    };

    let (p, m) = setup.streaming_agent.get_provider_info();
    let (provider, model) = (p.to_string(), m.to_string());
    let response_content = ResponseContent::new();
    let message_count = setup.chat_history.len() + 1; // +1 for the current query

    CompletionConfig {
        request_id,
        timeout_duration,
        first_chunk_timeout,
        inactivity_timeout,
        stream_config,
        turn_context,
        stream_shutdown_token: data.stream_shutdown_token.clone(),
        active_requests: data.active_requests.clone(),
        provider,
        model,
        query_for_otel: setup.query.clone(),
        message_count,
        response_content,
        pending_approvals: data.pending_approvals.clone(),
    }
}

/// Core request completion logic.
///
/// Both streaming and non-streaming handlers delegate here. The `delivery` parameter
/// determines whether output is collected into a oneshot (non-streaming) or streamed
/// via mpsc (SSE).
pub async fn execute_completion(
    setup: RequestSetup,
    config: CompletionConfig,
    delivery: DeliveryMode,
) {
    let _active_guard = ActiveRequestGuard::new(config.active_requests.clone(), Ingress::Http);

    let _resource_guard =
        RequestResourceGuard::new(config.request_id.clone(), config.pending_approvals.clone());

    let invocation_parameters = aura::logging::llm_invocation_parameters(&setup.config.agent.llm);
    let orchestration_enabled = setup.config.orchestration_enabled();
    let agent_name = setup.config.agent_id().to_owned();
    let started = tokio::time::Instant::now();

    // Destructure to move chat_history instead of cloning
    let RequestSetup {
        query,
        chat_history,
        streaming_agent,
        config: _,
        completion_id: _,
        model_str,
        created_timestamp: _,
        chat_session_id,
        has_client_tools: _,
        request_id: _,
        user_id,
        metadata_json,
        tools_json,
        rehydrated_skills,
    } = setup;

    // Create stream with timeout — single path for both Agent and Orchestrator
    let mut run = streaming_agent
        .stream(
            &query,
            chat_history,
            aura::streaming::RunOptions::bounded(config.timeout_duration)
                .cancelled_by(&config.stream_shutdown_token),
            &config.request_id,
        )
        .await;
    let cancel_tx = run.cancel_token();
    let usage_state = run.usage().clone();
    let work_end = run.work_end();

    // The run's events are buffered from the moment it starts, so taking the
    // receiver after `stream` returns loses nothing it already emitted.
    let delivery_channels = match delivery {
        DeliveryMode::Collect { result_tx } => DeliveryChannels::Collect { result_tx },
        DeliveryMode::Sse {
            chunk_tx,
            heartbeat_interval,
        } => DeliveryChannels::Sse {
            chunk_tx,
            heartbeat_interval,
            agent_events: run.take_agent_events(),
        },
    };
    let stream = run.into_events();

    let response_content = config.response_content.clone();
    let otel_ctx = StreamOtelContext {
        provider: config.provider,
        model: config.model,
        request_id: config.request_id.clone(),
        session_id: chat_session_id.to_string(),
        query: config.query_for_otel,
        user_id,
        metadata_json,
        invocation_parameters,
        tools_json,
        message_count: config.message_count,
        response_content: config.response_content,
        system_prompt: streaming_agent.system_prompt().map(str::to_string),
        orchestration_enabled,
    };
    otel_ctx.record_input();

    let termination = match delivery_channels {
        DeliveryChannels::Collect { result_tx } => {
            let (outcome, termination) =
                collect_stream_to_completion(&config.stream_config, &config.turn_context, stream)
                    .await;
            let termination = collected_termination(
                termination,
                &config.stream_shutdown_token,
                started.elapsed(),
                config.timeout_duration,
            );

            if outcome.usage.is_some() && !outcome.content.is_empty() {
                response_content.set(outcome.content.clone());
            }

            let _ = result_tx.send(CollectedResult {
                outcome,
                usage_state: usage_state.clone(),
            });
            termination
        }
        DeliveryChannels::Sse {
            chunk_tx,
            heartbeat_interval,
            agent_events,
        } => {
            let callbacks = StreamingCallbacks {
                request_id: config.request_id.clone(),
                agent: streaming_agent.clone(),
                agent_events,
                usage_state: usage_state.clone(),
                response_content,
                model_name: model_str,
                stream_shutdown_token: config.stream_shutdown_token.clone(),
                rehydrated_skills,
            };

            let termination = process_sse_stream_full(
                &config.stream_config,
                &config.turn_context,
                stream,
                chunk_tx,
                cancel_tx,
                config.timeout_duration,
                heartbeat_interval,
                config.first_chunk_timeout,
                config.inactivity_timeout,
                callbacks,
            )
            .await;
            collected_termination(
                termination,
                &config.stream_shutdown_token,
                started.elapsed(),
                config.timeout_duration,
            )
        }
    };

    let duration = run_duration(started, work_end.as_ref(), &config.stream_shutdown_token).await;
    otel_ctx.record_output(&termination);
    aura::metrics::record_run(RunMeasure {
        agent: &agent_name,
        ingress: Ingress::Http,
        role: AgentRole::Main,
        orchestration: orchestration_enabled,
        error_type: termination.error_type(),
        duration,
        inference_calls: Some(usage_state.llm_turns()),
        // An orchestrated run gets no per-run tool count: the hook that
        // counts them is only on a single agent's stream, and worker and
        // coordinator tool calls are measured per tool in
        // gen_ai.execute_tool.duration instead.
        tool_calls: (!orchestration_enabled).then(|| usage_state.tool_calls()),
    });

    match &termination {
        StreamTermination::Complete => {
            tracing::debug!("Stream producer completed normally");
        }
        StreamTermination::StreamError(err) => {
            tracing::warn!("Stream producer ended with error: {}", err);
        }
        StreamTermination::Disconnected => {
            tracing::info!("Stream producer ended: client disconnected");
        }
        StreamTermination::Timeout => {
            tracing::warn!("Stream producer ended: timeout");
        }
        StreamTermination::Shutdown => {
            tracing::info!("Stream producer ended: server shutdown");
        }
    }

    aura::logging::flush_tracer().await;
}

/// How long a run's reader waits for the run's work to end before recording
/// the run, once its stream has ended (`AgentRun::work_end`).
pub(crate) const WORK_END_GRACE: std::time::Duration = std::time::Duration::from_secs(5);

/// Reads how long a run took as its stream ended, then waits for the run's
/// work to end (`WorkEnd::wait`), so the usage the caller reads next holds
/// what that work recorded and the duration leaves the wait out. A task
/// that is stopped drops its streams on the way out, and what their meters
/// record then lands before the caller records the run. A worker stuck in a
/// tool holds the task past the grace, and the caller goes on without it.
/// The wait ends once `drain`, the server's stream drain, begins, since the
/// drain aborts the caller a few seconds later and a caller that waited
/// through it would lose the run's record.
pub(crate) async fn run_duration(
    started: tokio::time::Instant,
    work_end: Option<&aura::streaming::WorkEnd>,
    drain: &tokio_util::sync::CancellationToken,
) -> std::time::Duration {
    let duration = started.elapsed();
    if let Some(work_end) = work_end {
        work_end.wait(WORK_END_GRACE, drain).await;
    }
    duration
}

/// How a run ended, for the run metric, from how its stream ended. A run
/// the server's drain or its deadline stops ends its stream with an error,
/// or with no item at all when an orchestrated run is cancelled, so read
/// off the stream alone it is a provider failure or a normal end: the
/// collecting path has no timers of its own, and the SSE path's can lose
/// the race to such an ending. A cancelled shutdown token names the drain,
/// and a run at or past its deadline names the timeout.
fn collected_termination(
    from_stream: StreamTermination,
    shutdown: &tokio_util::sync::CancellationToken,
    elapsed: std::time::Duration,
    timeout: Option<std::time::Duration>,
) -> StreamTermination {
    run_cut(shutdown, elapsed, timeout).unwrap_or(from_stream)
}

/// `Shutdown` once the drain has begun, `Timeout` for a run that ran for
/// its deadline or past it, and `None` for a run neither stopped.
pub(crate) fn run_cut(
    shutdown: &tokio_util::sync::CancellationToken,
    elapsed: std::time::Duration,
    timeout: Option<std::time::Duration>,
) -> Option<StreamTermination> {
    if shutdown.is_cancelled() {
        return Some(StreamTermination::Shutdown);
    }
    if timeout.is_some_and(|timeout| elapsed >= timeout) {
        return Some(StreamTermination::Timeout);
    }
    None
}

/// Build the final JSON response for non-streaming completions.
fn build_json_response(
    response_ctx: ResponseContext,
    max_tokens: Option<u32>,
    collected: CollectedResult,
) -> Response {
    // Get usage: prefer stream outcome (from Final), fall back to UsageState from hook
    let usage = collected
        .outcome
        .usage
        .map(|u| (u.prompt_tokens, u.completion_tokens, u.total_tokens))
        .unwrap_or_else(|| collected.usage_state.get_final_usage());

    Json(completion_response(
        response_ctx,
        max_tokens,
        collected.outcome.content,
        usage,
    ))
    .into_response()
}

/// Builds the body of a non-streaming completion from `content` and the
/// usage as `(prompt, completion, total)`. The finish reason is `length`
/// when the completion tokens reached `max_tokens`, and `stop` otherwise.
fn completion_response(
    response_ctx: ResponseContext,
    max_tokens: Option<u32>,
    content: String,
    (prompt_tokens, completion_tokens, total_tokens): (u64, u64, u64),
) -> ChatCompletionResponse {
    let finish_reason = if let Some(max) = max_tokens {
        if completion_tokens >= u64::from(max) {
            "length"
        } else {
            "stop"
        }
    } else {
        "stop"
    };

    let mut response_metadata = HashMap::new();
    response_metadata.insert(
        "chat_session_id".to_string(),
        response_ctx.chat_session_id.to_string(),
    );

    ChatCompletionResponse {
        id: response_ctx.completion_id,
        object: "chat.completion".to_string(),
        created: response_ctx.created_timestamp,
        model: response_ctx.model_str,
        choices: vec![ChatChoice {
            index: 0,
            message: ChatMessage {
                role: Role::Assistant,
                content: Some(content),
                tool_calls: None,
                tool_call_id: None,
                name: None,
            },
            finish_reason: finish_reason.to_string(),
        }],
        usage: Some(Usage {
            prompt_tokens,
            completion_tokens,
            total_tokens,
        }),
        metadata: Some(response_metadata),
    }
}

#[tracing::instrument(name = "non_streaming_completion", skip_all, fields(session.id = %setup.chat_session_id))]
async fn handle_non_streaming_completion(
    data: &Arc<AppState>,
    setup: RequestSetup,
    max_tokens: Option<u32>,
) -> Response {
    let config = build_completion_config(data, &setup, max_tokens, false, false);

    {
        let span = tracing::Span::current();
        aura::logging::set_span_attribute(&span, "http.request_id", config.request_id.clone());
    }

    let response_ctx = ResponseContext {
        completion_id: setup.completion_id.clone(),
        model_str: setup.model_str.clone(),
        created_timestamp: setup.created_timestamp,
        chat_session_id: setup.chat_session_id.clone(),
    };

    let (result_tx, result_rx) = oneshot::channel();

    let agent_span = tracing::info_span!(parent: None, "agent.stream", run.id = %config.request_id);
    let handle = tokio::spawn(
        execute_completion(setup, config, DeliveryMode::Collect { result_tx })
            .instrument(agent_span),
    );
    data.active_requests.track_task(handle);

    match result_rx.await {
        Ok(collected) => build_json_response(response_ctx, max_tokens, collected),
        Err(_) => {
            error!("Completion task panicked or was dropped");
            error_response(
                StatusCode::INTERNAL_SERVER_ERROR,
                "Internal error during completion",
                "internal_error",
            )
        }
    }
}

/// Handle streaming completion using Server-Sent Events.
#[tracing::instrument(name = "streaming_completion", skip_all, fields(session.id = %setup.chat_session_id))]
async fn handle_streaming_completion(
    data: Arc<AppState>,
    setup: RequestSetup,
    max_tokens: Option<u32>,
) -> Response {
    let config = build_completion_config(
        &data,
        &setup,
        max_tokens,
        data.aura_custom_events,
        data.aura_emit_reasoning,
    );

    {
        let span = tracing::Span::current();
        aura::logging::set_span_attribute(&span, "http.request_id", config.request_id.clone());
    }

    let chat_session_id = setup.chat_session_id.clone();

    let (chunk_tx, rx) = mpsc::channel::<Result<Bytes, String>>(data.streaming_buffer_size);

    let heartbeat_interval = std::time::Duration::from_secs(15);

    let agent_span = tracing::info_span!(parent: None, "agent.stream", run.id = %config.request_id);
    let handle = tokio::spawn(
        execute_completion(
            setup,
            config,
            DeliveryMode::Sse {
                chunk_tx,
                heartbeat_interval,
            },
        )
        .instrument(agent_span),
    );
    data.active_requests.track_task(handle);

    use futures_util::TryStreamExt;
    let response_stream = ReceiverStream::new(rx).map_err(std::io::Error::other);

    Response::builder()
        .status(StatusCode::OK)
        .header("Content-Type", "text/event-stream")
        .header("Cache-Control", "no-cache")
        .header("X-Accel-Buffering", "no")
        .header("X-Chat-Session-Id", chat_session_id.as_str())
        .body(Body::from_stream(response_stream))
        .unwrap()
}

/// Convert OpenAI-format chat messages to Rig messages, sanitizing the history:
/// - Drops `system` role messages (Aura's preamble is the authoritative system prompt)
/// - Filters messages with empty/whitespace-only content
/// - Maps `user` and `assistant` roles; skips unknown roles
/// - When `client_tools_enabled`, also handles `Role::Tool` follow-ups and preserves
///   `tool_calls` on assistant messages (so the LLM can correlate the prior call with
///   the result the client just submitted)
/// - When `serves_skills`, drops echoed skill-tool calls and their tool
///   messages (see [`echoed_skill_call_ids`])
///
/// Returns `(query, chat_history)`. The query is extracted from the trailing user
/// message — or from the user message preceding a `Role::Tool` follow-up when
/// client tools are enabled — and removed from the history.
pub(crate) fn convert_chat_messages(
    messages: &[ChatMessage],
    client_tools_enabled: bool,
    serves_skills: bool,
) -> Result<(String, Vec<aura::Message>), PrepareError> {
    let (query, history_msgs) = extract_query_and_history(messages, client_tools_enabled)?;
    let chat_history = convert_history(history_msgs, client_tools_enabled, serves_skills)
        .into_iter()
        .map(|(_, message)| message)
        .collect();
    Ok((query, chat_history))
}

/// Converts the given history messages as [`convert_chat_messages`] does,
/// each paired with the message it came from. A message that converts to
/// nothing is left out.
pub(crate) fn convert_history<M: AsRef<ChatMessage>>(
    history: Vec<&M>,
    client_tools_enabled: bool,
    serves_skills: bool,
) -> Vec<(&M, aura::Message)> {
    let skill_call_ids = if serves_skills {
        echoed_skill_call_ids(&history)
    } else {
        HashSet::new()
    };
    history
        .into_iter()
        .filter_map(|source| {
            convert_message(source.as_ref(), client_tools_enabled, &skill_call_ids)
                .map(|message| (source, message))
        })
        .collect()
}

/// Ids of `load_skill` / `read_skill_file` calls the client echoed back inside
/// assistant `tool_calls`.
///
/// Only meaningful for an agent that serves skills, where those two names are
/// the server's: the stream carries such a call as a `tool_calls` delta, but
/// its result only ever leaves as an `aura.tool_complete` event, so a client
/// that replays the stream verbatim sends back a call with no `role: "tool"`
/// message to answer it. Keeping it would hand the provider an orphaned call,
/// and the session store already restores the same invocation with its
/// content (`aura::skill_rehydration`), so a kept echo would also be spliced
/// twice. Both the echoed call and any tool message addressed to it are
/// dropped from the converted history. An agent with no skills configured
/// does not own the names, so a client tool may use them freely.
fn echoed_skill_call_ids<M: AsRef<ChatMessage>>(history: &[&M]) -> HashSet<String> {
    history
        .iter()
        .map(|m| m.as_ref())
        .filter(|m| m.role == Role::Assistant)
        .flat_map(|m| m.tool_calls.iter().flatten())
        .filter(|tc| aura::skill_tool::is_skill_tool(&tc.function.name))
        .map(|tc| tc.id.clone())
        .collect()
}

/// Separate the query string from the history messages.
///
/// - **Tool follow-up** (last msg is `Role::Tool` && `client_tools_enabled`): finds
///   the most recent `Role::User` message, uses its content as the query, and
///   returns the remaining messages (including the assistant tool-call and the
///   tool result) as history.
/// - **Normal** (last msg is `Role::User`): query is the last message's content,
///   history is everything before it.
/// - **Empty input or other terminal role**: returns an error.
pub(crate) fn extract_query_and_history<M: AsRef<ChatMessage>>(
    messages: &[M],
    client_tools_enabled: bool,
) -> Result<(String, Vec<&M>), PrepareError> {
    let last_msg = messages
        .last()
        .ok_or_else(|| PrepareError::BadRequest("messages array is empty".to_string()))?
        .as_ref();

    if last_msg.role == Role::Tool && client_tools_enabled {
        let last_user_idx = messages
            .iter()
            .rposition(|m| m.as_ref().role == Role::User)
            .ok_or_else(|| {
                PrepareError::BadRequest(
                    "tool result messages require a preceding user message".to_string(),
                )
            })?;
        let query = messages[last_user_idx]
            .as_ref()
            .content
            .clone()
            .unwrap_or_default();
        let history = messages
            .iter()
            .enumerate()
            .filter(|(i, _)| *i != last_user_idx)
            .map(|(_, m)| m)
            .collect();
        Ok((query, history))
    } else if last_msg.role == Role::User {
        let query = last_msg.content.clone().unwrap_or_default();
        let history = messages[..messages.len() - 1].iter().collect();
        Ok((query, history))
    } else {
        Err(PrepareError::BadRequest(format!(
            "Last message must be from user{}, got: {}",
            if client_tools_enabled { " or tool" } else { "" },
            last_msg.role
        )))
    }
}

/// Dispatch a single `ChatMessage` to the appropriate role-specific converter.
fn convert_message(
    msg: &ChatMessage,
    client_tools_enabled: bool,
    skill_call_ids: &HashSet<String>,
) -> Option<aura::Message> {
    match msg.role {
        Role::System => {
            tracing::warn!(
                "Dropping system role message from chat history — Aura's preamble is authoritative"
            );
            None
        }
        Role::User => convert_user_message(msg),
        Role::Assistant => convert_assistant_message(msg, client_tools_enabled, skill_call_ids),
        Role::Tool => convert_tool_message(msg, client_tools_enabled, skill_call_ids),
        Role::Unknown => {
            tracing::warn!(role = %msg.role, "Skipping message with unknown role");
            None
        }
    }
}

/// Convert a `Role::User` message, dropping it if the content is empty/whitespace.
fn convert_user_message(msg: &ChatMessage) -> Option<aura::Message> {
    let content = msg.content.as_deref().unwrap_or("");
    if content.trim().is_empty() {
        tracing::warn!(role = %msg.role, "Dropping empty message from chat history");
        return None;
    }
    Some(aura::Message::user(content))
}

/// Convert a `Role::Assistant` message.
///
/// When `client_tools_enabled` and the message carries `tool_calls`, builds a
/// rig assistant message that combines optional text content with the tool
/// calls so the LLM sees its own prior call when handling the follow-up tool
/// result. Otherwise treats the message as plain text.
fn convert_assistant_message(
    msg: &ChatMessage,
    client_tools_enabled: bool,
    skill_call_ids: &HashSet<String>,
) -> Option<aura::Message> {
    if client_tools_enabled && let Some(tool_calls) = &msg.tool_calls {
        return convert_assistant_with_tool_calls(msg, tool_calls, skill_call_ids);
    }

    let content = msg.content.as_deref().unwrap_or("");
    if content.trim().is_empty() {
        tracing::warn!(role = %msg.role, "Dropping empty message from chat history");
        return None;
    }
    Some(aura::Message::assistant(content))
}

/// Build an assistant message containing optional text plus one or more tool
/// calls, skipping echoed skill calls (see [`echoed_skill_call_ids`]). Returns
/// `None` when nothing survives.
fn convert_assistant_with_tool_calls(
    msg: &ChatMessage,
    tool_calls: &[ChatMessageToolCall],
    skill_call_ids: &HashSet<String>,
) -> Option<aura::Message> {
    use aura::{AssistantContent, OneOrMany};

    let mut contents: Vec<AssistantContent> = Vec::new();

    if let Some(text) = &msg.content
        && !text.is_empty()
    {
        contents.push(AssistantContent::text(text));
    }

    for tc in tool_calls {
        if skill_call_ids.contains(&tc.id) {
            tracing::debug!(
                tool_call_id = %tc.id,
                tool = %tc.function.name,
                "Dropping echoed skill tool call from chat history; rehydration restores it"
            );
            continue;
        }
        // `arguments` is a JSON-encoded string per OpenAI spec; if it's not
        // valid JSON we pass it through as a string value rather than failing.
        let args_value: serde_json::Value = serde_json::from_str(&tc.function.arguments)
            .unwrap_or(serde_json::Value::String(tc.function.arguments.clone()));
        contents.push(AssistantContent::tool_call(
            tc.id.clone(),
            tc.function.name.clone(),
            args_value,
        ));
    }

    if contents.is_empty() {
        return None;
    }
    Some(aura::Message::Assistant {
        id: None,
        content: OneOrMany::many(contents).expect("non-empty assistant content"),
    })
}

/// Convert a `Role::Tool` message into a rig user-content tool result.
///
/// Skips (with a warning) when client tools are disabled or the required
/// `tool_call_id`/`content` fields are missing, and silently when the message
/// answers an echoed skill call (see [`echoed_skill_call_ids`]).
fn convert_tool_message(
    msg: &ChatMessage,
    client_tools_enabled: bool,
    skill_call_ids: &HashSet<String>,
) -> Option<aura::Message> {
    use aura::{OneOrMany, UserContent};

    if client_tools_enabled
        && let (Some(tool_call_id), Some(content)) = (&msg.tool_call_id, &msg.content)
    {
        if skill_call_ids.contains(tool_call_id) {
            tracing::debug!(
                tool_call_id = %tool_call_id,
                "Dropping tool message addressed to an echoed skill tool call"
            );
            return None;
        }
        let tool_result = UserContent::tool_result(
            tool_call_id.clone(),
            OneOrMany::one(aura::ToolResultContent::text(content)),
        );
        return Some(aura::Message::User {
            content: OneOrMany::one(tool_result),
        });
    }
    tracing::warn!(
        role = %msg.role,
        "Skipping tool message (client tools disabled or missing tool_call_id/content)"
    );
    None
}

/// Health check endpoint. Reports overall status plus a `session_store`
/// block (backend name, ping result, ping latency); a failing backend ping
/// degrades the status but keeps the endpoint at 200, since the in-flight
/// HTTP surface still works.
pub async fn health(State(state): State<Arc<AppState>>) -> Response {
    let ping_started = std::time::Instant::now();
    let ping = state.session_store.ping().await;
    let ping_ms = u64::try_from(ping_started.elapsed().as_millis()).unwrap_or(u64::MAX);

    Json(serde_json::json!({
        "status": if ping.is_ok() { "healthy" } else { "degraded" },
        "timestamp": Utc::now().to_rfc3339(),
        "aura_version": env!("CARGO_PKG_VERSION"),
        "a2a_server": {
            "version": VERSION,
        },
        "session_store": {
            "backend": state.session_store.backend().to_string(),
            "ping": match &ping {
                Ok(()) => serde_json::json!({ "ok": true, "latency_ms": ping_ms }),
                Err(e) => serde_json::json!({ "ok": false, "error": e.to_string() }),
            },
        },
    }))
    .into_response()
}

/// Ceiling on a single agent's MCP tool discovery, so one hung server can't
/// hold an `/aura/info` request open indefinitely.
const INFO_TOOL_DISCOVERY_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(30);

/// Query string for [`info`].
#[derive(Debug, Default, serde::Deserialize)]
pub struct InfoQuery {
    /// Comma-separated detail tokens; see [`ToolDetail::parse`].
    #[serde(default)]
    detail: Option<String>,
}

/// How much MCP tool information `GET /aura/info` should gather.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ToolDetail {
    /// Config view only — no MCP server is contacted.
    None,
    /// Every field of the MCP `Tool` object, schemas included.
    Full,
    /// Tool names and descriptions.
    Summary,
}

impl ToolDetail {
    /// Read the `detail` query parameter.
    ///
    /// Tokens are comma-separated and trimmed; empty ones are ignored, so an
    /// absent parameter and `detail=` both mean [`ToolDetail::None`].
    /// `tools` outranks `tools:summary` when both appear, being a superset.
    /// An unrecognized token is an error rather than a silent no-op — a
    /// misspelled parameter should not look like a server with no tools.
    fn parse(raw: Option<&str>) -> Result<Self, String> {
        let mut detail = Self::None;
        for token in raw.unwrap_or_default().split(',') {
            match token.trim() {
                "" => continue,
                "tools" => detail = Self::Full,
                "tools:summary" if detail != Self::Full => detail = Self::Summary,
                "tools:summary" => {}
                other => {
                    return Err(format!(
                        "unknown detail '{other}'; expected 'tools' or 'tools:summary'"
                    ));
                }
            }
        }
        Ok(detail)
    }
}

/// Name and description of each tool `factory` builds, for `/aura/info`.
async fn native_tool_overviews(factory: aura::RunToolFactory) -> Vec<NativeToolOverview> {
    let mut tools = Vec::new();
    for tool in factory() {
        let definition = tool.definition(String::new()).await;
        tools.push(NativeToolOverview {
            name: definition.name,
            description: Some(definition.description),
        });
    }
    tools
}

/// `GET /aura/info`: aura-native introspection. Off `/v1/` to keep the OpenAI surface clean.
///
/// `?detail=tools` (or `tools:summary`) additionally connects to every visible
/// agent's MCP servers to list their tools, forwarding the caller's headers so
/// the result reflects that caller's authorization. Agents are swept
/// concurrently, but the response still costs a full round of MCP connections —
/// callers that only need the config view should omit the parameter.
pub async fn info(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Query(query): Query<InfoQuery>,
) -> Response {
    let detail = match ToolDetail::parse(query.detail.as_deref()) {
        Ok(detail) => detail,
        Err(message) => {
            return error_response(StatusCode::BAD_REQUEST, &message, "invalid_request_error");
        }
    };

    let visible = state.configs.iter().filter(|config| !config.agent.hidden);

    let agents: Vec<AgentInfo> = if detail == ToolDetail::None {
        visible.map(aura::agent_info).collect()
    } else {
        let req_headers = aura::headers_an_agent_may_see(&headers);

        let req_headers = &req_headers;
        let state = &state;
        let mut agents: Vec<AgentInfo> =
            futures_util::future::join_all(visible.map(|config| async move {
                let mut info = aura::agent_info_with_tools(
                    config,
                    Some(req_headers),
                    INFO_TOOL_DISCOVERY_TIMEOUT,
                )
                .await;
                info.tools = native_tool_overviews(state.run_tools(config)).await;
                info
            }))
            .await;

        if detail == ToolDetail::Summary {
            agents.iter_mut().for_each(aura::summarize_tools);
        }
        agents
    };

    Json(ServerInfo {
        default_agent: state.default_agent.clone(),
        agents,
    })
    .into_response()
}

/// OpenAI-compatible model listing endpoint.
/// Each model `id` maps to an agent's `alias` (if set) or `name` from the TOML config.
/// Filters out `hidden` agents. `description` is an additive extension of
/// the OpenAI model object, absent unless `[agent].description` is set, so
/// strict OpenAI clients can ignore it.
pub async fn list_models(State(state): State<Arc<AppState>>) -> Response {
    let models: Vec<serde_json::Value> = state
        .configs
        .iter()
        .filter(|config| !config.agent.hidden)
        .map(|config| {
            let id = config.agent.alias.as_deref().unwrap_or(&config.agent.name);
            let created = config.agent.created_at / 1000;
            let owned_by = config.agent.model_owner.clone().unwrap_or_else(|| {
                let (provider, _) = config.agent.llm.model_info();
                provider.to_string()
            });
            let mut model = serde_json::json!({
                "id": id,
                "object": "model",
                "created": created,
                "owned_by": owned_by
            });
            if let Some(description) = &config.agent.description {
                model["description"] = serde_json::Value::String(description.clone());
            }
            model
        })
        .collect();

    Json(serde_json::json!({
        "object": "list",
        "data": models
    }))
    .into_response()
}

/// HMAC verification state for `POST /v1/approvals/{decision_id}`.
#[derive(Clone)]
pub struct IngressHmac(pub Option<aura::hitl::WebhookHmac>);

/// Resolve a parked conversational approval by decision id.
///
/// `POST /v1/approvals/{decision_id}` — the ingress endpoint for attended
/// approval decisions. Accepts the same JSON body as the webhook response:
/// `{ "approved": bool, "reason": "..." }`.
///
/// With an HMAC secret configured, the raw request body must verify against
/// `X-Aura-Signature-256` / `X-Aura-Timestamp` (context
/// `approval-decision:{decision_id}`) before anything is parsed or the
/// approval registry is touched; failures get a uniform 401.
pub async fn resolve_approval(
    State(state): State<Arc<AppState>>,
    axum::extract::Extension(IngressHmac(hmac)): axum::extract::Extension<IngressHmac>,
    axum::extract::Path(decision_id_str): axum::extract::Path<String>,
    request: axum::extract::Request,
) -> Response {
    use axum::extract::FromRequest;

    // Branch on the HMAC configuration BEFORE deciding how to consume the
    // body, so the off state keeps the stock extractor chain (no
    // pre-buffering).
    let body = match &hmac {
        // Feature off: the stock `Json` extractor runs with its standard
        // behavior — same content-type check, same body limit, same
        // rejection statuses and bodies.
        None => match Json::<aura::hitl::ApprovalDecisionWire>::from_request(request, &()).await {
            Ok(Json(body)) => body,
            Err(rejection) => return rejection.into_response(),
        },
        Some(hmac) => match verify_approval_ingress(hmac, &decision_id_str, request).await {
            Ok(body) => body,
            Err(response) => return response,
        },
    };

    let decision_id = match aura::hitl::DecisionId::parse(&decision_id_str) {
        Ok(id) => id,
        Err(_) => {
            return error_response(
                StatusCode::BAD_REQUEST,
                format!("invalid decision id: {decision_id_str}"),
                "invalid_request_error",
            );
        }
    };
    let decision = aura::hitl::ApprovalDecision::from(body);
    match state
        .pending_approvals
        .resolve(&decision_id, decision)
        .await
    {
        Ok(()) => StatusCode::NO_CONTENT.into_response(),
        Err(aura::hitl::ResolveError::NotFound) => error_response(
            StatusCode::NOT_FOUND,
            format!("no pending approval for decision id {decision_id}"),
            "not_found",
        ),
        Err(_) => error_response(
            StatusCode::INTERNAL_SERVER_ERROR,
            "unexpected resolve error",
            "internal_error",
        ),
    }
}

/// The chat session a request belongs to. Uses the first non-blank value of
/// the `chat_session_id` metadata field, the `X-Chat-Session-Id` header, or
/// the `x-openwebui-chat-id` header, and generates a new id if none is set.
///
/// The value's ASCII letters are read in lower case, so `CHat-1` and
/// `chat-1` are one chat, and the response names it `chat-1`.
fn chat_session_id(
    metadata: Option<&HashMap<String, String>>,
    headers: &HeaderMap,
) -> Result<aura::SessionId, aura_events::InvalidSessionId> {
    let header = |name: &str| {
        headers
            .get(name)
            .and_then(|value| value.to_str().ok())
            .filter(|value| !value.trim().is_empty())
    };
    metadata
        .and_then(|m| m.get("chat_session_id"))
        .map(String::as_str)
        .filter(|value| !value.trim().is_empty())
        .or_else(|| header("X-Chat-Session-Id"))
        .or_else(|| header("x-openwebui-chat-id"))
        .map(|value| aura::SessionId::new(value.to_ascii_lowercase()))
        .unwrap_or_else(|| Ok(aura::SessionId::mint()))
}

/// The HMAC-ON ingress path for `resolve_approval`: buffer the raw bytes
/// (under the default body limit), authorize them, then feed the verified
/// bytes through the stock `Json` extractor.
///
/// EVERY pre-verification failure — missing/malformed headers, skew,
/// signature mismatch, an unbuildable context, and body-limit exhaustion
/// while buffering — maps to the same uniform 401; the real cause is logged
/// server-side only. Post-verification JSON rejections (415/400/422) surface
/// as-is: the request is already authenticated at that point.
async fn verify_approval_ingress(
    hmac: &aura::hitl::WebhookHmac,
    decision_id_str: &str,
    request: axum::extract::Request,
) -> Result<aura::hitl::ApprovalDecisionWire, Response> {
    use axum::extract::FromRequest;

    // Raw bytes first: the signature covers the body exactly as received, so
    // verification must run before any JSON parse. The `Bytes` extractor
    // keeps the default body limit, so the HMAC never runs over an unbounded
    // body.
    let (parts, body) = request.into_parts();
    let raw_request = axum::extract::Request::from_parts(parts.clone(), body);
    let body = match Bytes::from_request(raw_request, &()).await {
        Ok(bytes) => bytes,
        Err(rejection) => {
            tracing::warn!(
                status = %rejection.status(),
                "rejecting approval decision: could not buffer request body for verification"
            );
            return Err(unauthorized_response());
        }
    };

    // Authorization runs before the path uuid is parsed; the signed context
    // binds the raw path segment, so a captured signature cannot be re-aimed
    // at another decision (A1 context binding). An id the context rejects
    // cannot have been signed, so it is a verification failure like any other.
    let context =
        match aura::hitl::SigningContext::new(&format!("approval-decision:{decision_id_str}")) {
            Ok(context) => context,
            Err(err) => {
                tracing::warn!(
                    error = %err,
                    "rejecting approval decision: decision id is not a valid signing context"
                );
                return Err(unauthorized_response());
            }
        };
    // First header value; a non-UTF-8 value counts as missing. Names are
    // matched case-insensitively by HeaderMap.
    let signature = parts
        .headers
        .get(aura::hitl::SIGNATURE_HEADER)
        .and_then(|value| value.to_str().ok());
    let timestamp = parts
        .headers
        .get(aura::hitl::TIMESTAMP_HEADER)
        .and_then(|value| value.to_str().ok());
    let verified =
        match aura::hitl::authorize_ingress(Some(hmac), &context, signature, timestamp, body) {
            Ok(verified) => verified,
            Err(err) => {
                // Uniform 401 on the wire; the variant detail is log-only.
                tracing::warn!(
                    error = %err,
                    "rejecting approval decision: webhook signature verification failed"
                );
                return Err(unauthorized_response());
            }
        };

    // Feed the verified bytes back through the stock `Json` extractor so the
    // 415/400/422 rejection behavior matches the off-state chain.
    let request = axum::extract::Request::from_parts(parts, Body::from(verified.into_inner()));
    match Json::<aura::hitl::ApprovalDecisionWire>::from_request(request, &()).await {
        Ok(Json(body)) => Ok(body),
        Err(rejection) => Err(rejection.into_response()),
    }
}

/// The response to a request the server refuses because it is shutting
/// down.
pub(crate) fn shutting_down_response() -> Response {
    error_response(
        StatusCode::SERVICE_UNAVAILABLE,
        "Server is shutting down",
        "service_unavailable",
    )
}

/// The uniform 401 for every ingress verification failure: one wire shape
/// regardless of which check failed (missing header, skew, mismatch, ...), so
/// the response leaks nothing about the verification internals.
fn unauthorized_response() -> Response {
    error_response(
        StatusCode::UNAUTHORIZED,
        "invalid or missing webhook signature",
        "unauthorized",
    )
}

pub(crate) fn error_response(
    status: StatusCode,
    message: impl Into<String>,
    error_type: impl Into<String>,
) -> Response {
    (
        status,
        Json(ErrorResponse {
            error: ErrorDetail {
                message: message.into(),
                error_type: error_type.into(),
            },
        }),
    )
        .into_response()
}

#[cfg(test)]
mod tests {
    /// A run's duration stops as its stream ends, whatever the wait for its
    /// work adds, and the server's drain cuts that wait short so the run is
    /// recorded before the drain aborts its reader.
    #[tokio::test(start_paused = true)]
    async fn a_run_s_duration_leaves_out_the_wait_for_its_work() {
        use std::time::Duration;
        use tokio_util::sync::CancellationToken;

        let stuck = aura::streaming::AgentRun::new(
            Box::pin(futures_util::stream::empty()),
            CancellationToken::new(),
            aura::UsageState::new(),
        )
        .ending_with(CancellationToken::new());
        let work_end = stuck.work_end();
        let drain = CancellationToken::new();

        let started = tokio::time::Instant::now();
        tokio::time::sleep(Duration::from_secs(2)).await;
        let duration = super::run_duration(started, work_end.as_ref(), &drain).await;
        assert_eq!(duration, Duration::from_secs(2));
        assert_eq!(
            started.elapsed(),
            Duration::from_secs(2) + super::WORK_END_GRACE
        );

        drain.cancel();
        let started = tokio::time::Instant::now();
        tokio::time::sleep(Duration::from_secs(2)).await;
        let duration = super::run_duration(started, work_end.as_ref(), &drain).await;
        assert_eq!(duration, Duration::from_secs(2));
        assert_eq!(
            started.elapsed(),
            Duration::from_secs(2),
            "the drain waits for nothing"
        );
    }

    /// The collecting path reads a stopped run off its stream as a failure
    /// or a normal end; the drain and the deadline name it instead.
    #[test]
    fn a_collected_run_s_ending_names_the_drain_or_the_deadline() {
        use super::StreamTermination as T;
        use super::collected_termination as ending;
        use std::time::Duration;

        let shutdown = tokio_util::sync::CancellationToken::new();
        let limit = Some(Duration::from_secs(30));
        let early = Duration::from_secs(1);
        let late = Duration::from_secs(30);
        let error = || T::StreamError("x".into());
        assert!(matches!(
            ending(T::Complete, &shutdown, early, limit),
            T::Complete
        ));
        assert!(matches!(
            ending(error(), &shutdown, early, limit),
            T::StreamError(_)
        ));
        assert!(matches!(
            ending(T::Complete, &shutdown, late, limit),
            T::Timeout
        ));
        assert!(matches!(
            ending(error(), &shutdown, late, limit),
            T::Timeout
        ));
        assert!(matches!(
            ending(T::Complete, &shutdown, late, None),
            T::Complete
        ));
        shutdown.cancel();
        assert!(matches!(
            ending(T::Complete, &shutdown, early, None),
            T::Shutdown
        ));
    }

    use super::*;
    use crate::types::{ChatMessage, ChatMessageFunctionCall, ChatMessageToolCall, Role};
    use aura::skill_tool::{LOAD_SKILL_TOOL_NAME, READ_SKILL_FILE_TOOL_NAME};
    use std::sync::Arc;
    use std::time::Duration;
    use tokio_util::sync::CancellationToken;

    mod chat_session_id {
        use super::super::chat_session_id;
        use axum::http::{HeaderMap, HeaderValue};
        use std::collections::HashMap;

        fn headers(pairs: &[(&'static str, &'static str)]) -> HeaderMap {
            let mut map = HeaderMap::new();
            for (name, value) in pairs {
                map.insert(*name, HeaderValue::from_static(value));
            }
            map
        }

        fn metadata(value: &str) -> HashMap<String, String> {
            HashMap::from([("chat_session_id".to_owned(), value.to_owned())])
        }

        #[test]
        fn metadata_wins_over_the_headers() {
            let id = chat_session_id(
                Some(&metadata("from-metadata")),
                &headers(&[("X-Chat-Session-Id", "from-header")]),
            )
            .unwrap();
            assert_eq!(id, "from-metadata");
        }

        #[test]
        fn the_openwebui_header_is_the_last_given_source() {
            let id = chat_session_id(None, &headers(&[("x-openwebui-chat-id", "owui-1")])).unwrap();
            assert_eq!(id, "owui-1");
        }

        #[test]
        fn a_blank_value_falls_through_to_the_next_source() {
            let id = chat_session_id(
                Some(&metadata("  ")),
                &headers(&[("X-Chat-Session-Id", ""), ("x-openwebui-chat-id", "owui-1")]),
            )
            .unwrap();
            assert_eq!(id, "owui-1");
        }

        #[test]
        fn a_chat_id_is_read_in_lower_case() {
            let id = chat_session_id(Some(&metadata("CHat-1")), &HeaderMap::new()).unwrap();
            assert_eq!(id, "chat-1");
            let id = chat_session_id(None, &headers(&[("X-Chat-Session-Id", "chAT-1")])).unwrap();
            assert_eq!(id, "chat-1");
            let id = chat_session_id(None, &headers(&[("x-openwebui-chat-id", "OWUI-1")])).unwrap();
            assert_eq!(id, "owui-1");
        }

        #[test]
        fn only_blank_values_get_a_fresh_id_each_time() {
            let blank = headers(&[("X-Chat-Session-Id", "")]);
            let first = chat_session_id(Some(&metadata("")), &blank).unwrap();
            let second = chat_session_id(Some(&metadata("")), &blank).unwrap();

            assert!(first.as_str().starts_with("cs_"), "got: {first}");
            assert_ne!(first, second);
        }

        #[test]
        fn overlong_values_are_rejected_instead_of_replaced() {
            let overlong = "a".repeat(aura::SessionId::MAX_CHARS + 1);
            assert_eq!(
                chat_session_id(Some(&metadata(&overlong)), &HeaderMap::new()),
                Err(aura_events::InvalidSessionId::TooLong)
            );
            let mut headers = HeaderMap::new();
            for name in ["x-chat-session-id", "x-openwebui-chat-id"] {
                headers.clear();
                headers.insert(name, HeaderValue::from_str(&overlong).unwrap());
                assert_eq!(
                    chat_session_id(None, &headers),
                    Err(aura_events::InvalidSessionId::TooLong)
                );
            }
        }
    }

    /// `--streaming-timeout-secs 0` is documented as disabling the bound, so a
    /// run configured that way has to outlive the first deadline check rather
    /// than die on it.
    #[test]
    fn a_zero_configured_timeout_leaves_a_run_unbounded() {
        let bound = optional_secs(0);
        assert_eq!(bound, None, "zero disables the bound");

        // What the run does with it: a deadline that never passes.
        let deadline = aura::hooks::Deadline::new(bound, CancellationToken::new());
        std::thread::sleep(Duration::from_millis(5));
        assert!(
            aura::hooks::AgentHook::should_cancel(&deadline).is_none(),
            "an unbounded run is not cancelled by its own deadline"
        );
    }

    /// A configured bound still bounds the run, so the test above is not passing
    /// for want of any window ever reaching the deadline.
    #[test]
    fn a_configured_timeout_still_expires() {
        assert_eq!(optional_secs(1), Some(Duration::from_secs(1)));

        // Sub-second, since the flag is in seconds and waiting one is not worth
        // a unit test.
        let deadline =
            aura::hooks::Deadline::new(Some(Duration::from_millis(1)), CancellationToken::new());
        std::thread::sleep(Duration::from_millis(5));
        assert!(
            aura::hooks::AgentHook::should_cancel(&deadline).is_some(),
            "a bound that has passed cancels the run"
        );
    }

    fn msg(role: Role, content: &str) -> ChatMessage {
        ChatMessage {
            role,
            content: Some(content.to_string()),
            tool_calls: None,
            tool_call_id: None,
            name: None,
        }
    }

    fn make_test_config() -> aura_config::Config {
        aura_config::Config {
            memory_dir: None,
            mcp: None,
            vector_stores: vec![],
            tools: None,
            orchestration: None,
            hitl: None,
            governance: None,
            agent: aura_config::AgentConfig {
                name: "test-agent".to_string(),
                ..aura_config::AgentConfig::default()
            },
        }
    }

    fn make_hitl_config(route: aura_config::DecisionRouteConfig) -> aura_config::Config {
        aura_config::Config {
            hitl: Some(aura_config::HitlConfig {
                require_approval: vec![],
                park: aura_config::ParkConfig::default(),
                route,
            }),
            ..make_test_config()
        }
    }

    fn chat_request_with_stream(stream: Option<bool>) -> ChatCompletionRequest {
        ChatCompletionRequest {
            model: Some("test-agent".to_string()),
            messages: vec![msg(Role::User, "hello")],
            max_tokens: None,
            stream,
            metadata: None,
            user: None,
            tools: None,
        }
    }

    #[test]
    fn non_streaming_conversational_hitl_is_rejected() {
        let config =
            make_hitl_config(aura_config::DecisionRouteConfig::Conversational { timeout_secs: 60 });
        let req = chat_request_with_stream(None);

        let err = validate_hitl_delivery_mode(&config, &req).unwrap_err();

        match err {
            PrepareError::BadRequest(message) => {
                assert!(message.contains("conversational HITL requires streaming responses"));
                assert!(message.contains("stream: true"));
            }
            other => panic!("expected BadRequest, got {other:?}"),
        }
    }

    #[test]
    fn streaming_conversational_hitl_is_allowed() {
        let config =
            make_hitl_config(aura_config::DecisionRouteConfig::Conversational { timeout_secs: 60 });
        let req = chat_request_with_stream(Some(true));

        validate_hitl_delivery_mode(&config, &req).unwrap();
    }

    #[test]
    fn non_streaming_webhook_hitl_is_allowed() {
        let config = make_hitl_config(aura_config::DecisionRouteConfig::Webhook {
            url: aura_config::WebhookUrl::new("http://127.0.0.1:8080/approve").unwrap(),
            timeout_secs: 300,
            headers: std::collections::HashMap::new(),
            headers_from_request: std::collections::HashMap::new(),
            tool_headers_from_response: aura_config::ToolHeaderMappings::default(),
        });
        let req = chat_request_with_stream(None);

        validate_hitl_delivery_mode(&config, &req).unwrap();
    }

    #[test]
    fn test_system_messages_dropped() {
        let messages = vec![
            msg(Role::System, "You are a helpful assistant"),
            msg(Role::User, "Hello"),
        ];
        let (_query, history) = convert_chat_messages(&messages, false, false).unwrap();
        // System dropped; last User extracted as query → 0 history messages
        assert_eq!(history.len(), 0);
    }

    #[test]
    fn test_empty_messages_filtered() {
        let messages = vec![
            msg(Role::User, "Hello"),
            msg(Role::Assistant, ""),
            msg(Role::Assistant, "   "),
            msg(Role::User, "How are you?"),
        ];
        let (_query, history) = convert_chat_messages(&messages, false, false).unwrap();
        // "Hello" in history, two empty assistants filtered, last User is query
        assert_eq!(history.len(), 1);
    }

    #[test]
    fn test_no_system_passthrough() {
        let messages = vec![
            msg(Role::User, "Hello"),
            msg(Role::Assistant, "Hi there"),
            msg(Role::User, "How are you?"),
        ];
        let (query, history) = convert_chat_messages(&messages, false, false).unwrap();
        assert_eq!(query, "How are you?");
        assert_eq!(history.len(), 2); // "Hello" + "Hi there"
    }

    #[test]
    fn test_mixed_conversation() {
        // Simulates LibreChat-style: system + prior messages + empty assistant
        let messages = vec![
            msg(Role::System, "You are a helpful assistant"),
            msg(Role::User, "What is Rust?"),
            msg(Role::Assistant, ""),
            msg(Role::Assistant, "Rust is a systems programming language."),
            msg(Role::User, "Tell me more"),
        ];
        let (query, history) = convert_chat_messages(&messages, false, false).unwrap();
        assert_eq!(query, "Tell me more");
        // system dropped, empty assistant filtered → user + assistant(non-empty)
        assert_eq!(history.len(), 2);
    }

    #[test]
    fn test_unknown_roles_skipped() {
        let messages = vec![
            msg(Role::Unknown, "some tool output"),
            msg(Role::User, "Hello"),
        ];
        let (_query, history) = convert_chat_messages(&messages, false, false).unwrap();
        // Unknown filtered, last User is query → 0 history
        assert_eq!(history.len(), 0);
    }

    #[test]
    fn test_empty_input() {
        let result = convert_chat_messages(&[], false, false);
        assert!(result.is_err());
    }

    #[test]
    fn test_invalid_last_role_returns_error() {
        let messages = vec![msg(Role::Assistant, "unexpected")];
        let result = convert_chat_messages(&messages, false, false);
        assert!(result.is_err());
    }

    // --- client tools enabled tests ---

    fn tool_msg(tool_call_id: &str, content: &str) -> ChatMessage {
        ChatMessage {
            role: Role::Tool,
            content: Some(content.to_string()),
            tool_calls: None,
            tool_call_id: Some(tool_call_id.to_string()),
            name: None,
        }
    }

    fn assistant_with_tool_calls(
        content: Option<&str>,
        tool_calls: Vec<(&str, &str, &str)>,
    ) -> ChatMessage {
        ChatMessage {
            role: Role::Assistant,
            content: content.map(|s| s.to_string()),
            tool_calls: Some(
                tool_calls
                    .into_iter()
                    .map(|(id, name, args)| ChatMessageToolCall {
                        id: id.to_string(),
                        call_type: "function".to_string(),
                        function: ChatMessageFunctionCall {
                            name: name.to_string(),
                            arguments: args.to_string(),
                        },
                    })
                    .collect(),
            ),
            tool_call_id: None,
            name: None,
        }
    }

    #[test]
    fn test_tool_followup_happy_path() {
        let messages = vec![
            msg(Role::User, "What is the weather?"),
            assistant_with_tool_calls(None, vec![("tc_1", "get_weather", r#"{"city":"NYC"}"#)]),
            tool_msg("tc_1", r#"{"temp": 72}"#),
        ];
        let (query, history) = convert_chat_messages(&messages, true, false).unwrap();
        assert_eq!(query, "What is the weather?");
        // History: assistant with tool_calls + tool result; user message extracted as query
        assert_eq!(history.len(), 2);
    }

    #[test]
    fn test_tool_followup_no_preceding_user_returns_error() {
        let messages = vec![
            assistant_with_tool_calls(None, vec![("tc_1", "get_weather", r#"{}"#)]),
            tool_msg("tc_1", "result"),
        ];
        let result = convert_chat_messages(&messages, true, false);
        assert!(result.is_err());
    }

    #[test]
    fn test_assistant_tool_calls_enabled_preserves_calls() {
        let messages = vec![
            assistant_with_tool_calls(
                Some("Let me check"),
                vec![("tc_1", "search", r#"{"q":"rust"}"#)],
            ),
            msg(Role::User, "Thanks"),
        ];
        let (query, history) = convert_chat_messages(&messages, true, false).unwrap();
        assert_eq!(query, "Thanks");
        assert_eq!(history.len(), 1);
        // The assistant message should be the multi-content variant
        match &history[0] {
            aura::Message::Assistant { content, .. } => {
                // text + tool_call = 2 content items
                assert_eq!(content.len(), 2);
            }
            other => panic!("Expected Assistant message, got: {:?}", other),
        }
    }

    #[test]
    fn test_assistant_tool_calls_disabled_falls_back_to_text() {
        // With client_tools_enabled=false, tool_calls are ignored and the
        // message is treated as plain text.
        let messages = vec![
            assistant_with_tool_calls(
                Some("Let me check"),
                vec![("tc_1", "search", r#"{"q":"rust"}"#)],
            ),
            msg(Role::User, "Thanks"),
        ];
        let (_, history) = convert_chat_messages(&messages, false, false).unwrap();
        assert_eq!(history.len(), 1);
        match &history[0] {
            aura::Message::Assistant { content, .. } => {
                assert_eq!(content.len(), 1);
            }
            other => panic!("Expected Assistant message, got: {:?}", other),
        }
    }

    // --- echoed skill tool calls (GH-396) ---

    fn tool_call_names(msg: &aura::Message) -> Vec<String> {
        let aura::Message::Assistant { content, .. } = msg else {
            panic!("expected assistant message, got: {msg:?}");
        };
        content
            .iter()
            .filter_map(|c| match c {
                aura::AssistantContent::ToolCall(tc) => Some(tc.function.name.clone()),
                _ => None,
            })
            .collect()
    }

    /// A client that advertises tools and replays the stream verbatim sends
    /// back the server-side `load_skill` call alongside its own tool call.
    /// Only the client's call survives; the text is kept.
    #[test]
    fn test_echoed_skill_call_dropped_client_call_kept() {
        let messages = vec![
            msg(Role::User, "Use the skill"),
            assistant_with_tool_calls(
                Some("Loading"),
                vec![
                    ("tc_skill", LOAD_SKILL_TOOL_NAME, r#"{"name":"alpha"}"#),
                    ("tc_client", "search", r#"{"q":"rust"}"#),
                ],
            ),
            msg(Role::User, "Thanks"),
        ];
        let (_, history) = convert_chat_messages(&messages, true, true).unwrap();
        assert_eq!(history.len(), 2);
        assert_eq!(tool_call_names(&history[1]), vec!["search"]);
        let aura::Message::Assistant { content, .. } = &history[1] else {
            unreachable!();
        };
        // text + the client tool call
        assert_eq!(content.len(), 2);
    }

    /// An assistant message carrying nothing but an echoed skill call is
    /// dropped whole, along with a tool message a client might synthesize
    /// for it, so the converted history matches a client that never echoed.
    #[test]
    fn test_echoed_skill_call_only_message_and_its_result_dropped() {
        let messages = vec![
            msg(Role::User, "Use the skill"),
            assistant_with_tool_calls(
                None,
                vec![(
                    "tc_skill",
                    READ_SKILL_FILE_TOOL_NAME,
                    r#"{"skill":"alpha","path":"references/R.md"}"#,
                )],
            ),
            tool_msg("tc_skill", "stale body the client never received"),
            msg(Role::Assistant, "Done"),
            msg(Role::User, "Thanks"),
        ];
        let (query, history) = convert_chat_messages(&messages, true, true).unwrap();
        assert_eq!(query, "Thanks");
        assert_eq!(history.len(), 2);
        assert!(matches!(&history[0], aura::Message::User { .. }));
        assert_eq!(tool_call_names(&history[1]), Vec::<String>::new());
    }

    /// A genuine client-tool follow-up is untouched by the skill filter even
    /// when the same assistant message also echoed a skill call.
    #[test]
    fn test_client_tool_followup_survives_skill_echo_filter() {
        let messages = vec![
            msg(Role::User, "What is the weather?"),
            assistant_with_tool_calls(
                None,
                vec![
                    ("tc_skill", LOAD_SKILL_TOOL_NAME, r#"{"name":"alpha"}"#),
                    ("tc_1", "get_weather", r#"{"city":"NYC"}"#),
                ],
            ),
            tool_msg("tc_1", r#"{"temp": 72}"#),
        ];
        let (query, history) = convert_chat_messages(&messages, true, true).unwrap();
        assert_eq!(query, "What is the weather?");
        assert_eq!(history.len(), 2);
        assert_eq!(tool_call_names(&history[0]), vec!["get_weather"]);
        let aura::Message::User { content } = &history[1] else {
            panic!("expected tool result, got: {:?}", history[1]);
        };
        assert!(matches!(content.first(), aura::UserContent::ToolResult(tr) if tr.id == "tc_1"));
    }

    /// An agent with no skills does not own the two names, so a client tool
    /// that happens to use one keeps both its call and its result.
    #[test]
    fn test_client_tool_named_like_a_skill_survives_when_no_skills_configured() {
        let messages = vec![
            msg(Role::User, "What can you load?"),
            assistant_with_tool_calls(
                None,
                vec![("tc_1", LOAD_SKILL_TOOL_NAME, r#"{"name":"alpha"}"#)],
            ),
            tool_msg("tc_1", "client-side result"),
        ];
        let (query, history) = convert_chat_messages(&messages, true, false).unwrap();

        assert_eq!(query, "What can you load?");
        assert_eq!(
            history.len(),
            2,
            "the client's call and result both survive"
        );
        assert_eq!(tool_call_names(&history[0]), vec![LOAD_SKILL_TOOL_NAME]);
        let aura::Message::User { content } = &history[1] else {
            panic!("expected the tool result, got: {:?}", history[1]);
        };
        assert!(matches!(content.first(), aura::UserContent::ToolResult(tr) if tr.id == "tc_1"));
    }

    #[test]
    fn test_tool_message_missing_tool_call_id_skipped() {
        let bad_tool = ChatMessage {
            role: Role::Tool,
            content: Some("result".to_string()),
            tool_calls: None,
            tool_call_id: None,
            name: None,
        };
        let messages = vec![
            msg(Role::User, "First"),
            bad_tool,
            msg(Role::User, "Second"),
        ];
        let (query, history) = convert_chat_messages(&messages, true, true).unwrap();
        assert_eq!(query, "Second");
        // bad_tool skipped, "First" is the only history entry
        assert_eq!(history.len(), 1);
    }

    #[test]
    fn test_tool_message_missing_content_skipped() {
        let bad_tool = ChatMessage {
            role: Role::Tool,
            content: None,
            tool_calls: None,
            tool_call_id: Some("tc_1".to_string()),
            name: None,
        };
        let messages = vec![
            msg(Role::User, "First"),
            bad_tool,
            msg(Role::User, "Second"),
        ];
        let (_, history) = convert_chat_messages(&messages, true, true).unwrap();
        assert_eq!(history.len(), 1);
    }

    // --- list_models tests ---

    fn make_state(configs: Vec<aura_config::Config>) -> Arc<AppState> {
        Arc::new(AppState::for_tests(configs))
    }

    fn parse_config(toml: &str) -> aura_config::Config {
        aura_config::Config::parse_toml(toml).expect("invalid test config")
    }

    #[tokio::test]
    async fn test_list_models_returns_non_hidden_agents() {
        let hidden = parse_config(
            r#"
[agent]
name = "hidden-agent"
system_prompt = "You are hidden."
hidden = true

[agent.llm]
provider = "openai"
api_key = "test"
model = "gpt-4o"
"#,
        );

        let visible = parse_config(
            r#"
[agent]
name = "visible-agent"
system_prompt = "You are visible."

[agent.llm]
provider = "openai"
api_key = "test"
model = "gpt-4o"
"#,
        );

        let state = make_state(vec![hidden, visible]);
        let resp = list_models(State(state)).await;
        let body = axum::body::to_bytes(resp.into_body(), usize::MAX)
            .await
            .unwrap();
        let json: serde_json::Value = serde_json::from_slice(&body).unwrap();

        let data = json["data"].as_array().unwrap();
        assert_eq!(data.len(), 1);
        assert_eq!(data[0]["id"], "visible-agent");
        assert_eq!(data[0]["object"], "model");
        assert_eq!(data[0]["owned_by"], "openai");
        assert!(data[0].get("description").is_none());
    }

    #[tokio::test]
    async fn test_list_models_includes_configured_description() {
        let described = parse_config(
            r#"
[agent]
name = "sre-agent"
description = "Anthropic-backed SRE agent for production incidents"
system_prompt = "You triage incidents."

[agent.llm]
provider = "openai"
api_key = "test"
model = "gpt-4o"
"#,
        );

        let state = make_state(vec![described]);
        let resp = list_models(State(state)).await;
        let body = axum::body::to_bytes(resp.into_body(), usize::MAX)
            .await
            .unwrap();
        let json: serde_json::Value = serde_json::from_slice(&body).unwrap();

        let data = json["data"].as_array().unwrap();
        assert_eq!(data.len(), 1);
        assert_eq!(data[0]["id"], "sre-agent");
        assert_eq!(
            data[0]["description"],
            "Anthropic-backed SRE agent for production incidents"
        );
    }

    // --- info endpoint tests ---

    fn make_info_state(
        configs: Vec<aura_config::Config>,
        default_agent: Option<&str>,
    ) -> Arc<AppState> {
        info_state(configs, default_agent, None)
    }

    fn info_state(
        configs: Vec<aura_config::Config>,
        default_agent: Option<&str>,
        slack_api: Option<crate::slack::SlackApi>,
    ) -> Arc<AppState> {
        let mut state =
            AppState::for_tests(configs).with_default_agent(default_agent.map(str::to_owned));
        state.slack_api = slack_api;
        Arc::new(state)
    }

    async fn parse_info_response(resp: Response) -> ServerInfo {
        let body = axum::body::to_bytes(resp.into_body(), usize::MAX)
            .await
            .unwrap();
        serde_json::from_slice(&body).unwrap()
    }

    fn info_config(name: &str, agent_fields: &str, extra_tables: &str) -> aura_config::Config {
        parse_config(&format!(
            r#"
[agent]
name = "{name}"
system_prompt = "p"
{agent_fields}

[agent.llm]
provider = "openai"
api_key = "test"
model = "gpt-4o"

{extra_tables}
"#
        ))
    }

    fn solo_info_config(name: &str) -> aura_config::Config {
        info_config(name, "", "")
    }

    fn orch_info_config() -> aura_config::Config {
        info_config(
            "orch-agent",
            r#"alias = "orch""#,
            r#"
[orchestration]
enabled = true

[orchestration.worker.planner]
description = "Plans work"
preamble = "p"

[orchestration.worker.writer]
description = "Writes summaries"
preamble = "p"

[orchestration.worker.writer.llm]
provider = "openai"
api_key = "test"
model = "gpt-4o-mini"
"#,
        )
    }

    #[tokio::test]
    async fn test_info_returns_agents_with_workers() {
        let state = make_info_state(vec![orch_info_config()], None);
        let resp = info(State(state), HeaderMap::new(), Query(InfoQuery::default())).await;
        let info = parse_info_response(resp).await;

        assert_eq!(info.agents.len(), 1);
        let agent = &info.agents[0];
        assert_eq!(agent.id, "orch");
        assert_eq!(agent.description, None);
        assert_eq!(agent.model, "gpt-4o");
        assert_eq!(agent.workers.len(), 2);
        assert_eq!(agent.workers[0].name, "planner");
        assert_eq!(agent.workers[0].model, None);
        assert_eq!(agent.workers[1].name, "writer");
        assert_eq!(agent.workers[1].model.as_deref(), Some("gpt-4o-mini"));
        assert_eq!(agent.mcp_servers, Some(std::collections::BTreeMap::new()));
    }

    #[tokio::test]
    async fn test_info_carries_agent_description() {
        let state = make_info_state(
            vec![info_config(
                "sre",
                r#"description = "Triage production incidents""#,
                "",
            )],
            None,
        );
        let info = parse_info_response(
            info(State(state), HeaderMap::new(), Query(InfoQuery::default())).await,
        )
        .await;

        assert_eq!(
            info.agents[0].description.as_deref(),
            Some("Triage production incidents")
        );
    }

    #[tokio::test]
    async fn test_info_reports_configured_mcp_servers() {
        let state = make_info_state(
            vec![
                solo_info_config("no-mcp"),
                info_config(
                    "empty-mcp",
                    "",
                    r#"
[mcp]
servers = {}
"#,
                ),
                info_config(
                    "dead-mcp",
                    "",
                    r#"
[mcp.servers.dead]
transport = "http_streamable"
url = "http://127.0.0.1:9"
"#,
                ),
            ],
            None,
        );
        let info = parse_info_response(
            info(State(state), HeaderMap::new(), Query(InfoQuery::default())).await,
        )
        .await;
        let servers_of = |id: &str| {
            info.agents
                .iter()
                .find(|agent| agent.id == id)
                .unwrap_or_else(|| panic!("agent {id} present"))
                .mcp_servers
                .clone()
        };

        // Absent `[mcp]` and an empty server map both project to a known-empty
        // map (`Some`), never `None`.
        assert_eq!(
            servers_of("no-mcp"),
            Some(std::collections::BTreeMap::new())
        );
        assert_eq!(
            servers_of("empty-mcp"),
            Some(std::collections::BTreeMap::new())
        );

        // A configured server appears in the keyed config view, credential-free.
        let dead = servers_of("dead-mcp").expect("a current server projects Some");
        assert_eq!(
            dead["dead"],
            aura_events::McpServerOverview::HttpStreamable {
                url: "http://127.0.0.1:9".to_string(),
                description: None,
                tools: None,
            }
        );
    }

    #[tokio::test]
    async fn test_info_filters_hidden_agents_and_reports_default() {
        let state = make_info_state(
            vec![
                info_config("hidden-agent", "hidden = true", ""),
                solo_info_config("visible-agent"),
            ],
            Some("visible-agent"),
        );
        let resp = info(State(state), HeaderMap::new(), Query(InfoQuery::default())).await;
        let info = parse_info_response(resp).await;

        let ids: Vec<_> = info.agents.iter().map(|agent| agent.id.as_str()).collect();
        assert_eq!(ids, ["visible-agent"]);
        assert_eq!(info.default_agent.as_deref(), Some("visible-agent"));
    }

    #[test]
    fn tool_detail_parses_recognized_tokens() {
        let parse = |raw: Option<&str>| ToolDetail::parse(raw);

        // Absent and empty both mean "don't connect".
        assert_eq!(parse(None), Ok(ToolDetail::None));
        assert_eq!(parse(Some("")), Ok(ToolDetail::None));
        assert_eq!(parse(Some(" , ")), Ok(ToolDetail::None));

        assert_eq!(parse(Some("tools")), Ok(ToolDetail::Full));
        assert_eq!(parse(Some(" tools ")), Ok(ToolDetail::Full));
        assert_eq!(parse(Some("tools:summary")), Ok(ToolDetail::Summary));

        // `tools` is a superset, so it wins in either order.
        assert_eq!(parse(Some("tools,tools:summary")), Ok(ToolDetail::Full));
        assert_eq!(parse(Some("tools:summary,tools")), Ok(ToolDetail::Full));

        assert!(parse(Some("bogus")).is_err());
        assert!(parse(Some("tools,bogus")).is_err());
        // A near-miss is still rejected rather than silently ignored.
        assert!(parse(Some("schemas")).is_err());
    }

    #[tokio::test]
    async fn test_info_rejects_unknown_detail_token() {
        let state = make_info_state(vec![solo_info_config("solo")], None);
        let resp = info(
            State(state),
            HeaderMap::new(),
            Query(InfoQuery {
                detail: Some("bogus".to_string()),
            }),
        )
        .await;

        assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
        let body = axum::body::to_bytes(resp.into_body(), usize::MAX)
            .await
            .unwrap();
        let body: serde_json::Value = serde_json::from_slice(&body).unwrap();
        let message = body["error"]["message"].as_str().unwrap_or_default();
        assert!(message.contains("tools:summary"), "{body}");
    }

    /// Without `detail`, the response carries no `tools` key at all — the
    /// wire shape is exactly what it was before the parameter existed.
    #[tokio::test]
    async fn test_info_omits_tools_without_detail() {
        let state = make_info_state(
            vec![info_config(
                "dead-mcp",
                "",
                r#"
[mcp.servers.dead]
transport = "http_streamable"
url = "http://127.0.0.1:9"
"#,
            )],
            None,
        );
        let resp = info(State(state), HeaderMap::new(), Query(InfoQuery::default())).await;
        let body = axum::body::to_bytes(resp.into_body(), usize::MAX)
            .await
            .unwrap();
        let body: serde_json::Value = serde_json::from_slice(&body).unwrap();

        let server = &body["agents"][0]["mcp_servers"]["dead"];
        assert_eq!(server["transport"], "http_streamable");
        assert!(server.get("tools").is_none(), "{body}");
    }

    /// The post tool is listed under the agent that opted in, only while the
    /// server has a Slack client, and never without `detail`.
    #[tokio::test]
    async fn test_info_lists_slack_tools_for_opted_in_agents_only() {
        let configs = || {
            vec![
                info_config("poster", "enable_slack_tools = true", ""),
                solo_info_config("quiet"),
            ]
        };
        let api = crate::slack::SlackApi::new(
            crate::slack::BotToken::new("xoxb-t".to_owned()).unwrap(),
            crate::slack::AppToken::new("xapp-t".to_owned()).unwrap(),
        );
        let tools_query = || {
            Query(InfoQuery {
                detail: Some("tools".to_string()),
            })
        };
        let names = |agent: &AgentInfo| -> Vec<String> {
            agent.tools.iter().map(|t| t.name.clone()).collect()
        };

        let state = info_state(configs(), None, Some(api.clone()));
        let parsed =
            parse_info_response(info(State(state), HeaderMap::new(), tools_query()).await).await;
        assert_eq!(names(&parsed.agents[0]), [crate::slack::POST_TOOL_NAME]);
        assert!(
            parsed.agents[0].tools[0]
                .description
                .as_deref()
                .unwrap_or_default()
                .contains("permalink")
        );
        assert!(names(&parsed.agents[1]).is_empty());

        let state = info_state(configs(), None, Some(api));
        let resp = info(State(state), HeaderMap::new(), Query(InfoQuery::default())).await;
        let body = axum::body::to_bytes(resp.into_body(), usize::MAX)
            .await
            .unwrap();
        let body: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert!(body["agents"][0].get("tools").is_none(), "{body}");

        let state = info_state(configs(), None, None);
        let parsed =
            parse_info_response(info(State(state), HeaderMap::new(), tools_query()).await).await;
        assert!(parsed.agents.iter().all(|agent| agent.tools.is_empty()));
    }

    /// An unreachable server reports no tools under either detail level, and
    /// the config view survives intact.
    #[tokio::test]
    async fn test_info_detail_leaves_unreachable_server_without_tools() {
        for detail in ["tools", "tools:summary"] {
            let state = make_info_state(
                vec![info_config(
                    "dead-mcp",
                    "",
                    r#"
[mcp.servers.dead]
transport = "http_streamable"
url = "http://127.0.0.1:9"
"#,
                )],
                None,
            );
            let resp = info(
                State(state),
                HeaderMap::new(),
                Query(InfoQuery {
                    detail: Some(detail.to_string()),
                }),
            )
            .await;
            assert_eq!(resp.status(), StatusCode::OK, "{detail}");

            let parsed = parse_info_response(resp).await;
            assert_eq!(
                parsed.agents[0].mcp_servers.as_ref().unwrap()["dead"],
                aura_events::McpServerOverview::HttpStreamable {
                    url: "http://127.0.0.1:9".to_string(),
                    description: None,
                    tools: None,
                },
                "{detail}"
            );
        }
    }

    // --- streaming / response builder tests ---

    use crate::streaming::{
        ChatCompletionChunkDelta, MessageRole, ToolResultMode, truncate_result,
    };
    use crate::streaming::{StreamOutcome, UsageInfo};

    #[test]
    fn test_truncate_result_no_truncation_when_zero() {
        let text = "Hello, world!";
        assert_eq!(truncate_result(text, 0), "Hello, world!");
    }

    #[test]
    fn test_truncate_result_no_truncation_when_under_limit() {
        let text = "Hello, world!";
        assert_eq!(truncate_result(text, 100), "Hello, world!");
    }

    #[test]
    fn test_truncate_result_truncates_when_over_limit() {
        let text = "Hello, world!";
        let result = truncate_result(text, 5);
        assert_eq!(result, "Hello... [truncated]");
    }

    #[test]
    fn test_truncate_result_at_exact_limit() {
        let text = "Hello";
        assert_eq!(truncate_result(text, 5), "Hello");
    }

    #[test]
    fn test_tool_result_mode_default() {
        let mode = ToolResultMode::default();
        assert_eq!(mode, ToolResultMode::None);
    }

    #[test]
    fn test_message_role_serialization() {
        // Test that MessageRole::Assistant serializes to "assistant"
        let delta = ChatCompletionChunkDelta {
            role: Some(MessageRole::Assistant),
            content: Some("Hello".to_string()),
            tool_calls: None,
        };

        let json = serde_json::to_string(&delta).unwrap();
        assert!(json.contains(r#""role":"assistant""#));
        assert!(json.contains(r#""content":"Hello""#));
    }

    #[test]
    fn test_message_role_omitted_when_none() {
        // Test that role field is omitted when None
        let delta = ChatCompletionChunkDelta {
            role: None,
            content: Some("World".to_string()),
            tool_calls: None,
        };

        let json = serde_json::to_string(&delta).unwrap();
        assert!(!json.contains("role"));
        assert!(json.contains(r#""content":"World""#));
    }

    fn make_response_ctx() -> ResponseContext {
        ResponseContext {
            completion_id: "chatcmpl-test-123".to_string(),
            model_str: "openai/gpt-4".to_string(),
            created_timestamp: 1700000000,
            chat_session_id: aura::SessionId::new("cs_test").unwrap(),
        }
    }

    #[tokio::test]
    async fn test_build_json_response_normal_stop() {
        let collected = CollectedResult {
            outcome: StreamOutcome {
                content: "Hello!".to_string(),
                usage: Some(UsageInfo {
                    prompt_tokens: 10,
                    completion_tokens: 5,
                    total_tokens: 15,
                }),
            },
            usage_state: aura::UsageState::new(),
        };

        let resp = build_json_response(make_response_ctx(), None, collected);
        assert_eq!(resp.status(), 200);

        let body = axum::body::to_bytes(resp.into_body(), usize::MAX)
            .await
            .unwrap();
        let json: serde_json::Value = serde_json::from_slice(&body).unwrap();

        assert_eq!(json["choices"][0]["finish_reason"], "stop");
        assert_eq!(json["choices"][0]["message"]["content"], "Hello!");
        assert_eq!(json["usage"]["prompt_tokens"], 10);
        assert_eq!(json["usage"]["completion_tokens"], 5);
        assert_eq!(json["usage"]["total_tokens"], 15);
        assert_eq!(json["id"], "chatcmpl-test-123");
        assert_eq!(json["model"], "openai/gpt-4");
        assert_eq!(json["metadata"]["chat_session_id"], "cs_test");
    }

    #[tokio::test]
    async fn test_build_json_response_finish_reason_length() {
        let collected = CollectedResult {
            outcome: StreamOutcome {
                content: "truncated response".to_string(),
                usage: Some(UsageInfo {
                    prompt_tokens: 100,
                    completion_tokens: 50,
                    total_tokens: 150,
                }),
            },
            usage_state: aura::UsageState::new(),
        };

        // max_tokens = 50, completion_tokens = 50 -> finish_reason = "length"
        let resp = build_json_response(make_response_ctx(), Some(50), collected);
        let body = axum::body::to_bytes(resp.into_body(), usize::MAX)
            .await
            .unwrap();
        let json: serde_json::Value = serde_json::from_slice(&body).unwrap();

        assert_eq!(json["choices"][0]["finish_reason"], "length");
    }

    #[tokio::test]
    async fn test_build_json_response_usage_fallback_to_usage_state() {
        // When outcome.usage is None, build_json_response falls back to usage_state.
        // A fresh UsageState returns (0, 0, 0) from get_final_usage().
        let collected = CollectedResult {
            outcome: StreamOutcome {
                content: "response".to_string(),
                usage: None,
            },
            usage_state: aura::UsageState::new(),
        };

        let resp = build_json_response(make_response_ctx(), None, collected);
        let body = axum::body::to_bytes(resp.into_body(), usize::MAX)
            .await
            .unwrap();
        let json: serde_json::Value = serde_json::from_slice(&body).unwrap();

        // Falls back to UsageState::new() which returns all zeros
        assert_eq!(json["usage"]["prompt_tokens"], 0);
        assert_eq!(json["usage"]["completion_tokens"], 0);
        assert_eq!(json["usage"]["total_tokens"], 0);
        assert_eq!(json["choices"][0]["finish_reason"], "stop");
    }

    mod approval_ingress {
        use std::sync::Arc;
        use std::time::Duration;

        use axum::Router;
        use axum::routing::post;
        use tower::ServiceExt;

        use crate::types::AppState;

        fn test_app_state() -> Arc<AppState> {
            Arc::new(AppState::for_tests(vec![]))
        }

        fn approval_router(state: Arc<AppState>) -> Router {
            approval_router_with_hmac(state, None)
        }

        fn approval_router_with_hmac(
            state: Arc<AppState>,
            hmac: Option<aura::hitl::WebhookHmac>,
        ) -> Router {
            Router::new()
                .route(
                    "/v1/approvals/{decision_id}",
                    post(super::super::resolve_approval),
                )
                .layer(axum::extract::Extension(super::super::IngressHmac(hmac)))
                .with_state(state)
        }

        #[tokio::test(start_paused = true)]
        async fn resolve_approval_returns_204_and_wakes_parked() {
            let state = test_app_state();
            let app = approval_router(state.clone());

            let req = aura::hitl::ApprovalRequest {
                version: aura::hitl::PROTOCOL_VERSION,
                instance_id: "test-instance".to_string(),
                decision_id: aura::hitl::DecisionId::generate(),
                request_id: "req-smoke".into(),
                scope: aura::hitl::AgentScope::Single { session_id: None },
                origin: aura::hitl::ApprovalOrigin::ConfigGate {
                    matched_pattern: "test_*".into(),
                    agent_name: "test-agent".to_string(),
                },
                items: vec![],
            };
            let decision_id = req.decision_id;
            let handle = state
                .pending_approvals
                .register(req, Duration::from_secs(60))
                .await;

            let response = app
                .oneshot(
                    axum::http::Request::builder()
                        .method("POST")
                        .uri(format!("/v1/approvals/{decision_id}"))
                        .header("content-type", "application/json")
                        .body(axum::body::Body::from(
                            serde_json::to_string(&serde_json::json!({
                                "approved": true
                            }))
                            .unwrap(),
                        ))
                        .unwrap(),
                )
                .await
                .unwrap();

            assert_eq!(response.status(), axum::http::StatusCode::NO_CONTENT);

            let cancel = aura::request_cancellation::RequestCancelToken::unbound();
            let outcome = handle.outcome(&cancel).await;
            assert_eq!(
                outcome,
                aura::hitl::ApprovalOutcome::Decided(aura::hitl::ApprovalDecision::Approved)
            );
        }

        #[tokio::test]
        async fn resolve_unknown_id_returns_404() {
            let state = test_app_state();
            let app = approval_router(state);
            let fake_id = aura::hitl::DecisionId::generate();

            let response = app
                .oneshot(
                    axum::http::Request::builder()
                        .method("POST")
                        .uri(format!("/v1/approvals/{fake_id}"))
                        .header("content-type", "application/json")
                        .body(axum::body::Body::from(r#"{"approved": true}"#))
                        .unwrap(),
                )
                .await
                .unwrap();

            assert_eq!(response.status(), axum::http::StatusCode::NOT_FOUND);
        }

        #[tokio::test]
        async fn resolve_bad_uuid_returns_400() {
            let state = test_app_state();
            let app = approval_router(state);

            let response = app
                .oneshot(
                    axum::http::Request::builder()
                        .method("POST")
                        .uri("/v1/approvals/not-a-uuid")
                        .header("content-type", "application/json")
                        .body(axum::body::Body::from(r#"{"approved": true}"#))
                        .unwrap(),
                )
                .await
                .unwrap();

            assert_eq!(response.status(), axum::http::StatusCode::BAD_REQUEST);
            let body = axum::body::to_bytes(response.into_body(), usize::MAX)
                .await
                .unwrap();
            let json: serde_json::Value = serde_json::from_slice(&body).unwrap();
            assert!(
                json["error"]["message"]
                    .as_str()
                    .unwrap()
                    .contains("invalid decision id")
            );
        }

        // Golden frame for the Json -> Bytes extractor swap: with no secret
        // configured, the rejection statuses must match the stock `Json`
        // extractor's behavior exactly.

        #[tokio::test]
        async fn resolve_wrong_content_type_returns_415() {
            let app = approval_router(test_app_state());
            let response = app
                .oneshot(
                    axum::http::Request::builder()
                        .method("POST")
                        .uri(format!(
                            "/v1/approvals/{}",
                            aura::hitl::DecisionId::generate()
                        ))
                        .header("content-type", "text/plain")
                        .body(axum::body::Body::from(r#"{"approved": true}"#))
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(
                response.status(),
                axum::http::StatusCode::UNSUPPORTED_MEDIA_TYPE
            );
        }

        #[tokio::test]
        async fn resolve_unknown_field_returns_422() {
            let app = approval_router(test_app_state());
            let response = app
                .oneshot(
                    axum::http::Request::builder()
                        .method("POST")
                        .uri(format!(
                            "/v1/approvals/{}",
                            aura::hitl::DecisionId::generate()
                        ))
                        .header("content-type", "application/json")
                        .body(axum::body::Body::from(
                            r#"{"approved": true, "extra_field": 1}"#,
                        ))
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(
                response.status(),
                axum::http::StatusCode::UNPROCESSABLE_ENTITY
            );
        }

        /// One byte past the default axum body limit (2 MB).
        fn oversized_body() -> String {
            "x".repeat(2 * 1024 * 1024 + 1)
        }

        #[tokio::test]
        async fn off_path_oversized_wrong_content_type_returns_415() {
            // The stock `Json` extractor rejects on content-type BEFORE
            // reading the body, so an oversized text/plain request gets 415,
            // never a body-limit rejection. The off path must match.
            let app = approval_router(test_app_state());
            let response = app
                .oneshot(
                    axum::http::Request::builder()
                        .method("POST")
                        .uri(format!(
                            "/v1/approvals/{}",
                            aura::hitl::DecisionId::generate()
                        ))
                        .header("content-type", "text/plain")
                        .body(axum::body::Body::from(oversized_body()))
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(
                response.status(),
                axum::http::StatusCode::UNSUPPORTED_MEDIA_TYPE
            );
        }

        // --- HMAC-verified ingress (secret configured) ---

        /// Loads a `WebhookHmac` through the only cross-crate constructor
        /// (`load_from_env`). Test-construction policy: aura/src/hitl/DESIGN.md §7.
        fn ingress_test_hmac() -> aura::hitl::WebhookHmac {
            static HMAC: std::sync::OnceLock<aura::hitl::WebhookHmac> = std::sync::OnceLock::new();
            HMAC.get_or_init(|| {
                // SAFETY: the sole env mutation in this binary, executed once,
                // serialized by the OnceLock initializer.
                unsafe {
                    std::env::set_var(
                        "AURA_HITL_WEBHOOK_SECRET",
                        "0123456789abcdef0123456789abcdef",
                    );
                }
                let hmac = aura::hitl::WebhookHmac::load_from_env()
                    .expect("valid test secret")
                    .expect("secret is set");
                // SAFETY: as above.
                unsafe {
                    std::env::remove_var("AURA_HITL_WEBHOOK_SECRET");
                }
                hmac
            })
            .clone()
        }

        async fn park_approval(
            state: &Arc<AppState>,
        ) -> (aura::hitl::DecisionId, aura::hitl::AwaitingDecision) {
            let req = aura::hitl::ApprovalRequest {
                version: aura::hitl::PROTOCOL_VERSION,
                instance_id: "test-instance".to_string(),
                decision_id: aura::hitl::DecisionId::generate(),
                request_id: "req-hmac".into(),
                scope: aura::hitl::AgentScope::Single { session_id: None },
                origin: aura::hitl::ApprovalOrigin::ConfigGate {
                    matched_pattern: "test_*".into(),
                    agent_name: "test-agent".to_string(),
                },
                items: vec![],
            };
            let decision_id = req.decision_id;
            let handle = state
                .pending_approvals
                .register(req, Duration::from_secs(60))
                .await;
            (decision_id, handle)
        }

        fn signed_request(
            hmac: &aura::hitl::WebhookHmac,
            decision_id_path: &str,
            body: &str,
        ) -> axum::http::Request<axum::body::Body> {
            let context =
                aura::hitl::SigningContext::new(&format!("approval-decision:{decision_id_path}"))
                    .unwrap();
            let pairs = hmac.sign(&context, body.as_bytes()).unwrap().into_pairs();
            let mut builder = axum::http::Request::builder()
                .method("POST")
                .uri(format!("/v1/approvals/{decision_id_path}"))
                .header("content-type", "application/json");
            for (name, value) in pairs {
                builder = builder.header(name, value);
            }
            builder
                .body(axum::body::Body::from(body.to_string()))
                .unwrap()
        }

        #[tokio::test]
        async fn signed_request_resolves_approval() {
            let hmac = ingress_test_hmac();
            let state = test_app_state();
            let (decision_id, handle) = park_approval(&state).await;
            // Keep `state` alive past the response: the registry's wake
            // channel lives in it.
            let app = approval_router_with_hmac(state.clone(), Some(hmac.clone()));

            let response = app
                .oneshot(signed_request(
                    &hmac,
                    &decision_id.to_string(),
                    r#"{"approved":true}"#,
                ))
                .await
                .unwrap();
            assert_eq!(response.status(), axum::http::StatusCode::NO_CONTENT);

            let cancel = aura::request_cancellation::RequestCancelToken::unbound();
            assert_eq!(
                handle.outcome(&cancel).await,
                aura::hitl::ApprovalOutcome::Decided(aura::hitl::ApprovalDecision::Approved)
            );
        }

        #[tokio::test]
        async fn unsigned_request_gets_401_before_registry_is_touched() {
            let hmac = ingress_test_hmac();
            let state = test_app_state();
            let (decision_id, _handle) = park_approval(&state).await;
            let app = approval_router_with_hmac(state.clone(), Some(hmac.clone()));

            let response = app
                .oneshot(
                    axum::http::Request::builder()
                        .method("POST")
                        .uri(format!("/v1/approvals/{decision_id}"))
                        .header("content-type", "application/json")
                        .body(axum::body::Body::from(r#"{"approved": true}"#))
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(response.status(), axum::http::StatusCode::UNAUTHORIZED);

            // The 401 fired before the registry was touched: the approval is
            // still pending and resolvable by a signed request.
            let app = approval_router_with_hmac(state, Some(hmac.clone()));
            let response = app
                .oneshot(signed_request(
                    &hmac,
                    &decision_id.to_string(),
                    r#"{"approved":true}"#,
                ))
                .await
                .unwrap();
            assert_eq!(response.status(), axum::http::StatusCode::NO_CONTENT);
        }

        #[tokio::test]
        async fn tampered_body_gets_401() {
            let hmac = ingress_test_hmac();
            let state = test_app_state();
            let (decision_id, _handle) = park_approval(&state).await;
            let app = approval_router_with_hmac(state, Some(hmac.clone()));

            let mut request =
                signed_request(&hmac, &decision_id.to_string(), r#"{"approved":true}"#);
            *request.body_mut() = axum::body::Body::from(r#"{"approved":false}"#);
            let response = app.oneshot(request).await.unwrap();
            assert_eq!(response.status(), axum::http::StatusCode::UNAUTHORIZED);
        }

        #[tokio::test]
        async fn signature_for_other_decision_gets_401() {
            let hmac = ingress_test_hmac();
            let state = test_app_state();
            let (decision_id, _handle) = park_approval(&state).await;
            let app = approval_router_with_hmac(state, Some(hmac.clone()));

            // Sign for a different decision id, then aim it at the parked
            // one: the A1 context binding must reject the re-aim.
            let other = aura::hitl::DecisionId::generate();
            let mut request = signed_request(&hmac, &other.to_string(), r#"{"approved":true}"#);
            *request.uri_mut() = format!("/v1/approvals/{decision_id}").parse().unwrap();
            let response = app.oneshot(request).await.unwrap();
            assert_eq!(response.status(), axum::http::StatusCode::UNAUTHORIZED);
        }

        #[tokio::test]
        async fn on_path_oversized_unsigned_gets_401() {
            // With a secret configured, every pre-verification failure —
            // including body-limit exhaustion while buffering — is the same
            // uniform 401, so the rejection reveals nothing before auth.
            let hmac = ingress_test_hmac();
            let app = approval_router_with_hmac(test_app_state(), Some(hmac));
            let response = app
                .oneshot(
                    axum::http::Request::builder()
                        .method("POST")
                        .uri(format!(
                            "/v1/approvals/{}",
                            aura::hitl::DecisionId::generate()
                        ))
                        .header("content-type", "application/json")
                        .body(axum::body::Body::from(oversized_body()))
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(response.status(), axum::http::StatusCode::UNAUTHORIZED);
        }

        #[tokio::test]
        async fn missing_timestamp_header_gets_401() {
            let hmac = ingress_test_hmac();
            let state = test_app_state();
            let (decision_id, _handle) = park_approval(&state).await;
            let app = approval_router_with_hmac(state, Some(hmac.clone()));

            let mut request =
                signed_request(&hmac, &decision_id.to_string(), r#"{"approved":true}"#);
            request.headers_mut().remove(aura::hitl::TIMESTAMP_HEADER);
            let response = app.oneshot(request).await.unwrap();
            assert_eq!(response.status(), axum::http::StatusCode::UNAUTHORIZED);
        }
    }

    /// `prepare_request` rehydrates a session's skill invocations only into
    /// the agent that recorded them.
    mod skill_log_scope {
        use super::*;
        use aura::session_store::{
            SKILL_INVOCATION_RECORD_VERSION, SkillInvocation, SkillInvocationRecord, SkillLogKey,
        };

        /// An agent serving one skill, `shared`, whose body is `body`.
        fn skill_agent(dir: &std::path::Path, agent: &str, body: &str) -> aura_config::Config {
            let source = dir.join(agent);
            let skill_dir = source.join("shared");
            std::fs::create_dir_all(&skill_dir).unwrap();
            std::fs::write(
                skill_dir.join("SKILL.md"),
                format!("---\nname: shared\ndescription: shared skill\n---\n{body}"),
            )
            .unwrap();
            aura_config::load_config_from_str(&format!(
                r#"
[agent]
name = "{agent}"
system_prompt = "p"
[agent.llm]
provider = "openai"
model = "gpt-4o"
api_key = "k"

[[agent.skills.local]]
source = '{}'
"#,
                source.display()
            ))
            .unwrap()
        }

        fn app_state(configs: Vec<aura_config::Config>) -> AppState {
            AppState::for_tests(configs)
        }

        /// The second turn of a conversation, routed to `model`.
        fn follow_up(model: &str) -> ChatCompletionRequest {
            ChatCompletionRequest {
                model: Some(model.to_string()),
                messages: vec![
                    msg(Role::User, "use the skill"),
                    msg(Role::Assistant, "done"),
                    msg(Role::User, "and again"),
                ],
                max_tokens: None,
                stream: Some(true),
                metadata: None,
                user: None,
                tools: None,
            }
        }

        #[tokio::test]
        async fn switching_agents_mid_session_does_not_rehydrate_the_previous_agents_skills() {
            let dir = tempfile::TempDir::new().unwrap();
            let state = app_state(vec![
                skill_agent(dir.path(), "agent-a", "# Agent A instructions"),
                skill_agent(dir.path(), "agent-b", "# Agent B instructions"),
            ]);
            let session = aura::SessionId::new("sess-switch").unwrap();
            // Agent A loaded `shared` during the session's first turn.
            state
                .session_store
                .skills()
                .record(
                    &SkillLogKey::new(session.clone(), "agent-a"),
                    SkillInvocationRecord {
                        version: SKILL_INVOCATION_RECORD_VERSION,
                        invocation: SkillInvocation::LoadSkill {
                            name: "shared".to_string(),
                        },
                        tool_call_id: "call_shared".to_string(),
                        anchor: 1,
                        seq: 0,
                        invoked_at: Utc::now(),
                    },
                )
                .await
                .unwrap();

            // The client keeps the session id and switches to agent B, which
            // configures a skill of the same name it never loaded.
            let setup =
                prepare_request(&state, &mut follow_up("agent-b"), &session, &HashMap::new())
                    .await
                    .unwrap();
            assert!(
                setup.rehydrated_skills.is_empty(),
                "agent B must not replay agent A's invocations, got {:?}",
                setup.rehydrated_skills
            );
            assert_eq!(setup.chat_history.len(), 2);

            // Agent A, back on the same session, still gets its own.
            let setup =
                prepare_request(&state, &mut follow_up("agent-a"), &session, &HashMap::new())
                    .await
                    .unwrap();
            assert_eq!(setup.rehydrated_skills, ["shared"]);
            assert_eq!(setup.chat_history.len(), 4);
        }
    }

    /// Chat completions served from the runtime through the router. The
    /// runtime's runs use test agents.
    mod runtime_path {
        use std::sync::Arc;
        use std::sync::atomic::{AtomicUsize, Ordering};
        use std::time::Duration;

        use aura::runtime::{
            AgentForRun, AgentRuntime, Attach, RunTarget, RuntimeStores, StartRun,
        };
        use aura::session_store::{
            InMemoryJournalStore, JournalEntry, JournalStore, RunFacts, RunFilter, RunStatus,
            SessionStoreError, StoreFault,
        };
        use aura::{Conversation, LANES_PER_CONVERSATION, Lane, LaneNumber, RunSession};
        use aura_events::run::{LifecycleEvent, SessionEvent, SessionEventPayload};
        use aura_events::{EmittingAgent, RunId, SequenceNumber, SessionEventId, SessionId};
        use aura_test_utils::mock_agent::{MockAgent, Step, items};
        use axum::Router;
        use axum::http::StatusCode;
        use axum::response::Response;
        use axum::routing::post;
        use serde_json::{Value, json};
        use tower::ServiceExt;

        use crate::types::AppState;

        const SESSION: &str = "cs_runtime_path";

        fn config(name: &str) -> aura_config::Config {
            aura_config::Config {
                agent: aura_config::AgentConfig {
                    name: name.to_owned(),
                    ..aura_config::AgentConfig::default()
                },
                ..aura_config::Config::default()
            }
        }

        fn session() -> SessionId {
            SessionId::new(SESSION).expect("a session id")
        }

        /// Lane `n` of the test's chat id.
        fn lane(n: usize) -> Lane {
            let n = u8::try_from(n).expect("a lane number fits a u8");
            Lane::new(
                Conversation::new(session()),
                LaneNumber::new(n).expect("a lane number below the cap"),
            )
        }

        /// The runs on the lanes of the test's chat id, in start order.
        async fn runs_on_the_chat(state: &AppState) -> Vec<RunFacts> {
            state
                .runtime
                .list(&RunFilter {
                    chat: Some(session()),
                    ..RunFilter::default()
                })
                .await
                .expect("the run store lists runs")
        }

        /// Waits until `count` runs on the test's chat id are running.
        async fn running(state: &AppState, count: usize) {
            tokio::time::timeout(Duration::from_secs(5), async {
                loop {
                    let runs = runs_on_the_chat(state).await;
                    if runs
                        .iter()
                        .filter(|facts| facts.run().status == RunStatus::Running)
                        .count()
                        == count
                    {
                        return;
                    }
                    tokio::time::sleep(Duration::from_millis(5)).await;
                }
            })
            .await
            .expect("the runs are running");
        }

        /// Waits until the given session has no claimant: a body that
        /// dropped its subscription gives its claim up at its detach's turn.
        async fn claim_gone(state: &AppState, session: &SessionId) {
            tokio::time::timeout(Duration::from_secs(5), async {
                while state
                    .runtime
                    .observer_counts(session)
                    .is_some_and(|counts| counts.claiming > 0)
                {
                    tokio::time::sleep(Duration::from_millis(5)).await;
                }
            })
            .await
            .expect("the claim is given up");
        }

        /// An agent for `run` that waits for a permit from `gate`, then
        /// answers `answer`.
        fn gated(
            gate: &Arc<tokio::sync::Semaphore>,
            run: RunId,
            answer: &str,
        ) -> Result<AgentForRun, aura::BuilderError> {
            let gate = Arc::clone(gate);
            let agent = MockAgent::scripted(vec![
                Step::effect(move |_| {
                    let gate = Arc::clone(&gate);
                    async move { gate.acquire().await.expect("the gate stays open").forget() }
                }),
                Step::item(items::text(answer)),
            ])
            .for_run(run)
            .with_run_context();
            Ok(AgentForRun {
                agent: Arc::new(agent),
                attribution: EmittingAgent::single_agent(),
            })
        }

        /// The session id in the body's `aura.session_info` frame.
        fn session_info_session_id(body: &str) -> String {
            let data = body
                .split("event: aura.session_info\n")
                .nth(1)
                .and_then(|rest| rest.lines().next())
                .and_then(|line| line.strip_prefix("data: "))
                .unwrap_or_else(|| panic!("no aura.session_info frame: {body}"));
            let json: Value = serde_json::from_str(data).expect("the frame is JSON");
            json["session_id"]
                .as_str()
                .expect("the frame has a session id")
                .to_owned()
        }

        /// The 409 text for a conversation whose lanes are busy as `lanes`
        /// says, one entry per lane from the home lane up.
        fn every_lane_busy(lanes: &[String]) -> String {
            let lanes = lanes
                .iter()
                .enumerate()
                .map(|(n, busy)| format!("lane {n} {busy}"))
                .collect::<Vec<_>>()
                .join("; ");
            format!(
                "every lane of chat `{SESSION}` is busy: {lanes}; wait for a lane to finish or use another chat_session_id"
            )
        }

        /// A state over `configs` with the runtime path on. Each run gets
        /// the agent that `agents` returns.
        fn state_over<F>(configs: Vec<aura_config::Config>, agents: F) -> Arc<AppState>
        where
            F: Fn(&aura_config::Config, RunId) -> Result<AgentForRun, aura::BuilderError>
                + Send
                + Sync
                + 'static,
        {
            Arc::new(runtime_state(configs, agents))
        }

        fn runtime_state<F>(configs: Vec<aura_config::Config>, agents: F) -> AppState
        where
            F: Fn(&aura_config::Config, RunId) -> Result<AgentForRun, aura::BuilderError>
                + Send
                + Sync
                + 'static,
        {
            let mut state = AppState::for_tests(configs);
            state.runtime = Arc::new(AgentRuntime::over_agents(
                Arc::clone(&state.configs),
                state.default_agent.clone(),
                RuntimeStores::in_memory(),
                agents,
            ));
            state.runtime_chat_completions = true;
            state
        }

        /// An agent for `run` that never answers.
        fn pending(run: RunId) -> Result<AgentForRun, aura::BuilderError> {
            Ok(AgentForRun {
                agent: Arc::new(MockAgent::pending().for_run(run).with_run_context()),
                attribution: EmittingAgent::single_agent(),
            })
        }

        /// A state over one agent whose `n`th run answers `answer n`.
        fn answering() -> Arc<AppState> {
            let runs = AtomicUsize::new(0);
            state_over(vec![config("solo")], move |_, run| {
                let n = runs.fetch_add(1, Ordering::SeqCst) + 1;
                let agent =
                    MockAgent::scripted(vec![Step::item(items::text(&format!("answer {n}")))])
                        .for_run(run)
                        .with_run_context();
                Ok(AgentForRun {
                    agent: Arc::new(agent),
                    attribution: EmittingAgent::single_agent(),
                })
            })
        }

        fn chat(model: Option<&str>, stream: bool) -> Value {
            json!({
                "model": model,
                "stream": stream,
                "messages": [{ "role": "user", "content": "hello" }],
                "metadata": { "chat_session_id": SESSION },
            })
        }

        async fn send(state: &Arc<AppState>, body: Value) -> Response {
            Router::new()
                .route("/v1/chat/completions", post(super::super::chat_completions))
                .with_state(Arc::clone(state))
                .oneshot(
                    axum::http::Request::builder()
                        .method("POST")
                        .uri("/v1/chat/completions")
                        .header("content-type", "application/json")
                        .body(axum::body::Body::from(body.to_string()))
                        .expect("a request"),
                )
                .await
                .expect("the router answers")
        }

        async fn body_text(response: Response) -> String {
            let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
                .await
                .expect("the body reads");
            String::from_utf8(bytes.to_vec()).expect("UTF-8")
        }

        /// What the given future resolves to, within ten seconds. A request
        /// served while the session store refuses would otherwise fail a
        /// test by never answering.
        async fn in_time<T>(future: impl std::future::Future<Output = T>) -> T {
            tokio::time::timeout(Duration::from_secs(10), future)
                .await
                .expect("answered within ten seconds")
        }

        /// The status and the OpenAI error envelope's message and type.
        async fn refusal(response: Response) -> (StatusCode, String, String) {
            let status = response.status();
            let body: Value =
                serde_json::from_str(&body_text(response).await).expect("a JSON error");
            (
                status,
                body["error"]["message"]
                    .as_str()
                    .unwrap_or_default()
                    .to_owned(),
                body["error"]["type"]
                    .as_str()
                    .unwrap_or_default()
                    .to_owned(),
            )
        }

        #[tokio::test]
        async fn a_request_naming_no_agent_among_several_is_400() {
            let state = state_over(vec![config("a"), config("b")], |_, run| pending(run));
            let (status, message, kind) = refusal(send(&state, chat(None, true)).await).await;
            assert_eq!(status, StatusCode::BAD_REQUEST);
            assert_eq!(message, "you must provide a model parameter");
            assert_eq!(kind, "invalid_request_error");
        }

        #[tokio::test]
        async fn a_request_naming_an_unknown_agent_is_404() {
            let state = state_over(vec![config("a"), config("b")], |_, run| pending(run));
            let response = send(&state, chat(Some("nope"), true)).await;
            assert_eq!(response.status(), StatusCode::NOT_FOUND);
            assert!(body_text(response).await.contains("nope"));
        }

        #[tokio::test]
        async fn a_chat_whose_every_lane_is_running_refuses_with_409() {
            let state = state_over(vec![config("solo")], |_, run| pending(run));
            let mut lanes = Vec::new();
            for _ in 0..LANES_PER_CONVERSATION {
                let run = state
                    .runtime
                    .start(StartRun {
                        target: RunTarget::Conversation { chat: session() },
                        ..StartRun::new("first")
                    })
                    .await
                    .expect("a lane is free");
                lanes.push(format!("running `{run}`"));
            }

            let response = send(&state, chat(None, true)).await;
            assert_eq!(response.status(), StatusCode::CONFLICT);
            let (_, message, kind) = refusal(response).await;
            assert_eq!(message, every_lane_busy(&lanes));
            assert_eq!(kind, "session_busy");
            state.runtime.drain(Duration::from_secs(1)).await;
        }

        #[tokio::test]
        async fn a_chat_whose_every_lane_another_client_claims_refuses_with_409() {
            let state = state_over(vec![config("solo")], |_, run| pending(run));
            let mut holders = Vec::new();
            for n in 0..LANES_PER_CONVERSATION {
                let holder = state
                    .runtime
                    .attach(
                        &lane(n).session_id(),
                        Attach::claiming(aura_events::claim::ClaimToken::mint()),
                    )
                    .await
                    .expect("the holder claims the lane");
                holders.push(holder);
            }
            let lanes = holders
                .iter()
                .map(|holder| format!("claimed by observer `{}`", holder.observer().id))
                .collect::<Vec<_>>();

            let response = send(&state, chat(None, true)).await;
            assert_eq!(response.status(), StatusCode::CONFLICT);
            let (_, message, kind) = refusal(response).await;
            assert_eq!(message, every_lane_busy(&lanes));
            assert_eq!(kind, "session_busy");
        }

        /// A streamed response names its run and the runtime session the
        /// run is on. A client can then follow the run's events on the
        /// runtime API.
        #[tokio::test]
        async fn a_streamed_response_names_its_run_and_session() {
            let state = state_over(vec![config("solo")], |_, run| saying_hello(run));

            let response = send(&state, chat(None, true)).await;
            assert_eq!(response.status(), StatusCode::OK);
            let headers = response.headers().clone();
            body_text(response).await;

            let runs = runs_on_the_chat(&state).await;
            let [run] = runs.as_slice() else {
                panic!("one run: {runs:?}");
            };
            assert_eq!(
                headers[aura_events::header_names::RUN_ID],
                run.run().run_id.to_string()
            );
            assert_eq!(
                headers[aura_events::header_names::SESSION_ID],
                run.session().id().as_str()
            );
            state.runtime.drain(Duration::ZERO).await;
        }

        /// A `headers_from_request` mapping that names the claim token header
        /// forwards nothing for it from a chat completion, on either chat
        /// path, though the request carries one. The other mapping shows the
        /// MCP server got the request's forwarded headers. The stand-in
        /// answers 404 to everything, so the agent build fails, and the test
        /// only checks the request the MCP server received.
        #[tokio::test]
        async fn a_mapping_naming_the_claim_token_header_forwards_nothing_from_a_chat() {
            for runtime_chat_completions in [false, true] {
                let stand_in = wiremock::MockServer::start().await;
                let forwarding = aura_config::load_config_from_str(&format!(
                    r#"
[agent]
name = "solo"
system_prompt = "You answer."

[agent.llm]
provider = "openai"
api_key = "test-key"
model = "gpt-4o-mini"
base_url = "{uri}/v1"

[mcp.servers.stand_in]
transport = "http_streamable"
url = "{uri}/mcp"

[mcp.servers.stand_in.headers_from_request]
"X-Tenant-Token" = "x-tenant"
"X-Forwarded-Claim" = "{claim_token}"
"#,
                    uri = stand_in.uri(),
                    claim_token = aura_events::header_names::CLAIM_TOKEN,
                ))
                .expect("the config loads");
                let mut state = AppState::for_tests(vec![forwarding]);
                state.runtime_chat_completions = runtime_chat_completions;
                let state = Arc::new(state);

                let response = Router::new()
                    .route("/v1/chat/completions", post(super::super::chat_completions))
                    .with_state(Arc::clone(&state))
                    .oneshot(
                        axum::http::Request::builder()
                            .method("POST")
                            .uri("/v1/chat/completions")
                            .header("content-type", "application/json")
                            .header("x-tenant", "acme")
                            .header(
                                aura_events::header_names::CLAIM_TOKEN,
                                aura_events::claim::ClaimToken::mint().hyphenated(),
                            )
                            .body(axum::body::Body::from(chat(None, false).to_string()))
                            .expect("a request"),
                    )
                    .await
                    .expect("the router answers");
                drop(in_time(body_text(response)).await);

                let mcp_request = stand_in
                    .received_requests()
                    .await
                    .expect("the stand-in records requests")
                    .into_iter()
                    .find(|request| request.url.path() == "/mcp")
                    .unwrap_or_else(|| {
                        panic!("the MCP server got no request (runtime path {runtime_chat_completions})")
                    });
                assert_eq!(
                    mcp_request
                        .headers
                        .get("x-tenant-token")
                        .map(|value| value.to_str().expect("a text header")),
                    Some("acme"),
                    "runtime path {runtime_chat_completions}"
                );
                assert_eq!(
                    mcp_request.headers.get("x-forwarded-claim"),
                    None,
                    "runtime path {runtime_chat_completions}"
                );
            }
        }

        /// A chat request claims its lane with a token it is never told.
        /// The lane's journal keeps the claim's hash, and neither a token
        /// nor that hash reaches the response, streamed or not.
        #[tokio::test]
        async fn a_chat_response_carries_neither_a_claim_token_nor_its_hash() {
            use futures::StreamExt as _;

            for stream in [true, false] {
                let mut state = runtime_state(vec![config("solo")], |_, run| saying_hello(run));
                state.aura_custom_events = true;
                let state = Arc::new(state);
                let response = send(&state, chat(None, stream)).await;
                assert_eq!(response.status(), StatusCode::OK);
                let headers = response.headers().clone();
                let body = body_text(response).await;

                let runs = runs_on_the_chat(&state).await;
                let [run] = runs.as_slice() else {
                    panic!("one run: {runs:?}");
                };
                let mut lane_events = state
                    .runtime
                    .attach(
                        &run.session().id(),
                        Attach::collecting().from(aura::journal::Cursor::Start),
                    )
                    .await
                    .expect("a reader attaches to the lane");
                let hash = tokio::time::timeout(Duration::from_secs(10), async {
                    loop {
                        let item = lane_events.next().await.expect("the lane's stream is open");
                        if let aura::journal::JournalItem::Recorded(event) = item
                            && let SessionEventPayload::Lifecycle(
                                LifecycleEvent::ObserverAttached {
                                    claim_token_hash: Some(hash),
                                    ..
                                },
                            ) = &event.payload
                        {
                            return *hash;
                        }
                    }
                })
                .await
                .expect("the lane's claim is journaled with its hash");

                assert!(
                    !headers.contains_key(aura_events::header_names::CLAIM_TOKEN),
                    "stream: {stream}"
                );
                assert!(!body.contains(&hash.to_hex()), "stream: {stream}: {body}");
                assert!(!body.contains("claim_token"), "stream: {stream}: {body}");
                drop(lane_events);
                state.runtime.drain(Duration::ZERO).await;
            }
        }

        /// While a request on a chat id is still running, a second streaming
        /// request on it runs beside it and streams a whole body. Both
        /// responses name the chat id, not a lane, in their header and in
        /// `aura.session_info`.
        #[tokio::test]
        async fn a_second_request_on_a_busy_chat_streams_a_full_body() {
            let gate = Arc::new(tokio::sync::Semaphore::new(0));
            let gate_for_first_run = Arc::clone(&gate);
            let runs = AtomicUsize::new(0);
            let mut state = runtime_state(vec![config("solo")], move |_, run| {
                match runs.fetch_add(1, Ordering::SeqCst) {
                    0 => gated(&gate_for_first_run, run, "answer 1"),
                    _ => gated(&Arc::new(tokio::sync::Semaphore::new(1)), run, "answer 2"),
                }
            });
            state.aura_custom_events = true;
            let state = Arc::new(state);

            let first = send(&state, chat(None, true)).await;
            assert_eq!(first.status(), StatusCode::OK);
            let second = send(&state, chat(None, true)).await;
            assert_eq!(second.status(), StatusCode::OK);
            for response in [&first, &second] {
                assert_eq!(response.headers()["x-chat-session-id"], SESSION);
            }

            let second = body_text(second).await;
            assert!(second.contains("answer 2"), "{second}");
            assert_eq!(second.matches("data: [DONE]").count(), 1, "{second}");
            gate.add_permits(1);
            let first = body_text(first).await;
            assert!(first.contains("answer 1"), "{first}");
            for body in [&first, &second] {
                assert_eq!(session_info_session_id(body), SESSION);
            }
            let lanes = runs_on_the_chat(&state)
                .await
                .iter()
                .map(|run| run.lane().map(|lane| lane.number().get()))
                .collect::<Vec<_>>();
            assert_eq!(lanes, [Some(0), Some(1)]);
        }

        /// A client that drops its stream and sends again at once is served
        /// at once, while the dropped run is still being stopped.
        #[tokio::test]
        async fn a_resend_after_dropping_the_first_body_streams_at_once() {
            let state = state_over(vec![config("solo")], |_, run| pending(run));
            let first = send(&state, chat(None, true)).await;
            assert_eq!(first.status(), StatusCode::OK);
            drop(first);

            let resent =
                tokio::time::timeout(Duration::from_secs(2), send(&state, chat(None, true)))
                    .await
                    .expect("the resend does not wait for the dropped run to end");
            assert_eq!(resent.status(), StatusCode::OK);
            state.runtime.drain(Duration::ZERO).await;
        }

        /// One request more than the chat has lanes is refused with why
        /// each lane is busy: each runs a request's run and holds its claim.
        #[tokio::test]
        async fn a_request_past_every_lane_is_409_naming_each_lane() {
            let state = state_over(vec![config("solo")], |_, run| pending(run));
            let mut streams = Vec::new();
            for _ in 0..LANES_PER_CONVERSATION {
                let response = send(&state, chat(None, true)).await;
                assert_eq!(response.status(), StatusCode::OK);
                streams.push(response);
            }

            let response = send(&state, chat(None, true)).await;
            assert_eq!(response.status(), StatusCode::CONFLICT);
            let (_, message, kind) = refusal(response).await;
            assert_eq!(kind, "session_busy");
            assert!(
                message.starts_with(&format!(
                    "every lane of chat `{SESSION}` is busy: lane 0 running `"
                )),
                "{message}"
            );
            assert_eq!(
                message.matches(", claimed by observer `").count(),
                LANES_PER_CONVERSATION,
                "{message}"
            );
            assert!(
                message.ends_with("; wait for a lane to finish or use another chat_session_id"),
                "{message}"
            );
            drop(streams);
            state.runtime.drain(Duration::ZERO).await;
        }

        /// Two agents under one chat id share its lanes, so a request to
        /// each runs at once, the second on the lane after the first's.
        #[tokio::test]
        async fn requests_to_two_agents_under_one_chat_id_both_run() {
            let state = state_over(vec![config("a"), config("b")], |_, run| pending(run));
            let a = send(&state, chat(Some("a"), true)).await;
            let b = send(&state, chat(Some("b"), true)).await;
            assert_eq!(a.status(), StatusCode::OK);
            assert_eq!(b.status(), StatusCode::OK);
            let [run_of_a, run_of_b] = runs_on_the_chat(&state)
                .await
                .try_into()
                .expect("one run for each agent");
            assert_eq!(run_of_a.run().agent, "a");
            assert_eq!(*run_of_a.session(), RunSession::Lane(lane(0)));
            assert_eq!(run_of_b.run().agent, "b");
            assert_eq!(*run_of_b.session(), RunSession::Lane(lane(1)));
            drop((a, b));
            state.runtime.drain(Duration::ZERO).await;
        }

        /// The client's chat id names a conversation. The run takes one of
        /// its lanes, and no run is started on a session named by the chat id
        /// itself.
        #[tokio::test]
        async fn a_request_runs_on_a_lane_and_never_on_its_chat_id() {
            let state = answering();
            let response = send(&state, chat(None, true)).await;
            assert_eq!(response.status(), StatusCode::OK);
            body_text(response).await;

            let on_chat_id = state
                .runtime
                .list(&RunFilter {
                    session: Some(session()),
                    ..RunFilter::default()
                })
                .await
                .expect("the run store lists runs");
            assert!(on_chat_id.is_empty(), "{on_chat_id:?}");
            let [run] = runs_on_the_chat(&state)
                .await
                .try_into()
                .expect("one run on the conversation");
            assert_eq!(*run.session(), RunSession::Lane(lane(0)));
        }

        /// A refusal at the cap is recorded on the run's span, which the
        /// handler opens before it starts the run.
        #[cfg(feature = "otel")]
        #[tokio::test]
        async fn a_busy_chat_records_the_refusal_on_the_runs_span() {
            let captured = aura::test_span_capture::CapturedSpans::default();
            let _subscriber = captured.install();
            // See `a_run_that_never_starts_ends_its_span_with_an_error`.
            let _second = tracing::Dispatch::new(tracing::subscriber::NoSubscriber::default());
            let state = state_over(vec![config("solo")], |_, run| pending(run));
            for _ in 0..LANES_PER_CONVERSATION {
                state
                    .runtime
                    .start(StartRun {
                        target: RunTarget::Conversation { chat: session() },
                        ..StartRun::new("first")
                    })
                    .await
                    .expect("a lane is free");
            }

            let response = send(&state, chat(None, true)).await;
            assert_eq!(response.status(), StatusCode::CONFLICT);

            let records_the_refusal = || {
                captured.spans().iter().any(|span| {
                    span.name == "agent.stream"
                        && matches!(
                            &span.status,
                            opentelemetry::trace::Status::Error { description }
                                if description.starts_with("every lane of chat")
                        )
                })
            };
            for _ in 0..10_000 {
                if records_the_refusal() {
                    break;
                }
                tokio::task::yield_now().await;
            }
            assert!(
                records_the_refusal(),
                "no agent.stream span records the refusal"
            );
            state.runtime.drain(Duration::ZERO).await;
        }

        #[tokio::test]
        async fn a_runtime_shutting_down_refuses_with_503() {
            let state = state_over(vec![config("solo")], |_, run| pending(run));
            state.runtime.drain(Duration::ZERO).await;

            let (status, message, kind) = refusal(send(&state, chat(None, true)).await).await;
            assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
            assert_eq!(message, "Server is shutting down");
            assert_eq!(kind, "service_unavailable");
        }

        /// A journal store that refuses every append the given check picks,
        /// as a store that is down does.
        struct RefusingJournalStore {
            inner: InMemoryJournalStore,
            refuses: fn(&SessionEventPayload) -> bool,
            refusal: SessionStoreError,
        }

        #[async_trait::async_trait]
        impl JournalStore for RefusingJournalStore {
            async fn append(
                &self,
                session: &SessionId,
                expected: Option<SequenceNumber>,
                id: SessionEventId,
                run_id: Option<RunId>,
                at: aura_events::Timestamp,
                payload: SessionEventPayload,
            ) -> Result<Arc<SessionEvent>, SessionStoreError> {
                if (self.refuses)(&payload) {
                    return Err(self.refusal.clone());
                }
                self.inner
                    .append(session, expected, id, run_id, at, payload)
                    .await
            }

            async fn read(
                &self,
                session: &SessionId,
                from: SequenceNumber,
                to: SequenceNumber,
                limit: usize,
            ) -> Result<Vec<JournalEntry>, SessionStoreError> {
                self.inner.read(session, from, to, limit).await
            }

            async fn latest(
                &self,
                session: &SessionId,
            ) -> Result<Option<SequenceNumber>, SessionStoreError> {
                self.inner.latest(session).await
            }
        }

        /// A state whose runtime serves chat completions over a journal
        /// store that refuses every append the given check picks, with a
        /// refusal a later try can get through.
        fn state_refusing(refuses: fn(&SessionEventPayload) -> bool) -> Arc<AppState> {
            state_refusing_with(
                refuses,
                SessionStoreError::Recoverable(StoreFault::new(std::io::Error::other(
                    "the store is down",
                ))),
            )
        }

        /// A state whose runtime serves chat completions over a journal
        /// store that refuses every append the given check picks with the
        /// given refusal. Each run's agent never answers.
        fn state_refusing_with(
            refuses: fn(&SessionEventPayload) -> bool,
            refusal: SessionStoreError,
        ) -> Arc<AppState> {
            state_refusing_with_agents(refuses, refusal, |_, run| pending(run))
        }

        /// A state whose runtime serves chat completions over a journal
        /// store that refuses every append the given check picks with the
        /// given refusal. Each run gets the agent that `agents` returns.
        fn state_refusing_with_agents<F>(
            refuses: fn(&SessionEventPayload) -> bool,
            refusal: SessionStoreError,
            agents: F,
        ) -> Arc<AppState>
        where
            F: Fn(&aura_config::Config, RunId) -> Result<AgentForRun, aura::BuilderError>
                + Send
                + Sync
                + 'static,
        {
            let mut state = AppState::for_tests(vec![config("solo")]);
            state.runtime = Arc::new(AgentRuntime::over_agents(
                Arc::clone(&state.configs),
                state.default_agent.clone(),
                RuntimeStores {
                    journals: Arc::new(RefusingJournalStore {
                        inner: InMemoryJournalStore::new(),
                        refuses,
                        refusal,
                    }),
                    ..RuntimeStores::in_memory()
                },
                agents,
            ));
            state.runtime_chat_completions = true;
            Arc::new(state)
        }

        /// An agent for `run` that says `Hel`, then `lo`, and bills 30 prompt
        /// and 8 completion tokens.
        fn saying_hello(run: RunId) -> Result<AgentForRun, aura::BuilderError> {
            let agent = MockAgent::scripted(vec![
                Step::item(items::text("Hel")),
                Step::item(items::text("lo")),
                Step::item(Ok(aura::StreamItem::TurnUsage(
                    rig::completion::Usage {
                        input_tokens: 30,
                        output_tokens: 8,
                        total_tokens: 38,
                    },
                    None,
                ))),
            ])
            .for_run(run)
            .with_run_context();
            Ok(AgentForRun {
                agent: Arc::new(agent),
                attribution: EmittingAgent::single_agent(),
            })
        }

        /// An agent for `run` whose preparation fails.
        fn failing_to_prepare(_run: RunId) -> Result<AgentForRun, aura::BuilderError> {
            Err(aura::BuilderError::AgentError("no provider".to_owned()))
        }

        fn run_failed(payload: &SessionEventPayload) -> bool {
            matches!(
                payload,
                SessionEventPayload::Lifecycle(LifecycleEvent::Failed { .. })
            )
        }

        fn run_ending(payload: &SessionEventPayload) -> bool {
            matches!(payload, SessionEventPayload::Lifecycle(lifecycle) if lifecycle.ends_run())
        }

        fn observer_detached(payload: &SessionEventPayload) -> bool {
            matches!(
                payload,
                SessionEventPayload::Lifecycle(LifecycleEvent::ObserverDetached { .. })
            )
        }

        /// Whether the given payload is the second text [`saying_hello`]
        /// says.
        fn second_text(payload: &SessionEventPayload) -> bool {
            matches!(
                payload,
                SessionEventPayload::Agent(aura_events::agent::AgentEvent {
                    payload: aura_events::agent::AgentEventPayload::TextDelta { content },
                    ..
                }) if content == "lo"
            )
        }

        /// Whether the given payload is a run's closing `Usage` reading.
        fn usage_reading(payload: &SessionEventPayload) -> bool {
            matches!(
                payload,
                SessionEventPayload::Agent(aura_events::agent::AgentEvent {
                    payload: aura_events::agent::AgentEventPayload::Usage { .. },
                    ..
                })
            )
        }

        fn recoverable() -> SessionStoreError {
            SessionStoreError::Recoverable(StoreFault::new(std::io::Error::other(
                "the store is down",
            )))
        }

        fn request_failed() -> SessionStoreError {
            SessionStoreError::Request {
                reason: "the store is down".to_owned(),
            }
        }

        /// The text the chunks of a streamed body carry.
        fn streamed_content(body: &str) -> String {
            let (events, _) = aura_test_utils::sse::parse_sse_stream(body);
            events
                .iter()
                .filter(|event| event.event_type.is_none())
                .filter_map(|event| serde_json::from_str::<Value>(&event.data).ok())
                .filter_map(|json| {
                    json["choices"][0]["delta"]["content"]
                        .as_str()
                        .map(str::to_owned)
                })
                .collect()
        }

        /// The text of the chunk that names the session store, which a
        /// streamed body sends in place of the rest of the answer.
        const STORE_CHUNK: &str = "The run stopped because the session store is not taking writes.";

        /// When the session store refuses a chat run's `Accepted`, the
        /// request gets a 503, streaming or not. The message tells the
        /// client to try again without naming the store's error, and no
        /// stream headers go out.
        #[tokio::test]
        async fn a_store_that_refuses_the_runs_accepted_is_503() {
            for stream in [true, false] {
                let state = state_refusing(|payload| {
                    matches!(
                        payload,
                        SessionEventPayload::Lifecycle(LifecycleEvent::Accepted { .. })
                    )
                });

                let response = send(&state, chat(None, stream)).await;
                assert!(
                    response.headers().get("x-chat-session-id").is_none(),
                    "stream={stream}"
                );
                let (status, message, kind) = refusal(response).await;
                assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE, "stream={stream}");
                assert_eq!(kind, "service_unavailable", "stream={stream}");
                assert_eq!(
                    message, "The session store is not taking writes right now; try again later",
                    "stream={stream}"
                );
                state.runtime.drain(Duration::ZERO).await;
            }
        }

        /// When the session store refuses a chat run's `Accepted` with a
        /// refusal no later try can get through, the request gets a 500 that
        /// does not name the store's error, streaming or not.
        #[tokio::test]
        async fn a_store_that_refuses_the_runs_accepted_for_good_is_500() {
            for stream in [true, false] {
                let state = state_refusing_with(
                    |payload| {
                        matches!(
                            payload,
                            SessionEventPayload::Lifecycle(LifecycleEvent::Accepted { .. })
                        )
                    },
                    SessionStoreError::Request {
                        reason: "the store is down".to_owned(),
                    },
                );

                let (status, message, kind) = refusal(send(&state, chat(None, stream)).await).await;
                assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR, "stream={stream}");
                assert_eq!(kind, "internal_error", "stream={stream}");
                assert_eq!(message, "The session store failed", "stream={stream}");
                state.runtime.drain(Duration::ZERO).await;
            }
        }

        /// A run whose preparation fails ends `Failed` before `Started`.
        /// While the store refuses that ending for now, the start answers
        /// from the run's emitted ending: a 500 with the run's own error,
        /// not the store's 503, streaming or not.
        #[tokio::test]
        async fn a_run_that_fails_while_the_store_refuses_its_ending_is_500_with_its_error() {
            for stream in [true, false] {
                let state = state_refusing_with_agents(run_failed, recoverable(), |_, run| {
                    failing_to_prepare(run)
                });

                let (status, message, kind) =
                    refusal(in_time(send(&state, chat(None, stream))).await).await;
                assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR, "stream={stream}");
                assert_eq!(kind, "internal_error", "stream={stream}");
                assert!(
                    message.starts_with("the run failed before it started: ")
                        && message.contains("no provider"),
                    "stream={stream}: {message}"
                );
                state.runtime.drain(Duration::ZERO).await;
            }
        }

        /// A run whose preparation fails, and whose `Failed` ending the store
        /// refuses for good, ends before `Started` with its ending
        /// unavailable. The request gets the 503 a request whose run's
        /// ending is unavailable after `Started` gets, streaming or not.
        #[tokio::test]
        async fn an_ending_refused_for_good_before_the_start_is_503() {
            for stream in [true, false] {
                let state = state_refusing_with_agents(run_failed, request_failed(), |_, run| {
                    failing_to_prepare(run)
                });

                let (status, message, kind) =
                    refusal(in_time(send(&state, chat(None, stream))).await).await;
                assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE, "stream={stream}");
                assert_eq!(kind, "service_unavailable", "stream={stream}");
                assert_eq!(
                    message,
                    super::super::ENDING_UNAVAILABLE_MESSAGE,
                    "stream={stream}"
                );
                state.runtime.drain(Duration::ZERO).await;
            }
        }

        /// A start that reads its run while the store refuses the run's
        /// ending for good, before `Started`, with its reader attached
        /// before the run, is answered with its ending unavailable, with
        /// that refusal, though the ending stays owed.
        #[tokio::test]
        async fn a_start_reading_a_run_whose_ending_is_refused_for_good_answers_its_ending_unavailable()
         {
            let state = state_refusing_with_agents(run_failed, request_failed(), |_, run| {
                failing_to_prepare(run)
            });
            let s1 = SessionId::new("s1").unwrap();
            let reader = state
                .runtime
                .attach(&s1, Attach::collecting())
                .await
                .expect("the reader attaches");
            let run = state
                .runtime
                .start(StartRun {
                    target: RunTarget::Session(s1.clone()),
                    ..StartRun::new("q")
                })
                .await
                .expect("the run starts");
            let mut followed_run = state.runtime.follow_run(&run, reader);

            let answer = tokio::time::timeout(
                Duration::from_secs(10),
                super::super::read_to_started(&mut followed_run, run),
            )
            .await
            .expect("the start is answered");

            match answer {
                Err(super::super::StartChatError::EndingUnavailable { refusal }) => {
                    assert_eq!(refusal, request_failed());
                }
                other => panic!("not answered as an ending the store refused: {other:?}"),
            }
        }

        /// When the session store refuses a chat run's `Started`, the run
        /// does not start, and the request gets a 503 when a later try can
        /// land the refusal and a 500 when none can, streaming or not,
        /// rather than a failure before the start.
        #[tokio::test]
        async fn a_store_that_refuses_the_runs_started_is_503_or_500() {
            let cases = [
                (
                    recoverable(),
                    StatusCode::SERVICE_UNAVAILABLE,
                    "service_unavailable",
                    "The session store is not taking writes right now; try again later",
                ),
                (
                    request_failed(),
                    StatusCode::INTERNAL_SERVER_ERROR,
                    "internal_error",
                    "The session store failed",
                ),
            ];
            for (store_refusal, expected_status, expected_kind, expected_message) in cases {
                for stream in [true, false] {
                    let state = state_refusing_with(
                        |payload| {
                            matches!(
                                payload,
                                SessionEventPayload::Lifecycle(LifecycleEvent::Started { .. })
                            )
                        },
                        store_refusal.clone(),
                    );

                    let response = in_time(send(&state, chat(None, stream))).await;
                    let case = format!("{store_refusal} stream={stream}");
                    assert!(
                        response.headers().get("x-chat-session-id").is_none(),
                        "{case}"
                    );
                    let (status, message, kind) = refusal(response).await;
                    assert_eq!(status, expected_status, "{case}");
                    assert_eq!(kind, expected_kind, "{case}");
                    assert_eq!(message, expected_message, "{case}");
                    state.runtime.drain(Duration::ZERO).await;
                }
            }
        }

        /// A run that meets a refused detach while it waits to start does
        /// not start, and the start answers with that refusal: a 503 when a
        /// later try can land it.
        #[tokio::test]
        async fn a_refusal_met_while_the_run_waits_to_start_is_503() {
            let state = state_refusing_with(observer_detached, recoverable());
            let s1 = SessionId::new("s1").unwrap();
            let reading = state
                .runtime
                .attach(&s1, Attach::collecting())
                .await
                .expect("the reader attaches");
            let leaving = state
                .runtime
                .attach(&s1, Attach::collecting())
                .await
                .expect("the leaving observer attaches");
            // Its detach is refused, and tried again until the store takes
            // it, so the run waits behind it.
            drop(leaving);
            let run = state
                .runtime
                .start(StartRun {
                    target: RunTarget::Session(s1),
                    ..StartRun::new("q")
                })
                .await
                .expect("the run starts");
            let mut followed_run = state.runtime.follow_run(&run, reading);

            let refused = tokio::time::timeout(
                Duration::from_secs(10),
                super::super::read_to_started(&mut followed_run, run),
            )
            .await
            .expect("the start is answered")
            .expect_err("the run does not start");

            assert!(
                matches!(
                    &refused,
                    super::super::StartChatError::StoreRefusedStart { refusal: Some(refusal) }
                        if refusal.can_land_later()
                ),
                "{refused:?}"
            );
            let (status, message, kind) = refusal(refused.into_http_response()).await;
            assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
            assert_eq!(kind, "service_unavailable");
            assert_eq!(
                message,
                "The session store is not taking writes right now; try again later"
            );
            drop(followed_run);
            state.runtime.drain(Duration::ZERO).await;
        }

        /// While the store refuses a run's ending for now, both bodies answer
        /// from the run's emitted ending: the non-streaming response is a 200
        /// with the run's content and the usage its ending carries, and the
        /// streaming body ends with the run's last chunk and `[DONE]`.
        #[tokio::test]
        async fn an_ending_the_store_refuses_for_now_is_answered_from_the_run() {
            for stream in [true, false] {
                let state = state_refusing_with_agents(run_ending, recoverable(), |_, run| {
                    saying_hello(run)
                });

                let response = in_time(send(&state, chat(None, stream))).await;
                assert_eq!(response.status(), StatusCode::OK, "stream={stream}");
                let body = in_time(body_text(response)).await;
                if stream {
                    assert_eq!(streamed_content(&body), "Hello", "{body}");
                    assert!(body.contains("\"finish_reason\":\"stop\""), "{body}");
                    assert!(body.ends_with("data: [DONE]\n\n"), "{body}");
                    assert!(!body.contains(STORE_CHUNK), "{body}");
                } else {
                    let body: Value = serde_json::from_str(&body).expect("JSON");
                    assert_eq!(body["choices"][0]["message"]["content"], "Hello");
                    assert_eq!(
                        body["usage"],
                        json!({ "prompt_tokens": 30, "completion_tokens": 8, "total_tokens": 38 }),
                        "{body}"
                    );
                }
                state.runtime.drain(Duration::ZERO).await;
            }
        }

        /// The store refuses a run's output after its `Started` is recorded.
        /// The start answers, so a streaming request gets its 200, the output
        /// recorded before the refusal, and then the chunk that names the
        /// store. A non-streaming request gets the body's answer to the
        /// refusal: a 503 when a later try can land it, and a 500 when none
        /// can.
        #[tokio::test]
        async fn a_run_whose_output_is_refused_after_its_start_is_answered_by_its_body() {
            let cases = [
                (
                    recoverable(),
                    StatusCode::SERVICE_UNAVAILABLE,
                    "The session store is not taking writes, so this run stopped before it finished",
                ),
                (
                    request_failed(),
                    StatusCode::INTERNAL_SERVER_ERROR,
                    "The session store failed",
                ),
            ];
            for (store_refusal, expected_status, expected_message) in cases {
                for stream in [true, false] {
                    let state =
                        state_refusing_with_agents(second_text, store_refusal.clone(), |_, run| {
                            saying_hello(run)
                        });

                    let response = in_time(send(&state, chat(None, stream))).await;
                    let case = format!("{store_refusal} stream={stream}");
                    if stream {
                        assert_eq!(response.status(), StatusCode::OK, "{case}");
                        let body = in_time(body_text(response)).await;
                        assert_eq!(
                            streamed_content(&body),
                            format!("Hel{STORE_CHUNK}"),
                            "{case}: {body}"
                        );
                        assert!(body.ends_with("data: [DONE]\n\n"), "{case}: {body}");
                    } else {
                        let (status, message, _) = refusal(response).await;
                        assert_eq!(status, expected_status, "{case}");
                        assert_eq!(message, expected_message, "{case}");
                    }
                    state.runtime.drain(Duration::ZERO).await;
                }
            }
        }

        /// A run whose ending the store gives up because the journal is
        /// fenced (two writers detected) ends a streaming body with the
        /// chunk that names the store, and a non-streaming request with a
        /// 500.
        #[tokio::test]
        async fn an_ending_given_up_after_the_start_is_the_store_chunk_or_500() {
            let fenced = SessionStoreError::Conflict {
                expected: None,
                actual: None,
            };
            for stream in [true, false] {
                let state = state_refusing_with_agents(run_ending, fenced.clone(), |_, run| {
                    saying_hello(run)
                });

                let response = in_time(send(&state, chat(None, stream))).await;
                if stream {
                    assert_eq!(response.status(), StatusCode::OK);
                    let body = in_time(body_text(response)).await;
                    assert_eq!(streamed_content(&body), format!("Hello{STORE_CHUNK}"));
                    assert!(body.ends_with("data: [DONE]\n\n"), "{body}");
                } else {
                    let (status, message, kind) = refusal(response).await;
                    assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR);
                    assert_eq!(kind, "internal_error");
                    assert_eq!(
                        message,
                        "The session store could not record the run's ending"
                    );
                }
                state.runtime.drain(Duration::ZERO).await;
            }
        }

        /// A run's closing reading or terminal event that the store refuses
        /// for good leaves the run's ending unavailable: a streaming body
        /// ends with the chunk that names the store after the answer, and a
        /// non-streaming request gets a 503.
        #[tokio::test]
        async fn an_ending_refused_for_good_after_the_start_is_the_store_chunk_or_503() {
            let refused_writes: [fn(&SessionEventPayload) -> bool; 2] = [usage_reading, run_ending];
            for refused in refused_writes {
                for stream in [true, false] {
                    let state = state_refusing_with_agents(refused, request_failed(), |_, run| {
                        saying_hello(run)
                    });

                    let response = in_time(send(&state, chat(None, stream))).await;
                    if stream {
                        assert_eq!(response.status(), StatusCode::OK);
                        let body = in_time(body_text(response)).await;
                        assert_eq!(streamed_content(&body), format!("Hello{STORE_CHUNK}"));
                        assert!(body.ends_with("data: [DONE]\n\n"), "{body}");
                    } else {
                        let (status, message, kind) = refusal(response).await;
                        assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
                        assert_eq!(kind, "service_unavailable");
                        assert_eq!(message, super::super::ENDING_UNAVAILABLE_MESSAGE);
                    }
                    state.runtime.drain(Duration::ZERO).await;
                }
            }
        }

        /// The run fails before its `Started` event, so the request is
        /// refused before any stream headers go out.
        #[tokio::test]
        async fn an_agent_that_fails_to_prepare_is_500_before_any_header() {
            let state = state_over(vec![config("solo")], |_, _| {
                Err(aura::BuilderError::AgentError("no provider".to_owned()))
            });
            let response = send(&state, chat(None, true)).await;
            assert!(response.headers().get("x-chat-session-id").is_none());
            assert_eq!(
                response.headers()["content-type"],
                "application/json",
                "an error envelope, not a stream"
            );
            let (status, message, kind) = refusal(response).await;
            assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR);
            assert!(
                message.starts_with("the run failed before it started: ")
                    && message.contains("no provider"),
                "{message}"
            );
            assert_eq!(kind, "internal_error");
        }

        /// The runtime records a run on its span only after the agent is
        /// prepared. When preparing fails, the handler records the refusal
        /// on the span itself.
        #[cfg(feature = "otel")]
        #[tokio::test]
        async fn a_run_that_never_starts_ends_its_span_with_an_error() {
            let captured = aura::test_span_capture::CapturedSpans::default();
            let _subscriber = captured.install();
            // With only one dispatcher registered, tracing caches each
            // callsite's interest from the first thread to reach it. That may
            // be another test's thread, which has no subscriber. Registering
            // a second dispatcher makes every callsite also check this
            // thread's subscriber.
            let _second = tracing::Dispatch::new(tracing::subscriber::NoSubscriber::default());
            let state = state_over(vec![config("solo")], |_, _| {
                Err(aura::BuilderError::AgentError("no provider".to_owned()))
            });
            let response = send(&state, chat(None, true)).await;
            assert_eq!(response.status(), StatusCode::INTERNAL_SERVER_ERROR);

            for _ in 0..10_000 {
                if captured.contains("agent.stream") {
                    break;
                }
                tokio::task::yield_now().await;
            }
            let spans = captured.spans();
            let span = spans
                .iter()
                .find(|span| span.name == "agent.stream")
                .expect("the run's span closed");
            let opentelemetry::trace::Status::Error { description } = &span.status else {
                panic!("the span ends in an error: {:?}", span.status);
            };
            assert!(description.contains("no provider"), "{description}");
            assert!(
                span.attributes
                    .iter()
                    .any(|kv| kv.key.as_str() == "run.id" && !kv.value.as_str().is_empty()),
                "the span names the run: {:?}",
                span.attributes
            );
        }

        /// A run cancelled before `Started` records the ending its cancel
        /// stands for, and a start refused because the runtime is shutting
        /// down records a shutdown's ending. So a shutdown is not an error on
        /// the span, as it is not on the request-bound path. Any other
        /// refusal is an error.
        #[cfg(feature = "otel")]
        #[test]
        fn a_refusal_records_what_its_cancel_means_on_the_span() {
            use super::super::StartChatError;
            use aura::runtime::StartError;
            use aura_events::run::CancelCause;
            use opentelemetry::trace::Status;

            fn recorded(refused: StartChatError) -> (Status, Option<String>) {
                let captured = aura::test_span_capture::CapturedSpans::default();
                let _subscriber = captured.install();
                // See `a_run_that_never_starts_ends_its_span_with_an_error`.
                let _second = tracing::Dispatch::new(tracing::subscriber::NoSubscriber::default());
                let span = tracing::info_span!("agent.stream", run.id = tracing::field::Empty);
                super::super::record_refusal(&span, &refused);
                drop(span);
                let spans = captured.spans();
                let span = spans
                    .iter()
                    .find(|span| span.name == "agent.stream")
                    .expect("the span closed");
                let termination = span
                    .attributes
                    .iter()
                    .find(|kv| kv.key.as_str() == "stream.termination")
                    .map(|kv| kv.value.as_str().into_owned());
                (span.status.clone(), termination)
            }

            let (status, termination) = recorded(StartChatError::CancelledBeforeStart {
                cause: CancelCause::Shutdown,
                reason: None,
            });
            assert_eq!(status, Status::Unset, "a shutdown is not an error");
            assert_eq!(termination.as_deref(), Some("shutdown"));

            let (status, termination) = recorded(StartChatError::Start(StartError::ShuttingDown));
            assert_eq!(
                status,
                Status::Unset,
                "a shutdown's refusal is not an error"
            );
            assert_eq!(termination.as_deref(), Some("shutdown"));

            let (status, termination) = recorded(StartChatError::FailedBeforeStart {
                error: "no provider".to_owned(),
            });
            let Status::Error { description } = status else {
                panic!("a failure is an error: {status:?}");
            };
            assert!(description.contains("no provider"), "{description}");
            assert_eq!(termination, None);
        }

        /// Each turn's stream carries only its own run, and the second turn
        /// does not replay the first. Once the first turn's run has ended
        /// and its claim has gone at its detach's turn, the second turn
        /// takes the same lane.
        #[tokio::test]
        async fn a_second_turn_on_a_session_streams_only_its_own_run() {
            let state = answering();

            let first = send(&state, chat(None, true)).await;
            assert_eq!(first.status(), StatusCode::OK);
            assert_eq!(first.headers()["x-chat-session-id"], SESSION);
            assert_eq!(first.headers()["content-type"], "text/event-stream");
            let first = body_text(first).await;
            running(&state, 0).await;
            claim_gone(&state, &lane(0).session_id()).await;

            let second = send(&state, chat(None, true)).await;
            assert_eq!(second.status(), StatusCode::OK);
            let second = body_text(second).await;

            assert!(
                first.contains("answer 1") && !first.contains("answer 2"),
                "{first}"
            );
            assert!(
                second.contains("answer 2") && !second.contains("answer 1"),
                "{second}"
            );
            for body in [&first, &second] {
                assert_eq!(body.matches("data: [DONE]").count(), 1, "{body}");
            }
            let lanes = runs_on_the_chat(&state)
                .await
                .iter()
                .map(|run| run.lane().map(|lane| lane.number().get()))
                .collect::<Vec<_>>();
            assert_eq!(lanes, [Some(0), Some(0)]);
        }

        /// A start on one named session is 409 when the session has a live
        /// run or another client holds its claim, each with its own message.
        /// A chat request starts on a conversation and never gets either,
        /// so the mapping is checked directly.
        #[tokio::test]
        async fn a_busy_named_session_is_409() {
            use super::super::StartChatError;
            use aura::runtime::StartError;
            use aura_events::run::ObserverId;

            let run = RunId::mint();
            let (status, message, kind) =
                refusal(StartChatError::Start(StartError::RunInProgress(run)).into_http_response())
                    .await;
            assert_eq!(status, StatusCode::CONFLICT);
            assert_eq!(
                message,
                format!(
                    "the session is already running {run}; wait for it or use another chat_session_id"
                )
            );
            assert_eq!(kind, "session_busy");

            let by = ObserverId::new("obs_1").expect("an observer id");
            let (status, message, kind) = refusal(
                StartChatError::Start(StartError::AlreadyClaimed { by }).into_http_response(),
            )
            .await;
            assert_eq!(status, StatusCode::CONFLICT);
            assert_eq!(
                message,
                "another client holds this session (observer obs_1); wait for it or use another chat_session_id"
            );
            assert_eq!(kind, "session_busy");
        }

        /// A cancel before `Started` is 503 for a shutdown and 500 otherwise.
        /// The 500 message names the cause by its wire tag and includes the
        /// cancel's reason.
        #[tokio::test]
        async fn a_cancel_before_the_start_maps_by_its_cause() {
            let shutdown = super::super::StartChatError::CancelledBeforeStart {
                cause: aura_events::run::CancelCause::Shutdown,
                reason: None,
            };
            assert_eq!(
                shutdown.into_http_response().status(),
                StatusCode::SERVICE_UNAVAILABLE
            );

            let external = super::super::StartChatError::CancelledBeforeStart {
                cause: aura_events::run::CancelCause::External,
                reason: Some("first chunk timeout".to_owned()),
            };
            let (status, message, kind) = refusal(external.into_http_response()).await;
            assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR);
            assert_eq!(
                message,
                "the run was cancelled before it started: external (first chunk timeout)"
            );
            assert_eq!(kind, "internal_error");
        }

        #[tokio::test]
        async fn a_non_streaming_request_answers_with_the_runs_content() {
            let state = answering();
            let response = send(&state, chat(None, false)).await;
            assert_eq!(response.status(), StatusCode::OK);
            let body: Value = serde_json::from_str(&body_text(response).await).expect("JSON");
            assert_eq!(body["object"], "chat.completion");
            assert_eq!(body["choices"][0]["message"]["content"], "answer 1");
            assert_eq!(body["choices"][0]["finish_reason"], "stop");
            assert_eq!(body["metadata"]["chat_session_id"], SESSION);
            assert_eq!(body["model"], "openai/gpt-4o");
        }

        /// The parity suite builds both paths from one `StreamConfig`, so
        /// this is what checks that the handler builds its config from the
        /// server's settings: the provider's error text reaches the client
        /// only with `debug_provider_errors` on.
        #[tokio::test]
        async fn a_provider_error_shows_its_detail_only_with_debug_provider_errors() {
            const DETAIL: &str = "upstream returned 502 Bad Gateway";
            for stream in [true, false] {
                for debug in [true, false] {
                    let mut state = runtime_state(vec![config("solo")], |_, run| {
                        let agent = MockAgent::scripted(vec![
                            Step::item(items::text("Partial")),
                            Step::item(Err(DETAIL.into())),
                        ])
                        .for_run(run)
                        .with_run_context();
                        Ok(AgentForRun {
                            agent: Arc::new(agent),
                            attribution: EmittingAgent::single_agent(),
                        })
                    });
                    state.debug_provider_errors = debug;
                    let state = Arc::new(state);

                    let body = body_text(send(&state, chat(None, stream)).await).await;
                    let case = format!("stream={stream} debug={debug}: {body}");
                    if debug {
                        assert!(
                            body.contains(&format!("returned an error: {DETAIL}")),
                            "{case}"
                        );
                    } else {
                        assert!(
                            body.contains(
                                "returned an error and the request could not be completed"
                            ),
                            "{case}"
                        );
                        assert!(!body.contains(DETAIL), "{case}");
                    }
                }
            }
        }

        /// A non-streaming client sees nothing until the run ends, so a
        /// proxy's idle timeout can drop it partway through. The run goes
        /// on without it, and the client's resend runs beside it on the
        /// chat's next lane.
        #[tokio::test]
        async fn a_non_streaming_client_that_leaves_does_not_stop_the_run() {
            let gate = Arc::new(tokio::sync::Semaphore::new(0));
            let gate_for_run = Arc::clone(&gate);
            let state = state_over(vec![config("solo")], move |_, run| {
                gated(&gate_for_run, run, "late answer")
            });

            let mut request = Box::pin(send(&state, chat(None, false)));
            tokio::select! {
                _ = &mut request => panic!("the request answered before the run was released"),
                () = running(&state, 1) => {}
            }
            // The client leaves.
            drop(request);

            let mut resent = Box::pin(send(&state, chat(None, false)));
            tokio::select! {
                _ = &mut resent => panic!("the resend answered before its run was released"),
                () = running(&state, 2) => {}
            }
            gate.add_permits(2);
            let resent = resent.await;
            assert_eq!(resent.status(), StatusCode::OK);
            let body: Value = serde_json::from_str(&body_text(resent).await).expect("JSON");
            assert_eq!(body["choices"][0]["message"]["content"], "late answer");

            let ended = tokio::time::timeout(Duration::from_secs(5), async {
                loop {
                    let runs = runs_on_the_chat(&state).await;
                    if runs.iter().all(|facts| facts.run().status.is_terminal()) {
                        return runs
                            .iter()
                            .map(|facts| facts.run().status)
                            .collect::<Vec<_>>();
                    }
                    tokio::time::sleep(Duration::from_millis(5)).await;
                }
            })
            .await
            .expect("both runs end");
            assert_eq!(ended, [RunStatus::Finished, RunStatus::Finished]);
        }

        /// A non-streaming response whose collection stops at a gap, before
        /// the run's ending, reports the usage in the run's facts so far.
        /// The journal store keeps only a session's newest 16 events. The
        /// run records its usage, then sends more events than the live
        /// buffer holds while the response is not being read, and then
        /// waits forever.
        #[tokio::test(start_paused = true)]
        async fn a_non_streaming_response_cut_short_by_a_gap_reports_the_runs_usage_so_far() {
            const BURST: usize = aura::journal::LIVE_CAPACITY + 32;
            let gate = Arc::new(tokio::sync::Semaphore::new(0));
            let gate_for_run = Arc::clone(&gate);
            let mut state = AppState::for_tests(vec![config("solo")]);
            state.runtime = Arc::new(AgentRuntime::over_agents(
                Arc::clone(&state.configs),
                state.default_agent.clone(),
                RuntimeStores {
                    journals: Arc::new(InMemoryJournalStore::with_bounds(16, 16)),
                    ..RuntimeStores::in_memory()
                },
                move |_, run| {
                    let gate = Arc::clone(&gate_for_run);
                    let mut steps = vec![
                        Step::effect(move |_| {
                            let gate = Arc::clone(&gate);
                            async move { gate.acquire().await.expect("the gate stays open").forget() }
                        }),
                        Step::item(Ok(aura::StreamItem::TurnUsage(
                            rig::completion::Usage {
                                input_tokens: 30,
                                output_tokens: 8,
                                total_tokens: 38,
                            },
                            None,
                        ))),
                    ];
                    steps.extend((0..BURST).map(|_| Step::item(items::text("x"))));
                    steps.push(Step::effect(|_| std::future::pending::<()>()));
                    Ok(AgentForRun {
                        agent: Arc::new(MockAgent::scripted(steps).for_run(run).with_run_context()),
                        attribution: EmittingAgent::single_agent(),
                    })
                },
            ));
            state.runtime_chat_completions = true;
            let state = Arc::new(state);

            let mut request = Box::pin(send(&state, chat(None, false)));
            // Poll the request until its response is waiting on the run and
            // the run is waiting at the gate.
            tokio::select! {
                _ = &mut request => panic!("the request answered before the run was released"),
                () = async {
                    running(&state, 1).await;
                    tokio::time::sleep(Duration::from_millis(100)).await;
                } => {}
            }
            let run = runs_on_the_chat(&state).await[0].run().run_id;
            let opened_at = state
                .runtime
                .facts(&run)
                .expect("the run has facts")
                .run()
                .latest_event
                .seq
                .get();

            // Open the gate. The request is not polled while the run sends
            // its usage and the burst, so its subscription falls behind the
            // live buffer.
            gate.add_permits(1);
            tokio::time::timeout(Duration::from_secs(60), async {
                loop {
                    let newest = state
                        .runtime
                        .facts(&run)
                        .map_or(0, |facts| facts.run().latest_event.seq.get());
                    if newest > opened_at + BURST as u64 {
                        return;
                    }
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
            })
            .await
            .expect("the run sends the burst");

            let response = request.await;
            assert_eq!(response.status(), StatusCode::OK);
            let body: Value = serde_json::from_str(&body_text(response).await).expect("JSON");
            assert_eq!(
                body["usage"],
                json!({ "prompt_tokens": 30, "completion_tokens": 8, "total_tokens": 38 }),
                "{body}"
            );
            assert!(
                state
                    .runtime
                    .facts(&run)
                    .is_some_and(|facts| !facts.run().status.is_terminal()),
                "the run had not ended"
            );
            state.runtime.drain(Duration::ZERO).await;
        }
    }
}

/// What a runtime chat completion's error says of the start of its run.
#[cfg(test)]
mod start_admission_tests {
    use super::*;

    fn refusal() -> SessionStoreError {
        SessionStoreError::Request {
            reason: "refused".to_owned(),
        }
    }

    fn is_admitted(error: &ChatError) -> bool {
        matches!(error.start_admission(None), StartAdmission::Admitted)
    }

    fn refused_as(error: &ChatError) -> Option<StartRefusalReason> {
        match error.start_admission(None) {
            StartAdmission::Refused(refused) => Some(refused.reason),
            StartAdmission::Admitted => None,
        }
    }

    /// A start that failed once its run's `Accepted` had landed was
    /// admitted: an attach refused after it, and every way the run can end
    /// before `Started`.
    #[test]
    fn a_start_that_failed_after_its_accepted_landed_was_admitted() {
        for error in [
            ChatError::Start(StartChatError::Start(StartError::FailedAfterAccepted {
                run: aura::RunId::mint(),
                failure: FailureAfterAccepted::AttachRefused(AttachError::Store(refusal())),
            })),
            ChatError::Start(StartChatError::StoreRefusedStart {
                refusal: Some(refusal()),
            }),
            ChatError::Start(StartChatError::EndingUnavailable { refusal: refusal() }),
            ChatError::Start(StartChatError::CancelledBeforeStart {
                cause: CancelCause::External,
                reason: None,
            }),
            ChatError::Start(StartChatError::FailedBeforeStart {
                error: "failed".to_owned(),
            }),
            ChatError::Start(StartChatError::EndedBeforeStart),
            ChatError::StoreRefused(StoreRefusedRun::EndingGivenUp),
        ] {
            assert!(is_admitted(&error), "{error}");
        }
    }

    /// A start refused before its run was admitted says why.
    #[test]
    fn a_start_refused_before_admission_says_why() {
        for (error, reason) in [
            (
                ChatError::Prepare(PrepareError::NotFound("nobody".to_owned())),
                StartRefusalReason::AgentNotFound,
            ),
            (
                ChatError::Prepare(PrepareError::BadRequest("bad".to_owned())),
                StartRefusalReason::InvalidRequest,
            ),
            (
                ChatError::Start(StartChatError::Start(StartError::ShuttingDown)),
                StartRefusalReason::ShuttingDown,
            ),
            (
                ChatError::Start(StartChatError::Start(StartError::Store(refusal()))),
                StartRefusalReason::StoreUnavailable,
            ),
        ] {
            assert_eq!(refused_as(&error), Some(reason), "{error}");
        }
    }
}
