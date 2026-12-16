//! The runtime's own HTTP routes: list and read sessions and runs, read a
//! session's or a run's events, start a run with no client attached, cancel
//! a run, and follow what the runtime tells an operator.
//!
//! Each handler parses its request, calls the [`AgentRuntime`], and maps the
//! answer to a status and a body. What needs deciding is decided in the
//! runtime, so a handler holds no state of its own. Errors use the OpenAI
//! error envelope, as the other routes do.
//!
//! The routes exist only on a server started with `AURA_RUNTIME_API` on
//! (see `server::routes`).
//!
//! [`AgentRuntime`]: aura::runtime::AgentRuntime

mod events;
mod listing_streams;
mod runtime_stream;
mod webhook_follower;
mod wire;

pub(crate) use webhook_follower::ServerRunWebhooks;

#[cfg(test)]
mod tests;

use std::future::Future;
use std::ops::ControlFlow;
use std::sync::Arc;
use std::time::Duration;

use aura::claim_token_from_headers;
use aura::journal::{Cursor, JournalItem, JournalSubscription};
use aura::runtime::{
    AcceptedStart, AttachError, Caller, EarlierMessage, RunHistory, RunQuery, RunSnapshot,
    RunTarget, SessionQuery, StartError, StartRefusalReason, StartRun, StopOutcome, WhenBusy,
};
use aura::session_store::SessionStoreError;
use aura_events::claim::{ClaimToken, MalformedClaimToken};
use aura_events::event_types::EventTypeFilter;
use aura_events::events_stream::StreamClosingReason;
use aura_events::header_names::{CLAIM_TOKEN, IDEMPOTENCY_KEY};
use aura_events::idempotency::MalformedIdempotencyKey;
use aura_events::message_author::MessageAuthor;
use aura_events::run::{CancelCause, Liveness, LivenessPolicy, SessionEvent, SessionEventRef};
use aura_events::{RunId, SequenceNumber, SessionId};
use axum::body::{Body, HttpBody as _};
use axum::extract::rejection::{JsonRejection, PathRejection, QueryRejection};
use axum::extract::{FromRequest, Path, Query, RawQuery, Request, State};
use axum::http::{HeaderMap, HeaderName, HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use futures_util::stream::BoxStream;
use futures_util::{Stream, StreamExt};

use crate::handlers::{
    PrepareError, agent_stream_span, convert_history, error_response, extract_query_and_history,
    optional_secs, record_refused_start, shutting_down_response, store_refused_write_response,
};
use crate::refused_starts::{RefusedStart, StartAdmission};
use crate::streaming::HEARTBEAT_INTERVAL;
use crate::types::{AppState, Role};
use crate::webhooks::{InvalidWebhook, webhooks_from_headers};
use events::EventsRoute;

pub use wire::{
    CancelRunRequest, EveryRunEventsQuery, ListRunsQuery, ListRunsResponse, ListSessionsQuery,
    ListSessionsResponse, MetadataInput, OperatorEventTypeFilter, RunEventsQuery, RunMetadataError,
    RunSummary, RunTimeout, RuntimeEventsQuery, SessionEventsQuery, SessionSummary,
    StartClientTools, StartInput, StartMessage, StartMessages, StartRunRequest,
    idempotency_key_from_headers, metadata_from_headers,
};

/// The last event a reader saw on a session's stream, and whether the
/// session's journal has it.
#[derive(Clone, Debug)]
enum LastSeenEvent {
    /// The reader has seen no event.
    Nothing,
    /// The journal has the event.
    Found(Arc<SessionEvent>),
    /// The journal does not have the event.
    NotFound,
}

impl LastSeenEvent {
    /// The event's number, when the journal has it.
    fn number(&self) -> Option<SequenceNumber> {
        match self {
            Self::Found(event) => Some(event.seq),
            Self::Nothing | Self::NotFound => None,
        }
    }

    /// Whether the event is the given run's terminal event.
    fn ends_run(&self, run: RunId) -> bool {
        matches!(
            self,
            Self::Found(event) if event.run_id == Some(run) && event.ends_run()
        )
    }
}

/// The runtime's routes.
pub fn routes() -> Router<Arc<AppState>> {
    Router::new()
        .route("/aura/sessions", get(list_sessions))
        .route("/aura/sessions/{id}", get(get_session))
        .route(
            "/aura/sessions/{id}/events",
            get(session_events).head(head_session_events),
        )
        .route("/aura/runs", get(list_runs).post(start_run))
        .route("/aura/runs/{id}", get(get_run))
        .route(
            "/aura/runs/{id}/events",
            get(run_events).head(head_run_events),
        )
        .route("/aura/runs/{id}/cancel", post(cancel_run))
        .route("/aura/runtime", get(runtime_events))
}

/// `GET /aura/runtime`: an SSE stream, from the moment it opens, of what
/// the runtime tells an operator (see
/// [`AgentRuntime::operator_events`](aura::runtime::AgentRuntime::operator_events)),
/// under the query's type filter (see [`runtime_stream::runtime_body`]).
/// It has no cursor and replays nothing. Reading it attaches no observer,
/// writes nothing to any session's journal and reads no store.
///
/// The route is a stream only, so a request whose `Accept` header does not
/// list `text/event-stream` is a 406. A query that does not parse is a 400
/// that opens nothing.
async fn runtime_events(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    query: Result<Query<RuntimeEventsQuery>, QueryRejection>,
) -> Response {
    if !listing_streams::accepts_event_stream(&headers) {
        return error_response(
            StatusCode::NOT_ACCEPTABLE,
            "`GET /aura/runtime` is a stream only; send `Accept: text/event-stream`".to_owned(),
            "invalid_request_error",
        );
    }
    let Query(query) = match query {
        Ok(query) => query,
        Err(rejection) => return refused_query(&rejection),
    };
    let body = runtime_stream::runtime_body(
        state.runtime.operator_events(),
        query.event_types,
        shutdown_with_no_run_going(&state),
        Some(HEARTBEAT_INTERVAL),
    );
    sse_response(Body::from_stream(body))
}

/// `GET /aura/sessions`: one page of the sessions the query selects, as a
/// [`ListSessionsResponse`]. A request whose `Accept` header lists
/// `text/event-stream` gets [`session_lifecycle_events`] instead.
async fn list_sessions(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    RawQuery(raw_query): RawQuery,
    query: Result<Query<ListSessionsQuery>, QueryRejection>,
) -> Response {
    if listing_streams::accepts_event_stream(&headers) {
        return session_lifecycle_events(&state, raw_query.as_deref());
    }
    let Query(query) = match query {
        Ok(query) => query,
        Err(rejection) => return refused_query(&rejection),
    };
    match state.runtime.sessions(&SessionQuery::from(query)).await {
        Ok(page) => Json(ListSessionsResponse::from(&page)).into_response(),
        Err(error) => store_fault(&error),
    }
}

/// `GET /aura/sessions` as an SSE stream: every session the run store
/// holds, then, from the moment it opens, every lifecycle event of every
/// session this process holds, each with its session and its run as they
/// read after it (see [`listing_streams::lifecycle_body`]). It joins the
/// lifecycle events before the body lists the sessions. Reading it
/// attaches no observer and writes nothing to any session's journal.
///
/// The stream has no filters. A request with a query is a 400, so a client
/// never thinks a filter it sent was applied.
fn session_lifecycle_events(state: &Arc<AppState>, raw_query: Option<&str>) -> Response {
    if raw_query.is_some_and(|query| !query.is_empty()) {
        return error_response(
            StatusCode::BAD_REQUEST,
            "the session lifecycle stream takes no query parameters".to_owned(),
            "invalid_request_error",
        );
    }
    let body = listing_streams::lifecycle_body(
        Arc::clone(state),
        state.runtime.lifecycle_events(),
        shutdown_with_no_run_going(state),
        Some(HEARTBEAT_INTERVAL),
    );
    sse_response(Body::from_stream(body))
}

/// `GET /aura/sessions/{id}`: the session's [`SessionSummary`], or 404 when
/// the run store has no run on the session.
async fn get_session(
    State(state): State<Arc<AppState>>,
    id: Result<Path<SessionId>, PathRejection>,
) -> Response {
    let Path(id) = match id {
        Ok(id) => id,
        Err(rejection) => return refused_path(&rejection),
    };
    match state.runtime.session(&id).await {
        Ok(Some(session)) => Json(SessionSummary::from(&session)).into_response(),
        Ok(None) => no_session(&id),
        Err(error) => store_fault(&error),
    }
}

/// `GET /aura/sessions/{id}/events`: the session's events as an SSE stream.
/// With no `after_id` and `after_seq`, the stream starts at the oldest
/// event the store holds. When the session's journal has the event the pair
/// points to, the stream starts after that event. When the journal does not
/// have it, the route cannot tell where the reader stopped, so the stream
/// opens with one gap and then sends everything the store holds.
///
/// When the run store has no run on the session, the answer is a 404, as on
/// [`get_session`]. Attaching opens a session and writes to its journal, so
/// the route refuses an id nobody has run on before it attaches.
///
/// A claim (`claim=true`) is made with the token the request sends in
/// `x-aura-claim-token`, or with a new one when it sends none. It takes a
/// session nobody claims, and joins a claim held with the same token. A
/// claim held with another token is a 409 whose message names its oldest
/// holder. A granted claim answers with its token in `x-aura-claim-token`.
/// A request that does not claim gets no token and may send none (see
/// [`parse_session_events_request`]).
async fn session_events(
    State(state): State<Arc<AppState>>,
    id: Result<Path<SessionId>, PathRejection>,
    headers: HeaderMap,
    query: Result<Query<SessionEventsQuery>, QueryRejection>,
) -> Response {
    let SessionEventsRequest {
        id,
        query,
        last_seen,
        sent_token,
    } = match parse_session_events_request(&state, id, &headers, query).await {
        Ok(request) => request,
        Err(refusal) => return refusal,
    };
    let from = match last_seen.number() {
        Some(seen) => Cursor::After(seen),
        None => Cursor::Start,
    };
    let claim_token = sent_token.unwrap_or_else(ClaimToken::mint);
    let attach = query.attach(from, claim_token.clone());
    match state.runtime.attach(&id, attach).await {
        Ok(subscription) => {
            let mut response = event_stream(
                &state,
                subscription,
                last_seen,
                EventsRoute::Session,
                query.event_types.clone(),
            );
            if query.claim {
                let token = HeaderValue::from_str(&claim_token.hyphenated())
                    .expect("a hyphenated UUID is a header value");
                response
                    .headers_mut()
                    .insert(HeaderName::from_static(CLAIM_TOKEN), token);
            }
            response
        }
        Err(error) => refused_attach(&error),
    }
}

/// `HEAD /aura/sessions/{id}/events`: what [`session_events`] answers, with
/// no body. Without this handler, axum would send a `HEAD` to the `GET`
/// handler, which attaches an observer, and drop its body. This handler
/// attaches nothing, so it writes nothing to the session's journal. For a
/// claim, it checks instead whether the session's claim is held with a
/// token other than the one the request sends, which a request that sends
/// none never matches. It answers with no token.
async fn head_session_events(
    State(state): State<Arc<AppState>>,
    id: Result<Path<SessionId>, PathRejection>,
    headers: HeaderMap,
    query: Result<Query<SessionEventsQuery>, QueryRejection>,
) -> Response {
    let SessionEventsRequest {
        id,
        query,
        sent_token,
        ..
    } = match parse_session_events_request(&state, id, &headers, query).await {
        Ok(request) => request,
        Err(refusal) => return refusal,
    };
    if query.claim
        && let Some(by) = state.runtime.claimant_refusing(&id, sent_token.as_ref())
    {
        return refused_attach(&AttachError::AlreadyClaimed { by });
    }
    sse_response(Body::empty())
}

/// A session events request, parsed and checked.
struct SessionEventsRequest {
    id: SessionId,
    query: SessionEventsQuery,
    last_seen: LastSeenEvent,
    /// The token sent in `x-aura-claim-token`.
    sent_token: Option<ClaimToken>,
}

/// The given session events request, parsed and checked, or the response
/// that refuses it, checked in this order:
///
/// - a claim token that is malformed ([`refused_claim_token`]),
/// - a path or query that does not parse,
/// - a claim token sent without `claim=true`, which has nothing to claim,
/// - a session with no run,
/// - a store fault.
async fn parse_session_events_request(
    state: &AppState,
    id: Result<Path<SessionId>, PathRejection>,
    headers: &HeaderMap,
    query: Result<Query<SessionEventsQuery>, QueryRejection>,
) -> Result<SessionEventsRequest, Response> {
    let sent_token = claim_token_from_headers(headers).map_err(refused_claim_token)?;
    let Path(id) = id.map_err(|rejection| refused_path(&rejection))?;
    let Query(query) = query.map_err(|rejection| refused_query(&rejection))?;
    if sent_token.is_some() && !query.claim {
        return Err(claim_token_not_taken(
            "a session's events take a claim token only with `claim=true`",
        ));
    }
    match state.runtime.session(&id).await {
        Ok(Some(_)) => {}
        Ok(None) => return Err(no_session(&id)),
        Err(error) => return Err(store_fault(&error)),
    }
    let last_seen = last_seen_event(state, &id, query.after).await?;
    Ok(SessionEventsRequest {
        id,
        query,
        last_seen,
        sent_token,
    })
}

/// Looks up the last event the reader saw in the session's journal. Returns
/// [`LastSeenEvent::Nothing`] when the reader gave no event. Otherwise
/// returns `Found` when
/// [`AgentRuntime::event_in_journal_store`](aura::runtime::AgentRuntime::event_in_journal_store)
/// finds the event at its number, and `NotFound` when it does not. A store
/// fault is a 500.
async fn last_seen_event(
    state: &AppState,
    session: &SessionId,
    after: Option<SessionEventRef>,
) -> Result<LastSeenEvent, Response> {
    let Some(after) = after else {
        return Ok(LastSeenEvent::Nothing);
    };
    match state.runtime.event_in_journal_store(session, after).await {
        Ok(Some(event)) => Ok(LastSeenEvent::Found(event)),
        Ok(None) => Ok(LastSeenEvent::NotFound),
        Err(error) => Err(store_fault(&error)),
    }
}

/// `GET /aura/runs`: one page of the runs the query selects, as a
/// [`ListRunsResponse`]. A request whose `Accept` header lists
/// `text/event-stream` gets [`events_of_every_run`] instead.
async fn list_runs(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    query: Result<Query<ListRunsQuery>, QueryRejection>,
    stream_query: Result<Query<EveryRunEventsQuery>, QueryRejection>,
) -> Response {
    if listing_streams::accepts_event_stream(&headers) {
        return events_of_every_run(&state, stream_query);
    }
    let Query(query) = match query {
        Ok(query) => query,
        Err(rejection) => return refused_query(&rejection),
    };
    match state.runtime.runs(&RunQuery::from(query)).await {
        Ok(page) => Json(ListRunsResponse::from(&page)).into_response(),
        Err(error) => store_fault(&error),
    }
}

/// `GET /aura/runs` as an SSE stream: from the moment it opens, every event
/// of every run on every session this process holds, each as an `event`
/// message holding the event as the run events route sends it, under the
/// query's filters (see [`listing_streams::every_run_body`]). Reading it
/// attaches no observer and writes nothing to any session's journal.
///
/// A query that does not parse is a 400 that opens nothing.
fn events_of_every_run(
    state: &Arc<AppState>,
    query: Result<Query<EveryRunEventsQuery>, QueryRejection>,
) -> Response {
    let Query(query) = match query {
        Ok(query) => query,
        Err(rejection) => return refused_query(&rejection),
    };
    let body = listing_streams::every_run_body(
        Arc::clone(state),
        query,
        state.runtime.events_of_every_run(),
        shutdown_with_no_run_going(state),
        Some(HEARTBEAT_INTERVAL),
    );
    sse_response(Body::from_stream(body))
}

/// `POST /aura/runs`: starts a run with no client attached and responds as
/// soon as the run is accepted.
///
/// - A malformed `x-aura-claim-token` gets [`refused_claim_token`]'s 400,
///   before anything else is read. A token sent goes on the start that
///   [`start_for_request`] makes, which lets the run start on a session
///   whose claim it holds.
/// - An `Idempotency-Key` header that is not a key, or is sent twice, gets
///   [`refused_idempotency_key`]'s 400, before the body is read. A key sent
///   goes on the start.
/// - `x-aura-webhook` headers that [`webhooks_from_headers`] refuses, with
///   the server's allowlist, get a 400 naming why, before the body is
///   read. The webhooks go on the start, which journals them on the run's
///   `Accepted`.
/// - A bad body gets the error [`refused_body`] gives.
/// - [`start_for_request`] turns the body into a start. An unknown agent
///   gets [`no_agent`]'s 400, and any other problem gets
///   [`PrepareError::into_http_response`].
/// - The start goes to
///   [`AgentRuntime::start_accepted`](aura::runtime::AgentRuntime::start_accepted).
///   On success the response is 202 with the run's [`RunSummary`], or 200
///   with the summary of the run an earlier start with the same key
///   started, and the run id goes on the request's span as
///   `http.request_id`. From then on the caller can read, follow or cancel
///   the run. A run this start started, with webhooks, gets its followers
///   ([`webhook_follower::follow_run_for_webhooks`]); a run found by its
///   key gets none.
/// - If the runtime refuses the start, the refusal is recorded on the run's
///   span and the response comes from [`refused_start`].
///
/// Each refusal says on its response what it was ([`StartAdmission`]): its
/// reason, and the session and agent the start named, once the body is
/// read. The server reports it from there (see
/// [`report_refused_starts`](crate::refused_starts::report_refused_starts)).
/// A start the runtime fails after its run's `Accepted` landed says its run
/// was admitted, and is reported as no refusal.
///
/// The caller doesn't need to stay connected. Nothing watches the run, so
/// it keeps going after the response is sent.
#[tracing::instrument(name = "start_run", skip_all, fields(otel.kind = "server"))]
async fn start_run(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    request: Request,
) -> Response {
    let invalid = || StartAdmission::refused(StartRefusalReason::InvalidRequest);
    let claim_token = match claim_token_from_headers(&headers) {
        Ok(token) => token,
        Err(malformed) => return invalid().on(refused_claim_token(malformed)),
    };
    let idempotency_key = match idempotency_key_from_headers(&headers) {
        Ok(key) => key,
        Err(malformed) => return invalid().on(refused_idempotency_key(malformed)),
    };
    let webhooks = match webhooks_from_headers(&headers, &state.webhook_allowlist) {
        Ok(webhooks) => webhooks,
        Err(refusal) => return invalid().on(refused_webhook(&refusal)),
    };
    // The body is read only here, once the headers have been checked.
    let Json(request) = match Json::<StartRunRequest>::from_request(request, &()).await {
        Ok(request) => request,
        Err(rejection) => return invalid().on(refused_body(&rejection)),
    };
    let named_session = request.session_id.clone().map(SessionId::from_name);
    let named_agent = request.agent.clone();
    let start = match start_for_request(&state, &headers, request) {
        Ok(start) => StartRun {
            claim_token,
            idempotency_key,
            // The run's `Accepted` journals the webhooks, and its followers
            // read them from there.
            webhooks,
            ..start
        },
        Err(refused) => {
            let (reason, response) = match refused {
                StartRequestError::Prepare(PrepareError::NotFound(name)) => {
                    (StartRefusalReason::AgentNotFound, no_agent(&name))
                }
                StartRequestError::Prepare(refusal @ PrepareError::Internal(_)) => (
                    StartRefusalReason::InternalError,
                    refusal.into_http_response(),
                ),
                StartRequestError::Prepare(refusal) => (
                    StartRefusalReason::InvalidRequest,
                    refusal.into_http_response(),
                ),
                StartRequestError::ClientToolsNotTaken(message) => (
                    StartRefusalReason::ClientToolsNotTaken,
                    error_response(StatusCode::BAD_REQUEST, message, "client_tools_not_taken"),
                ),
            };
            let refused = RefusedStart {
                reason,
                session_id: named_session,
                agent: named_agent,
            };
            return StartAdmission::Refused(refused).on(response);
        }
    };
    let named_session = match &start.target {
        RunTarget::Session(id) => Some(id.clone()),
        _ => None,
    };
    let named_agent = start.agent.clone();
    // The runtime takes ownership of the start and its span, so keep a
    // handle to the span in case we need to record a refusal on it.
    let run_span = start.span.clone();
    // The run's task prepares the agent under the span the start is made
    // in. Make it the run's span, so the request's span ends with the 202.
    let accepted =
        tracing::Instrument::instrument(state.runtime.start_accepted(start), run_span.clone());
    match accepted.await {
        Ok(accepted) => {
            let status = match &accepted {
                AcceptedStart::Started(snapshot) => {
                    webhook_follower::follow_run_for_webhooks(&state, snapshot).await;
                    StatusCode::ACCEPTED
                }
                AcceptedStart::FoundByKey(_) => StatusCode::OK,
            };
            let snapshot = accepted.into_snapshot();
            aura::logging::set_span_attribute(
                &tracing::Span::current(),
                "http.request_id",
                snapshot.facts().run().run_id.to_string(),
            );
            (status, Json(RunSummary::from(&snapshot))).into_response()
        }
        Err(refused) => {
            record_refused_start(&run_span, &refused);
            let admission = match refused.refusal_before_admission() {
                Some(reason) => StartAdmission::Refused(RefusedStart {
                    reason,
                    session_id: named_session,
                    agent: named_agent,
                }),
                None => StartAdmission::Admitted,
            };
            admission.on(refused_start(&refused))
        }
    }
}

/// Builds the runtime start for a `POST /aura/runs` request, or returns why
/// the request is bad.
///
/// - Agent: a named `agent` must match a loaded agent's alias, or its
///   name if it has no alias. An unknown name is
///   [`PrepareError::NotFound`]. With no `agent`, we use whatever
///   [`AppState::resolve_config`] picks, or [`PrepareError::BadRequest`]
///   when it picks none.
/// - Client tools: `client_tools` from the request, already parsed into
///   [`ClientTool`](aura::builder::ClientTool)s as the body was read. An
///   empty list is none. A start that offers some to an agent that takes
///   none is [`StartRequestError::ClientToolsNotTaken`] (see
///   [`refuse_client_tools_unless_taken`]). The runtime applies the agent's
///   `client_tool_filter`.
/// - Messages: with `history` `session`, the one user message, parsed as
///   the body was read ([`StartInput::FromSession`]), is the prompt, and
///   the run reads its history from the session's journal when it starts.
///   Otherwise the last message is the prompt and the rest is history,
///   parsed the same way as chat completions (see [`input_from_messages`]).
///   With client tools, an assistant's tool calls and the `tool` messages
///   answering them are kept, and a start may end with a `tool` message, as
///   a chat request with `tools` may. Every `tool` message answers a call of
///   an earlier assistant message, checked as the body was read
///   ([`StartMessages`]). A user message's `name`,
///   parsed into its author as the body was read, goes with its message.
/// - Instructions: `instructions` from the request, already parsed into
///   [`RunInstructions`](aura_events::instructions::RunInstructions) as the
///   body was read, or none.
/// - MCP servers: `mcp_servers` from the request, already parsed into
///   [`RequestedMcpServers`](aura::runtime::RequestedMcpServers) as the
///   body was read, or none. The runtime checks them against the agent's
///   allowlist.
/// - Session: a `session_id` goes through [`SessionId::from_name`].
///   With none, the run gets a new session.
/// - Liveness: `liveness_policy` from the request, or `Continue` if it
///   isn't set, with no grace period.
/// - Timeout: `timeout_secs` from the request, or the server's
///   streaming timeout through [`optional_secs`] if it isn't set.
/// - When busy: `when_busy` from the request, or `Refuse` if it isn't set.
/// - Headers and metadata: the run gets the request's headers.
///   `x-aura-metadata` headers are parsed by [`metadata_from_headers`],
///   and a bad one is [`PrepareError::BadRequest`]. The metadata is the
///   run's, and if there is any it also goes on the run's caller, with no
///   `user`, for the run's span.
fn start_for_request(
    state: &AppState,
    headers: &HeaderMap,
    request: StartRunRequest,
) -> Result<StartRun, StartRequestError> {
    let StartRunRequest {
        agent,
        client_tools,
        fail_on_agent_mismatch,
        instructions,
        liveness_policy,
        mcp_servers,
        input,
        session_id,
        timeout_secs,
        when_busy,
    } = request;
    let config = match agent {
        Some(name) => state
            .configs
            .iter()
            .find(|config| config.agent_id() == name)
            .cloned()
            .ok_or(PrepareError::NotFound(name))?,
        None => state.resolve_config(None).ok_or_else(|| {
            PrepareError::BadRequest(
                "several agents are loaded and none is the default; name one as `agent`".to_owned(),
            )
        })?,
    };
    let client_tools = client_tools
        .map(StartClientTools::into_tools)
        .filter(|tools| !tools.is_empty());
    if client_tools.is_some() {
        refuse_client_tools_unless_taken(&config)?;
    }
    let serves_skills = !config.agent.skills.local.is_empty();
    let (prompt, prompt_author, history) = match input {
        StartInput::Supplied(messages) => {
            let (prompt, prompt_author, history) =
                input_from_messages(messages.as_slice(), client_tools.is_some(), serves_skills)?;
            (prompt, prompt_author, RunHistory::Supplied(history))
        }
        StartInput::FromSession(message) => {
            let (prompt, prompt_author) = message.into_parts();
            (prompt, prompt_author, RunHistory::FromSession)
        }
    };
    let target = match session_id {
        Some(name) => RunTarget::Session(SessionId::from_name(name)),
        None => RunTarget::Fresh,
    };
    let metadata = metadata_from_headers(headers)
        .map_err(|error| PrepareError::BadRequest(error.to_string()))?;
    Ok(StartRun {
        agent: Some(config.agent_id().to_owned()),
        fail_on_agent_mismatch,
        req_headers: Some(aura::headers_an_agent_may_see(headers)),
        client_tools,
        run_tools: state.run_tools(&config),
        target,
        prompt,
        prompt_author,
        history,
        instructions,
        mcp_servers,
        webhooks: Vec::new(),
        timeout: timeout_secs
            .map(Duration::from)
            .or_else(|| optional_secs(state.streaming_timeout_secs)),
        liveness: Liveness {
            policy: liveness_policy.map_or(LivenessPolicy::Continue, LivenessPolicy::from),
            grace: Duration::ZERO,
        },
        // The run's `Accepted` and its span each keep a copy.
        caller: (!metadata.is_empty()).then(|| Caller {
            user: None,
            metadata: metadata.clone(),
        }),
        metadata,
        claim_token: None,
        idempotency_key: None,
        when_busy: when_busy.map_or(WhenBusy::Refuse, WhenBusy::from),
        span: agent_stream_span(),
    })
}

/// Why a `POST /aura/runs` body is not a start the runtime can be given.
#[derive(Debug)]
enum StartRequestError {
    Prepare(PrepareError),
    /// The start offers client tools to an agent that takes none. The text
    /// says why the agent takes none.
    ClientToolsNotTaken(String),
}

impl From<PrepareError> for StartRequestError {
    fn from(error: PrepareError) -> Self {
        Self::Prepare(error)
    }
}

/// Refuses client tools offered to the given agent unless it takes them:
/// a single agent whose config sets `[agent].enable_client_tools = true`.
/// An orchestrated agent takes none.
fn refuse_client_tools_unless_taken(config: &aura_config::Config) -> Result<(), StartRequestError> {
    let agent = config.agent_id();
    if config.orchestration_enabled() {
        return Err(StartRequestError::ClientToolsNotTaken(format!(
            "agent `{agent}` is orchestrated and takes no client tools; only a single agent takes them"
        )));
    }
    if !config.agent.enable_client_tools {
        return Err(StartRequestError::ClientToolsNotTaken(format!(
            "agent `{agent}` takes no client tools; its config does not set \
             `[agent].enable_client_tools = true`"
        )));
    }
    Ok(())
}

/// The prompt, its author and the history of a start's messages, converted
/// as chat completions convert theirs
/// ([`convert_chat_messages`](crate::handlers::convert_chat_messages)). With
/// the given client tools flag off, the prompt is the last message. With it
/// on, assistant tool calls and `tool` messages are kept, and a start that
/// ends with a `tool` message has the last user message for its prompt. A
/// message that names its author is kept as its text and author apart, for
/// the runtime to journal.
fn input_from_messages(
    messages: &[StartMessage],
    offers_client_tools: bool,
    serves_skills: bool,
) -> Result<(String, Option<MessageAuthor>, Vec<EarlierMessage>), PrepareError> {
    let (prompt, history) = extract_query_and_history(messages, offers_client_tools)?;
    let prompt_message = match messages.last() {
        Some(last) if offers_client_tools && last.as_ref().role == Role::Tool => messages
            .iter()
            .rev()
            .find(|message| message.as_ref().role == Role::User),
        last => last,
    };
    let prompt_author = prompt_message.and_then(StartMessage::author).cloned();
    let history = convert_history(history, offers_client_tools, serves_skills)
        .into_iter()
        .map(
            |(source, message)| match (source.author(), &source.as_ref().content) {
                (Some(author), Some(text)) => EarlierMessage::Authored {
                    author: author.clone(),
                    text: text.clone(),
                },
                _ => EarlierMessage::Plain(message),
            },
        )
        .collect();
    Ok((prompt, prompt_author, history))
}

/// `GET /aura/runs/{id}`: the run's [`RunSummary`], or 404 for a run neither
/// the runtime nor the run store holds.
async fn get_run(
    State(state): State<Arc<AppState>>,
    id: Result<Path<RunId>, PathRejection>,
) -> Response {
    let Path(run) = match id {
        Ok(id) => id,
        Err(rejection) => return refused_path(&rejection),
    };
    match state.runtime.run(&run).await {
        Ok(Some(snapshot)) => Json(RunSummary::from(&snapshot)).into_response(),
        Ok(None) => no_run(run),
        Err(error) => store_fault(&error),
    }
}

/// `GET /aura/runs/{id}/events`: the run's events as an SSE stream that
/// ends with the run.
///
/// [`RunSnapshot::events_after`] works out which part of the session's
/// stream holds the run's events the reader has not seen, from the event
/// `after_id` and `after_seq` point to.
/// [`AgentRuntime::run_events`](aura::runtime::AgentRuntime::run_events)
/// reads that part. When the reader has seen all of the run, the stream is
/// empty, or one `stream_closing` when the run's ending was given up (see
/// [`run_read_through_response`]). The pair is looked up as on
/// [`session_events`]. When the journal has lost the run's events, the
/// stream ends with one gap, as [`lost_events_response`] and
/// [`events::sse_body`] describe. An unknown run is a 404.
async fn run_events(
    State(state): State<Arc<AppState>>,
    id: Result<Path<RunId>, PathRejection>,
    headers: HeaderMap,
    query: Result<Query<RunEventsQuery>, QueryRejection>,
) -> Response {
    match run_events_for_request(&state, id, &headers, query).await {
        ControlFlow::Continue(RunEventsRequest {
            last_seen,
            route,
            run_events,
            event_types,
        }) => event_stream(&state, run_events, last_seen, route, event_types),
        ControlFlow::Break(response) => response,
    }
}

/// `HEAD /aura/runs/{id}/events`: what [`run_events`] answers, with no body.
async fn head_run_events(
    State(state): State<Arc<AppState>>,
    id: Result<Path<RunId>, PathRejection>,
    headers: HeaderMap,
    query: Result<Query<RunEventsQuery>, QueryRejection>,
) -> Response {
    match run_events_for_request(&state, id, &headers, query).await {
        ControlFlow::Continue(_) => sse_response(Body::empty()),
        ControlFlow::Break(response) => response,
    }
}

/// Parses and checks a run events request, then reads the run's events.
/// Returns `Break` with the response the request gets instead, checked in
/// this order:
///
/// - any claim token: a malformed one gets [`refused_claim_token`]'s 400,
///   and a well-formed one a 400 too, since reading a run claims nothing,
/// - a path or query that does not parse,
/// - a run neither the runtime nor the run store holds,
/// - a store fault,
/// - one gap for a run whose events the journal lost,
/// - for a run with nothing left to read, what [`run_read_through_response`]
///   answers.
///
/// Otherwise returns `Continue` with the request and the run's events. Its
/// route names the run, the number of the last event to send (`None` when
/// the read follows a live run to its ending) and whether the run's facts
/// hold its ending.
async fn run_events_for_request(
    state: &AppState,
    id: Result<Path<RunId>, PathRejection>,
    headers: &HeaderMap,
    query: Result<Query<RunEventsQuery>, QueryRejection>,
) -> ControlFlow<Response, RunEventsRequest> {
    match claim_token_from_headers(headers) {
        Ok(None) => {}
        Ok(Some(_)) => {
            return ControlFlow::Break(claim_token_not_taken("a run's events take no claim token"));
        }
        Err(malformed) => return ControlFlow::Break(refused_claim_token(malformed)),
    }
    let Path(run) = match id {
        Ok(id) => id,
        Err(rejection) => return ControlFlow::Break(refused_path(&rejection)),
    };
    let Query(query) = match query {
        Ok(query) => query,
        Err(rejection) => return ControlFlow::Break(refused_query(&rejection)),
    };
    // The reader's last event is looked up before the run's snapshot is
    // read for the events to send. A session's appends are serialized, and
    // each event is applied to the run's facts before the next append. So
    // when the lookup finds an event after the run's ending, the snapshot
    // read after it already shows the ending. The facts can lag only the
    // newest event, while it is being applied. When that event is the run's
    // ending and the reader's last event, the reader has read the whole
    // run, so its stream is empty.
    let session = match run_snapshot(state, run).await {
        ControlFlow::Continue(snapshot) => snapshot.facts().session_id(),
        ControlFlow::Break(response) => return ControlFlow::Break(response),
    };
    let last_seen = match last_seen_event(state, &session, query.after).await {
        Ok(last_seen) => last_seen,
        Err(response) => return ControlFlow::Break(response),
    };
    if last_seen.ends_run(run) {
        return ControlFlow::Break(sse_response(Body::empty()));
    }
    let snapshot = match run_snapshot(state, run).await {
        ControlFlow::Continue(snapshot) => snapshot,
        ControlFlow::Break(response) => return ControlFlow::Break(response),
    };
    // The lost check comes before the reader's number is compared with the
    // run's. The reader's number is that of an event the journal has, so
    // once the run's last event is there too, both numbers come from the
    // same numbering of the session.
    if let Some(response) =
        lost_events_response(state, &session, snapshot.last_event_to_read()).await
    {
        return ControlFlow::Break(response);
    }
    let Some(range) = snapshot.events_after(last_seen.number()) else {
        return ControlFlow::Break(run_read_through_response(&snapshot, &last_seen));
    };
    let items = state.runtime.run_events(&snapshot, range);
    let route = EventsRoute::Run {
        run,
        last_number: range.to.map(|event| event.seq),
        ending_on_record: snapshot.facts().run().status.is_terminal(),
    };
    ControlFlow::Continue(RunEventsRequest {
        last_seen,
        route,
        run_events: items,
        event_types: query.event_types,
    })
}

/// A run events request, parsed and checked, with the run's events read
/// for it.
struct RunEventsRequest {
    last_seen: LastSeenEvent,
    route: EventsRoute,
    /// The part of the session's stream that holds the run's events the
    /// reader has not seen.
    run_events: JournalSubscription,
    /// The types of event the reader asks to be sent.
    event_types: EventTypeFilter,
}

/// The response for a reader that has read the whole of the run the given
/// snapshot shows, up to the given last event it saw. When the run's facts
/// hold its ending, the stream is empty. Otherwise the run's ending was
/// given up, and nothing on the stream will end the run, so the stream is
/// one `stream_closing` with `store_unavailable` that names the reader's
/// last event to resume after.
fn run_read_through_response(snapshot: &RunSnapshot, last_seen: &LastSeenEvent) -> Response {
    if snapshot.facts().run().status.is_terminal() {
        return sse_response(Body::empty());
    }
    let resume_after = match last_seen {
        LastSeenEvent::Found(event) => Some(SessionEventRef::from(&**event)),
        LastSeenEvent::Nothing | LastSeenEvent::NotFound => None,
    };
    sse_response(Body::from(events::stream_closing_message(
        StreamClosingReason::StoreUnavailable,
        resume_after,
    )))
}

/// The run's snapshot, or a 404 when neither the runtime nor the run store
/// holds the run, or a 500 when the store fails.
async fn run_snapshot(state: &AppState, run: RunId) -> ControlFlow<Response, RunSnapshot> {
    match state.runtime.run(&run).await {
        Ok(Some(snapshot)) => ControlFlow::Continue(snapshot),
        Ok(None) => ControlFlow::Break(no_run(run)),
        Err(error) => ControlFlow::Break(store_fault(&error)),
    }
}

/// `POST /aura/runs/{id}/cancel`: stops the run with the cause `External`
/// and the `reason` [`reason_from_cancel_request`] reads from the body.
///
/// The answer is [`AgentRuntime::stop`](aura::runtime::AgentRuntime::stop)'s
/// outcome, whose doc says when each comes back:
///
/// - 202 with the run's [`RunSummary`] for [`StopOutcome::Stopping`].
/// - 200 with the run's [`RunSummary`] for [`StopOutcome::AlreadyEnded`].
/// - 404 for [`StopOutcome::NotHere`].
/// - 503 for [`StopOutcome::StopNotRecorded`] and
///   [`StopOutcome::EndingNotRecorded`], and 500 for
///   [`StopOutcome::StopGivenUp`] and [`StopOutcome::EndingGivenUp`], each
///   with a message that names no store error. The store's refusal is
///   logged here in full.
async fn cancel_run(
    State(state): State<Arc<AppState>>,
    id: Result<Path<RunId>, PathRejection>,
    request: Request,
) -> Response {
    let Path(run) = match id {
        Ok(id) => id,
        Err(rejection) => return refused_path(&rejection),
    };
    let reason = match reason_from_cancel_request(request).await {
        Ok(reason) => reason,
        Err(refusal) => return refusal,
    };
    match state
        .runtime
        .stop(&run, CancelCause::External, reason)
        .await
    {
        Ok(StopOutcome::Stopping(snapshot)) => {
            (StatusCode::ACCEPTED, Json(RunSummary::from(&snapshot))).into_response()
        }
        Ok(StopOutcome::AlreadyEnded(snapshot)) => {
            Json(RunSummary::from(&snapshot)).into_response()
        }
        Ok(StopOutcome::NotHere) => no_run(run),
        Ok(StopOutcome::StopNotRecorded { refusal }) => {
            tracing::warn!(run_id = %run, ?refusal, "the run took the stop, and the session store has not recorded it yet");
            error_response(
                StatusCode::SERVICE_UNAVAILABLE,
                STOP_NOT_RECORDED_MESSAGE,
                "service_unavailable",
            )
        }
        Ok(StopOutcome::EndingNotRecorded { refusal }) => {
            tracing::warn!(run_id = %run, ?refusal, "the run has ended, and the session store has not recorded its ending yet");
            error_response(
                StatusCode::SERVICE_UNAVAILABLE,
                ENDING_NOT_RECORDED_MESSAGE,
                "service_unavailable",
            )
        }
        Ok(StopOutcome::StopGivenUp { refusal }) => {
            tracing::error!(run_id = %run, ?refusal, "the run took the stop, and the session store will not record it");
            error_response(
                StatusCode::INTERNAL_SERVER_ERROR,
                STOP_GIVEN_UP_MESSAGE,
                "internal_error",
            )
        }
        Ok(StopOutcome::EndingGivenUp { refusal }) => {
            tracing::error!(run_id = %run, ?refusal, "the run has ended, and the session store will not record its ending");
            error_response(
                StatusCode::INTERNAL_SERVER_ERROR,
                ENDING_GIVEN_UP_MESSAGE,
                "internal_error",
            )
        }
        Err(error) => store_fault(&error),
    }
}

/// The message of a 503 for a stop the session store has not recorded yet.
const STOP_NOT_RECORDED_MESSAGE: &str = "The session store is not taking writes; the run was \
    told to stop, and that is recorded once the store recovers";

/// The message of a 503 for an ending the session store has not recorded
/// yet.
const ENDING_NOT_RECORDED_MESSAGE: &str = "The session store is not taking writes; the run has \
    ended, and that is recorded once the store recovers";

/// The message of a 500 for a stop the session store will not record.
const STOP_GIVEN_UP_MESSAGE: &str = "The session store could not record the stop";

/// The message of a 500 for an ending the session store will not record.
const ENDING_GIVEN_UP_MESSAGE: &str = "The session store could not record the run's ending";

/// The `reason` a cancel request gives, or the response that refuses it. A
/// request with no content type and a body known to be empty gives no
/// reason. Any other request is read with axum's `Json` as a
/// [`CancelRunRequest`]. A body sent with no content type, or with one
/// other than JSON, is a 415 before any of it is read. JSON that is not a
/// [`CancelRunRequest`] is a 400.
async fn reason_from_cancel_request(request: Request) -> Result<Option<String>, Response> {
    if !request.headers().contains_key(header::CONTENT_TYPE) && request.body().is_end_stream() {
        return Ok(None);
    }
    Json::<CancelRunRequest>::from_request(request, &())
        .await
        .map(|Json(request)| request.reason)
        .map_err(|rejection| refused_body(&rejection))
}

/// Checks that the session's journal still has the given event, the run's
/// last. When it does not, the journal store let the event go or forgot the
/// session, and a journal reopened since may number the session from the
/// start. The run's events are gone, so the response is one `gap` message
/// that resumes after the run's last number, and then the stream ends.
/// Without this, a stream could wait for a number a reopened journal will
/// never reach, or end at that number on a different event. A store fault
/// is a 500. Returns `None` when no last event is given, as for a live run
/// read to its ending, or when the journal still has the event.
async fn lost_events_response(
    state: &AppState,
    session: &SessionId,
    to: Option<SessionEventRef>,
) -> Option<Response> {
    let to = to?;
    match state.runtime.event_in_journal_store(session, to).await {
        Ok(Some(_)) => None,
        Ok(None) => Some(sse_response(Body::from(events::gap_message(to.seq.next())))),
        Err(error) => Some(store_fault(&error)),
    }
}

/// The SSE response of an events route. Each of the given items of a
/// session's stream goes through [`events::item_for_clients`], and
/// [`events::sse_body`] sends those the given filter lets through with the
/// envelope frame and the server's heartbeat. When the session's journal
/// does not have the reader's last event, the items open with one gap
/// ([`events::opened_with_gap`]).
fn event_stream(
    state: &Arc<AppState>,
    items: impl Stream<Item = JournalItem> + Send + 'static,
    last_seen: LastSeenEvent,
    route: EventsRoute,
    event_types: EventTypeFilter,
) -> Response {
    let opened_after = match &last_seen {
        LastSeenEvent::Found(event) => Some(SessionEventRef::from(&**event)),
        LastSeenEvent::Nothing | LastSeenEvent::NotFound => None,
    };
    let items: BoxStream<'static, JournalItem> = match last_seen {
        LastSeenEvent::NotFound => events::opened_with_gap(items).boxed(),
        LastSeenEvent::Nothing | LastSeenEvent::Found(_) => items.boxed(),
    };
    let items = items.then({
        let state = Arc::clone(state);
        move |item| {
            let state = Arc::clone(&state);
            async move { events::item_for_clients(&state, item).await }
        }
    });
    let body = events::sse_body(
        items,
        events::envelope_frame,
        event_types,
        route,
        opened_after,
        shutdown_with_no_run_going(state),
        Some(HEARTBEAT_INTERVAL),
    );
    sse_response(Body::from_stream(body))
}

/// Resolves once the server has begun shutting down and the runtime has no
/// run going. The SSE body of an events route ends when this resolves. When
/// the shutdown's first phase finishes in time, nothing else ends a stream,
/// and the server waits for every connection to close.
fn shutdown_with_no_run_going(state: &AppState) -> impl Future<Output = ()> + Send + 'static {
    let shutting_down = state.shutdown_token.clone();
    let runtime = Arc::clone(&state.runtime);
    async move {
        shutting_down.cancelled().await;
        runtime.idle().await;
    }
}

fn sse_response(body: Body) -> Response {
    (
        StatusCode::OK,
        [
            (header::CONTENT_TYPE, "text/event-stream"),
            (header::CACHE_CONTROL, "no-cache"),
            (HeaderName::from_static("x-accel-buffering"), "no"),
        ],
        body,
    )
        .into_response()
}

/// A 400 for an `x-aura-claim-token` that is not one UUID in its hyphenated
/// form.
fn refused_claim_token(malformed: MalformedClaimToken) -> Response {
    error_response(
        StatusCode::BAD_REQUEST,
        format!("`{CLAIM_TOKEN}`: {malformed}"),
        "invalid_request_error",
    )
}

/// The 400 for an `Idempotency-Key` header that is not a key or is sent
/// more than once. The message never repeats the value.
fn refused_idempotency_key(malformed: MalformedIdempotencyKey) -> Response {
    error_response(
        StatusCode::BAD_REQUEST,
        format!("`{IDEMPOTENCY_KEY}`: {malformed}, sent once"),
        "invalid_request_error",
    )
}

/// A 400 for `x-aura-webhook` headers that name no webhook AURA posts to.
/// The message never repeats a URL.
fn refused_webhook(refusal: &InvalidWebhook) -> Response {
    error_response(
        StatusCode::BAD_REQUEST,
        refusal.to_string(),
        "invalid_request_error",
    )
}

/// A 400 for a well-formed `x-aura-claim-token` sent where it means
/// nothing, with the given message.
fn claim_token_not_taken(message: &str) -> Response {
    error_response(
        StatusCode::BAD_REQUEST,
        format!("`{CLAIM_TOKEN}`: {message}"),
        "invalid_request_error",
    )
}

fn refused_query(rejection: &QueryRejection) -> Response {
    error_response(
        StatusCode::BAD_REQUEST,
        rejection.body_text(),
        "invalid_request_error",
    )
}

fn refused_path(rejection: &PathRejection) -> Response {
    error_response(
        StatusCode::BAD_REQUEST,
        rejection.body_text(),
        "invalid_request_error",
    )
}

/// A 415 for a body that is not sent as JSON, and a 400 for JSON that is
/// not the body the route takes. Any other refusal keeps axum's status.
fn refused_body(rejection: &JsonRejection) -> Response {
    let status = match rejection {
        JsonRejection::MissingJsonContentType(_) => StatusCode::UNSUPPORTED_MEDIA_TYPE,
        JsonRejection::JsonDataError(_) | JsonRejection::JsonSyntaxError(_) => {
            StatusCode::BAD_REQUEST
        }
        other => other.status(),
    };
    error_response(status, rejection.body_text(), "invalid_request_error")
}

/// The response to a refused attach. A refusal by the session store names
/// no store error (see [`store_refused_write_response`]).
fn refused_attach(error: &AttachError) -> Response {
    match error {
        AttachError::AlreadyClaimed { .. } => {
            error_response(StatusCode::CONFLICT, error.to_string(), "session_claimed")
        }
        AttachError::ShuttingDown => shutting_down_response(),
        AttachError::Store(refusal) | AttachError::BehindRefusedWrite { refusal } => {
            store_refused_write_response(refusal)
        }
        other => {
            tracing::error!(error = %other, "the runtime refused an attach");
            error_response(
                StatusCode::INTERNAL_SERVER_ERROR,
                "The attach failed",
                "internal_error",
            )
        }
    }
}

/// The HTTP response for a start the runtime refused:
///
/// - The session already has a run going: 409 `session_busy`, naming that
///   run.
/// - The session's claim is held with a token the start did not send: 409
///   `session_claimed`, the same as a refused claim gets from
///   [`refused_attach`].
/// - `fail_on_agent_mismatch` was set and the session's last run used a
///   different agent: 400 `invalid_request_error`, naming both agents.
/// - A start on a conversation's lane asked to queue: 400
///   `invalid_request_error`.
/// - The agent does not connect one of the start's MCP servers: no
///   allowlist, a URL its allowlist does not match, or the name of one of
///   its own servers. 400 `invalid_request_error`.
/// - The server is shutting down: [`shutting_down_response`].
/// - The session store failed, either on this start or on an earlier
///   write the start was waiting behind: [`store_refused_write_response`].
/// - Anything else, including a run that ended before it was accepted:
///   500 `internal_error`. The message is generic and the full error is
///   logged.
fn refused_start(error: &StartError) -> Response {
    match error {
        StartError::RunInProgress(_) => {
            error_response(StatusCode::CONFLICT, error.to_string(), "session_busy")
        }
        StartError::AlreadyClaimed { .. } => {
            error_response(StatusCode::CONFLICT, error.to_string(), "session_claimed")
        }
        StartError::SessionAgentMismatch { .. }
        | StartError::QueueOnLane
        | StartError::McpServerNotAllowed(_) => error_response(
            StatusCode::BAD_REQUEST,
            error.to_string(),
            "invalid_request_error",
        ),
        StartError::ShuttingDown => shutting_down_response(),
        StartError::Store(refusal) | StartError::BehindRefusedWrite { refusal } => {
            store_refused_write_response(refusal)
        }
        StartError::AgentRequired
        | StartError::NoSuchAgent(_)
        | StartError::ConversationBusy { .. }
        | StartError::PolicyUnsupported { .. }
        | StartError::RunEndedBeforeAccepted { .. }
        | StartError::FailedAfterAccepted { .. } => start_failed_response(error),
        // `StartError` is non-exhaustive, so new variants land here.
        _ => start_failed_response(error),
    }
}

/// A 500 for a start refusal this route has no specific response for. The
/// client gets a generic message, and the full error is logged here.
fn start_failed_response(error: &StartError) -> Response {
    tracing::error!(%error, "the runtime refused a start over the runtime API");
    error_response(
        StatusCode::INTERNAL_SERVER_ERROR,
        "The run could not be started",
        "internal_error",
    )
}

/// The answer to a session store that failed a runtime API request, with a
/// message that names no store error: a 503 when a later try can get
/// through, and a 500 otherwise. The error is logged here in full, at
/// `warn!` for the 503 and `error!` for the 500.
fn store_fault(error: &SessionStoreError) -> Response {
    if error.can_land_later() {
        tracing::warn!(%error, "the session store failed a runtime API request; a later try can get through");
        return error_response(
            StatusCode::SERVICE_UNAVAILABLE,
            "The session store is not available right now",
            "service_unavailable",
        );
    }
    tracing::error!(%error, "the session store failed a runtime API request");
    error_response(
        StatusCode::INTERNAL_SERVER_ERROR,
        "The session store failed",
        "internal_error",
    )
}

fn no_session(id: &SessionId) -> Response {
    error_response(
        StatusCode::NOT_FOUND,
        format!("no session `{id}`"),
        "not_found",
    )
}

fn no_agent(name: &str) -> Response {
    error_response(
        StatusCode::BAD_REQUEST,
        format!("no agent `{name}`"),
        "invalid_request_error",
    )
}

fn no_run(run: RunId) -> Response {
    error_response(
        StatusCode::NOT_FOUND,
        format!("no run `{run}`"),
        "not_found",
    )
}
