//! The served contract the tests call: a runtime over scripted agents,
//! served over Connect on a local port, and a generated client.

use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use aura::hitl::PendingApprovals;
use aura::runtime::{AgentForRun, AgentRuntime, RigBuilderPreparer, RuntimeStores};
use aura::session_store::{
    InMemoryJournalStore, InMemoryRunStore, InMemorySkillInvocationStore, JournalEntry,
    JournalStore, RunDetails, RunFacts, RunFilter, RunStatus, RunStore, SessionFilter, SessionRuns,
    SessionStoreError, StoreFault,
};
use aura::stream_events::EmittingAgent;
use aura::{FinalResponseInfo, RunId, StreamItem};
use aura_events::agent::{AgentEvent, AgentEventPayload};
use aura_events::idempotency::IdempotencyKey;
use aura_events::run::{SessionEvent, SessionEventPayload};
use aura_events::{SequenceNumber, SessionEventId, SessionId, Timestamp, ToolCallId, ToolName};
use aura_runtime_proto::aura::runtime::v1 as pb;
use aura_runtime_proto::aura::runtime::v1::__buffa::oneof::follow_run_response::Item as FollowItem;
use aura_runtime_service::{AuraRuntimeService, RunWebhooks, ServiceState, WebhookRefusal};
use aura_test_utils::mock_agent::{MockAgent, Step, items};
use base64::Engine as _;
use connectrpc::ConnectError;
use connectrpc::client::{CallOptions, ClientConfig, HttpClient};
use serde_json::Value;
use tokio::sync::Semaphore;
use tokio_util::sync::CancellationToken;

/// The agent that answers "Hello, world.".
pub const ANSWERER: &str = "answerer";
/// The agent that says it is working, then waits for ever and does not
/// notice a stop, so a stopped run of it stays stopping until the runtime
/// drops its stream.
pub const WAITER: &str = "waiter";
/// The agent that answers as `answerer` does, taking a permit from the
/// served gate before its run starts and another before it answers, so a
/// test decides when its run leaves preparing and when it leaves running.
pub const GATED: &str = "gated";

/// The agent whose provider refuses the request.
pub const FAILING: &str = "failing";

/// The agent that says it will look, then calls the client tool `lookup`
/// as `call_1` with `{"q":"x"}`, and yields to its client, as an agent
/// whose model calls a client tool does.
pub const CALLER: &str = "caller";

/// The agent that reasons, starts the tool `list_files` as `call_1`, then
/// answers "Hello, world." as `answerer` does.
pub const REASONER: &str = "reasoner";

/// The agent that sends [`CHATTY_EVENTS`] reasoning events of
/// [`CHATTY_EVENT_BYTES`] bytes each, one after another with no pause, then
/// answers as `answerer` does.
pub const CHATTY: &str = "chatty";

/// How many reasoning events a `chatty` run sends: twice what the runtime
/// buffers for each reader of every run's events.
pub const CHATTY_EVENTS: usize = 2 * aura::runtime::RUN_EVENTS_CAPACITY;

/// The size of each reasoning event's content a `chatty` run sends.
pub const CHATTY_EVENT_BYTES: usize = 4096;

/// How long a test waits for a stream or a run before it fails.
pub const PATIENCE: Duration = Duration::from_secs(10);

pub type Client = pb::RuntimeServiceClient<HttpClient>;

/// A runtime served over the contract on a local port.
pub struct Served {
    pub client: Client,
    /// The URL the contract is served at.
    pub url: String,
    pub runtime: Arc<AgentRuntime>,
    pub shutting_down: CancellationToken,
    /// The permits `gated` runs wait for.
    pub gate: Arc<Semaphore>,
    server: tokio::task::JoinHandle<()>,
}

impl Drop for Served {
    fn drop(&mut self) {
        self.server.abort();
    }
}

pub fn config(name: &str) -> aura_config::Config {
    aura_config::load_config_from_str(&format!(
        "[agent]\nname = \"{name}\"\nsystem_prompt = \"p\"\n\n\
         [agent.llm]\nprovider = \"openai\"\napi_key = \"test-key\"\nmodel = \"gpt-4o\"\n"
    ))
    .expect("the test config parses")
}

fn agent_for(run: RunId, agent: MockAgent) -> AgentForRun {
    AgentForRun {
        agent: Arc::new(agent.for_run(run).with_run_context()),
        attribution: EmittingAgent::single_agent(),
    }
}

fn final_response(content: &str, input: u64, output: u64) -> Step {
    Step::item(Ok(StreamItem::Final(FinalResponseInfo {
        content: content.to_owned(),
        usage: rig::completion::Usage {
            input_tokens: input,
            output_tokens: output,
            total_tokens: input + output,
        },
        cache_usage: None,
    })))
}

fn answering_steps() -> Vec<Step> {
    vec![
        Step::item(items::text("Hello")),
        Step::item(items::text(", world.")),
        final_response("Hello, world.", 12, 5),
    ]
}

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

/// Waits for a permit from the given gate and keeps it.
async fn pass(gate: Arc<Semaphore>) {
    gate.acquire()
        .await
        .expect("the gate is never closed")
        .forget();
}

/// The agent each run gets, by its config's name.
fn agent_named(config: &aura_config::Config, run: RunId, gate: &Arc<Semaphore>) -> AgentForRun {
    match config.agent.name.as_str() {
        WAITER => agent_for(
            run,
            MockAgent::scripted(vec![
                Step::item(items::text("Working")),
                Step::effect(|_| std::future::pending::<()>()),
            ]),
        ),
        GATED => {
            let before_started = Arc::clone(gate);
            let after_started = Arc::clone(gate);
            let mut steps = vec![Step::effect(move |_| pass(Arc::clone(&after_started)))];
            steps.extend(answering_steps());
            agent_for(
                run,
                MockAgent::scripted(steps)
                    .on_stream_start(move |_| pass(Arc::clone(&before_started))),
            )
        }
        FAILING => agent_for(
            run,
            MockAgent::scripted(vec![Step::item(Err("429 Too Many Requests".into()))]),
        ),
        CALLER => agent_for(
            run,
            MockAgent::scripted(vec![
                Step::item(items::text("Let me look.")),
                Step::item(items::tool_call("call_1", "lookup", r#"{"q":"x"}"#)),
                Step::item(items::tool_result(
                    "call_1",
                    &format!("\"{}\"", aura::PASSTHROUGH_MARKER),
                )),
                Step::item(Err("the run yields to its client's tool".into())),
            ]),
        ),
        CHATTY => {
            let mut steps = vec![Step::effect(|_| async {
                let content = "x".repeat(CHATTY_EVENT_BYTES);
                for _ in 0..CHATTY_EVENTS {
                    aura::run_context::emit(AgentEvent::single_agent(
                        AgentEventPayload::Reasoning {
                            content: content.clone(),
                            task_id: None,
                        },
                    ))
                    .await;
                }
            })];
            steps.extend(answering_steps());
            agent_for(run, MockAgent::scripted(steps))
        }
        REASONER => {
            let mut steps = vec![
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
            ];
            steps.extend(answering_steps());
            agent_for(run, MockAgent::scripted(steps))
        }
        _ => agent_for(run, MockAgent::scripted(answering_steps())),
    }
}

/// The stores of a runtime that keeps everything in memory, with the given
/// journal store.
pub fn stores_with_journals(journals: Arc<dyn JournalStore>) -> RuntimeStores {
    RuntimeStores {
        runs: Arc::new(InMemoryRunStore::new()),
        journals,
        skills: Arc::new(InMemorySkillInvocationStore::new()),
    }
}

/// Serves the agents `answerer`, `waiter`, `gated`, `failing`, `reasoner`
/// and `other` (which answers as `answerer` does), with no default agent,
/// over in-memory stores.
pub async fn serve() -> Served {
    serve_with(RuntimeStores::in_memory()).await
}

pub async fn serve_with(stores: RuntimeStores) -> Served {
    serve_scripted(
        vec![
            config(ANSWERER),
            config(WAITER),
            config(GATED),
            config(FAILING),
            config(REASONER),
            config("other"),
        ],
        stores,
    )
    .await
}

/// Serves scripted agents of the given configs over the given stores. Each
/// config's agent is scripted by its name as [`serve`]'s are, and one of
/// any other name answers as `answerer` does.
pub async fn serve_scripted(configs: Vec<aura_config::Config>, stores: RuntimeStores) -> Served {
    serve_scripted_with_webhooks(configs, stores, Arc::new(NoWebhooks)).await
}

/// Serves scripted agents of the given configs over the given stores, as
/// [`serve_scripted`] does, with the given webhooks.
pub async fn serve_scripted_with_webhooks(
    configs: Vec<aura_config::Config>,
    stores: RuntimeStores,
    run_webhooks: Arc<dyn RunWebhooks>,
) -> Served {
    let configs = Arc::new(configs);
    let gate = Arc::new(Semaphore::new(0));
    let runtime = Arc::new(AgentRuntime::over_agents(
        Arc::clone(&configs),
        None,
        stores,
        {
            let gate = Arc::clone(&gate);
            move |config, run| Ok(agent_named(config, run, &gate))
        },
    ));
    serve_runtime(
        runtime,
        PendingApprovals::new(),
        configs,
        gate,
        run_webhooks,
    )
    .await
}

/// Serves the agents of the given configs, each prepared from its config
/// as the server prepares one, over in-memory stores.
pub async fn serve_configured_agents(configs: Vec<aura_config::Config>) -> Served {
    let configs = Arc::new(configs);
    let pending_approvals = PendingApprovals::new();
    let runtime = Arc::new(AgentRuntime::new(
        RigBuilderPreparer::new(Arc::clone(&configs), pending_approvals.clone()),
        RuntimeStores::in_memory(),
    ));
    serve_runtime(
        runtime,
        pending_approvals,
        configs,
        Arc::new(Semaphore::new(0)),
        Arc::new(NoWebhooks),
    )
    .await
}

/// Serves the given runtime, whose agents park the calls they gate in the
/// given approvals, with the given webhooks.
async fn serve_runtime(
    runtime: Arc<AgentRuntime>,
    pending_approvals: PendingApprovals,
    configs: Arc<Vec<aura_config::Config>>,
    gate: Arc<Semaphore>,
    run_webhooks: Arc<dyn RunWebhooks>,
) -> Served {
    let shutting_down = CancellationToken::new();
    let service = AuraRuntimeService::new(ServiceState {
        runtime: Arc::clone(&runtime),
        pending_approvals,
        agent_configs: configs,
        default_agent: None,
        streaming_timeout: None,
        shutting_down: shutting_down.clone(),
        debug_provider_errors: false,
        run_webhooks,
    });
    let bound = connectrpc::Server::bind("127.0.0.1:0")
        .await
        .expect("a local port");
    let address = bound.local_addr().expect("the port's address");
    let router = service.router();
    let server = tokio::spawn(async move {
        bound.serve(router).await.expect("the server serves");
    });
    let url = format!("http://{address}");
    let client = pb::RuntimeServiceClient::new(
        HttpClient::plaintext(),
        ClientConfig::new(url.parse().expect("the server's address is a URI")),
    );
    Served {
        client,
        url,
        runtime,
        shutting_down,
        gate,
        server,
    }
}

/// Webhooks of a server that posts to none, as one with no webhook
/// allowlist: any `x-aura-webhook` header is refused.
pub struct NoWebhooks;

/// The words [`NoWebhooks`] refuses a webhook with.
pub const NO_WEBHOOKS: &str = "this server posts to no webhook";

impl RunWebhooks for NoWebhooks {
    fn webhooks_from_headers(
        &self,
        headers: &http::HeaderMap,
    ) -> Result<Vec<aura_events::webhooks::Webhook>, WebhookRefusal> {
        if headers.contains_key(aura_runtime_proto::WEBHOOK_HEADER) {
            return Err(NO_WEBHOOKS.into());
        }
        Ok(Vec::new())
    }

    fn follow_run<'a>(
        &'a self,
        _snapshot: &'a aura::runtime::RunSnapshot,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = ()> + Send + 'a>> {
        // A run this server took no webhook for names none to post to.
        Box::pin(std::future::ready(()))
    }
}

pub fn user(content: &str) -> pb::ChatMessage {
    pb::ChatMessage {
        role: pb::ChatRole::CHAT_ROLE_USER.into(),
        content: Some(content.to_owned()),
        ..Default::default()
    }
}

/// A start of the given agent with one prompt.
pub fn start_of(agent: &str) -> pb::StartRunRequest {
    pb::StartRunRequest {
        messages: vec![user("Say hello")],
        agent: Some(agent.to_owned()),
        ..Default::default()
    }
}

/// A start of the given agent on the session the given name gives.
pub fn start_on(agent: &str, session: &str) -> pb::StartRunRequest {
    pb::StartRunRequest {
        session_id: Some(session.to_owned()),
        ..start_of(agent)
    }
}

impl Served {
    pub async fn start(&self, request: pb::StartRunRequest) -> pb::Run {
        self.client
            .start_run(request)
            .await
            .expect("the start is accepted")
            .into_owned()
            .run
            .into_option()
            .expect("the start answers with the run")
    }

    /// Follows the run to the stream's end, or to its refusal.
    pub async fn follow(
        &self,
        request: pb::FollowRunRequest,
    ) -> Result<Vec<pb::FollowRunResponse>, ConnectError> {
        self.follow_with(request, CallOptions::default()).await
    }

    /// Follows the run with the given call options to the stream's end, or
    /// to its refusal.
    pub async fn follow_with(
        &self,
        request: pb::FollowRunRequest,
        options: CallOptions,
    ) -> Result<Vec<pb::FollowRunResponse>, ConnectError> {
        tokio::time::timeout(PATIENCE, async {
            let mut stream = self
                .client
                .follow_run_with_options(request, options)
                .await?;
            let mut messages = Vec::new();
            while let Some(message) = stream.message().await? {
                messages.push(message.to_owned_message());
            }
            Ok(messages)
        })
        .await
        .expect("the stream ends in time")
    }

    /// Waits until the run's facts have the given status.
    pub async fn wait_for_status(&self, run: &str, status: RunStatus) {
        self.wait_for_run(run, |facts| facts.status == status).await;
    }

    /// Waits until the run's facts have the given status and the given
    /// number for its latest event.
    pub async fn wait_for_status_and_latest_event(&self, run: &str, status: RunStatus, seq: u64) {
        self.wait_for_run(run, |facts| {
            facts.status == status && facts.latest_event.seq.get() == seq
        })
        .await;
    }

    async fn wait_for_run(&self, run: &str, is_reached: impl Fn(&RunDetails) -> bool) {
        let run: RunId = run.parse().expect("a run id");
        tokio::time::timeout(PATIENCE, async {
            loop {
                let snapshot = self.runtime.run(&run).await.expect("the store answers");
                if snapshot.is_some_and(|snapshot| is_reached(snapshot.facts().run())) {
                    return;
                }
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .unwrap_or_else(|_| panic!("run {run} never reached what the test waits for"));
    }
}

/// The next message of a server stream, read within [`PATIENCE`]; `None`
/// once the stream has ended.
#[macro_export]
macro_rules! next_message {
    ($stream:expr) => {
        tokio::time::timeout($crate::support::PATIENCE, $stream.message())
            .await
            .expect("a message or the end in time")
            .expect("the stream sends no error")
            .map(|message| message.to_owned_message())
    };
}

/// The event a followed message carries, as an `EventRef` names it.
pub fn event_ref_of(message: &pb::FollowRunResponse) -> pb::EventRef {
    let Some(FollowItem::Event(event)) = &message.item else {
        panic!("not an event: {message:?}");
    };
    pb::EventRef {
        id: event.id.clone(),
        seq: event.seq,
        ..Default::default()
    }
}

/// Checks that the given JSON, normalized, is `expected`, with `replaced`
/// values replaced.
#[track_caller]
pub fn assert_normalized(actual: Value, expected: Value, replaced: usize) {
    let (actual, replaced_in_actual) = normalized(actual);
    assert_eq!(
        actual,
        expected,
        "\nactual:\n{}",
        serde_json::to_string_pretty(&actual).expect("JSON writes")
    );
    assert_eq!(replaced_in_actual, replaced, "the values replaced");
}

pub fn follow_from_start(run: &pb::Run) -> pb::FollowRunRequest {
    pb::FollowRunRequest {
        run_id: run.run_id.clone(),
        ..Default::default()
    }
}

/// The code and the `ErrorDetail.type` word of a refusal.
pub fn refusal(error: &ConnectError) -> (connectrpc::ErrorCode, String) {
    assert_eq!(error.details.len(), 1, "one error detail: {error:?}");
    let detail = &error.details[0];
    assert_eq!(detail.type_url, "aura.runtime.v1.ErrorDetail");
    let encoded = detail.value.as_deref().expect("the detail has a value");
    let bytes = base64::engine::general_purpose::STANDARD_NO_PAD
        .decode(encoded.trim_end_matches('='))
        .expect("the detail is base64");
    let detail = <pb::ErrorDetail as buffa::Message>::decode_from_slice(&bytes)
        .expect("the detail is an ErrorDetail");
    (error.code, detail.r#type)
}

/// The JSON of the given messages, as proto3 JSON writes them.
pub fn json_of<M: serde::Serialize>(messages: &[M]) -> Value {
    serde_json::to_value(messages).expect("messages write as JSON")
}

/// The given JSON with each value that differs from one run of a test to
/// the next replaced, by the field it is in:
///
/// - an event's `id` (an object holding `seq`): `<event N>`;
/// - an observer's `id`: `<observer N>`;
/// - `runId`, `currentRun`, `lastRun`, `nextCursor`: `<run N>`;
/// - `sessionId`: `<session N>`;
/// - `atUnixMs`, `startedAtUnixMs`, `endedAtUnixMs`: `<time>`;
/// - `durationMs`: `<elapsed>`.
///
/// `N` counts the distinct values of each kind in the order they first
/// appear, so a value that repeats keeps its name. Returns the JSON and how
/// many values were replaced.
pub fn normalized(value: Value) -> (Value, usize) {
    let mut names = Names::default();
    let value = names.normalize(value, None);
    (value, names.replaced)
}

#[derive(Default)]
struct Names {
    seen: HashMap<(&'static str, String), String>,
    counts: HashMap<&'static str, usize>,
    replaced: usize,
}

impl Names {
    fn name(&mut self, kind: &'static str, value: &Value) -> Value {
        let Some(text) = value.as_str() else {
            panic!("a {kind} that is not text: {value}");
        };
        self.replaced += 1;
        let key = (kind, text.to_owned());
        if let Some(name) = self.seen.get(&key) {
            return Value::String(name.clone());
        }
        let count = self.counts.entry(kind).or_default();
        *count += 1;
        let name = format!("<{kind} {count}>");
        self.seen.insert(key, name.clone());
        Value::String(name)
    }

    fn fixed(&mut self, placeholder: &str) -> Value {
        self.replaced += 1;
        Value::String(placeholder.to_owned())
    }

    fn normalize(&mut self, value: Value, parent_key: Option<&str>) -> Value {
        match value {
            Value::Object(fields) => {
                let is_event = fields.contains_key("seq");
                let is_observer = parent_key == Some("observer");
                fields
                    .into_iter()
                    .map(|(key, value)| {
                        let value = match key.as_str() {
                            "id" if is_observer => self.name("observer", &value),
                            "id" if is_event => self.name("event", &value),
                            "runId" | "currentRun" | "lastRun" | "nextCursor" => {
                                self.name("run", &value)
                            }
                            "sessionId" => self.name("session", &value),
                            "atUnixMs" | "startedAtUnixMs" | "endedAtUnixMs" => {
                                self.fixed("<time>")
                            }
                            "durationMs" => self.fixed("<elapsed>"),
                            _ => self.normalize(value, Some(key.as_str())),
                        };
                        (key, value)
                    })
                    .collect()
            }
            Value::Array(items) => Value::Array(
                items
                    .into_iter()
                    .map(|item| self.normalize(item, parent_key))
                    .collect(),
            ),
            other => other,
        }
    }
}

/// A journal store that fails every read of more than one entry once it is
/// armed, so a run's events cannot be read while a single event still can.
pub struct JournalStoreFailingRangeReads {
    inner: InMemoryJournalStore,
    armed: AtomicBool,
}

impl JournalStoreFailingRangeReads {
    pub fn new() -> Self {
        Self {
            inner: InMemoryJournalStore::new(),
            armed: AtomicBool::new(false),
        }
    }

    pub fn arm(&self) {
        self.armed.store(true, Ordering::SeqCst);
    }
}

#[async_trait::async_trait]
impl JournalStore for JournalStoreFailingRangeReads {
    async fn append(
        &self,
        session: &SessionId,
        expected: Option<SequenceNumber>,
        id: SessionEventId,
        run_id: Option<RunId>,
        at: Timestamp,
        payload: SessionEventPayload,
    ) -> Result<Arc<SessionEvent>, SessionStoreError> {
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
        if self.armed.load(Ordering::SeqCst) && from < to {
            return Err(SessionStoreError::Request {
                reason: "range reads fail in this test".to_owned(),
            });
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

/// A journal store that refuses every append while it is armed, as a store
/// that a later try can get through to would, and answers every read.
pub struct JournalStoreRefusingAppends {
    inner: InMemoryJournalStore,
    armed: AtomicBool,
}

impl JournalStoreRefusingAppends {
    pub fn new() -> Self {
        Self {
            inner: InMemoryJournalStore::new(),
            armed: AtomicBool::new(false),
        }
    }

    pub fn arm(&self) {
        self.armed.store(true, Ordering::SeqCst);
    }

    pub fn disarm(&self) {
        self.armed.store(false, Ordering::SeqCst);
    }
}

#[async_trait::async_trait]
impl JournalStore for JournalStoreRefusingAppends {
    async fn append(
        &self,
        session: &SessionId,
        expected: Option<SequenceNumber>,
        id: SessionEventId,
        run_id: Option<RunId>,
        at: Timestamp,
        payload: SessionEventPayload,
    ) -> Result<Arc<SessionEvent>, SessionStoreError> {
        if self.armed.load(Ordering::SeqCst) {
            return Err(SessionStoreError::Recoverable(StoreFault::new(
                std::io::Error::other("appends fail in this test"),
            )));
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

/// A run store that refuses every read of a run by its id once it is armed,
/// as a store that a later try can get through to would, and answers every
/// other call.
pub struct RunStoreFailingRunReads {
    inner: InMemoryRunStore,
    armed: AtomicBool,
}

impl RunStoreFailingRunReads {
    pub fn new() -> Self {
        Self {
            inner: InMemoryRunStore::new(),
            armed: AtomicBool::new(false),
        }
    }

    pub fn arm(&self) {
        self.armed.store(true, Ordering::SeqCst);
    }
}

#[async_trait::async_trait]
impl RunStore for RunStoreFailingRunReads {
    async fn put(&self, facts: &RunFacts) -> Result<(), SessionStoreError> {
        self.inner.put(facts).await
    }

    async fn get(&self, run: &RunId) -> Result<Option<RunFacts>, SessionStoreError> {
        if self.armed.load(Ordering::SeqCst) {
            return Err(SessionStoreError::Recoverable(StoreFault::new(
                std::io::Error::other("run reads fail in this test"),
            )));
        }
        self.inner.get(run).await
    }

    async fn list(&self, filter: &RunFilter) -> Result<Vec<RunFacts>, SessionStoreError> {
        self.inner.list(filter).await
    }

    async fn run_with_idempotency_key(
        &self,
        key: &IdempotencyKey,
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

/// A journal store that, once armed with a number, reads the entry at that
/// number as one this binary cannot decode, holding the event's stored
/// form, and ends a read that goes past it there, as a store that lost the
/// entries after it would.
pub struct JournalStoreWithAnUndecodableEntry {
    inner: InMemoryJournalStore,
    undecodable: std::sync::Mutex<Option<SequenceNumber>>,
}

impl JournalStoreWithAnUndecodableEntry {
    pub fn new() -> Self {
        Self {
            inner: InMemoryJournalStore::new(),
            undecodable: std::sync::Mutex::new(None),
        }
    }

    pub fn arm(&self, seq: SequenceNumber) {
        *self.undecodable.lock().expect("the lock") = Some(seq);
    }
}

#[async_trait::async_trait]
impl JournalStore for JournalStoreWithAnUndecodableEntry {
    async fn append(
        &self,
        session: &SessionId,
        expected: Option<SequenceNumber>,
        id: SessionEventId,
        run_id: Option<RunId>,
        at: Timestamp,
        payload: SessionEventPayload,
    ) -> Result<Arc<SessionEvent>, SessionStoreError> {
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
        let entries = self.inner.read(session, from, to, limit).await?;
        let Some(undecodable) = *self.undecodable.lock().expect("the lock") else {
            return Ok(entries);
        };
        let reads_past_it = from <= undecodable && undecodable < to;
        Ok(entries
            .into_iter()
            .take_while(|entry| !reads_past_it || entry.seq() <= undecodable)
            .map(|entry| match entry {
                JournalEntry::Event(event) if event.seq == undecodable => {
                    JournalEntry::Undecodable {
                        seq: event.seq,
                        raw: serde_json::to_vec(
                            &aura::session_store::stored_json_from_event(&event)
                                .expect("an event writes as JSON"),
                        )
                        .expect("JSON writes")
                        .into(),
                    }
                }
                other => other,
            })
            .collect())
    }

    async fn latest(
        &self,
        session: &SessionId,
    ) -> Result<Option<SequenceNumber>, SessionStoreError> {
        self.inner.latest(session).await
    }
}
