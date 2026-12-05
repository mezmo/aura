//! The runtime's own HTTP routes: list and read sessions and runs, read a
//! session's or a run's events, and cancel a run.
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
mod wire;

#[cfg(test)]
mod tests;

use std::future::Future;
use std::ops::ControlFlow;
use std::sync::Arc;

use aura::journal::{Cursor, JournalItem, JournalSubscription};
use aura::runtime::{AttachError, RunQuery, RunSnapshot, SessionQuery, StopOutcome};
use aura::session_store::SessionStoreError;
use aura_events::run::{CancelCause, SessionEvent, SessionEventRef};
use aura_events::{RunId, SequenceNumber, SessionId};
use axum::body::{Body, HttpBody as _};
use axum::extract::rejection::{JsonRejection, PathRejection, QueryRejection};
use axum::extract::{FromRequest, Path, Query, Request, State};
use axum::http::{HeaderName, StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use futures_util::stream::BoxStream;
use futures_util::{Stream, StreamExt};

use crate::handlers::{error_response, shutting_down_response};
use crate::streaming::HEARTBEAT_INTERVAL;
use crate::types::AppState;

pub use wire::{
    CancelRunRequest, ListRunsQuery, ListRunsResponse, ListSessionsQuery, ListSessionsResponse,
    RunEventsQuery, RunSummary, SessionEventsQuery, SessionSummary,
};

/// The event a reader saw last on a session's stream, as the session's
/// journal places it.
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
        .route("/aura/runs", get(list_runs))
        .route("/aura/runs/{id}", get(get_run))
        .route(
            "/aura/runs/{id}/events",
            get(run_events).head(head_run_events),
        )
        .route("/aura/runs/{id}/cancel", post(cancel_run))
}

/// `GET /aura/sessions`: one page of the sessions the query selects, as a
/// [`ListSessionsResponse`].
async fn list_sessions(
    State(state): State<Arc<AppState>>,
    query: Result<Query<ListSessionsQuery>, QueryRejection>,
) -> Response {
    let Query(query) = match query {
        Ok(query) => query,
        Err(rejection) => return refused_query(&rejection),
    };
    match state.runtime.sessions(&SessionQuery::from(query)).await {
        Ok(page) => Json(ListSessionsResponse::from(&page)).into_response(),
        Err(error) => store_fault(&error),
    }
}

/// `GET /aura/sessions/{id}`: the session's [`SessionSummary`], or 404 for a
/// session the run store has no run of.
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
/// A reader with no `after_id` and `after_seq` reads from the start of what
/// the store holds, and one whose pair names an event the session's journal
/// has reads on after that event. A pair naming an event the journal does
/// not have leaves the reader's place on the stream unknown, so its stream
/// opens with one gap and then sends everything the store holds.
///
/// A session the run store has no run of is a 404, as on [`get_session`].
/// Attaching opens a session and writes to its journal, so an id nobody has
/// run on is refused before that. A claim on a session that has a claimant
/// is a 409 that names the claimant.
async fn session_events(
    State(state): State<Arc<AppState>>,
    id: Result<Path<SessionId>, PathRejection>,
    query: Result<Query<SessionEventsQuery>, QueryRejection>,
) -> Response {
    let (id, query, last_seen) = match session_for_events(&state, id, query).await {
        Ok(request) => request,
        Err(refusal) => return refusal,
    };
    let from = match last_seen.number() {
        Some(seen) => Cursor::After(seen),
        None => Cursor::Start,
    };
    match state.runtime.attach(&id, query.attach(from)).await {
        Ok(subscription) => event_stream(&state, subscription, last_seen, None, None),
        Err(error) => refused_attach(&error),
    }
}

/// `HEAD /aura/sessions/{id}/events`: what [`session_events`] answers before
/// it attaches, with no body. It attaches nothing, so it writes nothing to
/// the session's journal; axum would otherwise send a `HEAD` to the `GET`
/// handler and drop its body.
async fn head_session_events(
    State(state): State<Arc<AppState>>,
    id: Result<Path<SessionId>, PathRejection>,
    query: Result<Query<SessionEventsQuery>, QueryRejection>,
) -> Response {
    match session_for_events(&state, id, query).await {
        Ok(_) => sse_response(Body::empty()),
        Err(refusal) => refusal,
    }
}

/// The session, the query and the reader's last event of a session events
/// request, or the response that refuses it: a path or query that does not
/// parse, a session with no run, or a store fault.
async fn session_for_events(
    state: &AppState,
    id: Result<Path<SessionId>, PathRejection>,
    query: Result<Query<SessionEventsQuery>, QueryRejection>,
) -> Result<(SessionId, SessionEventsQuery, LastSeenEvent), Response> {
    let Path(id) = id.map_err(|rejection| refused_path(&rejection))?;
    let Query(query) = query.map_err(|rejection| refused_query(&rejection))?;
    match state.runtime.session(&id).await {
        Ok(Some(_)) => {}
        Ok(None) => return Err(no_session(&id)),
        Err(error) => return Err(store_fault(&error)),
    }
    let last_seen = last_seen_event(state, &id, query.after).await?;
    Ok((id, query, last_seen))
}

/// Where the session's journal places the event the reader names as the
/// last it saw: [`LastSeenEvent::Nothing`] when it names none, and
/// otherwise found or not found at its number, as
/// [`AgentRuntime::event_in_journal_store`](aura::runtime::AgentRuntime::event_in_journal_store)
/// reads it. A store fault is a 500.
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
/// [`ListRunsResponse`].
async fn list_runs(
    State(state): State<Arc<AppState>>,
    query: Result<Query<ListRunsQuery>, QueryRejection>,
) -> Response {
    let Query(query) = match query {
        Ok(query) => query,
        Err(rejection) => return refused_query(&rejection),
    };
    match state.runtime.runs(&RunQuery::from(query)).await {
        Ok(page) => Json(ListRunsResponse::from(&page)).into_response(),
        Err(error) => store_fault(&error),
    }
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

/// `GET /aura/runs/{id}/events`: the run's events as an SSE stream that ends
/// with the run, read by
/// [`AgentRuntime::run_events`](aura::runtime::AgentRuntime::run_events)
/// over the stretch [`RunSnapshot::events_after`] gives for the event the
/// query's `after_id` and `after_seq` name. When it gives none, the stream
/// is empty. The pair is read as on [`session_events`]. A run whose events the journal
/// lost ends with one gap, as [`lost_events_response`] and
/// [`events::events_body`] say. An unknown run is a 404.
async fn run_events(
    State(state): State<Arc<AppState>>,
    id: Result<Path<RunId>, PathRejection>,
    query: Result<Query<RunEventsQuery>, QueryRejection>,
) -> Response {
    match run_events_for_request(&state, id, query).await {
        ControlFlow::Continue((run, last_seen, to, items)) => {
            event_stream(&state, items, last_seen, Some(run), to)
        }
        ControlFlow::Break(response) => response,
    }
}

/// `HEAD /aura/runs/{id}/events`: what [`run_events`] answers, with no body.
async fn head_run_events(
    State(state): State<Arc<AppState>>,
    id: Result<Path<RunId>, PathRejection>,
    query: Result<Query<RunEventsQuery>, QueryRejection>,
) -> Response {
    match run_events_for_request(&state, id, query).await {
        ControlFlow::Continue(_) => sse_response(Body::empty()),
        ControlFlow::Break(response) => response,
    }
}

/// A run events request, read through to the run's events. It breaks with
/// the response the request gets instead, checked in this order: a path or
/// query that does not parse, a run neither the runtime nor the run store
/// holds, a store fault, an empty stream for a run with nothing left to
/// read, or the gap for a run whose events the journal lost. Otherwise it
/// goes on with the run, the reader's last event, the number the stretch
/// read ends at, when it has an end, and the run's events.
async fn run_events_for_request(
    state: &AppState,
    id: Result<Path<RunId>, PathRejection>,
    query: Result<Query<RunEventsQuery>, QueryRejection>,
) -> ControlFlow<
    Response,
    (
        RunId,
        LastSeenEvent,
        Option<SequenceNumber>,
        JournalSubscription,
    ),
> {
    let Path(run) = match id {
        Ok(id) => id,
        Err(rejection) => return ControlFlow::Break(refused_path(&rejection)),
    };
    let Query(query) = match query {
        Ok(query) => query,
        Err(rejection) => return ControlFlow::Break(refused_query(&rejection)),
    };
    // The reader's last event is looked up before the run is read for the
    // stretch. A session's appends are serialized, and each event reaches
    // the run's facts before the next append, so when the lookup finds an
    // event after the run's ending, the run read after it shows the ending.
    // The one event the facts can be behind is the newest, while it is
    // applied: a reader whose last event is the run's ending has read the
    // whole run, and its stream is empty.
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
    let Some(range) = snapshot.events_after(last_seen.number()) else {
        return ControlFlow::Break(sse_response(Body::empty()));
    };
    if let Some(response) = lost_events_response(state, &session, range.to).await {
        return ControlFlow::Break(response);
    }
    let items = state.runtime.run_events(&snapshot, range);
    ControlFlow::Continue((run, last_seen, range.to.map(|event| event.seq), items))
}

/// The run's snapshot, or the 404 or 500 that answers for it.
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
        Err(error) => store_fault(&error),
    }
}

/// The `reason` a cancel request gives, or the response that refuses it.
/// A request with no content type whose body is known to be empty gives
/// none. Any other request is a [`CancelRunRequest`] sent as JSON, which
/// axum's `Json` reads: a body sent with no content type, or with one other
/// than JSON, is a 415 before any of it is read, and JSON that is not a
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

/// The response for a run whose stretch ends at the given last event when
/// the session's journal no longer has that event: the journal store let
/// the event go or forgot the session, and a journal reopened since may
/// number the session from the start. The run's events are gone, so the
/// stream is one `gap` message that resumes after the run's last number,
/// and then it ends. Otherwise a stream could wait for a number a reopened
/// journal will not reach, or end at that number on another event. A store
/// fault is a 500. `None` when the run has no end, or the journal still has
/// its last event.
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

/// The SSE response of an events route: [`events::events_body`] over the
/// given items of a session's stream as [`events::item_for_clients`] leaves
/// them, with the envelope frame and the server's heartbeat. For a reader
/// whose last event the session's journal does not have, the items open
/// with one gap ([`events::opened_with_gap`]).
fn event_stream(
    state: &Arc<AppState>,
    items: impl Stream<Item = JournalItem> + Send + 'static,
    last_seen: LastSeenEvent,
    run: Option<RunId>,
    to: Option<SequenceNumber>,
) -> Response {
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
    let body = events::events_body(
        items,
        events::envelope_frame,
        run,
        to,
        shutdown_with_no_run_going(state),
        Some(HEARTBEAT_INTERVAL),
    );
    sse_response(Body::from_stream(body))
}

/// Resolves once the server has begun shutting down and the runtime has no
/// run going. A clean first phase of the shutdown never ends a stream on
/// its own, and the server waits for every connection, so an events body
/// ends on this.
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

fn refused_attach(error: &AttachError) -> Response {
    match error {
        AttachError::AlreadyClaimed { .. } => {
            error_response(StatusCode::CONFLICT, error.to_string(), "session_claimed")
        }
        AttachError::ShuttingDown => shutting_down_response(),
        AttachError::Store(error) => store_fault(error),
        other => error_response(
            StatusCode::INTERNAL_SERVER_ERROR,
            other.to_string(),
            "internal_error",
        ),
    }
}

fn store_fault(error: &SessionStoreError) -> Response {
    tracing::error!(%error, "the session store failed a runtime API request");
    error_response(
        StatusCode::INTERNAL_SERVER_ERROR,
        format!("the session store failed: {error}"),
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

fn no_run(run: RunId) -> Response {
    error_response(
        StatusCode::NOT_FOUND,
        format!("no run `{run}`"),
        "not_found",
    )
}
