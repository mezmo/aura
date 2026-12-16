//! The runtime's routes, served over a runtime whose runs use test agents,
//! and the events body read over that runtime's subscriptions.

use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use aura::journal::{Cursor, JournalItem};
use aura::runtime::{
    AcceptedStart, AgentForRun, AgentRuntime, AgentState, Attach, ObserverCounts, RunHistory,
    RunTarget, RuntimeStores, StartError, StartRun,
};
use aura::session_store::{
    InMemoryJournalStore, InMemoryRunStore, InMemorySkillInvocationStore, JournalEntry,
    JournalStore, RunFacts, RunFilter, RunStatus, RunStore, SessionFilter, SessionRuns,
    SessionStoreError, StoreFault,
};
use aura_events::agent::AgentEventPayload;
use aura_events::claim::ClaimToken;
use aura_events::run::{
    CancelCause, LifecycleEvent, Liveness, LivenessPolicy, RunMetadata, SessionEventPayload,
    SessionEventRef,
};
use aura_events::{
    EmittingAgent, RunId, SequenceNumber, SessionEventId, SessionId, Timestamp, TokenUsage,
};
use aura_test_utils::mock_agent::{MockAgent, Step, items};
use axum::body::Body;
use axum::http::{HeaderMap, HeaderValue, Request, StatusCode};
use axum::response::Response;
use http_body_util::BodyExt;
use serde_json::{Value, json};
use tokio::sync::Semaphore;
use tower::ServiceExt;

use crate::types::AppState;

/// The chat id the client knows the test's conversation by.
const CHAT: &str = "cs_runtime_api";
/// The agent most tests run.
const AGENT: &str = "solo";
/// The session id of lane 0 of `CHAT`, worked out with Python's
/// `uuid.uuid5`.
const LANE: &str = "cl_6d7fcba806a35e0fadcd31ae56f9e9b0";
/// The SSE comment a heartbeat sends.
const HEARTBEAT: &str = ": heartbeat\n\n";
/// How long a test waits for what it expects before it fails.
const PATIENCE: Duration = Duration::from_secs(20);

fn config(name: &str) -> aura_config::Config {
    aura_config::Config {
        agent: aura_config::AgentConfig {
            name: name.to_owned(),
            ..aura_config::AgentConfig::default()
        },
        ..aura_config::Config::default()
    }
}

fn session_id(id: &str) -> SessionId {
    SessionId::new(id).expect("a session id")
}

fn seq(n: u64) -> SequenceNumber {
    SequenceNumber::try_from(n).expect("a sequence number")
}

type AgentOrError = Result<AgentForRun, aura::BuilderError>;

fn agent_for(run: RunId, agent: MockAgent) -> AgentOrError {
    Ok(AgentForRun {
        agent: Arc::new(agent.for_run(run).with_run_context()),
        attribution: EmittingAgent::single_agent(),
    })
}

/// An agent for `run` that answers `answer`.
fn answering(run: RunId, answer: &str) -> AgentOrError {
    agent_for(
        run,
        MockAgent::scripted(vec![Step::item(items::text(answer))]),
    )
}

/// An agent for `run` that never answers and does not notice a stop.
fn pending(run: RunId) -> AgentOrError {
    agent_for(run, MockAgent::pending())
}

/// An agent for `run` that waits for a permit from `gate`, then answers
/// `answer`.
fn gated(gate: &Arc<Semaphore>, run: RunId, answer: &str) -> AgentOrError {
    let gate = Arc::clone(gate);
    agent_for(
        run,
        MockAgent::scripted(vec![
            Step::effect(move |_| {
                let gate = Arc::clone(&gate);
                async move { gate.acquire().await.expect("the gate stays open").forget() }
            }),
            Step::item(items::text(answer)),
        ]),
    )
}

/// The run store and the journal store of a test's runtime.
struct Stores {
    runs: Arc<InMemoryRunStore>,
    journals: Arc<InMemoryJournalStore>,
}

impl Stores {
    fn new() -> Self {
        Self::with_journals(InMemoryJournalStore::new())
    }

    fn with_journals(journals: InMemoryJournalStore) -> Self {
        Self {
            runs: Arc::new(InMemoryRunStore::new()),
            journals: Arc::new(journals),
        }
    }

    fn for_runtime(&self) -> RuntimeStores {
        RuntimeStores {
            runs: Arc::clone(&self.runs) as Arc<dyn RunStore>,
            journals: Arc::clone(&self.journals) as Arc<dyn JournalStore>,
            skills: Arc::new(InMemorySkillInvocationStore::new()),
        }
    }

    /// Writes an event to each of 100 other sessions, so a journal store
    /// that keeps one session's events forgets `session` entirely, its
    /// newest number included.
    async fn forget_journal_of(&self, session: &str) {
        for n in 0..100 {
            self.journals
                .append(
                    &session_id(&format!("other-{n}")),
                    None,
                    SessionEventId::mint(),
                    None,
                    Timestamp::from_unix_millis(1),
                    SessionEventPayload::Lifecycle(LifecycleEvent::ClaimsExhausted),
                )
                .await
                .expect("the journal keeps the event");
        }
        assert_eq!(
            self.journals
                .latest(&session_id(session))
                .await
                .expect("the journal store answers"),
            None,
            "the journal store forgot the session"
        );
    }
}

/// A state over `configs` whose runtime keeps its runs and journals in
/// `stores`. Each run gets the agent that `agents` returns.
fn state_over<F>(configs: Vec<aura_config::Config>, stores: &Stores, agents: F) -> Arc<AppState>
where
    F: Fn(&aura_config::Config, RunId) -> AgentOrError + Send + Sync + 'static,
{
    state_over_runtime_stores(configs, stores.for_runtime(), agents)
}

/// A state over `configs` whose runtime keeps its runs, journals and skill
/// logs in the given stores. Each run gets the agent that `agents` returns.
fn state_over_runtime_stores<F>(
    configs: Vec<aura_config::Config>,
    runtime_stores: RuntimeStores,
    agents: F,
) -> Arc<AppState>
where
    F: Fn(&aura_config::Config, RunId) -> AgentOrError + Send + Sync + 'static,
{
    let mut state = AppState::for_tests(configs);
    state.runtime = Arc::new(AgentRuntime::over_agents(
        Arc::clone(&state.configs),
        state.default_agent.clone(),
        runtime_stores,
        agents,
    ));
    Arc::new(state)
}

/// A run store that holds each write of an ended run's facts until its gate
/// gives a permit.
struct RunStoreHoldingEndings {
    inner: Arc<InMemoryRunStore>,
    gate: Arc<Semaphore>,
    /// How many writes of an ended run's facts have begun.
    ending_writes: AtomicUsize,
}

#[async_trait::async_trait]
impl RunStore for RunStoreHoldingEndings {
    async fn put(&self, facts: &RunFacts) -> Result<(), SessionStoreError> {
        if facts.run().status.is_terminal() {
            self.ending_writes.fetch_add(1, Ordering::SeqCst);
            self.gate
                .acquire()
                .await
                .expect("the gate stays open")
                .forget();
        }
        self.inner.put(facts).await
    }

    async fn get(&self, run: &RunId) -> Result<Option<RunFacts>, SessionStoreError> {
        self.inner.get(run).await
    }

    async fn list(&self, filter: &RunFilter) -> Result<Vec<RunFacts>, SessionStoreError> {
        self.inner.list(filter).await
    }

    async fn run_with_idempotency_key(
        &self,
        key: &aura_events::idempotency::IdempotencyKey,
    ) -> Result<Option<RunFacts>, SessionStoreError> {
        self.inner.run_with_idempotency_key(key).await
    }

    async fn newest_per_session(
        &self,
        filter: &SessionFilter,
    ) -> Result<Vec<SessionRuns>, SessionStoreError> {
        self.inner.newest_per_session(filter).await
    }
}

/// A state over the one agent `AGENT`, whose `n`th run answers `answer n`.
fn answering_state(stores: &Stores) -> Arc<AppState> {
    let count_of_runs = AtomicUsize::new(0);
    state_over(vec![config(AGENT)], stores, move |_, run| {
        let n = count_of_runs.fetch_add(1, Ordering::SeqCst) + 1;
        answering(run, &format!("answer {n}"))
    })
}

/// A state over the one agent `AGENT`, each of whose runs waits on `gate`.
fn gated_state(stores: &Stores, gate: &Arc<Semaphore>) -> Arc<AppState> {
    let gate = Arc::clone(gate);
    state_over(vec![config(AGENT)], stores, move |_, run| {
        gated(&gate, run, "late answer")
    })
}

async fn send(state: &Arc<AppState>, request: Request<Body>) -> Response {
    super::routes()
        .with_state(Arc::clone(state))
        .oneshot(request)
        .await
        .expect("the router answers")
}

async fn get(state: &Arc<AppState>, uri: &str) -> Response {
    send(
        state,
        Request::get(uri).body(Body::empty()).expect("a request"),
    )
    .await
}

/// `POST /aura/runs/{run}/cancel` with no body and no content type.
async fn cancel(state: &Arc<AppState>, run: RunId) -> Response {
    send(
        state,
        Request::post(format!("/aura/runs/{run}/cancel"))
            .body(Body::empty())
            .expect("a request"),
    )
    .await
}

/// `POST /aura/runs/{run}/cancel` with `body`, sent as `content_type`, or
/// with no content type for `None`.
async fn cancel_with(
    state: &Arc<AppState>,
    run: RunId,
    content_type: Option<&str>,
    body: &str,
) -> Response {
    let mut request = Request::post(format!("/aura/runs/{run}/cancel"));
    if let Some(content_type) = content_type {
        request = request.header("content-type", content_type);
    }
    send(
        state,
        request
            .body(Body::from(body.to_owned()))
            .expect("a request"),
    )
    .await
}

async fn body_text(response: Response) -> String {
    let bytes = tokio::time::timeout(
        PATIENCE,
        axum::body::to_bytes(response.into_body(), usize::MAX),
    )
    .await
    .expect("the body ends in time")
    .expect("the body reads");
    String::from_utf8(bytes.to_vec()).expect("UTF-8")
}

async fn json_body(response: Response) -> Value {
    let text = body_text(response).await;
    serde_json::from_str(&text).unwrap_or_else(|error| panic!("not JSON ({error}): {text}"))
}

/// The status, and the message and type of the OpenAI error envelope.
async fn refusal(response: Response) -> (StatusCode, String, String) {
    let status = response.status();
    let body = json_body(response).await;
    let text_at = |field: &str| {
        body["error"][field]
            .as_str()
            .unwrap_or_else(|| panic!("the error envelope has a `{field}`: {body}"))
            .to_owned()
    };
    (status, text_at("message"), text_at("type"))
}

async fn start(state: &Arc<AppState>, start: StartRun) -> RunId {
    state.runtime.start(start).await.expect("the run starts")
}

/// Starts the given run on a session whose last run has just ended. The
/// run store has a run's ending a moment before the runtime frees its
/// session, so a start right after [`ended`] is tried again while the
/// runtime still holds that run.
async fn start_next(state: &Arc<AppState>, start: impl Fn() -> StartRun) -> RunId {
    tokio::time::timeout(PATIENCE, async {
        loop {
            match state.runtime.start(start()).await {
                Err(StartError::RunInProgress(_)) => {
                    tokio::time::sleep(Duration::from_millis(1)).await;
                }
                started => return started.expect("the run starts"),
            }
        }
    })
    .await
    .expect("the session's last run frees it in time")
}

/// A run of `q` by the default agent on a lane of `chat`.
fn on_chat(chat: &str) -> StartRun {
    StartRun {
        target: RunTarget::Conversation {
            chat: session_id(chat),
        },
        ..StartRun::new("q")
    }
}

/// A run of `q` by the default agent on the plain session `session`.
fn on_session(session: &str) -> StartRun {
    StartRun {
        target: RunTarget::Session(session_id(session)),
        ..StartRun::new("q")
    }
}

/// A run of `q` by `agent` on the plain session `session`.
fn by_agent_on_session(agent: &str, session: &str) -> StartRun {
    StartRun {
        agent: Some(agent.to_owned()),
        ..on_session(session)
    }
}

/// What the run store holds for `run`.
async fn stored_facts(state: &Arc<AppState>, run: RunId) -> Option<RunFacts> {
    state
        .runtime
        .list(&RunFilter::default())
        .await
        .expect("the run store lists runs")
        .into_iter()
        .find(|facts| facts.run().run_id == run)
}

/// Waits until the run store holds `run` with a status `wanted` accepts,
/// and returns what it holds.
async fn until_stored(
    state: &Arc<AppState>,
    run: RunId,
    wanted: impl Fn(RunStatus) -> bool,
) -> RunFacts {
    tokio::time::timeout(PATIENCE, async {
        loop {
            if let Some(facts) = stored_facts(state, run).await
                && wanted(facts.run().status)
            {
                return facts;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("the run store has the run's facts in time")
}

async fn running(state: &Arc<AppState>, run: RunId) -> RunFacts {
    until_stored(state, run, |status| status == RunStatus::Running).await
}

async fn ended(state: &Arc<AppState>, run: RunId) -> RunFacts {
    until_stored(state, run, |status| status.is_terminal()).await
}

/// The sequence number of the run's newest event, from its stored facts.
fn latest_event_of(facts: &RunFacts) -> u64 {
    facts.run().latest_event.seq.get()
}

/// Waits until `check` holds.
async fn eventually(what: &str, check: impl Fn() -> bool) {
    tokio::time::timeout(PATIENCE, async {
        while !check() {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .unwrap_or_else(|_| panic!("{what}, in time"));
}

/// The run's terminal event, read from the start of its session's stream.
async fn ending_of(state: &Arc<AppState>, session: &str, run: RunId) -> LifecycleEvent {
    let mut witness = state
        .runtime
        .attach(
            &session_id(session),
            Attach::collecting().from(Cursor::Start),
        )
        .await
        .expect("the witness attaches");
    tokio::time::timeout(PATIENCE, async {
        while let Some(item) = futures_util::StreamExt::next(&mut witness).await {
            if let JournalItem::Recorded(event) = item
                && event.run_id == Some(run)
                && let SessionEventPayload::Lifecycle(lifecycle) = &event.payload
                && lifecycle.ends_run()
            {
                return lifecycle.clone();
            }
        }
        panic!("the session's stream ended before the run did");
    })
    .await
    .expect("the run's ending is on the stream in time")
}

/// The given event as a summary writes it: its id and its number.
fn written_event(event: SessionEventRef) -> Value {
    json!({ "id": event.id.to_string(), "seq": event.seq.get() })
}

/// The query string that names the given event as the last one seen.
fn after_query(event: SessionEventRef) -> String {
    format!("after_id={}&after_seq={}", event.id, event.seq)
}

/// The query string that names the event a summary wrote as the last one
/// seen. Panics unless the summary wrote it as an object with its id and
/// its number.
fn after_query_from_summary(written: &Value) -> String {
    let id = written["id"]
        .as_str()
        .unwrap_or_else(|| panic!("the event has an id: {written}"));
    let seq = written["seq"]
        .as_u64()
        .unwrap_or_else(|| panic!("the event has a number: {written}"));
    format!("after_id={id}&after_seq={seq}")
}

/// The summary of the run the given facts describe: a run by `AGENT` that
/// answered and finished, with no observers, and with `started_at` and
/// `ended_at` as `normalised_run` leaves them.
fn finished_run_summary(facts: &RunFacts, session: &str, client_session: Option<&str>) -> Value {
    json!({
        "run_id": facts.run().run_id.to_string(),
        "agent": AGENT,
        "status": "finished",
        "liveness": { "policy": "cancel", "grace_ms": 0 },
        "started_at": "<started_at>",
        "ended_at": "<ended_at>",
        "usage": { "prompt_tokens": 0, "completion_tokens": 0, "total_tokens": 0 },
        "first_event": written_event(facts.run().first_event),
        "latest_event": written_event(facts.run().latest_event),
        "pending_approvals": [],
        "checkpoint": null,
        "session_id": session,
        "client_session_id": client_session,
        "observers": { "collecting": 0, "claiming": 0, "present": 0 },
        "metadata": {},
    })
}

/// The summary of a session with no observers and one run, by `AGENT`, that
/// answered and finished. The given facts describe that run, and its ending
/// is the session's newest event.
fn done_session_summary(session: &str, client_session: Option<&str>, facts: &RunFacts) -> Value {
    json!({
        "session_id": session,
        "client_session_id": client_session,
        "agent": AGENT,
        "state": "done",
        "current_run": null,
        "last_run": facts.run().run_id.to_string(),
        "latest_event": written_event(facts.run().latest_event),
        "observers": { "collecting": 0, "claiming": 0, "present": 0 },
    })
}

/// A run summary with the times in `started_at` and `ended_at` replaced by
/// the placeholders `"<started_at>"` and `"<ended_at>"`. A null `ended_at`
/// stays null. Panics unless `started_at` is a time and `ended_at` a time
/// or null.
fn normalised_run(mut summary: Value) -> Value {
    assert!(
        summary["started_at"].is_u64(),
        "started_at is a time: {summary}"
    );
    summary["started_at"] = json!("<started_at>");
    let ended_at = &summary["ended_at"];
    assert!(
        ended_at.is_u64() || ended_at.is_null(),
        "ended_at is a time or null: {summary}"
    );
    if ended_at.is_u64() {
        summary["ended_at"] = json!("<ended_at>");
    }
    summary
}

/// A run listing with each run as `normalised_run` leaves it.
fn normalised_runs(mut listing: Value) -> Value {
    let runs = listing["runs"]
        .as_array_mut()
        .unwrap_or_else(|| panic!("a run listing has runs"));
    for run in runs.iter_mut() {
        *run = normalised_run(run.take());
    }
    listing
}

fn session_ids_of(listing: &Value) -> Vec<String> {
    listing["sessions"]
        .as_array()
        .unwrap_or_else(|| panic!("a session listing has sessions: {listing}"))
        .iter()
        .map(|session| {
            session["session_id"]
                .as_str()
                .expect("a session id")
                .to_owned()
        })
        .collect()
}

fn run_ids_of(listing: &Value) -> Vec<String> {
    listing["runs"]
        .as_array()
        .unwrap_or_else(|| panic!("a run listing has runs: {listing}"))
        .iter()
        .map(|run| run["run_id"].as_str().expect("a run id").to_owned())
        .collect()
}

/// One SSE message as a client reads it: its `event:` name, if it has one,
/// and its data as JSON.
#[derive(Clone, Debug, PartialEq)]
struct SseMessage {
    event: Option<String>,
    data: Value,
}

/// The value of an SSE line for `name`: what follows its colon, less one
/// leading space.
fn field_of<'a>(line: &'a str, name: &str) -> Option<&'a str> {
    let value = line.strip_prefix(name)?.strip_prefix(':')?;
    Some(value.strip_prefix(' ').unwrap_or(value))
}

/// The message in one SSE frame. Panics unless the frame ends in a blank
/// line and holds one `data:` line, after one `event:` line or none.
fn message_of(frame: &str) -> SseMessage {
    let text = frame
        .strip_suffix("\n\n")
        .unwrap_or_else(|| panic!("a frame ends in a blank line: {frame:?}"));
    let mut lines = text.split('\n');
    let first = lines.next().unwrap_or_default();
    let (event, data_line) = match field_of(first, "event") {
        Some(name) => (Some(name.to_owned()), lines.next().unwrap_or_default()),
        None => (None, first),
    };
    let data =
        field_of(data_line, "data").unwrap_or_else(|| panic!("a frame has a data line: {frame:?}"));
    assert_eq!(lines.next(), None, "a frame has one data line: {frame:?}");
    SseMessage {
        event,
        data: serde_json::from_str(data)
            .unwrap_or_else(|error| panic!("the data is JSON ({error}): {frame:?}")),
    }
}

/// The given message with an event's time and id, and an observer's id,
/// replaced by the placeholders `"<at>"`, `"<id>"` and `"<observer>"`.
/// Panics if an event's time is not a number, or an event's id or an
/// observer's id is not a string.
fn normalised(mut message: SseMessage) -> SseMessage {
    if matches!(message.event.as_deref(), None | Some("unknown")) {
        assert!(
            message.data["at"].is_u64(),
            "an event's time is a number: {}",
            message.data
        );
        message.data["at"] = json!("<at>");
    }
    if message.event.is_none() {
        assert!(
            message.data["id"].is_string(),
            "an event's id is a string: {}",
            message.data
        );
        message.data["id"] = json!("<id>");
    }
    if message.data.pointer("/payload/event/observer/id").is_some() {
        let id = &mut message.data["payload"]["event"]["observer"]["id"];
        assert!(id.is_string(), "an observer's id is a string: {id}");
        *id = json!("<observer>");
    }
    message
}

/// An event's message as `normalised` leaves it.
fn envelope(session: &str, run: Option<RunId>, seq: u64, payload: Value) -> SseMessage {
    let mut data = json!({
        "session_id": session,
        "id": "<id>",
        "seq": seq,
        "at": "<at>",
        "payload": payload,
    });
    if let Some(run) = run {
        data["run_id"] = json!(run.to_string());
    }
    SseMessage { event: None, data }
}

/// The payload of the `Accepted` of a run by `agent` on `session`, which
/// names its lane when `session` is `LANE`.
fn accepted_payload(agent: &str, session: &str) -> Value {
    let mut accepted = json!({
        "type": "accepted",
        "agent": agent,
        "liveness": { "policy": "cancel", "grace_ms": 0 },
        "prompt": "q",
    });
    if session == LANE {
        accepted["lane"] = json!({ "chat": CHAT, "number": 0 });
    }
    json!({ "kind": "lifecycle", "event": accepted })
}

fn started_payload(agent: &str) -> Value {
    json!({
        "kind": "lifecycle",
        "event": {
            "type": "started",
            "agent": agent,
            "prompt": "q",
            "liveness": { "policy": "cancel", "grace_ms": 0 },
        },
    })
}

fn finished_payload() -> Value {
    json!({
        "kind": "lifecycle",
        "event": { "type": "finished", "prompt_tokens": 0, "completion_tokens": 0, "total_tokens": 0 },
    })
}

/// The six events of `run` by `agent` on `session`, which answered
/// `answer` and finished, from its `Accepted` at `first`.
fn answered_run_by(
    agent: &str,
    session: &str,
    run: RunId,
    first: u64,
    answer: &str,
) -> Vec<SseMessage> {
    let agent_event = |payload: Value| json!({ "kind": "agent", "event": { "agent": { "agent_id": "main" }, "payload": payload } });
    vec![
        envelope(session, Some(run), first, accepted_payload(agent, session)),
        envelope(session, Some(run), first + 1, started_payload(agent)),
        envelope(
            session,
            Some(run),
            first + 2,
            agent_event(json!({ "type": "session_info", "model": "test/fake" })),
        ),
        envelope(
            session,
            Some(run),
            first + 3,
            agent_event(json!({ "type": "text_delta", "content": answer })),
        ),
        envelope(
            session,
            Some(run),
            first + 4,
            agent_event(json!({
                "type": "usage",
                "prompt_tokens": 0,
                "completion_tokens": 0,
                "total_tokens": 0,
            })),
        ),
        envelope(session, Some(run), first + 5, finished_payload()),
    ]
}

/// As `answered_run_by`, for a run by `AGENT`.
fn answered_run(session: &str, run: RunId, first: u64, answer: &str) -> Vec<SseMessage> {
    answered_run_by(AGENT, session, run, first, answer)
}

/// The message of an observer attaching to `session`, as `normalised`
/// leaves it.
fn observer_attached(session: &str, run: Option<RunId>, seq: u64) -> SseMessage {
    envelope(
        session,
        run,
        seq,
        json!({
            "kind": "lifecycle",
            "event": {
                "type": "observer_attached",
                "observer": { "id": "<observer>", "kind": "collecting", "presence": false },
            },
        }),
    )
}

/// A gap message that resumes at the given number.
fn gap_resuming_at(resumed_at: u64) -> SseMessage {
    SseMessage {
        event: Some("gap".to_owned()),
        data: json!({ "resumed_at": resumed_at }),
    }
}

/// The sequence number of each of the given messages, as sent. A gap is
/// given as `{"gap": n}`, where n is the number it resumes at.
/// A `stream_closing` message with the given reason and the given event to
/// resume after.
fn stream_closing(reason: &str, resume_after: Option<Value>) -> SseMessage {
    let mut data = json!({ "reason": reason });
    if let Some(resume_after) = resume_after {
        data["resume_after"] = resume_after;
    }
    SseMessage {
        event: Some("stream_closing".to_owned()),
        data,
    }
}

fn message_numbers(messages: &[SseMessage]) -> Vec<Value> {
    messages
        .iter()
        .map(|message| match message.event.as_deref() {
            Some("gap") => json!({ "gap": message.data["resumed_at"] }),
            _ => message.data["seq"].clone(),
        })
        .collect()
}

/// Reads an SSE body as a client does, one message at a time, leaving out
/// heartbeat comments.
struct SseReader {
    body: Body,
    /// Text read past the last whole frame.
    unread: String,
}

impl SseReader {
    fn new(response: Response) -> Self {
        Self {
            body: response.into_body(),
            unread: String::new(),
        }
    }

    /// The next whole frame, or `None` once the body ends.
    async fn next_frame(&mut self) -> Option<String> {
        loop {
            if let Some(end) = self.unread.find("\n\n") {
                return Some(self.unread.drain(..end + 2).collect());
            }
            let Some(frame) = self.body.frame().await else {
                assert!(
                    self.unread.is_empty(),
                    "the body ended inside a frame: {:?}",
                    self.unread
                );
                return None;
            };
            if let Ok(data) = frame.expect("the body reads").into_data() {
                self.unread
                    .push_str(std::str::from_utf8(&data).expect("UTF-8"));
            }
        }
    }

    /// The next message, or `None` once the body ends.
    async fn next_unbounded(&mut self) -> Option<SseMessage> {
        loop {
            match self.next_frame().await {
                Some(frame) if frame == HEARTBEAT => {}
                Some(frame) => return Some(message_of(&frame)),
                None => return None,
            }
        }
    }

    /// The next message, or `None` once the body ends. Panics if neither
    /// comes within `PATIENCE`.
    async fn next(&mut self) -> Option<SseMessage> {
        tokio::time::timeout(PATIENCE, self.next_unbounded())
            .await
            .expect("the body sends a message or ends in time")
    }

    /// The next `count` messages.
    async fn take(&mut self, count: usize) -> Vec<SseMessage> {
        let mut messages = Vec::with_capacity(count);
        for _ in 0..count {
            messages.push(self.next().await.expect("the body is still open"));
        }
        messages
    }

    /// Every message up to the end of the body. Panics if the body has not
    /// ended within `PATIENCE`.
    async fn rest(&mut self) -> Vec<SseMessage> {
        tokio::time::timeout(PATIENCE, async {
            let mut messages = Vec::new();
            while let Some(message) = self.next_unbounded().await {
                messages.push(message);
            }
            messages
        })
        .await
        .expect("the body ends in time")
    }

    /// Asserts that for `wait` the body neither sends a message nor ends.
    async fn is_quiet_for(&mut self, wait: Duration) {
        match tokio::time::timeout(wait, self.next_unbounded()).await {
            Err(_) => {}
            Ok(Some(message)) => panic!("the body sent {message:?}"),
            Ok(None) => panic!("the body ended"),
        }
    }

    /// Waits for the next heartbeat, leaving out messages, and returns when
    /// it came. `PATIENCE` is longer than the route's 15s heartbeat period,
    /// so under paused time the heartbeat comes before the wait gives up.
    async fn next_heartbeat(&mut self) -> tokio::time::Instant {
        tokio::time::timeout(PATIENCE, async {
            loop {
                match self.next_frame().await {
                    Some(frame) if frame == HEARTBEAT => return tokio::time::Instant::now(),
                    Some(_) => {}
                    None => panic!("the body ended before a heartbeat"),
                }
            }
        })
        .await
        .expect("a heartbeat comes in time")
    }
}

/// A start's messages: one user message, `q`.
fn prompt() -> Value {
    json!([{ "role": "user", "content": "q" }])
}

/// `POST /aura/runs` with the given body, sent as JSON.
async fn post_start(state: &Arc<AppState>, body: &Value) -> Response {
    post_start_with(state, Some("application/json"), &body.to_string()).await
}

/// `POST /aura/runs` with the given body, sent as JSON through every layer
/// the server puts in front of its routes.
async fn post_start_through_the_server(state: &Arc<AppState>, body: &Value) -> Response {
    crate::server::api_router(state, true, None)
        .oneshot(
            Request::post("/aura/runs")
                .header("content-type", "application/json")
                .body(Body::from(body.to_string()))
                .expect("a request"),
        )
        .await
        .expect("the server answers")
}

/// `POST /aura/runs` with the given text as the body and the given
/// content type (`None` sends no content type).
async fn post_start_with(
    state: &Arc<AppState>,
    content_type: Option<&str>,
    body: &str,
) -> Response {
    let mut request = Request::post("/aura/runs");
    if let Some(content_type) = content_type {
        request = request.header("content-type", content_type);
    }
    send(
        state,
        request
            .body(Body::from(body.to_owned()))
            .expect("a request"),
    )
    .await
}

/// `POST /aura/runs` with the given JSON body and extra headers.
async fn post_start_with_headers(
    state: &Arc<AppState>,
    body: &Value,
    headers: HeaderMap,
) -> Response {
    let mut request = Request::post("/aura/runs")
        .header("content-type", "application/json")
        .body(Body::from(body.to_string()))
        .expect("a request");
    request.headers_mut().extend(headers);
    send(state, request).await
}

/// One `x-aura-metadata` header per given value, in order.
fn metadata_headers(values: &[&str]) -> HeaderMap {
    let mut headers = HeaderMap::new();
    for value in values {
        headers.append(
            "x-aura-metadata",
            HeaderValue::from_str(value).expect("a header value"),
        );
    }
    headers
}

/// The given pairs as a run's metadata.
fn pairs(pairs: &[(&str, &str)]) -> RunMetadata {
    pairs
        .iter()
        .map(|(key, value)| ((*key).to_owned(), (*value).to_owned()))
        .collect()
}

/// `POST /aura/runs` with the given body, retried while it gets 409
/// `session_busy`. A session stays busy for a moment after the run store
/// records its last run's ending.
async fn post_start_once_the_session_is_free(state: &Arc<AppState>, body: &Value) -> Response {
    tokio::time::timeout(PATIENCE, async {
        loop {
            let response = post_start(state, body).await;
            if response.status() != StatusCode::CONFLICT {
                return response;
            }
            let (_, message, kind) = refusal(response).await;
            assert_eq!(kind, "session_busy", "{message}");
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
    })
    .await
    .expect("the session's last run frees it in time")
}

/// The run summary from a start's response. Panics unless it was a 202.
async fn accepted_summary(response: Response) -> Value {
    let status = response.status();
    let body = json_body(response).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{body}");
    body
}

/// The run id in a summary.
fn run_in(summary: &Value) -> RunId {
    summary["run_id"]
        .as_str()
        .unwrap_or_else(|| panic!("a summary names its run: {summary}"))
        .parse()
        .expect("a run id")
}

/// The session id in a summary.
fn session_in(summary: &Value) -> String {
    summary["session_id"]
        .as_str()
        .unwrap_or_else(|| panic!("a summary names its session: {summary}"))
        .to_owned()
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

/// The run store's runs for the given session.
async fn stored_runs_on(state: &Arc<AppState>, session: &str) -> Vec<RunFacts> {
    state
        .runtime
        .list(&RunFilter::default())
        .await
        .expect("the run store lists runs")
        .into_iter()
        .filter(|facts| facts.session_id().as_str() == session)
        .collect()
}

/// Like `answered_run_by`, for a run of `agent` with `Continue` and no
/// grace, the default when a start has no `liveness_policy`.
fn answered_continuing_run_by(
    agent: &str,
    session: &str,
    run: RunId,
    first: u64,
    answer: &str,
) -> Vec<SseMessage> {
    let mut messages = answered_run_by(agent, session, run, first, answer);
    for message in &mut messages[..2] {
        message.data["payload"]["event"]["liveness"]["policy"] = json!("continue");
    }
    messages
}

fn assert_event_stream(response: &Response) {
    assert_eq!(response.status(), StatusCode::OK);
    let content_type = response.headers()["content-type"]
        .to_str()
        .expect("a text content type");
    assert!(
        content_type.starts_with("text/event-stream"),
        "{content_type}"
    );
    assert_eq!(response.headers()["x-accel-buffering"], "no");
}

mod summaries {
    use super::*;

    /// The run's summary compared key for key, so a key added to or renamed
    /// in the record's details fails it.
    #[tokio::test]
    async fn a_run_on_a_lane_reads_as_its_whole_summary() {
        let stores = Stores::new();
        let state = answering_state(&stores);
        let run = start(&state, on_chat(CHAT)).await;
        let facts = ended(&state, run).await;

        let response = get(&state, &format!("/aura/runs/{run}")).await;
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(
            normalised_run(json_body(response).await),
            json!({
                "run_id": run.to_string(),
                "agent": "solo",
                "status": "finished",
                "liveness": { "policy": "cancel", "grace_ms": 0 },
                "started_at": "<started_at>",
                "ended_at": "<ended_at>",
                "usage": { "prompt_tokens": 0, "completion_tokens": 0, "total_tokens": 0 },
                "first_event": written_event(facts.run().first_event),
                "latest_event": written_event(facts.run().latest_event),
                "pending_approvals": [],
                "checkpoint": null,
                "session_id": LANE,
                "client_session_id": "cs_runtime_api",
                "observers": { "collecting": 0, "claiming": 0, "present": 0 },
                "metadata": {},
            })
        );
    }

    /// A summary writes each event it names as an object with the event's
    /// id and its number: the run's `Accepted` is event 1 and its ending
    /// event 6, which is also the session's newest.
    #[tokio::test]
    async fn a_summary_names_each_event_by_its_id_and_number() {
        let stores = Stores::new();
        let state = answering_state(&stores);
        let run = start(&state, on_session("s1")).await;
        let facts = ended(&state, run).await;
        let (first, latest) = (facts.run().first_event, facts.run().latest_event);
        assert_eq!((first.seq, latest.seq), (seq(1), seq(6)));

        let run_summary = json_body(get(&state, &format!("/aura/runs/{run}")).await).await;
        assert_eq!(
            run_summary["first_event"],
            json!({ "id": first.id.to_string(), "seq": 1 })
        );
        assert_eq!(
            run_summary["latest_event"],
            json!({ "id": latest.id.to_string(), "seq": 6 })
        );
        let session_summary = json_body(get(&state, "/aura/sessions/s1").await).await;
        assert_eq!(
            session_summary["latest_event"],
            json!({ "id": latest.id.to_string(), "seq": 6 })
        );
    }

    /// The run's ending is the session's newest event.
    #[tokio::test]
    async fn a_session_on_a_lane_reads_as_its_whole_summary() {
        let stores = Stores::new();
        let state = answering_state(&stores);
        let run = start(&state, on_chat(CHAT)).await;
        let facts = ended(&state, run).await;

        let response = get(&state, &format!("/aura/sessions/{LANE}")).await;
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(
            json_body(response).await,
            json!({
                "session_id": LANE,
                "client_session_id": "cs_runtime_api",
                "agent": "solo",
                "state": "done",
                "current_run": null,
                "last_run": run.to_string(),
                "latest_event": written_event(facts.run().latest_event),
                "observers": { "collecting": 0, "claiming": 0, "present": 0 },
            })
        );
    }

    /// A session on a lane and a plain session, in session-id order. The
    /// plain session is not a conversation's, so it has no client session
    /// id.
    #[tokio::test]
    async fn the_session_listing_reads_as_its_whole_body() {
        let stores = Stores::new();
        let state = answering_state(&stores);
        let on_lane = start(&state, on_chat(CHAT)).await;
        let on_lane = ended(&state, on_lane).await;
        let on_plain = start(&state, on_session("s1")).await;
        let on_plain = ended(&state, on_plain).await;

        let response = get(&state, "/aura/sessions").await;
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(
            json_body(response).await,
            json!({
                "sessions": [
                    done_session_summary(LANE, Some(CHAT), &on_lane),
                    done_session_summary("s1", None, &on_plain),
                ],
                "next_cursor": null,
            })
        );
    }

    #[tokio::test]
    async fn the_run_listing_reads_as_its_whole_body() {
        let stores = Stores::new();
        let state = answering_state(&stores);
        let on_lane = start(&state, on_chat(CHAT)).await;
        let on_lane = ended(&state, on_lane).await;
        let on_plain = start(&state, on_session("s1")).await;
        let on_plain = ended(&state, on_plain).await;

        let response = get(&state, "/aura/runs").await;
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(
            normalised_runs(json_body(response).await),
            json!({
                "runs": [
                    finished_run_summary(&on_lane, LANE, Some(CHAT)),
                    finished_run_summary(&on_plain, "s1", None),
                ],
                "next_cursor": null,
            })
        );
    }

    /// The chat id has a `:` and a `/` in it. The lane's session id is
    /// still `cl_` and 32 hex digits, so a client puts it in a path as it
    /// is.
    #[tokio::test]
    async fn a_lane_of_a_chat_with_a_colon_and_a_slash_reads_through_the_path() {
        let stores = Stores::new();
        let state = answering_state(&stores);
        let run = start(&state, on_chat("c:1/2")).await;
        ended(&state, run).await;
        // Worked out with Python's `uuid.uuid5`.
        let lane = "cl_22bd20a806c159b8ada3f5eb258d7799";

        let session = json_body(get(&state, &format!("/aura/sessions/{lane}")).await).await;
        assert_eq!(session["session_id"], lane);
        assert_eq!(session["client_session_id"], "c:1/2");
        assert_eq!(session["agent"], AGENT);

        let runs = json_body(get(&state, &format!("/aura/runs?session_id={lane}")).await).await;
        assert_eq!(run_ids_of(&runs), [run.to_string()]);

        let response = get(&state, &format!("/aura/sessions/{lane}/events")).await;
        assert_event_stream(&response);
        let first = SseReader::new(response).next().await.expect("a message");
        assert_eq!(first.data["session_id"], lane);
    }

    /// A second run on a chat while the first is still going runs on another
    /// session, and both summaries name the chat.
    #[tokio::test]
    async fn overlapping_runs_on_a_chat_go_on_two_sessions() {
        let stores = Stores::new();
        let gate = Arc::new(Semaphore::new(0));
        let state = gated_state(&stores, &gate);
        let home = start(&state, on_chat(CHAT)).await;
        running(&state, home).await;
        let second = start(&state, on_chat(CHAT)).await;
        let second_facts = running(&state, second).await;

        let home_summary = json_body(get(&state, &format!("/aura/runs/{home}")).await).await;
        assert_eq!(home_summary["session_id"], LANE);
        assert_eq!(home_summary["client_session_id"], CHAT);
        let second_summary = json_body(get(&state, &format!("/aura/runs/{second}")).await).await;
        assert_eq!(
            second_summary["session_id"],
            second_facts.session_id().as_str()
        );
        assert_ne!(second_summary["session_id"], LANE);
        assert_eq!(second_summary["client_session_id"], CHAT);
        gate.add_permits(2);
        ended(&state, home).await;
        ended(&state, second).await;
    }

    /// Once the runtime has let a run go, the run and its session are read
    /// from the stores and show no observers.
    #[tokio::test(start_paused = true)]
    async fn a_run_reads_from_the_store_after_its_retention() {
        let stores = Stores::new();
        let state = answering_state(&stores);
        let run = start(&state, on_chat(CHAT)).await;
        let facts = ended(&state, run).await;

        tokio::time::sleep(aura::runtime::DEFAULT_RETENTION + Duration::from_secs(1)).await;
        eventually("the runtime lets the run go", || {
            state.runtime.facts(&run).is_none()
        })
        .await;

        let response = get(&state, &format!("/aura/runs/{run}")).await;
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(
            normalised_run(json_body(response).await),
            finished_run_summary(&facts, LANE, Some(CHAT))
        );
        let response = get(&state, &format!("/aura/sessions/{LANE}")).await;
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(
            json_body(response).await,
            done_session_summary(LANE, Some(CHAT), &facts)
        );
    }
}

mod listings {
    use super::*;

    /// A state over the agents `a`, whose runs answer, and `b`, whose runs
    /// wait on `gate`.
    fn two_agents(stores: &Stores, gate: &Arc<Semaphore>) -> Arc<AppState> {
        let gate = Arc::clone(gate);
        state_over(
            vec![config("a"), config("b")],
            stores,
            move |config, run| match config.agent_id() {
                "b" => gated(&gate, run, "late answer"),
                _ => answering(run, "answer"),
            },
        )
    }

    #[tokio::test]
    async fn the_session_listing_selects_by_state_and_agent() {
        let stores = Stores::new();
        let gate = Arc::new(Semaphore::new(0));
        let state = two_agents(&stores, &gate);
        let done = start(&state, by_agent_on_session("a", "s1")).await;
        ended(&state, done).await;
        let live = start(&state, by_agent_on_session("b", "s2")).await;
        running(&state, live).await;

        for (query, expected) in [
            ("state=running", ["s2"]),
            ("state=done", ["s1"]),
            ("agent=a", ["s1"]),
            ("agent=b", ["s2"]),
        ] {
            let response = get(&state, &format!("/aura/sessions?{query}")).await;
            assert_eq!(response.status(), StatusCode::OK, "{query}");
            assert_eq!(
                session_ids_of(&json_body(response).await),
                expected,
                "{query}"
            );
        }
        gate.add_permits(1);
        ended(&state, live).await;
    }

    #[tokio::test]
    async fn the_run_listing_selects_by_session_status_and_pending_approval() {
        let stores = Stores::new();
        let gate = Arc::new(Semaphore::new(0));
        let state = two_agents(&stores, &gate);
        let first = start(&state, by_agent_on_session("a", "s1")).await;
        ended(&state, first).await;
        let second = start_next(&state, || by_agent_on_session("a", "s1")).await;
        ended(&state, second).await;
        let live = start(&state, by_agent_on_session("b", "s2")).await;
        running(&state, live).await;
        let [first, second, live] = [first, second, live].map(|run| run.to_string());

        for (query, expected) in [
            ("session_id=s1", vec![first.as_str(), second.as_str()]),
            ("session_id=s2", vec![live.as_str()]),
            ("status=running", vec![live.as_str()]),
            ("status=finished", vec![first.as_str(), second.as_str()]),
            (
                "pending_approval=false",
                vec![first.as_str(), second.as_str(), live.as_str()],
            ),
            ("pending_approval=true", vec![]),
        ] {
            let response = get(&state, &format!("/aura/runs?{query}")).await;
            assert_eq!(response.status(), StatusCode::OK, "{query}");
            assert_eq!(run_ids_of(&json_body(response).await), expected, "{query}");
        }
        gate.add_permits(1);
    }

    /// `client_session_id` is the chat id, which the runtime's query calls
    /// `chat`. It selects the lanes of that chat's conversation, and not a
    /// plain session that happens to have the chat id as its id.
    #[tokio::test]
    async fn client_session_id_reaches_both_listings_as_the_chat() {
        let stores = Stores::new();
        let state = answering_state(&stores);
        let on_c1 = start(&state, on_chat("c1")).await;
        ended(&state, on_c1).await;
        let on_c2 = start(&state, on_chat("c2")).await;
        ended(&state, on_c2).await;
        let named_c1 = start(&state, on_session("c1")).await;
        ended(&state, named_c1).await;

        let sessions = json_body(get(&state, "/aura/sessions?client_session_id=c1").await).await;
        // Worked out with Python's `uuid.uuid5`.
        assert_eq!(
            session_ids_of(&sessions),
            ["cl_224733deeae15d9bbeb0f72b9ca591f4"]
        );
        let runs = json_body(get(&state, "/aura/runs?client_session_id=c1").await).await;
        assert_eq!(run_ids_of(&runs), [on_c1.to_string()]);

        let runs = json_body(get(&state, "/aura/runs?session_id=c1").await).await;
        assert_eq!(run_ids_of(&runs), [named_c1.to_string()]);
    }

    #[tokio::test]
    async fn both_listings_page_by_next_cursor() {
        let stores = Stores::new();
        let state = answering_state(&stores);
        let mut runs = Vec::new();
        for session in ["s1", "s2", "s3"] {
            let run = start(&state, on_session(session)).await;
            ended(&state, run).await;
            runs.push(run.to_string());
        }

        let first = json_body(get(&state, "/aura/sessions?limit=2").await).await;
        assert_eq!(session_ids_of(&first), ["s1", "s2"]);
        assert_eq!(first["next_cursor"], "s2");
        let second = json_body(get(&state, "/aura/sessions?limit=2&cursor=s2").await).await;
        assert_eq!(session_ids_of(&second), ["s3"]);
        assert_eq!(second["next_cursor"], Value::Null);

        let first = json_body(get(&state, "/aura/runs?limit=2").await).await;
        assert_eq!(run_ids_of(&first), runs[..2]);
        assert_eq!(first["next_cursor"], runs[1].as_str());
        let second =
            json_body(get(&state, &format!("/aura/runs?limit=2&cursor={}", runs[1])).await).await;
        assert_eq!(run_ids_of(&second), runs[2..]);
        assert_eq!(second["next_cursor"], Value::Null);
    }
}

mod event_streams {
    use super::*;

    /// A session's stream from its start: the run's events, then the
    /// reader's own attach. The attach event has no `run_id`, since the run
    /// has ended.
    #[tokio::test]
    async fn the_events_of_a_session_are_its_whole_stream_from_the_start() {
        let stores = Stores::new();
        let state = answering_state(&stores);
        let run = start(&state, on_chat(CHAT)).await;
        ended(&state, run).await;

        let response = get(&state, &format!("/aura/sessions/{LANE}/events")).await;
        assert_event_stream(&response);
        let messages = SseReader::new(response).take(7).await;

        let mut expected = answered_run(LANE, run, 1, "answer 1");
        expected.push(observer_attached(LANE, None, 7));
        assert_eq!(
            messages.into_iter().map(normalised).collect::<Vec<_>>(),
            expected
        );
    }

    /// The body of an ended run is its events from its `Accepted` to its
    /// ending, and then it ends.
    #[tokio::test]
    async fn an_ended_run_replays_from_its_accepted_and_ends() {
        let stores = Stores::new();
        let state = answering_state(&stores);
        let run = start(&state, on_chat(CHAT)).await;
        ended(&state, run).await;

        let response = get(&state, &format!("/aura/runs/{run}/events")).await;
        assert_event_stream(&response);
        let messages = SseReader::new(response).rest().await;

        assert_eq!(
            messages.into_iter().map(normalised).collect::<Vec<_>>(),
            answered_run(LANE, run, 1, "answer 1")
        );
    }

    /// A reader that saw up to 3 and comes back with the id and number of
    /// event 3 as `after_id` and `after_seq` gets 4 next, and then each
    /// number in turn, with no gap.
    #[tokio::test]
    async fn after_resumes_with_no_duplicate_and_no_hole() {
        let stores = Stores::new();
        let state = answering_state(&stores);
        let run = start(&state, on_session("s1")).await;
        ended(&state, run).await;

        let mut first_reader = SseReader::new(get(&state, "/aura/sessions/s1/events").await);
        let seen = first_reader.take(3).await;
        let last_seen = seen.last().expect("the reader saw three events");
        assert_eq!(last_seen.data["seq"], 3);
        let after_id = last_seen.data["id"].as_str().expect("an event id");
        drop(first_reader);

        let response = get(
            &state,
            &format!("/aura/sessions/s1/events?after_id={after_id}&after_seq=3"),
        )
        .await;
        assert_event_stream(&response);
        let resumed = SseReader::new(response).take(3).await;
        assert_eq!(message_numbers(&resumed), [4, 5, 6]);
        assert_eq!(
            resumed.into_iter().map(normalised).collect::<Vec<_>>(),
            answered_run("s1", run, 1, "answer 1")[3..]
        );
    }

    /// The journal keeps three events of a session, so a reader from the
    /// start finds the earlier ones gone. The gap message says where the
    /// stream resumes, and the next event is that one.
    #[tokio::test]
    async fn a_small_journal_bound_gives_a_gap_message() {
        let stores = Stores::with_journals(InMemoryJournalStore::with_bounds(3, 8));
        let state = answering_state(&stores);
        let run = start(&state, on_session("s1")).await;
        ended(&state, run).await;

        let mut reader = SseReader::new(get(&state, "/aura/sessions/s1/events").await);
        let gap = reader.next().await.expect("a gap message");
        assert_eq!(gap.event.as_deref(), Some("gap"), "{gap:?}");
        let resumed_at = gap.data["resumed_at"]
            .as_u64()
            .unwrap_or_else(|| panic!("the gap says where the stream resumes: {gap:?}"));
        assert!(resumed_at > 1, "{gap:?}");
        assert_eq!(gap.data, json!({ "resumed_at": resumed_at }));
        let next = reader
            .next()
            .await
            .expect("the event the stream resumes at");
        assert_eq!(next.event, None);
        assert_eq!(next.data["seq"], resumed_at);
    }

    /// The journal store keeps the events of one session at a time, so a
    /// write to another session makes it let go of the first run's events
    /// on `s1`. The second run goes on numbering past them, from 7, so the
    /// oldest event the store holds is the one after the first run's
    /// ending. A reader whose last event was that ending, or the first
    /// run's `Accepted`, points to an event the store let go. Its stream
    /// opens with one gap, at the oldest event the store holds, and goes on
    /// from there.
    #[tokio::test]
    async fn an_after_the_store_let_go_opens_with_one_gap() {
        let stores = Stores::with_journals(InMemoryJournalStore::with_bounds(16, 1));
        let state = answering_state(&stores);
        let s1 = session_id("s1");
        let first = start(&state, on_session("s1")).await;
        let first = ended(&state, first).await;
        stores
            .journals
            .append(
                &session_id("other"),
                None,
                SessionEventId::mint(),
                None,
                Timestamp::from_unix_millis(1),
                SessionEventPayload::Lifecycle(LifecycleEvent::ClaimsExhausted),
            )
            .await
            .expect("the journal keeps the event");
        let second = start_next(&state, || on_session("s1")).await;
        ended(&state, second).await;
        let held = stores
            .journals
            .read(&s1, seq(1), seq(10), 16)
            .await
            .expect("the journal store answers");
        assert_eq!(
            held.first().map(|entry| entry.seq().get()),
            Some(7),
            "the store let the first run go and holds the second from its start"
        );

        for last_seen in [first.run().latest_event, first.run().first_event] {
            let response = get(
                &state,
                &format!("/aura/sessions/s1/events?{}", after_query(last_seen)),
            )
            .await;
            assert_event_stream(&response);
            let messages = SseReader::new(response).take(7).await;

            let mut expected = vec![gap_resuming_at(7)];
            expected.extend(answered_run("s1", second, 7, "answer 2"));
            assert_eq!(
                messages.into_iter().map(normalised).collect::<Vec<_>>(),
                expected,
                "after {last_seen:?}"
            );
        }
    }

    /// A restart empties the in-memory stores, and a lane's session id
    /// comes back the same. An `after_id` and `after_seq` pair from the
    /// stream before the restart points to an event the new store never
    /// had, so either events route opens with one gap, at the first number,
    /// and then sends the new stream from its start.
    #[tokio::test]
    async fn an_after_from_before_a_restart_is_a_gap_and_then_the_new_stream() {
        let stores_before_restart = Stores::new();
        let state_before_restart = answering_state(&stores_before_restart);
        let run_before_restart = start(&state_before_restart, on_chat(CHAT)).await;
        let last_seen = ended(&state_before_restart, run_before_restart)
            .await
            .run()
            .latest_event;

        let stores = Stores::new();
        let state = answering_state(&stores);
        let run = start(&state, on_chat(CHAT)).await;
        ended(&state, run).await;

        let response = get(
            &state,
            &format!("/aura/sessions/{LANE}/events?{}", after_query(last_seen)),
        )
        .await;
        assert_event_stream(&response);
        let messages = SseReader::new(response).take(8).await;
        let mut expected = vec![gap_resuming_at(1)];
        expected.extend(answered_run(LANE, run, 1, "answer 1"));
        expected.push(observer_attached(LANE, None, 7));
        assert_eq!(
            messages.into_iter().map(normalised).collect::<Vec<_>>(),
            expected
        );

        let response = get(
            &state,
            &format!("/aura/runs/{run}/events?{}", after_query(last_seen)),
        )
        .await;
        assert_event_stream(&response);
        let messages = SseReader::new(response).rest().await;
        let mut expected = vec![gap_resuming_at(1)];
        expected.extend(answered_run(LANE, run, 1, "answer 1"));
        assert_eq!(
            messages.into_iter().map(normalised).collect::<Vec<_>>(),
            expected
        );
    }

    /// The `after_id` and `after_seq` point to an event of another session.
    /// This session has an event at that number, but not that event, so the
    /// stream opens with one gap, at the first number, and then sends the
    /// whole stream.
    #[tokio::test]
    async fn an_after_from_another_session_is_a_gap_and_then_the_whole_stream() {
        let stores = Stores::new();
        let state = answering_state(&stores);
        let run = start(&state, on_session("s1")).await;
        ended(&state, run).await;
        let other = start(&state, on_session("s2")).await;
        let last_seen = ended(&state, other).await.run().latest_event;

        let response = get(
            &state,
            &format!("/aura/sessions/s1/events?{}", after_query(last_seen)),
        )
        .await;
        assert_event_stream(&response);
        let messages = SseReader::new(response).take(8).await;

        let mut expected = vec![gap_resuming_at(1)];
        expected.extend(answered_run("s1", run, 1, "answer 1"));
        expected.push(observer_attached("s1", None, 7));
        assert_eq!(
            messages.into_iter().map(normalised).collect::<Vec<_>>(),
            expected
        );
    }

    /// A reader gives event 3's id as `after_id` and 4 as `after_seq`. The
    /// store holds another event at 4, so the journal has no event matching
    /// the pair, and the route cannot tell where the reader stopped. On
    /// either events route, the stream opens with one gap, at the first
    /// number, and then sends the whole stream.
    #[tokio::test]
    async fn an_after_whose_number_holds_another_event_opens_with_one_gap() {
        let stores = Stores::new();
        let state = answering_state(&stores);
        let run = start(&state, on_session("s1")).await;
        ended(&state, run).await;
        let entries = stores
            .journals
            .read(&session_id("s1"), seq(3), seq(3), 1)
            .await
            .expect("the journal store answers");
        let Some(JournalEntry::Event(third)) = entries.first() else {
            panic!("the store holds event 3: {entries:?}");
        };
        let last_seen = SessionEventRef {
            id: third.id,
            seq: seq(4),
        };

        let response = get(
            &state,
            &format!("/aura/runs/{run}/events?{}", after_query(last_seen)),
        )
        .await;
        assert_event_stream(&response);
        let messages = SseReader::new(response).rest().await;
        let mut expected = vec![gap_resuming_at(1)];
        expected.extend(answered_run("s1", run, 1, "answer 1"));
        assert_eq!(
            messages.into_iter().map(normalised).collect::<Vec<_>>(),
            expected
        );

        let response = get(
            &state,
            &format!("/aura/sessions/s1/events?{}", after_query(last_seen)),
        )
        .await;
        assert_event_stream(&response);
        let messages = SseReader::new(response).take(8).await;
        expected.push(observer_attached("s1", None, 7));
        assert_eq!(
            messages.into_iter().map(normalised).collect::<Vec<_>>(),
            expected
        );
    }

    /// After the first run, an observer attached and detached (events 7 and
    /// 8), and then a second run wrote events 9 to 14. The first run's
    /// summary gives its ending, event 6, as its newest event, and the
    /// session's summary gives the observer's detach, event 8. Each is an
    /// object with the event's id and number. Sent back as `after_id` and
    /// `after_seq`, each one gives the events after it, with no gap and
    /// nothing sent twice.
    #[tokio::test]
    async fn a_summarys_latest_event_read_back_as_after_gives_only_what_came_after_it() {
        let stores = Stores::new();
        let state = answering_state(&stores);
        let s1 = session_id("s1");
        let first = start(&state, on_session("s1")).await;
        ended(&state, first).await;
        state
            .runtime
            .attach(&s1, Attach::collecting())
            .await
            .expect("the observer attaches")
            .detach()
            .await;
        let run_summary = json_body(get(&state, &format!("/aura/runs/{first}")).await).await;
        let session_summary = json_body(get(&state, "/aura/sessions/s1").await).await;
        let second = start_next(&state, || on_session("s1")).await;
        ended(&state, second).await;

        let response = get(
            &state,
            &format!(
                "/aura/sessions/s1/events?{}",
                after_query_from_summary(&run_summary["latest_event"])
            ),
        )
        .await;
        assert_event_stream(&response);
        let messages = SseReader::new(response).take(8).await;
        assert_eq!(message_numbers(&messages), [7, 8, 9, 10, 11, 12, 13, 14]);

        let response = get(
            &state,
            &format!(
                "/aura/sessions/s1/events?{}",
                after_query_from_summary(&session_summary["latest_event"])
            ),
        )
        .await;
        assert_event_stream(&response);
        let messages = SseReader::new(response).take(6).await;
        assert_eq!(
            messages.into_iter().map(normalised).collect::<Vec<_>>(),
            answered_run("s1", second, 9, "answer 2")
        );
    }

    /// Both events hold a lifecycle variant this binary reads as unknown,
    /// so neither can be written as JSON. Each is an `unknown` message with
    /// its envelope and without its payload. The run started on the session
    /// after them gives the session a row in the run store, so the route
    /// does not answer 404.
    #[tokio::test]
    async fn an_event_that_cannot_be_written_as_json_is_an_unknown_message() {
        let stores = Stores::new();
        let state = answering_state(&stores);
        let session = session_id("s_unknown");
        let run = RunId::mint();
        let unknown = || SessionEventPayload::Lifecycle(LifecycleEvent::Unknown);
        let first_event = stores
            .journals
            .append(
                &session,
                None,
                SessionEventId::mint(),
                Some(run),
                Timestamp::from_unix_millis(1_763_568_000_001),
                unknown(),
            )
            .await
            .expect("the journal keeps the event");
        let second_event = stores
            .journals
            .append(
                &session,
                Some(seq(1)),
                SessionEventId::mint(),
                None,
                Timestamp::from_unix_millis(1_763_568_000_002),
                unknown(),
            )
            .await
            .expect("the journal keeps the event");
        ended(&state, start(&state, on_session("s_unknown")).await).await;

        let response = get(&state, "/aura/sessions/s_unknown/events").await;
        assert_event_stream(&response);
        let messages = SseReader::new(response).take(2).await;
        assert_eq!(
            messages,
            [
                SseMessage {
                    event: Some("unknown".to_owned()),
                    data: json!({
                        "session_id": "s_unknown",
                        "run_id": run.to_string(),
                        "id": first_event.id.to_string(),
                        "seq": 1,
                        "at": 1_763_568_000_001_u64,
                    }),
                },
                SseMessage {
                    event: Some("unknown".to_owned()),
                    data: json!({
                        "session_id": "s_unknown",
                        "id": second_event.id.to_string(),
                        "seq": 2,
                        "at": 1_763_568_000_002_u64,
                    }),
                },
            ]
        );
    }

    /// An id nobody has run on is refused before the attach, which would
    /// open the session and write to its journal.
    #[tokio::test]
    async fn the_events_of_an_unknown_session_are_404_and_write_nothing() {
        let stores = Stores::new();
        let state = answering_state(&stores);

        let response = get(&state, "/aura/sessions/nope/events").await;
        assert_eq!(response.status(), StatusCode::NOT_FOUND);
        let (_, message, kind) = refusal(response).await;
        assert_eq!(kind, "not_found");
        assert!(!message.is_empty());
        assert_eq!(
            stores
                .journals
                .latest(&session_id("nope"))
                .await
                .expect("the journal store answers"),
            None,
            "nothing was written to the session's journal"
        );
        assert_eq!(
            state.runtime.observer_counts(&session_id("nope")),
            None,
            "the runtime opened no session"
        );
    }

    /// A claim on a session that has a claimant is a 409 naming the
    /// claimant, on a GET and on a HEAD. A HEAD that does not claim is
    /// answered with the stream's headers.
    #[tokio::test]
    async fn a_second_claim_is_409_naming_the_claimant() {
        let stores = Stores::new();
        let state = answering_state(&stores);
        let run = start(&state, on_session("s1")).await;
        ended(&state, run).await;
        let holder = state
            .runtime
            .attach(&session_id("s1"), Attach::claiming(ClaimToken::mint()))
            .await
            .expect("the holder claims the session");
        let claimant = holder.observer().id.to_string();

        let response = get(&state, "/aura/sessions/s1/events?claim=true").await;
        assert_eq!(response.status(), StatusCode::CONFLICT);
        let (_, message, kind) = refusal(response).await;
        assert_eq!(kind, "session_claimed");
        assert!(message.contains(&claimant), "{message}");

        let head = |uri: &str| Request::head(uri).body(Body::empty()).expect("a request");
        let response = send(&state, head("/aura/sessions/s1/events?claim=true")).await;
        assert_eq!(response.status(), StatusCode::CONFLICT, "HEAD with a claim");
        assert_eq!(body_text(response).await, "", "HEAD with a claim");
        let response = send(&state, head("/aura/sessions/s1/events")).await;
        assert_event_stream(&response);
        drop(holder);
    }

    /// Each reader is counted by what its query asked for: `presence=true`
    /// adds presence, `claim=true` claims, and a query with neither
    /// collects without presence.
    #[tokio::test]
    async fn presence_and_claim_show_in_the_sessions_counts() {
        let stores = Stores::new();
        let state = answering_state(&stores);
        let run = start(&state, on_session("s1")).await;
        ended(&state, run).await;
        let mut readers = Vec::new();

        for (query, collecting, claiming, present) in [
            ("presence=true", 1, 0, 1),
            ("claim=true&presence=true", 1, 1, 2),
            ("", 2, 1, 2),
        ] {
            let response = get(&state, &format!("/aura/sessions/s1/events?{query}")).await;
            assert_event_stream(&response);
            readers.push(response);
            let session = json_body(get(&state, "/aura/sessions/s1").await).await;
            assert_eq!(
                session["observers"],
                json!({ "collecting": collecting, "claiming": claiming, "present": present }),
                "after a reader with `{query}`"
            );
        }
    }

    /// The run is the session's second, so the stream holds the first run's
    /// events before it. The body starts at the second run's `Accepted`, and
    /// ends after its ending.
    #[tokio::test]
    async fn the_run_route_starts_at_the_runs_accepted_and_ends_after_its_ending() {
        let stores = Stores::new();
        let gate = Arc::new(Semaphore::new(0));
        let count_of_runs = AtomicUsize::new(0);
        let state = state_over(vec![config(AGENT)], &stores, {
            let gate = Arc::clone(&gate);
            move |_, run| match count_of_runs.fetch_add(1, Ordering::SeqCst) {
                0 => answering(run, "answer 1"),
                _ => gated(&gate, run, "answer 2"),
            }
        });
        let first = start(&state, on_session("s1")).await;
        ended(&state, first).await;
        let second = start_next(&state, || on_session("s1")).await;
        running(&state, second).await;

        let response = get(&state, &format!("/aura/runs/{second}/events")).await;
        assert_event_stream(&response);
        let mut reader = SseReader::new(response);
        let opening = reader.next().await.expect("the run's first message");
        assert_eq!(
            normalised(opening),
            envelope("s1", Some(second), 7, accepted_payload(AGENT, "s1"))
        );

        gate.add_permits(1);
        let rest = reader.rest().await;
        let facts = ended(&state, second).await;
        assert!(
            rest.iter()
                .all(|message| message.data["run_id"] == second.to_string()),
            "{rest:?}"
        );
        assert_eq!(
            rest.last().cloned().map(normalised),
            Some(envelope(
                "s1",
                Some(second),
                latest_event_of(&facts),
                finished_payload()
            ))
        );
    }

    /// The reader's last event is the first run's `Accepted`, from before
    /// the second run, so the second run is read from its own `Accepted`.
    #[tokio::test]
    async fn on_a_sessions_second_run_an_after_in_the_first_reads_no_event_of_it() {
        let stores = Stores::new();
        let state = answering_state(&stores);
        let first = start(&state, on_session("s1")).await;
        let last_seen = ended(&state, first).await.run().first_event;
        let second = start_next(&state, || on_session("s1")).await;
        ended(&state, second).await;

        let response = get(
            &state,
            &format!("/aura/runs/{second}/events?{}", after_query(last_seen)),
        )
        .await;
        assert_event_stream(&response);
        let messages = SseReader::new(response).rest().await;

        assert_eq!(
            messages.into_iter().map(normalised).collect::<Vec<_>>(),
            answered_run("s1", second, 7, "answer 2")
        );
    }

    /// A reader that has seen the run's ending has nothing left to read.
    /// The body is empty, and nothing is attached, so nothing is written to
    /// the session's journal.
    #[tokio::test]
    async fn a_run_read_past_its_ending_is_an_empty_stream_without_an_attach() {
        let stores = Stores::new();
        let state = answering_state(&stores);
        let run = start(&state, on_session("s1")).await;
        let last_seen = ended(&state, run).await.run().latest_event;

        let response = get(
            &state,
            &format!("/aura/runs/{run}/events?{}", after_query(last_seen)),
        )
        .await;
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(body_text(response).await, "");
        assert_eq!(
            stores
                .journals
                .latest(&session_id("s1"))
                .await
                .expect("the journal store answers"),
            Some(seq(6)),
            "nothing was written after the run's ending"
        );
    }

    /// The run's ending is on its session's stream, but the run store is
    /// blocked writing the run's ended facts, so the run's facts still show
    /// it as running. A reader whose last event is that ending has seen the
    /// whole run, so the run route's stream ends at once, empty.
    #[tokio::test]
    async fn a_reader_whose_last_event_is_the_runs_ending_reads_nothing_while_its_facts_are_written()
     {
        let stores = Stores::new();
        let gate = Arc::new(Semaphore::new(0));
        let run_store = Arc::new(RunStoreHoldingEndings {
            inner: Arc::clone(&stores.runs),
            gate: Arc::clone(&gate),
            ending_writes: AtomicUsize::new(0),
        });
        let state = state_over_runtime_stores(
            vec![config(AGENT)],
            RuntimeStores {
                runs: Arc::clone(&run_store) as Arc<dyn RunStore>,
                ..stores.for_runtime()
            },
            |_, run| answering(run, "answer 1"),
        );
        let run = start(&state, on_session("s1")).await;
        eventually("the run store is writing the run's ended facts", || {
            run_store.ending_writes.load(Ordering::SeqCst) == 1
        })
        .await;
        let ending = stores
            .journals
            .read(&session_id("s1"), seq(1), seq(100), 100)
            .await
            .expect("the journal store answers")
            .into_iter()
            .find_map(|entry| match entry {
                JournalEntry::Event(event) if event.run_id == Some(run) && event.ends_run() => {
                    Some(event)
                }
                _ => None,
            })
            .expect("the run's ending is on its session's stream");
        assert_eq!(
            state.runtime.facts(&run).map(|facts| facts.run().status),
            Some(RunStatus::Running),
            "the run's facts do not show its ending yet"
        );

        let response = get(
            &state,
            &format!(
                "/aura/runs/{run}/events?{}",
                after_query(SessionEventRef::from(ending.as_ref()))
            ),
        )
        .await;
        assert_eq!(response.status(), StatusCode::OK);
        let body = tokio::time::timeout(
            Duration::from_secs(2),
            axum::body::to_bytes(response.into_body(), usize::MAX),
        )
        .await
        .expect("the stream ends while the run's ended facts are written")
        .expect("the body reads");
        assert!(body.is_empty(), "{body:?}");

        gate.add_permits(1);
        ended(&state, run).await;
    }

    /// The run ended and the runtime let it go. Then the journal store
    /// forgot the session entirely, its newest number included, so a
    /// reopened journal would number from the start and never reach the
    /// run's last number. The run's stream is one gap past the run, and
    /// nothing is attached.
    #[tokio::test(start_paused = true)]
    async fn an_ended_run_whose_journal_was_forgotten_is_one_gap_past_it() {
        let stores = Stores::with_journals(InMemoryJournalStore::with_bounds(16, 1));
        let state = answering_state(&stores);
        let run = start(&state, on_session("s1")).await;
        let facts = ended(&state, run).await;
        tokio::time::sleep(aura::runtime::DEFAULT_RETENTION + Duration::from_secs(1)).await;
        eventually("the runtime lets the session go", || {
            state.runtime.observer_counts(&session_id("s1")).is_none()
        })
        .await;
        stores.forget_journal_of("s1").await;

        let response = get(&state, &format!("/aura/runs/{run}/events")).await;
        assert_event_stream(&response);
        let messages = SseReader::new(response).rest().await;

        assert_eq!(
            messages,
            [SseMessage {
                event: Some("gap".to_owned()),
                data: json!({ "resumed_at": latest_event_of(&facts) + 1 }),
            }]
        );
        assert_eq!(
            stores
                .journals
                .latest(&session_id("s1"))
                .await
                .expect("the journal store answers"),
            None,
            "nothing was attached"
        );
    }

    /// The run ended, the runtime let it go and the journal store forgot
    /// its session. Observers then reopened the session, numbering it from
    /// the start, until its newest number passed the run's last. The number
    /// of the run's last event now holds an observer's event, so the run's
    /// stream is one gap past the run. That holds for a reader that gives no
    /// last event, and for one whose last event is the newest of the new
    /// numbering, whose number is at or past the run's last.
    #[tokio::test(start_paused = true)]
    async fn a_journal_observers_renumbered_past_the_run_is_one_gap_past_it() {
        let stores = Stores::with_journals(InMemoryJournalStore::with_bounds(16, 1));
        let state = answering_state(&stores);
        let run = start(&state, on_session("s1")).await;
        let facts = ended(&state, run).await;
        tokio::time::sleep(aura::runtime::DEFAULT_RETENTION + Duration::from_secs(1)).await;
        eventually("the runtime lets the session go", || {
            state.runtime.observer_counts(&session_id("s1")).is_none()
        })
        .await;
        stores.forget_journal_of("s1").await;
        let s1 = session_id("s1");
        let newest = || async {
            stores
                .journals
                .latest(&s1)
                .await
                .expect("the journal store answers")
                .map_or(0, SequenceNumber::get)
        };
        while newest().await < latest_event_of(&facts) {
            state
                .runtime
                .attach(&s1, Attach::collecting())
                .await
                .expect("the observer attaches")
                .detach()
                .await;
        }
        let newest_event = state
            .runtime
            .latest_event(&s1)
            .await
            .expect("the journal store answers")
            .expect("the session has events");

        for uri in [
            format!("/aura/runs/{run}/events"),
            format!("/aura/runs/{run}/events?{}", after_query(newest_event)),
        ] {
            let response = get(&state, &uri).await;
            assert_event_stream(&response);
            let messages = SseReader::new(response).rest().await;

            assert_eq!(
                messages,
                [SseMessage {
                    event: Some("gap".to_owned()),
                    data: json!({ "resumed_at": latest_event_of(&facts) + 1 }),
                }],
                "{uri}"
            );
        }
    }

    /// The journal store forgot the session, and observers then reopened
    /// it, numbering it from the start until its newest number passed the
    /// last number a reader saw on the old stream. The reader's `after_id`
    /// and `after_seq` point to an event of the old stream, and the new
    /// stream holds another event at that number. So the stream opens with
    /// one gap, at the first number, and sends every event of the new
    /// stream. It does not skip the new events numbered up to the reader's
    /// old number. A `HEAD` answers as the `GET` does before its attach.
    #[tokio::test(start_paused = true)]
    async fn a_session_read_after_an_event_of_a_stream_since_numbered_again_is_a_gap_and_the_new_stream()
     {
        let stores = Stores::with_journals(InMemoryJournalStore::with_bounds(16, 1));
        let state = answering_state(&stores);
        let run = start(&state, on_session("s1")).await;
        let last_seen = ended(&state, run).await.run().latest_event;
        tokio::time::sleep(aura::runtime::DEFAULT_RETENTION + Duration::from_secs(1)).await;
        eventually("the runtime lets the session go", || {
            state.runtime.observer_counts(&session_id("s1")).is_none()
        })
        .await;
        stores.forget_journal_of("s1").await;
        let s1 = session_id("s1");
        let newest = || async {
            stores
                .journals
                .latest(&s1)
                .await
                .expect("the journal store answers")
                .map_or(0, SequenceNumber::get)
        };
        while newest().await < last_seen.seq.get() {
            state
                .runtime
                .attach(&s1, Attach::collecting())
                .await
                .expect("the observer attaches")
                .detach()
                .await;
        }
        let renumbered_to = newest().await;
        let entries_at_last_seen = stores
            .journals
            .read(&s1, last_seen.seq, last_seen.seq, 1)
            .await
            .expect("the journal store answers");
        let Some(JournalEntry::Event(now_at_last_seen)) = entries_at_last_seen.first() else {
            panic!("the store holds an event at the number: {entries_at_last_seen:?}");
        };
        assert_ne!(
            now_at_last_seen.id, last_seen.id,
            "the number the reader saw now holds another event"
        );

        let uri = format!("/aura/sessions/s1/events?{}", after_query(last_seen));
        let head = send(
            &state,
            Request::head(&uri).body(Body::empty()).expect("a request"),
        )
        .await;
        assert_event_stream(&head);
        let response = get(&state, &uri).await;
        assert_event_stream(&response);
        let count = usize::try_from(renumbered_to + 2).expect("a small count");
        let messages = SseReader::new(response).take(count).await;

        let mut expected = vec![json!({ "gap": 1 })];
        expected.extend((1..=renumbered_to + 1).map(|n| json!(n)));
        assert_eq!(message_numbers(&messages), expected);
    }

    /// The reader of a live run last saw an observer's event, which came
    /// after the run's own newest event. The reader reads on from there and
    /// gets nothing twice: the run's events from the one after the
    /// observer's event to the run's ending.
    #[tokio::test]
    async fn a_live_run_read_after_an_observers_event_sends_nothing_again() {
        let stores = Stores::new();
        let gate = Arc::new(Semaphore::new(0));
        let state = gated_state(&stores, &gate);
        let run = start(&state, on_session("s1")).await;
        running(&state, run).await;
        let s1 = session_id("s1");
        state
            .runtime
            .attach(&s1, Attach::collecting())
            .await
            .expect("the observer attaches")
            .detach()
            .await;
        let newest = stores
            .journals
            .latest(&s1)
            .await
            .expect("the journal store answers")
            .expect("the session has events");
        let newest_entries = stores
            .journals
            .read(&s1, newest, newest, 1)
            .await
            .expect("the journal store answers");
        let Some(JournalEntry::Event(newest_event)) = newest_entries.first() else {
            panic!("the store holds the newest event: {newest_entries:?}");
        };
        let last_seen = SessionEventRef::from(newest_event.as_ref());

        let mut reader = SseReader::new(
            get(
                &state,
                &format!("/aura/runs/{run}/events?{}", after_query(last_seen)),
            )
            .await,
        );
        gate.add_permits(1);
        let messages = reader.rest().await;
        let facts = ended(&state, run).await;

        assert_eq!(
            message_numbers(&messages),
            (newest.get() + 1..=latest_event_of(&facts))
                .map(|n| json!(n))
                .collect::<Vec<_>>(),
            "after {newest}"
        );
        assert!(
            messages
                .iter()
                .all(|message| message.data["run_id"] == run.to_string()),
            "{messages:?}"
        );
    }

    /// The runtime still holds an ended run whose row the run store dropped
    /// to make room for a newer run. The session's journal has all of the
    /// run's events, so the run route reads them.
    #[tokio::test]
    async fn a_held_run_whose_row_the_run_store_dropped_reads_its_events() {
        let stores = Stores {
            runs: Arc::new(InMemoryRunStore::with_bounds(1)),
            journals: Arc::new(InMemoryJournalStore::new()),
        };
        let state = answering_state(&stores);
        let run = start(&state, on_session("s1")).await;
        ended(&state, run).await;
        let other = start(&state, on_session("s2")).await;
        ended(&state, other).await;
        assert_eq!(
            stored_facts(&state, run).await,
            None,
            "the run store dropped the run"
        );

        let response = get(&state, &format!("/aura/runs/{run}/events")).await;
        assert_event_stream(&response);
        let messages = SseReader::new(response).rest().await;

        assert_eq!(
            messages.into_iter().map(normalised).collect::<Vec<_>>(),
            answered_run("s1", run, 1, "answer 1")
        );
    }

    /// Reading a run that has ended adds no observer to its session and
    /// writes nothing to the session's journal, so the session's newest
    /// event is still the run's ending once the read is done.
    #[tokio::test]
    async fn reading_an_ended_run_writes_nothing_and_counts_no_observer() {
        let stores = Stores::new();
        let state = answering_state(&stores);
        let run = start(&state, on_session("s1")).await;
        let facts = ended(&state, run).await;
        let s1 = session_id("s1");

        let response = get(&state, &format!("/aura/runs/{run}/events")).await;
        assert_event_stream(&response);
        assert_eq!(
            state.runtime.observer_counts(&s1),
            Some(ObserverCounts::default()),
            "the reader is not among the session's observers"
        );
        let messages = SseReader::new(response).rest().await;
        assert_eq!(
            messages.into_iter().map(normalised).collect::<Vec<_>>(),
            answered_run("s1", run, 1, "answer 1")
        );

        // A detach would be written after the body ends, so wait a moment
        // for one before checking that none was written.
        tokio::time::sleep(Duration::from_millis(50)).await;
        let session = json_body(get(&state, "/aura/sessions/s1").await).await;
        assert_eq!(
            session["latest_event"],
            written_event(facts.run().latest_event),
            "{session}"
        );
        assert_eq!(
            session["observers"],
            json!({ "collecting": 0, "claiming": 0, "present": 0 }),
            "{session}"
        );
    }

    /// The journal keeps four events of a session. The run's agent could
    /// not be built, so its events are its `Accepted` and its ending, and an
    /// observer that came and went since filled the journal, leaving the
    /// `Accepted` as its oldest entry. Reading the run writes nothing that
    /// would push the `Accepted` out, so the run is read whole.
    #[tokio::test]
    async fn an_ended_run_whose_accepted_is_the_oldest_entry_in_a_full_journal_is_read_whole() {
        let stores = Stores::with_journals(InMemoryJournalStore::with_bounds(4, 8));
        let state = state_over(vec![config(AGENT)], &stores, |_, _| {
            Err(aura::BuilderError::AgentError("no provider".to_owned()))
        });
        let run = start(&state, on_session("s1")).await;
        let facts = ended(&state, run).await;
        assert_eq!(
            (facts.run().first_event.seq, facts.run().latest_event.seq),
            (seq(1), seq(2)),
            "the run's events are its `Accepted` and its ending"
        );
        let s1 = session_id("s1");
        state
            .runtime
            .attach(&s1, Attach::collecting())
            .await
            .expect("the observer attaches")
            .detach()
            .await;
        let held: Vec<u64> = stores
            .journals
            .read(&s1, seq(1), seq(10), 16)
            .await
            .expect("the journal store answers")
            .iter()
            .map(|entry| entry.seq().get())
            .collect();
        assert_eq!(
            held,
            [1, 2, 3, 4],
            "the journal is full, and the run's `Accepted` is its oldest entry"
        );

        let response = get(&state, &format!("/aura/runs/{run}/events")).await;
        assert_event_stream(&response);
        let messages = SseReader::new(response).rest().await;

        let [accepted, ending] = messages.as_slice() else {
            panic!("the run's `Accepted` and its ending, and nothing else: {messages:?}");
        };
        for (message, seq, kind) in [(accepted, 1, "accepted"), (ending, 2, "failed")] {
            assert_eq!(message.event, None, "{message:?}");
            assert_eq!(
                (
                    &message.data["run_id"],
                    &message.data["seq"],
                    &message.data["payload"]["event"]["type"]
                ),
                (&json!(run.to_string()), &json!(seq), &json!(kind)),
                "{message:?}"
            );
        }
    }

    /// A live run is followed on its session's stream to its ending. While
    /// the reader follows it, the session counts no observer, and nothing
    /// is written to the session's journal but the run's own events.
    #[tokio::test]
    async fn a_live_run_is_followed_to_its_ending_with_no_observer_counted() {
        let stores = Stores::new();
        let gate = Arc::new(Semaphore::new(0));
        let state = gated_state(&stores, &gate);
        let run = start(&state, on_session("s1")).await;
        running(&state, run).await;
        let s1 = session_id("s1");

        let response = get(&state, &format!("/aura/runs/{run}/events")).await;
        assert_event_stream(&response);
        let mut reader = SseReader::new(response);
        // The run's `Accepted`, `Started` and `SessionInfo`, before the gate
        // opens.
        let mut messages = reader.take(3).await;
        assert_eq!(
            state.runtime.observer_counts(&s1),
            Some(ObserverCounts::default()),
            "the reader is not among the session's observers"
        );

        gate.add_permits(1);
        messages.extend(reader.rest().await);
        let facts = ended(&state, run).await;
        assert_eq!(
            messages.into_iter().map(normalised).collect::<Vec<_>>(),
            answered_run("s1", run, 1, "late answer")
        );
        // A detach would be written after the body ends, so wait a moment
        // for one before checking that none was written.
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert_eq!(
            stores
                .journals
                .latest(&s1)
                .await
                .expect("the journal store answers"),
            Some(facts.run().latest_event.seq),
            "the run's ending is the session's newest event"
        );
    }

    /// A HEAD on an events route answers as the GET would, without the
    /// session route's attach and with no body: the stream's headers for a
    /// session or run the server has, and 404 for one it does not. It
    /// attaches nothing, so nothing is written to the session.
    #[tokio::test]
    async fn a_head_on_an_events_route_attaches_nothing() {
        let stores = Stores::new();
        let state = answering_state(&stores);
        let run = start(&state, on_session("s1")).await;
        ended(&state, run).await;
        let latest = || async {
            stores
                .journals
                .latest(&session_id("s1"))
                .await
                .expect("the journal store answers")
        };
        let before = latest().await;
        let head = |uri: &str| Request::head(uri).body(Body::empty()).expect("a request");

        for uri in [
            "/aura/sessions/s1/events".to_owned(),
            format!("/aura/runs/{run}/events"),
        ] {
            let response = send(&state, head(&uri)).await;
            assert_event_stream(&response);
            assert_eq!(body_text(response).await, "", "{uri}");
        }
        for uri in [
            "/aura/sessions/unknown/events".to_owned(),
            format!("/aura/runs/{}/events", RunId::mint()),
        ] {
            let response = send(&state, head(&uri)).await;
            assert_eq!(response.status(), StatusCode::NOT_FOUND, "{uri}");
        }

        // A detach would be written after the response, so wait a moment
        // for one before checking that none was written.
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert_eq!(latest().await, before, "nothing was written to the session");
    }

    #[tokio::test]
    async fn dropping_the_body_detaches_the_observer() {
        let stores = Stores::new();
        let state = answering_state(&stores);
        let run = start(&state, on_session("s1")).await;
        ended(&state, run).await;
        let s1 = session_id("s1");

        let response = get(&state, "/aura/sessions/s1/events").await;
        assert_event_stream(&response);
        assert_eq!(
            state.runtime.observer_counts(&s1).unwrap_or_default(),
            ObserverCounts {
                collecting: 1,
                claiming: 0,
                present: 0,
            }
        );

        drop(response);
        eventually("the observer is detached", || {
            state.runtime.observer_counts(&s1).unwrap_or_default() == ObserverCounts::default()
        })
        .await;
    }

    /// The server's first shutdown phase waits for the runtime to be idle
    /// and does not end a stream. With no run going, the stream ends once
    /// the server is shutting down, with one `stream_closing` message that
    /// names the last event it sent.
    #[tokio::test]
    async fn shutdown_ends_a_stream_once_the_runtime_is_idle() {
        let stores = Stores::new();
        let state = answering_state(&stores);
        let run = start(&state, on_session("s1")).await;
        ended(&state, run).await;
        let mut reader = SseReader::new(get(&state, "/aura/sessions/s1/events").await);
        let sent = reader.take(7).await;
        reader.is_quiet_for(Duration::from_millis(200)).await;

        state.shutdown_token.cancel();
        assert_eq!(
            reader.rest().await,
            [stream_closing(
                "server_shutting_down",
                Some(json!({ "id": sent[6].data["id"], "seq": 7 }))
            )]
        );
    }

    /// A run still going when the server starts shutting down keeps the
    /// stream open, and the stream sends the run's ending before it ends.
    #[tokio::test]
    async fn a_run_that_ends_after_shutdown_began_still_sends_its_ending() {
        let stores = Stores::new();
        let gate = Arc::new(Semaphore::new(0));
        let state = gated_state(&stores, &gate);
        let run = start(&state, on_session("s1")).await;
        running(&state, run).await;
        let mut reader = SseReader::new(get(&state, "/aura/sessions/s1/events").await);
        // The run's `Accepted`, `Started` and `SessionInfo`, and the reader's
        // own attach.
        reader.take(4).await;

        state.shutdown_token.cancel();
        reader.is_quiet_for(Duration::from_millis(200)).await;
        gate.add_permits(1);
        let mut messages = reader.rest().await;
        let facts = ended(&state, run).await;

        let closing = messages.pop();
        assert_eq!(
            messages.last().cloned().map(normalised),
            Some(envelope(
                "s1",
                Some(run),
                latest_event_of(&facts),
                finished_payload()
            ))
        );
        let ending_id = messages.last().map(|ending| ending.data["id"].clone());
        assert_eq!(
            closing,
            Some(stream_closing(
                "server_shutting_down",
                Some(json!({ "id": ending_id, "seq": latest_event_of(&facts) }))
            ))
        );
    }

    #[tokio::test(start_paused = true)]
    async fn the_events_stream_sends_a_heartbeat_every_15_seconds() {
        let stores = Stores::new();
        let state = answering_state(&stores);
        let run = start(&state, on_session("s1")).await;
        ended(&state, run).await;
        let mut reader = SseReader::new(get(&state, "/aura/sessions/s1/events").await);
        reader.take(7).await;

        let first = reader.next_heartbeat().await;
        let second = reader.next_heartbeat().await;
        assert_eq!(second - first, Duration::from_secs(15));
    }
}

/// The `failed` event of a run whose provider returned an error, as both
/// events routes send it.
mod failed_runs {
    use super::*;

    /// The model `config(AGENT)` names, as chat completions name it.
    const MODEL: &str = "openai/gpt-4o";

    /// What chat completions send for a provider error of an agent on
    /// `model` when `debug_provider_errors` is off.
    fn generic_error(model: &str) -> String {
        format!(
            "The upstream model provider ({model}) returned an error and the request could not be completed. Please try again or contact support if the issue persists."
        )
    }

    /// An agent for `run` that fails with `error`.
    fn failing(run: RunId, error: &str) -> AgentOrError {
        agent_for(
            run,
            MockAgent::scripted(vec![Step::item(Err(error.into()))]),
        )
    }

    /// A state over `configs`, with `debug_provider_errors` as given, whose
    /// runtime keeps its runs and journals in `stores`. Each run fails with
    /// `error`.
    fn failing_state(
        configs: Vec<aura_config::Config>,
        stores: &Stores,
        error: &str,
        debug_provider_errors: bool,
    ) -> Arc<AppState> {
        let error = error.to_owned();
        let mut state = state_over(configs, stores, move |_, run| failing(run, &error));
        Arc::get_mut(&mut state)
            .expect("nothing else holds a new state")
            .debug_provider_errors = debug_provider_errors;
        state
    }

    /// The payload of a `failed` event with `error`, for a run that billed
    /// nothing.
    fn failed_payload(error: &str) -> Value {
        json!({
            "kind": "lifecycle",
            "event": {
                "type": "failed",
                "error": error,
                "prompt_tokens": 0,
                "completion_tokens": 0,
                "total_tokens": 0,
            },
        })
    }

    /// The messages the events stream at `uri` sends, up to and including
    /// its first `failed` event.
    async fn messages_through_failure(state: &Arc<AppState>, uri: &str) -> Vec<SseMessage> {
        let response = get(state, uri).await;
        assert_event_stream(&response);
        let mut reader = SseReader::new(response);
        let mut messages = Vec::new();
        loop {
            let message = reader
                .next()
                .await
                .unwrap_or_else(|| panic!("{uri} ended before a `failed` event: {messages:?}"));
            let failed = message.data.pointer("/payload/event/type") == Some(&json!("failed"));
            messages.push(message);
            if failed {
                return messages;
            }
        }
    }

    /// The URIs of both events routes for `run`, which is on lane 0 of
    /// `CHAT`.
    fn both_routes(run: RunId) -> [String; 2] {
        [
            format!("/aura/sessions/{LANE}/events"),
            format!("/aura/runs/{run}/events"),
        ]
    }

    /// The journal keeps the provider's error. Neither route sends it, nor
    /// any part of it.
    #[tokio::test]
    async fn without_debug_provider_errors_both_routes_send_the_generic_text() {
        const ERROR: &str = "upstream returned 502 Bad Gateway";
        let stores = Stores::new();
        let state = failing_state(vec![config(AGENT)], &stores, ERROR, false);
        let run = start(&state, on_chat(CHAT)).await;
        ended(&state, run).await;

        for uri in both_routes(run) {
            let messages = messages_through_failure(&state, &uri).await;
            assert_eq!(
                messages.last().map(|message| &message.data["payload"]),
                Some(&failed_payload(&generic_error(MODEL))),
                "{uri}"
            );
            assert!(
                messages
                    .iter()
                    .all(|message| !message.data["payload"].to_string().contains("502")),
                "{uri}: {messages:?}"
            );
        }
        let LifecycleEvent::Failed { error, .. } = ending_of(&state, LANE, run).await else {
            panic!("the run failed");
        };
        assert_eq!(error, ERROR, "the journal keeps the provider's error");
    }

    /// The lifecycle stream of `GET /aura/sessions` sends a failed run's
    /// ending with the same generic text as the events routes.
    #[tokio::test]
    async fn the_lifecycle_stream_sends_the_generic_text() {
        const ERROR: &str = "upstream returned 502 Bad Gateway";
        let stores = Stores::new();
        let state = failing_state(vec![config(AGENT)], &stores, ERROR, false);
        let mut reader = SseReader::new(
            send(
                &state,
                Request::get("/aura/sessions")
                    .header("accept", "text/event-stream")
                    .body(Body::empty())
                    .expect("a request"),
            )
            .await,
        );

        let run = start(&state, on_chat(CHAT)).await;
        ended(&state, run).await;

        let failed = loop {
            let message = reader.next().await.expect("the stream is still open");
            if message.data.pointer("/event/payload/event/type") == Some(&json!("failed")) {
                break message;
            }
        };
        assert_eq!(
            failed.data["event"]["payload"],
            failed_payload(&generic_error(MODEL))
        );
        assert!(
            !failed.data["event"]["payload"].to_string().contains("502"),
            "{failed:?}"
        );
    }

    /// The provider's error is cut to its first 500 characters, as chat
    /// completions cut it.
    #[tokio::test]
    async fn with_debug_provider_errors_the_providers_error_is_cut_to_500_characters() {
        let error = format!("upstream returned 502: {}", "é".repeat(600));
        let stores = Stores::new();
        let state = failing_state(vec![config(AGENT)], &stores, &error, true);
        let run = start(&state, on_chat(CHAT)).await;
        ended(&state, run).await;

        let expected = format!(
            "The upstream model provider ({MODEL}) returned an error: upstream returned 502: {}…",
            "é".repeat(477)
        );
        for uri in both_routes(run) {
            let messages = messages_through_failure(&state, &uri).await;
            assert_eq!(
                messages.last().map(|message| &message.data["payload"]),
                Some(&failed_payload(&expected)),
                "{uri}"
            );
        }
    }

    /// A context overflow is the guidance chat completions send for one,
    /// with `debug_provider_errors` off or on.
    #[tokio::test]
    async fn a_context_overflow_is_the_context_overflow_message_on_both_routes() {
        const ERROR: &str =
            "context_length_exceeded: this model's maximum context length is 8192 tokens";
        const OVERFLOW: &str = "My tools returned more data than I can work with at once.\n\n\
            **To help me out, try:**\n\
            - Narrowing your search with filters\n\
            - Asking for a summary instead of full results\n\
            - Splitting into smaller requests";
        for debug_provider_errors in [false, true] {
            let stores = Stores::new();
            let state = failing_state(vec![config(AGENT)], &stores, ERROR, debug_provider_errors);
            let run = start(&state, on_chat(CHAT)).await;
            ended(&state, run).await;

            for uri in both_routes(run) {
                let messages = messages_through_failure(&state, &uri).await;
                assert_eq!(
                    messages.last().map(|message| &message.data["payload"]),
                    Some(&failed_payload(OVERFLOW)),
                    "{uri} with debug_provider_errors {debug_provider_errors}"
                );
            }
        }
    }

    /// Once the runtime has let the run go, its agent is read from the run
    /// store. The text names that agent's model, not the other agent's.
    #[tokio::test(start_paused = true)]
    async fn a_run_the_runtime_let_go_names_its_own_agents_model() {
        let mut other = config("other");
        other.agent.llm = serde_json::from_value(json!({
            "provider": "anthropic",
            "api_key": "",
            "model": "claude-test",
        }))
        .expect("an LLM config");
        let stores = Stores::new();
        let state = failing_state(
            vec![config(AGENT), other],
            &stores,
            "upstream returned 502 Bad Gateway",
            false,
        );
        let run = start(&state, by_agent_on_session("other", "s1")).await;
        ended(&state, run).await;
        tokio::time::sleep(aura::runtime::DEFAULT_RETENTION + Duration::from_secs(1)).await;
        eventually("the runtime lets the run go", || {
            state.runtime.facts(&run).is_none()
        })
        .await;

        for uri in [
            "/aura/sessions/s1/events".to_owned(),
            format!("/aura/runs/{run}/events"),
        ] {
            let messages = messages_through_failure(&state, &uri).await;
            assert_eq!(
                messages.last().map(|message| &message.data["payload"]),
                Some(&failed_payload(&generic_error("anthropic/claude-test"))),
                "{uri}"
            );
        }
    }

    /// The session's stream still holds a `failed` event of a run that
    /// neither the runtime nor the run store holds, so the run's agent is
    /// not known. The event's text gives the model as unknown, and the
    /// provider's error is not sent. The run started on the session after
    /// it gives the session a row in the run store, so the route does not
    /// answer 404.
    #[tokio::test]
    async fn a_failed_run_nobody_holds_names_its_model_as_unknown() {
        let stores = Stores::new();
        let state = answering_state(&stores);
        let session = session_id("s_forgotten");
        let forgotten = RunId::mint();
        stores
            .journals
            .append(
                &session,
                None,
                SessionEventId::mint(),
                Some(forgotten),
                Timestamp::from_unix_millis(1_763_568_000_001),
                SessionEventPayload::Lifecycle(LifecycleEvent::Failed {
                    error: "upstream returned 502 Bad Gateway".to_owned(),
                    usage: TokenUsage::default(),
                }),
            )
            .await
            .expect("the journal keeps the event");
        ended(&state, start(&state, on_session("s_forgotten")).await).await;

        let messages = messages_through_failure(&state, "/aura/sessions/s_forgotten/events").await;
        assert_eq!(
            messages.into_iter().map(normalised).collect::<Vec<_>>(),
            [envelope(
                "s_forgotten",
                Some(forgotten),
                1,
                failed_payload(&generic_error("unknown"))
            )]
        );
    }
}

mod cancels {
    use super::*;

    /// The run's agent never notices the stop, so the run ends once the
    /// runtime drops its stream after the stop's grace period. The 202
    /// shows the run as `stopping`, and the session's state is `stopping`
    /// until the run ends.
    #[tokio::test(start_paused = true)]
    async fn a_cancel_is_202_and_the_session_reads_stopping_until_the_run_ends() {
        let stores = Stores::new();
        let state = state_over(vec![config(AGENT)], &stores, |_, run| pending(run));
        let run = start(&state, on_session("s1")).await;
        running(&state, run).await;

        let response = cancel(&state, run).await;
        assert_eq!(response.status(), StatusCode::ACCEPTED);
        let summary = json_body(response).await;
        assert_eq!(summary["run_id"], run.to_string());
        assert_eq!(summary["status"], "stopping");

        let session = json_body(get(&state, "/aura/sessions/s1").await).await;
        assert_eq!(session["state"], "stopping");
        assert_eq!(session["current_run"], run.to_string());
        let stopping = json_body(get(&state, "/aura/sessions?state=stopping").await).await;
        assert_eq!(session_ids_of(&stopping), ["s1"]);

        let facts = ended(&state, run).await;
        assert_eq!(facts.run().status, RunStatus::Cancelled);
        let session = json_body(get(&state, "/aura/sessions/s1").await).await;
        assert_eq!(session["state"], "done");
        let ending = ending_of(&state, "s1", run).await;
        assert!(
            matches!(
                ending,
                LifecycleEvent::Cancelled {
                    cause: CancelCause::External,
                    reason: None,
                    ..
                }
            ),
            "a cancel with no body has no reason: {ending:?}"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn a_second_cancel_is_202_and_the_first_reason_stands() {
        let stores = Stores::new();
        let state = state_over(vec![config(AGENT)], &stores, |_, run| pending(run));
        let run = start(&state, on_session("s1")).await;
        running(&state, run).await;

        for reason in ["first", "second"] {
            let response = cancel_with(
                &state,
                run,
                Some("application/json"),
                &json!({ "reason": reason }).to_string(),
            )
            .await;
            assert_eq!(response.status(), StatusCode::ACCEPTED, "{reason}");
        }

        ended(&state, run).await;
        let ending = ending_of(&state, "s1", run).await;
        assert!(
            matches!(
                &ending,
                LifecycleEvent::Cancelled {
                    cause: CancelCause::External,
                    reason: Some(reason),
                    ..
                } if reason == "first"
            ),
            "{ending:?}"
        );
    }

    #[tokio::test]
    async fn cancelling_an_ended_run_is_200_with_its_status() {
        let stores = Stores::new();
        let state = answering_state(&stores);
        let run = start(&state, on_session("s1")).await;
        ended(&state, run).await;

        let response = cancel(&state, run).await;
        assert_eq!(response.status(), StatusCode::OK);
        let summary = json_body(response).await;
        assert_eq!(summary["run_id"], run.to_string());
        assert_eq!(summary["status"], "finished");
    }

    /// The body is JSON, but sent as plain text or with no content type, so
    /// the cancel is refused and the run goes on.
    #[tokio::test]
    async fn a_cancel_body_sent_as_other_than_json_is_refused_and_stops_nothing() {
        let stores = Stores::new();
        let state = state_over(vec![config(AGENT)], &stores, |_, run| pending(run));
        let run = start(&state, on_session("s1")).await;
        running(&state, run).await;

        for content_type in [Some("text/plain"), None] {
            let response = cancel_with(&state, run, content_type, r#"{"reason":"x"}"#).await;
            let (status, message, kind) = refusal(response).await;
            assert_eq!(
                status,
                StatusCode::UNSUPPORTED_MEDIA_TYPE,
                "{content_type:?}"
            );
            assert_eq!(kind, "invalid_request_error", "{content_type:?}");
            assert!(!message.is_empty(), "{content_type:?}");
        }
        assert_eq!(
            state.runtime.session_state(&session_id("s1")),
            Some(AgentState::Running)
        );
        state.runtime.drain(Duration::ZERO).await;
    }

    /// A body sent as other than JSON is refused before it is read, so one
    /// that never ends is refused at once.
    #[tokio::test]
    async fn a_cancel_body_sent_as_other_than_json_is_refused_unread() {
        let stores = Stores::new();
        let state = state_over(vec![config(AGENT)], &stores, |_, run| pending(run));
        let run = start(&state, on_session("s1")).await;
        running(&state, run).await;

        for content_type in [Some("text/plain"), None] {
            let mut request = Request::post(format!("/aura/runs/{run}/cancel"));
            if let Some(content_type) = content_type {
                request = request.header("content-type", content_type);
            }
            let unending = futures_util::stream::pending::<Result<bytes::Bytes, std::io::Error>>();
            let response = tokio::time::timeout(
                PATIENCE,
                send(
                    &state,
                    request
                        .body(Body::from_stream(unending))
                        .expect("a request"),
                ),
            )
            .await
            .unwrap_or_else(|_| panic!("refused without reading the body: {content_type:?}"));
            assert_eq!(
                response.status(),
                StatusCode::UNSUPPORTED_MEDIA_TYPE,
                "{content_type:?}"
            );
        }
        assert_eq!(
            state.runtime.session_state(&session_id("s1")),
            Some(AgentState::Running)
        );
        state.runtime.drain(Duration::ZERO).await;
    }

    /// A JSON body that does not parse, or that has a field a cancel does
    /// not take, is refused, and the run goes on.
    #[tokio::test]
    async fn a_cancel_body_that_is_not_a_cancel_request_is_400_and_stops_nothing() {
        let stores = Stores::new();
        let state = state_over(vec![config(AGENT)], &stores, |_, run| pending(run));
        let run = start(&state, on_session("s1")).await;
        running(&state, run).await;

        for body in [r#"{"reason":"#, r#"{"message":"x"}"#] {
            let response = cancel_with(&state, run, Some("application/json"), body).await;
            let (status, message, kind) = refusal(response).await;
            assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
            assert_eq!(kind, "invalid_request_error", "{body}");
            assert!(!message.is_empty(), "{body}");
        }
        assert_eq!(
            state.runtime.session_state(&session_id("s1")),
            Some(AgentState::Running)
        );
        state.runtime.drain(Duration::ZERO).await;
    }
}

/// `POST /aura/runs`: starting a run with no client attached.
mod starts {
    use super::*;

    /// App state with agents `a` and `b` and the given default agent. A run
    /// of `a` waits on the given gate before it answers. A run of `b`
    /// answers right away.
    fn two_agent_state(
        stores: &Stores,
        default_agent: Option<&str>,
        gate: &Arc<Semaphore>,
    ) -> Arc<AppState> {
        let gate = Arc::clone(gate);
        let mut state = AppState::for_tests(vec![config("a"), config("b")]);
        state.default_agent = default_agent.map(str::to_owned);
        state.runtime = Arc::new(AgentRuntime::over_agents(
            Arc::clone(&state.configs),
            state.default_agent.clone(),
            stores.for_runtime(),
            move |config, run| match config.agent_id() {
                "a" => gated(&gate, run, "answer from a"),
                _ => answering(run, "answer from b"),
            },
        ));
        Arc::new(state)
    }

    /// Nobody attaches, and the run still finishes.
    #[tokio::test]
    async fn a_start_with_no_observer_runs_to_finished() {
        let stores = Stores::new();
        let state = answering_state(&stores);

        let summary =
            accepted_summary(post_start(&state, &json!({ "messages": prompt() })).await).await;
        let run = run_in(&summary);

        assert_eq!(ended(&state, run).await.run().status, RunStatus::Finished);
        let read = json_body(get(&state, &format!("/aura/runs/{run}")).await).await;
        assert_eq!(read["status"], "finished");
        assert_eq!(
            read["observers"],
            json!({ "collecting": 0, "claiming": 0, "present": 0 })
        );
    }

    /// The 202 body is the full run summary, taken after `Accepted` is
    /// journaled, so its first event is that `Accepted`.
    #[tokio::test]
    async fn a_start_with_no_session_id_runs_on_a_fresh_session_and_answers_its_summary() {
        let stores = Stores::new();
        let gate = Arc::new(Semaphore::new(0));
        let state = gated_state(&stores, &gate);

        let summary =
            accepted_summary(post_start(&state, &json!({ "messages": prompt() })).await).await;
        let run = run_in(&summary);
        let session = session_in(&summary);

        assert!(is_in_the_minted_form(&session), "{session}");
        assert_eq!(summary["client_session_id"], Value::Null);
        assert_eq!(summary["agent"], AGENT);
        assert_eq!(
            summary["liveness"],
            json!({ "policy": "continue", "grace_ms": 0 })
        );
        let accepted = stores
            .journals
            .read(&session_id(&session), seq(1), seq(1), 1)
            .await
            .expect("the journal store answers");
        let [JournalEntry::Event(accepted)] = accepted.as_slice() else {
            panic!("the session's first entry is an event: {accepted:?}");
        };
        assert!(
            matches!(
                accepted.payload,
                SessionEventPayload::Lifecycle(LifecycleEvent::Accepted { .. })
            ),
            "{accepted:?}"
        );
        assert_eq!(accepted.run_id, Some(run));
        assert_eq!(
            summary["first_event"],
            written_event(SessionEventRef::from(&**accepted))
        );
        gate.add_permits(1);
        ended(&state, run).await;
    }

    #[tokio::test]
    async fn each_start_with_no_session_id_gets_another_session_and_its_id_names_it_again() {
        let stores = Stores::new();
        let state = answering_state(&stores);

        let first =
            accepted_summary(post_start(&state, &json!({ "messages": prompt() })).await).await;
        let second =
            accepted_summary(post_start(&state, &json!({ "messages": prompt() })).await).await;
        assert_ne!(session_in(&first), session_in(&second));
        assert!(is_in_the_minted_form(&session_in(&second)));
        ended(&state, run_in(&first)).await;

        let again = accepted_summary(
            post_start_once_the_session_is_free(
                &state,
                &json!({ "messages": prompt(), "session_id": session_in(&first) }),
            )
            .await,
        )
        .await;
        assert_eq!(session_in(&again), session_in(&first));
        assert_eq!(stored_runs_on(&state, &session_in(&first)).await.len(), 2);
    }

    /// A plain name maps to the same session id on every start, and the id
    /// in the 202 points to that session.
    #[tokio::test]
    async fn a_session_id_of_plain_text_names_one_session_by_its_id() {
        let stores = Stores::new();
        let state = answering_state(&stores);
        let by_name = json!({ "messages": prompt(), "session_id": "nightly-report" });

        let first = accepted_summary(post_start(&state, &by_name).await).await;
        let session = session_in(&first);
        assert!(is_in_the_minted_form(&session), "{session}");
        assert_eq!(
            session,
            SessionId::from_name(session_id("nightly-report")).as_str()
        );
        ended(&state, run_in(&first)).await;

        let second =
            accepted_summary(post_start_once_the_session_is_free(&state, &by_name).await).await;
        assert_eq!(session_in(&second), session);
        ended(&state, run_in(&second)).await;

        let by_id = json!({ "messages": prompt(), "session_id": session });
        let third =
            accepted_summary(post_start_once_the_session_is_free(&state, &by_id).await).await;
        assert_eq!(session_in(&third), session);
        assert_eq!(stored_runs_on(&state, &session).await.len(), 3);
    }

    #[tokio::test]
    async fn a_start_on_a_busy_session_is_409_naming_the_live_run_which_goes_on() {
        let stores = Stores::new();
        let gate = Arc::new(Semaphore::new(0));
        let state = gated_state(&stores, &gate);
        let body = json!({ "messages": prompt(), "session_id": "s1" });
        let live = accepted_summary(post_start(&state, &body).await).await;
        let live_run = run_in(&live);

        let (status, message, kind) = refusal(post_start(&state, &body).await).await;

        assert_eq!(status, StatusCode::CONFLICT);
        assert_eq!(kind, "session_busy");
        assert!(message.contains(&live_run.to_string()), "{message}");
        assert_eq!(stored_runs_on(&state, &session_in(&live)).await.len(), 1);
        gate.add_permits(1);
        assert_eq!(
            ended(&state, live_run).await.run().status,
            RunStatus::Finished
        );
    }

    /// A reader that attaches after the run has ended sees all of it, from
    /// `Accepted` to the ending, followed by its own attach.
    #[tokio::test]
    async fn a_late_session_events_read_replays_the_run_from_accepted_to_its_ending() {
        let stores = Stores::new();
        let state = answering_state(&stores);
        let summary = accepted_summary(
            post_start(&state, &json!({ "messages": prompt(), "session_id": "s1" })).await,
        )
        .await;
        let run = run_in(&summary);
        let session = session_in(&summary);
        ended(&state, run).await;

        let response = get(&state, &format!("/aura/sessions/{session}/events")).await;
        assert_event_stream(&response);
        let messages = SseReader::new(response).take(7).await;

        let mut expected = answered_continuing_run_by(AGENT, &session, run, 1, "answer 1");
        expected.push(observer_attached(&session, None, 7));
        assert_eq!(
            messages.into_iter().map(normalised).collect::<Vec<_>>(),
            expected
        );
    }

    /// The agent never answers, so the run ends only when its timeout
    /// hits.
    #[tokio::test(start_paused = true)]
    async fn a_run_past_its_timeout_ends_cancelled_for_its_deadline() {
        let stores = Stores::new();
        let state = state_over(vec![config(AGENT)], &stores, |_, run| pending(run));
        let summary = accepted_summary(
            post_start(
                &state,
                &json!({ "messages": prompt(), "session_id": "s1", "timeout_secs": 5 }),
            )
            .await,
        )
        .await;
        let run = run_in(&summary);

        assert_eq!(ended(&state, run).await.run().status, RunStatus::Cancelled);
        let ending = ending_of(&state, &session_in(&summary), run).await;
        assert!(
            matches!(
                ending,
                LifecycleEvent::Cancelled {
                    cause: CancelCause::Deadline { after },
                    ..
                } if after == Duration::from_secs(5)
            ),
            "{ending:?}"
        );
    }

    /// Under `Continue`, the claimant leaving is recorded but doesn't stop
    /// the run.
    #[tokio::test]
    async fn a_claimant_that_attaches_and_leaves_does_not_stop_the_run() {
        let stores = Stores::new();
        let gate = Arc::new(Semaphore::new(0));
        let state = gated_state(&stores, &gate);
        let summary = accepted_summary(
            post_start(&state, &json!({ "messages": prompt(), "session_id": "s1" })).await,
        )
        .await;
        let run = run_in(&summary);
        let session = session_in(&summary);
        running(&state, run).await;

        let claimant = get(
            &state,
            &format!("/aura/sessions/{session}/events?claim=true"),
        )
        .await;
        assert_event_stream(&claimant);
        let mut claimant = SseReader::new(claimant);
        claimant.take(1).await;
        drop(claimant);
        eventually("the claimant has detached", || {
            state.runtime.claimant(&session_id(&session)).is_none()
        })
        .await;
        gate.add_permits(1);

        assert_eq!(ended(&state, run).await.run().status, RunStatus::Finished);
        let journal = session_id(&session);
        let newest = stores
            .journals
            .latest(&journal)
            .await
            .expect("the journal store answers")
            .expect("the session has events");
        let lifecycle: Vec<LifecycleEvent> = stores
            .journals
            .read(&journal, seq(1), newest, 64)
            .await
            .expect("the journal store answers")
            .into_iter()
            .filter_map(|entry| match entry {
                JournalEntry::Event(event) => match &event.payload {
                    SessionEventPayload::Lifecycle(lifecycle) => Some(lifecycle.clone()),
                    _ => None,
                },
                JournalEntry::Undecodable { .. } => None,
            })
            .collect();
        assert!(
            lifecycle
                .iter()
                .any(|event| matches!(event, LifecycleEvent::ClaimsExhausted)),
            "{lifecycle:?}"
        );
        assert!(
            !lifecycle
                .iter()
                .any(|event| matches!(event, LifecycleEvent::StopRequested { .. })),
            "{lifecycle:?}"
        );
        assert!(
            matches!(lifecycle.last(), Some(LifecycleEvent::Finished { .. })),
            "{lifecycle:?}"
        );
    }

    /// Under `Cancel`, with a gate that never opens, the run ends only
    /// because the claimant leaves.
    #[tokio::test(start_paused = true)]
    async fn a_claimant_that_attaches_and_leaves_stops_a_run_started_with_cancel() {
        let stores = Stores::new();
        let gate = Arc::new(Semaphore::new(0));
        let state = gated_state(&stores, &gate);
        let summary = accepted_summary(
            post_start(
                &state,
                &json!({
                    "messages": prompt(),
                    "session_id": "s1",
                    "liveness_policy": "cancel",
                }),
            )
            .await,
        )
        .await;
        assert_eq!(
            summary["liveness"],
            json!({ "policy": "cancel", "grace_ms": 0 })
        );
        let run = run_in(&summary);
        let session = session_in(&summary);
        running(&state, run).await;

        let claimant = get(
            &state,
            &format!("/aura/sessions/{session}/events?claim=true"),
        )
        .await;
        assert_event_stream(&claimant);
        let mut claimant = SseReader::new(claimant);
        claimant.take(1).await;
        drop(claimant);

        assert_eq!(ended(&state, run).await.run().status, RunStatus::Cancelled);
        let ending = ending_of(&state, &session, run).await;
        assert!(
            matches!(
                ending,
                LifecycleEvent::Cancelled {
                    cause: CancelCause::Unclaimed,
                    ..
                }
            ),
            "{ending:?}"
        );
    }

    /// The session is named by a real session id, which is used as is, so
    /// the route and the runtime use the same session.
    #[tokio::test]
    async fn a_start_on_a_claimed_session_is_409_until_the_claimant_leaves() {
        const SESSION: &str = "cs_0123456789abcdef0123456789abcdef";
        let stores = Stores::new();
        let state = answering_state(&stores);
        let first = start(&state, on_session(SESSION)).await;
        ended(&state, first).await;
        let body = json!({ "messages": prompt(), "session_id": SESSION });

        let claimant = get(
            &state,
            &format!("/aura/sessions/{SESSION}/events?claim=true"),
        )
        .await;
        assert_event_stream(&claimant);
        let claimant_id = state
            .runtime
            .claimant(&session_id(SESSION))
            .expect("the reader holds the claim")
            .to_string();
        let (status, message, kind) = refusal(post_start(&state, &body).await).await;
        assert_eq!(status, StatusCode::CONFLICT);
        assert_eq!(kind, "session_claimed");
        assert!(message.contains(&claimant_id), "{message}");
        assert_eq!(stored_runs_on(&state, SESSION).await.len(), 1);
        assert_eq!(
            state.runtime.session_state(&session_id(SESSION)),
            Some(AgentState::Done)
        );

        drop(claimant);
        eventually("the claimant has detached", || {
            state.runtime.claimant(&session_id(SESSION)).is_none()
        })
        .await;
        let after_the_claimant = accepted_summary(post_start(&state, &body).await).await;
        assert_eq!(session_in(&after_the_claimant), SESSION);
        ended(&state, run_in(&after_the_claimant)).await;
    }

    #[tokio::test]
    async fn a_start_on_a_session_whose_only_observer_collects_runs() {
        const SESSION: &str = "cs_0123456789abcdef0123456789abcdef";
        let stores = Stores::new();
        let state = answering_state(&stores);
        let first = start(&state, on_session(SESSION)).await;
        ended(&state, first).await;
        let collector = get(&state, &format!("/aura/sessions/{SESSION}/events")).await;
        assert_event_stream(&collector);

        let summary = accepted_summary(
            post_start_once_the_session_is_free(
                &state,
                &json!({ "messages": prompt(), "session_id": SESSION }),
            )
            .await,
        )
        .await;
        assert_eq!(session_in(&summary), SESSION);
        ended(&state, run_in(&summary)).await;
        drop(collector);
    }

    /// The session's first run is `a`. A start of `b` with
    /// `fail_on_agent_mismatch` is refused. Without it, `b` runs.
    #[tokio::test]
    async fn a_start_that_checks_the_agent_on_another_agents_session_is_400_naming_both() {
        let stores = Stores::new();
        let gate = Arc::new(Semaphore::new(1));
        let state = two_agent_state(&stores, None, &gate);
        let first = accepted_summary(
            post_start(
                &state,
                &json!({ "messages": prompt(), "session_id": "shared", "agent": "a" }),
            )
            .await,
        )
        .await;
        let first_run = run_in(&first);
        let session = session_in(&first);
        ended(&state, first_run).await;
        let first_read =
            normalised_run(json_body(get(&state, &format!("/aura/runs/{first_run}")).await).await);

        let by_b_matching = json!({
            "messages": prompt(),
            "session_id": "shared",
            "agent": "b",
            "fail_on_agent_mismatch": true,
        });
        let (status, message, kind) =
            refusal(post_start_once_the_session_is_free(&state, &by_b_matching).await).await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert_eq!(kind, "invalid_request_error");
        assert!(
            message.contains("`a`") && message.contains("`b`"),
            "{message}"
        );
        assert_eq!(stored_runs_on(&state, &session).await.len(), 1);
        assert_eq!(
            normalised_run(json_body(get(&state, &format!("/aura/runs/{first_run}")).await).await),
            first_read
        );

        // Each `b` start gets its own session with an `a` run first, so one
        // case can't pass just because another already switched it to `b`.
        for by_b in [
            json!({ "messages": prompt(), "session_id": "unchecked-false", "agent": "b", "fail_on_agent_mismatch": false }),
            json!({ "messages": prompt(), "session_id": "unchecked-left-out", "agent": "b" }),
        ] {
            let by_a = json!({
                "messages": prompt(),
                "session_id": by_b["session_id"],
                "agent": "a",
            });
            gate.add_permits(1);
            let first_by_a = accepted_summary(post_start(&state, &by_a).await).await;
            ended(&state, run_in(&first_by_a)).await;
            let summary =
                accepted_summary(post_start_once_the_session_is_free(&state, &by_b).await).await;
            assert_eq!(summary["agent"], "b", "{by_b}");
            assert_eq!(session_in(&summary), session_in(&first_by_a), "{by_b}");
            ended(&state, run_in(&summary)).await;
        }
    }

    /// The live run is `a`, held on its gate. The mismatch error comes
    /// before the busy error.
    #[tokio::test]
    async fn a_start_that_checks_the_agent_is_400_and_not_409_on_a_busy_session() {
        let stores = Stores::new();
        let gate = Arc::new(Semaphore::new(0));
        let state = two_agent_state(&stores, None, &gate);
        let live = accepted_summary(
            post_start(
                &state,
                &json!({ "messages": prompt(), "session_id": "shared", "agent": "a" }),
            )
            .await,
        )
        .await;
        let live_run = run_in(&live);

        let (status, message, kind) = refusal(
            post_start(
                &state,
                &json!({
                    "messages": prompt(),
                    "session_id": "shared",
                    "agent": "b",
                    "fail_on_agent_mismatch": true,
                }),
            )
            .await,
        )
        .await;

        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert_eq!(kind, "invalid_request_error");
        assert!(
            message.contains("`a`") && message.contains("`b`"),
            "{message}"
        );
        gate.add_permits(1);
        assert_eq!(
            ended(&state, live_run).await.run().status,
            RunStatus::Finished
        );
    }

    /// Each row is a bad body and its expected status. None of them starts
    /// a run.
    #[tokio::test]
    async fn a_body_that_is_not_a_start_request_is_refused_and_starts_nothing() {
        let stores = Stores::new();
        let state = answering_state(&stores);
        let user = json!({ "role": "user", "content": "q" });
        let assistant = json!({ "role": "assistant", "content": "a" });
        let json_bodies = [
            json!({ "messages": prompt(), "stream": true }),
            json!({}),
            json!({ "messages": [] }),
            json!({ "messages": [user, assistant] }),
            json!({ "messages": prompt(), "timeout_secs": 0 }),
            json!({ "messages": prompt(), "timeout_secs": 86_401 }),
            json!({ "messages": prompt(), "timeout_secs": -1 }),
            json!({ "messages": prompt(), "timeout_secs": "5" }),
            json!({ "messages": prompt(), "session_id": "" }),
            json!({ "messages": prompt(), "session_id": "   " }),
            json!({ "messages": prompt(), "session_id": "x".repeat(256) }),
            json!({ "messages": prompt(), "fail_on_agent_mismatch": null }),
            json!({ "messages": prompt(), "fail_on_agent_mismatch": "true" }),
        ];
        let mut refused = Vec::new();
        for body in json_bodies {
            refused.push((
                body.to_string(),
                StatusCode::BAD_REQUEST,
                post_start(&state, &body).await,
            ));
        }
        let user_body = json!({ "messages": prompt() }).to_string();
        for content_type in [Some("text/plain"), None] {
            refused.push((
                format!("{user_body} as {content_type:?}"),
                StatusCode::UNSUPPORTED_MEDIA_TYPE,
                post_start_with(&state, content_type, &user_body).await,
            ));
        }
        refused.push((
            r#"{"messages":"#.to_owned(),
            StatusCode::BAD_REQUEST,
            post_start_with(&state, Some("application/json"), r#"{"messages":"#).await,
        ));

        for (body, wanted, response) in refused {
            let (status, message, kind) = refusal(response).await;
            assert_eq!(status, wanted, "{body}: {message}");
            assert_eq!(kind, "invalid_request_error", "{body}");
            assert!(!message.is_empty(), "{body}");
        }
        assert!(
            state
                .runtime
                .list(&RunFilter::default())
                .await
                .expect("the run store lists runs")
                .is_empty()
        );
    }

    /// For a bad `timeout_secs` or `session_id`, the error passes on the
    /// parser's message, so the caller sees the allowed range.
    #[tokio::test]
    async fn a_refused_timeout_or_session_id_says_what_is_allowed() {
        let stores = Stores::new();
        let state = answering_state(&stores);
        for (field, value, words) in [
            (
                "timeout_secs",
                json!(0),
                "`timeout_secs` takes a whole number of seconds from 1 to 86400, not 0",
            ),
            (
                "timeout_secs",
                json!(86_401),
                "`timeout_secs` takes a whole number of seconds from 1 to 86400, not 86401",
            ),
            ("session_id", json!(""), "SessionId cannot be blank"),
            (
                "session_id",
                json!("x".repeat(256)),
                "SessionId exceeds 255 characters",
            ),
        ] {
            let mut body = json!({ "messages": prompt() });
            body[field] = value;
            let (status, message, _) = refusal(post_start(&state, &body).await).await;
            assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
            assert!(message.contains(words), "{body}: {message}");
        }
    }

    #[tokio::test]
    async fn a_liveness_policy_other_than_cancel_or_continue_is_400_and_starts_nothing() {
        let stores = Stores::new();
        let state = answering_state(&stores);
        for value in [json!("park"), json!("kill"), json!(""), json!(1)] {
            let body = json!({ "messages": prompt(), "liveness_policy": value });
            let (status, message, kind) = refusal(post_start(&state, &body).await).await;
            assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
            assert_eq!(kind, "invalid_request_error", "{body}");
            assert!(
                message.contains("`liveness_policy` takes `cancel` or `continue`"),
                "{body}: {message}"
            );
        }
        assert!(
            state
                .runtime
                .list(&RunFilter::default())
                .await
                .expect("the run store lists runs")
                .is_empty()
        );
    }

    #[tokio::test]
    async fn a_when_busy_other_than_refuse_or_queue_is_400_and_starts_nothing() {
        let stores = Stores::new();
        let state = answering_state(&stores);
        for value in [json!("wait"), json!(""), json!(true)] {
            let body = json!({ "messages": prompt(), "when_busy": value });
            let (status, message, kind) = refusal(post_start(&state, &body).await).await;
            assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
            assert_eq!(kind, "invalid_request_error", "{body}");
            assert!(
                message.contains("`when_busy` takes `refuse` or `queue`"),
                "{body}: {message}"
            );
        }
        assert!(
            state
                .runtime
                .list(&RunFilter::default())
                .await
                .expect("the run store lists runs")
                .is_empty()
        );
    }

    /// A start with `when_busy` `queue` on a busy session is a 202 whose
    /// summary reads `queued`, the run lists under `status=queued`, and it
    /// runs once the run ahead of it ends. `refuse`, like no `when_busy`,
    /// gets 409 `session_busy`.
    #[tokio::test]
    async fn a_start_that_queues_on_a_busy_session_is_202_queued_and_runs_after() {
        let stores = Stores::new();
        let gate = Arc::new(Semaphore::new(0));
        let state = gated_state(&stores, &gate);
        let live = accepted_summary(
            post_start(&state, &json!({ "messages": prompt(), "session_id": "s1" })).await,
        )
        .await;

        let refused = json!({ "messages": prompt(), "session_id": "s1", "when_busy": "refuse" });
        let (status, _, kind) = refusal(post_start(&state, &refused).await).await;
        assert_eq!(
            (status, kind.as_str()),
            (StatusCode::CONFLICT, "session_busy")
        );

        let queued = accepted_summary(
            post_start(
                &state,
                &json!({ "messages": prompt(), "session_id": "s1", "when_busy": "Queue" }),
            )
            .await,
        )
        .await;
        assert_eq!(queued["status"], "queued", "{queued}");
        let listed = json_body(get(&state, "/aura/runs?status=queued").await).await;
        assert_eq!(run_ids_of(&listed), [run_in(&queued).to_string()]);

        gate.add_permits(2);
        assert_eq!(
            ended(&state, run_in(&live)).await.run().status,
            RunStatus::Finished
        );
        assert_eq!(
            ended(&state, run_in(&queued)).await.run().status,
            RunStatus::Finished
        );
    }

    /// A run queued behind another writes its `Accepted` and `Queued` among
    /// the other run's events. The run route reads past them: following the
    /// running run live, and reading it back once it has ended, each sends
    /// that run's events through its ending, and only its own.
    #[tokio::test]
    async fn the_run_route_reads_past_the_events_of_a_run_queued_behind_it() {
        let stores = Stores::new();
        let gate = Arc::new(Semaphore::new(0));
        let state = gated_state(&stores, &gate);
        let live = accepted_summary(
            post_start(&state, &json!({ "messages": prompt(), "session_id": "s1" })).await,
        )
        .await;
        let mut followed =
            SseReader::new(get(&state, &format!("/aura/runs/{}/events", run_in(&live))).await);
        let queued = accepted_summary(
            post_start(
                &state,
                &json!({ "messages": prompt(), "session_id": "s1", "when_busy": "queue" }),
            )
            .await,
        )
        .await;
        assert_eq!(queued["status"], "queued", "{queued}");

        gate.add_permits(2);
        let is_only_the_runs_through_its_ending = |messages: &[SseMessage]| {
            let live_run = json!(run_in(&live).to_string());
            assert!(
                messages
                    .iter()
                    .all(|message| message.data["run_id"] == live_run),
                "only the run's own events: {messages:?}"
            );
            assert_eq!(
                messages
                    .last()
                    .map(|message| message.data["payload"]["event"]["type"].clone()),
                Some(json!("finished")),
                "the run's ending comes last: {messages:?}"
            );
        };
        is_only_the_runs_through_its_ending(&followed.rest().await);
        assert_eq!(
            ended(&state, run_in(&queued)).await.run().status,
            RunStatus::Finished
        );
        let read_back =
            SseReader::new(get(&state, &format!("/aura/runs/{}/events", run_in(&live))).await)
                .rest()
                .await;
        is_only_the_runs_through_its_ending(&read_back);
    }

    /// A named agent must match exactly, by alias, or by name if it has no
    /// alias. With no name, the default agent runs.
    #[tokio::test]
    async fn on_a_server_with_several_agents_the_named_or_default_agent_runs() {
        let stores = Stores::new();
        let gate = Arc::new(Semaphore::new(1));
        let without_default = two_agent_state(&stores, None, &gate);

        let (status, message, kind) = refusal(
            post_start(
                &without_default,
                &json!({ "messages": prompt(), "agent": "nope" }),
            )
            .await,
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert_eq!(kind, "invalid_request_error");
        assert!(message.contains("nope"), "{message}");

        let (status, _, kind) =
            refusal(post_start(&without_default, &json!({ "messages": prompt() })).await).await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert_eq!(kind, "invalid_request_error");

        let named = accepted_summary(
            post_start(
                &without_default,
                &json!({ "messages": prompt(), "agent": "b" }),
            )
            .await,
        )
        .await;
        assert_eq!(named["agent"], "b");

        let with_default = two_agent_state(&Stores::new(), Some("b"), &gate);
        let by_default =
            accepted_summary(post_start(&with_default, &json!({ "messages": prompt() })).await)
                .await;
        assert_eq!(by_default["agent"], "b");
    }

    #[tokio::test]
    async fn an_agent_is_named_by_its_alias_when_it_has_one() {
        let stores = Stores::new();
        let mut aliased = config("long-name");
        aliased.agent.alias = Some("short".to_owned());
        let state = state_over(vec![aliased, config("b")], &stores, |_, run| {
            answering(run, "an answer")
        });

        let summary = accepted_summary(
            post_start(&state, &json!({ "messages": prompt(), "agent": "short" })).await,
        )
        .await;
        assert_eq!(summary["agent"], "short");

        let (status, message, _) = refusal(
            post_start(
                &state,
                &json!({ "messages": prompt(), "agent": "long-name" }),
            )
            .await,
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert!(message.contains("long-name"), "{message}");
    }

    /// Chat completions accepts any `model` when only one agent is loaded.
    /// This route still refuses a name that doesn't match.
    #[tokio::test]
    async fn on_a_server_with_one_agent_another_name_is_400_and_no_name_runs_it() {
        let stores = Stores::new();
        let state = answering_state(&stores);

        let (status, message, kind) =
            refusal(post_start(&state, &json!({ "messages": prompt(), "agent": "other" })).await)
                .await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert_eq!(kind, "invalid_request_error");
        assert!(message.contains("other"), "{message}");

        let summary =
            accepted_summary(post_start(&state, &json!({ "messages": prompt() })).await).await;
        assert_eq!(summary["agent"], AGENT);
    }

    /// The start the handler builds, before it goes to the runtime.
    #[tokio::test]
    async fn the_start_carries_the_headers_the_run_tools_and_the_servers_timeout() {
        let mut poster = config("poster");
        poster.agent.enable_slack_tools = true;
        let mut state = AppState::for_tests(vec![poster]);
        state.streaming_timeout_secs = 900;
        state.slack_api = Some(crate::slack::SlackApi::new(
            crate::slack::BotToken::new("xoxb-bot".to_owned()).expect("a bot token"),
            crate::slack::AppToken::new("xapp-app".to_owned()).expect("an app token"),
        ));
        let mut headers = axum::http::HeaderMap::new();
        headers.insert("x-tenant", "acme".parse().expect("a header value"));
        let request = |body: Value| -> super::super::StartRunRequest {
            serde_json::from_value(body).expect("a start request")
        };

        let start = super::super::start_for_request(
            &state,
            &headers,
            request(json!({ "messages": prompt() })),
        )
        .expect("the request is a start");

        assert_eq!(start.agent.as_deref(), Some("poster"));
        assert!(!start.fail_on_agent_mismatch);
        assert_eq!(
            start
                .req_headers
                .as_ref()
                .and_then(|headers| headers.get("x-tenant"))
                .map(String::as_str),
            Some("acme")
        );
        let tool_names: Vec<String> = (start.run_tools)().iter().map(|tool| tool.name()).collect();
        assert_eq!(tool_names, [crate::slack::POST_TOOL_NAME]);
        assert_eq!(start.target, RunTarget::Fresh);
        assert_eq!(start.prompt, "q");
        assert_eq!(start.history, RunHistory::Supplied(Vec::new()));
        assert_eq!(start.timeout, Some(Duration::from_secs(900)));
        assert_eq!(
            start.liveness,
            aura_events::run::Liveness {
                policy: aura_events::run::LivenessPolicy::Continue,
                grace: Duration::ZERO,
            }
        );
        assert!(start.client_tools.is_none());
        assert!(start.caller.is_none());

        let start = super::super::start_for_request(
            &state,
            &headers,
            request(json!({
                "messages": prompt(),
                "session_id": "Nightly-Report",
                "timeout_secs": 30,
                "fail_on_agent_mismatch": true,
            })),
        )
        .expect("the request is a start");
        assert_eq!(
            start.target,
            RunTarget::Session(SessionId::from_name(session_id("nightly-report")))
        );
        assert_eq!(start.timeout, Some(Duration::from_secs(30)));
        assert!(start.fail_on_agent_mismatch);

        state.streaming_timeout_secs = 0;
        let start = super::super::start_for_request(
            &state,
            &headers,
            request(json!({ "messages": prompt() })),
        )
        .expect("the request is a start");
        assert_eq!(start.timeout, None);
    }

    /// The start's liveness, before it goes to the runtime: `Continue` when
    /// the field is missing, otherwise the policy it names. Grace is always
    /// zero.
    #[tokio::test]
    async fn the_starts_liveness_policy_is_the_requests_or_continue_with_no_grace() {
        let state = AppState::for_tests(vec![config(AGENT)]);
        let headers = axum::http::HeaderMap::new();
        for (body, policy) in [
            (json!({ "messages": prompt() }), LivenessPolicy::Continue),
            (
                json!({ "messages": prompt(), "liveness_policy": "cancel" }),
                LivenessPolicy::Cancel,
            ),
            (
                json!({ "messages": prompt(), "liveness_policy": "CANCEL" }),
                LivenessPolicy::Cancel,
            ),
            (
                json!({ "messages": prompt(), "liveness_policy": "Continue" }),
                LivenessPolicy::Continue,
            ),
        ] {
            let request: super::super::StartRunRequest =
                serde_json::from_value(body.clone()).expect("a start request");
            let start = super::super::start_for_request(&state, &headers, request)
                .expect("the request is a start");
            assert_eq!(
                start.liveness,
                Liveness {
                    policy,
                    grace: Duration::ZERO,
                },
                "{body}"
            );
        }
    }

    /// The run's `agent.stream` span starts its own trace and has the run
    /// id. The request's span has the run id as `http.request_id`. When the
    /// runtime refuses a start, its `agent.stream` span records an error.
    #[cfg(feature = "otel")]
    #[tokio::test]
    async fn the_runs_span_is_a_root_that_names_the_run_and_a_refusal_is_recorded_on_its_span() {
        use aura::test_span_capture::CapturedSpans;
        use opentelemetry::trace::{SpanId, Status};

        let captured = CapturedSpans::default();
        let _subscriber = captured.install();
        // See `a_run_that_never_starts_ends_its_span_with_an_error`.
        let _second = tracing::Dispatch::new(tracing::subscriber::NoSubscriber::default());
        let stores = Stores::new();
        let gate = Arc::new(Semaphore::new(0));
        let state = gated_state(&stores, &gate);
        let body = json!({ "messages": prompt(), "session_id": "s1" });
        let summary = accepted_summary(post_start(&state, &body).await).await;
        let run = run_in(&summary);
        let (status, ..) = refusal(post_start(&state, &body).await).await;
        assert_eq!(status, StatusCode::CONFLICT);
        gate.add_permits(1);
        ended(&state, run).await;
        eventually(
            "both runs' spans and both requests' spans have closed",
            || {
                let spans = captured.spans();
                spans
                    .iter()
                    .filter(|span| span.name == "agent.stream")
                    .count()
                    == 2
                    && spans.iter().filter(|span| span.name == "start_run").count() == 2
            },
        )
        .await;

        /// The parts of a closed span the test checks.
        #[derive(Debug)]
        struct ClosedSpan {
            name: String,
            parent: SpanId,
            status: Status,
            run_id: Option<String>,
            request_id: Option<String>,
        }
        let closed_spans: Vec<ClosedSpan> = captured
            .spans()
            .iter()
            .map(|span| {
                let attribute = |key: &str| {
                    span.attributes
                        .iter()
                        .find(|attribute| attribute.key.as_str() == key)
                        .map(|attribute| attribute.value.to_string())
                };
                ClosedSpan {
                    name: span.name.to_string(),
                    parent: span.parent_span_id,
                    status: span.status.clone(),
                    run_id: attribute("run.id"),
                    request_id: attribute("http.request_id"),
                }
            })
            .collect();
        let run_text = run.to_string();
        let streams: Vec<&ClosedSpan> = closed_spans
            .iter()
            .filter(|span| span.name == "agent.stream")
            .collect();
        for stream in &streams {
            assert_eq!(stream.parent, SpanId::INVALID, "{stream:?}");
        }
        let accepted = streams
            .iter()
            .find(|span| span.run_id.as_ref() == Some(&run_text))
            .unwrap_or_else(|| panic!("the run's span names it: {streams:?}"));
        assert!(
            !matches!(accepted.status, Status::Error { .. }),
            "{accepted:?}"
        );
        let refused = streams
            .iter()
            .find(|span| span.run_id.is_none())
            .unwrap_or_else(|| panic!("the refused start's span names no run: {streams:?}"));
        assert!(
            matches!(&refused.status, Status::Error { description } if description.contains(&run_text)),
            "{refused:?}"
        );
        assert!(
            closed_spans
                .iter()
                .any(|span| span.name == "start_run" && span.request_id.as_ref() == Some(&run_text)),
            "{closed_spans:?}"
        );
    }

    /// The request's `start_run` span ends with the 202, while the run's
    /// agent is still being prepared. The run's `agent.stream` span is still
    /// open then.
    ///
    /// The agent factory is called while the agent is prepared and can't
    /// await, so it blocks its thread until the test lets it go. That needs
    /// a runtime with more than one thread.
    #[cfg(feature = "otel")]
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn the_requests_span_ends_with_the_202_while_the_agent_is_prepared() {
        use aura::test_span_capture::CapturedSpans;

        let captured = CapturedSpans::default();
        let _subscriber = captured.install();
        // See `a_run_that_never_starts_ends_its_span_with_an_error`.
        let _second = tracing::Dispatch::new(tracing::subscriber::NoSubscriber::default());
        let (release_preparation, preparation_released) = std::sync::mpsc::channel::<()>();
        let preparation_released = std::sync::Mutex::new(preparation_released);
        let stores = Stores::new();
        let state = state_over(vec![config(AGENT)], &stores, move |_, run| {
            preparation_released
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .recv()
                .expect("the test lets the preparation go");
            answering(run, "answer")
        });

        let summary = accepted_summary(
            post_start(&state, &json!({ "messages": prompt(), "session_id": "s1" })).await,
        )
        .await;
        let closed_span_names: Vec<String> = captured
            .spans()
            .iter()
            .map(|span| span.name.to_string())
            .collect();
        release_preparation
            .send(())
            .expect("the agent factory is waiting");
        assert!(
            closed_span_names.iter().any(|name| name == "start_run"),
            "{closed_span_names:?}"
        );
        assert!(
            !closed_span_names.iter().any(|name| name == "agent.stream"),
            "{closed_span_names:?}"
        );
        ended(&state, run_in(&summary)).await;
    }

    /// The caller metadata on the start built from the given headers, empty
    /// when the start has no caller.
    fn metadata_of_start(headers: &HeaderMap) -> RunMetadata {
        let state = AppState::for_tests(vec![config(AGENT)]);
        let request =
            serde_json::from_value(json!({ "messages": prompt() })).expect("a start request");
        let start = super::super::start_for_request(&state, headers, request)
            .expect("the request is a start");
        start
            .caller
            .map(|caller| {
                assert_eq!(caller.user, None, "a start has no user");
                caller.metadata
            })
            .unwrap_or_default()
    }

    #[tokio::test]
    async fn repeated_metadata_headers_give_the_runs_caller_each_pair() {
        assert_eq!(
            metadata_of_start(&metadata_headers(&["team:sre", "ticket:INC-1"])),
            pairs(&[("team", "sre"), ("ticket", "INC-1")])
        );
    }

    /// A proxy may join repeated headers into one comma-separated line, so
    /// one header can carry several pairs.
    #[tokio::test]
    async fn one_metadata_header_of_pairs_joined_by_commas_gives_each_pair() {
        assert_eq!(
            metadata_of_start(&metadata_headers(&["team:sre,ticket:INC-1"])),
            pairs(&[("team", "sre"), ("ticket", "INC-1")])
        );
        assert_eq!(
            metadata_of_start(&metadata_headers(&[
                "team:sre",
                "ticket:INC-1, source:cron"
            ])),
            pairs(&[("team", "sre"), ("ticket", "INC-1"), ("source", "cron")])
        );
    }

    #[tokio::test]
    async fn a_metadata_pair_splits_at_its_first_colon() {
        assert_eq!(
            metadata_of_start(&metadata_headers(&["url:https://example.com:8443/a"])),
            pairs(&[("url", "https://example.com:8443/a")])
        );
    }

    #[tokio::test]
    async fn a_metadata_key_and_value_are_trimmed_and_a_value_may_be_empty() {
        assert_eq!(
            metadata_of_start(&metadata_headers(&["  team :  sre on call  ", "note:"])),
            pairs(&[("team", "sre on call"), ("note", "")])
        );
    }

    /// Empty list entries are skipped (RFC 9110), so headers with only
    /// empty entries give no metadata.
    #[tokio::test]
    async fn an_empty_metadata_element_is_ignored() {
        assert_eq!(
            metadata_of_start(&metadata_headers(&[",team:sre,, ,ticket:INC-1,", " "])),
            pairs(&[("team", "sre"), ("ticket", "INC-1")])
        );
        assert_eq!(
            metadata_of_start(&metadata_headers(&[",", " , "])),
            RunMetadata::default()
        );
        assert_eq!(metadata_of_start(&HeaderMap::new()), RunMetadata::default());
    }

    #[tokio::test]
    async fn sixteen_metadata_pairs_are_the_most_a_start_takes() {
        let sixteen: Vec<String> = (1..=16).map(|n| format!("key{n}:{n}")).collect();
        let metadata = metadata_of_start(&metadata_headers(&[&sixteen.join(",")]));
        assert_eq!(metadata.len(), 16);
        assert_eq!(metadata.get("key16"), Some("16"));
    }

    /// Each row is a set of bad headers and a word the error must contain.
    /// No error message includes a header value, and nothing starts.
    #[tokio::test]
    async fn each_metadata_header_that_is_not_pairs_is_400_and_starts_nothing() {
        const VALUE: &str = "s3cret";
        let stores = Stores::new();
        let state = answering_state(&stores);
        let not_text = {
            let mut headers = HeaderMap::new();
            headers.append(
                "x-aura-metadata",
                HeaderValue::from_bytes(format!("team:{VALUE}\u{e9}").as_bytes())
                    .expect("a header value of bytes"),
            );
            headers
        };
        let seventeen: Vec<String> = (1..=17).map(|n| format!("key{n}:{VALUE}")).collect();
        let rows = [
            (not_text, "visible ASCII"),
            (metadata_headers(&[VALUE]), "no `:`"),
            (metadata_headers(&["team:sre", VALUE]), "no `:`"),
            (metadata_headers(&[&format!(":{VALUE}")]), "empty key"),
            (metadata_headers(&[&format!("  :{VALUE}")]), "empty key"),
            (
                metadata_headers(&["team:sre", &format!("team:{VALUE}")]),
                "`team` more than once",
            ),
            (
                metadata_headers(&[&format!("team:sre, team:{VALUE}")]),
                "`team` more than once",
            ),
            (metadata_headers(&[&seventeen.join(",")]), "more than 16"),
            (
                metadata_headers(&[&seventeen[..9].join(","), &seventeen[9..].join(",")]),
                "more than 16",
            ),
        ];

        for (headers, words) in rows {
            let shown = format!("{headers:?}");
            let (status, message, kind) = refusal(
                post_start_with_headers(&state, &json!({ "messages": prompt() }), headers).await,
            )
            .await;
            assert_eq!(status, StatusCode::BAD_REQUEST, "{shown}: {message}");
            assert_eq!(kind, "invalid_request_error", "{shown}");
            assert!(message.contains("`x-aura-metadata`"), "{shown}: {message}");
            assert!(message.contains(words), "{shown}: {message}");
            assert!(!message.contains(VALUE), "{shown}: {message}");
        }
        assert!(
            state
                .runtime
                .list(&RunFilter::default())
                .await
                .expect("the run store lists runs")
                .is_empty()
        );
    }

    /// A start with metadata puts it on its `agent.stream` span as one JSON
    /// object. A start without metadata has no `metadata` attribute.
    ///
    /// Tracing caches whether a span is enabled per call site, based on the
    /// first thread that reaches it. If another test's thread (with no
    /// subscriber) reaches `agent_stream_span` first, the span would be
    /// disabled here. So the test swaps in a span created here, which no
    /// other thread touches.
    #[cfg(feature = "otel")]
    #[tokio::test]
    async fn a_starts_metadata_is_one_json_attribute_on_its_runs_span() {
        use aura::test_span_capture::CapturedSpans;

        let captured = CapturedSpans::default();
        let _subscriber = captured.install();
        let stores = Stores::new();
        let state = answering_state(&stores);
        let start_with = |headers: &HeaderMap| {
            let request =
                serde_json::from_value(json!({ "messages": prompt() })).expect("a start request");
            let mut start = super::super::start_for_request(&state, headers, request)
                .expect("the request is a start");
            start.span =
                tracing::info_span!(parent: None, "agent.stream", run.id = tracing::field::Empty);
            start
        };
        let mut runs = Vec::new();
        for headers in [
            metadata_headers(&["team:sre", "ticket:INC-1, url:https://example.com/a"]),
            HeaderMap::new(),
        ] {
            let snapshot = state
                .runtime
                .start_accepted(start_with(&headers))
                .await
                .map(AcceptedStart::into_snapshot)
                .expect("the run is accepted");
            runs.push(snapshot.facts().run().run_id);
        }
        let [with_metadata, without_metadata] = runs[..] else {
            panic!("two runs started: {runs:?}");
        };
        ended(&state, with_metadata).await;
        ended(&state, without_metadata).await;
        // Run id and `metadata` from each closed `agent.stream` span. The
        // spans the starts were built with were swapped out, so they have no
        // run id.
        let metadata_by_run = || -> HashMap<String, Option<String>> {
            captured
                .spans()
                .iter()
                .filter(|span| span.name == "agent.stream")
                .filter_map(|span| {
                    let attribute = |key: &str| {
                        span.attributes
                            .iter()
                            .find(|attribute| attribute.key.as_str() == key)
                            .map(|attribute| attribute.value.to_string())
                    };
                    Some((attribute("run.id")?, attribute("metadata")))
                })
                .collect()
        };
        eventually("both runs' spans have closed", || {
            let closed = metadata_by_run();
            closed.contains_key(&with_metadata.to_string())
                && closed.contains_key(&without_metadata.to_string())
        })
        .await;

        let closed = metadata_by_run();
        let metadata = closed[&with_metadata.to_string()]
            .as_deref()
            .expect("the span of the run with metadata has a `metadata` attribute");
        assert_eq!(
            serde_json::from_str::<Value>(metadata).expect("the attribute is JSON"),
            json!({ "team": "sre", "ticket": "INC-1", "url": "https://example.com/a" })
        );
        assert_eq!(closed[&without_metadata.to_string()], None);
    }

    /// The runtime prepares the agent from its config, so the MCP server
    /// gets the forwarded headers. The mock server answers 404 to
    /// everything, so the MCP connection and the model call (also sent to
    /// the mock) both fail. The test only checks the request the MCP server
    /// received.
    #[tokio::test]
    async fn a_header_an_mcp_servers_mapping_names_reaches_that_server_from_a_start() {
        let stand_in = wiremock::MockServer::start().await;
        let forwarding = aura_config::load_config_from_str(&format!(
            r#"
[agent]
name = "{AGENT}"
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
"#,
            uri = stand_in.uri()
        ))
        .expect("the config loads");
        let state = Arc::new(AppState::for_tests(vec![forwarding]));
        let mut headers = HeaderMap::new();
        headers.insert("x-tenant", HeaderValue::from_static("acme"));

        let summary = accepted_summary(
            post_start_with_headers(&state, &json!({ "messages": prompt() }), headers).await,
        )
        .await;

        let mcp_request = tokio::time::timeout(PATIENCE, async {
            loop {
                let received = stand_in
                    .received_requests()
                    .await
                    .expect("the stand-in records requests");
                if let Some(request) = received
                    .into_iter()
                    .find(|request| request.url.path() == "/mcp")
                {
                    return request;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("the MCP server gets a request in time");
        assert_eq!(
            mcp_request
                .headers
                .get("x-tenant-token")
                .map(|value| value.to_str().expect("a text header")),
            Some("acme")
        );
        ended(&state, run_in(&summary)).await;
    }

    /// A `headers_from_request` mapping that names the claim token header
    /// forwards nothing for it, though the start carries one. The other
    /// mapping shows the MCP server got the start's forwarded headers.
    #[tokio::test]
    async fn a_mapping_naming_the_claim_token_header_forwards_nothing_from_a_start() {
        let stand_in = wiremock::MockServer::start().await;
        let forwarding = aura_config::load_config_from_str(&format!(
            r#"
[agent]
name = "{AGENT}"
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
        let state = Arc::new(AppState::for_tests(vec![forwarding]));
        let mut headers = HeaderMap::new();
        headers.insert("x-tenant", HeaderValue::from_static("acme"));
        headers.insert(
            aura_events::header_names::CLAIM_TOKEN,
            HeaderValue::from_str(&ClaimToken::mint().hyphenated()).unwrap(),
        );

        let summary = accepted_summary(
            post_start_with_headers(&state, &json!({ "messages": prompt() }), headers).await,
        )
        .await;

        let mcp_request = tokio::time::timeout(PATIENCE, async {
            loop {
                let received = stand_in
                    .received_requests()
                    .await
                    .expect("the stand-in records requests");
                if let Some(request) = received
                    .into_iter()
                    .find(|request| request.url.path() == "/mcp")
                {
                    return request;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("the MCP server gets a request in time");
        assert_eq!(
            mcp_request
                .headers
                .get("x-tenant-token")
                .map(|value| value.to_str().expect("a text header")),
            Some("acme")
        );
        assert_eq!(mcp_request.headers.get("x-forwarded-claim"), None);
        ended(&state, run_in(&summary)).await;
    }

    #[tokio::test]
    async fn a_start_after_a_drain_is_503_as_the_server_answers_while_it_shuts_down() {
        let stores = Stores::new();
        let state = answering_state(&stores);
        state.runtime.drain(Duration::ZERO).await;

        let (status, message, kind) =
            refusal(post_start(&state, &json!({ "messages": prompt() })).await).await;

        assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(kind, "service_unavailable");
        assert_eq!(message, "Server is shutting down");
    }

    /// `refused_start` for every runtime refusal, including ones this route
    /// can't hit. No response leaks a store error or the text of an
    /// unexpected error.
    #[tokio::test]
    async fn each_refusal_of_a_start_has_its_status_and_type() {
        use aura::Conversation;
        use aura::runtime::BusyLane;
        use aura_events::run::{LivenessPolicy, ObserverId};

        const STORE_TEXT: &str = "disk on fire";
        const START_FAILED: &str = "The run could not be started";
        let recoverable =
            || SessionStoreError::Recoverable(StoreFault::new(std::io::Error::other(STORE_TEXT)));
        let lasting = || SessionStoreError::Request {
            reason: STORE_TEXT.to_owned(),
        };
        let live_run = RunId::mint();
        let claimant = ObserverId::new("ob_holder").expect("an observer id");
        let busy_run = RunId::mint();
        let conversation = Conversation::new(session_id("chat"));
        let lanes = Box::new(std::array::from_fn(|_| BusyLane::Running { run: busy_run }));

        // Each row: the refusal, the status, the error type, and text the
        // message must contain (`None` for the generic 500).
        let rows: Vec<(StartError, StatusCode, &str, Option<String>)> = vec![
            (
                StartError::RunInProgress(live_run),
                StatusCode::CONFLICT,
                "session_busy",
                Some(live_run.to_string()),
            ),
            (
                StartError::AlreadyClaimed { by: claimant },
                StatusCode::CONFLICT,
                "session_claimed",
                Some("ob_holder".to_owned()),
            ),
            (
                StartError::SessionAgentMismatch {
                    session: session_id("s1"),
                    session_agent: "a".to_owned(),
                    requested_agent: "b".to_owned(),
                },
                StatusCode::BAD_REQUEST,
                "invalid_request_error",
                Some("`a`, not `b`".to_owned()),
            ),
            (
                StartError::ShuttingDown,
                StatusCode::SERVICE_UNAVAILABLE,
                "service_unavailable",
                Some("Server is shutting down".to_owned()),
            ),
            (
                StartError::Store(recoverable()),
                StatusCode::SERVICE_UNAVAILABLE,
                "service_unavailable",
                Some(
                    "The session store is not taking writes right now; try again later".to_owned(),
                ),
            ),
            (
                StartError::Store(lasting()),
                StatusCode::INTERNAL_SERVER_ERROR,
                "internal_error",
                Some("The session store failed".to_owned()),
            ),
            (
                StartError::BehindRefusedWrite {
                    refusal: recoverable(),
                },
                StatusCode::SERVICE_UNAVAILABLE,
                "service_unavailable",
                Some(
                    "The session store is not taking writes right now; try again later".to_owned(),
                ),
            ),
            (
                StartError::BehindRefusedWrite { refusal: lasting() },
                StatusCode::INTERNAL_SERVER_ERROR,
                "internal_error",
                Some("The session store failed".to_owned()),
            ),
            (
                StartError::RunEndedBeforeAccepted { run: live_run },
                StatusCode::INTERNAL_SERVER_ERROR,
                "internal_error",
                None,
            ),
            (
                StartError::AgentRequired,
                StatusCode::INTERNAL_SERVER_ERROR,
                "internal_error",
                None,
            ),
            (
                StartError::NoSuchAgent("nope".to_owned()),
                StatusCode::INTERNAL_SERVER_ERROR,
                "internal_error",
                None,
            ),
            (
                StartError::ConversationBusy {
                    conversation,
                    lanes,
                },
                StatusCode::INTERNAL_SERVER_ERROR,
                "internal_error",
                None,
            ),
            (
                StartError::PolicyUnsupported {
                    policy: LivenessPolicy::Continue,
                    agent: AGENT.to_owned(),
                },
                StatusCode::INTERNAL_SERVER_ERROR,
                "internal_error",
                None,
            ),
        ];

        for (error, status, kind, words) in rows {
            let (answered_status, message, answered_kind) =
                refusal(super::super::refused_start(&error)).await;
            assert_eq!(answered_status, status, "{error:?}");
            assert_eq!(answered_kind, kind, "{error:?}");
            assert!(!message.contains(STORE_TEXT), "{error:?}: {message}");
            match words {
                Some(words) => assert!(message.contains(&words), "{error:?}: {message}"),
                None => assert_eq!(message, START_FAILED, "{error:?}"),
            }
        }
    }
}

mod refusals {
    use super::*;

    /// A missing route is axum's empty 404. A missing session or run is a
    /// 404 in the error envelope.
    #[tokio::test]
    async fn an_unknown_session_or_run_is_404_in_the_error_envelope() {
        let stores = Stores::new();
        let state = answering_state(&stores);
        let unknown = RunId::mint();

        for response in [
            get(&state, "/aura/sessions/nope").await,
            get(&state, &format!("/aura/runs/{unknown}")).await,
            get(&state, &format!("/aura/runs/{unknown}/events")).await,
            cancel(&state, unknown).await,
        ] {
            assert_eq!(response.status(), StatusCode::NOT_FOUND);
            let (_, message, kind) = refusal(response).await;
            assert_eq!(kind, "not_found");
            assert!(!message.is_empty());
        }
    }

    /// After a drain the runtime attaches no observer, so the session events
    /// route answers as the server does while it shuts down. The run events
    /// route attaches nothing, so it still reads the ended run from the
    /// stores.
    #[tokio::test]
    async fn the_session_events_route_on_a_drained_runtime_is_503() {
        let stores = Stores::new();
        let state = answering_state(&stores);
        let run = start(&state, on_session("s1")).await;
        ended(&state, run).await;
        state.runtime.drain(Duration::ZERO).await;

        let (status, message, kind) = refusal(get(&state, "/aura/sessions/s1/events").await).await;
        assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(message, "Server is shutting down");
        assert_eq!(kind, "service_unavailable");

        let response = get(&state, &format!("/aura/runs/{run}/events")).await;
        assert_event_stream(&response);
        let messages = SseReader::new(response).rest().await;
        assert_eq!(
            messages.into_iter().map(normalised).collect::<Vec<_>>(),
            answered_run("s1", run, 1, "answer 1")
        );
    }

    /// Claim and presence belong to a session, so the run events route
    /// takes `after_id` and `after_seq` alone. `claim` or `presence` there
    /// is a 400 for an unknown field, whatever its value, on a GET and on a
    /// HEAD. The ended run's session has a newer run, which a claim would
    /// have reached. That run goes on, and nothing is written to the
    /// session's journal.
    #[tokio::test]
    async fn claim_or_presence_on_the_run_events_route_is_400() {
        let stores = Stores::new();
        let count_of_runs = AtomicUsize::new(0);
        let state = state_over(
            vec![config(AGENT)],
            &stores,
            move |_, run| match count_of_runs.fetch_add(1, Ordering::SeqCst) {
                0 => answering(run, "answer 1"),
                _ => pending(run),
            },
        );
        let ended_run = start(&state, on_session("s1")).await;
        ended(&state, ended_run).await;
        let live_run = start_next(&state, || on_session("s1")).await;
        running(&state, live_run).await;
        let s1 = session_id("s1");
        // `running` returns once the run's `Started` is journaled, and its
        // `SessionInfo` comes after that, so wait for it before counting.
        let has_session_info = || async {
            let Some(newest) = stores
                .journals
                .latest(&s1)
                .await
                .expect("the journal store answers")
            else {
                return false;
            };
            stores
                .journals
                .read(&s1, seq(1), newest, 64)
                .await
                .expect("the journal store answers")
                .iter()
                .any(|entry| {
                    matches!(
                        entry,
                        JournalEntry::Event(event)
                            if event.run_id == Some(live_run)
                                && matches!(
                                    &event.payload,
                                    SessionEventPayload::Agent(agent)
                                        if matches!(agent.payload, AgentEventPayload::SessionInfo { .. })
                                )
                    )
                })
        };
        tokio::time::timeout(PATIENCE, async {
            while !has_session_info().await {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .expect("the run's `SessionInfo` is journaled in time");
        let newest = || async {
            stores
                .journals
                .latest(&s1)
                .await
                .expect("the journal store answers")
        };
        let before = newest().await;

        for query in [
            "claim=true",
            "claim=false",
            "presence=true",
            "claim=true&presence=true",
        ] {
            let uri = format!("/aura/runs/{ended_run}/events?{query}");
            let response = get(&state, &uri).await;
            assert_eq!(response.status(), StatusCode::BAD_REQUEST, "{uri}");
            let (_, message, kind) = refusal(response).await;
            assert_eq!(kind, "invalid_request_error", "{uri}");
            assert!(message.contains("unknown field"), "{uri}: {message}");
            let head = send(
                &state,
                Request::head(&uri).body(Body::empty()).expect("a request"),
            )
            .await;
            assert_eq!(head.status(), StatusCode::BAD_REQUEST, "HEAD {uri}");
        }

        // A detach would be written after the response, so wait a moment
        // for one before checking that none was written.
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert_eq!(newest().await, before, "nothing was written to the session");
        assert_eq!(
            state.runtime.session_state(&s1),
            Some(AgentState::Running),
            "the newer run goes on"
        );
        state.runtime.drain(Duration::ZERO).await;
    }

    /// `after_id` and `after_seq` together point to the last event seen, so
    /// one without the other is a 400 whose message names both. That holds
    /// on either events route, on a GET and on a HEAD. Nothing is attached,
    /// so nothing is written to the session's journal.
    #[tokio::test]
    async fn one_of_after_id_and_after_seq_without_the_other_is_400() {
        let stores = Stores::new();
        let state = answering_state(&stores);
        let run = start(&state, on_session("s1")).await;
        let last_seen = ended(&state, run).await.run().latest_event;
        let s1 = session_id("s1");
        let newest = || async {
            stores
                .journals
                .latest(&s1)
                .await
                .expect("the journal store answers")
        };
        let before = newest().await;

        for uri in [
            format!("/aura/sessions/s1/events?after_id={}", last_seen.id),
            format!("/aura/sessions/s1/events?after_seq={}", last_seen.seq),
            format!("/aura/runs/{run}/events?after_id={}", last_seen.id),
            format!("/aura/runs/{run}/events?after_seq={}", last_seen.seq),
        ] {
            let response = get(&state, &uri).await;
            assert_eq!(response.status(), StatusCode::BAD_REQUEST, "{uri}");
            let (_, message, kind) = refusal(response).await;
            assert_eq!(kind, "invalid_request_error", "{uri}");
            assert!(
                message.contains("`after_id` and `after_seq`"),
                "{uri}: {message}"
            );
            let head = send(
                &state,
                Request::head(&uri).body(Body::empty()).expect("a request"),
            )
            .await;
            assert_eq!(head.status(), StatusCode::BAD_REQUEST, "HEAD {uri}");
        }

        // A detach would be written after the response, so wait a moment
        // for one before checking that none was written.
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert_eq!(newest().await, before, "nothing was written to the session");
    }

    #[tokio::test]
    async fn a_query_or_id_that_cannot_be_parsed_is_400_in_the_error_envelope() {
        let stores = Stores::new();
        let state = answering_state(&stores);
        let run = start(&state, on_session("s1")).await;
        let event = ended(&state, run).await.run().latest_event.id;

        let mut responses = Vec::new();
        for uri in [
            "/aura/sessions?limit=abc".to_owned(),
            "/aura/sessions?cursor=".to_owned(),
            "/aura/sessions?state=runing".to_owned(),
            "/aura/sessions?staet=running".to_owned(),
            "/aura/runs?status=nope".to_owned(),
            "/aura/runs?cursor=nope".to_owned(),
            "/aura/runs?limit=-1".to_owned(),
            "/aura/runs/not-a-run".to_owned(),
            "/aura/runs/not-a-run/events".to_owned(),
            "/aura/sessions/s1/events?after_id=x&after_seq=1".to_owned(),
            "/aura/sessions/s1/events?after_id=3&after_seq=3".to_owned(),
            "/aura/sessions/s1/events?after_id=00000000-0000-0000-0000-000000000000&after_seq=1"
                .to_owned(),
            format!("/aura/sessions/s1/events?after_id={event}&after_seq=0"),
            format!("/aura/sessions/s1/events?after={event}"),
            format!("/aura/runs/{run}/events?after_id={event}&after_seq=x"),
            format!("/aura/runs/{run}/events?after={event}"),
            format!("/aura/runs/{run}/events?format=chat"),
        ] {
            responses.push((uri.clone(), get(&state, &uri).await));
        }
        responses.push((
            "POST /aura/runs/not-a-run/cancel".to_owned(),
            send(
                &state,
                Request::post("/aura/runs/not-a-run/cancel")
                    .body(Body::empty())
                    .expect("a request"),
            )
            .await,
        ));

        for (request, response) in responses {
            assert_eq!(response.status(), StatusCode::BAD_REQUEST, "{request}");
            let (_, message, kind) = refusal(response).await;
            assert_eq!(kind, "invalid_request_error", "{request}");
            assert!(!message.is_empty(), "{request}");
        }
    }
}

/// The SSE body read over subscriptions the runtime hands out. The frame
/// here writes one line naming each item, so these tests check what ends
/// the body without depending on what the envelope frame sends.
mod sse_body {
    use bytes::Bytes;
    use futures_util::StreamExt;
    use futures_util::stream::BoxStream;

    use super::super::events::{EventsRoute, sse_body};
    use super::*;
    use aura_events::event_types::EventTypeFilter;

    /// One line naming the item.
    fn named_frame(item: &JournalItem) -> Option<Bytes> {
        let line = match item {
            JournalItem::Recorded(event) => format!("event {}\n", event.seq),
            JournalItem::Gap { resumed_at } => format!("gap {resumed_at}\n"),
            JournalItem::Unknown { seq, .. } => format!("unknown {seq}\n"),
            JournalItem::StoreUnreadable { from } => format!("unreadable from {from}\n"),
        };
        Some(Bytes::from(line))
    }

    /// Everything the body sends, up to its end.
    async fn text_of(body: BoxStream<'static, Result<Bytes, std::io::Error>>) -> String {
        tokio::time::timeout(
            PATIENCE,
            body.map(|chunk| {
                String::from_utf8(chunk.expect("a body chunk").to_vec()).expect("UTF-8")
            })
            .collect::<String>(),
        )
        .await
        .expect("the body ends in time")
    }

    /// A collecting observer of `session`, reading from the start.
    async fn reader_of(state: &Arc<AppState>, session: &str) -> aura::runtime::Subscription {
        state
            .runtime
            .attach(
                &session_id(session),
                Attach::collecting().from(Cursor::Start),
            )
            .await
            .expect("the observer attaches")
    }

    /// A state with one run on `s1` that answered and ended. Its stream
    /// holds events 1 to 6.
    async fn one_ended_run(stores: &Stores) -> (Arc<AppState>, RunId) {
        let state = answering_state(stores);
        let run = start(&state, on_session("s1")).await;
        ended(&state, run).await;
        (state, run)
    }

    #[tokio::test]
    async fn the_body_ends_after_sending_the_item_at_the_last_number() {
        let (state, run) = one_ended_run(&Stores::new()).await;
        let body = sse_body(
            reader_of(&state, "s1").await,
            named_frame,
            EventTypeFilter::Every,
            EventsRoute::Run {
                run,
                last_number: Some(seq(3)),
                ending_on_record: true,
            },
            None,
            std::future::pending(),
            None,
        );
        assert_eq!(text_of(body).await, "event 1\nevent 2\nevent 3\n");
    }

    /// A stream opened with a gap resumes at the first item's number.
    #[tokio::test]
    async fn a_gap_opening_a_stream_resumes_at_the_first_item() {
        let (state, run) = one_ended_run(&Stores::new()).await;
        let body = sse_body(
            super::super::events::opened_with_gap(reader_of(&state, "s1").await),
            named_frame,
            EventTypeFilter::Every,
            EventsRoute::Run {
                run,
                last_number: Some(seq(2)),
                ending_on_record: true,
            },
            None,
            std::future::pending(),
            None,
        );
        assert_eq!(text_of(body).await, "gap 1\nevent 1\nevent 2\n");
    }

    /// The reader attaches while the run is going, so its own attach is
    /// among the run's events. The body ends with the run's ending.
    #[tokio::test]
    async fn the_body_ends_after_the_runs_terminal_event() {
        let stores = Stores::new();
        let gate = Arc::new(Semaphore::new(0));
        let state = gated_state(&stores, &gate);
        let run = start(&state, on_session("s1")).await;
        running(&state, run).await;
        let body = sse_body(
            reader_of(&state, "s1").await,
            named_frame,
            EventTypeFilter::Every,
            EventsRoute::Run {
                run,
                last_number: None,
                ending_on_record: true,
            },
            None,
            std::future::pending(),
            None,
        );

        gate.add_permits(1);
        let text = text_of(body).await;
        let latest = latest_event_of(&ended(&state, run).await);
        let expected: String = (1..=latest).map(|n| format!("event {n}\n")).collect();
        assert_eq!(text, expected);
    }

    /// The journal keeps three events of a session, so the first item a
    /// reader from the start gets is a gap past the last number. The gap is
    /// sent, and the body ends.
    #[tokio::test]
    async fn a_gap_past_the_last_number_is_sent_and_ends_the_body() {
        let stores = Stores::with_journals(InMemoryJournalStore::with_bounds(3, 8));
        let (state, run) = one_ended_run(&stores).await;
        let body = sse_body(
            reader_of(&state, "s1").await,
            named_frame,
            EventTypeFilter::Every,
            EventsRoute::Run {
                run,
                last_number: Some(seq(2)),
                ending_on_record: true,
            },
            None,
            std::future::pending(),
            None,
        );

        let text = text_of(body).await;
        let resumed_at: u64 = text
            .strip_prefix("gap ")
            .and_then(|rest| rest.strip_suffix('\n'))
            .and_then(|number| number.parse().ok())
            .unwrap_or_else(|| panic!("one gap line: {text:?}"));
        assert!(resumed_at > 2, "{text:?}");
    }

    /// The journal keeps two events of a session: the run's ending and the
    /// reader's own attach. The gap resumes at the last number, so the event
    /// at that number follows it, and the body sends both.
    #[tokio::test]
    async fn a_gap_that_resumes_at_the_last_number_is_followed_by_its_event() {
        let stores = Stores::with_journals(InMemoryJournalStore::with_bounds(2, 8));
        let (state, run) = one_ended_run(&stores).await;
        let body = sse_body(
            reader_of(&state, "s1").await,
            named_frame,
            EventTypeFilter::Every,
            EventsRoute::Run {
                run,
                last_number: Some(seq(6)),
                ending_on_record: true,
            },
            None,
            std::future::pending(),
            None,
        );
        assert_eq!(text_of(body).await, "gap 6\nevent 6\n");
    }

    /// The journal keeps three events of a session, so a reader of the
    /// first run never sees its ending: a gap, then events of the second
    /// run, which the body skips. The items end after the second run's
    /// first event, as the runtime ends them at a gap past an ending on
    /// record, and the body ends with the gap alone.
    #[tokio::test]
    async fn the_body_of_a_run_skips_an_event_of_another_run_after_a_gap() {
        let stores = Stores::with_journals(InMemoryJournalStore::with_bounds(3, 8));
        let (state, first) = one_ended_run(&stores).await;
        let second = start_next(&state, || on_session("s1")).await;
        ended(&state, second).await;
        let body = sse_body(
            reader_of(&state, "s1").await.take(2),
            named_frame,
            EventTypeFilter::Every,
            EventsRoute::Run {
                run: first,
                last_number: None,
                ending_on_record: true,
            },
            None,
            std::future::pending(),
            None,
        );

        let text = text_of(body).await;
        let resumed_at: u64 = text
            .strip_prefix("gap ")
            .and_then(|rest| rest.strip_suffix('\n'))
            .and_then(|number| number.parse().ok())
            .unwrap_or_else(|| panic!("one gap line and nothing else: {text:?}"));
        assert!(resumed_at > 5, "{text:?}");
    }

    /// With the run's last number given, an event of another run at or
    /// before it means the journal's numbers belong to another run: the
    /// store forgot the session and a later run numbered it again. The body
    /// sends one gap past the run's last number, and ends.
    #[tokio::test]
    async fn an_event_of_another_run_before_the_last_number_is_one_gap_past_it() {
        let stores = Stores::new();
        let (state, _) = one_ended_run(&stores).await;
        let body = sse_body(
            reader_of(&state, "s1").await,
            named_frame,
            EventTypeFilter::Every,
            EventsRoute::Run {
                run: RunId::mint(),
                last_number: Some(seq(5)),
                ending_on_record: true,
            },
            None,
            std::future::pending(),
            None,
        );

        assert_eq!(text_of(body).await, "gap 6\n");
    }

    /// A drain lets go of every session and its journal, which ends the
    /// subscription.
    #[tokio::test]
    async fn the_body_ends_when_its_subscription_ends() {
        let stores = Stores::new();
        let state = answering_state(&stores);
        let body = sse_body(
            reader_of(&state, "s_idle").await,
            named_frame,
            EventTypeFilter::Every,
            EventsRoute::Session,
            None,
            std::future::pending(),
            None,
        );

        state.runtime.drain(Duration::from_millis(10)).await;
        text_of(body).await;
    }

    /// A live run read whose run's ending is not on the stream, as when it
    /// was given up, skips the session's next run's events, and when its
    /// items end, as the runtime ends them once the run settles, it ends
    /// with `stream_closing` and `store_unavailable`, naming the last event
    /// it sent.
    #[tokio::test]
    async fn a_live_run_read_skips_the_next_runs_events_and_without_the_ending_is_closed_as_unavailable()
     {
        let (state, first) = one_ended_run(&Stores::new()).await;
        let second = start_next(&state, || on_session("s1")).await;
        ended(&state, second).await;
        let sent = first_recorded(&state, 5).await;
        let JournalItem::Recorded(last_sent) = &sent[4] else {
            panic!("not recorded: {:?}", sent[4]);
        };
        let items = reader_of(&state, "s1").await.take(8).filter(|item| {
            let ending = matches!(item, JournalItem::Recorded(event) if event.ends_run());
            std::future::ready(!ending)
        });
        let body = sse_body(
            items,
            named_frame,
            EventTypeFilter::Every,
            EventsRoute::Run {
                run: first,
                last_number: None,
                ending_on_record: false,
            },
            None,
            std::future::pending(),
            None,
        );

        let closing = closing_after(
            &text_of(body).await,
            "event 1\nevent 2\nevent 3\nevent 4\nevent 5\n",
        );
        assert_eq!(
            closing.data,
            json!({
                "reason": "store_unavailable",
                "resume_after": { "id": last_sent.id, "seq": 5 },
            })
        );
    }

    /// The recorded events a reader of the session `s1` from the start gets
    /// first, the given number of them.
    async fn first_recorded(state: &Arc<AppState>, count: usize) -> Vec<JournalItem> {
        reader_of(state, "s1").await.take(count).collect().await
    }

    /// The `stream_closing` message a body ends with, read from the end of
    /// its text after the given prefix.
    fn closing_after(text: &str, prefix: &str) -> SseMessage {
        let closing = text
            .strip_prefix(prefix)
            .unwrap_or_else(|| panic!("the body starts with {prefix:?}: {text:?}"));
        let closing = message_of(closing);
        assert_eq!(closing.event.as_deref(), Some("stream_closing"), "{text}");
        closing
    }

    /// At shutdown, a body that sent an event names it as the event to
    /// resume after, on the run route as on the session route.
    #[tokio::test]
    async fn at_shutdown_the_body_names_the_last_event_it_sent() {
        let (state, run) = one_ended_run(&Stores::new()).await;
        let sent = first_recorded(&state, 2).await;
        let JournalItem::Recorded(second) = &sent[1] else {
            panic!("not recorded: {:?}", sent[1]);
        };
        let second = json!({ "id": second.id, "seq": 2 });
        for route in [
            EventsRoute::Session,
            EventsRoute::Run {
                run,
                last_number: None,
                ending_on_record: true,
            },
        ] {
            let items =
                futures_util::stream::iter(sent.clone()).chain(futures_util::stream::pending());
            let body = sse_body(
                items,
                named_frame,
                EventTypeFilter::Every,
                route,
                None,
                std::future::ready(()),
                None,
            );

            let closing = closing_after(&text_of(body).await, "event 1\nevent 2\n");
            assert_eq!(
                closing.data,
                json!({ "reason": "server_shutting_down", "resume_after": second }),
                "{route:?}"
            );
        }
    }

    /// At shutdown, a body that sent nothing names the event the stream
    /// opened after, and names none when it opened from the start.
    #[tokio::test]
    async fn at_shutdown_a_body_that_sent_nothing_names_where_it_opened() {
        let (state, run) = one_ended_run(&Stores::new()).await;
        let sent = first_recorded(&state, 3).await;
        let JournalItem::Recorded(third) = &sent[2] else {
            panic!("not recorded: {:?}", sent[2]);
        };
        let opened_after = SessionEventRef::from(&**third);
        let route = EventsRoute::Run {
            run,
            last_number: None,
            ending_on_record: true,
        };

        let body = sse_body(
            futures_util::stream::pending(),
            named_frame,
            EventTypeFilter::Every,
            route,
            Some(opened_after),
            std::future::ready(()),
            None,
        );
        let closing = closing_after(&text_of(body).await, "");
        assert_eq!(
            closing.data,
            json!({
                "reason": "server_shutting_down",
                "resume_after": { "id": third.id, "seq": 3 },
            })
        );

        let body = sse_body(
            futures_util::stream::pending(),
            named_frame,
            EventTypeFilter::Every,
            EventsRoute::Session,
            None,
            std::future::ready(()),
            None,
        );
        let closing = closing_after(&text_of(body).await, "");
        assert_eq!(closing.data, json!({ "reason": "server_shutting_down" }));
    }

    /// A store that could not be read ends the body with `stream_closing`
    /// and `store_unavailable`, naming the last event sent, and with no gap.
    #[tokio::test]
    async fn a_store_that_could_not_be_read_ends_the_body_as_unavailable() {
        let (state, run) = one_ended_run(&Stores::new()).await;
        let sent = first_recorded(&state, 1).await;
        let JournalItem::Recorded(first) = &sent[0] else {
            panic!("not recorded: {:?}", sent[0]);
        };
        let items = futures_util::stream::iter(sent.clone()).chain(futures_util::stream::iter([
            JournalItem::StoreUnreadable { from: seq(2) },
            JournalItem::Gap { resumed_at: seq(4) },
        ]));
        let body = sse_body(
            items,
            named_frame,
            EventTypeFilter::Every,
            EventsRoute::Run {
                run,
                last_number: Some(seq(6)),
                ending_on_record: true,
            },
            None,
            std::future::pending(),
            None,
        );

        let closing = closing_after(&text_of(body).await, "event 1\n");
        assert_eq!(
            closing.data,
            json!({
                "reason": "store_unavailable",
                "resume_after": { "id": first.id, "seq": 1 },
            })
        );
    }

    /// A run read whose items end before the run's ending ends with
    /// `stream_closing` and `store_unavailable`. One whose last item is a gap
    /// that lost the ending ends after the gap, as it always has.
    #[tokio::test]
    async fn a_run_read_that_ends_before_the_ending_is_closed_as_unavailable() {
        let (state, run) = one_ended_run(&Stores::new()).await;
        let sent = first_recorded(&state, 2).await;
        let route = EventsRoute::Run {
            run,
            last_number: None,
            ending_on_record: true,
        };

        let body = sse_body(
            futures_util::stream::iter(sent.clone()),
            named_frame,
            EventTypeFilter::Every,
            route,
            None,
            std::future::pending(),
            None,
        );
        let closing = closing_after(&text_of(body).await, "event 1\nevent 2\n");
        assert_eq!(closing.data["reason"], "store_unavailable");

        let items = futures_util::stream::iter(sent).chain(futures_util::stream::iter([
            JournalItem::Gap { resumed_at: seq(9) },
        ]));
        let body = sse_body(
            items,
            named_frame,
            EventTypeFilter::Every,
            route,
            None,
            std::future::pending(),
            None,
        );
        assert_eq!(text_of(body).await, "event 1\nevent 2\ngap 9\n");
    }

    /// A run read whose items end while the server is shutting down, as a
    /// drain's end does, says the server is shutting down rather than that
    /// the store is unavailable.
    #[tokio::test]
    async fn a_run_read_whose_items_end_at_shutdown_says_shutting_down() {
        let (state, run) = one_ended_run(&Stores::new()).await;
        let sent = first_recorded(&state, 2).await;
        let body = sse_body(
            futures_util::stream::iter(sent),
            named_frame,
            EventTypeFilter::Every,
            EventsRoute::Run {
                run,
                last_number: None,
                ending_on_record: true,
            },
            None,
            std::future::ready(()),
            None,
        );

        let closing = closing_after(&text_of(body).await, "event 1\nevent 2\n");
        assert_eq!(closing.data["reason"], "server_shutting_down");
    }

    /// The run's six events are in the store and the reader's own attach
    /// is on its way, so all seven are ready when the body is first read,
    /// and all seven go out before the body ends with `stream_closing`.
    #[tokio::test]
    async fn shutdown_ends_the_body_after_the_items_ready_at_the_same_time() {
        let (state, _) = one_ended_run(&Stores::new()).await;
        let body = sse_body(
            reader_of(&state, "s1").await,
            named_frame,
            EventTypeFilter::Every,
            EventsRoute::Session,
            None,
            std::future::ready(()),
            None,
        );

        let text = text_of(body).await;
        let expected: String = (1..=7).map(|n| format!("event {n}\n")).collect();
        let closing = text
            .strip_prefix(&expected)
            .unwrap_or_else(|| panic!("the seven events go out first: {text}"));
        let closing = message_of(closing);
        assert_eq!(closing.event.as_deref(), Some("stream_closing"));
        assert_eq!(closing.data["reason"], "server_shutting_down");
        assert_eq!(closing.data["resume_after"]["seq"], 7);
    }

    #[tokio::test(start_paused = true)]
    async fn a_heartbeat_goes_out_every_period() {
        let stores = Stores::new();
        let state = answering_state(&stores);
        let mut body = sse_body(
            reader_of(&state, "s_idle").await,
            named_frame,
            EventTypeFilter::Every,
            EventsRoute::Session,
            None,
            std::future::pending(),
            Some(Duration::from_secs(5)),
        );

        let mut heartbeats = Vec::new();
        while heartbeats.len() < 3 {
            let chunk = tokio::time::timeout(PATIENCE, body.next())
                .await
                .expect("the body sends something in time")
                .expect("the body is still open")
                .expect("a body chunk");
            if chunk == HEARTBEAT.as_bytes() {
                heartbeats.push(tokio::time::Instant::now());
            }
        }
        assert_eq!(heartbeats[1] - heartbeats[0], Duration::from_secs(5));
        assert_eq!(heartbeats[2] - heartbeats[1], Duration::from_secs(5));
    }

    #[tokio::test(start_paused = true)]
    async fn with_no_period_no_heartbeat_goes_out() {
        let stores = Stores::new();
        let state = answering_state(&stores);
        let mut body = sse_body(
            reader_of(&state, "s_idle").await,
            named_frame,
            EventTypeFilter::Every,
            EventsRoute::Session,
            None,
            std::future::pending(),
            None,
        );

        let mut sent = Vec::new();
        while let Ok(chunk) = tokio::time::timeout(Duration::from_secs(60), body.next()).await {
            sent.push(
                chunk
                    .expect("the body is still open")
                    .expect("a body chunk"),
            );
        }
        assert!(
            !sent.iter().any(|chunk| chunk == HEARTBEAT.as_bytes()),
            "{sent:?}"
        );
    }
}

/// The routes' answers while the session store refuses writes or reads.
mod store_refusals {
    use aura_events::run::SessionEvent;

    use super::*;

    /// The store's own words, which no answer may carry.
    const STORE_TEXT: &str = "disk on fire";

    /// A journal store that refuses with the given refusal every append the
    /// given check picks while `refusing` is set, and fails every read with
    /// `read_refusal` while it holds one.
    struct RefusingJournalStore {
        inner: InMemoryJournalStore,
        refuses: fn(&SessionEventPayload) -> bool,
        refusal: SessionStoreError,
        read_refusal: std::sync::Mutex<Option<SessionStoreError>>,
        refusing: std::sync::atomic::AtomicBool,
        /// How many appends it has refused.
        refusals_made: std::sync::atomic::AtomicUsize,
    }

    impl RefusingJournalStore {
        /// Takes every append from now on.
        fn recover(&self) {
            self.refusing
                .store(false, std::sync::atomic::Ordering::SeqCst);
        }

        fn refusals_made(&self) -> usize {
            self.refusals_made.load(std::sync::atomic::Ordering::SeqCst)
        }
    }

    #[async_trait::async_trait]
    impl JournalStore for RefusingJournalStore {
        async fn append(
            &self,
            session: &SessionId,
            expected: Option<SequenceNumber>,
            id: SessionEventId,
            run_id: Option<RunId>,
            at: Timestamp,
            payload: SessionEventPayload,
        ) -> Result<Arc<SessionEvent>, SessionStoreError> {
            if self.refusing.load(std::sync::atomic::Ordering::SeqCst) && (self.refuses)(&payload) {
                self.refusals_made
                    .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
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
            if let Some(refusal) = self.read_refusal.lock().unwrap().clone() {
                return Err(refusal);
            }
            self.inner.read(session, from, to, limit).await
        }

        async fn latest(
            &self,
            session: &SessionId,
        ) -> Result<Option<SequenceNumber>, SessionStoreError> {
            self.inner.latest(session).await
        }
    }

    /// A state over a journal store that refuses with the given refusal
    /// every append the given check picks. Each run waits for a permit from
    /// the given gate, then answers.
    fn refusing_state(
        refuses: fn(&SessionEventPayload) -> bool,
        refusal: SessionStoreError,
        gate: &Arc<Semaphore>,
    ) -> (Arc<AppState>, Arc<RefusingJournalStore>) {
        let store = Arc::new(RefusingJournalStore {
            inner: InMemoryJournalStore::new(),
            refuses,
            refusal,
            read_refusal: std::sync::Mutex::new(None),
            refusing: std::sync::atomic::AtomicBool::new(true),
            refusals_made: std::sync::atomic::AtomicUsize::new(0),
        });
        let gate = Arc::clone(gate);
        let state = state_over_runtime_stores(
            vec![config(AGENT)],
            RuntimeStores {
                runs: Arc::new(InMemoryRunStore::new()),
                journals: Arc::clone(&store) as Arc<dyn JournalStore>,
                skills: Arc::new(InMemorySkillInvocationStore::new()),
            },
            move |_, run| gated(&gate, run, "an answer"),
        );
        (state, store)
    }

    fn store_request_failed() -> SessionStoreError {
        SessionStoreError::Request {
            reason: STORE_TEXT.to_owned(),
        }
    }

    fn store_recoverable() -> SessionStoreError {
        SessionStoreError::Recoverable(StoreFault::new(std::io::Error::other(STORE_TEXT)))
    }

    /// The refusal of a journal fenced (two writers detected).
    fn store_conflict() -> SessionStoreError {
        SessionStoreError::Conflict {
            expected: None,
            actual: None,
        }
    }

    fn stop_requested(payload: &SessionEventPayload) -> bool {
        matches!(
            payload,
            SessionEventPayload::Lifecycle(LifecycleEvent::StopRequested { .. })
        )
    }

    fn observer_attached(payload: &SessionEventPayload) -> bool {
        matches!(
            payload,
            SessionEventPayload::Lifecycle(LifecycleEvent::ObserverAttached { .. })
        )
    }

    fn nothing(_: &SessionEventPayload) -> bool {
        false
    }

    fn observer_detached(payload: &SessionEventPayload) -> bool {
        matches!(
            payload,
            SessionEventPayload::Lifecycle(LifecycleEvent::ObserverDetached { .. })
        )
    }

    /// A start on a session whose claim holder has left, while the store
    /// refuses the holder's detach, waits its turn behind the detach and is
    /// a 503 once the store refuses the detach again, with no `Accepted`.
    #[tokio::test]
    async fn a_start_behind_a_detach_the_store_refuses_is_503_with_no_accepted() {
        const SESSION: &str = "cs_0123456789abcdef0123456789abcdef";
        let gate = Arc::new(Semaphore::new(0));
        let (state, store) = refusing_state(observer_detached, store_recoverable(), &gate);
        let session = session_id(SESSION);
        let holder = state
            .runtime
            .attach(&session, Attach::claiming(ClaimToken::mint()))
            .await
            .expect("the holder claims the session");
        drop(holder);
        eventually("the store has refused the holder's detach", || {
            store.refusals_made() >= 1
        })
        .await;

        let (status, message, kind) = refusal(
            post_start(
                &state,
                &json!({ "messages": prompt(), "session_id": SESSION }),
            )
            .await,
        )
        .await;

        assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(kind, "service_unavailable");
        assert!(!message.contains(STORE_TEXT), "{message}");
        let newest = store
            .latest(&session)
            .await
            .expect("the journal store answers")
            .expect("the session has events");
        let entries = store
            .read(&session, seq(1), newest, 256)
            .await
            .expect("the journal store answers");
        assert!(
            matches!(
                &entries[..],
                [JournalEntry::Event(event)]
                    if matches!(
                        event.payload,
                        SessionEventPayload::Lifecycle(LifecycleEvent::ObserverAttached { .. })
                    )
            ),
            "only the holder's attach is written: {entries:?}"
        );
        state.runtime.drain(Duration::ZERO).await;
    }

    /// A cancel whose `StopRequested` the store refuses, with a refusal a
    /// later try can land, is a 503 that says the stop is recorded once the
    /// store recovers, without the store's words.
    #[tokio::test]
    async fn a_cancel_whose_stop_the_store_refuses_is_503_without_the_store_text() {
        let gate = Arc::new(Semaphore::new(0));
        let (state, _store) = refusing_state(stop_requested, store_recoverable(), &gate);
        let run = start(&state, on_session("s1")).await;
        running(&state, run).await;

        let (status, message, kind) = refusal(cancel(&state, run).await).await;

        assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(kind, "service_unavailable");
        assert_eq!(
            message,
            "The session store is not taking writes; the run was told to stop, and that is \
             recorded once the store recovers"
        );
        state.runtime.drain(Duration::ZERO).await;
    }

    /// A cancel whose `StopRequested` a journal fenced (two writers
    /// detected) refuses is a 500 that says the stop could not be
    /// recorded, without the store's words.
    #[tokio::test]
    async fn a_cancel_whose_stop_a_fenced_journal_refuses_is_500_without_the_store_text() {
        let gate = Arc::new(Semaphore::new(0));
        let conflict = SessionStoreError::Conflict {
            expected: Some(seq(3)),
            actual: Some(seq(4)),
        };
        let (state, _store) = refusing_state(stop_requested, conflict, &gate);
        let run = start(&state, on_session("s1")).await;
        running(&state, run).await;

        let (status, message, kind) = refusal(cancel(&state, run).await).await;

        assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR);
        assert_eq!(kind, "internal_error");
        assert_eq!(message, "The session store could not record the stop");
        state.runtime.drain(Duration::ZERO).await;
    }

    /// A cancel whose `StopRequested` the store refuses with a refusal no
    /// later try can get through is the 500 of a store that failed, without
    /// the store's words. The stop stays owed, and is written once the
    /// store takes it.
    #[tokio::test]
    async fn a_cancel_whose_stop_the_store_refuses_for_good_is_500_without_the_store_text() {
        let gate = Arc::new(Semaphore::new(0));
        let (state, _store) = refusing_state(stop_requested, store_request_failed(), &gate);
        let run = start(&state, on_session("s1")).await;
        running(&state, run).await;

        let (status, message, kind) = refusal(cancel(&state, run).await).await;

        assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR);
        assert_eq!(kind, "internal_error");
        assert_eq!(message, "The session store failed");
        state.runtime.drain(Duration::ZERO).await;
    }

    /// A reader following a live run on the run route, whose ending the
    /// store refuses with a refusal no later try can get through, waits
    /// with the stream open while the ending is owed, and reads it once the
    /// store takes it, with no `stream_closing`.
    #[tokio::test]
    async fn a_run_read_whose_ending_the_store_refuses_ends_at_the_ending_once_it_lands() {
        let gate = Arc::new(Semaphore::new(0));
        let (state, store) = refusing_state(run_ending, store_request_failed(), &gate);
        let run = start(&state, on_session("s1")).await;
        running(&state, run).await;
        let mut reader = SseReader::new(get(&state, &format!("/aura/runs/{run}/events")).await);

        gate.add_permits(1);
        eventually("the store has refused the run's ending", || {
            store.refusals_made() >= 1
        })
        .await;
        store.recover();
        let messages = reader.rest().await;

        assert!(
            messages.iter().all(|message| message.event.is_none()),
            "{messages:?}"
        );
        assert_eq!(
            messages
                .last()
                .map(|ending| ending.data["payload"]["event"]["type"].clone()),
            Some(json!("finished"))
        );
    }

    /// A reader that comes to a live run after a journal fenced (two writers
    /// detected) gave its ending up never sees that refusal, and another
    /// observer keeps the session held. The read ends anyway once the run
    /// settles with no ending, with `stream_closing` and
    /// `store_unavailable`.
    #[tokio::test]
    async fn a_late_run_read_whose_ending_was_given_up_closes_as_unavailable() {
        let gate = Arc::new(Semaphore::new(0));
        let (state, _store) = refusing_state(run_ending, store_conflict(), &gate);
        let run = start(&state, on_session("s1")).await;
        running(&state, run).await;
        let s1 = session_id("s1");
        let _holding_the_session = state
            .runtime
            .attach(&s1, Attach::collecting())
            .await
            .expect("the observer attaches");

        gate.add_permits(1);
        tokio::time::timeout(PATIENCE, state.runtime.idle())
            .await
            .expect("the run settles with no ending");
        let mut reader = SseReader::new(get(&state, &format!("/aura/runs/{run}/events")).await);
        let messages = reader.rest().await;

        let closing = messages.last().expect("the body sends a message");
        assert_eq!(closing.event.as_deref(), Some("stream_closing"));
        assert_eq!(closing.data["reason"], "store_unavailable");
    }

    /// A run read from the run store whose ending a journal fenced (two
    /// writers detected) gave up ends its replay at the run's last event,
    /// then says the store is unavailable.
    #[tokio::test]
    async fn a_replay_of_a_run_whose_ending_was_given_up_closes_as_unavailable() {
        let gate = Arc::new(Semaphore::new(0));
        let (state, _store) = refusing_state(run_ending, store_conflict(), &gate);
        let run = start(&state, on_session("s1")).await;
        running(&state, run).await;
        gate.add_permits(1);
        tokio::time::timeout(PATIENCE, state.runtime.idle())
            .await
            .expect("the run settles with no ending");
        state.runtime.drain(Duration::ZERO).await;

        let mut reader = SseReader::new(get(&state, &format!("/aura/runs/{run}/events")).await);
        let messages = reader.rest().await;

        let closing = messages.last().expect("the body sends a message");
        assert_eq!(
            closing.event.as_deref(),
            Some("stream_closing"),
            "{messages:?}"
        );
        assert_eq!(closing.data["reason"], "store_unavailable");
        assert!(
            messages[..messages.len() - 1]
                .iter()
                .all(|message| message.event.is_none()),
            "{messages:?}"
        );
    }

    /// A reader that has read every recorded event of a run whose ending a
    /// journal fenced (two writers detected) gave up, and that the runtime
    /// no longer follows live, comes back
    /// naming the run's last recorded event. The stream is one
    /// `stream_closing` with `store_unavailable` that names that event to
    /// resume after.
    #[tokio::test]
    async fn a_read_past_the_last_event_of_a_run_whose_ending_was_given_up_closes_as_unavailable() {
        let gate = Arc::new(Semaphore::new(0));
        let (state, _store) = refusing_state(run_ending, store_conflict(), &gate);
        let run = start(&state, on_session("s1")).await;
        running(&state, run).await;
        gate.add_permits(1);
        tokio::time::timeout(PATIENCE, state.runtime.idle())
            .await
            .expect("the run settles with no ending");
        state.runtime.drain(Duration::ZERO).await;
        let last_event = stored_facts(&state, run)
            .await
            .expect("the run store holds the run")
            .run()
            .latest_event;

        let mut reader = SseReader::new(
            get(
                &state,
                &format!("/aura/runs/{run}/events?{}", after_query(last_event)),
            )
            .await,
        );
        let messages = reader.rest().await;

        assert_eq!(
            messages,
            [stream_closing(
                "store_unavailable",
                Some(written_event(last_event))
            )]
        );
    }

    /// A reader whose last event comes after the ending of a run whose facts
    /// hold its ending has nothing left to read, and its stream is empty.
    #[tokio::test]
    async fn a_read_past_the_ending_of_a_run_with_its_ending_recorded_is_empty() {
        let gate = Arc::new(Semaphore::new(1));
        let (state, _store) = refusing_state(nothing, store_request_failed(), &gate);
        let run = start(&state, on_session("s1")).await;
        ended(&state, run).await;
        let s1 = session_id("s1");
        let _attached_after_the_ending = state
            .runtime
            .attach(&s1, Attach::collecting())
            .await
            .expect("the observer attaches");
        let last_seen = state
            .runtime
            .session(&s1)
            .await
            .expect("the session reads")
            .expect("the runtime holds the session")
            .latest_event()
            .expect("the session has events");

        let response = get(
            &state,
            &format!("/aura/runs/{run}/events?{}", after_query(last_seen)),
        )
        .await;

        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(body_text(response).await, "");
    }

    /// A run that ends normally on the run route sends no `stream_closing`.
    #[tokio::test]
    async fn a_run_read_that_reaches_the_ending_sends_no_stream_closing() {
        let gate = Arc::new(Semaphore::new(0));
        let (state, _store) = refusing_state(nothing, store_request_failed(), &gate);
        let run = start(&state, on_session("s1")).await;
        running(&state, run).await;
        let mut reader = SseReader::new(get(&state, &format!("/aura/runs/{run}/events")).await);

        gate.add_permits(1);
        let messages = reader.rest().await;

        assert!(
            messages.iter().all(|message| message.event.is_none()),
            "{messages:?}"
        );
        assert_eq!(
            messages
                .last()
                .map(|ending| ending.data["payload"]["event"]["type"].clone()),
            Some(json!("finished"))
        );
    }

    fn run_ending(payload: &SessionEventPayload) -> bool {
        matches!(payload, SessionEventPayload::Lifecycle(lifecycle) if lifecycle.ends_run())
    }

    fn usage_reading(payload: &SessionEventPayload) -> bool {
        matches!(
            payload,
            SessionEventPayload::Agent(aura_events::agent::AgentEvent {
                payload: aura_events::agent::AgentEventPayload::Usage { .. },
                ..
            })
        )
    }

    /// A reader following a live run on the run route, whose closing
    /// reading the store refuses with a refusal no later try can get
    /// through, is not closed by that refusal: once the store takes the
    /// reading, the run's terminal event lands after it and ends the read,
    /// with no `stream_closing`.
    #[tokio::test]
    async fn a_run_read_whose_closing_reading_is_refused_ends_at_the_runs_ending() {
        let gate = Arc::new(Semaphore::new(0));
        let (state, store) = refusing_state(usage_reading, store_request_failed(), &gate);
        let run = start(&state, on_session("s1")).await;
        running(&state, run).await;
        let mut reader = SseReader::new(get(&state, &format!("/aura/runs/{run}/events")).await);

        gate.add_permits(1);
        eventually("the store has refused the closing reading", || {
            store.refusals_made() >= 1
        })
        .await;
        store.recover();
        let messages = reader.rest().await;
        let types: Vec<Value> = messages
            .iter()
            .map(|message| {
                let payload = &message.data["payload"];
                match payload["kind"].as_str() {
                    Some("agent") => payload["event"]["payload"]["type"].clone(),
                    _ => payload["event"]["type"].clone(),
                }
            })
            .collect();
        assert_eq!(
            types[types.len() - 2..],
            [json!("usage"), json!("finished")],
            "{types:?}"
        );

        assert!(
            messages.iter().all(|message| message.event.is_none()),
            "{messages:?}"
        );
        assert_eq!(
            messages
                .last()
                .map(|ending| ending.data["payload"]["event"]["type"].clone()),
            Some(json!("finished"))
        );
    }

    fn accepted(payload: &SessionEventPayload) -> bool {
        matches!(
            payload,
            SessionEventPayload::Lifecycle(LifecycleEvent::Accepted { .. })
        )
    }

    /// If the store refuses the `Accepted`, the start never gets a 202. It
    /// gets a 503 if a retry could work and a 500 if not, and neither shows
    /// the store's error.
    #[tokio::test]
    async fn a_start_whose_accepted_the_store_refuses_is_503_or_500_without_the_store_text() {
        for (refusal_by_store, wanted_status, wanted_kind, wanted_message) in [
            (
                store_recoverable(),
                StatusCode::SERVICE_UNAVAILABLE,
                "service_unavailable",
                "The session store is not taking writes right now; try again later",
            ),
            (
                store_request_failed(),
                StatusCode::INTERNAL_SERVER_ERROR,
                "internal_error",
                "The session store failed",
            ),
        ] {
            let (state, _store) =
                refusing_state(accepted, refusal_by_store, &Arc::new(Semaphore::new(1)));

            let (status, message, kind) = refusal(
                post_start(&state, &json!({ "messages": prompt(), "session_id": "s1" })).await,
            )
            .await;

            assert_eq!(status, wanted_status);
            assert_eq!(kind, wanted_kind);
            assert_eq!(message, wanted_message);
            assert!(!message.contains(STORE_TEXT), "{message}");
        }
    }

    /// A journal store that panics on a run's `Accepted`.
    struct PanickingOnAccepted {
        inner: InMemoryJournalStore,
    }

    #[async_trait::async_trait]
    impl JournalStore for PanickingOnAccepted {
        async fn append(
            &self,
            session: &SessionId,
            expected: Option<SequenceNumber>,
            id: SessionEventId,
            run_id: Option<RunId>,
            at: Timestamp,
            payload: SessionEventPayload,
        ) -> Result<Arc<SessionEvent>, SessionStoreError> {
            assert!(!accepted(&payload), "the store panics on an `Accepted`");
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

    /// The journal store panics on `Accepted`. The session's writer takes
    /// the panic as a refusal no later try can get through, so the start is
    /// the 500 of a store that failed, with a fixed message.
    #[tokio::test]
    async fn a_store_that_panics_on_the_accepted_is_500_with_a_fixed_message() {
        let state = state_over_runtime_stores(
            vec![config(AGENT)],
            RuntimeStores {
                runs: Arc::new(InMemoryRunStore::new()),
                journals: Arc::new(PanickingOnAccepted {
                    inner: InMemoryJournalStore::new(),
                }),
                skills: Arc::new(InMemorySkillInvocationStore::new()),
            },
            |_, run| answering(run, "an answer"),
        );

        let (status, message, kind) =
            refusal(post_start(&state, &json!({ "messages": prompt(), "session_id": "s1" })).await)
                .await;

        assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR);
        assert_eq!(kind, "internal_error");
        assert_eq!(message, "The session store failed");
    }

    /// An attach whose event the store refuses is a 503 without the store's
    /// words.
    #[tokio::test]
    async fn an_attach_the_store_refuses_is_503_without_the_store_text() {
        let (state, _store) = refusing_state(
            observer_attached,
            store_recoverable(),
            &Arc::new(Semaphore::new(1)),
        );
        let run = start(&state, on_session("s1")).await;
        ended(&state, run).await;

        let (status, message, kind) = refusal(get(&state, "/aura/sessions/s1/events").await).await;

        assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(kind, "service_unavailable");
        assert!(!message.contains(STORE_TEXT), "{message}");
    }

    /// A store read that fails is a 503 when a later try can get through
    /// and a 500 otherwise, neither with the store's words.
    #[tokio::test]
    async fn a_store_read_that_fails_is_503_or_500_without_the_store_text() {
        let (state, store) = refusing_state(
            nothing,
            store_request_failed(),
            &Arc::new(Semaphore::new(1)),
        );
        let run = start(&state, on_session("s1")).await;
        ended(&state, run).await;

        *store.read_refusal.lock().unwrap() = Some(store_recoverable());
        let (status, message, kind) = refusal(get(&state, "/aura/sessions/s1").await).await;
        assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(kind, "service_unavailable");
        assert_eq!(message, "The session store is not available right now");

        *store.read_refusal.lock().unwrap() = Some(store_request_failed());
        let (status, message, kind) = refusal(get(&state, "/aura/sessions/s1").await).await;
        assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR);
        assert_eq!(kind, "internal_error");
        assert_eq!(message, "The session store failed");
    }
}

mod lifecycle_stream {
    use aura::runtime::{LIFECYCLE_CAPACITY, PageLimit};

    use super::*;

    /// `GET` the given URI asking for an SSE stream.
    pub(super) async fn get_stream(state: &Arc<AppState>, uri: &str) -> Response {
        send(
            state,
            Request::get(uri)
                .header("accept", "text/event-stream")
                .body(Body::empty())
                .expect("a request"),
        )
        .await
    }

    /// The data of a `sessions` message. Panics on any other kind of
    /// message.
    fn sessions_data(message: SseMessage) -> Value {
        assert_eq!(message.event.as_deref(), Some("sessions"), "{message:?}");
        message.data
    }

    /// Opens the stream and reads its first message, which is the
    /// `sessions` message. Returns the reader and that message's data.
    pub(super) async fn opened_stream(state: &Arc<AppState>) -> (SseReader, Value) {
        let response = get_stream(state, "/aura/sessions").await;
        assert_event_stream(&response);
        let mut reader = SseReader::new(response);
        let first = reader.next().await.expect("the stream is still open");
        (reader, sessions_data(first))
    }

    /// Every session `GET /aura/sessions` lists, read page by page.
    async fn listed_sessions(state: &Arc<AppState>) -> Vec<Value> {
        let mut sessions = Vec::new();
        let mut uri = "/aura/sessions?limit=1000".to_owned();
        loop {
            let page = json_body(get(state, &uri).await).await;
            sessions.extend(
                page["sessions"]
                    .as_array()
                    .unwrap_or_else(|| panic!("a session listing has sessions: {page}"))
                    .iter()
                    .cloned(),
            );
            match page["next_cursor"].as_str() {
                Some(cursor) => uri = format!("/aura/sessions?limit=1000&cursor={cursor}"),
                None => return sessions,
            }
        }
    }

    /// The type of the lifecycle event a `lifecycle` message carries.
    fn event_type(message: &SseMessage) -> &str {
        message
            .data
            .pointer("/event/payload/event/type")
            .and_then(Value::as_str)
            .unwrap_or_else(|| panic!("a lifecycle message carries an event: {message:?}"))
    }

    /// `lifecycle` messages read until the given run's ending, which is the
    /// last one returned. Panics on any other kind of message.
    pub(super) async fn messages_until_ending(
        reader: &mut SseReader,
        run: RunId,
    ) -> Vec<SseMessage> {
        let mut messages = Vec::new();
        loop {
            let message = reader.next().await.expect("the stream is still open");
            assert_eq!(message.event.as_deref(), Some("lifecycle"), "{message:?}");
            let ends_run = message.data["event"]["run_id"] == json!(run.to_string())
                && matches!(event_type(&message), "finished" | "failed" | "cancelled");
            messages.push(message);
            if ends_run {
                return messages;
            }
        }
    }

    /// A run store that holds each read of every session's newest run, the
    /// read a listing makes, until its gate gives a permit.
    struct RunStoreHoldingListings {
        inner: Arc<InMemoryRunStore>,
        gate: Semaphore,
        /// A permit for each listing that has begun.
        listings_begun: Semaphore,
    }

    #[async_trait::async_trait]
    impl RunStore for RunStoreHoldingListings {
        async fn put(&self, facts: &RunFacts) -> Result<(), SessionStoreError> {
            self.inner.put(facts).await
        }

        async fn get(&self, run: &RunId) -> Result<Option<RunFacts>, SessionStoreError> {
            self.inner.get(run).await
        }

        async fn list(&self, filter: &RunFilter) -> Result<Vec<RunFacts>, SessionStoreError> {
            self.inner.list(filter).await
        }

        async fn run_with_idempotency_key(
            &self,
            key: &aura_events::idempotency::IdempotencyKey,
        ) -> Result<Option<RunFacts>, SessionStoreError> {
            self.inner.run_with_idempotency_key(key).await
        }

        async fn newest_per_session(
            &self,
            filter: &SessionFilter,
        ) -> Result<Vec<SessionRuns>, SessionStoreError> {
            if filter.session.is_none() {
                self.listings_begun.add_permits(1);
                self.gate
                    .acquire()
                    .await
                    .expect("the gate stays open")
                    .forget();
            }
            self.inner.newest_per_session(filter).await
        }
    }

    /// A run store that refuses each read of every session's newest run,
    /// the read a listing makes, once it has answered as many as it lets
    /// through.
    struct RunStoreRefusingListings {
        inner: Arc<InMemoryRunStore>,
        listings_let_through: AtomicUsize,
    }

    impl RunStoreRefusingListings {
        fn new(inner: &Arc<InMemoryRunStore>, listings_let_through: usize) -> Self {
            Self {
                inner: Arc::clone(inner),
                listings_let_through: AtomicUsize::new(listings_let_through),
            }
        }
    }

    #[async_trait::async_trait]
    impl RunStore for RunStoreRefusingListings {
        async fn put(&self, facts: &RunFacts) -> Result<(), SessionStoreError> {
            self.inner.put(facts).await
        }

        async fn get(&self, run: &RunId) -> Result<Option<RunFacts>, SessionStoreError> {
            self.inner.get(run).await
        }

        async fn list(&self, filter: &RunFilter) -> Result<Vec<RunFacts>, SessionStoreError> {
            self.inner.list(filter).await
        }

        async fn run_with_idempotency_key(
            &self,
            key: &aura_events::idempotency::IdempotencyKey,
        ) -> Result<Option<RunFacts>, SessionStoreError> {
            self.inner.run_with_idempotency_key(key).await
        }

        async fn newest_per_session(
            &self,
            filter: &SessionFilter,
        ) -> Result<Vec<SessionRuns>, SessionStoreError> {
            let refused = filter.session.is_none()
                && self
                    .listings_let_through
                    .fetch_update(Ordering::SeqCst, Ordering::SeqCst, |left| {
                        left.checked_sub(1)
                    })
                    .is_err();
            if refused {
                return Err(SessionStoreError::Request {
                    reason: "the listing is refused".to_owned(),
                });
            }
            self.inner.newest_per_session(filter).await
        }
    }

    /// A state over the one agent `AGENT`, answering every run, whose
    /// runtime keeps its runs in the given run store.
    fn answering_state_over_run_store(stores: &Stores, runs: Arc<dyn RunStore>) -> Arc<AppState> {
        state_over_runtime_stores(
            vec![config(AGENT)],
            RuntimeStores {
                runs,
                ..stores.for_runtime()
            },
            |_, run| answering(run, "answer"),
        )
    }

    /// The sessions held before the stream opens all come in its first
    /// message, a `sessions` message holding each session as the listing
    /// shows it. The `lifecycle` messages come after it.
    #[tokio::test]
    async fn the_first_message_holds_every_session_held_before_the_stream_opens() {
        let stores = Stores::new();
        let state = answering_state(&stores);
        let first = start(&state, on_session("s1")).await;
        ended(&state, first).await;
        let second = start(&state, on_chat(CHAT)).await;
        ended(&state, second).await;

        let (mut reader, sessions) = opened_stream(&state).await;

        assert_eq!(session_ids_of(&sessions), [LANE, "s1"]);
        assert_eq!(
            sessions,
            json!({ "sessions": listed_sessions(&state).await })
        );
        let third = start(&state, on_session("s2")).await;
        let messages = messages_until_ending(&mut reader, third).await;
        let types: Vec<_> = messages.iter().map(event_type).collect();
        assert_eq!(types, ["accepted", "started", "finished"]);
    }

    /// The stream joins the lifecycle events before it reads the sessions,
    /// so a run that goes while the read is held still comes as `lifecycle`
    /// messages after the `sessions` message.
    #[tokio::test]
    async fn an_event_during_the_sessions_read_is_not_lost() {
        let stores = Stores::new();
        let runs = Arc::new(RunStoreHoldingListings {
            inner: Arc::clone(&stores.runs),
            gate: Semaphore::new(0),
            listings_begun: Semaphore::new(0),
        });
        let state = answering_state_over_run_store(&stores, Arc::clone(&runs) as Arc<dyn RunStore>);
        let mut reader = SseReader::new(get_stream(&state, "/aura/sessions").await);
        let first_message = tokio::spawn(async move {
            let message = reader.next().await.expect("the stream is still open");
            (reader, message)
        });
        tokio::time::timeout(PATIENCE, runs.listings_begun.acquire())
            .await
            .expect("the stream begins reading the sessions in time")
            .expect("the semaphore stays open")
            .forget();

        let run = start(&state, on_session("s1")).await;
        ended(&state, run).await;
        runs.gate.add_permits(1);

        let (mut reader, first) = first_message.await.expect("the reader does not panic");
        let sessions = sessions_data(first);
        assert_eq!(session_ids_of(&sessions), ["s1"]);
        let messages = messages_until_ending(&mut reader, run).await;
        let types: Vec<_> = messages.iter().map(event_type).collect();
        assert_eq!(types, ["accepted", "started", "finished"]);
    }

    /// A reader that falls behind gets a `resync` message, then a new
    /// `sessions` message read after it, so it never lists the sessions
    /// itself.
    #[tokio::test]
    async fn a_reader_that_falls_behind_gets_resync_then_every_session_again() {
        let stores = Stores::new();
        let state = answering_state(&stores);
        let run = start(&state, on_session("s1")).await;
        ended(&state, run).await;
        let (mut reader, sessions) = opened_stream(&state).await;
        assert_eq!(session_ids_of(&sessions), ["s1"]);

        make_reader_fall_behind(&state, "s1").await;
        let second = start(&state, on_session("s2")).await;
        ended(&state, second).await;

        let resync = reader.next().await.expect("the stream is still open");
        assert_eq!(resync.event.as_deref(), Some("resync"), "{resync:?}");
        assert!(
            resync.data["missed_events"].as_u64() > Some(0),
            "{resync:?}"
        );
        let sessions = sessions_data(reader.next().await.expect("the stream is still open"));
        assert_eq!(session_ids_of(&sessions), ["s1", "s2"]);
        let next = reader.next().await.expect("the stream is still open");
        assert_eq!(next.event.as_deref(), Some("lifecycle"), "{next:?}");
    }

    /// The `sessions` message holds every session, past the most one page
    /// of the listing holds.
    #[tokio::test]
    async fn the_sessions_message_holds_more_sessions_than_one_page() {
        let stores = Stores::new();
        let state = answering_state(&stores);
        let count = PageLimit::MAX.get() + 1;
        for n in 0..count {
            start(&state, on_session(&format!("s{n:04}"))).await;
        }
        tokio::time::timeout(PATIENCE, async {
            loop {
                let stored = state
                    .runtime
                    .list(&RunFilter {
                        limit: count + 1,
                        ..RunFilter::default()
                    })
                    .await
                    .expect("the run store lists runs");
                if stored.len() == count
                    && stored.iter().all(|facts| facts.run().status.is_terminal())
                {
                    return;
                }
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .expect("every run ends in time");

        let (_reader, sessions) = opened_stream(&state).await;

        assert_eq!(session_ids_of(&sessions).len(), count);
        assert_eq!(
            sessions,
            json!({ "sessions": listed_sessions(&state).await })
        );
    }

    /// A read of the sessions that fails ends the stream with
    /// `stream_closing` naming `store_unavailable`.
    #[tokio::test]
    async fn a_sessions_read_that_fails_ends_the_stream() {
        let stores = Stores::new();
        let runs = Arc::new(RunStoreRefusingListings::new(&stores.runs, 0));
        let state = answering_state_over_run_store(&stores, runs);
        let mut reader = SseReader::new(get_stream(&state, "/aura/sessions").await);

        assert_eq!(
            reader.rest().await,
            [stream_closing("store_unavailable", None)]
        );
    }

    /// Writes twice as many lifecycle events on the given session as the
    /// stream holds for a reader that reads nothing, so an open reader falls
    /// behind. Each attach and detach is one.
    async fn make_reader_fall_behind(state: &Arc<AppState>, session: &str) {
        for _ in 0..LIFECYCLE_CAPACITY {
            let subscription = state
                .runtime
                .attach(&session_id(session), Attach::collecting())
                .await
                .expect("the attach is written");
            drop(subscription);
        }
    }

    /// A read of the sessions after a `resync` that fails ends the stream
    /// with `stream_closing` naming `store_unavailable`.
    #[tokio::test]
    async fn a_sessions_read_after_resync_that_fails_ends_the_stream() {
        let stores = Stores::new();
        let runs = Arc::new(RunStoreRefusingListings::new(&stores.runs, 1));
        let state = answering_state_over_run_store(&stores, runs);
        let run = start(&state, on_session("s1")).await;
        ended(&state, run).await;
        let (mut reader, sessions) = opened_stream(&state).await;
        assert_eq!(session_ids_of(&sessions), ["s1"]);

        make_reader_fall_behind(&state, "s1").await;

        let resync = reader.next().await.expect("the stream is still open");
        assert_eq!(resync.event.as_deref(), Some("resync"), "{resync:?}");
        assert_eq!(
            reader.rest().await,
            [stream_closing("store_unavailable", None)]
        );
    }

    /// A shutdown while the first read of the sessions is held ends the
    /// stream, with no `sessions` message.
    #[tokio::test]
    async fn shutdown_during_the_first_sessions_read_ends_the_stream() {
        let stores = Stores::new();
        let runs = Arc::new(RunStoreHoldingListings {
            inner: Arc::clone(&stores.runs),
            gate: Semaphore::new(0),
            listings_begun: Semaphore::new(0),
        });
        let state = answering_state_over_run_store(&stores, Arc::clone(&runs) as Arc<dyn RunStore>);
        let mut reader = SseReader::new(get_stream(&state, "/aura/sessions").await);
        let rest = tokio::spawn(async move { reader.rest().await });
        tokio::time::timeout(PATIENCE, runs.listings_begun.acquire())
            .await
            .expect("the stream begins reading the sessions in time")
            .expect("the semaphore stays open")
            .forget();

        state.shutdown_token.cancel();

        let rest = tokio::time::timeout(PATIENCE, rest)
            .await
            .expect("the stream ends in time")
            .expect("the reader does not panic");
        assert_eq!(rest, [stream_closing("server_shutting_down", None)]);
    }

    /// A shutdown while the read of the sessions after a `resync` is held
    /// ends the stream after the `resync`.
    #[tokio::test]
    async fn shutdown_during_the_sessions_read_after_resync_ends_the_stream() {
        let stores = Stores::new();
        let runs = Arc::new(RunStoreHoldingListings {
            inner: Arc::clone(&stores.runs),
            gate: Semaphore::new(1),
            listings_begun: Semaphore::new(0),
        });
        let state = answering_state_over_run_store(&stores, Arc::clone(&runs) as Arc<dyn RunStore>);
        let run = start(&state, on_session("s1")).await;
        ended(&state, run).await;
        let (mut reader, _) = opened_stream(&state).await;

        make_reader_fall_behind(&state, "s1").await;

        let resync = reader.next().await.expect("the stream is still open");
        assert_eq!(resync.event.as_deref(), Some("resync"), "{resync:?}");
        let rest = tokio::spawn(async move { reader.rest().await });
        tokio::time::timeout(PATIENCE, runs.listings_begun.acquire_many(2))
            .await
            .expect("the stream begins reading the sessions again in time")
            .expect("the semaphore stays open")
            .forget();

        state.shutdown_token.cancel();

        let rest = tokio::time::timeout(PATIENCE, rest)
            .await
            .expect("the stream ends in time")
            .expect("the reader does not panic");
        assert_eq!(rest, [stream_closing("server_shutting_down", None)]);
    }

    /// Each lifecycle event of a run comes as a `lifecycle` message with
    /// the run and its session as they read after the event. The rows of
    /// the last one are what the two `GET` routes answer once the run has
    /// ended.
    #[tokio::test]
    async fn each_lifecycle_event_comes_with_its_session_and_run() {
        let stores = Stores::new();
        let state = answering_state(&stores);
        let (mut reader, sessions) = opened_stream(&state).await;
        assert_eq!(sessions, json!({ "sessions": [] }));

        let run = start(&state, on_session("s1")).await;
        let messages = messages_until_ending(&mut reader, run).await;
        ended(&state, run).await;

        let types: Vec<_> = messages.iter().map(event_type).collect();
        assert_eq!(types, ["accepted", "started", "finished"]);
        for message in &messages {
            let seq = &message.data["event"]["seq"];
            assert_eq!(message.data["event"]["session_id"], "s1", "{message:?}");
            assert_eq!(message.data["session"]["session_id"], "s1", "{message:?}");
            assert_eq!(
                message.data["run"]["run_id"],
                json!(run.to_string()),
                "{message:?}"
            );
            assert!(
                message.data["session"]["latest_event"]["seq"].as_u64() >= seq.as_u64(),
                "the session row already holds the event: {message:?}"
            );
            assert!(
                message.data["run"]["latest_event"]["seq"].as_u64() >= seq.as_u64(),
                "the run row already holds the event: {message:?}"
            );
        }
        let last = messages.last().expect("the run's ending");
        assert_eq!(
            last.data["session"],
            json_body(get(&state, "/aura/sessions/s1").await).await
        );
        assert_eq!(
            last.data["run"],
            json_body(get(&state, &format!("/aura/runs/{run}")).await).await
        );
    }

    /// Runs on two sessions come through one stream, and nothing but
    /// lifecycle events does.
    #[tokio::test]
    async fn every_sessions_runs_come_through_one_stream() {
        let stores = Stores::new();
        let state = answering_state(&stores);
        let (mut reader, _) = opened_stream(&state).await;

        let first = start(&state, on_session("s1")).await;
        ended(&state, first).await;
        let second = start(&state, on_chat(CHAT)).await;
        ended(&state, second).await;

        let first_messages = messages_until_ending(&mut reader, first).await;
        let second_messages = messages_until_ending(&mut reader, second).await;
        assert!(
            first_messages
                .iter()
                .all(|message| message.data["session"]["session_id"] == "s1")
        );
        assert!(
            second_messages
                .iter()
                .all(|message| message.data["session"]["session_id"] == LANE
                    && message.data["session"]["client_session_id"] == CHAT)
        );
    }

    /// An observer attaching to a session between runs writes an event with
    /// no run id. Its message has the session and no run.
    #[tokio::test]
    async fn an_attach_between_runs_comes_with_its_session_and_no_run() {
        let stores = Stores::new();
        let state = answering_state(&stores);
        let run = start(&state, on_session("s1")).await;
        ended(&state, run).await;
        let (mut reader, _) = opened_stream(&state).await;

        let subscription = state
            .runtime
            .attach(&session_id("s1"), Attach::collecting())
            .await
            .expect("the attach is written");

        let message = reader.next().await.expect("the stream is still open");
        assert_eq!(event_type(&message), "observer_attached");
        assert_eq!(message.data["session"]["observers"]["collecting"], 1);
        assert_eq!(message.data.get("run"), None, "{message:?}");
        drop(subscription);
    }

    /// The stream takes no query, so a filter is refused rather than
    /// ignored.
    #[tokio::test]
    async fn a_stream_request_with_a_query_is_refused() {
        let stores = Stores::new();
        let state = answering_state(&stores);
        for uri in ["/aura/sessions?agent=solo", "/aura/sessions?limit=2"] {
            let (status, message, kind) = refusal(get_stream(&state, uri).await).await;
            assert_eq!(status, StatusCode::BAD_REQUEST, "{uri}");
            assert_eq!(
                message, "the session lifecycle stream takes no query parameters",
                "{uri}"
            );
            assert_eq!(kind, "invalid_request_error", "{uri}");
        }
    }

    /// A request that does not ask for a stream gets the JSON listing,
    /// query and all.
    #[tokio::test]
    async fn without_the_accept_header_the_listing_is_json() {
        let stores = Stores::new();
        let state = answering_state(&stores);
        let run = start(&state, on_session("s1")).await;
        ended(&state, run).await;

        let response = send(
            &state,
            Request::get("/aura/sessions?limit=1")
                .header("accept", "application/json")
                .body(Body::empty())
                .expect("a request"),
        )
        .await;
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(session_ids_of(&json_body(response).await), ["s1"]);
    }

    /// With no run going, the stream ends once the server is shutting down,
    /// with one `stream_closing` message.
    #[tokio::test]
    async fn shutdown_ends_the_stream_once_the_runtime_is_idle() {
        let stores = Stores::new();
        let state = answering_state(&stores);
        let (mut reader, _) = opened_stream(&state).await;
        reader.is_quiet_for(Duration::from_millis(100)).await;

        state.shutdown_token.cancel();
        assert_eq!(
            reader.rest().await,
            [stream_closing("server_shutting_down", None)]
        );
    }
}

/// `GET /aura/runs` read as a stream of every run's events.
mod every_run_stream {
    use super::lifecycle_stream::get_stream;
    use super::*;

    /// The type of the event an `event` message carries.
    fn event_type(message: &SseMessage) -> &str {
        message
            .data
            .pointer("/payload/event/type")
            .or_else(|| message.data.pointer("/payload/event/payload/type"))
            .and_then(Value::as_str)
            .unwrap_or_else(|| panic!("an event message carries a typed event: {message:?}"))
    }

    /// The frames of `event` messages read until the given run's ending,
    /// which is the last one returned, heartbeats left out. Panics on any
    /// other kind of message.
    async fn frames_until_ending(reader: &mut SseReader, run: RunId) -> Vec<String> {
        let mut frames = Vec::new();
        loop {
            let frame = reader.next_frame().await.expect("the stream is still open");
            if frame == HEARTBEAT {
                continue;
            }
            let message = message_of(&frame);
            assert_eq!(message.event.as_deref(), Some("event"), "{message:?}");
            let ends_run = message.data["run_id"] == json!(run.to_string())
                && matches!(event_type(&message), "finished" | "failed" | "cancelled");
            frames.push(frame);
            if ends_run {
                return frames;
            }
        }
    }

    /// `event` messages read until the given run's ending, which is the
    /// last one returned. Panics on any other kind of message.
    async fn messages_until_ending(reader: &mut SseReader, run: RunId) -> Vec<SseMessage> {
        frames_until_ending(reader, run)
            .await
            .iter()
            .map(|frame| message_of(frame))
            .collect()
    }

    /// The text of the given frame's `data` line, as it was sent.
    fn data_text(frame: &str) -> &str {
        frame
            .lines()
            .find_map(|line| field_of(line, "data"))
            .unwrap_or_else(|| panic!("a frame has a data line: {frame:?}"))
    }

    /// The text of the `data` line of every message the run events route
    /// sends for the given ended run, as it was sent.
    async fn run_route_data_text(state: &Arc<AppState>, run: RunId) -> Vec<String> {
        let mut reader = SseReader::new(get(state, &format!("/aura/runs/{run}/events")).await);
        let mut texts = Vec::new();
        while let Some(frame) = reader.next_frame().await {
            if frame != HEARTBEAT {
                texts.push(data_text(&frame).to_owned());
            }
        }
        texts
    }

    /// The data of every message the run events route sends for the given
    /// ended run.
    async fn run_route_data(state: &Arc<AppState>, run: RunId) -> Vec<Value> {
        SseReader::new(get(state, &format!("/aura/runs/{run}/events")).await)
            .rest()
            .await
            .into_iter()
            .map(|message| message.data)
            .collect()
    }

    fn data_of(messages: &[SseMessage]) -> Vec<Value> {
        messages
            .iter()
            .map(|message| message.data.clone())
            .collect()
    }

    fn types_of(messages: &[SseMessage]) -> Vec<&str> {
        messages.iter().map(event_type).collect()
    }

    /// A state over the agents `AGENT` and `other`, each of whose runs
    /// answers `answer`.
    fn two_agents(stores: &Stores) -> Arc<AppState> {
        state_over(vec![config(AGENT), config("other")], stores, |_, run| {
            answering(run, "answer")
        })
    }

    /// Runs on two sessions come through one stream in the order they were
    /// recorded, each event as the run events route sends it.
    #[tokio::test]
    async fn two_sessions_runs_come_as_the_run_events_route_sends_them() {
        let stores = Stores::new();
        let state = answering_state(&stores);
        let response = get_stream(&state, "/aura/runs").await;
        assert_event_stream(&response);
        let mut reader = SseReader::new(response);

        let first = start(&state, on_session("s1")).await;
        ended(&state, first).await;
        let second = start(&state, on_chat(CHAT)).await;
        ended(&state, second).await;

        let first_frames = frames_until_ending(&mut reader, first).await;
        let second_frames = frames_until_ending(&mut reader, second).await;
        let texts = |frames: &[String]| -> Vec<String> {
            frames
                .iter()
                .map(|frame| data_text(frame).to_owned())
                .collect()
        };
        assert_eq!(
            texts(&first_frames),
            run_route_data_text(&state, first).await
        );
        assert_eq!(
            texts(&second_frames),
            run_route_data_text(&state, second).await
        );
        let first_messages: Vec<SseMessage> =
            first_frames.iter().map(|frame| message_of(frame)).collect();
        assert_eq!(
            types_of(&first_messages),
            [
                "accepted",
                "started",
                "session_info",
                "text_delta",
                "usage",
                "finished"
            ]
        );
    }

    /// `types` sends only its types and the run's ending; `skip_types`
    /// sends every type but its own.
    #[tokio::test]
    async fn a_type_filter_keeps_its_types_and_the_runs_ending() {
        let stores = Stores::new();
        let state = answering_state(&stores);
        let mut only = SseReader::new(get_stream(&state, "/aura/runs?types=text_delta").await);
        let mut all_but = SseReader::new(
            get_stream(&state, "/aura/runs?skip_types=text_delta,session_info").await,
        );

        let run = start(&state, on_session("s1")).await;
        ended(&state, run).await;

        assert_eq!(
            types_of(&messages_until_ending(&mut only, run).await),
            ["text_delta", "finished"]
        );
        assert_eq!(
            types_of(&messages_until_ending(&mut all_but, run).await),
            ["accepted", "started", "usage", "finished"]
        );
    }

    /// `agent` sends only the runs of that agent. The other agent's run goes
    /// first, so the first message read shows it was held back.
    #[tokio::test]
    async fn an_agent_filter_keeps_only_that_agents_runs() {
        let stores = Stores::new();
        let state = two_agents(&stores);
        let mut reader = SseReader::new(get_stream(&state, "/aura/runs?agent=solo").await);

        let held_back = start(&state, by_agent_on_session("other", "s1")).await;
        ended(&state, held_back).await;
        let sent = start(&state, by_agent_on_session(AGENT, "s2")).await;
        ended(&state, sent).await;

        let messages = messages_until_ending(&mut reader, sent).await;
        assert!(
            messages
                .iter()
                .all(|message| message.data["run_id"] == json!(sent.to_string())),
            "{messages:?}"
        );
        assert_eq!(data_of(&messages), run_route_data(&state, sent).await);
    }

    /// `session_id` sends only the runs on that session.
    #[tokio::test]
    async fn a_session_filter_keeps_only_that_sessions_runs() {
        let stores = Stores::new();
        let state = answering_state(&stores);
        let mut reader = SseReader::new(get_stream(&state, "/aura/runs?session_id=s2").await);

        let held_back = start(&state, on_session("s1")).await;
        ended(&state, held_back).await;
        let sent = start(&state, on_session("s2")).await;
        ended(&state, sent).await;

        let messages = messages_until_ending(&mut reader, sent).await;
        assert!(
            messages
                .iter()
                .all(|message| message.data["session_id"] == "s2"),
            "{messages:?}"
        );
        assert_eq!(data_of(&messages), run_route_data(&state, sent).await);
    }

    /// A reader that falls more than the broadcast's buffer behind gets one
    /// `resync` with how many events it missed, then the events the buffer
    /// still has, then goes on live. Time is paused, so the mock agent's
    /// pause between items costs no wall-clock time.
    #[tokio::test(start_paused = true)]
    async fn a_slow_reader_gets_one_resync_then_goes_on_live() {
        let stores = Stores::new();
        let count_of_runs = AtomicUsize::new(0);
        let state = state_over(vec![config(AGENT)], &stores, move |_, run| {
            if count_of_runs.fetch_add(1, Ordering::SeqCst) == 0 {
                let deltas =
                    (0..aura::runtime::RUN_EVENTS_CAPACITY + 100).map(|_| items::text("x"));
                agent_for(run, MockAgent::yielding(deltas))
            } else {
                answering(run, "live")
            }
        });
        let mut reader = SseReader::new(get_stream(&state, "/aura/runs").await);

        let long = start(&state, on_session("s1")).await;
        // The run's items take longer than `PATIENCE` in paused time.
        let long_facts = tokio::time::timeout(Duration::from_secs(600), async {
            loop {
                if let Some(facts) = stored_facts(&state, long).await
                    && facts.run().status.is_terminal()
                {
                    return facts;
                }
                tokio::time::sleep(Duration::from_secs(1)).await;
            }
        })
        .await
        .expect("the long run ends in time");
        let events_of_long_run = latest_event_of(&long_facts);

        let resync = reader.next().await.expect("the stream is still open");
        assert_eq!(resync.event.as_deref(), Some("resync"), "{resync:?}");
        let missed = resync.data["missed_events"]
            .as_u64()
            .expect("a count of missed events");
        assert_eq!(
            missed,
            events_of_long_run - aura::runtime::RUN_EVENTS_CAPACITY as u64
        );
        let rest_of_long_run = messages_until_ending(&mut reader, long).await;
        let numbers: Vec<u64> = rest_of_long_run
            .iter()
            .map(|message| message.data["seq"].as_u64().expect("a number"))
            .collect();
        assert_eq!(
            numbers,
            (missed + 1..=events_of_long_run).collect::<Vec<_>>()
        );

        let live = start(&state, on_session("s2")).await;
        ended(&state, live).await;
        let live_messages = messages_until_ending(&mut reader, live).await;
        assert_eq!(data_of(&live_messages), run_route_data(&state, live).await);
    }

    /// A query the stream does not take is a 400 that opens no stream and
    /// writes nothing.
    #[tokio::test]
    async fn a_refused_query_opens_nothing() {
        let stores = Stores::new();
        let state = answering_state(&stores);
        let too_long = "s".repeat(SessionId::MAX_CHARS + 1);
        for uri in [
            "/aura/runs?types=text_delta&skip_types=reasoning".to_owned(),
            "/aura/runs?types=no_such_type".to_owned(),
            "/aura/runs?types=".to_owned(),
            "/aura/runs?limit=2".to_owned(),
            "/aura/runs?status=running".to_owned(),
            "/aura/runs?agent=".to_owned(),
            "/aura/runs?session_id=".to_owned(),
            format!("/aura/runs?session_id={too_long}"),
            "/aura/runs?session_id=s1&session_id=s2".to_owned(),
        ] {
            let (status, _, kind) = refusal(get_stream(&state, &uri).await).await;
            assert_eq!(status, StatusCode::BAD_REQUEST, "{uri}");
            assert_eq!(kind, "invalid_request_error", "{uri}");
        }
        assert!(
            session_ids_of(&json_body(get(&state, "/aura/sessions").await).await).is_empty(),
            "no session was written"
        );
    }

    /// A request that does not ask for a stream gets the JSON listing,
    /// query and all.
    #[tokio::test]
    async fn without_the_accept_header_the_listing_is_json() {
        let stores = Stores::new();
        let state = answering_state(&stores);
        let run = start(&state, on_session("s1")).await;
        ended(&state, run).await;

        let response = send(
            &state,
            Request::get("/aura/runs?session_id=s1&limit=1")
                .header("accept", "application/json")
                .body(Body::empty())
                .expect("a request"),
        )
        .await;
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(run_ids_of(&json_body(response).await), [run.to_string()]);
    }

    /// With no run going, the stream ends once the server is shutting down,
    /// with one `stream_closing` message.
    #[tokio::test]
    async fn shutdown_ends_the_stream_once_the_runtime_is_idle() {
        let stores = Stores::new();
        let state = answering_state(&stores);
        let mut reader = SseReader::new(get_stream(&state, "/aura/runs").await);
        reader.is_quiet_for(Duration::from_millis(100)).await;

        state.shutdown_token.cancel();
        assert_eq!(
            reader.rest().await,
            [stream_closing("server_shutting_down", None)]
        );
    }
}

/// A run's metadata: kept from its start, shown on its summaries, and
/// selected on by the run listing.
mod run_metadata {
    use super::lifecycle_stream::{messages_until_ending, opened_stream};
    use super::*;

    /// Starts a run with the given `x-aura-metadata` header values and
    /// returns its summary from the 202.
    async fn start_with_metadata(state: &Arc<AppState>, values: &[&str]) -> Value {
        accepted_summary(
            post_start_with_headers(
                state,
                &json!({ "messages": prompt() }),
                metadata_headers(values),
            )
            .await,
        )
        .await
    }

    /// The listed runs' ids for the given query of `GET /aura/runs`.
    async fn runs_listed_for(state: &Arc<AppState>, query: &str) -> Vec<String> {
        let response = get(state, &format!("/aura/runs?{query}")).await;
        assert_eq!(response.status(), StatusCode::OK, "{query}");
        run_ids_of(&json_body(response).await)
    }

    /// A start's `x-aura-metadata` pairs show on its run's summary from
    /// the 202, from `GET /aura/runs/{id}`, from `GET /aura/runs` and on
    /// every message of the lifecycle stream. A run started without them
    /// shows empty metadata.
    #[tokio::test]
    async fn a_starts_metadata_shows_on_every_summary_of_its_run() {
        let stores = Stores::new();
        let state = answering_state(&stores);
        let (mut reader, _) = opened_stream(&state).await;
        let expected = json!({ "team": "sre", "thread": "C1:1700000000.0001" });

        let summary = start_with_metadata(&state, &["team:sre", "thread:C1:1700000000.0001"]).await;
        assert_eq!(summary["metadata"], expected, "{summary}");
        let run = run_in(&summary);
        let messages = messages_until_ending(&mut reader, run).await;
        assert!(!messages.is_empty());
        for message in &messages {
            assert_eq!(message.data["run"]["metadata"], expected, "{message:?}");
        }
        assert_eq!(
            messages[0].data["event"]["payload"]["event"]["metadata"], expected,
            "the run's `Accepted` carries its metadata"
        );
        ended(&state, run).await;

        let bare_summary = start_with_metadata(&state, &[]).await;
        assert_eq!(bare_summary["metadata"], json!({}), "{bare_summary}");
        let bare_run = run_in(&bare_summary);
        let bare_messages = messages_until_ending(&mut reader, bare_run).await;
        for message in &bare_messages {
            assert_eq!(message.data["run"]["metadata"], json!({}), "{message:?}");
        }
        assert!(
            bare_messages[0].data["event"]["payload"]["event"]
                .get("metadata")
                .is_none(),
            "an `Accepted` with no metadata writes no field: {:?}",
            bare_messages[0]
        );
        ended(&state, bare_run).await;

        let read = json_body(get(&state, &format!("/aura/runs/{run}")).await).await;
        assert_eq!(read["metadata"], expected, "{read}");
        let bare_read = json_body(get(&state, &format!("/aura/runs/{bare_run}")).await).await;
        assert_eq!(bare_read["metadata"], json!({}), "{bare_read}");

        let listing = json_body(get(&state, "/aura/runs").await).await;
        let listed_metadata: Vec<(String, Value)> = listing["runs"]
            .as_array()
            .unwrap_or_else(|| panic!("a run listing has runs: {listing}"))
            .iter()
            .map(|run| {
                (
                    run["run_id"].as_str().expect("a run id").to_owned(),
                    run["metadata"].clone(),
                )
            })
            .collect();
        assert_eq!(
            listed_metadata,
            [
                (run.to_string(), expected),
                (bare_run.to_string(), json!({}))
            ]
        );
    }

    /// `metadata` selects the runs whose metadata holds every pair given,
    /// whether the pairs come in one `metadata` or in several.
    #[tokio::test]
    async fn the_run_listing_selects_the_runs_holding_every_metadata_pair() {
        let stores = Stores::new();
        let state = answering_state(&stores);
        let mut runs = Vec::new();
        for values in [
            &["team:sre", "thread:t1"][..],
            &["team:sre", "thread:t2"][..],
            &["team:ops"][..],
            &[][..],
        ] {
            let run = run_in(&start_with_metadata(&state, values).await);
            ended(&state, run).await;
            runs.push(run.to_string());
        }
        let [sre_t1, sre_t2, ops, bare] =
            [&runs[0], &runs[1], &runs[2], &runs[3]].map(String::as_str);

        for (query, expected) in [
            ("", vec![sre_t1, sre_t2, ops, bare]),
            ("metadata=team:sre", vec![sre_t1, sre_t2]),
            ("metadata=team:sre&metadata=thread:t1", vec![sre_t1]),
            ("metadata=team%3Asre%2Cthread%3At2", vec![sre_t2]),
            ("metadata=thread:t2&status=finished", vec![sre_t2]),
            ("metadata=team:SRE", vec![]),
            ("metadata=team:sre&metadata=thread:t3", vec![]),
            ("metadata=owner:sre", vec![]),
        ] {
            assert_eq!(runs_listed_for(&state, query).await, expected, "{query}");
        }
    }

    /// A `metadata` pair the `x-aura-metadata` rules refuse is a 400 in
    /// the error envelope, and the message never shows a value.
    #[tokio::test]
    async fn a_malformed_metadata_pair_in_the_run_listing_is_400() {
        let stores = Stores::new();
        let state = answering_state(&stores);

        for query in [
            "metadata=s3cret",
            "metadata=:s3cret",
            "metadata=team:sre&metadata=team:s3cret",
        ] {
            let (status, message, kind) =
                refusal(get(&state, &format!("/aura/runs?{query}")).await).await;
            assert_eq!(status, StatusCode::BAD_REQUEST, "{query}: {message}");
            assert_eq!(kind, "invalid_request_error", "{query}");
            assert!(message.contains("`metadata`"), "{query}: {message}");
            assert!(!message.contains("s3cret"), "{query}: {message}");
        }
    }

    /// A chat completion's `metadata` is not its run's: OpenAI lets it hold
    /// text an `x-aura-metadata` pair cannot. Its run's `Accepted` has none
    /// and its summary shows `{}`.
    #[tokio::test]
    async fn a_chat_completions_metadata_stays_off_its_run() {
        let stores = Stores::new();
        let mut state = AppState::for_tests(vec![config(AGENT)]);
        state.runtime = Arc::new(AgentRuntime::over_agents(
            Arc::clone(&state.configs),
            state.default_agent.clone(),
            stores.for_runtime(),
            |_, run| answering(run, "answer"),
        ));
        state.runtime_chat_completions = true;
        let state = Arc::new(state);
        let chat = "chat-with-metadata";

        let response = super::super::routes()
            .route(
                "/v1/chat/completions",
                axum::routing::post(crate::handlers::chat_completions),
            )
            .with_state(Arc::clone(&state))
            .oneshot(
                Request::post("/v1/chat/completions")
                    .header("content-type", "application/json")
                    .body(Body::from(
                        json!({
                            "model": AGENT,
                            "stream": false,
                            "messages": [{ "role": "user", "content": "hello" }],
                            "metadata": { "chat_session_id": chat, "note": "a, b " },
                        })
                        .to_string(),
                    ))
                    .expect("a request"),
            )
            .await
            .expect("the router answers");
        assert_eq!(response.status(), StatusCode::OK);
        body_text(response).await;

        let expected = json!({});
        let listing =
            json_body(get(&state, &format!("/aura/runs?client_session_id={chat}")).await).await;
        let [summary] = listing["runs"]
            .as_array()
            .unwrap_or_else(|| panic!("a run listing has runs: {listing}"))
            .as_slice()
        else {
            panic!("the chat has one run: {listing}");
        };
        assert_eq!(summary["metadata"], expected, "{summary}");
        let run = run_in(summary);
        ended(&state, run).await;
        let read = json_body(get(&state, &format!("/aura/runs/{run}")).await).await;
        assert_eq!(read["metadata"], expected, "{read}");

        let first = stores
            .journals
            .read(&session_id(&session_in(summary)), seq(1), seq(1), 1)
            .await
            .expect("the journal store answers");
        let [JournalEntry::Event(accepted)] = first.as_slice() else {
            panic!("the lane's first entry is an event: {first:?}");
        };
        let SessionEventPayload::Lifecycle(LifecycleEvent::Accepted { metadata, .. }) =
            &accepted.payload
        else {
            panic!("the lane's first event is the run's `Accepted`: {accepted:?}");
        };
        assert!(metadata.is_empty(), "{metadata:?}");
    }
}

mod claim_tokens {
    use super::lifecycle_stream::get_stream;
    use super::*;

    /// A session that has had a run, so the events route serves it. Its id
    /// is a real session id, which a start's `session_id` keeps as it is.
    const SESSION: &str = "cs_0123456789abcdef0123456789abcdef";

    /// A token a client made: a version 5 UUID from a seed.
    fn seeded_token() -> String {
        uuid::Uuid::new_v5(&uuid::Uuid::NAMESPACE_OID, b"a client's seed")
            .hyphenated()
            .to_string()
    }

    /// A request to the given URI with the given method and, when given,
    /// the given `x-aura-claim-token` values, one header each.
    fn request(method: &str, uri: &str, tokens: &[&str]) -> Request<Body> {
        let mut request = Request::builder().method(method).uri(uri);
        for token in tokens {
            request = request.header("x-aura-claim-token", *token);
        }
        request.body(Body::empty()).expect("a request")
    }

    /// `GET /aura/sessions/{SESSION}/events` with the given query and
    /// tokens.
    async fn read_session(state: &Arc<AppState>, query: &str, tokens: &[&str]) -> Response {
        send(
            state,
            request(
                "GET",
                &format!("/aura/sessions/{SESSION}/events?{query}"),
                tokens,
            ),
        )
        .await
    }

    /// The `x-aura-claim-token` a response carries, if any.
    fn claim_token_of(response: &Response) -> Option<String> {
        response
            .headers()
            .get("x-aura-claim-token")
            .map(|value| value.to_str().expect("a token is visible ASCII").to_owned())
    }

    /// A state whose session `SESSION` has had one run, which has ended.
    async fn state_with_session(stores: &Stores) -> Arc<AppState> {
        let state = answering_state(stores);
        let first = start(&state, on_session(SESSION)).await;
        ended(&state, first).await;
        state
    }

    async fn claiming_count(state: &Arc<AppState>) -> u64 {
        let session = json_body(get(state, &format!("/aura/sessions/{SESSION}")).await).await;
        session["observers"]["claiming"]
            .as_u64()
            .expect("a count of claiming observers")
    }

    /// A claiming reader that sends no token is told a new version 4 one,
    /// one that sends its own is told that one back, and a collecting
    /// reader is told none.
    #[tokio::test]
    async fn a_claiming_reader_gets_its_token_and_a_collecting_one_none() {
        let stores = Stores::new();
        let state = state_with_session(&stores).await;

        let collector = read_session(&state, "", &[]).await;
        assert_event_stream(&collector);
        assert_eq!(claim_token_of(&collector), None);

        let minted = read_session(&state, "claim=true", &[]).await;
        assert_event_stream(&minted);
        let token = claim_token_of(&minted).expect("a granted claim is told its token");
        let parsed = uuid::Uuid::try_parse(&token).expect("a UUID");
        assert_eq!(parsed.hyphenated().to_string(), token);
        assert_eq!(parsed.get_version_num(), 4);
        drop(minted);
        eventually("the claim has ended", || {
            state.runtime.claimant(&session_id(SESSION)).is_none()
        })
        .await;

        let seeded = seeded_token();
        let own = read_session(&state, "claim=true", &[&seeded]).await;
        assert_event_stream(&own);
        assert_eq!(claim_token_of(&own), Some(seeded));
        drop((collector, own));
    }

    /// A second claiming reader with the claim's token joins the claim,
    /// and a third with another token is a 409. A HEAD answers the same
    /// way and tells no token.
    #[tokio::test]
    async fn a_reader_with_the_claims_token_joins_it_and_one_with_another_is_409() {
        let stores = Stores::new();
        let state = state_with_session(&stores).await;
        let token = seeded_token();

        let first = read_session(&state, "claim=true", &[&token]).await;
        assert_event_stream(&first);
        let second = read_session(&state, "claim=true&presence=true", &[&token]).await;
        assert_event_stream(&second);
        assert_eq!(claim_token_of(&second), Some(token.clone()));
        assert_eq!(claiming_count(&state).await, 2);

        let other = ClaimToken::mint().hyphenated();
        let (status, message, kind) =
            refusal(read_session(&state, "claim=true", &[&other]).await).await;
        assert_eq!(status, StatusCode::CONFLICT);
        assert_eq!(kind, "session_claimed");
        let oldest = state
            .runtime
            .claimant(&session_id(SESSION))
            .expect("the session is claimed");
        assert!(message.contains(oldest.as_str()), "{message}");
        assert_eq!(
            refusal(read_session(&state, "claim=true", &[]).await)
                .await
                .2,
            "session_claimed"
        );

        let uri = format!("/aura/sessions/{SESSION}/events?claim=true");
        let joining = send(&state, request("HEAD", &uri, &[&token])).await;
        assert_event_stream(&joining);
        assert_eq!(claim_token_of(&joining), None, "HEAD tells no token");
        for tokens in [vec![other.as_str()], vec![]] {
            let refused = send(&state, request("HEAD", &uri, &tokens)).await;
            assert_eq!(refused.status(), StatusCode::CONFLICT, "HEAD {tokens:?}");
        }
        assert_eq!(claiming_count(&state).await, 2, "HEAD attached nothing");
        drop((first, second));
    }

    /// Two claiming readers with different tokens at once, on a session
    /// with no claim: one is granted the claim and the other is a 409, and
    /// the session's journal holds the one granted reader's attach.
    #[tokio::test]
    async fn of_two_readers_claiming_with_different_tokens_at_once_one_is_409() {
        let stores = Stores::new();
        let state = state_with_session(&stores).await;
        let first_token = ClaimToken::mint().hyphenated();
        let second_token = ClaimToken::mint().hyphenated();

        let first_tokens = [first_token.as_str()];
        let second_tokens = [second_token.as_str()];
        let (first, second) = tokio::join!(
            read_session(&state, "claim=true", &first_tokens),
            read_session(&state, "claim=true", &second_tokens),
        );
        let (granted, refused) = if first.status() == StatusCode::OK {
            (first, second)
        } else {
            (second, first)
        };
        assert_event_stream(&granted);
        let (status, _, kind) = refusal(refused).await;
        assert_eq!(status, StatusCode::CONFLICT);
        assert_eq!(kind, "session_claimed");

        let journal = session_id(SESSION);
        let newest = stores
            .journals
            .latest(&journal)
            .await
            .expect("the journal store answers")
            .expect("the session has events");
        let attaches = stores
            .journals
            .read(&journal, seq(1), newest, 256)
            .await
            .expect("the journal store answers")
            .into_iter()
            .filter(|entry| {
                matches!(
                    entry,
                    JournalEntry::Event(event)
                        if matches!(
                            event.payload,
                            SessionEventPayload::Lifecycle(LifecycleEvent::ObserverAttached { .. })
                        )
                )
            })
            .count();
        assert_eq!(attaches, 1);
        assert_eq!(claiming_count(&state).await, 1);
        drop(granted);
    }

    /// A journal store that holds every observer attach until its gate is
    /// notified.
    struct AttachHoldingJournalStore {
        inner: InMemoryJournalStore,
        gate: Arc<tokio::sync::Notify>,
        /// How many attaches have reached the store.
        attaches_held: AtomicUsize,
    }

    #[async_trait::async_trait]
    impl JournalStore for AttachHoldingJournalStore {
        async fn append(
            &self,
            session: &SessionId,
            expected: Option<SequenceNumber>,
            id: SessionEventId,
            run_id: Option<RunId>,
            at: Timestamp,
            payload: SessionEventPayload,
        ) -> Result<Arc<aura_events::run::SessionEvent>, SessionStoreError> {
            if matches!(
                payload,
                SessionEventPayload::Lifecycle(LifecycleEvent::ObserverAttached { .. })
            ) {
                self.attaches_held.fetch_add(1, Ordering::SeqCst);
                self.gate.notified().await;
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

    /// A claiming reader whose attach lands while a start without the
    /// claim's token is admitted and waits to append its run's `Accepted`:
    /// the start is a 409 `session_claimed`, and no second `Accepted` is
    /// written.
    #[tokio::test]
    async fn a_start_whose_session_is_claimed_before_its_accepted_is_409() {
        let gate = Arc::new(tokio::sync::Notify::new());
        let store = Arc::new(AttachHoldingJournalStore {
            inner: InMemoryJournalStore::new(),
            gate: Arc::clone(&gate),
            attaches_held: AtomicUsize::new(0),
        });
        let count_of_runs = AtomicUsize::new(0);
        let state = state_over_runtime_stores(
            vec![config(AGENT)],
            RuntimeStores {
                runs: Arc::new(InMemoryRunStore::new()),
                journals: Arc::clone(&store) as Arc<dyn JournalStore>,
                skills: Arc::new(InMemorySkillInvocationStore::new()),
            },
            move |_, run| {
                let n = count_of_runs.fetch_add(1, Ordering::SeqCst) + 1;
                answering(run, &format!("answer {n}"))
            },
        );
        let first = start(&state, on_session(SESSION)).await;
        ended(&state, first).await;

        let token = seeded_token();
        let reader = tokio::spawn({
            let state = Arc::clone(&state);
            async move { read_session(&state, "claim=true", &[&token]).await }
        });
        eventually("the claiming reader's attach is in the store", || {
            store.attaches_held.load(Ordering::SeqCst) == 1
        })
        .await;
        let start = tokio::spawn({
            let state = Arc::clone(&state);
            async move {
                post_start(
                    &state,
                    &json!({ "messages": prompt(), "session_id": SESSION }),
                )
                .await
            }
        });
        eventually("the start is admitted", || {
            state.runtime.session_state(&session_id(SESSION)) == Some(AgentState::Preparing)
        })
        .await;

        gate.notify_one();
        let reader = tokio::time::timeout(PATIENCE, reader)
            .await
            .expect("the reader is answered")
            .unwrap();
        assert_event_stream(&reader);
        let (status, _, kind) = refusal(
            tokio::time::timeout(PATIENCE, start)
                .await
                .expect("the start is answered")
                .unwrap(),
        )
        .await;
        assert_eq!(status, StatusCode::CONFLICT);
        assert_eq!(kind, "session_claimed");

        let journal = session_id(SESSION);
        let newest = store
            .latest(&journal)
            .await
            .expect("the journal store answers")
            .expect("the session has events");
        let accepted = store
            .read(&journal, seq(1), newest, 256)
            .await
            .expect("the journal store answers")
            .into_iter()
            .filter(|entry| {
                matches!(
                    entry,
                    JournalEntry::Event(event)
                        if matches!(
                            event.payload,
                            SessionEventPayload::Lifecycle(LifecycleEvent::Accepted { .. })
                        )
                )
            })
            .count();
        assert_eq!(accepted, 1, "only the first run was accepted");
        drop(reader);
    }

    /// Two readers hold one claim on a session whose run is under
    /// `cancel`. The first leaving writes its detach and nothing more, and
    /// the run goes on. The second leaving writes `ClaimsExhausted`, and
    /// the run is stopped as `Unclaimed`.
    #[tokio::test]
    async fn claims_exhausted_waits_for_the_last_reader_with_the_token() {
        let stores = Stores::new();
        let gate = Arc::new(Semaphore::new(0));
        let state = gated_state(&stores, &gate);
        let summary = accepted_summary(
            post_start(
                &state,
                &json!({
                    "messages": prompt(),
                    "session_id": SESSION,
                    "liveness_policy": "cancel",
                }),
            )
            .await,
        )
        .await;
        let run = run_in(&summary);
        running(&state, run).await;
        let token = seeded_token();
        let mut first = SseReader::new(read_session(&state, "claim=true", &[&token]).await);
        first.take(1).await;
        let mut second = SseReader::new(read_session(&state, "claim=true", &[&token]).await);
        second.take(1).await;

        let lifecycle_kinds = || async {
            let journal = session_id(SESSION);
            let newest = stores
                .journals
                .latest(&journal)
                .await
                .expect("the journal store answers")
                .expect("the session has events");
            stores
                .journals
                .read(&journal, seq(1), newest, 256)
                .await
                .expect("the journal store answers")
                .into_iter()
                .filter_map(|entry| match entry {
                    JournalEntry::Event(event) => match &event.payload {
                        SessionEventPayload::Lifecycle(LifecycleEvent::ObserverDetached {
                            ..
                        }) => Some("observer_detached"),
                        SessionEventPayload::Lifecycle(LifecycleEvent::ClaimsExhausted) => {
                            Some("claims_exhausted")
                        }
                        _ => None,
                    },
                    JournalEntry::Undecodable { .. } => None,
                })
                .collect::<Vec<_>>()
        };

        drop(first);
        tokio::time::timeout(PATIENCE, async {
            while lifecycle_kinds().await.is_empty() {
                tokio::time::sleep(Duration::from_millis(1)).await;
            }
        })
        .await
        .expect("the first reader's detach is written in time");
        assert_eq!(lifecycle_kinds().await, ["observer_detached"]);
        assert_eq!(
            running(&state, run).await.run().status,
            RunStatus::Running,
            "the claim holds while the second reader stays"
        );

        drop(second);
        assert_eq!(ended(&state, run).await.run().status, RunStatus::Cancelled);
        assert_eq!(
            lifecycle_kinds().await,
            ["observer_detached", "observer_detached", "claims_exhausted"]
        );
        let ending = ending_of(&state, SESSION, run).await;
        assert!(
            matches!(
                ending,
                LifecycleEvent::Cancelled {
                    cause: CancelCause::Unclaimed,
                    ..
                }
            ),
            "{ending:?}"
        );
    }

    /// A start on a claimed session is a 202 with the claim's token, and a
    /// 409 without it or with another. A start that sends a token on a
    /// session nobody claims runs, and takes no claim.
    #[tokio::test]
    async fn a_start_with_the_claims_token_runs_and_one_without_it_is_409() {
        let stores = Stores::new();
        let state = state_with_session(&stores).await;
        let body = json!({ "messages": prompt(), "session_id": SESSION });
        let token = seeded_token();
        let claim = read_session(&state, "claim=true", &[&token]).await;
        assert_event_stream(&claim);

        let token_headers = |token: &str| {
            let mut headers = HeaderMap::new();
            headers.insert(
                "x-aura-claim-token",
                HeaderValue::from_str(token).expect("a header value"),
            );
            headers
        };
        for headers in [
            HeaderMap::new(),
            token_headers(&ClaimToken::mint().hyphenated()),
        ] {
            let (status, _, kind) =
                refusal(post_start_with_headers(&state, &body, headers).await).await;
            assert_eq!(status, StatusCode::CONFLICT);
            assert_eq!(kind, "session_claimed");
        }

        let summary =
            accepted_summary(post_start_with_headers(&state, &body, token_headers(&token)).await)
                .await;
        assert_eq!(session_in(&summary), SESSION);
        assert_eq!(
            ended(&state, run_in(&summary)).await.run().status,
            RunStatus::Finished
        );
        assert_eq!(claiming_count(&state).await, 1, "the start took no claim");
        drop(claim);
        eventually("the claim has ended", || {
            state.runtime.claimant(&session_id(SESSION)).is_none()
        })
        .await;

        let unclaimed = accepted_summary(
            post_start_with_headers(
                &state,
                &json!({ "messages": prompt(), "session_id": "unclaimed" }),
                token_headers(&token),
            )
            .await,
        )
        .await;
        ended(&state, run_in(&unclaimed)).await;
        let session = json_body(
            get(
                &state,
                &format!("/aura/sessions/{}", session_in(&unclaimed)),
            )
            .await,
        )
        .await;
        assert_eq!(
            session["observers"],
            json!({ "collecting": 0, "claiming": 0, "present": 0 }),
            "a start takes no claim, with a token or without"
        );
    }

    /// A malformed token is a 400 on every route that reads it, before
    /// anything else is looked at: a start with a body that is not JSON
    /// gets the token's 400, as does an events request for a session that
    /// does not exist. A well-formed token where it means nothing, on the
    /// run events route or on a session's events without `claim=true`, is a
    /// 400 too. None of these writes anything.
    #[tokio::test]
    async fn a_malformed_token_or_one_that_means_nothing_is_400() {
        let stores = Stores::new();
        let state = state_with_session(&stores).await;
        let run = state
            .runtime
            .runs(&aura::runtime::RunQuery::default())
            .await
            .expect("the run store answers")
            .runs()[0]
            .facts()
            .run()
            .run_id;
        let before = stores
            .journals
            .latest(&session_id(SESSION))
            .await
            .expect("the journal store answers");
        let valid = seeded_token();
        let malformed: [&[&str]; 6] = [
            &["0191e8c011117000800000000000abcd"],
            &["{0191e8c0-1111-7000-8000-00000000abcd}"],
            &["urn:uuid:0191e8c0-1111-7000-8000-00000000abcd"],
            &["not a token"],
            &[""],
            &[valid.as_str(), valid.as_str()],
        ];
        for tokens in malformed {
            for (method, uri) in [
                ("GET", format!("/aura/sessions/{SESSION}/events?claim=true")),
                (
                    "HEAD",
                    format!("/aura/sessions/{SESSION}/events?claim=true"),
                ),
                ("GET", "/aura/sessions/nope/events?claim=true".to_owned()),
                ("GET", format!("/aura/runs/{run}/events")),
                ("HEAD", format!("/aura/runs/{run}/events")),
            ] {
                let response = send(&state, request(method, &uri, tokens)).await;
                assert_eq!(
                    response.status(),
                    StatusCode::BAD_REQUEST,
                    "{method} {uri} {tokens:?}"
                );
                if method == "GET" {
                    let (_, message, kind) = refusal(response).await;
                    assert_eq!(kind, "invalid_request_error");
                    assert!(message.contains("x-aura-claim-token"), "{message}");
                    assert!(message.contains("hyphenated"), "{message}");
                }
            }
            let mut start = Request::post("/aura/runs").header("content-type", "application/json");
            for token in tokens {
                start = start.header("x-aura-claim-token", *token);
            }
            let (status, message, _) = refusal(
                send(
                    &state,
                    start.body(Body::from("{not json")).expect("a request"),
                )
                .await,
            )
            .await;
            assert_eq!(status, StatusCode::BAD_REQUEST, "start {tokens:?}");
            assert!(message.contains("hyphenated"), "{message}");
        }

        for (method, uri) in [
            ("GET", format!("/aura/runs/{run}/events")),
            ("HEAD", format!("/aura/runs/{run}/events")),
            ("GET", format!("/aura/sessions/{SESSION}/events")),
            (
                "HEAD",
                format!("/aura/sessions/{SESSION}/events?presence=true"),
            ),
        ] {
            let response = send(&state, request(method, &uri, &[&valid])).await;
            assert_eq!(
                response.status(),
                StatusCode::BAD_REQUEST,
                "{method} {uri} with a token"
            );
            if method == "GET" {
                let (_, message, _) = refusal(response).await;
                assert!(message.contains("x-aura-claim-token"), "{message}");
            }
        }

        tokio::time::sleep(Duration::from_millis(50)).await;
        assert_eq!(
            stores
                .journals
                .latest(&session_id(SESSION))
                .await
                .expect("the journal store answers"),
            before,
            "nothing was written to the session"
        );
        assert_eq!(
            state
                .runtime
                .observer_counts(&session_id(SESSION))
                .unwrap_or_default(),
            ObserverCounts::default(),
            "nothing attached"
        );
    }

    /// The hash the journal store holds on the session's claiming attach.
    async fn stored_claim_token_hash(stores: &Stores) -> String {
        let journal = session_id(SESSION);
        let newest = stores
            .journals
            .latest(&journal)
            .await
            .expect("the journal store answers")
            .expect("the session has events");
        stores
            .journals
            .read(&journal, seq(1), newest, 256)
            .await
            .expect("the journal store answers")
            .into_iter()
            .find_map(|entry| match entry {
                JournalEntry::Event(event) => match &event.payload {
                    SessionEventPayload::Lifecycle(LifecycleEvent::ObserverAttached {
                        claim_token_hash: Some(hash),
                        ..
                    }) => Some(hash.to_hex()),
                    _ => None,
                },
                JournalEntry::Undecodable { .. } => None,
            })
            .expect("the claiming attach is journaled with its hash")
    }

    /// Neither the token nor its hash, which the journal store keeps, goes
    /// out on the session's events, the run's events or the lifecycle
    /// stream, though each carries the claiming attach.
    #[tokio::test]
    async fn no_stream_sends_the_claim_token_or_its_hash() {
        let stores = Stores::new();
        let gate = Arc::new(Semaphore::new(0));
        let state = gated_state(&stores, &gate);
        let mut lifecycle = SseReader::new(get_stream(&state, "/aura/sessions").await);
        let run = start(&state, on_session(SESSION)).await;
        running(&state, run).await;
        let token = seeded_token();
        let claim = read_session(&state, "claim=true", &[&token]).await;
        assert_event_stream(&claim);
        let hash = stored_claim_token_hash(&stores).await;
        gate.add_permits(1);
        ended(&state, run).await;

        let secrets = [
            token.clone(),
            token.replace('-', ""),
            hash.clone(),
            "claim_token".to_owned(),
        ];
        let assert_no_secret = |surface: &str, messages: &[SseMessage]| {
            let attaches = messages
                .iter()
                .filter(|message| message.data.to_string().contains("observer_attached"))
                .count();
            assert!(attaches > 0, "{surface} carries the claiming attach");
            for message in messages {
                let text = message.data.to_string();
                for secret in &secrets {
                    assert!(!text.contains(secret.as_str()), "{surface}: {text}");
                }
            }
        };

        let mut lifecycle_messages = Vec::new();
        loop {
            let message = lifecycle.next().await.expect("the stream is still open");
            let ends_run = message.data["event"]["run_id"] == json!(run.to_string())
                && message.data["event"]["payload"]["event"]["type"] == "finished";
            lifecycle_messages.push(message);
            if ends_run {
                break;
            }
        }
        assert_no_secret("the lifecycle stream", &lifecycle_messages);

        let run_events = SseReader::new(get(&state, &format!("/aura/runs/{run}/events")).await)
            .rest()
            .await;
        assert_no_secret("the run's events", &run_events);

        let mut session_events = SseReader::new(read_session(&state, "", &[]).await);
        let mut messages = Vec::new();
        loop {
            let message = session_events
                .next()
                .await
                .expect("the stream is still open");
            let ends_run = message.data["run_id"] == json!(run.to_string())
                && message.data["payload"]["event"]["type"] == "finished";
            messages.push(message);
            if ends_run {
                break;
            }
        }
        assert_no_secret("the session's events", &messages);
        drop(claim);
    }
}

mod idempotency_keys {
    use super::*;

    /// One `Idempotency-Key` header per given value, in order.
    fn key_headers(values: &[&str]) -> HeaderMap {
        let mut headers = HeaderMap::new();
        for value in values {
            headers.append(
                "idempotency-key",
                HeaderValue::from_str(value).expect("a header value"),
            );
        }
        headers
    }

    /// `POST /aura/runs` with the given body and `Idempotency-Key`.
    async fn post_keyed(state: &Arc<AppState>, body: &Value, key: &str) -> Response {
        post_start_with_headers(state, body, key_headers(&[key])).await
    }

    /// The status of a start's response and its run summary.
    async fn answered(response: Response) -> (StatusCode, Value) {
        let status = response.status();
        (status, json_body(response).await)
    }

    async fn stored_run_count(state: &Arc<AppState>) -> usize {
        state
            .runtime
            .list(&RunFilter::default())
            .await
            .expect("the run store lists runs")
            .len()
    }

    /// A start repeated with the key of a running run is a 200 with that
    /// run's summary as it reads now, whatever the repeat's body says, and
    /// starts nothing. The first start is the 202.
    #[tokio::test]
    async fn a_repeated_key_is_200_with_the_running_run() {
        let stores = Stores::new();
        let gate = Arc::new(Semaphore::new(0));
        let state = gated_state(&stores, &gate);
        let first =
            accepted_summary(post_keyed(&state, &json!({ "messages": prompt() }), "retry-1").await)
                .await;
        running(&state, run_in(&first)).await;

        let other_body = json!({
            "messages": [{ "role": "user", "content": "something else" }],
            "session_id": "s9",
        });
        let (status, repeat) = answered(post_keyed(&state, &other_body, "retry-1").await).await;
        assert_eq!(status, StatusCode::OK, "{repeat}");
        assert_eq!(run_in(&repeat), run_in(&first));
        assert_eq!(repeat["status"], "running", "{repeat}");
        assert_eq!(stored_run_count(&state).await, 1);

        gate.add_permits(1);
        ended(&state, run_in(&first)).await;
    }

    /// A start repeated with the key of a queued run is a 200 with the
    /// queued run, and queues nothing more.
    #[tokio::test]
    async fn a_repeated_key_is_200_with_the_queued_run() {
        let stores = Stores::new();
        let gate = Arc::new(Semaphore::new(0));
        let state = gated_state(&stores, &gate);
        let ahead = accepted_summary(
            post_start(&state, &json!({ "messages": prompt(), "session_id": "s1" })).await,
        )
        .await;
        let queued_body = json!({ "messages": prompt(), "session_id": "s1", "when_busy": "queue" });
        let queued = accepted_summary(post_keyed(&state, &queued_body, "retry-1").await).await;
        assert_eq!(queued["status"], "queued", "{queued}");

        let (status, repeat) = answered(post_keyed(&state, &queued_body, "retry-1").await).await;
        assert_eq!(status, StatusCode::OK, "{repeat}");
        assert_eq!(run_in(&repeat), run_in(&queued));
        assert_eq!(repeat["status"], "queued", "{repeat}");
        assert_eq!(stored_run_count(&state).await, 2);

        gate.add_permits(2);
        ended(&state, run_in(&ahead)).await;
        ended(&state, run_in(&queued)).await;
    }

    /// A start repeated with the key of a run that has ended is a 200 with
    /// the ended run.
    #[tokio::test]
    async fn a_repeated_key_is_200_with_the_ended_run() {
        let stores = Stores::new();
        let state = answering_state(&stores);
        let body = json!({ "messages": prompt() });
        let first = accepted_summary(post_keyed(&state, &body, "retry-1").await).await;
        ended(&state, run_in(&first)).await;

        let (status, repeat) = answered(post_keyed(&state, &body, "retry-1").await).await;
        assert_eq!(status, StatusCode::OK, "{repeat}");
        assert_eq!(run_in(&repeat), run_in(&first));
        assert_eq!(repeat["status"], "finished", "{repeat}");
        assert_eq!(stored_run_count(&state).await, 1);
    }

    /// Starts with different keys each start a run and are 202s.
    #[tokio::test]
    async fn distinct_keys_start_distinct_runs() {
        let stores = Stores::new();
        let state = answering_state(&stores);
        let body = json!({ "messages": prompt() });
        let first = accepted_summary(post_keyed(&state, &body, "retry-1").await).await;
        let second = accepted_summary(post_keyed(&state, &body, "retry-2").await).await;
        assert_ne!(run_in(&first), run_in(&second));
        ended(&state, run_in(&first)).await;
        ended(&state, run_in(&second)).await;
    }

    /// Two starts with one key sent at once start one run: one is a 202 and
    /// the other a 200 with the same run.
    #[tokio::test]
    async fn two_starts_with_one_key_at_once_start_one_run() {
        let stores = Stores::new();
        let state = answering_state(&stores);
        let body = json!({ "messages": prompt() });
        let (one, other) = tokio::join!(
            post_keyed(&state, &body, "retry-1"),
            post_keyed(&state, &body, "retry-1"),
        );
        let (one, other) = (answered(one).await, answered(other).await);
        let mut statuses = [one.0, other.0];
        statuses.sort();
        assert_eq!(statuses, [StatusCode::OK, StatusCode::ACCEPTED]);
        assert_eq!(run_in(&one.1), run_in(&other.1));
        assert_eq!(stored_run_count(&state).await, 1);
        ended(&state, run_in(&one.1)).await;
    }

    /// A key that is empty, too long, holds a space or a byte past ASCII, or
    /// is sent twice, is a 400 that starts nothing and never repeats the
    /// value.
    #[tokio::test]
    async fn a_malformed_key_is_400_and_starts_nothing() {
        let stores = Stores::new();
        let state = answering_state(&stores);
        let too_long = "k".repeat(256);
        let mut cases = vec![
            key_headers(&[""]),
            key_headers(&["has space"]),
            key_headers(&[too_long.as_str()]),
            key_headers(&["one", "two"]),
        ];
        let mut not_ascii = HeaderMap::new();
        not_ascii.insert(
            "idempotency-key",
            HeaderValue::from_bytes(b"caf\xe9").expect("a header value"),
        );
        cases.push(not_ascii);
        for headers in cases {
            let response =
                post_start_with_headers(&state, &json!({ "messages": prompt() }), headers.clone())
                    .await;
            let (status, message, kind) = refusal(response).await;
            assert_eq!(status, StatusCode::BAD_REQUEST, "{headers:?}");
            assert_eq!(kind, "invalid_request_error", "{headers:?}");
            assert!(message.contains("`idempotency-key`"), "{message}");
            assert!(!message.contains("has space"), "{message}");
        }
        assert_eq!(stored_run_count(&state).await, 0);
    }

    /// A malformed claim token is refused before a malformed key.
    #[tokio::test]
    async fn a_malformed_claim_token_is_refused_before_a_malformed_key() {
        let stores = Stores::new();
        let state = answering_state(&stores);
        let mut headers = key_headers(&["has space"]);
        headers.insert(
            "x-aura-claim-token",
            HeaderValue::from_static("not-a-token"),
        );
        let response =
            post_start_with_headers(&state, &json!({ "messages": prompt() }), headers).await;
        let (status, message, _) = refusal(response).await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert!(message.contains("`x-aura-claim-token`"), "{message}");
    }

    /// `POST /aura/runs` sent as JSON with the given headers and a body that
    /// never ends. Panics if no response comes within [`PATIENCE`].
    async fn post_start_with_unending_body(state: &Arc<AppState>, headers: HeaderMap) -> Response {
        let unending = futures_util::stream::pending::<Result<bytes::Bytes, std::io::Error>>();
        let mut request = Request::post("/aura/runs")
            .header("content-type", "application/json")
            .body(Body::from_stream(unending))
            .expect("a request");
        request.headers_mut().extend(headers);
        tokio::time::timeout(PATIENCE, send(state, request))
            .await
            .expect("refused without reading the body")
    }

    /// A malformed key is refused before the body is read, so a start whose
    /// body never ends is refused at once.
    #[tokio::test]
    async fn a_malformed_key_is_refused_before_the_body_is_read() {
        let stores = Stores::new();
        let state = answering_state(&stores);
        let response = post_start_with_unending_body(&state, key_headers(&["has space"])).await;
        let (status, message, _) = refusal(response).await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert!(message.contains("`idempotency-key`"), "{message}");
        assert_eq!(stored_run_count(&state).await, 0);
    }

    /// A malformed claim token is refused before the body is read, so a
    /// start whose body never ends is refused at once.
    #[tokio::test]
    async fn a_malformed_claim_token_is_refused_before_the_body_is_read() {
        let stores = Stores::new();
        let state = answering_state(&stores);
        let mut headers = HeaderMap::new();
        headers.insert(
            "x-aura-claim-token",
            HeaderValue::from_static("not-a-token"),
        );
        let response = post_start_with_unending_body(&state, headers).await;
        let (status, message, _) = refusal(response).await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert!(message.contains("`x-aura-claim-token`"), "{message}");
        assert_eq!(stored_run_count(&state).await, 0);
    }

    /// A run's `Accepted` keeps its key in the journal, and neither the
    /// run's summary nor its events as the routes send them carry it.
    #[tokio::test]
    async fn the_key_is_journaled_and_kept_off_the_summary_and_the_events() {
        let stores = Stores::new();
        let state = answering_state(&stores);
        let summary = accepted_summary(
            post_keyed(&state, &json!({ "messages": prompt() }), "retry-secretless").await,
        )
        .await;
        let run = run_in(&summary);
        ended(&state, run).await;

        let journal = stores
            .journals
            .read(
                &session_id(&session_in(&summary)),
                seq(1),
                seq(u64::MAX),
                usize::MAX,
            )
            .await
            .expect("the journal store reads");
        let journaled_key = journal.iter().find_map(|entry| match entry {
            JournalEntry::Event(event) => match &event.payload {
                SessionEventPayload::Lifecycle(LifecycleEvent::Accepted {
                    idempotency_key,
                    ..
                }) => idempotency_key.clone(),
                _ => None,
            },
            JournalEntry::Undecodable { .. } => None,
        });
        assert_eq!(
            journaled_key.as_ref().map(|key| key.as_str()),
            Some("retry-secretless")
        );

        let read = json_body(get(&state, &format!("/aura/runs/{run}")).await).await;
        let events = SseReader::new(get(&state, &format!("/aura/runs/{run}/events")).await)
            .rest()
            .await;
        assert!(
            !summary.to_string().contains("retry-secretless"),
            "{summary}"
        );
        assert!(!read.to_string().contains("retry-secretless"), "{read}");
        assert!(
            events
                .iter()
                .any(|message| message.data["payload"]["event"]["type"] == "accepted"),
            "{events:?}"
        );
        for message in &events {
            assert!(
                !message.data.to_string().contains("idempotency_key"),
                "{message:?}"
            );
        }
    }
}

mod run_instructions {
    use super::*;

    /// The config of an agent whose model is the given stand-in, at
    /// `{uri}/v1`, with no MCP servers.
    pub(super) fn config_against(stand_in: &wiremock::MockServer) -> aura_config::Config {
        aura_config::load_config_from_str(&format!(
            r#"
[agent]
name = "{AGENT}"
system_prompt = "You answer."

[agent.llm]
provider = "openai"
api_key = "test-key"
model = "gpt-4o-mini"
base_url = "{uri}/v1"
"#,
            uri = stand_in.uri()
        ))
        .expect("the config loads")
    }

    /// The body of the first request the model stand-in gets for a start
    /// with the given body, as the bytes it was sent. The stand-in answers
    /// 404 to everything, so the run fails once its model is asked.
    pub(super) async fn model_request_for(body: &Value) -> String {
        let stand_in = wiremock::MockServer::start().await;
        let state = Arc::new(AppState::for_tests(vec![config_against(&stand_in)]));
        let summary = accepted_summary(post_start(&state, body).await).await;
        let request = tokio::time::timeout(PATIENCE, async {
            loop {
                let received = stand_in
                    .received_requests()
                    .await
                    .expect("the stand-in records requests");
                if let Some(request) = received.into_iter().next() {
                    return request;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("the model gets a request in time");
        ended(&state, run_in(&summary)).await;
        String::from_utf8(request.body).expect("the request body is text")
    }

    /// A start's instructions end the system prompt the model is sent, after
    /// a blank line, and the rest of the request is as it is without them.
    #[tokio::test]
    async fn a_starts_instructions_end_the_system_prompt_the_model_is_sent() {
        let sent = model_request_for(&json!({
            "messages": prompt(),
            "instructions": "Answer in French.",
        }))
        .await;
        assert_eq!(
            sent,
            r#"{"messages":[{"content":[{"text":"You answer.\n\nAnswer in French.","type":"text"}],"role":"system"},{"content":[{"text":"q","type":"text"}],"role":"user"}],"model":"gpt-4o-mini","stream":true,"stream_options":{"include_usage":true}}"#
        );
    }

    /// Instructions that are blank, past 32 KiB, or not text are a 400 that
    /// starts nothing.
    #[tokio::test]
    async fn instructions_that_are_blank_or_too_long_are_400_and_start_nothing() {
        let stores = Stores::new();
        let state = answering_state(&stores);
        let too_long = "x".repeat(32 * 1024 + 1);
        for (instructions, why) in [
            (json!(""), "`instructions` is blank"),
            (json!(" \n\t "), "`instructions` is blank"),
            (json!(too_long), "more than the 32768 allowed"),
            (json!(5), "instructions: invalid type"),
        ] {
            let response = post_start(
                &state,
                &json!({ "messages": prompt(), "instructions": instructions }),
            )
            .await;
            let (status, message, kind) = refusal(response).await;
            assert_eq!(status, StatusCode::BAD_REQUEST, "{message}");
            assert_eq!(kind, "invalid_request_error", "{message}");
            assert!(message.contains(why), "{message}");
        }
        assert!(
            state
                .runtime
                .list(&RunFilter::default())
                .await
                .expect("the run store lists runs")
                .is_empty()
        );
    }

    /// The run's `Accepted` in the journal store holds its instructions, and
    /// the events routes send them, as they send its prompt. The run's
    /// summary does not carry them.
    #[tokio::test]
    async fn the_instructions_are_journaled_on_the_accepted_and_sent_with_it() {
        let stores = Stores::new();
        let state = answering_state(&stores);
        let summary = accepted_summary(
            post_start(
                &state,
                &json!({ "messages": prompt(), "instructions": "Answer in French." }),
            )
            .await,
        )
        .await;
        let run = run_in(&summary);
        ended(&state, run).await;

        let journal = stores
            .journals
            .read(
                &session_id(&session_in(&summary)),
                seq(1),
                seq(u64::MAX),
                usize::MAX,
            )
            .await
            .expect("the journal store reads");
        let journaled = journal.iter().find_map(|entry| match entry {
            JournalEntry::Event(event) => match &event.payload {
                SessionEventPayload::Lifecycle(LifecycleEvent::Accepted {
                    instructions, ..
                }) => Some(instructions.clone()),
                _ => None,
            },
            JournalEntry::Undecodable { .. } => None,
        });
        assert_eq!(
            journaled
                .flatten()
                .as_ref()
                .map(aura_events::instructions::RunInstructions::as_str),
            Some("Answer in French.")
        );

        let events = SseReader::new(get(&state, &format!("/aura/runs/{run}/events")).await)
            .rest()
            .await;
        let accepted = events
            .iter()
            .find(|message| message.data["payload"]["event"]["type"] == "accepted")
            .expect("the run's events hold its accepted");
        assert_eq!(
            accepted.data["payload"]["event"]["instructions"],
            "Answer in French."
        );
        let read = json_body(get(&state, &format!("/aura/runs/{run}")).await).await;
        assert!(
            !summary.to_string().contains("Answer in French."),
            "{summary}"
        );
        assert!(!read.to_string().contains("Answer in French."), "{read}");
    }

    /// A start with no instructions asks the model exactly what it asked
    /// before instructions existed. The expected body was captured from the
    /// code before them.
    #[tokio::test]
    async fn a_start_without_instructions_sends_the_same_model_request() {
        let sent = model_request_for(&json!({ "messages": prompt() })).await;
        assert_eq!(
            sent,
            r#"{"messages":[{"content":[{"text":"You answer.","type":"text"}],"role":"system"},{"content":[{"text":"q","type":"text"}],"role":"user"}],"model":"gpt-4o-mini","stream":true,"stream_options":{"include_usage":true}}"#
        );
    }
}

mod message_authors {
    use super::*;

    /// The JSON of the run's `Accepted` as the journal store holds it.
    async fn journaled_accepted(stores: &Stores, summary: &Value) -> Value {
        let run = run_in(summary);
        let journal = stores
            .journals
            .read(
                &session_id(&session_in(summary)),
                seq(1),
                seq(u64::MAX),
                usize::MAX,
            )
            .await
            .expect("the journal store reads");
        journal
            .iter()
            .find_map(|entry| match entry {
                JournalEntry::Event(event)
                    if event.run_id == Some(run)
                        && matches!(
                            event.payload,
                            SessionEventPayload::Lifecycle(LifecycleEvent::Accepted { .. })
                        ) =>
                {
                    Some(serde_json::to_value(&event.payload).expect("the event serializes"))
                }
                _ => None,
            })
            .expect("the run's `Accepted` is in the journal store")["event"]
            .clone()
    }

    /// A start whose prompt and first history message name who wrote them.
    fn authored_messages() -> Value {
        json!([
            { "role": "user", "content": "before", "name": "U1" },
            { "role": "assistant", "content": "earlier" },
            { "role": "user", "content": "q", "name": "U2" },
        ])
    }

    /// The author of the prompt and of a user message of the history reach
    /// the model at the start of their text, as `<author>: <text>`, and the
    /// rest of the request is as it is without them.
    #[tokio::test]
    async fn the_authors_reach_the_model_at_the_start_of_their_messages() {
        let sent = super::run_instructions::model_request_for(&json!({
            "messages": authored_messages(),
        }))
        .await;
        assert_eq!(
            sent,
            r#"{"messages":[{"content":[{"text":"You answer.","type":"text"}],"role":"system"},{"content":[{"text":"U1: before","type":"text"}],"role":"user"},{"content":[{"text":"earlier","type":"text"}],"role":"assistant"},{"content":[{"text":"U2: q","type":"text"}],"role":"user"}],"model":"gpt-4o-mini","stream":true,"stream_options":{"include_usage":true}}"#
        );
    }

    /// Messages that name no author ask the model exactly what they asked
    /// before authors existed. The expected body was captured from the code
    /// before them.
    #[tokio::test]
    async fn messages_without_authors_send_the_same_model_request() {
        let sent = super::run_instructions::model_request_for(&json!({
            "messages": [
                { "role": "user", "content": "before" },
                { "role": "assistant", "content": "earlier" },
                { "role": "user", "content": "q" },
            ],
        }))
        .await;
        assert_eq!(
            sent,
            r#"{"messages":[{"content":[{"text":"You answer.","type":"text"}],"role":"system"},{"content":[{"text":"before","type":"text"}],"role":"user"},{"content":[{"text":"earlier","type":"text"}],"role":"assistant"},{"content":[{"text":"q","type":"text"}],"role":"user"}],"model":"gpt-4o-mini","stream":true,"stream_options":{"include_usage":true}}"#
        );
    }

    /// A `name` on an assistant or a system message, and a `name` that is
    /// empty, longer than 64 characters, holds a control character or a
    /// newline, or is not text, are a 400 that starts nothing.
    #[tokio::test]
    async fn a_name_off_a_user_message_or_a_malformed_name_is_400_and_starts_nothing() {
        let stores = Stores::new();
        let state = answering_state(&stores);
        let user_named = |name: Value| json!([{ "role": "user", "content": "q", "name": name }]);
        let past_the_limit = "\u{e9}".repeat(65);
        for (messages, why) in [
            (
                json!([
                    { "role": "assistant", "content": "earlier", "name": "bot" },
                    { "role": "user", "content": "q" },
                ]),
                "only a user message",
            ),
            (
                json!([
                    { "role": "system", "content": "be brief", "name": "ops" },
                    { "role": "user", "content": "q" },
                ]),
                "only a user message",
            ),
            (user_named(json!("")), "empty"),
            (user_named(json!("   ")), "empty or blank"),
            (user_named(json!(past_the_limit)), "more than 64"),
            (user_named(json!("U1\nU2")), "control character"),
            (user_named(json!("U1\u{7}")), "control character"),
            (user_named(json!(5)), "invalid type"),
        ] {
            let response = post_start(&state, &json!({ "messages": messages })).await;
            let (status, message, kind) = refusal(response).await;
            assert_eq!(status, StatusCode::BAD_REQUEST, "{messages}: {message}");
            assert_eq!(kind, "invalid_request_error", "{message}");
            assert!(message.contains(why), "{messages}: {message}");
        }
        assert!(
            state
                .runtime
                .list(&RunFilter::default())
                .await
                .expect("the run store lists runs")
                .is_empty()
        );
    }

    /// A name of 64 characters, counted as characters rather than bytes, is
    /// an author.
    #[tokio::test]
    async fn a_name_of_64_characters_is_an_author() {
        let stores = Stores::new();
        let state = answering_state(&stores);
        let at_the_limit = "\u{e9}".repeat(64);
        let summary = accepted_summary(
            post_start(
                &state,
                &json!({ "messages": [{ "role": "user", "content": "q", "name": at_the_limit }] }),
            )
            .await,
        )
        .await;
        ended(&state, run_in(&summary)).await;
        assert_eq!(
            journaled_accepted(&stores, &summary).await["prompt_author"],
            json!(at_the_limit)
        );
    }

    /// The run's `Accepted` in the journal store holds each author apart
    /// from its message's text: the prompt's beside the prompt, and a
    /// history message's beside the message. The events routes send them
    /// as they send the prompt.
    #[tokio::test]
    async fn the_authors_are_journaled_on_the_accepted_apart_from_the_text() {
        let stores = Stores::new();
        let state = answering_state(&stores);
        let summary =
            accepted_summary(post_start(&state, &json!({ "messages": authored_messages() })).await)
                .await;
        let run = run_in(&summary);
        ended(&state, run).await;

        let accepted = journaled_accepted(&stores, &summary).await;
        assert_eq!(accepted["prompt"], "q");
        assert_eq!(accepted["prompt_author"], "U2");
        assert_eq!(
            accepted["history"],
            json!([
                {
                    "author": "U1",
                    "message": { "role": "user", "content": [{ "type": "text", "text": "before" }] },
                },
                { "role": "assistant", "id": null, "content": [{ "text": "earlier" }] },
            ])
        );

        let events = SseReader::new(get(&state, &format!("/aura/runs/{run}/events")).await)
            .rest()
            .await;
        let sent = events
            .iter()
            .find(|message| message.data["payload"]["event"]["type"] == "accepted")
            .expect("the run's events hold its accepted");
        assert_eq!(sent.data["payload"]["event"]["prompt_author"], "U2");
        assert_eq!(sent.data["payload"]["event"]["history"][0]["author"], "U1");
    }

    /// A start whose messages name no author journals none.
    #[tokio::test]
    async fn a_start_without_authors_journals_none() {
        let stores = Stores::new();
        let state = answering_state(&stores);
        let summary = accepted_summary(
            post_start(
                &state,
                &json!({ "messages": [
                    { "role": "user", "content": "before" },
                    { "role": "user", "content": "q" },
                ] }),
            )
            .await,
        )
        .await;
        ended(&state, run_in(&summary)).await;
        let accepted = journaled_accepted(&stores, &summary).await;
        assert!(accepted.get("prompt_author").is_none(), "{accepted}");
        assert!(accepted["history"][0].get("author").is_none(), "{accepted}");
    }
}

mod run_mcp_servers {
    use wiremock::{Mock, MockServer, Respond, ResponseTemplate, matchers::any};

    use super::*;

    /// The header value a start gives its MCP server, which only the MCP
    /// server may ever see.
    const RUN_HEADER_VALUE: &str = "Bearer run-only-value";

    /// An MCP server over streamable HTTP with the tools `echo` and
    /// `secret_tool`: it answers the handshake with a session id, lists its
    /// tools, answers every call with text, and acknowledges a session's
    /// close.
    struct McpStandIn;

    impl McpStandIn {
        /// The JSON-RPC answer to the given request, or the bare status of a
        /// request that gets no answer.
        fn answer(request: &wiremock::Request) -> Result<Value, u16> {
            match request.method.as_str() {
                "GET" => return Err(405),
                "DELETE" => return Err(202),
                _ => {}
            }
            let message: Value = serde_json::from_slice(&request.body).expect("JSON-RPC");
            let Some(id) = message.get("id").cloned() else {
                return Err(202);
            };
            let result = match message["method"].as_str().unwrap_or_default() {
                "initialize" => json!({
                    "protocolVersion": message["params"]["protocolVersion"],
                    "capabilities": { "tools": {} },
                    "serverInfo": { "name": "stand-in", "version": "1.0.0" },
                }),
                "tools/list" => {
                    let tools: Vec<Value> = ["echo", "secret_tool"]
                        .iter()
                        .map(|name| {
                            json!({
                                "name": name,
                                "description": format!("The {name} tool."),
                                "inputSchema": { "type": "object", "properties": {} },
                            })
                        })
                        .collect();
                    json!({ "tools": tools })
                }
                "tools/call" => json!({
                    "content": [{ "type": "text", "text": "echoed" }],
                    "isError": false,
                }),
                method => panic!("the stand-in got an unexpected `{method}`"),
            };
            Ok(json!({ "jsonrpc": "2.0", "id": id, "result": result }))
        }
    }

    impl Respond for McpStandIn {
        fn respond(&self, request: &wiremock::Request) -> ResponseTemplate {
            match Self::answer(request) {
                Ok(answer) => ResponseTemplate::new(200)
                    .insert_header("mcp-session-id", "stand-in-session")
                    .set_body_json(answer),
                Err(status) => ResponseTemplate::new(status),
            }
        }
    }

    /// An MCP stand-in that answers every request as [`McpStandIn`] does,
    /// body and content type included, but with a 307 to the given
    /// location, so a client that does not follow the redirect could still
    /// read a whole answer from it.
    struct RedirectingMcpStandIn {
        location: String,
    }

    impl Respond for RedirectingMcpStandIn {
        fn respond(&self, request: &wiremock::Request) -> ResponseTemplate {
            match McpStandIn::answer(request) {
                Ok(answer) => ResponseTemplate::new(307)
                    .insert_header("location", self.location.as_str())
                    .insert_header("mcp-session-id", "stand-in-session")
                    .set_body_json(answer),
                Err(status) => ResponseTemplate::new(status),
            }
        }
    }

    /// A model that streams OpenAI chat completion chunks. A prompt holding
    /// `slow` is answered with text after five seconds, one holding `fail`
    /// gets a 400, a request whose last message is a tool's result is
    /// answered with text, and any other is answered with a call to `echo`.
    struct ModelStandIn;

    impl ModelStandIn {
        fn stream(chunks: &[Value]) -> ResponseTemplate {
            let mut body: String = chunks
                .iter()
                .map(|delta| {
                    let chunk = json!({
                        "id": "c1",
                        "object": "chat.completion.chunk",
                        "created": 0,
                        "model": "gpt-4o-mini",
                        "choices": [delta],
                    });
                    format!("data: {chunk}\n\n")
                })
                .collect();
            body.push_str("data: [DONE]\n\n");
            ResponseTemplate::new(200).set_body_raw(body, "text/event-stream")
        }

        fn text(answer: &str) -> ResponseTemplate {
            Self::stream(&[
                json!({ "index": 0, "delta": { "role": "assistant", "content": answer }, "finish_reason": null }),
                json!({ "index": 0, "delta": {}, "finish_reason": "stop" }),
            ])
        }
    }

    impl Respond for ModelStandIn {
        fn respond(&self, request: &wiremock::Request) -> ResponseTemplate {
            let body: Value = serde_json::from_slice(&request.body).expect("a JSON request");
            let last = body["messages"]
                .as_array()
                .and_then(|messages| messages.last())
                .expect("the request has messages");
            if last["role"] == "tool" {
                return Self::text("done");
            }
            let last = last.to_string();
            if last.contains("slow") {
                return Self::text("slowly").set_delay(Duration::from_secs(5));
            }
            if last.contains("fail") {
                return ResponseTemplate::new(400).set_body_json(
                    json!({ "error": { "message": "refused", "type": "invalid_request_error" } }),
                );
            }
            Self::stream(&[
                json!({
                    "index": 0,
                    "delta": {
                        "role": "assistant",
                        "tool_calls": [{
                            "index": 0,
                            "id": "call_1",
                            "type": "function",
                            "function": { "name": "echo", "arguments": "{}" },
                        }],
                    },
                    "finish_reason": null,
                }),
                json!({ "index": 0, "delta": {}, "finish_reason": "tool_calls" }),
            ])
        }
    }

    /// The MCP stand-in and the model stand-in a test runs against.
    pub(super) struct StandIns {
        mcp: MockServer,
        model: MockServer,
    }

    impl StandIns {
        pub(super) async fn start() -> Self {
            let mcp = MockServer::start().await;
            Mock::given(any())
                .respond_with(McpStandIn)
                .mount(&mcp)
                .await;
            let model = MockServer::start().await;
            Mock::given(any())
                .respond_with(ModelStandIn)
                .mount(&model)
                .await;
            Self { mcp, model }
        }

        pub(super) fn mcp_url(&self) -> String {
            format!("{}/mcp", self.mcp.uri())
        }

        /// The config of an agent whose model is the model stand-in, with
        /// the given lines added to `[agent]`.
        pub(super) fn config(&self, agent_lines: &str) -> aura_config::Config {
            aura_config::load_config_from_str(&format!(
                r#"
[agent]
name = "{AGENT}"
system_prompt = "You answer."
{agent_lines}

[agent.llm]
provider = "openai"
api_key = "test-key"
model = "gpt-4o-mini"
base_url = "{uri}/v1"
"#,
                uri = self.model.uri()
            ))
            .expect("the config loads")
        }

        /// The config of an agent whose allowlist admits the MCP stand-in.
        fn allowing_config(&self) -> aura_config::Config {
            self.config(&format!(
                r#"mcp_server_allowlist = ["http://127.0.0.1:{port}"]"#,
                port = self.mcp.address().port()
            ))
        }

        /// The start's `mcp_servers`: the MCP stand-in as `tickets`, with
        /// a header and only its `echo` tool.
        fn tickets(&self) -> Value {
            json!([{
                "name": "tickets",
                "url": self.mcp_url(),
                "headers": { "Authorization": RUN_HEADER_VALUE },
                "tools": ["echo"],
            }])
        }

        async fn mcp_requests(&self) -> Vec<wiremock::Request> {
            self.mcp
                .received_requests()
                .await
                .expect("the stand-in records requests")
        }

        pub(super) async fn model_requests(&self) -> Vec<Value> {
            self.model
                .received_requests()
                .await
                .expect("the stand-in records requests")
                .iter()
                .map(|request| serde_json::from_slice(&request.body).expect("a JSON request"))
                .collect()
        }

        /// The JSON-RPC requests the MCP stand-in got with the given method.
        pub(super) async fn mcp_calls(&self, method: &str) -> Vec<wiremock::Request> {
            self.mcp_requests()
                .await
                .into_iter()
                .filter(|request| {
                    serde_json::from_slice::<Value>(&request.body)
                        .is_ok_and(|message| message["method"] == method)
                })
                .collect()
        }

        /// Waits until the MCP stand-in gets a request the given check
        /// accepts.
        async fn until_mcp_gets(&self, what: &str, check: impl Fn(&wiremock::Request) -> bool) {
            tokio::time::timeout(PATIENCE, async {
                while !self.mcp_requests().await.iter().any(&check) {
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
            })
            .await
            .unwrap_or_else(|_| panic!("the MCP stand-in gets {what}, in time"));
        }

        async fn until_closed(&self) {
            self.until_mcp_gets("its session's close", |request| {
                request.method.as_str() == "DELETE"
            })
            .await;
        }

        async fn until_tools_listed(&self) {
            self.until_mcp_gets("a tools/list", |request| {
                serde_json::from_slice::<Value>(&request.body)
                    .is_ok_and(|message| message["method"] == "tools/list")
            })
            .await;
        }
    }

    /// The names of the tools a model request offers.
    fn offered_tools(request: &Value) -> Vec<String> {
        request["tools"]
            .as_array()
            .map(|tools| {
                tools
                    .iter()
                    .filter_map(|tool| tool["function"]["name"].as_str().map(str::to_owned))
                    .collect()
            })
            .unwrap_or_default()
    }

    /// The `mcp_servers` of every `Accepted` in the given session's journal.
    async fn journaled_mcp_servers(
        stores: &Stores,
        session: &str,
    ) -> Vec<Vec<aura_events::mcp_servers::McpServerOfRun>> {
        stores
            .journals
            .read(&session_id(session), seq(1), seq(u64::MAX), usize::MAX)
            .await
            .expect("the journal store reads")
            .into_iter()
            .filter_map(|entry| match entry {
                JournalEntry::Event(event) => match &event.payload {
                    SessionEventPayload::Lifecycle(LifecycleEvent::Accepted {
                        mcp_servers,
                        ..
                    }) => Some(mcp_servers.clone()),
                    _ => None,
                },
                JournalEntry::Undecodable { .. } => None,
            })
            .collect()
    }

    /// The statuses of the MCP servers every run in the given session's
    /// journal reported, in order.
    async fn journaled_mcp_statuses(
        stores: &Stores,
        session: &str,
    ) -> Vec<aura_events::McpServerStatus> {
        stores
            .journals
            .read(&session_id(session), seq(1), seq(u64::MAX), usize::MAX)
            .await
            .expect("the journal store reads")
            .into_iter()
            .filter_map(|entry| match entry {
                JournalEntry::Event(event) => match &event.payload {
                    SessionEventPayload::Agent(aura_events::agent::AgentEvent {
                        payload: AgentEventPayload::McpStatus { servers },
                        ..
                    }) => Some(servers.clone()),
                    _ => None,
                },
                JournalEntry::Undecodable { .. } => None,
            })
            .flatten()
            .collect()
    }

    /// A second MCP stand-in, on a port of its own, and the URL of its
    /// `/mcp`.
    async fn mcp_stand_in_elsewhere() -> (MockServer, String) {
        let elsewhere = MockServer::start().await;
        Mock::given(any())
            .respond_with(McpStandIn)
            .mount(&elsewhere)
            .await;
        let url = format!("{}/mcp", elsewhere.uri());
        (elsewhere, url)
    }

    /// Makes the MCP stand-in answer every request to its `/mcp` with a
    /// `307` to the given location.
    async fn redirect_mcp_path_to(stand_ins: &StandIns, location: &str) {
        Mock::given(wiremock::matchers::path("/mcp"))
            .respond_with(RedirectingMcpStandIn {
                location: location.to_owned(),
            })
            .with_priority(1)
            .mount(&stand_ins.mcp)
            .await;
    }

    /// An allowed server that redirects to another origin is not followed
    /// there, even when the redirect carries a whole MCP answer: the other
    /// origin gets no request, and the run's MCP status shows the server
    /// failed.
    #[tokio::test]
    async fn a_redirect_to_another_origin_is_not_followed() {
        let stand_ins = StandIns::start().await;
        let (elsewhere, elsewhere_url) = mcp_stand_in_elsewhere().await;
        redirect_mcp_path_to(&stand_ins, &elsewhere_url).await;
        let stores = Stores::new();
        let state = state_with(stand_ins.allowing_config(), &stores);
        let summary = accepted_summary(
            post_start(
                &state,
                &json!({ "messages": prompt(), "mcp_servers": stand_ins.tickets() }),
            )
            .await,
        )
        .await;
        ended(&state, run_in(&summary)).await;

        assert!(
            elsewhere
                .received_requests()
                .await
                .expect("the stand-in records requests")
                .is_empty(),
            "the other origin is never dialled"
        );
        let statuses = journaled_mcp_statuses(&stores, &session_in(&summary)).await;
        let [tickets] = statuses.as_slice() else {
            panic!("the run reports one server: {statuses:?}");
        };
        assert_eq!(tickets.server_name, "tickets");
        assert_eq!(tickets.status, "failed", "{tickets:?}");
        assert_eq!(tickets.tools_count, 0);
    }

    /// An allowed server that redirects within its own origin, `/mcp` to
    /// `/mcp/`, is followed, and its tools are listed and offered.
    #[tokio::test]
    async fn a_redirect_within_the_servers_origin_is_followed() {
        let stand_ins = StandIns::start().await;
        redirect_mcp_path_to(&stand_ins, "/mcp/").await;
        let stores = Stores::new();
        let state = state_with(stand_ins.allowing_config(), &stores);
        let summary = accepted_summary(
            post_start(
                &state,
                &json!({ "messages": prompt(), "mcp_servers": stand_ins.tickets() }),
            )
            .await,
        )
        .await;
        assert_eq!(
            status_of(&state, run_in(&summary)).await,
            RunStatus::Finished
        );

        let listed = stand_ins.mcp_calls("tools/list").await;
        assert!(
            listed.iter().any(|request| request.url.path() == "/mcp/"),
            "the tools are listed at the redirect's location"
        );
        assert_eq!(
            offered_tools(&stand_ins.model_requests().await[0]),
            ["echo"]
        );
        let statuses = journaled_mcp_statuses(&stores, &session_in(&summary)).await;
        assert_eq!(statuses.len(), 1, "{statuses:?}");
        assert_eq!(statuses[0].status, "connected", "{statuses:?}");
    }

    /// The agent's own configured server follows a redirect to another
    /// origin, as its config's client always has: the origin-only rule is
    /// a start's servers' alone.
    #[tokio::test]
    async fn an_agents_own_server_follows_a_redirect_to_another_origin() {
        let stand_ins = StandIns::start().await;
        let (elsewhere, elsewhere_url) = mcp_stand_in_elsewhere().await;
        redirect_mcp_path_to(&stand_ins, &elsewhere_url).await;
        let mut with_own_server = stand_ins.config("");
        with_own_server.mcp = Some(aura_config::McpConfig {
            servers: [(
                "own".to_owned(),
                aura_config::McpServerConfig::HttpStreamable {
                    url: stand_ins.mcp_url(),
                    headers: HashMap::new(),
                    description: None,
                    headers_from_request: HashMap::new(),
                    scratchpad: aura_config::ScratchpadRules::default(),
                    user_agent: None,
                },
            )]
            .into(),
            ..aura_config::McpConfig::default()
        });
        let stores = Stores::new();
        let state = state_with(with_own_server, &stores);
        let summary =
            accepted_summary(post_start(&state, &json!({ "messages": prompt() })).await).await;
        ended(&state, run_in(&summary)).await;

        let elsewhere_requests = elsewhere
            .received_requests()
            .await
            .expect("the stand-in records requests");
        assert!(
            elsewhere_requests.iter().any(|request| {
                serde_json::from_slice::<Value>(&request.body)
                    .is_ok_and(|message| message["method"] == "initialize")
            }),
            "the redirect is followed to the other origin"
        );
        let statuses = journaled_mcp_statuses(&stores, &session_in(&summary)).await;
        assert_eq!(statuses.len(), 1, "{statuses:?}");
        assert_eq!(statuses[0].status, "connected", "{statuses:?}");
    }

    /// A server whose `headers` repeat a name exactly is a 400 that starts
    /// and dials nothing, as one repeating it in another case is. A JSON
    /// value cannot hold the repeat, so the body is sent as text.
    #[tokio::test]
    async fn a_header_named_twice_exactly_is_400_and_dials_nothing() {
        let stand_ins = StandIns::start().await;
        let state = state_with(stand_ins.allowing_config(), &Stores::new());
        let body = format!(
            r#"{{"messages":[{{"role":"user","content":"q"}}],"mcp_servers":[{{"name":"tickets","url":"{url}","headers":{{"x-key":"first","x-key":"second"}}}}]}}"#,
            url = stand_ins.mcp_url()
        );
        let (status, message, kind) =
            refusal(post_start_with(&state, Some("application/json"), &body).await).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{message}");
        assert_eq!(kind, "invalid_request_error", "{message}");
        assert!(message.contains("more than once"), "{message}");
        assert!(!message.contains("first"), "{message}");
        assert!(!message.contains("second"), "{message}");

        tokio::time::sleep(Duration::from_millis(200)).await;
        assert!(stand_ins.mcp_requests().await.is_empty());
        assert!(stand_ins.model_requests().await.is_empty());
        assert!(
            state
                .runtime
                .list(&RunFilter::default())
                .await
                .expect("the run store lists runs")
                .is_empty()
        );
    }

    /// Everything the given session's journal holds, as JSON text.
    async fn journal_text(stores: &Stores, session: &str) -> String {
        stores
            .journals
            .read(&session_id(session), seq(1), seq(u64::MAX), usize::MAX)
            .await
            .expect("the journal store reads")
            .into_iter()
            .map(|entry| match entry {
                JournalEntry::Event(event) => {
                    serde_json::to_string(&event).expect("an event serializes")
                }
                JournalEntry::Undecodable { .. } => panic!("the journal decodes"),
            })
            .collect()
    }

    /// A state over the given config whose runtime builds its agents as the
    /// server's does and keeps its runs and journals in the given stores.
    pub(super) fn state_with(config: aura_config::Config, stores: &Stores) -> Arc<AppState> {
        let mut state = AppState::for_tests(vec![config]);
        let preparer = aura::runtime::RigBuilderPreparer::new(
            Arc::clone(&state.configs),
            state.pending_approvals.clone(),
        );
        state.runtime = Arc::new(AgentRuntime::new(preparer, stores.for_runtime()));
        Arc::new(state)
    }

    async fn status_of(state: &Arc<AppState>, run: RunId) -> RunStatus {
        ended(state, run).await.run().status
    }

    /// An allowed server lists its tools, the run's model is offered the
    /// ones the start named, one is called with the start's headers, and
    /// the run finishes.
    #[tokio::test]
    async fn an_allowed_server_lists_its_tools_and_has_one_called() {
        let stand_ins = StandIns::start().await;
        let stores = Stores::new();
        let state = state_with(stand_ins.allowing_config(), &stores);
        let summary = accepted_summary(
            post_start(
                &state,
                &json!({ "messages": prompt(), "mcp_servers": stand_ins.tickets() }),
            )
            .await,
        )
        .await;
        let run = run_in(&summary);
        assert_eq!(status_of(&state, run).await, RunStatus::Finished);

        let model_requests = stand_ins.model_requests().await;
        assert_eq!(offered_tools(&model_requests[0]), ["echo"]);
        let calls = stand_ins.mcp_calls("tools/call").await;
        assert_eq!(calls.len(), 1);
        let call: Value = serde_json::from_slice(&calls[0].body).expect("JSON-RPC");
        assert_eq!(call["params"]["name"], "echo");
        assert_eq!(
            calls[0]
                .headers
                .get("authorization")
                .map(|value| value.to_str().expect("text")),
            Some(RUN_HEADER_VALUE)
        );
        assert!(
            model_requests[1].to_string().contains("echoed"),
            "the tool's result reaches the model"
        );
    }

    /// A start whose server's URL matches no pattern of the allowlist is a
    /// 400 that starts nothing and dials nothing, and names the URL's origin
    /// without its query, and so is a server named as one of the agent's
    /// own.
    #[tokio::test]
    async fn a_server_outside_the_allowlist_is_400_before_any_connection() {
        let stand_ins = StandIns::start().await;
        let elsewhere = MockServer::start().await;
        let stores = Stores::new();
        let state = state_with(stand_ins.allowing_config(), &stores);
        let outside = json!([{
            "name": "tickets",
            "url": format!("{}/mcp?key=in-the-query", elsewhere.uri()),
        }]);
        let https_instead = json!([{
            "name": "tickets",
            "url": stand_ins.mcp_url().replace("http://", "https://"),
        }]);
        for (servers, why) in [
            (outside, "matches no pattern"),
            (https_instead, "matches no pattern"),
        ] {
            let response = post_start(
                &state,
                &json!({ "messages": prompt(), "mcp_servers": servers }),
            )
            .await;
            let (status, message, kind) = refusal(response).await;
            assert_eq!(status, StatusCode::BAD_REQUEST, "{message}");
            assert_eq!(kind, "invalid_request_error", "{message}");
            assert!(message.contains(why), "{message}");
            assert!(!message.contains("in-the-query"), "{message}");
        }

        let mut with_own_server = stand_ins.allowing_config();
        with_own_server.mcp = Some(aura_config::McpConfig {
            servers: [(
                "tickets".to_owned(),
                aura_config::McpServerConfig::HttpStreamable {
                    url: format!("{}/mcp", elsewhere.uri()),
                    headers: HashMap::new(),
                    description: None,
                    headers_from_request: HashMap::new(),
                    scratchpad: aura_config::ScratchpadRules::default(),
                    user_agent: None,
                },
            )]
            .into(),
            ..aura_config::McpConfig::default()
        });
        let own_state = state_with(with_own_server, &Stores::new());
        let (status, message, _) = refusal(
            post_start(
                &own_state,
                &json!({ "messages": prompt(), "mcp_servers": stand_ins.tickets() }),
            )
            .await,
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{message}");
        assert!(message.contains("has its own MCP server"), "{message}");

        tokio::time::sleep(Duration::from_millis(200)).await;
        assert!(stand_ins.mcp_requests().await.is_empty());
        assert!(
            elsewhere
                .received_requests()
                .await
                .expect("the stand-in records requests")
                .is_empty()
        );
        assert!(stand_ins.model_requests().await.is_empty());
        for state in [&state, &own_state] {
            assert!(
                state
                    .runtime
                    .list(&RunFilter::default())
                    .await
                    .expect("the run store lists runs")
                    .is_empty()
            );
        }
    }

    /// With no allowlist, a start naming a server is a 400 that dials
    /// nothing, and a start naming none runs as it does without the field.
    #[tokio::test]
    async fn with_no_allowlist_a_start_naming_a_server_is_400_and_dials_nothing() {
        let stand_ins = StandIns::start().await;
        let state = state_with(stand_ins.config(""), &Stores::new());
        let (status, message, kind) = refusal(
            post_start(
                &state,
                &json!({ "messages": prompt(), "mcp_servers": stand_ins.tickets() }),
            )
            .await,
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{message}");
        assert_eq!(kind, "invalid_request_error", "{message}");
        assert!(message.contains("mcp_server_allowlist"), "{message}");
        tokio::time::sleep(Duration::from_millis(200)).await;
        assert!(stand_ins.mcp_requests().await.is_empty());
        assert!(stand_ins.model_requests().await.is_empty());

        let summary = accepted_summary(
            post_start(&state, &json!({ "messages": prompt(), "mcp_servers": [] })).await,
        )
        .await;
        ended(&state, run_in(&summary)).await;
        assert!(stand_ins.mcp_requests().await.is_empty());
    }

    /// A malformed server is a 400 as the body is read, naming the field.
    #[tokio::test]
    async fn a_malformed_server_is_400_as_the_body_is_read() {
        let stand_ins = StandIns::start().await;
        let state = state_with(stand_ins.allowing_config(), &Stores::new());
        let nine: Vec<_> = (0..9)
            .map(|n| json!({ "name": format!("s{n}"), "url": stand_ins.mcp_url() }))
            .collect();
        for (servers, why) in [
            (
                json!([{ "name": "a:b", "url": stand_ins.mcp_url() }]),
                "mcp_servers",
            ),
            (json!([{ "name": "a", "url": "not a url" }]), "is not a URL"),
            (
                json!([
                    { "name": "a", "url": stand_ins.mcp_url() },
                    { "name": "a", "url": stand_ins.mcp_url() },
                ]),
                "more than once",
            ),
            (json!(nine), "at most 8"),
        ] {
            let (status, message, kind) = refusal(
                post_start(
                    &state,
                    &json!({ "messages": prompt(), "mcp_servers": servers }),
                )
                .await,
            )
            .await;
            assert_eq!(status, StatusCode::BAD_REQUEST, "{message}");
            assert_eq!(kind, "invalid_request_error", "{message}");
            assert!(message.contains(why), "{message}");
        }
        tokio::time::sleep(Duration::from_millis(200)).await;
        assert!(stand_ins.mcp_requests().await.is_empty());
    }

    /// Starts a run over the MCP stand-in with the given prompt and extra
    /// body fields, and returns the state and the run.
    async fn run_over(stand_ins: &StandIns, text: &str, extra: Value) -> (Arc<AppState>, RunId) {
        let state = state_with(stand_ins.allowing_config(), &Stores::new());
        let mut body = json!({
            "messages": [{ "role": "user", "content": text }],
            "mcp_servers": stand_ins.tickets(),
        });
        body.as_object_mut()
            .expect("an object")
            .extend(extra.as_object().expect("an object").clone());
        let summary = accepted_summary(post_start(&state, &body).await).await;
        (state, run_in(&summary))
    }

    #[tokio::test]
    async fn the_connection_closes_when_the_run_finishes() {
        let stand_ins = StandIns::start().await;
        let (state, run) = run_over(&stand_ins, "q", json!({})).await;
        assert_eq!(status_of(&state, run).await, RunStatus::Finished);
        stand_ins.until_closed().await;
    }

    #[tokio::test]
    async fn the_connection_closes_when_the_run_fails() {
        let stand_ins = StandIns::start().await;
        let (state, run) = run_over(&stand_ins, "fail", json!({})).await;
        assert_eq!(status_of(&state, run).await, RunStatus::Failed);
        stand_ins.until_closed().await;
    }

    #[tokio::test]
    async fn the_connection_closes_when_the_run_is_cancelled() {
        let stand_ins = StandIns::start().await;
        let (state, run) = run_over(&stand_ins, "slow", json!({})).await;
        stand_ins.until_tools_listed().await;
        assert_eq!(cancel(&state, run).await.status(), StatusCode::ACCEPTED);
        assert_eq!(status_of(&state, run).await, RunStatus::Cancelled);
        stand_ins.until_closed().await;
    }

    #[tokio::test]
    async fn the_connection_closes_when_the_run_reaches_its_deadline() {
        let stand_ins = StandIns::start().await;
        let (state, run) = run_over(&stand_ins, "slow", json!({ "timeout_secs": 1 })).await;
        assert_eq!(status_of(&state, run).await, RunStatus::Cancelled);
        stand_ins.until_closed().await;
    }

    /// The run's `Accepted` in the journal store holds each server's name,
    /// URL and tools, which are what the run connected and offered, and no
    /// journal entry or event a client reads holds a header's value.
    #[tokio::test]
    async fn the_servers_are_journaled_on_the_accepted_without_their_headers() {
        let stand_ins = StandIns::start().await;
        let stores = Stores::new();
        let state = state_with(stand_ins.allowing_config(), &stores);
        let summary = accepted_summary(
            post_start(
                &state,
                &json!({ "messages": prompt(), "mcp_servers": stand_ins.tickets() }),
            )
            .await,
        )
        .await;
        let run = run_in(&summary);
        let session = session_in(&summary);
        assert_eq!(status_of(&state, run).await, RunStatus::Finished);

        let journaled = journaled_mcp_servers(&stores, &session).await;
        assert_eq!(journaled.len(), 1);
        let [server] = journaled[0].as_slice() else {
            panic!("the accepted holds one server: {journaled:?}");
        };
        assert_eq!(server.name.as_str(), "tickets");
        assert_eq!(server.url, stand_ins.mcp_url());
        assert_eq!(server.tools, [aura_events::ToolName::from("echo")]);

        let connected = stand_ins.mcp_calls("initialize").await;
        assert_eq!(connected.len(), 1);
        assert!(server.url.ends_with(connected[0].url.path()));
        let offered = offered_tools(&stand_ins.model_requests().await[0]);
        let journaled_tools: Vec<_> = server.tools.iter().map(|tool| tool.to_string()).collect();
        assert_eq!(offered, journaled_tools);

        let journal = journal_text(&stores, &session).await;
        assert!(journal.contains(&server.url), "{journal}");
        assert!(!journal.contains(RUN_HEADER_VALUE), "{journal}");
        assert!(
            !journal.to_ascii_lowercase().contains("authorization"),
            "{journal}"
        );
        let events = body_text(get(&state, &format!("/aura/runs/{run}/events")).await).await;
        assert!(events.contains(&server.url), "{events}");
        assert!(!events.contains(RUN_HEADER_VALUE), "{events}");
        let read = json_body(get(&state, &format!("/aura/runs/{run}")).await).await;
        assert!(!read.to_string().contains(RUN_HEADER_VALUE), "{read}");
    }

    /// A run queued behind another reads its servers back from its
    /// `Accepted` and its headers from memory when it starts, and connects
    /// them then, not while it waits.
    #[tokio::test]
    async fn a_queued_run_gets_its_servers_and_headers_when_it_starts() {
        let stand_ins = StandIns::start().await;
        let stores = Stores::new();
        let state = state_with(stand_ins.allowing_config(), &stores);
        let first = accepted_summary(
            post_start(
                &state,
                &json!({
                    "messages": [{ "role": "user", "content": "slow" }],
                    "session_id": "queued-servers",
                }),
            )
            .await,
        )
        .await;
        let queued = accepted_summary(
            post_start(
                &state,
                &json!({
                    "messages": prompt(),
                    "session_id": "queued-servers",
                    "when_busy": "queue",
                    "mcp_servers": stand_ins.tickets(),
                }),
            )
            .await,
        )
        .await;
        assert_eq!(queued["status"], "queued", "{queued}");
        tokio::time::sleep(Duration::from_millis(200)).await;
        assert!(
            stand_ins.mcp_requests().await.is_empty(),
            "a queued run connects nothing while it waits"
        );

        assert_eq!(status_of(&state, run_in(&first)).await, RunStatus::Finished);
        assert_eq!(
            status_of(&state, run_in(&queued)).await,
            RunStatus::Finished
        );
        let calls = stand_ins.mcp_calls("tools/call").await;
        assert_eq!(calls.len(), 1);
        assert_eq!(
            calls[0]
                .headers
                .get("authorization")
                .map(|value| value.to_str().expect("text")),
            Some(RUN_HEADER_VALUE)
        );
        let journaled = journaled_mcp_servers(&stores, &session_in(&queued)).await;
        assert_eq!(journaled.len(), 2);
        assert!(journaled[0].is_empty());
        assert_eq!(journaled[1][0].url, stand_ins.mcp_url());
        stand_ins.until_closed().await;
    }
}

mod run_client_tools {
    use wiremock::{Mock, MockServer, Respond, ResponseTemplate, matchers::any};

    use super::*;

    /// A model that streams OpenAI chat completion chunks. A request that
    /// holds a tool's result is answered with text, a prompt holding `slow`
    /// is answered with text after a second, and any other is answered with
    /// a call to the client tool `lookup`.
    struct ModelStandIn;

    impl ModelStandIn {
        fn stream(chunks: &[Value]) -> ResponseTemplate {
            let mut body: String = chunks
                .iter()
                .map(|delta| {
                    let chunk = json!({
                        "id": "c1",
                        "object": "chat.completion.chunk",
                        "created": 0,
                        "model": "gpt-4o-mini",
                        "choices": [delta],
                    });
                    format!("data: {chunk}\n\n")
                })
                .collect();
            body.push_str("data: [DONE]\n\n");
            ResponseTemplate::new(200).set_body_raw(body, "text/event-stream")
        }

        fn text(answer: &str) -> ResponseTemplate {
            Self::stream(&[
                json!({ "index": 0, "delta": { "role": "assistant", "content": answer }, "finish_reason": null }),
                json!({ "index": 0, "delta": {}, "finish_reason": "stop" }),
            ])
        }
    }

    impl Respond for ModelStandIn {
        fn respond(&self, request: &wiremock::Request) -> ResponseTemplate {
            let body: Value = serde_json::from_slice(&request.body).expect("a JSON request");
            let messages = body["messages"]
                .as_array()
                .expect("the request has messages");
            if messages.iter().any(|message| message["role"] == "tool") {
                return Self::text("done");
            }
            let last = messages.last().expect("the request has messages");
            if last.to_string().contains("slow") {
                return Self::text("slowly").set_delay(Duration::from_secs(1));
            }
            Self::stream(&[
                json!({
                    "index": 0,
                    "delta": {
                        "role": "assistant",
                        "tool_calls": [{
                            "index": 0,
                            "id": "call_1",
                            "type": "function",
                            "function": { "name": "lookup", "arguments": "{\"q\":\"x\"}" },
                        }],
                    },
                    "finish_reason": null,
                }),
                json!({ "index": 0, "delta": {}, "finish_reason": "tool_calls" }),
            ])
        }
    }

    async fn model_stand_in() -> MockServer {
        let model = MockServer::start().await;
        Mock::given(any())
            .respond_with(ModelStandIn)
            .mount(&model)
            .await;
        model
    }

    /// The config of an agent whose model is the given stand-in, with the
    /// given lines added to `[agent]`.
    fn config_against(model: &MockServer, agent_lines: &str) -> aura_config::Config {
        aura_config::load_config_from_str(&format!(
            r#"
[agent]
name = "{AGENT}"
system_prompt = "You answer."
{agent_lines}

[agent.llm]
provider = "openai"
api_key = "test-key"
model = "gpt-4o-mini"
base_url = "{uri}/v1"
"#,
            uri = model.uri()
        ))
        .expect("the config loads")
    }

    fn taking_config(model: &MockServer) -> aura_config::Config {
        config_against(model, "enable_client_tools = true")
    }

    /// A state over the given config whose runtime builds its agents as the
    /// server's does and keeps its runs and journals in the given stores.
    fn state_with(config: aura_config::Config, stores: &Stores) -> Arc<AppState> {
        let mut state = AppState::for_tests(vec![config]);
        let preparer = aura::runtime::RigBuilderPreparer::new(
            Arc::clone(&state.configs),
            state.pending_approvals.clone(),
        );
        state.runtime = Arc::new(AgentRuntime::new(preparer, stores.for_runtime()));
        Arc::new(state)
    }

    fn tool(name: &str) -> Value {
        json!({
            "type": "function",
            "function": {
                "name": name,
                "description": format!("The {name} tool."),
                "parameters": { "type": "object", "properties": { "q": { "type": "string" } } },
            },
        })
    }

    async fn model_requests(model: &MockServer) -> Vec<Value> {
        model
            .received_requests()
            .await
            .expect("the stand-in records requests")
            .iter()
            .map(|request| serde_json::from_slice(&request.body).expect("a JSON request"))
            .collect()
    }

    /// The names of the tools a model request offers.
    fn offered_tools(request: &Value) -> Vec<String> {
        request["tools"]
            .as_array()
            .map(|tools| {
                tools
                    .iter()
                    .filter_map(|tool| tool["function"]["name"].as_str().map(str::to_owned))
                    .collect()
            })
            .unwrap_or_default()
    }

    /// Every event in the given session's journal.
    async fn journal(stores: &Stores, session: &str) -> Vec<Arc<aura_events::run::SessionEvent>> {
        stores
            .journals
            .read(&session_id(session), seq(1), seq(u64::MAX), usize::MAX)
            .await
            .expect("the journal store reads")
            .into_iter()
            .map(|entry| match entry {
                JournalEntry::Event(event) => event,
                JournalEntry::Undecodable { .. } => panic!("the journal decodes"),
            })
            .collect()
    }

    /// The given run's `Accepted` in the given journal.
    fn accepted_of(journal: &[Arc<aura_events::run::SessionEvent>], run: RunId) -> &LifecycleEvent {
        journal
            .iter()
            .filter(|event| event.run_id == Some(run))
            .find_map(|event| match &event.payload {
                SessionEventPayload::Lifecycle(accepted @ LifecycleEvent::Accepted { .. }) => {
                    Some(accepted)
                }
                _ => None,
            })
            .expect("the run has an `Accepted`")
    }

    /// The names of the client tools the given run's `Accepted` holds.
    fn journaled_client_tools(
        journal: &[Arc<aura_events::run::SessionEvent>],
        run: RunId,
    ) -> Vec<String> {
        match accepted_of(journal, run) {
            LifecycleEvent::Accepted { client_tools, .. } => {
                client_tools.iter().map(|tool| tool.name.clone()).collect()
            }
            _ => unreachable!(),
        }
    }

    /// A run that calls a client tool ends `Finished`, with the call and its
    /// arguments on its events and nothing run on the server, and the next
    /// run on the session, with the call and its result in its history,
    /// goes on to answer. The prompt of a start that ends with the tool's
    /// result is the last user message, with its author.
    #[tokio::test]
    async fn a_run_that_calls_a_client_tool_finishes_and_the_next_run_takes_the_result() {
        let model = model_stand_in().await;
        let stores = Stores::new();
        let state = state_with(taking_config(&model), &stores);
        let user_message = json!({ "role": "user", "content": "q", "name": "ana" });
        let first = accepted_summary(
            post_start(
                &state,
                &json!({
                    "messages": [user_message],
                    "session_id": "client-tools",
                    "client_tools": [tool("lookup")],
                }),
            )
            .await,
        )
        .await;
        let first_run = run_in(&first);
        assert_eq!(
            ended(&state, first_run).await.run().status,
            RunStatus::Finished
        );
        let session = session_in(&first);
        let journal_after_first = journal(&stores, &session).await;
        let requested: Vec<_> = journal_after_first
            .iter()
            .filter_map(|event| match &event.payload {
                SessionEventPayload::Agent(aura_events::agent::AgentEvent {
                    payload:
                        AgentEventPayload::ToolRequested {
                            tool_call_id,
                            tool_name,
                            arguments,
                            ..
                        },
                    ..
                }) => Some((
                    tool_call_id.to_string(),
                    tool_name.to_string(),
                    arguments.clone(),
                )),
                _ => None,
            })
            .collect();
        assert_eq!(
            requested,
            [(
                "call_1".to_owned(),
                "lookup".to_owned(),
                json!({ "q": "x" })
            )]
        );
        assert!(matches!(
            journal_after_first.last().map(|event| &event.payload),
            Some(SessionEventPayload::Lifecycle(
                LifecycleEvent::Finished { .. }
            ))
        ));
        let events = body_text(get(&state, &format!("/aura/runs/{first_run}/events")).await).await;
        assert!(events.contains(r#""tool_name":"lookup""#), "{events}");
        let requests = model_requests(&model).await;
        assert_eq!(requests.len(), 1, "the run stops at the client tool's call");
        assert_eq!(offered_tools(&requests[0]), ["lookup"]);

        let second = accepted_summary(
            post_start(
                &state,
                &json!({
                    "messages": [
                        user_message,
                        {
                            "role": "assistant",
                            "content": null,
                            "tool_calls": [{
                                "id": "call_1",
                                "type": "function",
                                "function": { "name": "lookup", "arguments": "{\"q\":\"x\"}" },
                            }],
                        },
                        { "role": "tool", "tool_call_id": "call_1", "name": "lookup", "content": "42" },
                    ],
                    "session_id": "client-tools",
                    "client_tools": [tool("lookup")],
                }),
            )
            .await,
        )
        .await;
        let second_run = run_in(&second);
        assert_eq!(session_in(&second), session);
        assert_eq!(
            ended(&state, second_run).await.run().status,
            RunStatus::Finished
        );
        let requests = model_requests(&model).await;
        assert_eq!(requests.len(), 2, "the second run answers without a call");
        let sent = requests[1]["messages"].to_string();
        assert!(sent.contains(r#""id":"call_1""#), "{sent}");
        assert!(sent.contains(r#""tool_call_id":"call_1""#), "{sent}");
        assert!(sent.contains("42"), "{sent}");
        let journal_after_second = journal(&stores, &session).await;
        let answer: String = journal_after_second
            .iter()
            .filter(|event| event.run_id == Some(second_run))
            .filter_map(|event| match &event.payload {
                SessionEventPayload::Agent(aura_events::agent::AgentEvent {
                    payload: AgentEventPayload::TextDelta { content },
                    ..
                }) => Some(content.as_str()),
                _ => None,
            })
            .collect();
        assert_eq!(answer, "done");
        match accepted_of(&journal_after_second, second_run) {
            LifecycleEvent::Accepted {
                prompt,
                prompt_author,
                history,
                ..
            } => {
                assert_eq!(prompt, "q");
                assert_eq!(
                    prompt_author.as_ref().map(|author| author.as_str()),
                    Some("ana")
                );
                assert_eq!(history.len(), 2, "the call and its result: {history:?}");
            }
            _ => unreachable!(),
        }
    }

    /// The client tools a start offers are journaled on its run's
    /// `Accepted`, and a start that offers none journals none.
    #[tokio::test]
    async fn the_client_tools_are_journaled_on_the_accepted() {
        let model = model_stand_in().await;
        let stores = Stores::new();
        let state = state_with(taking_config(&model), &stores);
        let with = accepted_summary(
            post_start(
                &state,
                &json!({ "messages": prompt(), "client_tools": [tool("lookup")] }),
            )
            .await,
        )
        .await;
        ended(&state, run_in(&with)).await;
        let without = accepted_summary(
            post_start(
                &state,
                &json!({ "messages": [{ "role": "user", "content": "slow" }] }),
            )
            .await,
        )
        .await;
        ended(&state, run_in(&without)).await;

        let journaled = journal(&stores, &session_in(&with)).await;
        assert_eq!(
            journaled_client_tools(&journaled, run_in(&with)),
            ["lookup"]
        );
        match accepted_of(&journaled, run_in(&with)) {
            LifecycleEvent::Accepted { client_tools, .. } => {
                assert_eq!(client_tools[0].description, "The lookup tool.");
                assert_eq!(
                    client_tools[0].parameters,
                    json!({ "type": "object", "properties": { "q": { "type": "string" } } })
                );
            }
            _ => unreachable!(),
        }
        let journaled = journal(&stores, &session_in(&without)).await;
        assert!(journaled_client_tools(&journaled, run_in(&without)).is_empty());
    }

    /// A run queued behind another reads its client tools back from its
    /// `Accepted` when it starts, and its model is offered them.
    #[tokio::test]
    async fn a_queued_run_gets_its_client_tools_when_it_starts() {
        let model = model_stand_in().await;
        let stores = Stores::new();
        let state = state_with(taking_config(&model), &stores);
        let first = accepted_summary(
            post_start(
                &state,
                &json!({
                    "messages": [{ "role": "user", "content": "slow" }],
                    "session_id": "queued-client-tools",
                }),
            )
            .await,
        )
        .await;
        let queued = accepted_summary(
            post_start(
                &state,
                &json!({
                    "messages": prompt(),
                    "session_id": "queued-client-tools",
                    "when_busy": "queue",
                    "client_tools": [tool("lookup")],
                }),
            )
            .await,
        )
        .await;
        assert_eq!(queued["status"], "queued", "{queued}");

        assert_eq!(
            ended(&state, run_in(&first)).await.run().status,
            RunStatus::Finished
        );
        assert_eq!(
            ended(&state, run_in(&queued)).await.run().status,
            RunStatus::Finished
        );
        let requests = model_requests(&model).await;
        assert_eq!(requests.len(), 2);
        assert!(offered_tools(&requests[0]).is_empty());
        assert_eq!(offered_tools(&requests[1]), ["lookup"]);
        let journaled = journal(&stores, &session_in(&queued)).await;
        assert!(journaled_client_tools(&journaled, run_in(&first)).is_empty());
        assert_eq!(
            journaled_client_tools(&journaled, run_in(&queued)),
            ["lookup"]
        );
    }

    /// The agent's `client_tool_filter` picks which of the offered tools its
    /// model sees, as it does for chat completions.
    #[tokio::test]
    async fn the_agents_client_tool_filter_picks_the_tools_offered_to_the_model() {
        let model = model_stand_in().await;
        let state = state_with(
            config_against(
                &model,
                "enable_client_tools = true\nclient_tool_filter = [\"look*\"]",
            ),
            &Stores::new(),
        );
        let summary = accepted_summary(
            post_start(
                &state,
                &json!({ "messages": prompt(), "client_tools": [tool("lookup"), tool("Shell")] }),
            )
            .await,
        )
        .await;
        ended(&state, run_in(&summary)).await;
        assert_eq!(offered_tools(&model_requests(&model).await[0]), ["lookup"]);
    }

    /// An agent whose config does not set `enable_client_tools` refuses a
    /// start that offers client tools with a 400 `client_tools_not_taken`
    /// that starts nothing, and an empty list offers none.
    #[tokio::test]
    async fn an_agent_that_takes_no_client_tools_refuses_them_and_starts_nothing() {
        let model = model_stand_in().await;
        let state = state_with(config_against(&model, ""), &Stores::new());
        let (status, message, kind) = refusal(
            post_start(
                &state,
                &json!({
                    "messages": prompt(),
                    "client_tools": [tool("lookup")],
                }),
            )
            .await,
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{message}");
        assert_eq!(kind, "client_tools_not_taken");
        assert!(message.contains("enable_client_tools"), "{message}");
        assert!(
            state
                .runtime
                .list(&RunFilter::default())
                .await
                .expect("the run store lists runs")
                .is_empty()
        );
        tokio::time::sleep(Duration::from_millis(200)).await;
        assert!(model_requests(&model).await.is_empty());

        let summary = accepted_summary(
            post_start(&state, &json!({ "messages": prompt(), "client_tools": [] })).await,
        )
        .await;
        assert_eq!(
            ended(&state, run_in(&summary)).await.run().status,
            RunStatus::Finished
        );
    }

    /// A malformed client tool is a 400 as the body is read, naming what is
    /// wrong, and starts nothing.
    #[tokio::test]
    async fn a_malformed_client_tool_is_400_as_the_body_is_read() {
        let model = model_stand_in().await;
        let state = state_with(taking_config(&model), &Stores::new());
        for (tools, why) in [
            (
                json!([{ "type": "web_search", "function": { "name": "lookup" } }]),
                "`type` is `function`",
            ),
            (
                json!([{ "type": "function", "function": { "name": " " } }]),
                "is blank",
            ),
            (json!([tool("lookup"), tool("lookup")]), "more than once"),
            (
                json!([{ "type": "function", "function": { "name": "lookup", "parameters": "q" } }]),
                "not a JSON object",
            ),
            (json!([{ "type": "function" }]), "client_tools"),
            (json!({ "lookup": {} }), "client_tools"),
        ] {
            let (status, message, kind) = refusal(
                post_start(
                    &state,
                    &json!({ "messages": prompt(), "client_tools": tools }),
                )
                .await,
            )
            .await;
            assert_eq!(status, StatusCode::BAD_REQUEST, "{message}");
            assert_eq!(kind, "invalid_request_error", "{message}");
            assert!(message.contains(why), "{why}: {message}");
        }
        tokio::time::sleep(Duration::from_millis(200)).await;
        assert!(model_requests(&model).await.is_empty());
    }

    /// A `tool` message with no `tool_call_id`, with no `content`, or
    /// answering a call no earlier assistant message makes, is a 400 as the
    /// body is read: no run starts and the session's journal stays empty.
    #[tokio::test]
    async fn a_tool_message_that_answers_no_call_is_400_and_writes_nothing() {
        let model = model_stand_in().await;
        let stores = Stores::new();
        let state = state_with(taking_config(&model), &stores);
        let call = |id: &str| {
            json!({
                "role": "assistant",
                "content": null,
                "tool_calls": [{
                    "id": id,
                    "type": "function",
                    "function": { "name": "lookup", "arguments": "{}" },
                }],
            })
        };
        let user = json!({ "role": "user", "content": "q" });
        for (messages, why) in [
            (
                json!([user, call("call_1"), { "role": "tool", "content": "42" }]),
                "no `tool_call_id`",
            ),
            (
                json!([user, call("call_1"), { "role": "tool", "tool_call_id": "call_1" }]),
                "has no `content`",
            ),
            (
                json!([user, call("call_1"), { "role": "tool", "tool_call_id": "call_2", "content": "42" }]),
                "follows no assistant message",
            ),
            (
                json!([user, { "role": "tool", "tool_call_id": "call_1", "content": "42" }, call("call_1")]),
                "follows no assistant message",
            ),
        ] {
            let (status, message, kind) = refusal(
                post_start(
                    &state,
                    &json!({
                        "messages": messages,
                        "session_id": "bad-tool-exchange",
                        "client_tools": [tool("lookup")],
                    }),
                )
                .await,
            )
            .await;
            assert_eq!(status, StatusCode::BAD_REQUEST, "{message}");
            assert_eq!(kind, "invalid_request_error", "{message}");
            assert!(message.contains(why), "{why}: {message}");
        }
        assert!(
            state
                .runtime
                .list(&RunFilter::default())
                .await
                .expect("the run store lists runs")
                .is_empty()
        );
        let session = SessionId::from_name(session_id("bad-tool-exchange"));
        assert!(journal(&stores, session.as_str()).await.is_empty());
        tokio::time::sleep(Duration::from_millis(200)).await;
        assert!(model_requests(&model).await.is_empty());
    }
}

/// A run started with `POST /aura/runs` on an agent with a `[hitl]` section,
/// with no observer: the approval its gated call asks for is on the run's
/// events, `POST /v1/approvals/{decision_id}` answers it, and the run goes
/// on.
mod run_approvals {
    use axum::routing::post;

    use super::run_mcp_servers::{StandIns, state_with};
    use super::*;

    /// The reason the deny test answers with.
    const DENIAL_REASON: &str = "not on a friday";

    /// The config of an agent whose own MCP server is the stand-in, named
    /// `tickets`, and whose calls to its `echo` tool wait for an approval
    /// answered over HTTP.
    fn config_with_echo_needing_approval(stand_ins: &StandIns) -> aura_config::Config {
        let mut config = stand_ins.config("");
        config.mcp = Some(aura_config::McpConfig {
            servers: [(
                "tickets".to_owned(),
                aura_config::McpServerConfig::HttpStreamable {
                    url: stand_ins.mcp_url(),
                    headers: HashMap::new(),
                    description: None,
                    headers_from_request: HashMap::new(),
                    scratchpad: aura_config::ScratchpadRules::default(),
                    user_agent: None,
                },
            )]
            .into(),
            ..aura_config::McpConfig::default()
        });
        config.hitl = Some(aura_config::HitlConfig {
            require_approval: vec![
                aura_config::GlobPattern::new("tickets:echo").expect("the pattern parses"),
            ],
            route: aura_config::DecisionRouteConfig::Conversational { timeout_secs: 30 },
            park: aura_config::ParkConfig::default(),
        });
        config
    }

    /// `POST /v1/approvals/{decision_id}` with the given body, on the
    /// server's approvals route with no HMAC configured.
    async fn answer(state: &Arc<AppState>, decision_id: &str, body: &Value) -> Response {
        crate::runtime_api::routes()
            .route(
                "/v1/approvals/{decision_id}",
                post(crate::handlers::resolve_approval),
            )
            .layer(axum::extract::Extension(crate::handlers::IngressHmac(None)))
            .with_state(Arc::clone(state))
            .oneshot(
                Request::post(format!("/v1/approvals/{decision_id}"))
                    .header("content-type", "application/json")
                    .body(Body::from(body.to_string()))
                    .expect("a request"),
            )
            .await
            .expect("the router answers")
    }

    /// The agent event of the given type in an events route message.
    fn agent_event<'a>(message: &'a SseMessage, kind: &str) -> Option<&'a Value> {
        let event = message.data.pointer("/payload/event/payload")?;
        (message.data["payload"]["kind"] == "agent" && event["type"] == kind).then_some(event)
    }

    /// Starts a run on the gated agent, reads its events from
    /// `GET /aura/runs/{id}/events` until the approval it waits on, checks
    /// that the run's summary names it, and returns the run, the reader and
    /// the approval's `approval_pending` event.
    async fn run_waiting_on_an_approval(state: &Arc<AppState>) -> (RunId, SseReader, Value) {
        let summary =
            accepted_summary(post_start(state, &json!({ "messages": prompt() })).await).await;
        let run = run_in(&summary);
        // Wait for the ask before reading the run's events, so the reader
        // replays `approval_pending` from the journal rather than catching
        // it live.
        let run_summary = tokio::time::timeout(Duration::from_secs(10), async {
            loop {
                let run_summary = json_body(get(state, &format!("/aura/runs/{run}")).await).await;
                if run_summary["pending_approvals"]
                    .as_array()
                    .is_some_and(|pending| !pending.is_empty())
                {
                    break run_summary;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("the run asks for the approval within 10s");
        let mut reader = SseReader::new(get(state, &format!("/aura/runs/{run}/events")).await);
        let pending = loop {
            let message = reader
                .next()
                .await
                .expect("the run's events go on until the approval");
            if let Some(pending) = agent_event(&message, "approval_pending") {
                break pending.clone();
            }
        };
        assert_eq!(pending["tool_name"], "echo", "{pending}");
        assert_eq!(pending["tool_namespace"], "tickets", "{pending}");
        assert_eq!(pending["arguments"], json!({}), "{pending}");
        assert_eq!(
            pending["origin"]["matched_pattern"], "tickets:echo",
            "{pending}"
        );
        assert_eq!(
            pending["scope"],
            json!({ "kind": "single", "session_id": session_in(&summary) }),
            "{pending}"
        );
        let decision_id = pending["decision_id"]
            .as_str()
            .expect("the pending approval names its decision");
        assert_eq!(
            run_summary["pending_approvals"],
            json!([decision_id]),
            "{run_summary}"
        );
        (run, reader, pending)
    }

    /// The `approval_completed` and `tool_complete` events among the given
    /// messages.
    fn completed_and_tool_result(messages: &[SseMessage]) -> (Value, Value) {
        let completed = messages
            .iter()
            .find_map(|message| agent_event(message, "approval_completed"))
            .expect("the approval's completion is on the run's events")
            .clone();
        let tool_result = messages
            .iter()
            .find_map(|message| agent_event(message, "tool_complete"))
            .expect("the gated call's result is on the run's events")
            .clone();
        (completed, tool_result)
    }

    /// An approval answered allow lets the gated call run, and the run
    /// finishes with the tool's result read by the model.
    #[tokio::test]
    async fn an_approval_answered_allow_runs_the_call_and_the_run_finishes() {
        let stand_ins = StandIns::start().await;
        let state = state_with(
            config_with_echo_needing_approval(&stand_ins),
            &Stores::new(),
        );
        let (run, mut reader, pending) = run_waiting_on_an_approval(&state).await;
        assert!(stand_ins.mcp_calls("tools/call").await.is_empty());

        let decision_id = pending["decision_id"].as_str().expect("a decision id");
        let response = answer(&state, decision_id, &json!({ "approved": true })).await;
        assert_eq!(response.status(), StatusCode::NO_CONTENT);

        let rest = reader.rest().await;
        let (completed, tool_result) = completed_and_tool_result(&rest);
        assert_eq!(completed["decision_id"], decision_id, "{completed}");
        assert_eq!(completed["outcome"]["kind"], "approved", "{completed}");
        assert_eq!(tool_result["outcome"], "success", "{tool_result}");
        assert_eq!(ended(&state, run).await.run().status, RunStatus::Finished);
        assert!(
            ended(&state, run).await.run().pending_approvals.is_empty(),
            "the answered approval no longer waits"
        );
        assert_eq!(stand_ins.mcp_calls("tools/call").await.len(), 1);
        let model_requests = stand_ins.model_requests().await;
        assert_eq!(model_requests.len(), 2);
        assert!(
            model_requests[1].to_string().contains("echoed"),
            "the tool's result reaches the model"
        );
    }

    /// An approval answered deny keeps the gated call from running: the
    /// model reads the denial and its reason as the call's error, and the
    /// run goes on to its ending.
    #[tokio::test]
    async fn an_approval_answered_deny_errors_the_call_and_the_run_goes_on() {
        let stand_ins = StandIns::start().await;
        let state = state_with(
            config_with_echo_needing_approval(&stand_ins),
            &Stores::new(),
        );
        let (run, mut reader, pending) = run_waiting_on_an_approval(&state).await;

        let decision_id = pending["decision_id"].as_str().expect("a decision id");
        let response = answer(
            &state,
            decision_id,
            &json!({ "approved": false, "reason": DENIAL_REASON }),
        )
        .await;
        assert_eq!(response.status(), StatusCode::NO_CONTENT);

        let rest = reader.rest().await;
        let (completed, tool_result) = completed_and_tool_result(&rest);
        assert_eq!(completed["decision_id"], decision_id, "{completed}");
        assert_eq!(completed["outcome"]["kind"], "denied", "{completed}");
        assert_eq!(completed["outcome"]["reason"], DENIAL_REASON, "{completed}");
        assert_eq!(tool_result["outcome"], "failure", "{tool_result}");
        assert_eq!(ended(&state, run).await.run().status, RunStatus::Finished);
        assert!(stand_ins.mcp_calls("tools/call").await.is_empty());
        let model_requests = stand_ins.model_requests().await;
        assert_eq!(model_requests.len(), 2, "the run goes on after the denial");
        assert!(
            model_requests[1].to_string().contains(DENIAL_REASON),
            "the denial's reason reaches the model"
        );
    }
}

/// `types` and `skip_types` on the two events routes.
mod event_type_filters {
    use aura_events::agent::AgentEvent;
    use aura_events::{ToolCallId, ToolName};

    use super::*;

    /// A step in which the agent sends the given payload on the run's event
    /// channel.
    fn sent_event(payload: AgentEventPayload) -> Step {
        let event = AgentEvent::single_agent(payload);
        Step::effect(move |_| {
            let event = event.clone();
            async move {
                aura::run_context::emit(event).await;
            }
        })
    }

    /// A state over the one agent `AGENT`, each of whose runs reasons,
    /// starts a tool, and answers.
    fn reasoning_state(stores: &Stores) -> Arc<AppState> {
        state_over(vec![config(AGENT)], stores, |_, run| {
            agent_for(
                run,
                MockAgent::scripted(vec![
                    sent_event(AgentEventPayload::Reasoning {
                        content: "thinking".to_owned(),
                        task_id: None,
                    }),
                    sent_event(AgentEventPayload::ToolStart {
                        tool_call_id: ToolCallId::new("call_1"),
                        tool_name: ToolName::new("list_files"),
                        progress_token: None,
                        arguments: None,
                        task_id: None,
                    }),
                    Step::item(items::text("answer")),
                ]),
            )
        })
    }

    /// The `type` of the event a message holds, or `None` for a message that
    /// holds no event, such as a gap.
    fn type_of(message: &SseMessage) -> Option<&str> {
        let payload = &message.data["payload"];
        let event = match payload["kind"].as_str()? {
            "agent" => &payload["event"]["payload"],
            _ => &payload["event"],
        };
        event["type"].as_str()
    }

    /// The type of each message, `gap` for a gap message.
    fn types_of(messages: &[SseMessage]) -> Vec<&str> {
        messages
            .iter()
            .map(|message| match message.event.as_deref() {
                Some(name) => name,
                None => type_of(message).expect("an event has a type"),
            })
            .collect()
    }

    /// The whole run without its reasoning, ending with its ending.
    #[tokio::test]
    async fn skip_types_reasoning_leaves_no_reasoning_and_keeps_the_ending() {
        let stores = Stores::new();
        let state = reasoning_state(&stores);
        let run = start(&state, on_session("s1")).await;
        ended(&state, run).await;

        let response = get(
            &state,
            &format!("/aura/runs/{run}/events?skip_types=reasoning"),
        )
        .await;
        assert_event_stream(&response);
        let messages = SseReader::new(response).rest().await;

        assert_eq!(
            types_of(&messages),
            [
                "accepted",
                "started",
                "session_info",
                "tool_start",
                "text_delta",
                "usage",
                "finished"
            ]
        );
    }

    /// The ending comes through though `types` does not name it, and ends
    /// the run's stream.
    #[tokio::test]
    async fn types_tool_start_still_ends_with_the_ending() {
        let stores = Stores::new();
        let state = reasoning_state(&stores);
        let run = start(&state, on_session("s1")).await;
        ended(&state, run).await;

        let response = get(&state, &format!("/aura/runs/{run}/events?types=tool_start")).await;
        let messages = SseReader::new(response).rest().await;

        assert_eq!(types_of(&messages), ["tool_start", "finished"]);
    }

    /// The session route sends only the types asked for and the ending,
    /// leaving out its reader's own attach, and a claim and presence asked
    /// for beside the filter are counted as without it.
    #[tokio::test]
    async fn the_session_route_filters_and_still_claims() {
        let stores = Stores::new();
        let state = reasoning_state(&stores);
        let run = start(&state, on_session("s1")).await;
        ended(&state, run).await;

        let response = get(
            &state,
            "/aura/sessions/s1/events?types=tool_start&claim=true&presence=true",
        )
        .await;
        assert_event_stream(&response);
        assert!(response.headers().contains_key("x-aura-claim-token"));
        let session = json_body(get(&state, "/aura/sessions/s1").await).await;
        assert_eq!(
            session["observers"],
            json!({ "collecting": 0, "claiming": 1, "present": 1 })
        );
        let mut reader = SseReader::new(response);
        assert_eq!(types_of(&reader.take(2).await), ["tool_start", "finished"]);
        reader.is_quiet_for(Duration::from_millis(100)).await;
    }

    /// A reader that resumes after the last event a filtered stream sent
    /// gets what it has not read with no gap, on the run route and on the
    /// session route, though the events held back from it lie between.
    #[tokio::test]
    async fn a_resume_after_a_filtered_streams_last_event_opens_with_no_gap() {
        let stores = Stores::new();
        let state = reasoning_state(&stores);
        let run = start(&state, on_session("s1")).await;
        ended(&state, run).await;

        let first_read =
            SseReader::new(get(&state, &format!("/aura/runs/{run}/events?types=tool_start")).await)
                .take(1)
                .await;
        let tool_start = &first_read[0];
        assert_eq!(type_of(tool_start), Some("tool_start"));
        let resumed = SseReader::new(
            get(
                &state,
                &format!(
                    "/aura/runs/{run}/events?types=tool_start&after_id={}&after_seq={}",
                    tool_start.data["id"].as_str().expect("an event id"),
                    tool_start.data["seq"],
                ),
            )
            .await,
        )
        .rest()
        .await;
        assert_eq!(types_of(&resumed), ["finished"]);

        let ending = resumed.last().expect("the run's ending");
        let mut reader = SseReader::new(
            get(
                &state,
                &format!(
                    "/aura/sessions/s1/events?types=tool_start&after_id={}&after_seq={}",
                    ending.data["id"].as_str().expect("an event id"),
                    ending.data["seq"],
                ),
            )
            .await,
        );
        let second_run = start_next(&state, || on_session("s1")).await;
        let next = reader.take(2).await;
        assert_eq!(types_of(&next), ["tool_start", "finished"]);
        assert_eq!(next[0].data["run_id"], json!(second_run.to_string()));
    }

    /// Both parameters, an empty list and a name no event has are a 400 on
    /// both events routes, for `GET` and `HEAD`, and nothing is written to
    /// the session's journal.
    #[tokio::test]
    async fn types_that_do_not_parse_are_400_and_write_nothing() {
        let stores = Stores::new();
        let state = reasoning_state(&stores);
        let run = start(&state, on_session("s1")).await;
        ended(&state, run).await;
        let s1 = session_id("s1");
        let newest = || async {
            stores
                .journals
                .latest(&s1)
                .await
                .expect("the journal store answers")
        };
        let before = newest().await;

        for (query, words) in [
            (
                "types=tool_start&skip_types=reasoning",
                "`types` and `skip_types`",
            ),
            ("types=", "`types` names no event type"),
            ("skip_types=thinking", "`skip_types` names `thinking`"),
        ] {
            for uri in [
                format!("/aura/sessions/s1/events?{query}"),
                format!("/aura/runs/{run}/events?{query}"),
            ] {
                let (status, message, kind) = refusal(get(&state, &uri).await).await;
                assert_eq!(status, StatusCode::BAD_REQUEST, "{uri}");
                assert_eq!(kind, "invalid_request_error", "{uri}");
                assert!(message.contains(words), "{uri}: {message}");
                let head = send(
                    &state,
                    Request::head(&uri).body(Body::empty()).expect("a request"),
                )
                .await;
                assert_eq!(head.status(), StatusCode::BAD_REQUEST, "HEAD {uri}");
            }
        }

        // A detach would be written after the response, so wait a moment
        // for one before checking that none was written.
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert_eq!(newest().await, before, "nothing was written to the session");
    }
}

/// `GET /aura/runtime`: what the runtime tells an operator.
mod runtime_stream {
    use aura_events::run::SessionEvent;

    use super::lifecycle_stream::get_stream;
    use super::*;

    /// The store's own words, which no message may carry.
    const STORE_TEXT: &str = "disk on fire";
    /// A prompt sent in a bad body, which no message may carry.
    const SECRET_PROMPT: &str = "the launch codes are 0000";

    /// A journal store that refuses every append, with a lasting refusal in
    /// the store's own words, while it is set to refuse.
    struct RefusingWhenSet {
        inner: InMemoryJournalStore,
        refusing: std::sync::atomic::AtomicBool,
    }

    impl RefusingWhenSet {
        fn refuse_from_now(&self) {
            self.refusing.store(true, Ordering::SeqCst);
        }
    }

    #[async_trait::async_trait]
    impl JournalStore for RefusingWhenSet {
        async fn append(
            &self,
            session: &SessionId,
            expected: Option<SequenceNumber>,
            id: SessionEventId,
            run_id: Option<RunId>,
            at: Timestamp,
            payload: SessionEventPayload,
        ) -> Result<Arc<SessionEvent>, SessionStoreError> {
            if self.refusing.load(Ordering::SeqCst) {
                return Err(SessionStoreError::Request {
                    reason: STORE_TEXT.to_owned(),
                });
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

    /// A state over the one agent `AGENT`, each of whose runs waits for a
    /// permit from the given gate, over a journal store that refuses every
    /// append once it is set to.
    fn state_refusing_when_set(gate: &Arc<Semaphore>) -> (Arc<AppState>, Arc<RefusingWhenSet>) {
        let store = Arc::new(RefusingWhenSet {
            inner: InMemoryJournalStore::new(),
            refusing: std::sync::atomic::AtomicBool::new(false),
        });
        let gate = Arc::clone(gate);
        let state = state_over_runtime_stores(
            vec![config(AGENT)],
            RuntimeStores {
                runs: Arc::new(InMemoryRunStore::new()),
                journals: Arc::clone(&store) as Arc<dyn JournalStore>,
                skills: Arc::new(InMemorySkillInvocationStore::new()),
            },
            move |_, run| gated(&gate, run, "an answer"),
        );
        (state, store)
    }

    /// How long, on the paused clock, a test waits for a journal that
    /// retries a lasting refusal every 5s to send its fifth try.
    const RETRY_PATIENCE: Duration = Duration::from_secs(120);

    /// The next message, waiting up to `RETRY_PATIENCE`.
    async fn next_retried(reader: &mut SseReader) -> SseMessage {
        tokio::time::timeout(RETRY_PATIENCE, reader.next_unbounded())
            .await
            .expect("a message comes in time")
            .expect("the stream is still open")
    }

    /// The runtime session `POST /aura/runs` runs on for the given name.
    fn runtime_session(name: &str) -> Value {
        json!(SessionId::from_name(session_id(name)).to_string())
    }

    /// A `start_refused` message with the given fields.
    fn start_refused(session_id: Value, agent: Value, reason: &str, status: u16) -> SseMessage {
        SseMessage {
            event: Some("start_refused".to_owned()),
            data: json!({
                "ingress": "runs_api",
                "session_id": session_id,
                "agent": agent,
                "reason": reason,
                "status": status,
            }),
        }
    }

    /// The route is a stream only: a request that does not ask for one is
    /// a 406.
    #[tokio::test]
    async fn without_the_accept_header_the_route_is_a_406() {
        let stores = Stores::new();
        let state = answering_state(&stores);
        for accept in [
            None,
            Some("application/json"),
            Some("text/event-stream;q=0"),
        ] {
            let mut request = Request::get("/aura/runtime");
            if let Some(accept) = accept {
                request = request.header("accept", accept);
            }
            let response = send(&state, request.body(Body::empty()).expect("a request")).await;
            let (status, _, kind) = refusal(response).await;
            assert_eq!(status, StatusCode::NOT_ACCEPTABLE, "{accept:?}");
            assert_eq!(kind, "invalid_request_error", "{accept:?}");
        }
    }

    /// Both filters at once, an empty list, a type the route does not send
    /// and any other parameter are a 400 that opens nothing.
    #[tokio::test]
    async fn a_query_that_does_not_parse_is_a_400() {
        let stores = Stores::new();
        let state = answering_state(&stores);
        for uri in [
            "/aura/runtime?types=start_refused&skip_types=session_journal_stalled",
            "/aura/runtime?types=",
            "/aura/runtime?skip_types=",
            "/aura/runtime?types=lifecycle",
            "/aura/runtime?types=start_refused,accepted",
            "/aura/runtime?agent=solo",
        ] {
            let (status, _, kind) = refusal(get_stream(&state, uri).await).await;
            assert_eq!(status, StatusCode::BAD_REQUEST, "{uri}");
            assert_eq!(kind, "invalid_request_error", "{uri}");
        }
    }

    /// A start `POST /aura/runs` refuses comes on the stream as
    /// `start_refused` with the status it was answered with: a busy
    /// session's 409, a bad body's 400 and an unknown agent's 400.
    #[tokio::test]
    async fn a_start_post_aura_runs_refuses_comes_as_start_refused() {
        let stores = Stores::new();
        let gate = Arc::new(Semaphore::new(0));
        let state = gated_state(&stores, &gate);
        let mut reader = SseReader::new(get_stream(&state, "/aura/runtime").await);
        accepted_summary(
            post_start_through_the_server(
                &state,
                &json!({ "messages": prompt(), "session_id": "s1" }),
            )
            .await,
        )
        .await;

        let busy = post_start_through_the_server(
            &state,
            &json!({ "messages": prompt(), "session_id": "s1" }),
        )
        .await;
        assert_eq!(busy.status(), StatusCode::CONFLICT);
        let bad_body = post_start_through_the_server(
            &state,
            &json!({ "messages": prompt(), "colour": "blue" }),
        )
        .await;
        assert_eq!(bad_body.status(), StatusCode::BAD_REQUEST);
        let unknown_agent = post_start_through_the_server(
            &state,
            &json!({ "messages": prompt(), "agent": "nobody", "session_id": "s2" }),
        )
        .await;
        assert_eq!(unknown_agent.status(), StatusCode::BAD_REQUEST);

        assert_eq!(
            reader.take(3).await,
            [
                start_refused(runtime_session("s1"), json!(AGENT), "session_busy", 409),
                start_refused(Value::Null, Value::Null, "invalid_request", 400),
                start_refused(
                    runtime_session("s2"),
                    json!("nobody"),
                    "agent_not_found",
                    400
                ),
            ]
        );
        gate.add_permits(1);
    }

    /// The stream keeps going while the journal store refuses every write:
    /// a start the store refuses comes as `start_refused`, an event a
    /// session owes comes as `session_journal_stalled` from its fifth try,
    /// and heartbeats go on. With `types=start_refused` the stalled journals
    /// are left out, and the heartbeats are not.
    #[tokio::test(start_paused = true)]
    async fn the_stream_keeps_sending_while_the_journal_store_refuses_every_write() {
        let gate = Arc::new(Semaphore::new(0));
        let (state, store) = state_refusing_when_set(&gate);
        let mut every = SseReader::new(get_stream(&state, "/aura/runtime").await);
        let mut starts_only =
            SseReader::new(get_stream(&state, "/aura/runtime?types=start_refused").await);
        let run = run_in(
            &accepted_summary(
                post_start_through_the_server(
                    &state,
                    &json!({ "messages": prompt(), "session_id": "s1" }),
                )
                .await,
            )
            .await,
        );
        running(&state, run).await;

        store.refuse_from_now();
        assert!(state.runtime.cancel(&run, CancelCause::External, None));
        let stalled = next_retried(&mut every).await;
        assert_eq!(
            stalled.event.as_deref(),
            Some("session_journal_stalled"),
            "{stalled:?}"
        );
        assert_eq!(stalled.data["session_id"], runtime_session("s1"));
        assert_eq!(stalled.data["run_id"], json!(run.to_string()));
        assert_eq!(stalled.data["event_type"], "stop_requested");
        assert_eq!(stalled.data["attempt"], 5);
        assert_eq!(stalled.data["refusal_class"], "request");
        assert!(stalled.data["event_id"].is_string(), "{stalled:?}");

        let refused = post_start_through_the_server(
            &state,
            &json!({ "messages": prompt(), "session_id": "s2" }),
        )
        .await;
        assert_eq!(refused.status(), StatusCode::INTERNAL_SERVER_ERROR);
        assert_eq!(
            starts_only.next().await.expect("the stream is still open"),
            start_refused(
                runtime_session("s2"),
                json!(AGENT),
                "store_unavailable",
                500
            )
        );
        starts_only.next_heartbeat().await;
        loop {
            let message = next_retried(&mut every).await;
            if message.event.as_deref() == Some("start_refused") {
                break;
            }
            assert_eq!(
                message.event.as_deref(),
                Some("session_journal_stalled"),
                "{message:?}"
            );
        }
        every.next_heartbeat().await;
        starts_only.is_quiet_for(Duration::from_secs(60)).await;
    }

    /// No message carries the store's words or anything a refused body
    /// held.
    #[tokio::test(start_paused = true)]
    async fn no_message_holds_error_text_or_the_request_body() {
        let gate = Arc::new(Semaphore::new(0));
        let (state, store) = state_refusing_when_set(&gate);
        let mut reader = SseReader::new(get_stream(&state, "/aura/runtime").await);
        let run = run_in(
            &accepted_summary(
                post_start_through_the_server(
                    &state,
                    &json!({ "messages": prompt(), "session_id": "s1" }),
                )
                .await,
            )
            .await,
        );
        running(&state, run).await;
        store.refuse_from_now();
        assert!(state.runtime.cancel(&run, CancelCause::External, None));

        let bad_body = post_start_through_the_server(
            &state,
            &json!({
                "messages": [{ "role": "user", "content": SECRET_PROMPT }],
                "session_id": SECRET_PROMPT,
                "agent": 7,
            }),
        )
        .await;
        assert_eq!(bad_body.status(), StatusCode::BAD_REQUEST);
        let refused_by_the_store = post_start_through_the_server(
            &state,
            &json!({ "messages": [{ "role": "user", "content": SECRET_PROMPT }] }),
        )
        .await;
        assert_eq!(
            refused_by_the_store.status(),
            StatusCode::INTERNAL_SERVER_ERROR
        );
        let mut messages = reader.take(2).await;
        messages.push(next_retried(&mut reader).await);

        let kinds: Vec<_> = messages
            .iter()
            .map(|message| message.event.clone())
            .collect();
        assert_eq!(
            kinds,
            [
                Some("start_refused".to_owned()),
                Some("start_refused".to_owned()),
                Some("session_journal_stalled".to_owned()),
            ]
        );
        for message in &messages {
            let data = message.data.to_string();
            assert!(!data.contains(STORE_TEXT), "{data}");
            assert!(!data.contains("launch codes"), "{data}");
        }
    }

    /// With no run going, the stream ends once the server is shutting down,
    /// with one `stream_closing` message.
    #[tokio::test]
    async fn shutdown_ends_the_stream_once_the_runtime_is_idle() {
        let stores = Stores::new();
        let state = answering_state(&stores);
        let response = get_stream(&state, "/aura/runtime").await;
        assert_event_stream(&response);
        let mut reader = SseReader::new(response);
        reader.is_quiet_for(Duration::from_millis(100)).await;

        state.shutdown_token.cancel();
        assert_eq!(
            reader.rest().await,
            [stream_closing("server_shutting_down", None)]
        );
    }
}

/// `start_refused` as the server sends it: once for each start endpoint's
/// answer that refuses a start before its run is admitted, with that
/// answer's status, through every layer the server puts in front of the
/// routes.
mod refused_starts_at_the_server {
    use aura::runtime::{OperatorEvent, OperatorEvents, OperatorItem, StartRefused};
    use futures_util::{FutureExt, StreamExt};

    use super::*;

    /// A request to the given state's server, through every layer the
    /// server puts in front of its routes, with the runtime API on.
    async fn send_to_server(state: &Arc<AppState>, request: Request<Body>) -> Response {
        crate::server::api_router(state, true, None)
            .oneshot(request)
            .await
            .expect("the server answers")
    }

    /// A `POST` of the given text, as JSON, to the given path of the given
    /// state's server, with the given headers.
    async fn post_json(
        state: &Arc<AppState>,
        path: &str,
        body: &str,
        headers: &[(&str, &str)],
    ) -> Response {
        let mut request = Request::post(path).header("content-type", "application/json");
        for (name, value) in headers {
            request = request.header(*name, *value);
        }
        send_to_server(
            state,
            request
                .body(Body::from(body.to_owned()))
                .expect("a request"),
        )
        .await
    }

    /// Every refused start the given stream holds now, without waiting.
    fn refused_starts_sent(events: &mut OperatorEvents) -> Vec<StartRefused> {
        let mut sent = Vec::new();
        while let Some(Some(item)) = events.next().now_or_never() {
            if let OperatorItem::Event(OperatorEvent::StartRefused(refused)) = item {
                sent.push(refused);
            }
        }
        sent
    }

    /// Checks that the given answer sent exactly one `start_refused`, from
    /// the given ingress, with the given reason and the answer's status.
    fn assert_sent_once(
        events: &mut OperatorEvents,
        response: &Response,
        ingress: &str,
        reason: &str,
    ) {
        let sent = refused_starts_sent(events);
        assert_eq!(sent.len(), 1, "{sent:?}");
        let refused = &sent[0];
        assert_eq!(refused.ingress.as_str(), ingress, "{refused:?}");
        assert_eq!(refused.reason.as_str(), reason, "{refused:?}");
        assert_eq!(refused.status, response.status().as_u16(), "{refused:?}");
    }

    /// A state with the agents `AGENT` and `other`, each of whose runs
    /// waits on the given gate, that serves chat completions from the
    /// runtime.
    fn chat_state(stores: &Stores, gate: &Arc<Semaphore>) -> Arc<AppState> {
        let gate = Arc::clone(gate);
        let mut state = AppState::for_tests(vec![config(AGENT), config("other")]);
        state.runtime = Arc::new(AgentRuntime::over_agents(
            Arc::clone(&state.configs),
            None,
            stores.for_runtime(),
            move |_, run| gated(&gate, run, "an answer"),
        ));
        state.runtime_chat_completions = true;
        Arc::new(state)
    }

    /// `POST /aura/runs`: a body that is not JSON, an unknown agent and a
    /// busy session each send one `start_refused` with the answer's
    /// status.
    #[tokio::test]
    async fn each_refusal_of_post_aura_runs_is_sent_once_with_its_status() {
        let stores = Stores::new();
        let gate = Arc::new(Semaphore::new(0));
        let state = gated_state(&stores, &gate);
        let mut events = state.runtime.operator_events();
        let body = json!({ "messages": prompt(), "session_id": "s1" }).to_string();
        let first = post_json(&state, "/aura/runs", &body, &[]).await;
        assert_eq!(first.status(), StatusCode::ACCEPTED);
        assert_eq!(refused_starts_sent(&mut events), []);

        let not_json = post_json(&state, "/aura/runs", "{not json", &[]).await;
        assert_sent_once(&mut events, &not_json, "runs_api", "invalid_request");

        let unknown_agent = post_json(
            &state,
            "/aura/runs",
            &json!({ "messages": prompt(), "agent": "nobody" }).to_string(),
            &[],
        )
        .await;
        assert_sent_once(&mut events, &unknown_agent, "runs_api", "agent_not_found");

        let busy = post_json(&state, "/aura/runs", &body, &[]).await;
        assert_eq!(busy.status(), StatusCode::CONFLICT);
        assert_sent_once(&mut events, &busy, "runs_api", "session_busy");
        gate.add_permits(1);
    }

    /// During shutdown the server's guard answers a start with a 503 before
    /// any route reads it, and that is sent as `shutting_down`.
    #[tokio::test]
    async fn a_start_the_shutdown_guard_refuses_is_sent_as_shutting_down() {
        let stores = Stores::new();
        let state = answering_state(&stores);
        let mut events = state.runtime.operator_events();
        state.shutdown_token.cancel();

        let refused = post_json(
            &state,
            "/aura/runs",
            &json!({ "messages": prompt() }).to_string(),
            &[],
        )
        .await;
        assert_eq!(refused.status(), StatusCode::SERVICE_UNAVAILABLE);
        assert_sent_once(&mut events, &refused, "runs_api", "shutting_down");
    }
    /// A request to the given state's server with the runtime service on,
    /// through every layer the server puts in front of its routes.
    async fn send_to_server_with_service(
        state: &Arc<AppState>,
        request: Request<Body>,
    ) -> Response {
        crate::server::api_router(state, true, Some(crate::server::runtime_service(state)))
            .oneshot(request)
            .await
            .expect("the server answers")
    }

    /// The runtime service's `StartRun`, sent as Connect JSON or gRPC
    /// with the given body.
    async fn service_start_run(
        state: &Arc<AppState>,
        content_type: &str,
        body: Vec<u8>,
    ) -> Response {
        send_to_server_with_service(
            state,
            Request::post("/aura.runtime.v1.RuntimeService/StartRun")
                .header("content-type", content_type)
                .header("connect-protocol-version", "1")
                .header("te", "trailers")
                .body(Body::from(body))
                .expect("a request"),
        )
        .await
    }

    /// A service `StartRun` whose message the framework cannot read, as
    /// Connect JSON or as gRPC, is sent once as `invalid_request`; one the
    /// service itself refuses is sent once, by the service, and an
    /// answered one sends nothing.
    #[tokio::test]
    async fn each_service_start_run_refused_before_its_run_is_sent_once() {
        let stores = Stores::new();
        let state = answering_state(&stores);
        let mut events = state.runtime.operator_events();

        let not_json = service_start_run(&state, "application/json", b"{not json".to_vec()).await;
        assert_eq!(not_json.status(), StatusCode::BAD_REQUEST);
        assert_sent_once(&mut events, &not_json, "runtime_service", "invalid_request");

        let not_a_message = service_start_run(
            &state,
            "application/grpc",
            vec![0, 0, 0, 0, 3, 0xff, 0xff, 0xff],
        )
        .await;
        let sent = refused_starts_sent(&mut events);
        assert_eq!(sent.len(), 1, "{sent:?}");
        assert_eq!(sent[0].ingress.as_str(), "runtime_service");
        assert_eq!(sent[0].reason.as_str(), "invalid_request");
        assert_eq!(sent[0].status, 400, "{not_a_message:?}");

        let user = |agent: &str| {
            json!({
                "agent": agent,
                "messages": [{ "role": "CHAT_ROLE_USER", "content": "hello" }],
            })
            .to_string()
            .into_bytes()
        };
        let unknown_agent = service_start_run(&state, "application/json", user("nobody")).await;
        assert!(
            unknown_agent.status().is_client_error(),
            "{unknown_agent:?}"
        );
        let sent = refused_starts_sent(&mut events);
        assert_eq!(sent.len(), 1, "{sent:?}");
        assert_eq!(sent[0].reason.as_str(), "agent_not_found");

        let answered = service_start_run(&state, "application/json", user(AGENT)).await;
        assert_eq!(answered.status(), StatusCode::OK);
        assert_eq!(refused_starts_sent(&mut events), []);
    }

    /// A chat completion on the runtime path that is refused before it
    /// reaches the runtime is sent with the answer's status: a body that
    /// is not JSON, no messages, a chat id the runtime cannot hold and a
    /// model no agent is.
    #[tokio::test]
    async fn each_early_refusal_of_a_runtime_chat_completion_is_sent_once_with_its_status() {
        let stores = Stores::new();
        let gate = Arc::new(Semaphore::new(0));
        let state = chat_state(&stores, &gate);
        let mut events = state.runtime.operator_events();
        let path = "/v1/chat/completions";

        let not_json = post_json(&state, path, "{not json", &[]).await;
        assert_eq!(not_json.status(), StatusCode::BAD_REQUEST);
        assert_sent_once(
            &mut events,
            &not_json,
            "chat_completions",
            "invalid_request",
        );

        let no_messages = post_json(
            &state,
            path,
            &json!({ "model": AGENT, "messages": [] }).to_string(),
            &[],
        )
        .await;
        assert_eq!(no_messages.status(), StatusCode::BAD_REQUEST);
        assert_sent_once(
            &mut events,
            &no_messages,
            "chat_completions",
            "invalid_request",
        );

        let long_chat_id = "c".repeat(SessionId::MAX_CHARS + 1);
        let bad_chat_id = post_json(
            &state,
            path,
            &json!({ "model": AGENT, "messages": prompt() }).to_string(),
            &[("x-chat-session-id", &long_chat_id)],
        )
        .await;
        assert_eq!(bad_chat_id.status(), StatusCode::BAD_REQUEST);
        assert_sent_once(
            &mut events,
            &bad_chat_id,
            "chat_completions",
            "invalid_request",
        );

        let unknown_model = post_json(
            &state,
            path,
            &json!({ "model": "nobody", "messages": prompt() }).to_string(),
            &[],
        )
        .await;
        assert_eq!(unknown_model.status(), StatusCode::NOT_FOUND);
        assert_sent_once(
            &mut events,
            &unknown_model,
            "chat_completions",
            "agent_not_found",
        );
    }

    /// A start answered with the run an earlier start with its idempotency
    /// key started is a 200, and sends nothing.
    #[tokio::test]
    async fn a_start_answered_with_the_run_its_key_started_sends_nothing() {
        let stores = Stores::new();
        let state = answering_state(&stores);
        let mut events = state.runtime.operator_events();
        let body = json!({ "messages": prompt() }).to_string();
        let key = [("idempotency-key", "key-1")];

        let first = post_json(&state, "/aura/runs", &body, &key).await;
        assert_eq!(first.status(), StatusCode::ACCEPTED);
        let again = post_json(&state, "/aura/runs", &body, &key).await;
        assert_eq!(again.status(), StatusCode::OK);

        assert_eq!(refused_starts_sent(&mut events), []);
    }
}

/// The body of `GET /aura/runtime` while operator events keep coming.
mod runtime_body_under_a_steady_flow {
    use aura::runtime::{StartIngress, StartRefusalReason, StartRefused};
    use bytes::Bytes;
    use futures_util::StreamExt;
    use futures_util::stream::BoxStream;

    use super::super::runtime_stream::runtime_body;
    use super::super::wire::OperatorEventTypeFilter;
    use super::*;

    const PERIOD: Duration = Duration::from_secs(15);
    /// More events than the body sends in the frames a test reads.
    const BURST: usize = 1000;

    fn report_refused_starts(state: &AppState, count: usize) {
        for _ in 0..count {
            state.runtime.report_start_refused(StartRefused {
                ingress: StartIngress::RunsApi,
                session_id: None,
                agent: None,
                reason: StartRefusalReason::InvalidRequest,
                status: 400,
            });
        }
    }

    async fn next_frame(body: &mut BoxStream<'static, Result<Bytes, std::io::Error>>) -> String {
        let frame = body
            .next()
            .await
            .expect("the body is still open")
            .expect("a frame");
        String::from_utf8(frame.to_vec()).expect("a frame is text")
    }

    /// How many of the next given number of frames are heartbeats.
    async fn heartbeats_among_next(
        body: &mut BoxStream<'static, Result<Bytes, std::io::Error>>,
        frames: usize,
    ) -> usize {
        let mut heartbeats = 0;
        for _ in 0..frames {
            if next_frame(body).await == HEARTBEAT {
                heartbeats += 1;
            }
        }
        heartbeats
    }

    /// A heartbeat whose period has passed is sent while events are still
    /// waiting, and a shutdown ends the body at once, ahead of them.
    #[tokio::test(start_paused = true)]
    async fn a_heartbeat_and_the_closing_come_while_events_are_waiting() {
        let state = answering_state(&Stores::new());
        let (shut_down, shutdown) = tokio::sync::oneshot::channel::<()>();
        let mut body = runtime_body(
            state.runtime.operator_events(),
            OperatorEventTypeFilter::Every,
            async move {
                let _ = shutdown.await;
            },
            Some(PERIOD),
        );
        report_refused_starts(&state, BURST);

        assert_eq!(heartbeats_among_next(&mut body, 10).await, 1);
        tokio::time::advance(PERIOD).await;
        assert_eq!(heartbeats_among_next(&mut body, 10).await, 1);

        shut_down.send(()).expect("the body waits for shutdown");
        let closing = next_frame(&mut body).await;
        assert!(
            closing.starts_with("event: stream_closing\n"),
            "{closing:?}"
        );
        assert!(body.next().await.is_none());
    }

    /// Events the filter holds back do not hold back the heartbeat.
    #[tokio::test(start_paused = true)]
    async fn events_the_filter_holds_back_do_not_hold_back_the_heartbeat() {
        let state = answering_state(&Stores::new());
        let mut body = runtime_body(
            state.runtime.operator_events(),
            OperatorEventTypeFilter::from_types_pair(Some("session_journal_stalled"), None)
                .expect("a filter"),
            std::future::pending(),
            Some(PERIOD),
        );
        report_refused_starts(&state, BURST);

        assert_eq!(next_frame(&mut body).await, HEARTBEAT);
        tokio::time::advance(PERIOD).await;
        assert_eq!(next_frame(&mut body).await, HEARTBEAT);
    }
}

mod run_webhooks {
    use aura_events::event_types::EventType;
    use aura_events::webhooks::Webhook;

    use super::*;
    use crate::webhooks::{DeliveryPolicy, WebhookAllowlist, WebhookDelivery, allowlist_pattern};

    /// A state over the one agent `AGENT`, whose runs answer, whose server
    /// may post to the given patterns, and whose runtime keeps its runs and
    /// journals in `stores`.
    fn state_posting_to(patterns: &[&str], stores: &Stores) -> Arc<AppState> {
        let mut state = Arc::into_inner(answering_state(stores)).expect("one holder");
        state.webhook_allowlist = WebhookAllowlist::new(
            patterns
                .iter()
                .map(|pattern| allowlist_pattern(pattern).expect("a pattern"))
                .collect(),
        );
        Arc::new(state)
    }

    /// One `x-aura-webhook` header per given value, in order.
    fn webhook_headers(values: &[&str]) -> HeaderMap {
        let mut headers = HeaderMap::new();
        for value in values {
            headers.append(
                "x-aura-webhook",
                HeaderValue::from_str(value).expect("a header value"),
            );
        }
        headers
    }

    fn webhook_to(url: &str, names: &[&str]) -> Webhook {
        Webhook {
            url: url.to_owned(),
            events: names
                .iter()
                .map(|name| EventType::known(name).expect("an event type"))
                .collect(),
        }
    }

    /// The webhooks of each run's `Accepted` in the given session's journal,
    /// in order, read from the journal store alone.
    async fn journaled_webhooks(stores: &Stores, session: &str) -> Vec<Vec<Webhook>> {
        stores
            .journals
            .read(&session_id(session), seq(1), seq(u64::MAX), usize::MAX)
            .await
            .expect("the journal store reads")
            .into_iter()
            .filter_map(|entry| match entry {
                JournalEntry::Event(event) => match &event.payload {
                    SessionEventPayload::Lifecycle(LifecycleEvent::Accepted {
                        webhooks, ..
                    }) => Some(webhooks.clone()),
                    _ => None,
                },
                JournalEntry::Undecodable { .. } => None,
            })
            .collect()
    }

    /// The webhooks the run a start with the given `x-aura-webhook` headers
    /// journaled, once the run has finished.
    async fn webhooks_journaled_for(values: &[&str]) -> Vec<Webhook> {
        let stores = Stores::new();
        let state = state_posting_to(&["https://*.example.com", "http://127.0.0.1:9000"], &stores);
        let summary = accepted_summary(
            post_start_with_headers(
                &state,
                &json!({ "messages": prompt() }),
                webhook_headers(values),
            )
            .await,
        )
        .await;
        ended(&state, run_in(&summary)).await;
        let mut journaled = journaled_webhooks(&stores, &session_in(&summary)).await;
        assert_eq!(journaled.len(), 1, "one run on the session");
        journaled.remove(0)
    }

    /// A start's webhooks are journaled on its run's `Accepted`, read back
    /// from the journal store alone, and the events routes send them with
    /// the rest of the `Accepted`.
    #[tokio::test]
    async fn a_start_with_webhooks_journals_them_on_its_accepted() {
        let stores = Stores::new();
        let state = state_posting_to(&["https://*.example.com"], &stores);
        let summary = accepted_summary(
            post_start_with_headers(
                &state,
                &json!({ "messages": prompt() }),
                webhook_headers(&[
                    "https://hooks.example.com/aura?team=sre; events=finished,failed",
                    "https://audit.example.com/in; events=tool_complete",
                ]),
            )
            .await,
        )
        .await;
        let run = run_in(&summary);
        ended(&state, run).await;

        assert_eq!(
            journaled_webhooks(&stores, &session_in(&summary)).await,
            [vec![
                webhook_to(
                    "https://hooks.example.com/aura?team=sre",
                    &["failed", "finished"]
                ),
                webhook_to("https://audit.example.com/in", &["tool_complete"]),
            ]]
        );
        let events = body_text(get(&state, &format!("/aura/runs/{run}/events")).await).await;
        assert!(
            events.contains(r#""webhooks":[{"url":"https://hooks.example.com/aura?team=sre","events":["failed","finished"]}"#),
            "{events}"
        );
    }

    /// A client whose HTTP stack joins repeated headers into one line sends
    /// the same webhooks as one that sends a header each.
    #[tokio::test]
    async fn webhooks_joined_into_one_line_journal_as_a_header_each_does() {
        let separate = webhooks_journaled_for(&[
            "https://a.example.com/h; events=finished,failed",
            "http://127.0.0.1:9000/h; events=cancelled",
        ])
        .await;
        assert_eq!(
            separate,
            [
                webhook_to("https://a.example.com/h", &["finished", "failed"]),
                webhook_to("http://127.0.0.1:9000/h", &["cancelled"]),
            ]
        );
        let joined = webhooks_journaled_for(&[
            "https://a.example.com/h; events=finished,failed, http://127.0.0.1:9000/h; events=cancelled",
        ])
        .await;
        assert_eq!(joined, separate);
    }

    /// Each refused webhook is a 400 that never repeats the URL, starts no
    /// run and writes nothing to the session's journal.
    #[tokio::test]
    async fn each_refused_webhook_is_400_and_writes_nothing() {
        let stores = Stores::new();
        let state = state_posting_to(&["https://*.example.com"], &stores);
        let url = "https://hooks.example.com/aura?key=SECRET";
        for (header, why) in [
            (format!("{url}; events=text_delta"), "`text_delta`"),
            (format!("{url}; events=finished,reasoning"), "`reasoning`"),
            (
                format!("{url}; events=tool_call_delta"),
                "`tool_call_delta`, which is not an event type",
            ),
            (format!("{url}; events="), "empty name"),
            (url.to_owned(), "before any webhook's URL"),
            (
                "ftp://hooks.example.com/aura?key=SECRET; events=finished".to_owned(),
                "not an `http` or `https` URL",
            ),
            (
                "https://me:SECRET@hooks.example.com/aura; events=finished".to_owned(),
                "user or password",
            ),
            (
                "https://hooks.elsewhere.test/aura?key=SECRET; events=finished".to_owned(),
                "origin `https://hooks.elsewhere.test` matches no pattern in `AURA_WEBHOOK_ALLOWLIST`",
            ),
            (
                "http://hooks.example.com/aura?key=SECRET; events=finished".to_owned(),
                "origin `http://hooks.example.com` matches no pattern",
            ),
        ] {
            let response = post_start_with_headers(
                &state,
                &json!({ "messages": prompt(), "session_id": "refused-webhooks" }),
                webhook_headers(&[&header]),
            )
            .await;
            let (status, message, kind) = refusal(response).await;
            assert_eq!(status, StatusCode::BAD_REQUEST, "{header}: {message}");
            assert_eq!(kind, "invalid_request_error", "{message}");
            assert!(message.contains(why), "{header}: {message}");
            assert!(!message.contains("SECRET"), "{message}");
        }
        assert_nothing_written(&state, &stores, "refused-webhooks").await;
    }

    /// The webhooks are read before the body, so a start with both wrong
    /// gets the webhooks' 400.
    #[tokio::test]
    async fn the_webhooks_are_refused_before_the_body_is_read() {
        let stores = Stores::new();
        let state = state_posting_to(&["https://*.example.com"], &stores);
        let mut request = Request::post("/aura/runs")
            .header("content-type", "application/json")
            .body(Body::from("not json"))
            .expect("a request");
        request.headers_mut().extend(webhook_headers(&[
            "https://a.example.com/h; events=text_delta",
        ]));
        let (status, message, _) = refusal(send(&state, request).await).await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert!(message.contains("`text_delta`"), "{message}");
    }

    /// With no allowlist, any webhook is a 400 that writes nothing, and a
    /// start naming none runs.
    #[tokio::test]
    async fn with_no_allowlist_any_webhook_is_400() {
        let stores = Stores::new();
        let state = answering_state(&stores);
        let body = json!({ "messages": prompt(), "session_id": "webhooks-off" });
        let (status, message, kind) = refusal(
            post_start_with_headers(
                &state,
                &body,
                webhook_headers(&["https://hooks.example.com/aura; events=finished"]),
            )
            .await,
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{message}");
        assert_eq!(kind, "invalid_request_error");
        assert!(
            message.contains("sets no `AURA_WEBHOOK_ALLOWLIST`"),
            "{message}"
        );
        assert_nothing_written(&state, &stores, "webhooks-off").await;

        let summary = accepted_summary(post_start(&state, &body).await).await;
        ended(&state, run_in(&summary)).await;
        assert_eq!(
            journaled_webhooks(&stores, &session_in(&summary)).await,
            [Vec::<Webhook>::new()]
        );
    }

    /// A run queued behind another journals its webhooks on its own
    /// `Accepted`, which is where a reader of its webhooks finds them.
    #[tokio::test]
    async fn a_queued_runs_accepted_carries_its_webhooks() {
        let stores = Stores::new();
        let gate = Arc::new(Semaphore::new(0));
        let mut state = Arc::into_inner(gated_state(&stores, &gate)).expect("one holder");
        state.webhook_allowlist =
            WebhookAllowlist::new(vec![allowlist_pattern("https://*.example.com").unwrap()]);
        let state = Arc::new(state);
        let session = json!("queued-webhooks");
        let first = accepted_summary(
            post_start(
                &state,
                &json!({ "messages": prompt(), "session_id": session }),
            )
            .await,
        )
        .await;
        let queued = accepted_summary(
            post_start_with_headers(
                &state,
                &json!({ "messages": prompt(), "session_id": session, "when_busy": "queue" }),
                webhook_headers(&["https://hooks.example.com/aura; events=finished"]),
            )
            .await,
        )
        .await;
        assert_eq!(queued["status"], "queued", "{queued}");
        gate.add_permits(2);
        ended(&state, run_in(&first)).await;
        ended(&state, run_in(&queued)).await;
        assert_eq!(
            journaled_webhooks(&stores, &session_in(&queued)).await,
            [
                Vec::new(),
                vec![webhook_to("https://hooks.example.com/aura", &["finished"])],
            ]
        );
    }

    /// A request the receiver got, and the status it answered with.
    #[derive(Clone, Debug)]
    struct Received {
        /// The request's path and query.
        path_and_query: String,
        content_type: Option<String>,
        body: Value,
        status: StatusCode,
    }

    impl Received {
        fn seq(&self) -> u64 {
            self.body["seq"]
                .as_u64()
                .unwrap_or_else(|| panic!("a posted event has a `seq`: {}", self.body))
        }
    }

    /// The status a receiver answers a request with, from the number of
    /// requests it got before it and the request's body.
    type Script = dyn Fn(usize, &Value) -> StatusCode + Send + Sync;

    /// A local HTTP server that records every request it gets and answers
    /// each from its script.
    struct Receiver {
        /// The receiver's `http://127.0.0.1:<port>`.
        origin: String,
        requests: Arc<std::sync::Mutex<Vec<Received>>>,
        server: tokio::task::JoinHandle<()>,
    }

    impl Receiver {
        async fn answering(
            script: impl Fn(usize, &Value) -> StatusCode + Send + Sync + 'static,
        ) -> Self {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
                .await
                .expect("a port");
            Self::on(listener, script)
        }

        fn on(
            listener: tokio::net::TcpListener,
            script: impl Fn(usize, &Value) -> StatusCode + Send + Sync + 'static,
        ) -> Self {
            let origin = format!("http://{}", listener.local_addr().expect("an address"));
            let requests = Arc::new(std::sync::Mutex::new(Vec::new()));
            let script: Arc<Script> = Arc::new(script);
            let app = axum::Router::new().fallback({
                let requests = Arc::clone(&requests);
                move |uri: axum::http::Uri, headers: HeaderMap, body: bytes::Bytes| {
                    let requests = Arc::clone(&requests);
                    let script = Arc::clone(&script);
                    async move {
                        let body: Value =
                            serde_json::from_slice(&body).expect("a posted body is JSON");
                        let mut requests = requests.lock().expect("the lock holds");
                        let status = script(requests.len(), &body);
                        requests.push(Received {
                            path_and_query: uri.to_string(),
                            content_type: headers
                                .get("content-type")
                                .map(|value| value.to_str().expect("text").to_owned()),
                            body,
                            status,
                        });
                        status
                    }
                }
            });
            let server = tokio::spawn(async move {
                axum::serve(listener, app)
                    .await
                    .expect("the receiver serves");
            });
            Self {
                origin,
                requests,
                server,
            }
        }

        fn received(&self) -> Vec<Received> {
            self.requests.lock().expect("the lock holds").clone()
        }

        /// The `seq` of each event the receiver answered with a 2xx, in
        /// the order it got them.
        fn landed(&self) -> Vec<u64> {
            self.received()
                .iter()
                .filter(|received| received.status.is_success())
                .map(Received::seq)
                .collect()
        }

        /// Waits until the receiver has answered `count` events with a
        /// 2xx, and returns their `seq`s.
        async fn until_landed(&self, count: usize) -> Vec<u64> {
            eventually(&format!("{count} events land"), || {
                self.landed().len() >= count
            })
            .await;
            self.landed()
        }

        /// A webhook header to this receiver for the given event types.
        fn webhook(&self, events: &str) -> String {
            format!("{}/hook?token=SECRET; events={events}", self.origin)
        }
    }

    impl Drop for Receiver {
        fn drop(&mut self) {
            self.server.abort();
        }
    }

    /// Delivery that tries again after 5ms, then 10ms and 20ms at most,
    /// gives a delivery up 5s after its first try, and waits 2s for an
    /// answer.
    fn quick_policy() -> DeliveryPolicy {
        DeliveryPolicy {
            first_wait: Duration::from_millis(5),
            longest_wait: Duration::from_millis(20),
            budget: Duration::from_secs(5),
            try_timeout: Duration::from_secs(2),
        }
    }

    /// The given state, posting to the given origins under the given
    /// policy.
    fn delivering(state: Arc<AppState>, origins: &[&str], policy: DeliveryPolicy) -> Arc<AppState> {
        let mut state = Arc::into_inner(state).expect("one holder");
        state.webhook_allowlist = WebhookAllowlist::new(
            origins
                .iter()
                .map(|origin| allowlist_pattern(origin).expect("a pattern"))
                .collect(),
        );
        state.webhook_delivery = WebhookDelivery::for_tests(policy);
        Arc::new(state)
    }

    /// Starts a run of `prompt()` with the given webhook headers, and
    /// returns its summary. Panics unless the start is a 202.
    async fn start_with_webhooks(state: &Arc<AppState>, webhooks: &[&str]) -> Value {
        accepted_summary(
            post_start_with_headers(
                state,
                &json!({ "messages": prompt() }),
                webhook_headers(webhooks),
            )
            .await,
        )
        .await
    }

    /// The data of each message `GET /aura/runs/{run}/events` sends, by its
    /// `seq`.
    async fn run_events_by_seq(state: &Arc<AppState>, run: RunId) -> HashMap<u64, Value> {
        SseReader::new(get(state, &format!("/aura/runs/{run}/events")).await)
            .rest()
            .await
            .into_iter()
            .map(|message| {
                let seq = message.data["seq"].as_u64().expect("an event has a `seq`");
                (seq, message.data)
            })
            .collect()
    }

    /// An answered run is `accepted` (1), `started` (2), `session_info`
    /// (3), `text_delta` (4), `usage` (5) and `finished` (6). A webhook
    /// for `started` and `usage` is posted those two and the run's ending,
    /// in order, each as JSON whose body is what the run events route
    /// sends for it, to the webhook's URL whole.
    #[tokio::test]
    async fn a_webhook_is_posted_its_events_and_the_runs_ending_as_the_run_route_sends_them() {
        let receiver = Receiver::answering(|_, _| StatusCode::OK).await;
        let state = delivering(
            answering_state(&Stores::new()),
            &[&receiver.origin],
            quick_policy(),
        );
        let summary = start_with_webhooks(&state, &[&receiver.webhook("started,usage")]).await;
        let run = run_in(&summary);

        assert_eq!(receiver.until_landed(3).await, [2, 5, 6]);
        let sent_by_route = run_events_by_seq(&state, run).await;
        for received in receiver.received() {
            assert_eq!(received.path_and_query, "/hook?token=SECRET");
            assert_eq!(received.content_type.as_deref(), Some("application/json"));
            assert!(received.body["id"].is_string(), "{}", received.body);
            assert_eq!(received.body["run_id"], json!(run.to_string()));
            assert_eq!(Some(&received.body), sent_by_route.get(&received.seq()));
        }
        assert_eq!(
            receiver.received()[2].body["payload"]["event"]["type"],
            "finished"
        );
        eventually("the follower ends with the run", || {
            state.webhook_delivery.followers_running() == 0
        })
        .await;
        assert_eq!(receiver.received().len(), 3, "nothing more is posted");
    }

    /// A receiver that answers 503 for a while is tried again until it
    /// answers 200, and gets every event, in order, with none lost.
    #[tokio::test]
    async fn a_receiver_answering_503_for_a_while_gets_every_event_in_order() {
        let receiver = Receiver::answering(|before, _| {
            if before < 4 {
                StatusCode::SERVICE_UNAVAILABLE
            } else {
                StatusCode::OK
            }
        })
        .await;
        let state = delivering(
            answering_state(&Stores::new()),
            &[&receiver.origin],
            quick_policy(),
        );
        start_with_webhooks(&state, &[&receiver.webhook("started,usage")]).await;

        assert_eq!(receiver.until_landed(3).await, [2, 5, 6]);
        let tried: Vec<u64> = receiver.received().iter().map(Received::seq).collect();
        assert_eq!(tried, [2, 2, 2, 2, 2, 5, 6]);
    }

    /// A receiver that refuses connections for a while is tried again
    /// until it takes them, and gets every event, in order.
    #[tokio::test]
    async fn a_receiver_refusing_connections_for_a_while_gets_every_event_in_order() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("a port");
        let address = listener.local_addr().expect("an address");
        drop(listener);
        let origin = format!("http://{address}");
        let state = delivering(answering_state(&Stores::new()), &[&origin], quick_policy());
        let summary =
            start_with_webhooks(&state, &[&format!("{origin}/hook; events=session_info")]).await;
        ended(&state, run_in(&summary)).await;
        tokio::time::sleep(Duration::from_millis(50)).await;

        let receiver = Receiver::on(
            tokio::net::TcpListener::bind(address)
                .await
                .expect("the port is free again"),
            |_, _| StatusCode::OK,
        );
        assert_eq!(receiver.until_landed(2).await, [3, 6]);
    }

    /// A 400 is not tried again, and the next event still goes.
    #[tokio::test]
    async fn a_400_is_not_tried_again_and_the_next_event_goes() {
        let receiver = Receiver::answering(|before, _| {
            if before == 0 {
                StatusCode::BAD_REQUEST
            } else {
                StatusCode::OK
            }
        })
        .await;
        let state = delivering(
            answering_state(&Stores::new()),
            &[&receiver.origin],
            quick_policy(),
        );
        start_with_webhooks(&state, &[&receiver.webhook("started,usage")]).await;

        assert_eq!(receiver.until_landed(2).await, [5, 6]);
        eventually("the follower ends with the run", || {
            state.webhook_delivery.followers_running() == 0
        })
        .await;
        let tried: Vec<u64> = receiver.received().iter().map(Received::seq).collect();
        assert_eq!(tried, [2, 5, 6]);
    }

    /// A delivery past its budget is given up, and the next event goes.
    #[tokio::test]
    async fn a_delivery_past_its_budget_is_given_up_and_the_next_event_goes() {
        let receiver = Receiver::answering(|_, body| {
            if body["seq"] == 2 {
                StatusCode::SERVICE_UNAVAILABLE
            } else {
                StatusCode::OK
            }
        })
        .await;
        let state = delivering(
            answering_state(&Stores::new()),
            &[&receiver.origin],
            DeliveryPolicy {
                budget: Duration::from_millis(100),
                ..quick_policy()
            },
        );
        start_with_webhooks(&state, &[&receiver.webhook("started,usage")]).await;

        assert_eq!(receiver.until_landed(2).await, [5, 6]);
        let tried: Vec<u64> = receiver.received().iter().map(Received::seq).collect();
        let tries_of_started = tried.iter().take_while(|seq| **seq == 2).count();
        assert!(tries_of_started > 1, "{tried:?}");
        assert_eq!(tried[tries_of_started..], [5, 6]);
    }

    /// Two webhooks of one run are each posted their own events, and one
    /// that is not answering holds up nothing of the other's.
    #[tokio::test]
    async fn two_webhooks_of_a_run_each_get_their_own_events() {
        let second = Receiver::answering(|_, _| StatusCode::OK).await;
        let second_requests = Arc::clone(&second.requests);
        let first = Receiver::answering(move |_, _| {
            let second_has_all = second_requests.lock().expect("the lock holds").len() >= 3;
            if second_has_all {
                StatusCode::OK
            } else {
                StatusCode::SERVICE_UNAVAILABLE
            }
        })
        .await;
        let state = delivering(
            answering_state(&Stores::new()),
            &[&first.origin, &second.origin],
            quick_policy(),
        );
        start_with_webhooks(
            &state,
            &[
                &first.webhook("started"),
                &second.webhook("session_info,usage"),
            ],
        )
        .await;

        assert_eq!(second.until_landed(3).await, [3, 5, 6]);
        assert_eq!(first.until_landed(2).await, [2, 6]);
    }

    /// Only a run its start started, with webhooks, has followers: a run
    /// with none has no follower, and a start answered with the run an
    /// earlier start with the same key started adds none.
    #[tokio::test]
    async fn only_a_run_started_with_webhooks_has_followers() {
        let receiver = Receiver::answering(|_, _| StatusCode::OK).await;
        let stores = Stores::new();
        let gate = Arc::new(Semaphore::new(0));
        let state = delivering(
            gated_state(&stores, &gate),
            &[&receiver.origin],
            quick_policy(),
        );

        let without =
            accepted_summary(post_start(&state, &json!({ "messages": prompt() })).await).await;
        assert_eq!(state.webhook_delivery.followers_running(), 0);

        let mut headers = webhook_headers(&[&receiver.webhook("started")]);
        headers.insert("idempotency-key", HeaderValue::from_static("start-1"));
        let body = json!({ "messages": prompt() });
        let with =
            accepted_summary(post_start_with_headers(&state, &body, headers.clone()).await).await;
        assert_eq!(state.webhook_delivery.followers_running(), 1);
        let again = post_start_with_headers(&state, &body, headers).await;
        assert_eq!(again.status(), StatusCode::OK);
        assert_eq!(run_in(&json_body(again).await), run_in(&with));
        assert_eq!(state.webhook_delivery.followers_running(), 1);

        gate.add_permits(2);
        ended(&state, run_in(&without)).await;
        assert_eq!(receiver.until_landed(2).await, [2, 6]);
        eventually("the follower ends with the run", || {
            state.webhook_delivery.followers_running() == 0
        })
        .await;
        assert_eq!(receiver.received().len(), 2, "one follower posted");
    }

    /// Eight webhooks are taken, and a ninth is a 400 that starts nothing.
    #[tokio::test]
    async fn a_ninth_webhook_is_400_and_starts_nothing() {
        let receiver = Receiver::answering(|_, _| StatusCode::OK).await;
        let stores = Stores::new();
        let state = delivering(
            answering_state(&stores),
            &[&receiver.origin],
            quick_policy(),
        );
        let webhooks: Vec<String> = (0..9).map(|_| receiver.webhook("finished")).collect();
        let webhooks: Vec<&str> = webhooks.iter().map(String::as_str).collect();

        let response = post_start_with_headers(
            &state,
            &json!({ "messages": prompt(), "session_id": "nine-webhooks" }),
            webhook_headers(&webhooks),
        )
        .await;
        let (status, message, kind) = refusal(response).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{message}");
        assert_eq!(kind, "invalid_request_error");
        assert!(message.contains("at most 8 webhooks"), "{message}");
        assert_nothing_written(&state, &stores, "nine-webhooks").await;
        assert_eq!(state.webhook_delivery.followers_running(), 0);

        start_with_webhooks(&state, &webhooks[..8]).await;
        assert_eq!(receiver.until_landed(8).await, [6; 8]);
    }

    /// Once the server is shutting down and no run is going, a follower
    /// still trying a delivery stops, and the event is dropped.
    #[tokio::test]
    async fn a_follower_stops_once_shutting_down_with_no_run_going() {
        let receiver = Receiver::answering(|_, _| StatusCode::SERVICE_UNAVAILABLE).await;
        let state = delivering(
            answering_state(&Stores::new()),
            &[&receiver.origin],
            DeliveryPolicy {
                budget: Duration::from_secs(60),
                ..quick_policy()
            },
        );
        let summary = start_with_webhooks(&state, &[&receiver.webhook("started")]).await;
        ended(&state, run_in(&summary)).await;
        eventually("the receiver is tried", || !receiver.received().is_empty()).await;
        assert_eq!(state.webhook_delivery.followers_running(), 1);

        state.shutdown_token.cancel();
        eventually("the follower stops", || {
            state.webhook_delivery.followers_running() == 0
        })
        .await;
        assert!(receiver.landed().is_empty());
    }

    /// No run was started, and the given session's journal holds nothing.
    async fn assert_nothing_written(state: &Arc<AppState>, stores: &Stores, session: &str) {
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert!(
            state
                .runtime
                .list(&RunFilter::default())
                .await
                .expect("the run store lists runs")
                .is_empty()
        );
        assert_eq!(
            stores
                .journals
                .latest(&SessionId::from_name(session_id(session)))
                .await
                .expect("the journal store answers"),
            None
        );
    }
}

/// Starts whose `history` is `session`: the run's history is read from its
/// session's journal, and a body that is not one user message is refused.
mod session_history {
    use wiremock::{Mock, MockServer, ResponseTemplate, matchers::any};

    use super::*;

    /// A model that answers every request with the text `answer`, streamed
    /// as OpenAI chat completion chunks.
    async fn model_stand_in() -> MockServer {
        let chunks = [
            json!({ "index": 0, "delta": { "role": "assistant", "content": "answer" }, "finish_reason": null }),
            json!({ "index": 0, "delta": {}, "finish_reason": "stop" }),
        ];
        let mut body: String = chunks
            .iter()
            .map(|delta| {
                let chunk = json!({
                    "id": "c1",
                    "object": "chat.completion.chunk",
                    "created": 0,
                    "model": "gpt-4o-mini",
                    "choices": [delta],
                });
                format!("data: {chunk}\n\n")
            })
            .collect();
        body.push_str("data: [DONE]\n\n");
        let model = MockServer::start().await;
        Mock::given(any())
            .respond_with(ResponseTemplate::new(200).set_body_raw(body, "text/event-stream"))
            .mount(&model)
            .await;
        model
    }

    /// Each message of a model request as its role and its text.
    fn roles_and_texts(request: &Value) -> Vec<(String, String)> {
        request["messages"]
            .as_array()
            .expect("the request has messages")
            .iter()
            .map(|message| {
                let text = match &message["content"] {
                    Value::String(text) => text.clone(),
                    content => content[0]["text"].as_str().unwrap_or_default().to_owned(),
                };
                (
                    message["role"].as_str().unwrap_or_default().to_owned(),
                    text,
                )
            })
            .collect()
    }

    /// The given run's `Accepted`, as the journal store holds it.
    async fn journaled_accepted(stores: &Stores, summary: &Value) -> Value {
        let run = run_in(summary);
        stores
            .journals
            .read(
                &session_id(&session_in(summary)),
                seq(1),
                seq(u64::MAX),
                usize::MAX,
            )
            .await
            .expect("the journal store reads")
            .into_iter()
            .find_map(|entry| match entry {
                JournalEntry::Event(event) if event.run_id == Some(run) => {
                    match serde_json::to_value(&*event).expect("an event is JSON") {
                        accepted if accepted["payload"]["event"]["type"] == "accepted" => {
                            Some(accepted["payload"]["event"].clone())
                        }
                        _ => None,
                    }
                }
                _ => None,
            })
            .expect("the run's Accepted is in the journal store")
    }

    /// A start with `history` `session` and one user message sends the model
    /// the session's conversation before its prompt: the earlier run's
    /// prompt, by its author, and its answer. Its `Accepted` journals the
    /// source and no history.
    #[tokio::test]
    async fn a_start_from_the_session_sends_the_model_the_sessions_conversation() {
        let model = model_stand_in().await;
        let stores = Stores::new();
        let state = super::run_mcp_servers::state_with(
            super::run_instructions::config_against(&model),
            &stores,
        );

        let first = accepted_summary(
            post_start(
                &state,
                &json!({
                    "messages": [{ "role": "user", "content": "q1", "name": "U1" }],
                    "session_id": "kept",
                }),
            )
            .await,
        )
        .await;
        ended(&state, run_in(&first)).await;
        let second = accepted_summary(
            post_start(
                &state,
                &json!({
                    "messages": [{ "role": "user", "content": "q2", "name": "U2" }],
                    "session_id": "kept",
                    "history": "session",
                }),
            )
            .await,
        )
        .await;
        assert_eq!(
            ended(&state, run_in(&second)).await.run().status,
            RunStatus::Finished
        );

        let requests = model
            .received_requests()
            .await
            .expect("the stand-in records requests");
        let second_request: Value =
            serde_json::from_slice(&requests[1].body).expect("a JSON request");
        let expected: Vec<(String, String)> = [
            ("system", "You answer."),
            ("user", "U1: q1"),
            ("assistant", "answer"),
            ("user", "U2: q2"),
        ]
        .into_iter()
        .map(|(role, text)| (role.to_owned(), text.to_owned()))
        .collect();
        assert_eq!(roles_and_texts(&second_request), expected);

        let accepted = journaled_accepted(&stores, &second).await;
        assert_eq!(accepted["history_source"], "session", "{accepted}");
        assert_eq!(accepted["prompt"], "q2", "{accepted}");
        assert_eq!(accepted["prompt_author"], "U2", "{accepted}");
        assert!(accepted.get("history").is_none(), "{accepted}");
        let first_accepted = journaled_accepted(&stores, &first).await;
        assert!(
            first_accepted.get("history_source").is_none(),
            "{first_accepted}"
        );
    }

    /// A `history` other than `supplied` or `session`, and with `session`
    /// any `messages` but one user message, are a 400 as the body is read:
    /// no run starts and the session's journal stays empty.
    #[tokio::test]
    async fn a_history_body_that_is_not_one_user_message_is_400_and_writes_nothing() {
        let stores = Stores::new();
        let state = answering_state(&stores);
        let user = |text: &str| json!({ "role": "user", "content": text });
        let call = json!({
            "role": "assistant",
            "content": null,
            "tool_calls": [{
                "id": "call_1",
                "type": "function",
                "function": { "name": "lookup", "arguments": "{}" },
            }],
        });
        let answer = json!({ "role": "tool", "tool_call_id": "call_1", "content": "42" });
        for (history, messages, why) in [
            (
                json!("saved"),
                json!([user("q")]),
                "`history` takes `supplied` or `session`",
            ),
            (
                json!(5),
                json!([user("q")]),
                "`history` takes `supplied` or `session`",
            ),
            (
                json!("session"),
                json!([{ "role": "assistant", "content": "earlier" }]),
                "this start's message is `assistant`",
            ),
            (
                json!("session"),
                json!([{ "role": "system", "content": "be brief" }]),
                "this start's message is `system`",
            ),
            (
                json!("session"),
                json!([user("before"), user("q")]),
                "this start sends 2 messages",
            ),
            (json!("session"), json!([]), "this start sends 0 messages"),
            (
                json!("session"),
                json!([user("q"), call, answer]),
                "this start sends 3 messages",
            ),
        ] {
            let (status, message, kind) = refusal(
                post_start(
                    &state,
                    &json!({
                        "messages": messages,
                        "history": history,
                        "session_id": "refused-history",
                    }),
                )
                .await,
            )
            .await;
            assert_eq!(status, StatusCode::BAD_REQUEST, "{message}");
            assert_eq!(kind, "invalid_request_error", "{message}");
            assert!(message.contains(why), "{why}: {message}");
        }
        assert!(
            state
                .runtime
                .list(&RunFilter::default())
                .await
                .expect("the run store lists runs")
                .is_empty()
        );
        let session = SessionId::from_name(session_id("refused-history"));
        assert!(
            stores
                .journals
                .read(&session, seq(1), seq(u64::MAX), usize::MAX)
                .await
                .expect("the journal store reads")
                .is_empty()
        );
    }
}
