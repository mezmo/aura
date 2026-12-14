//! Runtime tests, with two kinds of agent. A real prepared agent over a
//! scripted model shows what a run journals. A fake agent that follows a list
//! of steps drives a run into each way it can end.

use std::collections::VecDeque;
use std::time::Duration;

use async_trait::async_trait;
use aura_events::agent::{AgentEvent, AgentEventPayload};
use aura_events::run::{
    LifecycleEvent, RunMetadata, SessionEvent, SessionEventPayload, SessionEventRef,
};
use aura_events::{
    AgentScopeWire, ApprovalCompleted, ApprovalOriginWire, ApprovalOutcomeWire, ApprovalRequested,
    SequenceNumber, SessionEventId, TokenCount, TokenUsage,
};
use rig::completion::Message;
use tokio::sync::Notify;

use aura_events::run::CancelCause;

use super::prepare::{PrepareRequest, PreparedForRun};
use super::record::RunRecord;
use super::task::{MCP_CLOSE_TIMEOUT, STOP_GRACE};
use super::*;
use crate::builder::test_support::prepared_agent;
use crate::builder::{ClientTool, no_run_tools};
use crate::config::SkillConfig;
use crate::error::BuilderError;
use crate::forwarded_headers::ForwardedHeaders;
use crate::hitl::DecisionId;
use crate::journal::{RETRY_FIRST_WAIT, RETRY_LONGEST_WAIT};
use crate::orchestration::{ScriptedCompletionModel, ScriptedTurn};
use crate::passthrough_tool::PASSTHROUGH_MARKER;
use crate::provider_agent::{
    ProviderAgent, StreamError, StreamItem, StreamedUserContent, ToolResult, ToolResultKind,
};
use crate::run_context::{Attendance, RunContext};
use crate::session_store::{
    FaultInjectingStore, InMemoryEventBus, JournalEntry, SessionFilter, SessionRuns, SkillLogKey,
    StoreFault,
};
use crate::streaming::{AgentRun, RunOptions, StreamingAgent};
use crate::streaming_request_hook::UsageState;
use aura_events::McpServerStatus;

mod authors;
mod completion;
mod events_of_every_run;
mod follow;
mod idempotency;
mod instructions;
mod introspect;
mod lanes;
mod lifecycle;
mod lost_ownership;
mod observe;
mod observers_reset;
mod operator_events;
mod queue;
mod refusals;
mod session_history;
mod starts;
mod tool_limits;

// ---------------------------------------------------------------------------
// Test agents
// ---------------------------------------------------------------------------

/// The prompt and history a [`FakeAgent`]'s `stream` was given.
#[derive(Clone, Debug)]
struct StreamedInput {
    prompt: String,
    history: Vec<Message>,
}

/// One step of a [`FakeAgent`]'s run.
#[derive(Clone)]
enum Step {
    /// Emits an event on the run's channel.
    Emit(Box<AgentEventPayload>),
    /// Sends an event as an item on the run's stream, the way the
    /// orchestrator sends its own events.
    EmitItem(Box<AgentEventPayload>),
    /// Waits for the gate, or for the run to be cancelled.
    Wait(Arc<Notify>),
    /// Waits forever, whatever happens to the run.
    Stall,
    /// Makes the agent's `cancel_and_close_mcp` never return.
    CloseHangs,
    /// Makes an MCP call, which returns only once the run's MCP calls are
    /// cancelled.
    McpCall,
    /// Calls a tool the client executes.
    ClientToolCall,
    /// Yields an item.
    Item(Box<StreamItem>),
    /// Bills one provider turn that produced text.
    Bill { prompt: u64, completion: u64 },
    /// Panics.
    Panic,
}

/// A streaming agent that follows a script of steps.
struct FakeAgent {
    run_id: RunId,
    steps: Vec<Step>,
    skills: Vec<SkillConfig>,
    servers: Vec<McpServerStatus>,
    context_window: Option<u64>,
    /// Whether reading the context window panics after its first read, the
    /// one the run's opening `SessionInfo` makes.
    context_window_panics_at_close: bool,
    /// How many times the context window was read.
    context_window_reads: std::sync::atomic::AtomicUsize,
    /// Every `cancel_and_close_mcp` call: the request id and the reason.
    closed: Arc<Mutex<Vec<(String, String)>>>,
    /// Woken by `cancel_and_close_mcp`.
    mcp_cancelled: Arc<Notify>,
    /// The run's attendance as each `stream` call saw it.
    attended: Arc<Mutex<Vec<Attendance>>>,
    /// A gate `stream` waits on before it returns.
    opening: Option<Arc<Notify>>,
    /// The prompt and history each `stream` call was given.
    streamed: Arc<Mutex<Vec<StreamedInput>>>,
}

#[async_trait]
impl StreamingAgent for FakeAgent {
    fn get_provider_info(&self) -> (&str, &str) {
        ("fake", "model")
    }

    fn run_id(&self) -> RunId {
        self.run_id
    }

    async fn stream(
        &self,
        query: &str,
        chat_history: Vec<Message>,
        options: RunOptions,
        _request_id: &str,
    ) -> AgentRun {
        self.streamed.lock().unwrap().push(StreamedInput {
            prompt: query.to_owned(),
            history: chat_history,
        });
        let attendance = options.attendance();
        let (_, cancel) = options.into_parts();
        let cancel = cancel.unwrap_or_default();
        let (run, events) = RunContext::channel_on(self.run_id, cancel.clone());
        run.attend(attendance);
        self.attended.lock().unwrap().push(run.attendance());
        if let Some(gate) = &self.opening {
            gate.notified().await;
        }
        let context = Arc::clone(&run);
        let steps = self.steps.clone();
        let token = cancel.clone();
        let mcp_cancelled = Arc::clone(&self.mcp_cancelled);
        let usage = UsageState::new();
        let counters = usage.clone();
        let items = async_stream::stream! {
            for step in steps {
                match step {
                    Step::Emit(payload) => {
                        run.emit(AgentEvent::single_agent(*payload)).await;
                    }
                    Step::EmitItem(payload) => {
                        yield Ok(StreamItem::AgentEvent(Box::new(AgentEvent::new(
                            aura_events::EmittingAgent::coordinator(),
                            *payload,
                        ))));
                    }
                    Step::Wait(gate) => {
                        // Rig ends a cancelled run's stream with an error item,
                        // so a run cancelled before the gate opens ends that way.
                        tokio::select! {
                            () = gate.notified() => {}
                            () = token.cancelled() => {
                                let error: StreamError = "fake run cancelled".into();
                                yield Err(error);
                                return;
                            }
                        }
                    }
                    Step::Stall => std::future::pending::<()>().await,
                    Step::CloseHangs => {}
                    // A tool call waits on its server whatever happens to the
                    // run's token, and returns, with an error, once the run's
                    // MCP calls are cancelled.
                    Step::McpCall => {
                        mcp_cancelled.notified().await;
                        let error: StreamError = "MCP call cancelled".into();
                        yield Err(error);
                    }
                    // The passthrough tool returns its marker, and the agent's
                    // hook then cancels the next turn so the client can run
                    // the tool. Rig yields that as an error, and runs the
                    // turn anyway if the stream is polled again.
                    Step::ClientToolCall => {
                        yield Ok(StreamItem::StreamUserItem(StreamedUserContent::ToolResult(
                            ToolResult {
                                id: "call-1".to_owned(),
                                call_id: None,
                                result: PASSTHROUGH_MARKER.to_owned(),
                                kind: ToolResultKind::Text,
                            },
                        )));
                        let error: StreamError = "prompt cancelled".into();
                        yield Err(error);
                    }
                    Step::Item(item) => yield Ok(*item),
                    // As the streaming hook and rig do for a turn that
                    // produced text: the turn goes on the run's usage
                    // counters, then its usage is yielded.
                    Step::Bill { prompt, completion } => {
                        counters.store_usage(prompt, completion, prompt + completion, false);
                        yield Ok(StreamItem::TurnUsage(
                            rig::completion::Usage {
                                input_tokens: prompt,
                                output_tokens: completion,
                                total_tokens: prompt + completion,
                            },
                            None,
                        ));
                    }
                    Step::Panic => panic!("the fake agent panicked"),
                }
            }
        };
        let items: futures::stream::BoxStream<'static, Result<StreamItem, StreamError>> =
            Box::pin(items);
        AgentRun::new(items, cancel, usage)
            .observed_by(events)
            .within(context)
    }

    fn context_window(&self) -> Option<u64> {
        let earlier_reads = self.context_window_reads.fetch_add(1, Ordering::SeqCst);
        assert!(
            !(self.context_window_panics_at_close && earlier_reads > 0),
            "reading the fake agent's context window panicked"
        );
        self.context_window
    }

    fn mcp_server_status(&self) -> Vec<McpServerStatus> {
        self.servers.clone()
    }

    fn skills(&self) -> &[SkillConfig] {
        &self.skills
    }

    async fn cancel_and_close_mcp(&self, request_id: &str, reason: &str) -> usize {
        self.closed
            .lock()
            .unwrap()
            .push((request_id.to_owned(), reason.to_owned()));
        self.mcp_cancelled.notify_one();
        if self
            .steps
            .iter()
            .any(|step| matches!(step, Step::CloseHangs))
        {
            std::future::pending::<()>().await;
        }
        0
    }
}

/// What one `prepare` call hands back.
enum Prepared {
    /// A prepared agent over a model playing these turns.
    Scripted(Vec<ScriptedTurn>),
    /// A prepared agent the test built itself.
    Ready(Arc<crate::builder::PreparedAgent>),
    /// A fake agent following these steps, attributed to the coordinator.
    Fake(Vec<Step>),
    /// A fake agent built from a `Fake`.
    Described(Fake),
    /// A failure to prepare.
    Fail(String),
}

/// A fake agent's steps, the agent its events are attributed to, and what it
/// reports about itself: its skills, MCP servers and context window.
struct Fake {
    steps: Vec<Step>,
    attribution: aura_events::EmittingAgent,
    skills: Vec<SkillConfig>,
    servers: Vec<McpServerStatus>,
    context_window: Option<u64>,
    /// Whether reading the agent's context window panics after the first
    /// read.
    context_window_panics_at_close: bool,
}

impl Fake {
    /// A fake standing in for a single agent.
    fn single(steps: Vec<Step>) -> Self {
        Self {
            steps,
            attribution: aura_events::EmittingAgent::single_agent(),
            skills: Vec::new(),
            servers: Vec::new(),
            context_window: None,
            context_window_panics_at_close: false,
        }
    }

    /// A fake standing in for an orchestrated run.
    fn coordinator(steps: Vec<Step>) -> Self {
        Self {
            attribution: aura_events::EmittingAgent::coordinator(),
            ..Self::single(steps)
        }
    }
}

/// A preparer with one config per agent name, handing back the agents a test
/// queued.
struct TestPreparer {
    configs: Vec<Config>,
    queued: Mutex<VecDeque<Prepared>>,
    /// A gate `prepare` waits on.
    gate: Option<Arc<Notify>>,
    /// The agent ids prepared, in order.
    prepared: Mutex<Vec<String>>,
    /// The config each `prepare` was given, in order.
    configs_given_to_prepare: Mutex<Vec<Config>>,
    /// The session and skill log each `prepare` was handed, in order.
    requests: Mutex<Vec<(SessionId, Option<SkillLogKey>)>>,
    /// What every fake agent's `cancel_and_close_mcp` was called with.
    closed: Arc<Mutex<Vec<(String, String)>>>,
    /// The attendance every fake agent's `stream` saw.
    attended: Arc<Mutex<Vec<Attendance>>>,
    /// A gate every fake agent's `stream` waits on before it returns.
    opening: Option<Arc<Notify>>,
    /// The prompt and history every fake agent's `stream` was given.
    streamed: Arc<Mutex<Vec<StreamedInput>>>,
}

impl TestPreparer {
    fn new(agents: &[&str], queued: Vec<Prepared>) -> Self {
        Self {
            configs: agents.iter().map(|name| config(name)).collect(),
            queued: Mutex::new(queued.into()),
            gate: None,
            prepared: Mutex::new(Vec::new()),
            configs_given_to_prepare: Mutex::new(Vec::new()),
            requests: Mutex::new(Vec::new()),
            closed: Arc::default(),
            attended: Arc::default(),
            opening: None,
            streamed: Arc::default(),
        }
    }

    fn gated(mut self, gate: Arc<Notify>) -> Self {
        self.gate = Some(gate);
        self
    }

    /// Makes every fake agent's `stream` wait for `gate` before it returns.
    fn opening_gated(mut self, gate: Arc<Notify>) -> Self {
        self.opening = Some(gate);
        self
    }

    fn fake(&self, run_id: RunId, fake: Fake) -> PreparedForRun {
        let Fake {
            steps,
            attribution,
            skills,
            servers,
            context_window,
            context_window_panics_at_close,
        } = fake;
        PreparedForRun::Built {
            agent: Arc::new(FakeAgent {
                run_id,
                steps,
                skills,
                servers,
                context_window,
                context_window_panics_at_close,
                context_window_reads: std::sync::atomic::AtomicUsize::new(0),
                closed: Arc::clone(&self.closed),
                mcp_cancelled: Arc::default(),
                attended: Arc::clone(&self.attended),
                opening: self.opening.clone(),
                streamed: Arc::clone(&self.streamed),
            }),
            attribution,
        }
    }
}

fn config(name: &str) -> Config {
    Config {
        agent: aura_config::AgentConfig {
            name: name.to_owned(),
            ..Default::default()
        },
        ..Default::default()
    }
}

#[async_trait]
impl AgentPreparer for TestPreparer {
    fn config(&self, agent: Option<&str>) -> Result<Config, StartError> {
        let name = agent.unwrap_or("a");
        self.configs
            .iter()
            .find(|config| config.agent_id() == name)
            .cloned()
            .ok_or_else(|| StartError::NoSuchAgent(name.to_owned()))
    }

    /// Opens and closes a `test.prepare` span, so a test can check which span
    /// the agent is prepared under. Then waits for the gate, if there is one,
    /// and hands back the next queued agent.
    async fn prepare(
        &self,
        config: &Config,
        request: PrepareRequest<'_>,
    ) -> Result<PreparedForRun, BuilderError> {
        drop(tracing::info_span!("test.prepare"));
        if let Some(gate) = &self.gate {
            gate.notified().await;
        }
        self.prepared
            .lock()
            .unwrap()
            .push(config.agent_id().to_owned());
        self.configs_given_to_prepare
            .lock()
            .unwrap()
            .push(config.clone());
        self.requests.lock().unwrap().push((
            request.session.clone(),
            request
                .skill_recorder
                .as_ref()
                .map(|recorder| recorder.log().clone()),
        ));
        let queued = self
            .queued
            .lock()
            .unwrap()
            .pop_front()
            .expect("the test queued an agent for this run");
        match queued {
            Prepared::Scripted(turns) => {
                let model = ScriptedCompletionModel::new(turns);
                let mut prepared = prepared_agent(
                    ProviderAgent::Scripted(rig::agent::AgentBuilder::new(model).build()),
                    ForwardedHeaders::default(),
                    None,
                );
                prepared.turn_nudge = None;
                Ok(PreparedForRun::Prepared(Arc::new(prepared)))
            }
            Prepared::Ready(prepared) => Ok(PreparedForRun::Prepared(prepared)),
            Prepared::Fake(steps) => Ok(self.fake(request.run_id, Fake::coordinator(steps))),
            Prepared::Described(fake) => Ok(self.fake(request.run_id, fake)),
            Prepared::Fail(error) => Err(BuilderError::AgentError(error)),
        }
    }
}

// ---------------------------------------------------------------------------
// Harness
// ---------------------------------------------------------------------------

struct Harness {
    runtime: Arc<AgentRuntime>,
    preparer: Arc<TestPreparer>,
    runs: Arc<InMemoryRunStore>,
    journals: Arc<InMemoryJournalStore>,
}

fn harness(preparer: TestPreparer) -> Harness {
    harness_retaining(preparer, DEFAULT_RETENTION)
}

fn harness_retaining(preparer: TestPreparer, retention: Duration) -> Harness {
    let runs = Arc::new(InMemoryRunStore::new());
    harness_over(
        preparer,
        retention,
        Arc::clone(&runs) as Arc<dyn RunStore>,
        runs,
    )
}

/// A harness whose runtime writes runs to `store`. `runs` is the in-memory
/// store behind `store`, for the test to read.
fn harness_over(
    preparer: TestPreparer,
    retention: Duration,
    store: Arc<dyn RunStore>,
    runs: Arc<InMemoryRunStore>,
) -> Harness {
    let journals = Arc::new(InMemoryJournalStore::new());
    harness_with(
        preparer,
        retention,
        store,
        runs,
        Arc::clone(&journals) as Arc<dyn JournalStore>,
        journals,
    )
}

/// A harness whose runtime writes runs to `store` and journals to
/// `journal_store`. `runs` and `journals` are the in-memory stores behind
/// them, for the test to read.
fn harness_with(
    preparer: TestPreparer,
    retention: Duration,
    store: Arc<dyn RunStore>,
    runs: Arc<InMemoryRunStore>,
    journal_store: Arc<dyn JournalStore>,
    journals: Arc<InMemoryJournalStore>,
) -> Harness {
    harness_with_approvals(
        preparer,
        retention,
        store,
        runs,
        journal_store,
        journals,
        PendingApprovals::new(),
    )
}

/// Like [`harness_with`], but the runtime keeps its runs' approvals in the
/// given registry.
fn harness_with_approvals(
    preparer: TestPreparer,
    retention: Duration,
    store: Arc<dyn RunStore>,
    runs: Arc<InMemoryRunStore>,
    journal_store: Arc<dyn JournalStore>,
    journals: Arc<InMemoryJournalStore>,
    pending_approvals: PendingApprovals,
) -> Harness {
    let preparer = Arc::new(preparer);
    let runtime = Arc::new(AgentRuntime::with_preparer(
        Arc::clone(&preparer) as Arc<dyn AgentPreparer>,
        RuntimeStores {
            runs: store,
            journals: journal_store,
            skills: Arc::new(InMemorySkillInvocationStore::new()),
        },
        pending_approvals,
        retention,
    ));
    Harness {
        runtime,
        preparer,
        runs,
        journals,
    }
}

/// A run store with a gate on the writes a test picks.
struct GatedRunStore {
    inner: Arc<InMemoryRunStore>,
    gate: Arc<Notify>,
    /// Picks the writes that wait for the gate.
    gates: fn(&RunFacts) -> bool,
    /// How many of the picked writes have begun.
    gated_writes: std::sync::atomic::AtomicUsize,
}

impl GatedRunStore {
    /// A store whose every write of a run's ending waits for the gate.
    fn over(inner: &Arc<InMemoryRunStore>, gate: Arc<Notify>) -> Self {
        Self::gating(inner, gate, |facts| facts.run().status.is_terminal())
    }

    /// A store whose writes wait for the gate when the given check picks
    /// their facts.
    fn gating(
        inner: &Arc<InMemoryRunStore>,
        gate: Arc<Notify>,
        gates: fn(&RunFacts) -> bool,
    ) -> Self {
        Self {
            inner: Arc::clone(inner),
            gate,
            gates,
            gated_writes: std::sync::atomic::AtomicUsize::new(0),
        }
    }
}

#[async_trait]
impl RunStore for GatedRunStore {
    /// Waits for the gate before storing facts that the store's `gates`
    /// check picks. A test uses this to hold a run inside the journal append
    /// that writes those facts.
    async fn put(&self, facts: &RunFacts) -> Result<(), SessionStoreError> {
        if (self.gates)(facts) {
            self.gated_writes.fetch_add(1, Ordering::SeqCst);
            self.gate.notified().await;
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

/// A run store that panics on every write of a run's ending.
struct PanickingRunStore {
    inner: Arc<InMemoryRunStore>,
    /// How many times the facts of a run that has ended were put.
    ending_writes: std::sync::atomic::AtomicUsize,
}

#[async_trait]
impl RunStore for PanickingRunStore {
    /// Panics instead of storing the facts of a run that has ended.
    async fn put(&self, facts: &RunFacts) -> Result<(), SessionStoreError> {
        if facts.run().status.is_terminal() {
            self.ending_writes.fetch_add(1, Ordering::SeqCst);
            panic!("the run store panicked while storing a run's ending");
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

/// A journal store that panics on the first append of a run's ending.
struct PanickingJournalStore {
    inner: Arc<InMemoryJournalStore>,
    /// Whether it has panicked.
    panicked: std::sync::atomic::AtomicBool,
}

impl PanickingJournalStore {
    fn over(inner: &Arc<InMemoryJournalStore>) -> Self {
        Self {
            inner: Arc::clone(inner),
            panicked: std::sync::atomic::AtomicBool::new(false),
        }
    }
}

#[async_trait]
impl JournalStore for PanickingJournalStore {
    /// Panics instead of appending the first ending, and appends everything
    /// else.
    async fn append(
        &self,
        session: &SessionId,
        expected: Option<SequenceNumber>,
        id: SessionEventId,
        run_id: Option<RunId>,
        at: aura_events::Timestamp,
        payload: SessionEventPayload,
    ) -> Result<Arc<SessionEvent>, SessionStoreError> {
        let ends_run =
            matches!(&payload, SessionEventPayload::Lifecycle(lifecycle) if lifecycle.ends_run());
        if ends_run && !self.panicked.swap(true, Ordering::SeqCst) {
            panic!("the journal store panicked while appending a run's ending");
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

/// A journal store whose `latest` call for one session waits on a gate.
struct StallingJournalStore {
    inner: Arc<InMemoryJournalStore>,
    session: SessionId,
    gate: Arc<Notify>,
    /// How many `latest` calls for `session` have begun.
    stalled: std::sync::atomic::AtomicUsize,
}

#[async_trait]
impl JournalStore for StallingJournalStore {
    async fn append(
        &self,
        session: &SessionId,
        expected: Option<SequenceNumber>,
        id: SessionEventId,
        run_id: Option<RunId>,
        at: aura_events::Timestamp,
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
        self.inner.read(session, from, to, limit).await
    }

    /// Waits for the gate before reading the stalled session's newest number.
    async fn latest(
        &self,
        session: &SessionId,
    ) -> Result<Option<SequenceNumber>, SessionStoreError> {
        if *session == self.session {
            self.stalled.fetch_add(1, Ordering::SeqCst);
            self.gate.notified().await;
        }
        self.inner.latest(session).await
    }
}

/// A harness whose journal store stalls reading `session`'s newest number
/// until the returned gate is notified.
fn harness_stalling_on(
    session: &str,
    queued: Vec<Prepared>,
) -> (Harness, Arc<StallingJournalStore>, Arc<Notify>) {
    let gate = Arc::new(Notify::new());
    let inner = Arc::new(InMemoryJournalStore::new());
    let journals = Arc::new(StallingJournalStore {
        inner: Arc::clone(&inner),
        session: SessionId::new(session).unwrap(),
        gate: Arc::clone(&gate),
        stalled: std::sync::atomic::AtomicUsize::new(0),
    });
    let runs = Arc::new(InMemoryRunStore::new());
    let h = harness_with(
        TestPreparer::new(&["a"], queued),
        DEFAULT_RETENTION,
        Arc::clone(&runs) as Arc<dyn RunStore>,
        runs,
        Arc::clone(&journals) as Arc<dyn JournalStore>,
        inner,
    );
    (h, journals, gate)
}

fn on_session(session: &str, prompt: &str) -> StartRun {
    StartRun {
        target: RunTarget::Session(SessionId::new(session).unwrap()),
        ..StartRun::new(prompt)
    }
}

const PATIENCE: Duration = Duration::from_secs(10);

impl Harness {
    /// Waits until the given run has ended and freed its session, and
    /// returns its final facts.
    async fn ended(&self, run: RunId) -> RunFacts {
        self.settled(run)
            .await
            .expect("the run's `Accepted` was journaled, so it has facts")
    }

    /// Waits until the given run's ending is settled and its session freed,
    /// and returns its facts. Returns `None` for a run whose `Accepted` was
    /// never journaled.
    async fn settled(&self, run: RunId) -> Option<RunFacts> {
        let record = self
            .runtime
            .shared
            .run(&run)
            .expect("the runtime holds the run");
        tokio::time::timeout(PATIENCE, record.settled())
            .await
            .expect("the run ends in time");
        record.facts()
    }

    /// How many runs' `Accepted` events, attaches, detaches and stops hold a
    /// place in the given session's order of writes and are not yet written
    /// or let go, or 0 for a session the runtime does not hold. An attach
    /// holds its place from its registration, before its event lands and
    /// its observer joins the session.
    fn session_writes_under_way(&self, session: &SessionId) -> usize {
        self.runtime
            .shared
            .lock_sessions()
            .get(session)
            .map_or(0, |record| {
                record
                    .journal
                    .places_in_line()
                    .iter()
                    .filter(|label| **label != crate::journal::PlaceLabel::Unlabelled)
                    .count()
            })
    }

    /// What each place in the line of the session's ordered writer is for,
    /// oldest first, or none when the runtime does not hold the session.
    fn places_in_line(&self, session: &SessionId) -> Vec<crate::journal::PlaceLabel> {
        self.runtime
            .shared
            .lock_sessions()
            .get(session)
            .map_or_else(Vec::new, |record| record.journal.places_in_line())
    }

    /// Everything the store holds for `session`.
    async fn journal(&self, session: &SessionId) -> Vec<Arc<SessionEvent>> {
        self.journals
            .read(
                session,
                SequenceNumber::FIRST,
                SequenceNumber::try_from(u64::MAX).unwrap(),
                usize::MAX,
            )
            .await
            .unwrap()
            .into_iter()
            .map(|entry| match entry {
                JournalEntry::Event(event) => event,
                JournalEntry::Undecodable { seq, .. } => panic!("undecodable entry at {seq}"),
            })
            .collect()
    }
}

/// Waits until `check` holds.
async fn eventually(what: &str, mut check: impl FnMut() -> bool) {
    tokio::time::timeout(PATIENCE, async {
        while !check() {
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
    })
    .await
    .unwrap_or_else(|_| panic!("timed out waiting until {what}"));
}

/// A short name for what an event is, for asserting on a journal's shape.
fn kind(event: &SessionEvent) -> &'static str {
    payload_kind(&event.payload)
}

/// A short name for what the given payload is.
fn payload_kind(payload: &SessionEventPayload) -> &'static str {
    match payload {
        SessionEventPayload::Lifecycle(lifecycle) => match lifecycle {
            LifecycleEvent::Accepted { .. } => "accepted",
            LifecycleEvent::Queued => "queued",
            LifecycleEvent::Started { .. } => "started",
            LifecycleEvent::Finished { .. } => "finished",
            LifecycleEvent::Failed { .. } => "failed",
            LifecycleEvent::Cancelled { .. } => "cancelled",
            LifecycleEvent::Parked { .. } => "parked",
            LifecycleEvent::ObserverAttached { .. } => "observer_attached",
            LifecycleEvent::ObserverDetached { .. } => "observer_detached",
            LifecycleEvent::ClaimsExhausted => "claims_exhausted",
            LifecycleEvent::ObserversReset => "observers_reset",
            LifecycleEvent::StopRequested { .. } => "stop_requested",
            _ => "lifecycle",
        },
        SessionEventPayload::Agent(agent) => match &agent.payload {
            AgentEventPayload::SessionInfo { .. } => "session_info",
            AgentEventPayload::SkillsRehydrated { .. } => "skills_rehydrated",
            AgentEventPayload::McpStatus { .. } => "mcp_status",
            AgentEventPayload::TextDelta { .. } => "text_delta",
            AgentEventPayload::ToolRequested { .. } => "tool_requested",
            AgentEventPayload::ToolComplete { .. } => "tool_complete",
            AgentEventPayload::Completed { .. } => "completed",
            AgentEventPayload::Usage { .. } => "usage",
            AgentEventPayload::UsageRecorded { .. } => "usage_recorded",
            AgentEventPayload::ContextUsage { .. } => "context_usage",
            AgentEventPayload::ApprovalRequested(_) => "approval_requested",
            AgentEventPayload::ApprovalCompleted(_) => "approval_completed",
            AgentEventPayload::RunParked { .. } => "run_parked",
            _ => "agent",
        },
        _ => "other",
    }
}

fn kinds(events: &[Arc<SessionEvent>]) -> Vec<&'static str> {
    events.iter().map(|event| kind(event)).collect()
}

/// Whether the given payload is a run's `Accepted`, for a gated store.
fn run_accepted(payload: &SessionEventPayload) -> bool {
    matches!(
        payload,
        SessionEventPayload::Lifecycle(LifecycleEvent::Accepted { .. })
    )
}

/// Whether the given payload is a run's terminal event, for a gated store.
fn run_ending(payload: &SessionEventPayload) -> bool {
    matches!(payload, SessionEventPayload::Lifecycle(lifecycle) if lifecycle.ends_run())
}

/// Whether the given payload is a run's `StopRequested`, for a gated store.
fn stop_requested(payload: &SessionEventPayload) -> bool {
    matches!(
        payload,
        SessionEventPayload::Lifecycle(LifecycleEvent::StopRequested { .. })
    )
}

/// Waits until the run store holds a row for the given run that passes the
/// given check, and returns it.
async fn wait_for_row(
    h: &Harness,
    run: RunId,
    what: &str,
    check: impl Fn(&RunFacts) -> bool,
) -> RunFacts {
    tokio::time::timeout(PATIENCE, async {
        loop {
            if let Some(facts) = h.runs.get(&run).await.unwrap()
                && check(&facts)
            {
                return facts;
            }
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
    })
    .await
    .unwrap_or_else(|_| panic!("timed out waiting until the run's row {what}"))
}

fn requested(id: DecisionId) -> AgentEventPayload {
    AgentEventPayload::ApprovalRequested(ApprovalRequested {
        decision_id: id.to_string(),
        tool_name: "deploy".to_owned(),
        tool_namespace: None,
        origin: ApprovalOriginWire::ConfigGate {
            matched_pattern: "deploy".to_owned(),
            agent_name: "a".to_owned(),
        },
        scope: AgentScopeWire::Single { session_id: None },
    })
}

fn completed(id: DecisionId) -> AgentEventPayload {
    AgentEventPayload::ApprovalCompleted(ApprovalCompleted {
        decision_id: id.to_string(),
        outcome: ApprovalOutcomeWire::Approved,
        duration_ms: 1,
        scope: AgentScopeWire::Single { session_id: None },
    })
}

// ---------------------------------------------------------------------------
// Starting a run
// ---------------------------------------------------------------------------

/// `start` returns once the run is admitted. The run's task journals its
/// `Accepted` before it prepares the agent. So while the agent is being
/// prepared, the run already has its facts and its row in the run store,
/// both with the status preparing, and nothing else reaches the journal
/// until the run streams.
#[tokio::test]
async fn start_returns_before_the_agent_is_prepared() {
    let gate = Arc::new(Notify::new());
    let h = harness(
        TestPreparer::new(
            &["a"],
            vec![Prepared::Scripted(vec![ScriptedTurn::text("hi")])],
        )
        .gated(Arc::clone(&gate)),
    );

    let run = h.runtime.start(on_session("s1", "q")).await.unwrap();
    let session = SessionId::new("s1").unwrap();

    assert_eq!(
        h.runtime.session_state(&session),
        Some(AgentState::Preparing),
        "a run with or without its facts yet reads as preparing"
    );
    let stored = tokio::time::timeout(PATIENCE, async {
        loop {
            if let Some(stored) = h.runs.get(&run).await.unwrap() {
                return stored;
            }
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
    })
    .await
    .expect("the store has the run before the agent is prepared");
    let events = h.journal(&session).await;
    assert_eq!(kinds(&events), ["accepted"]);
    assert_eq!(stored.run().status, RunStatus::Preparing);
    assert_eq!(
        stored.run().first_event,
        SessionEventRef::from(events[0].as_ref())
    );
    assert_eq!(h.runtime.facts(&run), Some(stored));
    assert_eq!(
        h.runtime.session_state(&session),
        Some(AgentState::Preparing)
    );

    gate.notify_one();
    h.ended(run).await;
    assert_eq!(
        kinds(&h.journal(&session).await)[..2],
        ["accepted", "started"]
    );
}

/// A run of a prepared agent journals `Accepted`, `Started`, the agent's
/// session info, the agent's own events, and `Finished`, with no gaps in the
/// sequence numbers. Its facts hold the first and last events, their times,
/// and the run's usage.
#[tokio::test]
async fn a_run_journals_its_lifecycle_around_the_agents_events() {
    let h = harness(TestPreparer::new(
        &["a"],
        vec![Prepared::Scripted(vec![ScriptedTurn::text("hello")])],
    ));

    let run = h.runtime.start(on_session("s1", "q")).await.unwrap();
    let facts = h.ended(run).await;
    let events = h.journal(&SessionId::new("s1").unwrap()).await;

    let kinds = kinds(&events);
    assert_eq!(
        kinds[..3],
        ["accepted", "started", "session_info"],
        "{kinds:?}"
    );
    assert_eq!(
        kinds[kinds.len() - 3..],
        ["usage", "context_usage", "finished"],
        "{kinds:?}"
    );
    assert!(kinds.contains(&"text_delta"), "{kinds:?}");
    assert!(kinds.contains(&"completed"), "{kinds:?}");
    assert!(
        !kinds.contains(&"skills_rehydrated"),
        "nothing was rehydrated, so nothing says so: {kinds:?}"
    );
    for (n, event) in events.iter().enumerate() {
        assert_eq!(event.seq.get(), n as u64 + 1, "numbers are dense");
        assert_eq!(event.run_id, Some(run));
    }
    match &events[0].payload {
        SessionEventPayload::Lifecycle(LifecycleEvent::Accepted {
            agent,
            liveness,
            lane,
            metadata,
            prompt,
            prompt_author,
            history,
            history_source,
            idempotency_key,
            instructions,
            mcp_servers,
            client_tools,
            webhooks,
        }) => {
            assert_eq!(*prompt_author, None);
            assert_eq!(*history_source, aura_events::run::HistorySource::Supplied);
            assert_eq!(*idempotency_key, None);
            assert_eq!(*instructions, None);
            assert!(mcp_servers.is_empty());
            assert!(client_tools.is_empty());
            assert!(webhooks.is_empty());
            assert_eq!(agent, "a");
            assert_eq!(*liveness, Liveness::default());
            assert_eq!(*lane, None);
            assert!(metadata.is_empty());
            assert_eq!(prompt, "q", "the run's prompt is on its Accepted");
            assert!(history.is_empty());
        }
        other => panic!("not Accepted: {other:?}"),
    }
    match &events[1].payload {
        SessionEventPayload::Lifecycle(LifecycleEvent::Started { agent, prompt, .. }) => {
            assert_eq!(agent, "a");
            assert_eq!(prompt, "q");
        }
        other => panic!("not Started: {other:?}"),
    }
    match &events[2].payload {
        SessionEventPayload::Agent(event) => assert!(matches!(
            &event.payload,
            AgentEventPayload::SessionInfo { model, .. } if model.ends_with("/scripted")
        )),
        other => panic!("not SessionInfo: {other:?}"),
    }

    let usage = TokenUsage {
        prompt_tokens: TokenCount::new(10),
        completion_tokens: TokenCount::new(5),
        total_tokens: TokenCount::new(15),
    };
    match &events.last().unwrap().payload {
        SessionEventPayload::Lifecycle(LifecycleEvent::Finished { usage: finished }) => {
            assert_eq!(*finished, usage);
        }
        other => panic!("not Finished: {other:?}"),
    }
    assert_eq!(facts.run().status, RunStatus::Finished);
    assert_eq!(facts.run().usage, usage);
    assert_eq!(facts.run().first_event.seq, events[0].seq);
    assert_eq!(facts.run().latest_event.seq, events.last().unwrap().seq);
    assert_eq!(facts.run().started_at, events[0].at);
    assert_eq!(facts.run().ended_at, Some(events.last().unwrap().at));
    assert_eq!(h.runs.get(&run).await.unwrap(), Some(facts));
    assert_eq!(
        h.runtime.session_state(&SessionId::new("s1").unwrap()),
        Some(AgentState::Done)
    );
}

/// A finished run's facts name its `Accepted` event and its newest event, the
/// terminal one, by the id and number each has in the session's journal.
#[tokio::test]
async fn a_finished_runs_facts_name_its_accepted_and_terminal_events() {
    let h = harness(TestPreparer::new(
        &["a"],
        vec![Prepared::Scripted(vec![ScriptedTurn::text("hello")])],
    ));

    let run = h.runtime.start(on_session("s1", "q")).await.unwrap();
    let facts = h.ended(run).await;
    let events = h.journal(&SessionId::new("s1").unwrap()).await;

    let accepted_event = events.first().expect("the run journaled its acceptance");
    let terminal_event = events.last().expect("the run journaled its ending");
    assert_eq!(kind(accepted_event), "accepted");
    assert_eq!(kind(terminal_event), "finished");
    assert_eq!(
        facts.run().first_event,
        SessionEventRef::from(accepted_event.as_ref())
    );
    assert_eq!(
        facts.run().latest_event,
        SessionEventRef::from(terminal_event.as_ref())
    );
    assert_eq!(h.runs.get(&run).await.unwrap(), Some(facts));
}

/// A run whose agent cannot be prepared never starts: the journal holds only
/// its acceptance and its failure, and the session is free for the next run.
#[tokio::test]
async fn a_run_whose_agent_cannot_be_prepared_fails_without_starting() {
    let h = harness(TestPreparer::new(
        &["a"],
        vec![
            Prepared::Fail("no provider".to_owned()),
            Prepared::Scripted(vec![ScriptedTurn::text("hi")]),
        ],
    ));

    let run = h.runtime.start(on_session("s1", "q")).await.unwrap();
    let facts = h.ended(run).await;

    assert_eq!(facts.run().status, RunStatus::Failed);
    let events = h.journal(&SessionId::new("s1").unwrap()).await;
    assert_eq!(kinds(&events), vec!["accepted", "failed"]);
    assert_eq!(
        facts.run().first_event,
        SessionEventRef::from(events[0].as_ref())
    );
    match &events[1].payload {
        SessionEventPayload::Lifecycle(LifecycleEvent::Failed { error, .. }) => {
            assert!(error.contains("no provider"), "{error}");
        }
        other => panic!("not Failed: {other:?}"),
    }
    assert_eq!(
        h.runs
            .get(&run)
            .await
            .unwrap()
            .map(|facts| facts.run().status),
        Some(RunStatus::Failed)
    );

    let next = h.runtime.start(on_session("s1", "again")).await.unwrap();
    assert_eq!(h.ended(next).await.run().status, RunStatus::Finished);
}

/// A provider failure mid-run comes back as an error item, and fails the run.
#[tokio::test]
async fn a_stream_error_fails_the_run() {
    let h = harness(TestPreparer::new(
        &["a"],
        vec![Prepared::Scripted(Vec::new())],
    ));

    let run = h.runtime.start(on_session("s1", "q")).await.unwrap();
    let facts = h.ended(run).await;

    assert_eq!(facts.run().status, RunStatus::Failed);
    let events = h.journal(&SessionId::new("s1").unwrap()).await;
    assert_eq!(kinds(&events)[..2], ["accepted", "started"]);
    match &events.last().unwrap().payload {
        SessionEventPayload::Lifecycle(LifecycleEvent::Failed { error, .. }) => {
            assert!(error.contains("script exhausted"), "{error}");
        }
        other => panic!("not Failed: {other:?}"),
    }
}

/// A session runs one run at a time, whichever agent a second start names;
/// once the run ends, the session can run another agent.
#[tokio::test]
async fn a_session_runs_one_run_at_a_time() {
    let gate = Arc::new(Notify::new());
    let h = harness(TestPreparer::new(
        &["a", "b"],
        vec![
            Prepared::Fake(vec![Step::Wait(Arc::clone(&gate))]),
            Prepared::Scripted(vec![ScriptedTurn::text("from b")]),
        ],
    ));

    let first = h.runtime.start(on_session("s1", "q")).await.unwrap();
    let again = h.runtime.start(on_session("s1", "q")).await;
    assert!(
        matches!(again, Err(StartError::RunInProgress(live)) if live == first),
        "{again:?}"
    );
    let other_agent = h
        .runtime
        .start(StartRun {
            agent: Some("b".to_owned()),
            ..on_session("s1", "q")
        })
        .await;
    assert!(
        matches!(other_agent, Err(StartError::RunInProgress(live)) if live == first),
        "{other_agent:?}"
    );
    gate.notify_one();
    h.ended(first).await;
    let second = h
        .runtime
        .start(StartRun {
            agent: Some("b".to_owned()),
            ..on_session("s1", "q")
        })
        .await
        .unwrap();
    assert_eq!(h.ended(second).await.run().agent, "b");
    assert_eq!(*h.preparer.prepared.lock().unwrap(), vec!["a", "b"]);
}

/// A session's runs share its sequence: the next run's `Accepted` follows
/// the last run's ending.
#[tokio::test]
async fn a_sessions_runs_continue_one_sequence() {
    let h = harness(TestPreparer::new(
        &["a"],
        vec![
            Prepared::Scripted(vec![ScriptedTurn::text("one")]),
            Prepared::Scripted(vec![ScriptedTurn::text("two")]),
        ],
    ));

    let first = h.runtime.start(on_session("s1", "q")).await.unwrap();
    let first = h.ended(first).await;
    let second = h.runtime.start(on_session("s1", "q")).await.unwrap();
    let second = h.ended(second).await;

    assert_eq!(
        second.run().first_event.seq,
        first.run().latest_event.seq.next(),
        "the second run's Accepted follows the first run's ending"
    );
    let events = h.journal(&SessionId::new("s1").unwrap()).await;
    let started: Vec<_> = events
        .iter()
        .filter(|event| kind(event) == "started")
        .map(|event| event.run_id)
        .collect();
    assert_eq!(
        started,
        vec![Some(first.run().run_id), Some(second.run().run_id)]
    );
}

/// A run that parks ends `Parked`, pointing at the checkpoint its approvals
/// are kept under and naming the approvals it waits on; the session is then
/// parked, and a new start on it is accepted.
#[tokio::test]
async fn a_run_that_parks_ends_parked() {
    let decision = DecisionId::generate();
    let h = harness(TestPreparer::new(
        &["a"],
        vec![
            Prepared::Fake(vec![Step::Emit(Box::new(AgentEventPayload::RunParked {
                run_id: "ignored".to_owned(),
                decision_ids: vec![decision.to_string()],
                expires_at: "2026-10-21T00:00:00Z".to_owned(),
                iteration: 1,
            }))]),
            Prepared::Fake(Vec::new()),
        ],
    ));

    let run = h.runtime.start(on_session("s1", "q")).await.unwrap();
    let facts = h.ended(run).await;

    assert_eq!(facts.run().status, RunStatus::Parked);
    let checkpoint = format!("run:{run}");
    assert_eq!(
        facts.run().checkpoint.as_ref().map(|c| c.as_str()),
        Some(checkpoint.as_str())
    );
    assert_eq!(facts.run().pending_approvals, vec![decision]);
    match &h
        .journal(&SessionId::new("s1").unwrap())
        .await
        .last()
        .unwrap()
        .payload
    {
        SessionEventPayload::Lifecycle(LifecycleEvent::Parked { checkpoint: at, .. }) => {
            assert_eq!(at.as_str(), checkpoint);
        }
        other => panic!("not Parked: {other:?}"),
    }
    assert_eq!(
        h.runtime.session_state(&SessionId::new("s1").unwrap()),
        Some(AgentState::Parked)
    );

    let next = h.runtime.start(on_session("s1", "resume")).await.unwrap();
    assert_eq!(h.ended(next).await.run().status, RunStatus::Finished);
}

/// The orchestrator reports a park as an item on the run's stream, not on
/// the run's channel. A run it parks still ends `Parked`, naming the
/// approvals it waits on.
#[tokio::test]
async fn a_run_the_orchestrator_parks_ends_parked() {
    let decision = DecisionId::generate();
    let h = harness(TestPreparer::new(
        &["a"],
        vec![Prepared::Fake(vec![
            Step::Emit(Box::new(requested(decision))),
            Step::EmitItem(Box::new(AgentEventPayload::RunParked {
                run_id: "ignored".to_owned(),
                decision_ids: vec![decision.to_string()],
                expires_at: "2026-10-21T00:00:00Z".to_owned(),
                iteration: 1,
            })),
        ])],
    ));

    let run = h.runtime.start(on_session("s1", "q")).await.unwrap();
    let facts = h.ended(run).await;

    assert_eq!(facts.run().status, RunStatus::Parked);
    let checkpoint = format!("run:{run}");
    assert_eq!(
        facts.run().checkpoint.as_ref().map(|c| c.as_str()),
        Some(checkpoint.as_str())
    );
    assert_eq!(facts.run().pending_approvals, vec![decision]);
    assert_eq!(
        h.runtime.session_state(&SessionId::new("s1").unwrap()),
        Some(AgentState::Parked)
    );
}

/// A step that parks the run on the given decision.
fn park_on(decision: DecisionId) -> Step {
    Step::Emit(Box::new(AgentEventPayload::RunParked {
        run_id: "ignored".to_owned(),
        decision_ids: vec![decision.to_string()],
        expires_at: "2026-10-21T00:00:00Z".to_owned(),
        iteration: 1,
    }))
}

/// How a [`RefusingOnceArmed`] store refuses an append.
#[derive(Clone, Copy)]
enum Refusal {
    /// A failed request, not known to pass.
    FailedRequest,
    /// A failed request a later try can get through.
    Recoverable,
    /// A conflict with a second writer.
    Conflict,
}

/// The event a second writer appends to a session, for a
/// [`Refusal::Conflict`].
fn second_writers_event() -> SessionEventPayload {
    SessionEventPayload::Agent(AgentEvent::single_agent(AgentEventPayload::TextDelta {
        content: "from another writer".to_owned(),
    }))
}

struct RefusingOnceArmed {
    inner: Arc<InMemoryJournalStore>,
    /// How many more of the picked appends the store will refuse.
    refusals_left: std::sync::atomic::AtomicUsize,
    /// How many appends it has refused.
    refusals_made: std::sync::atomic::AtomicUsize,
    /// How many appends it has been asked for, refused or not.
    appends_asked: std::sync::atomic::AtomicUsize,
    /// Picks the appends it refuses.
    refuses: fn(&SessionEventPayload) -> bool,
    refusal: Refusal,
}

impl RefusingOnceArmed {
    fn over(
        inner: &Arc<InMemoryJournalStore>,
        refuses: fn(&SessionEventPayload) -> bool,
        refusal: Refusal,
    ) -> Self {
        Self {
            inner: Arc::clone(inner),
            refusals_left: std::sync::atomic::AtomicUsize::new(0),
            refusals_made: std::sync::atomic::AtomicUsize::new(0),
            appends_asked: std::sync::atomic::AtomicUsize::new(0),
            refuses,
            refusal,
        }
    }

    /// Refuses the next given number of appends the store picks, and takes
    /// the rest.
    fn arm(&self, refusal_count: usize) {
        self.refusals_left.store(refusal_count, Ordering::SeqCst);
    }

    /// Refuses every append the store picks until it is armed again.
    fn arm_for_good(&self) {
        self.arm(usize::MAX);
    }

    fn refusals_made(&self) -> usize {
        self.refusals_made.load(Ordering::SeqCst)
    }

    /// How many appends the runtime has asked the store for, refused or
    /// not. A second writer's own append is not among them.
    fn appends_asked(&self) -> usize {
        self.appends_asked.load(Ordering::SeqCst)
    }
}

#[async_trait]
impl JournalStore for RefusingOnceArmed {
    /// Refuses the append when the store's `refuses` check picks it and the
    /// store is armed for another refusal, and counts that refusal. The
    /// store's `refusal` says how it refuses. Takes every other append.
    async fn append(
        &self,
        session: &SessionId,
        expected: Option<SequenceNumber>,
        id: SessionEventId,
        run_id: Option<RunId>,
        at: aura_events::Timestamp,
        payload: SessionEventPayload,
    ) -> Result<Arc<SessionEvent>, SessionStoreError> {
        self.appends_asked.fetch_add(1, Ordering::SeqCst);
        let refused = (self.refuses)(&payload)
            && self
                .refusals_left
                .fetch_update(Ordering::SeqCst, Ordering::SeqCst, |left| {
                    left.checked_sub(1)
                })
                .is_ok();
        if refused {
            self.refusals_made.fetch_add(1, Ordering::SeqCst);
            match self.refusal {
                Refusal::FailedRequest => {
                    return Err(SessionStoreError::Request {
                        reason: "refused".to_owned(),
                    });
                }
                Refusal::Recoverable => {
                    return Err(SessionStoreError::Recoverable(StoreFault::new(
                        std::io::Error::other("refused"),
                    )));
                }
                // The second writer's event goes in first. The session's
                // newest number is then past the one the append below
                // expects, so the store refuses it as a conflict.
                Refusal::Conflict => {
                    let newest = self.inner.latest(session).await?;
                    self.inner
                        .append(
                            session,
                            newest,
                            SessionEventId::mint(),
                            None,
                            at,
                            second_writers_event(),
                        )
                        .await?;
                }
            }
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

/// A harness whose journal store, once armed, refuses the appends the given
/// check picks. The given refusal says how it refuses them.
fn harness_refusing(
    preparer: TestPreparer,
    refuses: fn(&SessionEventPayload) -> bool,
    refusal: Refusal,
) -> (Harness, Arc<RefusingOnceArmed>) {
    let runs = Arc::new(InMemoryRunStore::new());
    let journals = Arc::new(InMemoryJournalStore::new());
    let refusing = Arc::new(RefusingOnceArmed::over(&journals, refuses, refusal));
    let h = harness_with(
        preparer,
        DEFAULT_RETENTION,
        Arc::clone(&runs) as Arc<dyn RunStore>,
        runs,
        Arc::clone(&refusing) as Arc<dyn JournalStore>,
        journals,
    );
    (h, refusing)
}

/// The session's last ended run and its status, as the runtime holds them.
fn last_run(h: &Harness, session: &SessionId) -> Option<(RunId, RunStatus)> {
    h.runtime
        .shared
        .lock_sessions()
        .get(session)
        .expect("the runtime holds the session")
        .lock()
        .last_run
}

/// A run that ends becomes its session's last run, with the status its
/// facts end with.
#[tokio::test]
async fn an_ended_run_is_the_sessions_last_run_with_the_status_of_its_facts() {
    let h = harness(TestPreparer::new(
        &["a"],
        vec![
            Prepared::Fake(vec![park_on(DecisionId::generate())]),
            Prepared::Fake(Vec::new()),
        ],
    ));
    let session = SessionId::new("s1").unwrap();

    let parked = h.runtime.start(on_session("s1", "q")).await.unwrap();
    let facts = h.ended(parked).await;
    assert_eq!(facts.run().status, RunStatus::Parked);
    assert_eq!(last_run(&h, &session), Some((parked, facts.run().status)));
    assert_eq!(h.runtime.session_state(&session), Some(AgentState::Parked));

    let finished = h.runtime.start(on_session("s1", "resume")).await.unwrap();
    let facts = h.ended(finished).await;
    assert_eq!(facts.run().status, RunStatus::Finished);
    assert_eq!(last_run(&h, &session), Some((finished, facts.run().status)));
    assert_eq!(h.runtime.session_state(&session), Some(AgentState::Done));
}

/// A run whose `Accepted` the journal refused has no facts, so nothing on
/// the session's stream says it ended. The session's last run stays the one
/// before it, so the session's state comes from that run, which here is
/// parked.
#[tokio::test]
async fn a_run_whose_accepted_is_refused_leaves_the_sessions_last_run() {
    let (h, refusing) = harness_refusing(
        TestPreparer::new(
            &["a"],
            vec![Prepared::Fake(vec![park_on(DecisionId::generate())])],
        ),
        run_accepted,
        Refusal::FailedRequest,
    );
    let session = SessionId::new("s1").unwrap();
    let parked = h.runtime.start(on_session("s1", "q")).await.unwrap();
    assert_eq!(h.ended(parked).await.run().status, RunStatus::Parked);

    refusing.arm_for_good();
    let refused = h.runtime.start(on_session("s1", "resume")).await.unwrap();
    assert_eq!(
        h.settled(refused).await,
        None,
        "a run whose `Accepted` was refused has no facts"
    );

    assert_eq!(last_run(&h, &session), Some((parked, RunStatus::Parked)));
    assert_eq!(h.runtime.session_state(&session), Some(AgentState::Parked));
}

/// A second writer fences the journal before a run's ending is journaled.
/// Once fenced (two writers detected), the journal refuses the ending. The
/// run keeps the facts built from its journaled events, which have no
/// ending. The session's last run stays the one before it, which here is
/// parked, but the session has no state: this process no longer owns it,
/// and the run holding it never ended on its stream. One error says so.
#[tokio::test]
async fn a_run_whose_ending_is_fenced_leaves_the_sessions_last_run() {
    let log = CapturedLog::start();
    let (h, refusing) = harness_refusing(
        TestPreparer::new(
            &["a"],
            vec![
                Prepared::Fake(vec![park_on(DecisionId::generate())]),
                Prepared::Fake(Vec::new()),
            ],
        ),
        run_ending,
        Refusal::Conflict,
    );
    let session = SessionId::new("s1").unwrap();
    let parked = h.runtime.start(on_session("s1", "q")).await.unwrap();
    assert_eq!(h.ended(parked).await.run().status, RunStatus::Parked);

    refusing.arm(1);
    let fenced = h.runtime.start(on_session("s1", "resume")).await.unwrap();
    assert_eq!(
        h.ended(fenced).await.run().status,
        RunStatus::Running,
        "the run's facts carry no ending"
    );

    assert_eq!(last_run(&h, &session), Some((parked, RunStatus::Parked)));
    assert_eq!(
        h.runtime.session_state(&session),
        None,
        "the session's state is not read from the parked run before it"
    );
    let ownership_lost = log.lines_with(OWNERSHIP_LOST_ERROR);
    assert_eq!(ownership_lost.len(), 1, "{ownership_lost:?}");
    assert!(
        ownership_lost[0].contains("ERROR") && ownership_lost[0].contains("s1"),
        "{ownership_lost:?}"
    );
}

/// A run waiting on an approval blocks its session and lists as waiting,
/// until the approval completes.
#[tokio::test]
async fn an_open_approval_blocks_the_session_until_it_completes() {
    let decision = DecisionId::generate();
    let raised = Arc::new(Notify::new());
    let decided = Arc::new(Notify::new());
    let h = harness(TestPreparer::new(
        &["a"],
        vec![Prepared::Fake(vec![
            Step::Emit(Box::new(requested(decision))),
            Step::Wait(Arc::clone(&raised)),
            Step::Emit(Box::new(completed(decision))),
            Step::Wait(Arc::clone(&decided)),
        ])],
    ));
    let session = SessionId::new("s1").unwrap();
    let blocked = AgentState::Blocked {
        on: BlockReason::Approval {
            decisions: vec![decision],
        },
    };

    let run = h.runtime.start(on_session("s1", "q")).await.unwrap();
    eventually("the session is blocked", || {
        h.runtime.session_state(&session) == Some(blocked.clone())
    })
    .await;
    assert_eq!(
        h.runtime.facts(&run).unwrap().run().pending_approvals,
        vec![decision]
    );
    let waiting = RunFilter {
        pending_approval: Some(true),
        ..RunFilter::default()
    };
    let listed = h.runtime.list(&waiting).await.unwrap();
    assert_eq!(listed.len(), 1);
    assert_eq!(listed[0].run().run_id, run);

    raised.notify_one();
    eventually("the session is running again", || {
        h.runtime.session_state(&session) == Some(AgentState::Running)
    })
    .await;
    assert!(
        h.runtime
            .facts(&run)
            .unwrap()
            .run()
            .pending_approvals
            .is_empty()
    );
    assert!(h.runtime.list(&waiting).await.unwrap().is_empty());

    decided.notify_one();
    assert_eq!(h.ended(run).await.run().status, RunStatus::Finished);
}

#[tokio::test]
async fn a_liveness_policy_the_agent_cannot_honour_is_refused() {
    use aura_events::run::LivenessPolicy;

    let h = harness(TestPreparer::new(&["a"], Vec::new()));
    let park = StartRun {
        liveness: Liveness {
            policy: LivenessPolicy::Park,
            grace: Duration::ZERO,
        },
        ..on_session("s1", "q")
    };

    let refused = h.runtime.start(park).await;

    assert!(
        matches!(
            &refused,
            Err(StartError::PolicyUnsupported { policy: LivenessPolicy::Park, agent }) if agent == "a"
        ),
        "{refused:?}"
    );
    assert_eq!(
        h.runtime.session_state(&SessionId::new("s1").unwrap()),
        None
    );
}

#[test]
fn only_an_orchestrated_agent_with_park_mode_can_park() {
    use aura_events::run::LivenessPolicy;

    let parking = |policy| Liveness {
        policy,
        grace: Duration::ZERO,
    };
    let mut orchestrated = config("a");
    orchestrated.orchestration = Some(Default::default());
    orchestrated.orchestration.as_mut().unwrap().enabled = true;
    let mut parks = orchestrated.clone();
    parks.hitl = Some(aura_config::HitlConfig {
        require_approval: Vec::new(),
        route: aura_config::DecisionRouteConfig::Conversational { timeout_secs: 60 },
        park: aura_config::ParkConfig { enabled: true },
    });

    assert!(honours(&config("a"), parking(LivenessPolicy::Cancel)));
    assert!(honours(&config("a"), parking(LivenessPolicy::Continue)));
    assert!(!honours(&config("a"), parking(LivenessPolicy::Park)));
    assert!(!honours(&orchestrated, parking(LivenessPolicy::Park)));
    assert!(honours(&parks, parking(LivenessPolicy::Park)));
    assert!(!honours(&parks, parking(LivenessPolicy::Unknown)));
}

#[tokio::test]
async fn an_unknown_agent_is_refused() {
    let h = harness(TestPreparer::new(&["a"], Vec::new()));

    let refused = h
        .runtime
        .start(StartRun {
            agent: Some("nope".to_owned()),
            ..on_session("s1", "q")
        })
        .await;

    assert!(
        matches!(&refused, Err(StartError::NoSuchAgent(name)) if name == "nope"),
        "{refused:?}"
    );
}

/// The production preparer resolves agents as a request's `model` does.
#[test]
fn the_preparer_resolves_agents_as_a_request_does() {
    let preparer = |names: &[&str], default: Option<&str>| {
        RigBuilderPreparer::new(
            Arc::new(names.iter().map(|name| config(name)).collect()),
            PendingApprovals::new(),
        )
        .with_default_agent(default.map(str::to_owned))
    };
    let resolved = |preparer: &RigBuilderPreparer, agent: Option<&str>| {
        preparer
            .config(agent)
            .map(|config| config.agent_id().to_owned())
    };

    let one = preparer(&["a"], None);
    assert_eq!(resolved(&one, Some("anything")).unwrap(), "a");
    assert_eq!(resolved(&one, None).unwrap(), "a");

    let several = preparer(&["a", "b"], Some("b"));
    assert_eq!(resolved(&several, Some("a")).unwrap(), "a");
    assert_eq!(resolved(&several, None).unwrap(), "b");
    assert!(matches!(
        resolved(&several, Some("c")),
        Err(StartError::NoSuchAgent(name)) if name == "c"
    ));

    let no_default = preparer(&["a", "b"], None);
    assert!(matches!(
        resolved(&no_default, None),
        Err(StartError::AgentRequired)
    ));
}

/// The production preparer gives a single agent the client's tools only when
/// its config opts in, and only those `client_tool_filter` lets through.
#[tokio::test]
async fn the_preparer_gives_client_tools_only_to_an_agent_that_opts_in() {
    async fn client_tools_given(opted_in: bool) -> Vec<String> {
        let config = aura_config::load_config_from_str(&format!(
            r#"
[agent]
name = "a"
system_prompt = "Test"
enable_client_tools = {opted_in}
client_tool_filter = ["Read"]

[agent.llm]
provider = "openai"
api_key = "test"
model = "gpt-4o"
"#
        ))
        .unwrap();
        let tool = |name: &str| ClientTool {
            name: name.to_owned(),
            description: String::new(),
            parameters: serde_json::json!({ "type": "object" }),
        };
        let preparer =
            RigBuilderPreparer::new(Arc::new(vec![config.clone()]), PendingApprovals::new());
        let prepared = preparer
            .prepare(
                &config,
                PrepareRequest {
                    session: &SessionId::new("s1").unwrap(),
                    run_id: RunId::mint(),
                    req_headers: None,
                    client_tools: Some(vec![tool("Read"), tool("Shell")]),
                    run_tools: no_run_tools(),
                    skill_recorder: None,
                    mcp_servers_for_run: crate::mcp::McpServersForRun::default(),
                },
            )
            .await
            .unwrap();
        let PreparedForRun::Prepared(prepared) = prepared else {
            panic!("a single agent is prepared, not built");
        };
        let mut names: Vec<_> = prepared.client_tool_names.iter().cloned().collect();
        names.sort();
        names
    }

    assert_eq!(client_tools_given(true).await, ["Read"]);
    assert!(
        client_tools_given(false).await.is_empty(),
        "an agent that did not opt in gets no client tools"
    );
}

/// Listing reads the run store, so it filters by session and status there.
#[tokio::test]
async fn list_reads_runs_through_the_store() {
    let h = harness(TestPreparer::new(
        &["a"],
        vec![
            Prepared::Scripted(vec![ScriptedTurn::text("one")]),
            Prepared::Fail("broken".to_owned()),
            Prepared::Scripted(vec![ScriptedTurn::text("three")]),
        ],
    ));
    let mut runs = Vec::new();
    for session in ["s1", "s2", "s1"] {
        let run = h.runtime.start(on_session(session, "q")).await.unwrap();
        h.ended(run).await;
        runs.push(run);
    }
    let listed = |filter: RunFilter| {
        let runtime = &h.runtime;
        async move {
            runtime
                .list(&filter)
                .await
                .unwrap()
                .into_iter()
                .map(|facts| facts.run().run_id)
                .collect::<Vec<_>>()
        }
    };

    assert_eq!(listed(RunFilter::default()).await, runs);
    assert_eq!(
        listed(RunFilter {
            session: Some(SessionId::new("s1").unwrap()),
            ..RunFilter::default()
        })
        .await,
        vec![runs[0], runs[2]]
    );
    assert_eq!(
        listed(RunFilter {
            status: Some(RunStatus::Failed),
            ..RunFilter::default()
        })
        .await,
        vec![runs[1]]
    );
}

// ---------------------------------------------------------------------------
// Cancelling, timing out, and draining
// ---------------------------------------------------------------------------

fn last_lifecycle(events: &[Arc<SessionEvent>]) -> &LifecycleEvent {
    match &events.last().expect("the journal has events").payload {
        SessionEventPayload::Lifecycle(lifecycle) => lifecycle,
        other => panic!("not a lifecycle event: {other:?}"),
    }
}

/// A cancelled run ends `Cancelled` with the cause and the caller's words,
/// its token is cancelled, and its MCP calls are cancelled on their servers.
/// Cancelling a run that has ended does nothing.
#[tokio::test]
async fn a_cancelled_run_ends_with_the_cause_it_was_given() {
    let h = harness(TestPreparer::new(
        &["a"],
        vec![Prepared::Fake(vec![Step::Wait(Arc::new(Notify::new()))])],
    ));
    let run = h.runtime.start(on_session("s1", "q")).await.unwrap();
    eventually("the run is running", || {
        h.runtime
            .facts(&run)
            .is_some_and(|facts| facts.run().status == RunStatus::Running)
    })
    .await;

    assert!(h.runtime.cancel(
        &run,
        CancelCause::External,
        Some("the user pressed stop".to_owned())
    ));
    let facts = h.ended(run).await;

    assert_eq!(facts.run().status, RunStatus::Cancelled);
    match last_lifecycle(&h.journal(&SessionId::new("s1").unwrap()).await) {
        LifecycleEvent::Cancelled { cause, reason, .. } => {
            assert_eq!(*cause, CancelCause::External);
            assert_eq!(reason.as_deref(), Some("the user pressed stop"));
        }
        other => panic!("not Cancelled: {other:?}"),
    }
    assert!(h.runtime.shared.run(&run).unwrap().cancel.is_cancelled());
    assert_eq!(
        *h.preparer.closed.lock().unwrap(),
        vec![(run.to_string(), "run cancelled".to_owned())]
    );
    assert!(
        !h.runtime.cancel(&run, CancelCause::External, None),
        "an ended run cannot be cancelled"
    );
    assert!(
        !h.runtime
            .cancel(&RunId::mint(), CancelCause::External, None)
    );
}

/// A run stopped while a tool call waits on its MCP server ends: stopping it
/// cancels its MCP calls, which is what returns the call.
#[tokio::test]
async fn a_run_stopped_mid_tool_call_ends_once_its_mcp_calls_are_cancelled() {
    let h = harness(TestPreparer::new(
        &["a"],
        vec![Prepared::Fake(vec![Step::McpCall])],
    ));
    let run = h.runtime.start(on_session("s1", "q")).await.unwrap();
    eventually("the run is running", || {
        h.runtime
            .facts(&run)
            .is_some_and(|facts| facts.run().status == RunStatus::Running)
    })
    .await;

    assert!(h.runtime.cancel(&run, CancelCause::External, None));

    assert_eq!(h.ended(run).await.run().status, RunStatus::Cancelled);
    assert_eq!(h.preparer.closed.lock().unwrap().len(), 1);
}

/// A run cancelled while its agent is being prepared ends without starting:
/// the journal holds only its acceptance, the stop, and its cancellation.
#[tokio::test]
async fn a_run_cancelled_while_preparing_ends_without_starting() {
    let h = harness(
        TestPreparer::new(&["a"], vec![Prepared::Fake(Vec::new())]).gated(Arc::new(Notify::new())),
    );
    let run = h.runtime.start(on_session("s1", "q")).await.unwrap();

    assert!(h.runtime.cancel(&run, CancelCause::External, None));
    let facts = h.ended(run).await;

    assert_eq!(facts.run().status, RunStatus::Cancelled);
    assert_eq!(
        kinds(&h.journal(&SessionId::new("s1").unwrap()).await),
        vec!["accepted", "stop_requested", "cancelled"]
    );
    assert_eq!(
        h.runtime.session_state(&SessionId::new("s1").unwrap()),
        Some(AgentState::Done)
    );
}

/// A run still going when its timeout runs out is cancelled for the deadline.
#[tokio::test(start_paused = true)]
async fn a_run_past_its_timeout_is_cancelled_for_the_deadline() {
    let h = harness(TestPreparer::new(
        &["a"],
        vec![Prepared::Fake(vec![Step::Wait(Arc::new(Notify::new()))])],
    ));
    let after = Duration::from_secs(5);
    let run = h
        .runtime
        .start(StartRun {
            timeout: Some(after),
            ..on_session("s1", "q")
        })
        .await
        .unwrap();

    let facts = h.ended(run).await;

    assert_eq!(facts.run().status, RunStatus::Cancelled);
    let events = h.journal(&SessionId::new("s1").unwrap()).await;
    match last_lifecycle(&events) {
        LifecycleEvent::Cancelled { cause, .. } => {
            assert_eq!(*cause, CancelCause::Deadline { after });
        }
        other => panic!("not Cancelled: {other:?}"),
    }
    match &events[1].payload {
        SessionEventPayload::Lifecycle(LifecycleEvent::Started { timeout, .. }) => {
            assert_eq!(*timeout, Some(after));
        }
        other => panic!("not Started: {other:?}"),
    }
    assert_eq!(
        *h.preparer.closed.lock().unwrap(),
        vec![(run.to_string(), "run timed out".to_owned())]
    );
}

/// The `StopRequested` events in the given journal.
fn stop_requests(events: &[Arc<SessionEvent>]) -> Vec<&Arc<SessionEvent>> {
    events
        .iter()
        .filter(|event| kind(event) == "stop_requested")
        .collect()
}

/// When a run is stopped while it streams, it journals `StopRequested` with
/// the first stop's cause and reason, and its row shows the status stopping
/// until its ending. A second stop also stops the run but journals nothing
/// more, and the ending keeps the first stop's cause and reason.
#[tokio::test(start_paused = true)]
async fn a_stopped_run_journals_its_first_stop_before_its_ending() {
    let h = harness(TestPreparer::new(
        &["a"],
        vec![Prepared::Fake(vec![Step::Stall])],
    ));
    let Admitted {
        run,
        session,
        subscription,
    } = h
        .runtime
        .start_attached(on_session("s1", "q"), Attach::collecting())
        .await
        .unwrap();
    eventually("the run is running", || {
        h.runtime
            .facts(&run)
            .is_some_and(|facts| facts.run().status == RunStatus::Running)
    })
    .await;

    assert!(
        h.runtime
            .cancel(&run, CancelCause::External, Some("first".to_owned()))
    );
    let stopping_row = wait_for_row(&h, run, "reads stopping", |facts| {
        facts.run().status == RunStatus::Stopping
    })
    .await;
    assert!(
        h.runtime
            .cancel(&run, CancelCause::Shutdown, Some("second".to_owned())),
        "a later stop still stops"
    );
    let facts = h.ended(run).await;
    let events = h.journal(&session.id()).await;

    let journaled_stops = stop_requests(&events);
    assert_eq!(
        journaled_stops.len(),
        1,
        "one stop is journaled: {:?}",
        kinds(&events)
    );
    assert!(
        matches!(
            &journaled_stops[0].payload,
            SessionEventPayload::Lifecycle(LifecycleEvent::StopRequested { cause, reason })
                if *cause == CancelCause::External && reason.as_deref() == Some("first")
        ),
        "{:?}",
        journaled_stops[0].payload
    );
    assert_eq!(journaled_stops[0].run_id, Some(run));
    assert_eq!(
        stopping_row.run().latest_event,
        SessionEventRef::from(&**journaled_stops[0]),
        "the row read stopping from the stop on"
    );
    let stop_position = events
        .iter()
        .position(|event| kind(event) == "stop_requested");
    let ending_position = events.iter().position(|event| event.ends_run());
    assert!(stop_position < ending_position, "{:?}", kinds(&events));
    match last_lifecycle(&events) {
        LifecycleEvent::Cancelled { cause, reason, .. } => {
            assert_eq!(*cause, CancelCause::External);
            assert_eq!(reason.as_deref(), Some("first"));
        }
        other => panic!("not Cancelled: {other:?}"),
    }
    assert_eq!(facts.run().status, RunStatus::Cancelled);
    drop(subscription);
}

/// A run started with no observer has its stop journaled too, since the
/// runtime's recorder is running before any run is.
#[tokio::test]
async fn the_stop_of_a_run_started_with_no_observer_is_journaled() {
    let h = harness(TestPreparer::new(
        &["a"],
        vec![Prepared::Fake(vec![Step::Wait(Arc::new(Notify::new()))])],
    ));
    let run = h.runtime.start(on_session("s1", "q")).await.unwrap();
    eventually("the run is running", || {
        h.runtime
            .facts(&run)
            .is_some_and(|facts| facts.run().status == RunStatus::Running)
    })
    .await;

    assert!(h.runtime.cancel(&run, CancelCause::External, None));
    h.ended(run).await;
    let events = h.journal(&SessionId::new("s1").unwrap()).await;

    assert_eq!(
        stop_requests(&events).len(),
        1,
        "the stop is journaled: {:?}",
        kinds(&events)
    );
    let stop_position = events
        .iter()
        .position(|event| kind(event) == "stop_requested");
    let ending_position = events.iter().position(|event| event.ends_run());
    assert!(stop_position < ending_position, "{:?}", kinds(&events));
}

/// When a run is stopped before its `Accepted` reaches the journal, its
/// `StopRequested` is journaled after the `Accepted`, and the run then ends
/// without starting.
#[tokio::test]
async fn a_stop_made_before_the_runs_accepted_is_journaled_after_it() {
    let gate = Arc::new(Notify::new());
    let h = observe::harness_gating(
        TestPreparer::new(&["a"], vec![Prepared::Fake(Vec::new())]),
        DEFAULT_RETENTION,
        &gate,
        run_accepted,
    );
    let run = h.runtime.start(on_session("s1", "q")).await.unwrap();

    // The gate holds the `Accepted` until it is notified, so the stop comes
    // first.
    assert!(h.runtime.cancel(&run, CancelCause::External, None));
    gate.notify_one();
    let facts = h.ended(run).await;

    assert_eq!(
        kinds(&h.journal(&SessionId::new("s1").unwrap()).await),
        ["accepted", "stop_requested", "cancelled"]
    );
    assert_eq!(facts.run().status, RunStatus::Cancelled);
}

struct RefusingTheFirstAcceptedAtAGate {
    inner: Arc<InMemoryJournalStore>,
    gate: Arc<Notify>,
    /// Whether it has refused one.
    refused: std::sync::atomic::AtomicBool,
}

#[async_trait]
impl JournalStore for RefusingTheFirstAcceptedAtAGate {
    /// Holds the first `Accepted` at `gate`, then refuses it, and takes
    /// every other append.
    async fn append(
        &self,
        session: &SessionId,
        expected: Option<SequenceNumber>,
        id: SessionEventId,
        run_id: Option<RunId>,
        at: aura_events::Timestamp,
        payload: SessionEventPayload,
    ) -> Result<Arc<SessionEvent>, SessionStoreError> {
        if run_accepted(&payload) && !self.refused.swap(true, Ordering::SeqCst) {
            self.gate.notified().await;
            return Err(SessionStoreError::Request {
                reason: "refused".to_owned(),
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

/// A run is stopped while its `Accepted` is pending, and the journal then
/// refuses the `Accepted`. The run journals no `StopRequested` and no
/// ending, and nothing waits forever for them. The run settles, and the
/// stop returns `StopOutcome::NotHere`, since the run never had facts.
#[tokio::test]
async fn a_stop_of_a_run_whose_accepted_is_refused_is_never_journaled() {
    let gate = Arc::new(Notify::new());
    let runs = Arc::new(InMemoryRunStore::new());
    let journals = Arc::new(InMemoryJournalStore::new());
    let h = harness_with(
        TestPreparer::new(&["a"], vec![Prepared::Fake(Vec::new())]),
        DEFAULT_RETENTION,
        Arc::clone(&runs) as Arc<dyn RunStore>,
        runs,
        Arc::new(RefusingTheFirstAcceptedAtAGate {
            inner: Arc::clone(&journals),
            gate: Arc::clone(&gate),
            refused: std::sync::atomic::AtomicBool::new(false),
        }),
        journals,
    );
    let run = h.runtime.start(on_session("s1", "q")).await.unwrap();

    let mut stop = Box::pin(h.runtime.stop(&run, CancelCause::External, None));
    assert!(
        tokio::time::timeout(Duration::from_millis(20), &mut stop)
            .await
            .is_err(),
        "the stop waits while the run's `Accepted` is pending"
    );
    gate.notify_one();

    assert!(matches!(
        tokio::time::timeout(PATIENCE, stop)
            .await
            .expect("the stop answers")
            .unwrap(),
        StopOutcome::NotHere
    ));
    assert_eq!(
        h.settled(run).await,
        None,
        "a run whose `Accepted` was refused has no facts"
    );
    let events = h.journal(&SessionId::new("s1").unwrap()).await;
    assert!(
        stop_requests(&events).is_empty(),
        "no stop names a run that was never accepted: {:?}",
        kinds(&events)
    );
    assert!(
        events.iter().all(|event| event.run_id != Some(run)),
        "no event names a run that was never accepted: {:?}",
        kinds(&events)
    );
}

/// A drain abandons a run while the run's `Accepted` waits for the
/// journal's lock. The run gets no ending, no event on the session's stream
/// has its run id, and it settles.
#[tokio::test(start_paused = true)]
async fn a_run_abandoned_before_its_accepted_journals_nothing() {
    let gate = Arc::new(Notify::new());
    let h = observe::harness_gating(
        TestPreparer::new(&["a"], vec![Prepared::Fake(Vec::new())]),
        DEFAULT_RETENTION,
        &gate,
        observe::observer_attached,
    );
    let s = SessionId::new("s1").unwrap();
    // The gate stops an observer's attach event partway through its append,
    // and that append keeps the journal's lock. So the run's `Accepted`
    // waits for the lock until the drain aborts the run's task. The gate
    // lets the attach through after that.
    let attach = tokio::spawn({
        let runtime = Arc::clone(&h.runtime);
        let s = s.clone();
        async move { runtime.attach(&s, Attach::collecting()).await }
    });
    tokio::time::sleep(Duration::from_millis(10)).await;
    let run = h.runtime.start(on_session("s1", "q")).await.unwrap();
    let record = h
        .runtime
        .shared
        .run(&run)
        .expect("the runtime holds the run");

    let grace = Duration::from_secs(1);
    let opener = tokio::spawn({
        let gate = Arc::clone(&gate);
        async move {
            tokio::time::sleep(grace + grace / 2).await;
            gate.notify_one();
        }
    });
    h.runtime.drain(grace).await;
    opener.await.unwrap();
    drop(attach.await.unwrap());

    assert!(record.is_settled(), "the drain settled the run");
    assert!(record.facts().is_none(), "the run has no facts");
    let events = h.journal(&s).await;
    assert!(
        events.iter().all(|event| event.run_id != Some(run)),
        "no event names a run that was never accepted: {:?}",
        kinds(&events)
    );
}

/// A drain aborts a run's task while the run store is writing the row from
/// the run's `Accepted`. The run's ending is still journaled. The
/// `Accepted`'s append finishes on its own, so the run gets its facts. The
/// drain's `StopRequested` comes next, and then the ending.
#[tokio::test(start_paused = true)]
async fn a_run_abandoned_while_its_accepted_row_is_written_journals_its_ending() {
    let gate = Arc::new(Notify::new());
    let runs = Arc::new(InMemoryRunStore::new());
    let store = Arc::new(GatedRunStore::gating(&runs, Arc::clone(&gate), |facts| {
        facts.run().status == RunStatus::Preparing
    }));
    let h = harness_over(
        TestPreparer::new(&["a"], vec![Prepared::Fake(Vec::new())]),
        DEFAULT_RETENTION,
        Arc::clone(&store) as Arc<dyn RunStore>,
        Arc::clone(&runs),
    );
    let run = h.runtime.start(on_session("s1", "q")).await.unwrap();
    eventually("the run store is writing the run's accepted row", || {
        store.gated_writes.load(Ordering::SeqCst) == 1
    })
    .await;

    // The drain abandons the run when its first grace period runs out. The
    // gate lets the row write through halfway into the drain's second grace
    // period.
    let grace = Duration::from_secs(1);
    let opener = tokio::spawn({
        let gate = Arc::clone(&gate);
        async move {
            tokio::time::sleep(grace + grace / 2).await;
            gate.notify_one();
        }
    });
    h.runtime.drain(grace).await;
    opener.await.unwrap();

    assert_eq!(
        kinds(&h.journal(&SessionId::new("s1").unwrap()).await),
        ["accepted", "stop_requested", "cancelled"]
    );
    let row = runs.get(&run).await.unwrap().expect("the run has a row");
    assert_eq!(row.run().status, RunStatus::Cancelled);
}

/// When a run takes a stop, the stop returns once the run's facts show
/// `stopping`. It does not return while the gate holds back the run's
/// `StopRequested`, and returns at once after the gate opens. The snapshot
/// it returns is read at that point, so it shows the run stopping, or the
/// ending the stop caused if that has been journaled too.
#[tokio::test]
async fn a_stop_answers_once_the_run_reads_stopping() {
    let gate = Arc::new(Notify::new());
    let h = observe::harness_gating(
        TestPreparer::new(
            &["a"],
            vec![Prepared::Fake(vec![Step::Wait(Arc::new(Notify::new()))])],
        ),
        DEFAULT_RETENTION,
        &gate,
        stop_requested,
    );
    let run = h.runtime.start(on_session("s1", "q")).await.unwrap();
    eventually("the run is running", || {
        h.runtime
            .facts(&run)
            .is_some_and(|facts| facts.run().status == RunStatus::Running)
    })
    .await;

    let mut stop = Box::pin(h.runtime.stop(&run, CancelCause::External, None));
    assert!(
        tokio::time::timeout(Duration::from_millis(20), &mut stop)
            .await
            .is_err(),
        "the stop goes on waiting while the gate holds the `StopRequested`"
    );
    gate.notify_one();

    let outcome = tokio::time::timeout(PATIENCE, stop)
        .await
        .expect("the stop answers")
        .unwrap();
    let StopOutcome::Stopping(snapshot) = outcome else {
        panic!("the run took the stop: {outcome:?}");
    };
    assert!(
        matches!(
            snapshot.facts().run().status,
            RunStatus::Stopping | RunStatus::Cancelled
        ),
        "the snapshot shows the stop: {:?}",
        snapshot.facts().run().status
    );
    assert_eq!(
        stop_requests(&h.journal(&SessionId::new("s1").unwrap()).await).len(),
        1
    );
    assert_eq!(h.ended(run).await.run().status, RunStatus::Cancelled);
}

/// Draining stops every live run for shutdown, refuses later starts, and
/// lets go of every run and session the runtime held. A run the drain
/// stopped ends with no reason. A run the drain had to abandon would end
/// with a reason saying it did not stop in time.
#[tokio::test]
async fn drain_cancels_live_runs_for_shutdown_and_refuses_new_starts() {
    let h = harness(TestPreparer::new(
        &["a"],
        vec![
            Prepared::Fake(vec![Step::Wait(Arc::new(Notify::new()))]),
            Prepared::Fake(vec![Step::Wait(Arc::new(Notify::new()))]),
        ],
    ));
    let first = h.runtime.start(on_session("s1", "q")).await.unwrap();
    let second = h.runtime.start(on_session("s2", "q")).await.unwrap();

    h.runtime.drain(PATIENCE).await;

    for (run, session) in [(first, "s1"), (second, "s2")] {
        let stored = h.runs.get(&run).await.unwrap().unwrap();
        assert_eq!(stored.run().status, RunStatus::Cancelled);
        match last_lifecycle(&h.journal(&SessionId::new(session).unwrap()).await) {
            LifecycleEvent::Cancelled { cause, reason, .. } => {
                assert_eq!(*cause, CancelCause::Shutdown);
                assert_eq!(*reason, None, "the drain stopped the run");
            }
            other => panic!("not Cancelled: {other:?}"),
        }
        assert_eq!(
            h.runtime.facts(&run),
            None,
            "the drained runtime holds no run"
        );
        assert_eq!(
            h.runtime.session_state(&SessionId::new(session).unwrap()),
            None,
            "the drained runtime holds no session"
        );
    }
    let refused = h.runtime.start(on_session("s3", "q")).await;
    assert!(
        matches!(refused, Err(StartError::ShuttingDown)),
        "{refused:?}"
    );
}

/// A run that does not stop within the grace period is abandoned: its task
/// is aborted, its ending is written for it, and the drain returns.
#[tokio::test(start_paused = true)]
async fn drain_abandons_a_run_that_does_not_stop() {
    let h = harness(TestPreparer::new(
        &["a"],
        vec![Prepared::Fake(vec![Step::Stall])],
    ));
    let run = h.runtime.start(on_session("s1", "q")).await.unwrap();
    eventually("the run is running", || {
        h.runtime
            .facts(&run)
            .is_some_and(|facts| facts.run().status == RunStatus::Running)
    })
    .await;

    h.runtime.drain(Duration::from_secs(1)).await;

    let facts = h.runs.get(&run).await.unwrap().unwrap();
    assert_eq!(facts.run().status, RunStatus::Cancelled);
    assert!(facts.run().ended_at.is_some());
    let events = h.journal(&SessionId::new("s1").unwrap()).await;
    match last_lifecycle(&events) {
        LifecycleEvent::Cancelled { cause, reason, .. } => {
            assert_eq!(*cause, CancelCause::Shutdown);
            assert!(
                reason.as_deref().is_some_and(|m| m.contains("grace")),
                "{reason:?}"
            );
        }
        other => panic!("not Cancelled: {other:?}"),
    }
    assert_eq!(
        events.iter().filter(|event| event.ends_run()).count(),
        1,
        "the run has one ending"
    );
}

/// While one start waits on a stalled journal store, a start on another
/// session and a drain both still finish. The stalled start is refused once
/// the store answers, because the drain has begun by then.
#[tokio::test(start_paused = true)]
async fn a_stalled_journal_store_does_not_block_other_starts_or_a_drain() {
    let (h, journals, gate) = harness_stalling_on("slow", vec![Prepared::Fake(Vec::new())]);

    let slow = tokio::spawn({
        let runtime = Arc::clone(&h.runtime);
        async move { runtime.start(on_session("slow", "q")).await }
    });
    eventually("the slow session's journal is opening", || {
        journals.stalled.load(Ordering::SeqCst) == 1
    })
    .await;

    let other = tokio::time::timeout(PATIENCE, h.runtime.start(on_session("s2", "q")))
        .await
        .expect("a start on another session is not held up by the stalled store")
        .unwrap();
    tokio::time::timeout(PATIENCE, h.runtime.drain(Duration::from_secs(1)))
        .await
        .expect("the drain is not held up by the stalled store");
    assert!(
        h.runs
            .get(&other)
            .await
            .unwrap()
            .is_some_and(|facts| facts.run().status.is_terminal()),
        "the other session's run ended"
    );

    gate.notify_one();
    let refused = slow.await.unwrap();
    assert!(
        matches!(refused, Err(StartError::ShuttingDown)),
        "{refused:?}"
    );
}

/// Two starts racing to open the same new session admit one run between
/// them; the other is refused for that run. One opens the session's journal,
/// and the other waits for it and finds the session it opened.
#[tokio::test(start_paused = true)]
async fn two_starts_racing_on_a_new_session_admit_one_run() {
    let (h, journals, gate) = harness_stalling_on("new", vec![Prepared::Fake(Vec::new())]);
    let start = || {
        let runtime = Arc::clone(&h.runtime);
        tokio::spawn(async move { runtime.start(on_session("new", "q")).await })
    };
    let (first, second) = (start(), start());
    eventually("a start is opening the session's journal", || {
        journals.stalled.load(Ordering::SeqCst) == 1
    })
    .await;
    // Lets the other start reach its wait for the opening.
    tokio::time::sleep(Duration::from_millis(10)).await;
    assert_eq!(
        journals.stalled.load(Ordering::SeqCst),
        1,
        "the other start waits for the opening rather than opening the journal too"
    );

    gate.notify_waiters();
    let (first, second) = (first.await.unwrap(), second.await.unwrap());

    let (admitted, refused) = match (first, second) {
        (Ok(run), Err(refused)) | (Err(refused), Ok(run)) => (run, refused),
        other => panic!("one start is admitted and one refused, got {other:?}"),
    };
    assert!(
        matches!(refused, StartError::RunInProgress(live) if live == admitted),
        "{refused:?}"
    );
}

/// When a caller stops a run before a drain does, the run keeps the caller's
/// cause and reason, even if the drain has to abandon it.
#[tokio::test(start_paused = true)]
async fn an_abandoned_run_keeps_the_cause_it_was_first_stopped_for() {
    let h = harness(TestPreparer::new(
        &["a"],
        vec![Prepared::Fake(vec![Step::Stall])],
    ));
    let run = h.runtime.start(on_session("s1", "q")).await.unwrap();
    eventually("the run is running", || {
        h.runtime
            .facts(&run)
            .is_some_and(|facts| facts.run().status == RunStatus::Running)
    })
    .await;

    assert!(h.runtime.cancel(
        &run,
        CancelCause::External,
        Some("the user pressed stop".to_owned())
    ));
    h.runtime.drain(STOP_GRACE / 5).await;

    let events = h.journal(&SessionId::new("s1").unwrap()).await;
    match last_lifecycle(&events) {
        LifecycleEvent::Cancelled { cause, reason, .. } => {
            assert_eq!(*cause, CancelCause::External);
            assert_eq!(reason.as_deref(), Some("the user pressed stop"));
        }
        other => panic!("not Cancelled: {other:?}"),
    }
    assert_eq!(
        events.iter().filter(|event| event.ends_run()).count(),
        1,
        "the run has one ending"
    );
}

/// The run store gets a run's ending as part of the ending's append, before
/// the run's record shows the ending and before the ending frees the
/// session. While the gate holds that write, the record and the row both
/// show the run as running, and a next start on the session is refused.
/// Once the write is done, both show the run as finished.
#[tokio::test]
async fn the_next_start_waits_for_the_last_runs_ending_to_reach_the_store() {
    let runs = Arc::new(InMemoryRunStore::new());
    let gate = Arc::new(Notify::new());
    let store = Arc::new(GatedRunStore::over(&runs, Arc::clone(&gate)));
    let h = harness_over(
        TestPreparer::new(
            &["a"],
            vec![Prepared::Fake(Vec::new()), Prepared::Fake(Vec::new())],
        ),
        DEFAULT_RETENTION,
        Arc::clone(&store) as Arc<dyn RunStore>,
        Arc::clone(&runs),
    );
    let first = h.runtime.start(on_session("s1", "q")).await.unwrap();
    eventually("the first run is writing its ending", || {
        store.gated_writes.load(Ordering::SeqCst) == 1
    })
    .await;

    assert_eq!(
        h.runtime.facts(&first).map(|facts| facts.run().status),
        Some(RunStatus::Running),
        "the record shows the ending only once the store has it"
    );
    assert_eq!(
        runs.get(&first)
            .await
            .unwrap()
            .map(|facts| facts.run().status),
        Some(RunStatus::Running)
    );
    let refused = h.runtime.start(on_session("s1", "q")).await;
    assert!(
        matches!(refused, Err(StartError::RunInProgress(live)) if live == first),
        "{refused:?}"
    );

    gate.notify_one();
    assert_eq!(h.ended(first).await.run().status, RunStatus::Finished);
    let next = h.runtime.start(on_session("s1", "q")).await;
    assert!(next.is_ok(), "{next:?}");
    gate.notify_one();
}

/// A run that is still writing its own ending when the grace period runs
/// out is not abandoned. The drain waits for that ending, and the run keeps
/// it.
#[tokio::test(start_paused = true)]
async fn drain_waits_for_a_run_already_writing_its_ending() {
    let gate = Arc::new(Notify::new());
    let runs = Arc::new(InMemoryRunStore::new());
    let store = Arc::new(GatedRunStore::over(&runs, Arc::clone(&gate)));
    let h = harness_over(
        TestPreparer::new(&["a"], vec![Prepared::Fake(Vec::new())]),
        DEFAULT_RETENTION,
        Arc::clone(&store) as Arc<dyn RunStore>,
        runs,
    );
    let run = h.runtime.start(on_session("s1", "q")).await.unwrap();
    eventually("the run is writing its ending", || {
        store.gated_writes.load(Ordering::SeqCst) == 1
    })
    .await;

    let grace = Duration::from_secs(1);
    let opener = tokio::spawn({
        let gate = Arc::clone(&gate);
        async move {
            tokio::time::sleep(grace + grace / 2).await;
            gate.notify_one();
        }
    });
    h.runtime.drain(grace).await;

    let facts = h.runs.get(&run).await.unwrap().unwrap();
    assert_eq!(
        facts.run().status,
        RunStatus::Finished,
        "the drain returned with the ending written"
    );
    let events = h.journal(&SessionId::new("s1").unwrap()).await;
    assert_eq!(kind(events.last().unwrap()), "finished");
    assert_eq!(
        events.iter().filter(|event| event.ends_run()).count(),
        1,
        "the run has one ending"
    );
    opener.await.unwrap();
}

/// An ended run stays held for the retention window, so a subscriber that
/// arrives after the end still reads it, and is let go after; its session
/// goes with it, and a later start on the session continues its sequence.
#[tokio::test(start_paused = true)]
async fn an_ended_run_is_kept_for_the_retention_window() {
    use futures::StreamExt;

    let retention = Duration::from_secs(60);
    let h = harness_retaining(
        TestPreparer::new(
            &["a"],
            vec![
                Prepared::Scripted(vec![ScriptedTurn::text("one")]),
                Prepared::Scripted(vec![ScriptedTurn::text("two")]),
            ],
        ),
        retention,
    );
    let session = SessionId::new("s1").unwrap();
    let run = h.runtime.start(on_session("s1", "q")).await.unwrap();
    let facts = h.ended(run).await;

    let journal = Arc::clone(
        &h.runtime
            .shared
            .lock_sessions()
            .get(&session)
            .unwrap()
            .journal,
    );
    let mut late = journal.subscribe(crate::journal::Cursor::From(facts.run().first_event.seq));
    let mut seen = Vec::new();
    while let Some(crate::journal::JournalItem::Recorded(event)) = late.next().await {
        let ended = event.ends_run();
        seen.push(event);
        if ended {
            break;
        }
    }
    assert_eq!(kinds(&seen).first(), Some(&"accepted"));
    assert_eq!(kinds(&seen).last(), Some(&"finished"));
    assert_eq!(h.runtime.facts(&run), Some(facts.clone()));

    tokio::time::sleep(retention + Duration::from_secs(1)).await;
    eventually("the run is let go", || h.runtime.facts(&run).is_none()).await;
    assert_eq!(h.runtime.session_state(&session), None);
    drop(journal);
    assert!(
        late.next().await.is_none(),
        "the session's journal is gone, so its subscription ends"
    );
    assert_eq!(
        h.runs.get(&run).await.unwrap(),
        Some(facts.clone()),
        "the store keeps the run's facts"
    );

    let next = h.runtime.start(on_session("s1", "q")).await.unwrap();
    let next = h.ended(next).await;
    assert_eq!(
        next.run().first_event.seq,
        facts.run().latest_event.seq.next()
    );
}

/// Letting an ended run go leaves its session alone while a later run on it
/// is still live.
#[tokio::test(start_paused = true)]
async fn retiring_a_run_keeps_a_session_whose_next_run_is_live() {
    let retention = Duration::from_secs(60);
    let gate = Arc::new(Notify::new());
    let h = harness_retaining(
        TestPreparer::new(
            &["a"],
            vec![
                Prepared::Scripted(vec![ScriptedTurn::text("one")]),
                Prepared::Fake(vec![Step::Wait(Arc::clone(&gate))]),
            ],
        ),
        retention,
    );
    let session = SessionId::new("s1").unwrap();
    let first = h.runtime.start(on_session("s1", "q")).await.unwrap();
    h.ended(first).await;
    let second = h.runtime.start(on_session("s1", "q")).await.unwrap();
    eventually("the second run is running", || {
        h.runtime
            .facts(&second)
            .is_some_and(|facts| facts.run().status == RunStatus::Running)
    })
    .await;

    tokio::time::sleep(retention + Duration::from_secs(1)).await;
    eventually("the first run is let go", || {
        h.runtime.facts(&first).is_none()
    })
    .await;

    assert_eq!(
        h.runtime.session_state(&session),
        Some(AgentState::Running),
        "the session stays while its second run is live"
    );
    gate.notify_one();
    assert_eq!(h.ended(second).await.run().status, RunStatus::Finished);
}

/// Letting the runs of a session whose journal is fenced (two writers
/// detected) go after their retention lets the session's record go too, and the session stays
/// closed: a later start is refused with the conflict and opens no record.
#[tokio::test(start_paused = true)]
async fn retiring_the_runs_of_a_fenced_session_lets_it_go_closed() {
    let retention = Duration::from_secs(60);
    // The second run is never prepared, so the preparer's list below has no
    // entry for it.
    let h = harness_retaining(
        TestPreparer::new(
            &["a"],
            vec![Prepared::Scripted(vec![ScriptedTurn::text("one")])],
        ),
        retention,
    );
    let session = SessionId::new("s1").unwrap();
    let first = h.runtime.start(on_session("s1", "q")).await.unwrap();
    h.ended(first).await;
    h.journals
        .append(
            &session,
            h.journals.latest(&session).await.unwrap(),
            SessionEventId::mint(),
            None,
            aura_events::Timestamp::now(),
            SessionEventPayload::Agent(AgentEvent::single_agent(AgentEventPayload::TextDelta {
                content: "from another writer".to_owned(),
            })),
        )
        .await
        .unwrap();
    // The other writer's event is already in the store, so the journal
    // refuses the second run's `Accepted` and is fenced (two writers
    // detected). The run has no facts.
    let second = h.runtime.start(on_session("s1", "q")).await.unwrap();
    assert_eq!(h.settled(second).await, None);
    assert!(
        matches!(
            h.runtime.start(on_session("s1", "q")).await,
            Err(StartError::Store(SessionStoreError::Conflict { .. }))
        ),
        "the fenced session takes no start"
    );

    tokio::time::sleep(retention + Duration::from_secs(1)).await;
    eventually("both runs and the session are let go", || {
        h.runtime.facts(&first).is_none()
            && h.runtime.facts(&second).is_none()
            && h.runtime.shared.lock_sessions().get(&session).is_none()
    })
    .await;

    assert!(
        matches!(
            h.runtime.start(on_session("s1", "q")).await,
            Err(StartError::Store(SessionStoreError::Conflict { .. }))
        ),
        "the session stays closed once it is let go"
    );
    assert!(
        h.runtime.shared.lock_sessions().get(&session).is_none(),
        "the refused start opens no record"
    );
}

// ---------------------------------------------------------------------------
// Endings the stream decides
// ---------------------------------------------------------------------------

/// A run that calls a tool its client executes yields to the client and
/// finishes on the yield's error.
#[tokio::test]
async fn a_run_that_yields_to_a_client_tool_finishes() {
    let h = harness(TestPreparer::new(
        &["a"],
        vec![Prepared::Fake(vec![Step::ClientToolCall])],
    ));

    let run = h.runtime.start(on_session("s1", "q")).await.unwrap();
    let facts = h.ended(run).await;

    assert_eq!(facts.run().status, RunStatus::Finished);
    assert_eq!(
        kind(
            h.journal(&SessionId::new("s1").unwrap())
                .await
                .last()
                .unwrap()
        ),
        "finished"
    );
}

/// A run that yields to a client tool reads nothing after the yield.
#[tokio::test]
async fn a_run_that_yields_to_a_client_tool_takes_no_further_turn() {
    let h = harness(TestPreparer::new(
        &["a"],
        vec![Prepared::Fake(vec![
            Step::ClientToolCall,
            Step::Emit(Box::new(AgentEventPayload::TextDelta {
                content: "a reply to the placeholder".to_owned(),
            })),
        ])],
    ));

    let run = h.runtime.start(on_session("s1", "q")).await.unwrap();
    h.ended(run).await;

    let journal = h.journal(&SessionId::new("s1").unwrap()).await;
    let kinds = kinds(&journal);
    assert_eq!(kinds.last(), Some(&"finished"), "{kinds:?}");
    assert!(!kinds.contains(&"text_delta"), "{kinds:?}");
}

/// A prepared agent whose model calls the client tool `lookup` stops at the
/// call: rig still asks the model for the turn after the hook's error, but
/// the run never reads that turn, so the model is asked once and no answer
/// to the tool's marker reaches the journal. The call and its arguments do.
#[tokio::test]
async fn a_prepared_agent_that_calls_a_client_tool_stops_at_the_call() {
    use crate::orchestration::ScriptedToolCall;
    use crate::passthrough_tool::PassthroughTool;

    let model = ScriptedCompletionModel::new(vec![
        ScriptedTurn::tool_calls(vec![ScriptedToolCall::new(
            "call-1",
            "lookup",
            serde_json::json!({ "q": "x" }),
        )]),
        ScriptedTurn::text("a reply to the marker"),
    ]);
    let requests = model.requests();
    let agent = rig::agent::AgentBuilder::new(model)
        .tool(PassthroughTool::new(
            "lookup".to_owned(),
            "Looks a thing up.".to_owned(),
            serde_json::json!({ "type": "object" }),
        ))
        .build();
    let mut prepared = prepared_agent(
        ProviderAgent::Scripted(agent),
        ForwardedHeaders::default(),
        None,
    );
    prepared.turn_nudge = None;
    prepared.max_depth = 4;
    prepared.client_tool_names = std::collections::HashSet::from(["lookup".to_owned()]);
    let h = harness(TestPreparer::new(
        &["a"],
        vec![Prepared::Ready(Arc::new(prepared))],
    ));

    let run = h.runtime.start(on_session("s1", "q")).await.unwrap();
    assert_eq!(h.ended(run).await.run().status, RunStatus::Finished);

    assert_eq!(requests.lock().unwrap().len(), 1, "the model is asked once");
    let journal = h.journal(&SessionId::new("s1").unwrap()).await;
    assert!(
        !kinds(&journal).contains(&"text_delta"),
        "{:?}",
        kinds(&journal)
    );
    let calls: Vec<_> = journal
        .iter()
        .filter_map(|event| match &event.payload {
            SessionEventPayload::Agent(AgentEvent {
                payload:
                    AgentEventPayload::ToolRequested {
                        tool_name,
                        arguments,
                        ..
                    },
                ..
            }) => Some((tool_name.to_string(), arguments.clone())),
            _ => None,
        })
        .collect();
    assert_eq!(
        calls,
        [("lookup".to_owned(), serde_json::json!({ "q": "x" }))]
    );
    assert_eq!(kind(journal.last().unwrap()), "finished");
}

/// A run whose task panics fails like any other error, so the session is
/// freed for its next run.
#[tokio::test]
async fn a_panicking_run_fails_and_frees_its_session() {
    let h = harness(TestPreparer::new(
        &["a"],
        vec![
            Prepared::Fake(vec![Step::Panic]),
            Prepared::Fake(Vec::new()),
        ],
    ));

    let run = h.runtime.start(on_session("s1", "q")).await.unwrap();
    let facts = h.ended(run).await;

    assert_eq!(facts.run().status, RunStatus::Failed);
    match last_lifecycle(&h.journal(&SessionId::new("s1").unwrap()).await) {
        LifecycleEvent::Failed { error, .. } => {
            assert!(error.contains("the fake agent panicked"), "{error}");
        }
        other => panic!("not Failed: {other:?}"),
    }
    assert_eq!(
        h.runtime.session_state(&SessionId::new("s1").unwrap()),
        Some(AgentState::Done)
    );
    let next = h.runtime.start(on_session("s1", "again")).await.unwrap();
    assert_eq!(h.ended(next).await.run().status, RunStatus::Finished);
}

/// The record of a new run on the session `s1`, held by no runtime, whose
/// `Accepted` never lands, so its stop is never written.
async fn record_on_s1() -> Arc<RunRecord> {
    struct NoProjection;
    #[async_trait::async_trait]
    impl crate::journal::JournalProjection for NoProjection {
        async fn apply(&self, _event: &SessionEvent) {}
    }
    let id = SessionId::new("s1").unwrap();
    let journal = crate::journal::SessionJournal::open(
        id.clone(),
        Arc::new(InMemoryJournalStore::new()),
        Box::new(NoProjection),
    )
    .await
    .unwrap();
    Arc::new(RunRecord::new(
        RunId::mint(),
        RunSession::Plain(id),
        Liveness::default(),
        Arc::new(journal),
        crate::journal::WriteOutcome::default(),
        std::sync::Weak::new(),
    ))
}

/// The first stop's cause is the one kept. Once the run's stream has ended,
/// stops are refused, so the run keeps the ending it reached.
#[tokio::test]
async fn a_stop_after_the_stream_ended_is_refused() {
    let record = record_on_s1().await;
    assert!(record.stop(CancelCause::External, Some("first".to_owned())));
    assert!(
        record.stop(CancelCause::Shutdown, None),
        "a later stop still stops"
    );
    assert_eq!(
        record.stopped(),
        Some((CancelCause::External, Some("first".to_owned())))
    );
    assert!(record.cancel.is_cancelled());

    let record = record_on_s1().await;
    record.close_to_stops();
    assert!(!record.stop(CancelCause::External, None));
    assert_eq!(record.stopped(), None);
    assert!(!record.cancel.is_cancelled());
}

/// A stopped run whose provider never answers cannot see the stop, so its
/// stream is dropped after the stop grace and the run ends cancelled.
#[tokio::test(start_paused = true)]
async fn a_stopped_run_whose_stream_does_not_end_is_dropped_after_the_grace() {
    let h = harness(TestPreparer::new(
        &["a"],
        vec![Prepared::Fake(vec![Step::Stall])],
    ));
    let run = h.runtime.start(on_session("s1", "q")).await.unwrap();
    eventually("the run is running", || {
        h.runtime
            .facts(&run)
            .is_some_and(|facts| facts.run().status == RunStatus::Running)
    })
    .await;
    let stopped_at = tokio::time::Instant::now();

    assert!(h.runtime.cancel(&run, CancelCause::External, None));
    let facts = h.ended(run).await;

    assert_eq!(facts.run().status, RunStatus::Cancelled);
    assert!(
        stopped_at.elapsed() >= STOP_GRACE,
        "the stream was given the grace: {:?}",
        stopped_at.elapsed()
    );
    assert_eq!(h.preparer.closed.lock().unwrap().len(), 1);
    assert_eq!(
        h.runtime.session_state(&SessionId::new("s1").unwrap()),
        Some(AgentState::Done)
    );
}

/// A stopped run whose MCP close never returns still ends: the close gets
/// `MCP_CLOSE_TIMEOUT`, then the stream gets the stop grace.
#[tokio::test(start_paused = true)]
async fn a_stopped_run_whose_mcp_close_hangs_still_ends() {
    let h = harness(TestPreparer::new(
        &["a"],
        vec![Prepared::Fake(vec![Step::CloseHangs, Step::Stall])],
    ));
    let run = h.runtime.start(on_session("s1", "q")).await.unwrap();
    eventually("the run is running", || {
        h.runtime
            .facts(&run)
            .is_some_and(|facts| facts.run().status == RunStatus::Running)
    })
    .await;
    let stopped_at = tokio::time::Instant::now();

    assert!(h.runtime.cancel(&run, CancelCause::External, None));
    // Longer than `Harness::ended` waits, which is the close and the grace
    // together.
    let record = h
        .runtime
        .shared
        .run(&run)
        .expect("the runtime holds the run");
    let mut watch = record.watch();
    let facts = tokio::time::timeout(
        MCP_CLOSE_TIMEOUT + STOP_GRACE + PATIENCE,
        watch.wait_for(|facts| {
            facts
                .as_ref()
                .is_some_and(|facts| facts.run().status.is_terminal())
        }),
    )
    .await
    .expect("the run ends in time")
    .expect("the run's record is alive")
    .clone()
    .expect("the run's ending is applied to its facts");

    assert_eq!(facts.run().status, RunStatus::Cancelled);
    assert!(
        stopped_at.elapsed() >= MCP_CLOSE_TIMEOUT + STOP_GRACE,
        "the close and then the stream were each given their time: {:?}",
        stopped_at.elapsed()
    );
    assert_eq!(h.preparer.closed.lock().unwrap().len(), 1);
    assert_eq!(
        h.runtime.session_state(&SessionId::new("s1").unwrap()),
        Some(AgentState::Done)
    );
}

/// A session whose journal another writer fenced (two writers detected) is
/// not opened again for its next run: the start is refused with the
/// conflict, and nothing goes on the stream after the other writer's event.
#[tokio::test]
async fn a_fenced_journal_refuses_the_next_run() {
    // Neither later run is prepared, so the preparer's list below has no
    // entry for them.
    let h = harness(TestPreparer::new(
        &["a"],
        vec![Prepared::Scripted(vec![ScriptedTurn::text("one")])],
    ));
    let session = SessionId::new("s1").unwrap();
    let first = h.runtime.start(on_session("s1", "q")).await.unwrap();
    h.ended(first).await;

    let elsewhere = h
        .journals
        .append(
            &session,
            h.journals.latest(&session).await.unwrap(),
            SessionEventId::mint(),
            None,
            aura_events::Timestamp::now(),
            SessionEventPayload::Agent(AgentEvent::single_agent(AgentEventPayload::TextDelta {
                content: "from another writer".to_owned(),
            })),
        )
        .await
        .unwrap();

    // The other writer's event is already in the store, so the journal
    // refuses the second run's `Accepted` and is fenced (two writers
    // detected). That run fails with no facts and no row.
    let second = h.runtime.start(on_session("s1", "q")).await.unwrap();
    assert_eq!(h.settled(second).await, None);
    assert_eq!(h.runs.get(&second).await.unwrap(), None);
    assert_eq!(h.runtime.session_state(&session), None);

    assert!(
        matches!(
            h.runtime.start(on_session("s1", "q")).await,
            Err(StartError::Store(SessionStoreError::Conflict { .. }))
        ),
        "the fenced session takes no start"
    );
    let events = h.journal(&session).await;
    assert_eq!(
        events.last().map(|event| event.id),
        Some(elsewhere.id),
        "nothing goes on the stream after the other writer's event"
    );
}

/// Two drains at once write one ending: the second to abandon a run finds
/// its ending taken and waits for it.
#[tokio::test(start_paused = true)]
async fn concurrent_drains_write_one_ending() {
    let h = harness(TestPreparer::new(
        &["a"],
        vec![Prepared::Fake(vec![Step::Stall])],
    ));
    let run = h.runtime.start(on_session("s1", "q")).await.unwrap();
    eventually("the run is running", || {
        h.runtime
            .facts(&run)
            .is_some_and(|facts| facts.run().status == RunStatus::Running)
    })
    .await;

    let grace = Duration::from_secs(1);
    tokio::join!(h.runtime.drain(grace), h.runtime.drain(grace));

    let events = h.journal(&SessionId::new("s1").unwrap()).await;
    assert_eq!(
        events.iter().filter(|event| event.ends_run()).count(),
        1,
        "the run has one ending: {:?}",
        kinds(&events)
    );
    assert_eq!(
        h.runs.get(&run).await.unwrap().unwrap().run().status,
        RunStatus::Cancelled
    );
}

/// A drain whose store never finishes an abandoned run's ending still
/// returns once the grace period has run out again.
#[tokio::test(start_paused = true)]
async fn drain_gives_up_on_an_ending_the_store_never_finishes() {
    let runs = Arc::new(InMemoryRunStore::new());
    let store = Arc::new(GatedRunStore::over(&runs, Arc::new(Notify::new())));
    let h = harness_over(
        TestPreparer::new(&["a"], vec![Prepared::Fake(vec![Step::Stall])]),
        DEFAULT_RETENTION,
        Arc::clone(&store) as Arc<dyn RunStore>,
        runs,
    );
    let run = h.runtime.start(on_session("s1", "q")).await.unwrap();
    eventually("the run is running", || {
        h.runtime
            .facts(&run)
            .is_some_and(|facts| facts.run().status == RunStatus::Running)
    })
    .await;

    let grace = Duration::from_secs(1);
    tokio::time::timeout(PATIENCE, h.runtime.drain(grace))
        .await
        .expect("the drain returns although the store never finishes");

    assert_eq!(store.gated_writes.load(Ordering::SeqCst), 1);
    assert_eq!(
        h.runtime.facts(&run),
        None,
        "the drained runtime holds no run"
    );
    assert_eq!(
        kinds(&h.journal(&SessionId::new("s1").unwrap()).await).last(),
        Some(&"cancelled"),
        "the ending reached the journal before the store stalled"
    );
}

/// When the run store panics on a run's final write, the run keeps the
/// ending it reached, since a panic in the journal's projection does not
/// fail the ending's append. The run is retired like any ended run.
#[tokio::test(start_paused = true)]
async fn a_run_whose_final_store_write_panics_keeps_its_ending() {
    let retention = Duration::from_secs(60);
    let runs = Arc::new(InMemoryRunStore::new());
    let h = harness_over(
        TestPreparer::new(&["a"], vec![Prepared::Fake(Vec::new())]),
        retention,
        Arc::new(PanickingRunStore {
            inner: Arc::clone(&runs),
            ending_writes: std::sync::atomic::AtomicUsize::new(0),
        }) as Arc<dyn RunStore>,
        runs,
    );
    let session = SessionId::new("s1").unwrap();

    let run = h.runtime.start(on_session("s1", "q")).await.unwrap();
    let facts = h.ended(run).await;

    assert_eq!(facts.run().status, RunStatus::Finished);
    assert_eq!(kind(h.journal(&session).await.last().unwrap()), "finished");
    assert_eq!(h.runtime.session_state(&session), Some(AgentState::Done));

    tokio::time::sleep(retention + Duration::from_secs(1)).await;
    eventually("the run is let go", || h.runtime.facts(&run).is_none()).await;
    assert_eq!(
        h.runtime.session_state(&session),
        None,
        "the session goes once it holds nothing"
    );
}

/// When a run's ending panics while it is written, the ending the run
/// decided is written again, with the same id, and its facts and its row
/// both show it. The run is retired like any ended run, so its session does
/// not stay held.
#[tokio::test(start_paused = true)]
async fn a_run_whose_ending_panics_while_written_keeps_the_ending_it_decided() {
    let retention = Duration::from_secs(60);
    let runs = Arc::new(InMemoryRunStore::new());
    let journals = Arc::new(InMemoryJournalStore::new());
    let h = harness_with(
        TestPreparer::new(&["a"], vec![Prepared::Fake(Vec::new())]),
        retention,
        Arc::clone(&runs) as Arc<dyn RunStore>,
        runs,
        Arc::new(PanickingJournalStore::over(&journals)) as Arc<dyn JournalStore>,
        journals,
    );
    let session = SessionId::new("s1").unwrap();

    let run = h.runtime.start(on_session("s1", "q")).await.unwrap();
    let facts = h.ended(run).await;

    assert_eq!(facts.run().status, RunStatus::Finished);
    assert!(facts.run().ended_at.is_some());
    assert_eq!(stored(&h, run).await, facts);
    let events = h.journal(&session).await;
    assert_eq!(
        kinds(&events)
            .iter()
            .filter(|kind| **kind == "usage")
            .count(),
        1,
        "the closing reading that landed is not written again: {:?}",
        kinds(&events)
    );
    assert_eq!(
        events.iter().filter(|event| event.ends_run()).count(),
        1,
        "the panicked ending never reached the journal: {:?}",
        kinds(&events)
    );
    let decided = h
        .runtime
        .shared
        .run(&run)
        .and_then(|record| record.emitted_ending())
        .expect("the run's decided ending is on its record");
    assert_eq!(
        decided.events.last().map(|event| event.id),
        events.last().map(|event| event.id),
        "the ending written is the one the run decided"
    );
    assert_eq!(h.runtime.session_state(&session), Some(AgentState::Done));

    tokio::time::sleep(retention + Duration::from_secs(1)).await;
    eventually("the run is let go", || h.runtime.facts(&run).is_none()).await;
    assert_eq!(
        h.runtime.session_state(&session),
        None,
        "the session goes once it holds nothing"
    );
}

/// A run whose ending panics while it is written is retired like any ended
/// run, even when the run store also panics on the run's ending. Its
/// session does not stay held.
#[tokio::test(start_paused = true)]
async fn a_run_whose_ending_panics_is_retired_when_the_run_store_panics_too() {
    let retention = Duration::from_secs(60);
    let runs = Arc::new(InMemoryRunStore::new());
    let journals = Arc::new(InMemoryJournalStore::new());
    let run_store = Arc::new(PanickingRunStore {
        inner: Arc::clone(&runs),
        ending_writes: std::sync::atomic::AtomicUsize::new(0),
    });
    let h = harness_with(
        TestPreparer::new(&["a"], vec![Prepared::Fake(Vec::new())]),
        retention,
        Arc::clone(&run_store) as Arc<dyn RunStore>,
        runs,
        Arc::new(PanickingJournalStore::over(&journals)) as Arc<dyn JournalStore>,
        journals,
    );
    let session = SessionId::new("s1").unwrap();

    let run = h.runtime.start(on_session("s1", "q")).await.unwrap();
    let facts = h.ended(run).await;

    assert_eq!(facts.run().status, RunStatus::Finished);

    tokio::time::sleep(retention + Duration::from_secs(1)).await;
    eventually("the run is let go", || h.runtime.facts(&run).is_none()).await;
    assert_eq!(
        run_store.ending_writes.load(Ordering::SeqCst),
        1,
        "the run's ending was written once, and the store panicked"
    );
    assert_eq!(
        h.runtime.session_state(&session),
        None,
        "the session goes once it holds nothing"
    );
}

// ---------------------------------------------------------------------------
// The run store as the fold of the journal
// ---------------------------------------------------------------------------

/// The given run's facts built from its session's journal alone: the fold
/// of its events in the journal store, from its `Accepted` on.
async fn fold_of_journal(h: &Harness, session: &SessionId, run: RunId) -> RunFacts {
    let events = h.journal(session).await;
    let accepted = events
        .iter()
        .position(|event| event.run_id == Some(run) && kind(event) == "accepted")
        .expect("the session's journal holds the run's `Accepted`");
    let mut facts = RunFacts::from_accepted_event(&events[accepted])
        .expect("the run's `Accepted` starts its facts");
    for event in &events[accepted + 1..] {
        let _changed = facts.apply(event);
    }
    facts
}

/// Checks that the run store's row for the given run, and the runtime's
/// facts for it, are the fold of the run's events in its session's journal.
async fn assert_row_is_the_fold_of_the_journal(h: &Harness, run: RunId) {
    let row = h
        .runs
        .get(&run)
        .await
        .unwrap()
        .expect("the run store has the run");
    let folded = fold_of_journal(h, &row.session_id(), run).await;
    assert_eq!(
        row, folded,
        "the run store's row is the fold of the journal"
    );
    assert_eq!(
        h.runtime.facts(&run),
        Some(folded),
        "the runtime's facts are the fold of the journal"
    );
}

/// The metadata a caller gives a start is journaled on the run's
/// `Accepted`. The facts built from that `Accepted` alone hold the same
/// metadata as the run store's row, and the whole row is the fold of the
/// journal.
#[tokio::test]
async fn a_runs_metadata_is_the_fold_of_its_accepted_alone() {
    let h = harness(TestPreparer::new(
        &["a"],
        vec![Prepared::Scripted(vec![ScriptedTurn::text("hello")])],
    ));
    let metadata = RunMetadata::from_iter([
        ("team".to_owned(), "sre".to_owned()),
        ("thread".to_owned(), "C1:1700000000.0001".to_owned()),
    ]);

    let run = h
        .runtime
        .start(StartRun {
            metadata: metadata.clone(),
            ..on_session("s1", "q")
        })
        .await
        .unwrap();
    h.ended(run).await;

    let events = h.journal(&SessionId::new("s1").unwrap()).await;
    let accepted = events
        .iter()
        .find(|event| event.run_id == Some(run) && kind(event) == "accepted")
        .expect("the session's journal holds the run's `Accepted`");
    let SessionEventPayload::Lifecycle(LifecycleEvent::Accepted {
        metadata: journaled,
        ..
    }) = &accepted.payload
    else {
        panic!("not Accepted: {accepted:?}");
    };
    assert_eq!(*journaled, metadata);
    let facts_at_acceptance =
        RunFacts::from_accepted_event(accepted).expect("the run's `Accepted` starts its facts");
    let row = h
        .runs
        .get(&run)
        .await
        .unwrap()
        .expect("the run store has the run");
    assert_eq!(facts_at_acceptance.run().metadata, row.run().metadata);
    assert_eq!(row.run().metadata, metadata);
    assert_row_is_the_fold_of_the_journal(&h, run).await;
}

/// For every way a run goes, the run store's row is the fold of the run's
/// events in its session's journal: a run that finishes, fails, is
/// cancelled, parks, fails while its agent is prepared, waits on approvals
/// while it runs and after it ends, and loses its claimant on a lane.
#[tokio::test]
async fn every_kind_of_runs_row_is_the_fold_of_its_journal() {
    let parked_on = DecisionId::generate();
    let approved = DecisionId::generate();
    let still_waiting = DecisionId::generate();
    let cancelled_gate = Arc::new(Notify::new());
    let approvals_gate = Arc::new(Notify::new());
    let h = harness(TestPreparer::new(
        &["a"],
        vec![
            Prepared::Scripted(vec![ScriptedTurn::text("hello")]),
            Prepared::Scripted(Vec::new()),
            Prepared::Fake(vec![Step::Wait(Arc::clone(&cancelled_gate))]),
            Prepared::Fake(vec![Step::Emit(Box::new(AgentEventPayload::RunParked {
                run_id: "ignored".to_owned(),
                decision_ids: vec![parked_on.to_string()],
                expires_at: "2026-10-21T00:00:00Z".to_owned(),
                iteration: 1,
            }))]),
            Prepared::Fail("no provider".to_owned()),
            Prepared::Fake(vec![
                Step::Emit(Box::new(requested(approved))),
                Step::Emit(Box::new(requested(still_waiting))),
                Step::Emit(Box::new(completed(approved))),
                Step::Wait(Arc::clone(&approvals_gate)),
            ]),
            Prepared::Fake(vec![Step::Wait(Arc::new(Notify::new()))]),
        ],
    ));

    let finished = h.runtime.start(on_session("finished", "q")).await.unwrap();
    assert_eq!(h.ended(finished).await.run().status, RunStatus::Finished);
    assert_row_is_the_fold_of_the_journal(&h, finished).await;

    let failed = h.runtime.start(on_session("failed", "q")).await.unwrap();
    assert_eq!(h.ended(failed).await.run().status, RunStatus::Failed);
    assert_row_is_the_fold_of_the_journal(&h, failed).await;

    let cancelled = h.runtime.start(on_session("cancelled", "q")).await.unwrap();
    eventually("the run is running", || {
        h.runtime
            .facts(&cancelled)
            .is_some_and(|facts| facts.run().status == RunStatus::Running)
    })
    .await;
    assert!(h.runtime.cancel(&cancelled, CancelCause::External, None));
    assert_eq!(h.ended(cancelled).await.run().status, RunStatus::Cancelled);
    assert_row_is_the_fold_of_the_journal(&h, cancelled).await;

    let parked = h.runtime.start(on_session("parked", "q")).await.unwrap();
    let parked_facts = h.ended(parked).await;
    assert_eq!(parked_facts.run().status, RunStatus::Parked);
    assert_eq!(parked_facts.run().pending_approvals, [parked_on]);
    assert_row_is_the_fold_of_the_journal(&h, parked).await;

    let unprepared = h
        .runtime
        .start(on_session("unprepared", "q"))
        .await
        .unwrap();
    assert_eq!(h.ended(unprepared).await.run().status, RunStatus::Failed);
    assert_row_is_the_fold_of_the_journal(&h, unprepared).await;

    let waiting = h.runtime.start(on_session("waiting", "q")).await.unwrap();
    eventually("the run waits on one approval", || {
        h.runtime
            .facts(&waiting)
            .is_some_and(|facts| facts.run().pending_approvals == [still_waiting])
    })
    .await;
    assert_row_is_the_fold_of_the_journal(&h, waiting).await;
    approvals_gate.notify_one();
    let waited = h.ended(waiting).await;
    assert_eq!(waited.run().status, RunStatus::Finished);
    assert!(waited.run().pending_approvals.is_empty());
    assert_row_is_the_fold_of_the_journal(&h, waiting).await;

    let Admitted {
        run: unclaimed,
        subscription,
        ..
    } = h
        .runtime
        .start_attached(
            StartRun {
                target: RunTarget::Conversation {
                    chat: SessionId::new("chat").unwrap(),
                },
                ..StartRun::new("q")
            },
            Attach::claiming(ClaimToken::mint()),
        )
        .await
        .unwrap();
    eventually("the run is running", || {
        h.runtime
            .facts(&unclaimed)
            .is_some_and(|facts| facts.run().status == RunStatus::Running)
    })
    .await;
    drop(subscription);
    assert_eq!(h.ended(unclaimed).await.run().status, RunStatus::Cancelled);
    assert_row_is_the_fold_of_the_journal(&h, unclaimed).await;
}

/// A run cancelled while its agent is being prepared has a row that is the
/// fold of its journal: its `Accepted`, its `StopRequested` and its
/// `Cancelled`.
#[tokio::test]
async fn a_run_cancelled_while_preparing_has_the_fold_of_its_journal_as_its_row() {
    let h = harness(
        TestPreparer::new(&["a"], vec![Prepared::Fake(Vec::new())]).gated(Arc::new(Notify::new())),
    );
    let run = h.runtime.start(on_session("s1", "q")).await.unwrap();
    eventually("the run is accepted", || h.runtime.facts(&run).is_some()).await;

    assert!(h.runtime.cancel(&run, CancelCause::External, None));
    assert_eq!(h.ended(run).await.run().status, RunStatus::Cancelled);
    assert_row_is_the_fold_of_the_journal(&h, run).await;
}

// ---------------------------------------------------------------------------
// A run's ending, written until the journal takes it
// ---------------------------------------------------------------------------

/// The text logged on this thread at INFO and above, from when this value
/// is created until it is dropped.
struct CapturedLog {
    text: Arc<LogText>,
    _subscriber: tracing::subscriber::DefaultGuard,
    /// A second dispatcher, with no subscriber.
    _second_dispatcher: tracing::Dispatch,
}

/// The buffer a [`CapturedLog`]'s subscriber writes to.
#[derive(Default)]
struct LogText(Mutex<Vec<u8>>);

impl std::io::Write for &LogText {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        self.0.lock().unwrap().extend_from_slice(bytes);
        Ok(bytes.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

impl CapturedLog {
    /// Starts capturing what this thread logs. A current-thread test
    /// runtime runs the runtime's tasks on this thread too.
    ///
    /// It keeps a second dispatcher alive as well. With only one, tracing
    /// caches a callsite's interest from the first thread to reach it,
    /// which may be another test's thread with no subscriber.
    fn start() -> Self {
        let text = Arc::new(LogText::default());
        let subscriber = tracing_subscriber::fmt()
            .with_writer(Arc::clone(&text))
            .with_max_level(tracing::Level::INFO)
            .with_ansi(false)
            .finish();
        Self {
            _second_dispatcher: tracing::Dispatch::new(tracing::subscriber::NoSubscriber::default()),
            _subscriber: tracing::subscriber::set_default(subscriber),
            text,
        }
    }

    /// The lines logged so far that contain the given text.
    fn lines_with(&self, text: &str) -> Vec<String> {
        String::from_utf8_lossy(&self.text.0.lock().unwrap())
            .lines()
            .filter(|line| line.contains(text))
            .map(str::to_owned)
            .collect()
    }
}

/// The warning logged at the first refusal of an event written until the
/// journal store takes it.
const RETRIED_EVENT_WARNING: &str = "writing it again until the store takes it";

/// The info line logged when an event lands after a refusal.
const RECORDED_AFTER_REFUSAL_INFO: &str = "the session journal recorded an event after refusing it";

/// The warning logged when a session's writer drops the events it owed,
/// because the journal is fenced (two writers detected).
const FENCED_OWED_EVENTS_WARNING: &str = "the events it owed stay unwritten";

/// The error logged once a session's journal is fenced (two writers
/// detected), ending this process's ownership of the session.
const OWNERSHIP_LOST_ERROR: &str = "this process no longer owns the session";

/// The warning a drain logs for the runs whose endings never landed.
const ENDINGS_LET_GO_WARNING: &str =
    "runs were still ending when the shutdown grace period ran out; letting them go";

/// A journal store refuses a run's terminal event a few times and then
/// takes it. The run keeps the ending it reached, and an observer's
/// subscription sees it. The run's row shows the ending and is the fold of
/// its journal. Until the journal takes the ending, the run keeps its
/// session: a start there is refused as busy, and `idle()` waits. One
/// warning is logged at the first refusal, and one info line when the
/// journal takes the ending.
#[tokio::test(start_paused = true)]
async fn a_refused_ending_is_appended_again_until_the_journal_takes_it() {
    use futures::StreamExt;

    let log = CapturedLog::start();
    let (h, refusing) = harness_refusing(
        TestPreparer::new(
            &["a"],
            vec![Prepared::Fake(Vec::new()), Prepared::Fake(Vec::new())],
        ),
        run_ending,
        Refusal::Recoverable,
    );
    let session = SessionId::new("s1").unwrap();
    let mut watching = h
        .runtime
        .attach(&session, Attach::collecting())
        .await
        .unwrap();
    refusing.arm_for_good();

    let run = h.runtime.start(on_session("s1", "q")).await.unwrap();
    eventually(
        "the journal has refused the run's ending three times",
        || refusing.refusals_made() >= 3,
    )
    .await;
    assert_eq!(
        h.runtime.facts(&run).map(|facts| facts.run().status),
        Some(RunStatus::Running)
    );
    assert_eq!(
        h.runs
            .get(&run)
            .await
            .unwrap()
            .map(|facts| facts.run().status),
        Some(RunStatus::Running)
    );
    let busy = h.runtime.start(on_session("s1", "q")).await;
    assert!(
        matches!(busy, Err(StartError::RunInProgress(live)) if live == run),
        "{busy:?}"
    );
    assert!(
        tokio::time::timeout(Duration::from_millis(1), h.runtime.idle())
            .await
            .is_err(),
        "idle waits for the run's ending"
    );

    refusing.arm(0);
    let facts = h.ended(run).await;
    assert_eq!(
        facts.run().status,
        RunStatus::Finished,
        "the run keeps the ending it reached"
    );
    assert_row_is_the_fold_of_the_journal(&h, run).await;
    tokio::time::timeout(PATIENCE, async {
        loop {
            match watching.next().await {
                Some(crate::journal::JournalItem::Recorded(event))
                    if event.run_id == Some(run) && kind(&event) == "finished" =>
                {
                    return;
                }
                Some(_) => {}
                None => panic!("the subscription ended before the run's ending"),
            }
        }
    })
    .await
    .expect("the subscription sees the run's ending");
    let events = h.journal(&session).await;
    assert_eq!(
        events.iter().filter(|event| event.ends_run()).count(),
        1,
        "the run has one ending: {:?}",
        kinds(&events)
    );
    tokio::time::timeout(PATIENCE, h.runtime.idle())
        .await
        .expect("idle resolves once the ending lands");
    assert_eq!(log.lines_with(RETRIED_EVENT_WARNING).len(), 1);
    let landed = log.lines_with(RECORDED_AFTER_REFUSAL_INFO);
    assert_eq!(landed.len(), 1, "{landed:?}");
    assert!(landed[0].contains(&run.to_string()), "{landed:?}");

    let next = h.runtime.start(on_session("s1", "q")).await.unwrap();
    assert_eq!(h.ended(next).await.run().status, RunStatus::Finished);
}

/// When the journal refuses one of a run's events while the run works, the
/// run stops there. Its closing `Usage` reading and then its `Failed`,
/// which says the journal refused its events, are journaled once the store
/// takes appends again. Until then the run keeps its session.
#[tokio::test(start_paused = true)]
async fn a_run_stopped_by_a_refused_event_fails_once_the_store_takes_appends_again() {
    let opened = Arc::new(Notify::new());
    let (h, refusing) = harness_refusing(
        TestPreparer::new(
            &["a"],
            vec![Prepared::Fake(vec![
                Step::Wait(Arc::clone(&opened)),
                Step::Emit(Box::new(AgentEventPayload::TextDelta {
                    content: "refused".to_owned(),
                })),
                Step::Wait(Arc::new(Notify::new())),
            ])],
        ),
        |_| true,
        Refusal::Recoverable,
    );
    let session = SessionId::new("s1").unwrap();
    let run = h.runtime.start(on_session("s1", "q")).await.unwrap();
    eventually("the run is running", || {
        h.runtime
            .facts(&run)
            .is_some_and(|facts| facts.run().status == RunStatus::Running)
    })
    .await;

    refusing.arm_for_good();
    opened.notify_one();
    eventually(
        "the journal has refused the run's event and then its ending",
        || refusing.refusals_made() >= 3,
    )
    .await;
    let busy = h.runtime.start(on_session("s1", "q")).await;
    assert!(
        matches!(busy, Err(StartError::RunInProgress(live)) if live == run),
        "{busy:?}"
    );

    refusing.arm(0);
    assert_eq!(h.ended(run).await.run().status, RunStatus::Failed);
    let events = h.journal(&session).await;
    assert_eq!(
        kinds(&events),
        ["accepted", "started", "session_info", "usage", "failed"]
    );
    match last_lifecycle(&events) {
        LifecycleEvent::Failed { error, .. } => assert!(
            error.starts_with("the session journal refused the run's events"),
            "{error}"
        ),
        other => panic!("not Failed: {other:?}"),
    }
    assert_row_is_the_fold_of_the_journal(&h, run).await;
}

/// A second writer fences the session's journal while a run's ending is
/// written. The ending is not tried again: a warning says the events the
/// session owed stay unwritten, an error that this process no longer owns
/// the session, and the
/// session is freed at once with no state to show. The session is closed
/// for the rest of the process: the next start is refused with the
/// conflict, and the session is not opened again.
#[tokio::test(start_paused = true)]
async fn a_fence_while_the_ending_is_written_frees_the_session_without_trying_again() {
    let log = CapturedLog::start();
    let (h, refusing) = harness_refusing(
        TestPreparer::new(
            &["a"],
            vec![Prepared::Fake(Vec::new()), Prepared::Fake(Vec::new())],
        ),
        run_ending,
        Refusal::Conflict,
    );
    let session = SessionId::new("s1").unwrap();
    refusing.arm(1);

    let started_at = tokio::time::Instant::now();
    let fenced = h.runtime.start(on_session("s1", "q")).await.unwrap();
    assert_eq!(
        h.ended(fenced).await.run().status,
        RunStatus::Running,
        "the run's ending was never written"
    );
    assert!(
        started_at.elapsed() < RETRY_FIRST_WAIT,
        "the ending was not tried again: {:?}",
        started_at.elapsed()
    );
    assert_eq!(refusing.refusals_made(), 1);
    let dropped_warnings = log.lines_with(FENCED_OWED_EVENTS_WARNING);
    assert_eq!(dropped_warnings.len(), 1, "{dropped_warnings:?}");
    assert!(dropped_warnings[0].contains("WARN"), "{dropped_warnings:?}");
    assert!(log.lines_with(RETRIED_EVENT_WARNING).is_empty());
    let ownership_lost = log.lines_with(OWNERSHIP_LOST_ERROR);
    assert_eq!(ownership_lost.len(), 1, "{ownership_lost:?}");
    assert_eq!(h.runtime.session_state(&session), None);

    let events = h.journal(&session).await;
    let second_writers = events.last().expect("the second writer's event");
    assert_eq!(kind(second_writers), "text_delta");
    assert_eq!(second_writers.run_id, None);
    assert!(
        matches!(
            h.runtime.start(on_session("s1", "q")).await,
            Err(StartError::Store(SessionStoreError::Conflict { .. }))
        ),
        "a closed session takes no start"
    );
    assert_eq!(
        h.journal(&session).await.last().map(|event| event.seq),
        Some(second_writers.seq),
        "the refused start wrote nothing"
    );
}

/// A drain runs while the journal refuses the endings of two runs: one
/// writing its own ending, and one the drain abandons. The drain ends after
/// its two grace periods and lets go of both runs without their endings.
/// One warning names both runs, and neither ending is tried again after the
/// drain.
#[tokio::test(start_paused = true)]
async fn a_drain_lets_go_of_runs_whose_endings_the_journal_keeps_refusing() {
    let log = CapturedLog::start();
    let (h, refusing) = harness_refusing(
        TestPreparer::new(
            &["a"],
            vec![
                Prepared::Fake(Vec::new()),
                Prepared::Fake(vec![Step::Stall]),
            ],
        ),
        run_ending,
        Refusal::Recoverable,
    );
    refusing.arm_for_good();
    let writing = h.runtime.start(on_session("s1", "q")).await.unwrap();
    eventually("the first run's ending is refused", || {
        refusing.refusals_made() >= 1
    })
    .await;
    let stalled = h.runtime.start(on_session("s2", "q")).await.unwrap();
    eventually("the stalled run is running", || {
        h.runtime
            .facts(&stalled)
            .is_some_and(|facts| facts.run().status == RunStatus::Running)
    })
    .await;

    let grace = Duration::from_secs(1);
    let drained_at = tokio::time::Instant::now();
    tokio::time::timeout(PATIENCE, h.runtime.drain(grace))
        .await
        .expect("the drain ends although the endings never land");
    // With the clock paused, time jumps only to the next timer's deadline,
    // so the drain takes exactly its two grace periods.
    assert_eq!(
        drained_at.elapsed(),
        grace * 2,
        "the runs were given the grace and the endings being written one more"
    );
    let refusals_at_the_drains_end = refusing.refusals_made();
    tokio::time::sleep(RETRY_LONGEST_WAIT * 2).await;
    assert_eq!(
        refusing.refusals_made(),
        refusals_at_the_drains_end,
        "no ending is tried again after the drain"
    );

    let let_go = log.lines_with(ENDINGS_LET_GO_WARNING);
    assert_eq!(let_go.len(), 1, "{let_go:?}");
    for (run, session) in [(writing, "s1"), (stalled, "s2")] {
        assert!(let_go[0].contains(&run.to_string()), "{let_go:?}");
        assert_eq!(h.runtime.facts(&run), None, "the drain let the run go");
        let session = SessionId::new(session).unwrap();
        assert_eq!(h.runtime.session_state(&session), None);
        let events = h.journal(&session).await;
        assert!(
            events.iter().all(|event| !event.ends_run()),
            "the run's ending never landed: {:?}",
            kinds(&events)
        );
    }
    tokio::time::timeout(PATIENCE, h.runtime.idle())
        .await
        .expect("idle resolves once the drain lets the runs go");
}

/// A drain's warning names only the runs whose endings never landed. A run
/// whose ending the journal took, but whose approvals are still being
/// cancelled when the drain's grace runs out, is left out. A run whose
/// ending the journal keeps refusing is named.
#[tokio::test(start_paused = true)]
async fn a_drains_warning_names_only_the_runs_whose_endings_never_landed() {
    let log = CapturedLog::start();
    let runs = Arc::new(InMemoryRunStore::new());
    let journals = Arc::new(InMemoryJournalStore::new());
    let refusing = Arc::new(RefusingOnceArmed::over(
        &journals,
        run_ending,
        Refusal::Recoverable,
    ));
    let h = harness_with_approvals(
        TestPreparer::new(
            &["a"],
            vec![Prepared::Fake(Vec::new()), Prepared::Fake(Vec::new())],
        ),
        DEFAULT_RETENTION,
        Arc::clone(&runs) as Arc<dyn RunStore>,
        runs,
        Arc::clone(&refusing) as Arc<dyn JournalStore>,
        journals,
        PendingApprovals::with_backend(
            Arc::new(FaultInjectingStore::stalling_cancel_request()),
            Arc::new(InMemoryEventBus::new()),
        ),
    );
    let run_cancelling_approvals = h.runtime.start(on_session("s1", "q")).await.unwrap();
    eventually("the first run's ending is in the journal", || {
        h.runtime
            .facts(&run_cancelling_approvals)
            .is_some_and(|facts| facts.run().status == RunStatus::Finished)
    })
    .await;
    refusing.arm_for_good();
    let run_with_refused_ending = h.runtime.start(on_session("s2", "q")).await.unwrap();
    eventually("the second run's ending is refused", || {
        refusing.refusals_made() >= 1
    })
    .await;

    tokio::time::timeout(PATIENCE, h.runtime.drain(Duration::from_secs(1)))
        .await
        .expect("the drain ends although the runs never settle");

    let let_go = log.lines_with(ENDINGS_LET_GO_WARNING);
    assert_eq!(let_go.len(), 1, "{let_go:?}");
    assert!(
        !let_go[0].contains(&run_cancelling_approvals.to_string()),
        "the run whose ending is in the journal is not named: {let_go:?}"
    );
    assert!(
        let_go[0].contains(&run_with_refused_ending.to_string()),
        "the run whose ending the journal refuses is named: {let_go:?}"
    );
}

// ---------------------------------------------------------------------------
// What the chat stream reads off the journal
// ---------------------------------------------------------------------------

/// A skill named `name` in its own directory under `dir`.
fn skill(dir: &std::path::Path, name: &str) -> SkillConfig {
    let skill_dir = dir.join(name);
    std::fs::create_dir_all(&skill_dir).unwrap();
    std::fs::write(
        skill_dir.join("SKILL.md"),
        format!("---\nname: {name}\ndescription: {name} skill\n---\nDeploy with care."),
    )
    .unwrap();
    SkillConfig {
        name: crate::config::SkillName::new(name).unwrap(),
        description: format!("{name} skill"),
        path: skill_dir,
    }
}

fn server() -> McpServerStatus {
    McpServerStatus {
        server_name: "files".to_owned(),
        transport: "stdio".to_owned(),
        status: "connected".to_owned(),
        tools_count: 3,
        reason: None,
    }
}

fn item(item: StreamItem) -> Step {
    Step::Item(Box::new(item))
}

fn said(content: &str) -> StreamItem {
    StreamItem::StreamAssistantItem(crate::provider_agent::StreamedAssistantContent::Text(
        content.to_owned(),
    ))
}

fn answered(content: &str, input: u64, output: u64, cache: Option<(u64, u64)>) -> StreamItem {
    StreamItem::Final(crate::provider_agent::FinalResponseInfo {
        content: content.to_owned(),
        usage: rig::completion::Usage {
            input_tokens: input,
            output_tokens: output,
            total_tokens: input + output,
        },
        cache_usage: cache.map(|(read, creation)| rig::completion::CacheUsage {
            cache_read_input_tokens: read,
            cache_creation_input_tokens: creation,
        }),
    })
}

fn tokens(prompt: u64, completion: u64) -> TokenUsage {
    TokenUsage {
        prompt_tokens: TokenCount::new(prompt),
        completion_tokens: TokenCount::new(completion),
        total_tokens: TokenCount::new(prompt + completion),
    }
}

/// The agent event inside `event`. Panics if `event` is not an agent event.
fn agent_event(event: &SessionEvent) -> &AgentEvent {
    match &event.payload {
        SessionEventPayload::Agent(agent) => agent,
        other => panic!("not an agent event: {other:?}"),
    }
}

/// The usage carried by `event`, which must be a terminal event.
fn ending_usage(event: &SessionEvent) -> TokenUsage {
    match &event.payload {
        SessionEventPayload::Lifecycle(
            LifecycleEvent::Finished { usage }
            | LifecycleEvent::Failed { usage, .. }
            | LifecycleEvent::Cancelled { usage, .. }
            | LifecycleEvent::Parked { usage, .. },
        ) => *usage,
        other => panic!("not an ending: {other:?}"),
    }
}

/// Waits until the run store holds `run` with a terminal status, and returns
/// its facts.
async fn stored(h: &Harness, run: RunId) -> RunFacts {
    tokio::time::timeout(PATIENCE, async {
        loop {
            if let Some(facts) = h.runs.get(&run).await.unwrap()
                && facts.run().status.is_terminal()
            {
                return facts;
            }
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
    })
    .await
    .expect("the run store has the run's ending")
}

/// A run opens with its session info, then the skills put back into its
/// history, then its MCP servers' status. That is the order the
/// request-bound path opens a stream with.
#[tokio::test]
async fn a_run_opens_with_session_info_then_rehydrated_skills_then_mcp_status() {
    use crate::session_store::{
        SKILL_INVOCATION_RECORD_VERSION, SkillInvocation, SkillInvocationRecord,
    };

    let skills = tempfile::TempDir::new().unwrap();
    let mut preparer = TestPreparer::new(
        &["a"],
        vec![Prepared::Described(Fake {
            skills: vec![skill(skills.path(), "deploy")],
            servers: vec![server()],
            ..Fake::single(Vec::new())
        })],
    );
    preparer.configs[0]
        .agent
        .skills
        .local
        .push(aura_config::LocalSkillSource {
            source: skills.path().to_path_buf(),
        });
    let h = harness(preparer);
    let session = SessionId::new("s1").unwrap();
    h.runtime
        .shared
        .skill_store
        .record(
            &SkillLogKey::new(session.clone(), "a"),
            SkillInvocationRecord {
                version: SKILL_INVOCATION_RECORD_VERSION,
                invocation: SkillInvocation::LoadSkill {
                    name: "deploy".to_owned(),
                },
                tool_call_id: "call_skill".to_owned(),
                anchor: 1,
                seq: 0,
                invoked_at: chrono::Utc::now(),
            },
        )
        .await
        .unwrap();

    let run = h
        .runtime
        .start(StartRun {
            history: RunHistory::Supplied(vec![
                Message::user("deploy it").into(),
                Message::assistant("deployed").into(),
            ]),
            ..on_session("s1", "again")
        })
        .await
        .unwrap();
    h.ended(run).await;

    let events = h.journal(&session).await;
    assert_eq!(
        kinds(&events)[..5],
        [
            "accepted",
            "started",
            "session_info",
            "skills_rehydrated",
            "mcp_status"
        ]
    );
    assert!(matches!(
        &agent_event(&events[3]).payload,
        AgentEventPayload::SkillsRehydrated { skills } if skills == &["deploy"]
    ));
}

/// Before its ending, a single agent's run appends a `Usage` event for what
/// it billed, then a `ContextUsage` event for how full its context window
/// was on its last turn. The billed usage comes from the final response,
/// which counts every turn, while the usage counters here missed a turn.
/// The ending and the run's facts carry that same billed usage. They do not
/// carry the usage so far, which the one counted turn journaled in its
/// `UsageRecorded`.
#[tokio::test]
async fn a_single_agent_closes_with_what_it_billed_then_its_context_occupancy() {
    let h = harness(TestPreparer::new(
        &["a"],
        vec![Prepared::Described(Fake {
            context_window: Some(128_000),
            ..Fake::single(vec![
                item(said("Done.")),
                Step::Bill {
                    prompt: 7_000,
                    completion: 200,
                },
                item(answered("Done.", 12_000, 250, Some((9_000, 2_000)))),
            ])
        })],
    ));

    let run = h.runtime.start(on_session("s1", "q")).await.unwrap();
    let facts = h.ended(run).await;
    let events = h.journal(&SessionId::new("s1").unwrap()).await;

    assert_eq!(
        kinds(&events),
        [
            "accepted",
            "started",
            "session_info",
            "text_delta",
            "usage_recorded",
            "completed",
            "usage",
            "context_usage",
            "finished"
        ]
    );
    assert!(
        matches!(
            agent_event(&events[4]).payload,
            AgentEventPayload::UsageRecorded { usage } if usage == tokens(7_000, 200)
        ),
        "{:?}",
        agent_event(&events[4]).payload
    );
    let billed = tokens(12_000, 250);
    let usage = agent_event(&events[6]);
    assert_eq!(usage.agent, aura_events::EmittingAgent::single_agent());
    assert!(
        matches!(
            usage.payload,
            AgentEventPayload::Usage {
                usage,
                cache_read_input_tokens: Some(read),
                cache_creation_input_tokens: Some(creation),
            } if usage == billed && read.get() == 9_000 && creation.get() == 2_000
        ),
        "{:?}",
        usage.payload
    );
    let occupancy = agent_event(&events[7]);
    assert_eq!(occupancy.agent, aura_events::EmittingAgent::single_agent());
    assert!(
        matches!(
            occupancy.payload,
            AgentEventPayload::ContextUsage {
                context_tokens,
                response_tokens,
                context_window: Some(window),
            } if context_tokens.get() == 7_000
                && response_tokens.get() == 200
                && window.get() == 128_000
        ),
        "{:?}",
        occupancy.payload
    );
    assert_eq!(ending_usage(&events[8]), billed);
    assert_eq!(facts.run().usage, billed);
    assert_eq!(stored(&h, run).await.run().usage, billed);
}

/// A prepared agent's tool turn produces no text, so the usage counters
/// never see it. The final response does count it, so the run is billed for
/// both turns. The streaming hook sends the tool call's `ToolRequested`, and
/// the copy of the run's items sends its `ToolComplete`.
#[tokio::test]
async fn a_prepared_agent_is_billed_for_a_tool_turn_its_counters_missed() {
    let h = harness(TestPreparer::new(
        &["a"],
        vec![Prepared::Scripted(vec![
            ScriptedTurn::tool_calls(vec![crate::orchestration::ScriptedToolCall::new(
                "call_0",
                "lookup",
                serde_json::json!({ "q": "x" }),
            )]),
            ScriptedTurn::text("found it"),
        ])],
    ));

    let run = h.runtime.start(on_session("s1", "q")).await.unwrap();
    let facts = h.ended(run).await;
    let events = h.journal(&SessionId::new("s1").unwrap()).await;

    let kinds = kinds(&events);
    let requested = kinds.iter().position(|kind| *kind == "tool_requested");
    let completed = kinds.iter().position(|kind| *kind == "tool_complete");
    assert!(
        requested.is_some() && completed > requested,
        "the call is requested, then completed: {kinds:?}"
    );
    assert_eq!(
        kinds[kinds.len() - 3..],
        ["usage", "context_usage", "finished"]
    );
    let billed = tokens(20, 10);
    assert!(matches!(
        agent_event(&events[events.len() - 3]).payload,
        AgentEventPayload::Usage { usage, .. } if usage == billed
    ));
    assert!(matches!(
        agent_event(&events[events.len() - 2]).payload,
        AgentEventPayload::ContextUsage { context_tokens, response_tokens, context_window: None }
            if context_tokens.get() == 10 && response_tokens.get() == 5
    ));
    assert_eq!(ending_usage(events.last().unwrap()), billed);
    assert_eq!(facts.run().usage, billed);
}

/// One provider turn's usage, as rig reports it at the end of the turn.
fn turn_usage(input: u64, output: u64) -> StreamItem {
    StreamItem::TurnUsage(
        rig::completion::Usage {
            input_tokens: input,
            output_tokens: output,
            total_tokens: input + output,
        },
        None,
    )
}

/// A single agent's run journals its usage so far after each model turn,
/// including a turn that only called tools, so its row's usage grows turn
/// by turn. Its ending carries what it billed, as its final response
/// reports it. Here that is more than the turns add up to.
#[tokio::test]
async fn a_single_agents_usage_so_far_is_journaled_after_each_turn() {
    let text_turn_gate = Arc::new(Notify::new());
    let tool_turn_gate = Arc::new(Notify::new());
    let h = harness(TestPreparer::new(
        &["a"],
        vec![Prepared::Described(Fake::single(vec![
            item(said("Looking.")),
            Step::Bill {
                prompt: 100,
                completion: 10,
            },
            Step::Wait(Arc::clone(&text_turn_gate)),
            // The streaming hook never counts a turn that only called tools.
            item(turn_usage(200, 20)),
            Step::Wait(Arc::clone(&tool_turn_gate)),
            item(answered("Found it.", 350, 40, None)),
        ]))],
    ));
    let run = h.runtime.start(on_session("s1", "q")).await.unwrap();

    wait_for_row(&h, run, "has the text turn's usage", |facts| {
        facts.run().usage == tokens(100, 10)
    })
    .await;
    text_turn_gate.notify_one();
    wait_for_row(&h, run, "has both turns' usage", |facts| {
        facts.run().usage == tokens(300, 30)
    })
    .await;
    tool_turn_gate.notify_one();
    let facts = h.ended(run).await;
    let events = h.journal(&SessionId::new("s1").unwrap()).await;

    let usage_so_far: Vec<_> = events
        .iter()
        .filter(|event| kind(event) == "usage_recorded")
        .map(|event| {
            let recorded = agent_event(event);
            assert_eq!(recorded.agent, aura_events::EmittingAgent::single_agent());
            match recorded.payload {
                AgentEventPayload::UsageRecorded { usage } => usage,
                ref other => panic!("not UsageRecorded: {other:?}"),
            }
        })
        .collect();
    assert_eq!(usage_so_far, [tokens(100, 10), tokens(300, 30)]);
    let billed_usage = tokens(350, 40);
    assert_eq!(ending_usage(events.last().unwrap()), billed_usage);
    assert_eq!(facts.run().usage, billed_usage);
    assert_eq!(stored(&h, run).await.run().usage, billed_usage);
}

/// A single agent's steps: a turn that produced text, which its usage
/// counters count, then a turn that only called tools, which they miss.
/// Together the two turns used 300 prompt and 30 completion tokens.
fn a_text_turn_then_a_tool_turn() -> Vec<Step> {
    vec![
        item(said("Looking.")),
        Step::Bill {
            prompt: 100,
            completion: 10,
        },
        // The streaming hook never counts a turn that only called tools.
        item(turn_usage(200, 20)),
    ]
}

/// When a single agent's final response reports what the run billed, that
/// figure is final, even when it is below the run's usage so far. The
/// closing `Usage` reading, the ending and the run's row all carry it.
#[tokio::test]
async fn a_final_response_that_reports_usage_is_what_the_run_billed() {
    let mut steps = a_text_turn_then_a_tool_turn();
    steps.push(item(answered("Found it.", 250, 25, None)));
    let h = harness(TestPreparer::new(
        &["a"],
        vec![Prepared::Described(Fake::single(steps))],
    ));

    let run = h.runtime.start(on_session("s1", "q")).await.unwrap();
    let facts = h.ended(run).await;
    let events = h.journal(&SessionId::new("s1").unwrap()).await;

    let billed = tokens(250, 25);
    let reading = events
        .iter()
        .find(|event| kind(event) == "usage")
        .expect("the run closes with a `Usage` reading");
    assert!(matches!(
        agent_event(reading).payload,
        AgentEventPayload::Usage { usage, .. } if usage == billed
    ));
    assert_eq!(ending_usage(events.last().unwrap()), billed);
    assert_eq!(facts.run().usage, billed);
    assert_eq!(stored(&h, run).await.run().usage, billed);
}

/// When a single agent's final response reports no usage, what the run
/// billed is its usage so far, which counts the turn that only called
/// tools. The closing `Usage` reading, the ending and the run's row all
/// carry both turns.
#[tokio::test]
async fn a_final_response_without_usage_leaves_the_usage_so_far_billed() {
    let mut steps = a_text_turn_then_a_tool_turn();
    steps.push(item(answered("Found it.", 0, 0, None)));
    let h = harness(TestPreparer::new(
        &["a"],
        vec![Prepared::Described(Fake::single(steps))],
    ));

    let run = h.runtime.start(on_session("s1", "q")).await.unwrap();
    let facts = h.ended(run).await;
    let events = h.journal(&SessionId::new("s1").unwrap()).await;

    let both_turns = tokens(300, 30);
    let reading = events
        .iter()
        .find(|event| kind(event) == "usage")
        .expect("the run closes with a `Usage` reading");
    assert!(
        matches!(
            agent_event(reading).payload,
            AgentEventPayload::Usage { usage, .. } if usage == both_turns
        ),
        "{:?}",
        agent_event(reading).payload
    );
    assert_eq!(ending_usage(events.last().unwrap()), both_turns);
    assert_eq!(facts.run().usage, both_turns);
    assert_eq!(stored(&h, run).await.run().usage, both_turns);
}

/// A single agent's run that a drain abandons has no final response, so its
/// `Cancelled` ending carries its usage so far, the figure its last
/// `UsageRecorded` had, which counts the turn that only called tools.
#[tokio::test(start_paused = true)]
async fn an_abandoned_single_agent_run_ends_with_its_tool_turns_usage() {
    let mut steps = a_text_turn_then_a_tool_turn();
    steps.push(Step::Stall);
    let h = harness(TestPreparer::new(
        &["a"],
        vec![Prepared::Described(Fake::single(steps))],
    ));
    let both_turns = tokens(300, 30);

    let run = h.runtime.start(on_session("s1", "q")).await.unwrap();
    wait_for_row(&h, run, "has both turns' usage", |facts| {
        facts.run().usage == both_turns
    })
    .await;
    h.runtime.drain(Duration::from_secs(1)).await;

    let events = h.journal(&SessionId::new("s1").unwrap()).await;
    assert!(
        matches!(
            last_lifecycle(&events),
            LifecycleEvent::Cancelled {
                cause: CancelCause::Shutdown,
                ..
            }
        ),
        "{:?}",
        last_lifecycle(&events)
    );
    assert_eq!(ending_usage(events.last().unwrap()), both_turns);
    assert_eq!(stored(&h, run).await.run().usage, both_turns);
}

/// A single agent's run whose ending panics while it is written keeps the
/// ending it decided, with what it billed, which counts the turn that only
/// called tools.
#[tokio::test]
async fn a_single_agent_run_whose_ending_panics_keeps_its_tool_turns_usage() {
    let runs = Arc::new(InMemoryRunStore::new());
    let journals = Arc::new(InMemoryJournalStore::new());
    let h = harness_with(
        TestPreparer::new(
            &["a"],
            vec![Prepared::Described(Fake::single(
                a_text_turn_then_a_tool_turn(),
            ))],
        ),
        DEFAULT_RETENTION,
        Arc::clone(&runs) as Arc<dyn RunStore>,
        runs,
        Arc::new(PanickingJournalStore::over(&journals)) as Arc<dyn JournalStore>,
        journals,
    );
    let both_turns = tokens(300, 30);

    let run = h.runtime.start(on_session("s1", "q")).await.unwrap();
    let facts = h.ended(run).await;
    let events = h.journal(&SessionId::new("s1").unwrap()).await;

    match last_lifecycle(&events) {
        LifecycleEvent::Finished { usage } => assert_eq!(*usage, both_turns),
        other => panic!("not Finished: {other:?}"),
    }
    assert_eq!(facts.run().usage, both_turns);
    assert_eq!(stored(&h, run).await.run().usage, both_turns);
}

/// An orchestrated run closes with one `Usage` event, attributed to the
/// coordinator. The usage comes from its usage counters, because its final
/// response reports none. There is no `ContextUsage` event, because its
/// agents report their own as they go. Its items are not copied onto the
/// channel either, because its emitter sends its content there itself.
#[tokio::test]
async fn an_orchestrated_run_closes_with_what_it_billed_alone() {
    let h = harness(TestPreparer::new(
        &["a"],
        vec![Prepared::Fake(vec![
            Step::Bill {
                prompt: 5_000,
                completion: 300,
            },
            item(said("The answer.")),
            item(answered("The answer.", 0, 0, None)),
        ])],
    ));

    let run = h.runtime.start(on_session("s1", "q")).await.unwrap();
    let facts = h.ended(run).await;
    let events = h.journal(&SessionId::new("s1").unwrap()).await;

    assert_eq!(
        kinds(&events),
        ["accepted", "started", "session_info", "usage", "finished"]
    );
    let billed = tokens(5_000, 300);
    let usage = agent_event(&events[3]);
    assert_eq!(usage.agent, aura_events::EmittingAgent::coordinator());
    assert!(matches!(
        usage.payload,
        AgentEventPayload::Usage { usage, cache_read_input_tokens: None, .. } if usage == billed
    ));
    assert_eq!(ending_usage(&events[4]), billed);
    assert_eq!(facts.run().usage, billed);
}

/// `idle` resolves at once when no run is live. Otherwise it resolves once
/// the last live run, on any session, has freed its session.
#[tokio::test]
async fn idle_resolves_once_the_last_live_run_ends() {
    use futures::FutureExt;

    let first_gate = Arc::new(Notify::new());
    let second_gate = Arc::new(Notify::new());
    let h = harness(TestPreparer::new(
        &["a"],
        vec![
            Prepared::Fake(vec![Step::Wait(Arc::clone(&first_gate))]),
            Prepared::Fake(vec![Step::Wait(Arc::clone(&second_gate))]),
        ],
    ));
    tokio::time::timeout(PATIENCE, h.runtime.idle())
        .await
        .expect("nothing is live");

    let first = h.runtime.start(on_session("s1", "q")).await.unwrap();
    eventually("the first run is running", || {
        h.runtime
            .facts(&first)
            .is_some_and(|facts| facts.run().status == RunStatus::Running)
    })
    .await;
    let second = h.runtime.start(on_session("s2", "q")).await.unwrap();
    let idle = h.runtime.idle();
    tokio::pin!(idle);
    assert!(idle.as_mut().now_or_never().is_none(), "two runs are live");

    first_gate.notify_one();
    h.ended(first).await;
    assert!(
        idle.as_mut().now_or_never().is_none(),
        "the second run is still live"
    );

    second_gate.notify_one();
    h.ended(second).await;
    tokio::time::timeout(PATIENCE, idle)
        .await
        .expect("idle once both runs have ended");
}

/// A run whose agent cannot be prepared frees its session like any other
/// run. A run that a drain abandons does too. Neither one keeps `idle`
/// waiting. After a drain `idle` resolves whether or not the runs were
/// freed, so the drain's half also checks that no run is counted live.
#[tokio::test(start_paused = true)]
async fn idle_resolves_after_a_failed_preparation_and_a_drain() {
    use futures::FutureExt;

    let h = harness(TestPreparer::new(
        &["a"],
        vec![
            Prepared::Fail("no provider".to_owned()),
            Prepared::Fake(vec![Step::Stall]),
        ],
    ));
    let failed = h.runtime.start(on_session("s1", "q")).await.unwrap();
    h.ended(failed).await;
    tokio::time::timeout(PATIENCE, h.runtime.idle())
        .await
        .expect("a run that failed to prepare is not live");

    let stalled = h.runtime.start(on_session("s1", "q")).await.unwrap();
    eventually("the run is running", || {
        h.runtime
            .facts(&stalled)
            .is_some_and(|facts| facts.run().status == RunStatus::Running)
    })
    .await;
    assert!(h.runtime.idle().now_or_never().is_none(), "the run is live");
    h.runtime.drain(Duration::from_secs(1)).await;
    assert_eq!(
        *h.runtime.shared.live_runs.borrow(),
        0,
        "the abandoned run freed its session"
    );
    tokio::time::timeout(PATIENCE, h.runtime.idle())
        .await
        .expect("a drained runtime has no live run");
}

// ---------------------------------------------------------------------------
// The run's span
// ---------------------------------------------------------------------------

#[cfg(feature = "otel")]
mod spans {
    use opentelemetry::trace::{SpanId, Status};
    use opentelemetry_sdk::export::trace::SpanData;
    use tracing::Instrument;

    use super::*;
    use crate::test_span_capture::CapturedSpans;

    /// The span a caller hands a run. It is a root `agent.stream` span that
    /// declares the `run.id` field for the runtime to record.
    fn agent_stream() -> tracing::Span {
        tracing::info_span!(parent: None, "agent.stream", run.id = tracing::field::Empty)
    }

    /// Waits until the span named `name` is exported, and returns it.
    async fn exported(captured: &CapturedSpans, name: &str) -> SpanData {
        eventually(&format!("`{name}` is exported"), || captured.contains(name)).await;
        captured
            .spans()
            .iter()
            .find(|span| span.name == name)
            .cloned()
            .expect("the span was exported")
    }

    /// The spans in `root`'s trace, as sorted pairs of span name and parent
    /// name.
    fn tree(captured: &CapturedSpans, root: &SpanData) -> Vec<(String, Option<String>)> {
        let spans = captured.spans();
        let names: HashMap<SpanId, &str> = spans
            .iter()
            .map(|span| (span.span_context.span_id(), span.name.as_ref()))
            .collect();
        let mut tree: Vec<_> = spans
            .iter()
            .filter(|span| span.span_context.trace_id() == root.span_context.trace_id())
            .map(|span| {
                (
                    span.name.to_string(),
                    names
                        .get(&span.parent_span_id)
                        .map(|parent| (*parent).to_owned()),
                )
            })
            .collect();
        tree.sort();
        tree
    }

    /// Asserts that the run's `agent.stream` span has the run's id, has
    /// `termination` as its `stream.termination` attribute, and ends with
    /// `status`.
    async fn assert_ends(
        captured: &CapturedSpans,
        run: RunId,
        termination: Option<&str>,
        status: Status,
    ) {
        let span = exported(captured, "agent.stream").await;
        assert_eq!(
            captured.attribute("agent.stream", "run.id"),
            Some(run.to_string())
        );
        assert_eq!(
            captured
                .attribute("agent.stream", "stream.termination")
                .as_deref(),
            termination
        );
        assert_eq!(span.status, status);
    }

    fn running(h: &Harness, run: RunId) -> impl FnMut() -> bool + '_ {
        move || {
            h.runtime
                .facts(&run)
                .is_some_and(|facts| facts.run().status == RunStatus::Running)
        }
    }

    /// The span handed to a run stays a root span. Once the agent is
    /// prepared, the span gets the run's id and input, and the agent's own
    /// spans nest under it. It ends with the answer and an ok status. The
    /// agent is prepared under the caller's span, and that span gets none of
    /// the run's attributes.
    #[tokio::test]
    async fn a_run_records_its_input_and_answer_on_the_span_it_was_handed() {
        let captured = CapturedSpans::default();
        let _capturing = captured.install();
        let h = harness(TestPreparer::new(
            &["a"],
            vec![Prepared::Scripted(vec![ScriptedTurn::text("hello")])],
        ));

        let request = tracing::info_span!("chat_completions");
        let start = StartRun {
            history: RunHistory::Supplied(vec![Message::user("earlier").into()]),
            caller: Some(Caller {
                user: Some("u-1".to_owned()),
                metadata: RunMetadata::from_iter([("team".to_owned(), "sre".to_owned())]),
            }),
            span: agent_stream(),
            ..on_session("s1", "q")
        };
        let run = h
            .runtime
            .start(start)
            .instrument(request.clone())
            .await
            .unwrap();
        drop(request);
        assert_eq!(h.ended(run).await.run().status, RunStatus::Finished);
        let stream = exported(&captured, "agent.stream").await;
        let request = exported(&captured, "chat_completions").await;

        assert_eq!(
            stream.parent_span_id,
            SpanId::INVALID,
            "the span stays a root"
        );
        assert_eq!(
            tree(&captured, &stream),
            [
                ("agent.stream".to_owned(), None),
                ("agent.turn".to_owned(), Some("agent.stream".to_owned())),
                ("chat_streaming".to_owned(), Some("agent.turn".to_owned())),
            ]
        );
        let attribute = |key| captured.attribute("agent.stream", key);
        let run_id = Some(run.to_string());
        assert_eq!(attribute("run.id"), run_id);
        assert_eq!(attribute("http.request_id"), run_id);
        assert_eq!(attribute("session.id").as_deref(), Some("s1"));
        assert_eq!(
            attribute("session.lane"),
            None,
            "a session start has no lane"
        );
        for key in ["llm.system", "llm.provider", "llm.model_name"] {
            assert_eq!(attribute(key).as_deref(), Some("scripted"), "{key}");
        }
        assert_eq!(
            attribute(crate::logging::ATTR_AURA_VERSION).as_deref(),
            Some(crate::logging::AURA_VERSION)
        );
        assert_eq!(attribute("aura.mode").as_deref(), Some("single-agent"));
        assert_eq!(attribute("user.id").as_deref(), Some("u-1"));
        assert_eq!(attribute("metadata").as_deref(), Some(r#"{"team":"sre"}"#));
        assert_eq!(
            attribute("llm.invocation_parameters"),
            crate::logging::llm_invocation_parameters(&config("a").agent.llm)
        );
        assert_eq!(attribute("message_count").as_deref(), Some("2"));
        assert_eq!(attribute("input.mime_type").as_deref(), Some("text/plain"));
        assert_eq!(attribute("input.length").as_deref(), Some("1"));
        assert_eq!(attribute("output.mime_type").as_deref(), Some("text/plain"));
        assert_eq!(attribute("output.length").as_deref(), Some("5"));
        // The input and output text is recorded only while content recording
        // is on. That is a process-wide switch, so the test accepts either
        // case, but any text that is recorded must be the run's.
        assert!(matches!(
            attribute("input.value").as_deref(),
            None | Some("q")
        ));
        assert!(matches!(
            attribute("output.value").as_deref(),
            None | Some("hello")
        ));
        assert_eq!(attribute("stream.termination"), None);
        assert_eq!(stream.status, Status::Ok);

        let prepare = exported(&captured, "test.prepare").await;
        assert_eq!(prepare.parent_span_id, request.span_context.span_id());
        assert_ne!(
            request.span_context.trace_id(),
            stream.span_context.trace_id()
        );
        for key in ["run.id", "http.request_id", "session.id", "aura.mode"] {
            assert_eq!(captured.attribute("chat_completions", key), None, "{key}");
        }
    }

    /// A run on a conversation's lane records the chat id as `session.id`,
    /// not the lane's session id, and the lane's number as `session.lane`.
    #[tokio::test]
    async fn a_run_on_a_lane_records_the_chat_id_and_the_lane_number() {
        let captured = CapturedSpans::default();
        let _capturing = captured.install();
        let gate = Arc::new(Notify::new());
        let h = harness(TestPreparer::new(
            &["a"],
            vec![
                Prepared::Fake(vec![Step::Wait(Arc::clone(&gate))]),
                Prepared::Scripted(vec![ScriptedTurn::text("hello")]),
            ],
        ));
        let on_chat = |span| StartRun {
            target: RunTarget::Conversation {
                chat: SessionId::new("c1").unwrap(),
            },
            span,
            ..StartRun::new("q")
        };

        let busy_run = h
            .runtime
            .start(on_chat(tracing::Span::none()))
            .await
            .unwrap();
        let run = h.runtime.start(on_chat(agent_stream())).await.unwrap();
        assert_eq!(h.ended(run).await.run().status, RunStatus::Finished);
        exported(&captured, "agent.stream").await;

        let attribute = |key| captured.attribute("agent.stream", key);
        assert_eq!(attribute("run.id"), Some(run.to_string()));
        assert_eq!(attribute("session.id").as_deref(), Some("c1"));
        assert_eq!(attribute("session.lane").as_deref(), Some("1"));
        gate.notify_one();
        h.ended(busy_run).await;
    }

    /// A run given `Span::none()` is untraced. The runtime opens no span of
    /// its own and records nothing on the caller's span.
    #[tokio::test]
    async fn an_untraced_run_opens_no_span_of_its_own() {
        let captured = CapturedSpans::default();
        let _capturing = captured.install();
        let h = harness(TestPreparer::new(&["a"], vec![Prepared::Fake(Vec::new())]));

        let request = tracing::info_span!("chat_completions");
        let run = h
            .runtime
            .start(on_session("s1", "q"))
            .instrument(request.clone())
            .await
            .unwrap();
        drop(request);
        assert_eq!(h.ended(run).await.run().status, RunStatus::Finished);
        let request = exported(&captured, "chat_completions").await;
        let prepare = exported(&captured, "test.prepare").await;

        assert_eq!(prepare.parent_span_id, request.span_context.span_id());
        let mut names: Vec<_> = captured
            .spans()
            .iter()
            .map(|span| span.name.to_string())
            .collect();
        names.sort();
        assert_eq!(names, ["chat_completions", "test.prepare"]);
        for key in ["run.id", "http.request_id", "session.id", "aura.mode"] {
            assert_eq!(captured.attribute("chat_completions", key), None, "{key}");
        }
    }

    /// If a run's agent is never prepared, nothing is recorded on the run's
    /// span: no id, no input and no status.
    #[tokio::test]
    async fn a_run_whose_agent_is_never_prepared_records_nothing_on_its_span() {
        let captured = CapturedSpans::default();
        let _capturing = captured.install();
        let h = harness(TestPreparer::new(
            &["a"],
            vec![Prepared::Fail("no provider".to_owned())],
        ));

        let run = h
            .runtime
            .start(StartRun {
                span: agent_stream(),
                ..on_session("s1", "q")
            })
            .await
            .unwrap();
        assert_eq!(h.ended(run).await.run().status, RunStatus::Failed);
        let stream = exported(&captured, "agent.stream").await;

        for key in [
            "run.id",
            "http.request_id",
            "aura.mode",
            "stream.termination",
        ] {
            assert_eq!(captured.attribute("agent.stream", key), None, "{key}");
        }
        assert_eq!(stream.status, Status::Unset);
    }

    /// An empty `user` or `metadata` is not recorded as an attribute.
    #[tokio::test]
    async fn an_empty_user_or_metadata_records_nothing() {
        let captured = CapturedSpans::default();
        let _capturing = captured.install();
        let h = harness(TestPreparer::new(&["a"], vec![Prepared::Fake(Vec::new())]));

        let run = h
            .runtime
            .start(StartRun {
                caller: Some(Caller {
                    user: Some(String::new()),
                    metadata: RunMetadata::default(),
                }),
                span: agent_stream(),
                ..on_session("s1", "q")
            })
            .await
            .unwrap();
        h.ended(run).await;
        exported(&captured, "agent.stream").await;

        assert_eq!(captured.attribute("agent.stream", "user.id"), None);
        assert_eq!(captured.attribute("agent.stream", "metadata"), None);
        assert_eq!(
            captured.attribute("agent.stream", "aura.mode").as_deref(),
            Some("single-agent")
        );
    }

    /// A failed run's span ends with an error status holding the failure's
    /// text, and records no answer.
    #[tokio::test]
    async fn a_failed_run_records_its_error() {
        let captured = CapturedSpans::default();
        let _capturing = captured.install();
        let h = harness(TestPreparer::new(
            &["a"],
            vec![Prepared::Scripted(Vec::new())],
        ));

        let run = h
            .runtime
            .start(StartRun {
                span: agent_stream(),
                ..on_session("s1", "q")
            })
            .await
            .unwrap();
        assert_eq!(h.ended(run).await.run().status, RunStatus::Failed);
        let LifecycleEvent::Failed { error, .. } =
            last_lifecycle(&h.journal(&SessionId::new("s1").unwrap()).await).clone()
        else {
            panic!("the run failed");
        };

        assert_ends(
            &captured,
            run,
            None,
            Status::error(crate::logging::truncate_for_otel(&error)),
        )
        .await;
        assert_eq!(captured.attribute("agent.stream", "output.length"), None);
    }

    /// A run whose task panics still records its failure on its span.
    #[tokio::test]
    async fn a_panicking_run_records_its_failure() {
        let captured = CapturedSpans::default();
        let _capturing = captured.install();
        let h = harness(TestPreparer::new(
            &["a"],
            vec![Prepared::Fake(vec![Step::Panic])],
        ));

        let run = h
            .runtime
            .start(StartRun {
                span: agent_stream(),
                ..on_session("s1", "q")
            })
            .await
            .unwrap();
        assert_eq!(h.ended(run).await.run().status, RunStatus::Failed);

        assert_ends(
            &captured,
            run,
            None,
            Status::error("the run's task panicked: the fake agent panicked"),
        )
        .await;
    }

    /// A run its caller cancels records `stream.termination` as `cancelled`,
    /// with no error status.
    #[tokio::test]
    async fn a_cancelled_run_records_cancelled() {
        let captured = CapturedSpans::default();
        let _capturing = captured.install();
        let h = harness(TestPreparer::new(
            &["a"],
            vec![Prepared::Fake(vec![Step::Wait(Arc::new(Notify::new()))])],
        ));

        let run = h
            .runtime
            .start(StartRun {
                span: agent_stream(),
                ..on_session("s1", "q")
            })
            .await
            .unwrap();
        eventually("the run is running", running(&h, run)).await;
        assert!(h.runtime.cancel(&run, CancelCause::External, None));
        assert_eq!(h.ended(run).await.run().status, RunStatus::Cancelled);

        assert_ends(&captured, run, Some("cancelled"), Status::Unset).await;
    }

    /// A run past its timeout ends with the `timeout` error status.
    #[tokio::test]
    async fn a_run_past_its_deadline_records_a_timeout() {
        let captured = CapturedSpans::default();
        let _capturing = captured.install();
        let h = harness(TestPreparer::new(
            &["a"],
            vec![Prepared::Fake(vec![Step::Wait(Arc::new(Notify::new()))])],
        ));

        let run = h
            .runtime
            .start(StartRun {
                timeout: Some(Duration::from_millis(20)),
                span: agent_stream(),
                ..on_session("s1", "q")
            })
            .await
            .unwrap();
        assert_eq!(h.ended(run).await.run().status, RunStatus::Cancelled);

        assert_ends(&captured, run, None, Status::error("timeout")).await;
    }

    /// A run a drain stops records `stream.termination` as `shutdown`, with
    /// no error status.
    #[tokio::test]
    async fn a_drained_run_records_shutdown() {
        let captured = CapturedSpans::default();
        let _capturing = captured.install();
        let h = harness(TestPreparer::new(
            &["a"],
            vec![Prepared::Fake(vec![Step::Wait(Arc::new(Notify::new()))])],
        ));

        let run = h
            .runtime
            .start(StartRun {
                span: agent_stream(),
                ..on_session("s1", "q")
            })
            .await
            .unwrap();
        eventually("the run is running", running(&h, run)).await;
        h.runtime.drain(PATIENCE).await;

        assert_ends(&captured, run, Some("shutdown"), Status::Unset).await;
    }

    /// A run whose last claimant leaves records `stream.termination` as
    /// `disconnected`, with no error status.
    #[tokio::test]
    async fn a_run_whose_claimant_leaves_records_disconnected() {
        let captured = CapturedSpans::default();
        let _capturing = captured.install();
        let h = harness(TestPreparer::new(
            &["a"],
            vec![Prepared::Fake(vec![Step::Wait(Arc::new(Notify::new()))])],
        ));
        let session = SessionId::new("s1").unwrap();

        let claim = h
            .runtime
            .attach(&session, Attach::claiming(ClaimToken::mint()))
            .await
            .unwrap();
        let run = h
            .runtime
            .start(StartRun {
                span: agent_stream(),
                ..on_session("s1", "q")
            })
            .await
            .unwrap();
        eventually("the run is running", running(&h, run)).await;
        claim.detach().await;
        assert_eq!(h.ended(run).await.run().status, RunStatus::Cancelled);

        assert_ends(&captured, run, Some("disconnected"), Status::Unset).await;
    }

    /// A run that parks records `stream.termination` as `parked`, with no
    /// error status.
    #[tokio::test]
    async fn a_parked_run_records_parked() {
        let captured = CapturedSpans::default();
        let _capturing = captured.install();
        let h = harness(TestPreparer::new(
            &["a"],
            vec![Prepared::Fake(vec![Step::Emit(Box::new(
                AgentEventPayload::RunParked {
                    run_id: "ignored".to_owned(),
                    decision_ids: vec![DecisionId::generate().to_string()],
                    expires_at: "2026-10-21T00:00:00Z".to_owned(),
                    iteration: 1,
                },
            ))])],
        ));

        let run = h
            .runtime
            .start(StartRun {
                span: agent_stream(),
                ..on_session("s1", "q")
            })
            .await
            .unwrap();
        assert_eq!(h.ended(run).await.run().status, RunStatus::Parked);

        assert_ends(&captured, run, Some("parked"), Status::Unset).await;
    }
}
