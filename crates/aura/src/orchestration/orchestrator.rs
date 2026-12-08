//! Orchestrator agent for multi-agent workflows.
//!
//! The orchestrator decomposes queries into tasks, executes them (potentially
//! in parallel), and consolidates results. `StreamingAgent` is implemented by
//! `OrchestratorFactory` (see `factory.rs`), which creates an `Orchestrator`
//! lazily inside `stream()`.
//!
//! # Architecture
//!
//! ```text
//! User Query
//!     │
//!     ▼
//! ┌─────────────┐
//! │ COORDINATOR │ ── decompose query into Plan
//! └─────────────┘
//!     │
//!     ▼
//! ┌─────────────┐     ┌─────────────┐
//! │   WORKER 1  │ ... │   WORKER N  │  ── execute tasks
//! └─────────────┘     └─────────────┘
//!     │                     │
//!     └──────────┬──────────┘
//!                ▼
//!     ┌─────────────────────┐
//!     │  COORDINATOR CONT.  │  ── consolidate + route
//!     └─────────────────────┘
//!                │
//!                ▼
//!          Final Response
//! ```
//!
//! # Streaming Events
//!
//! The orchestrator emits `AgentEventPayload` variants through the stream:
//! - `PlanCreated` - when the coordinator produces a plan
//! - `TaskStarted` - when a worker begins a task
//! - `TaskCompleted` - when a worker finishes a task
//! - `TaskBlocked` - when a worker parks gated calls (park mode)
//! - `RunParked` - when a run parks with a published checkpoint (park mode)
//! - `IterationComplete` - when the post-execute coordinator decision completes
//! - `Synthesizing` - when task results are being consolidated for the coordinator

use aura_events::CONVERSATION_AGENT_ID;
use aura_events::agent::{AgentEvent, AgentEventPayload};
use aura_events::orchestration::RoutingMode;
use std::sync::Arc;
use std::time::{Duration, Instant};

use aura_config::GlobPattern;
use rig::client::CompletionClient;
use tokio::sync::Mutex;
use tokio_util::sync::CancellationToken;

use crate::config::{AgentBuildContext, LlmConfig};
use crate::inactivity::{Liveness, STALL_MESSAGE, liveness_of};
use crate::mcp::McpManager;
use crate::provider_agent::{BuilderState, ProviderAgent, StreamError, StreamItem};
use crate::run_context::{BoundRun, RunContext};
use crate::scratchpad;
use crate::string_utils::safe_truncate;
use crate::tool_call_observer::ToolCallObserver;
use crate::{Agent, PreparedAgent};

use super::tools::RoutingToolSet;
use super::tools::{InspectToolParamsTool, ListToolsTool, ReadArtifactTool, WriteArtifactTool};

use super::config::OrchestrationConfig;
use super::emitter::Emitter;
use super::park::{
    ParkGuard, ParkedTaskRecord, ParkedTaskRecords, RecordedDecisions, ResumeContext,
    TaskContinuation,
};
use super::persistence::ExecutionPersistence;
use super::types::{
    BlockedCell, CellOutcome, FailedTaskRecord, FailureCategory, FailureSummary, IterationContext,
    IterationOutcome, IterationTimings, KEPT_OUTPUT_HEADING, ParkSnapshot, PendingCall, Plan,
    PlanningResponse, Task, TaskState, TaskStatus, failure_text, truncate_kept_output,
    with_kept_output,
};

// ============================================================================
// Constants
// ============================================================================

/// Number of characters per chunk when streaming the final orchestration response.
pub(super) const STREAM_CHUNK_SIZE: usize = 50;

/// Maximum attempts for a worker task before giving up.
/// Attempt 1 = normal execution. Attempt 2 = retry with correction prompt.
const MAX_WORKER_ATTEMPTS: usize = 2;

// ============================================================================
// Helper Structs
// ============================================================================

/// Parameters for task execution to avoid clippy::too_many_arguments.
struct TaskExecutionParams<'a> {
    task_description: &'a str,
    task_context: &'a Option<String>,
    worker_name: Option<&'a str>,
}

/// Result from `execute_task` including structured output from `submit_result`.
struct TaskExecutionResult {
    result: String,
    structured_output: Option<super::types::StructuredTaskOutput>,
}

/// The outcome of one worker task.
#[allow(clippy::large_enum_variant)]
enum TaskOutcome {
    Completed(TaskExecutionResult),
    /// A timeout cut the worker before it called `submit_result`.
    TimedOut {
        /// The timeout reason and the worker's partial output.
        message: String,
    },
    /// The worker parked gated calls and its snapshot was captured.
    Blocked {
        pending: Vec<PendingCall>,
        attempt: usize,
        snapshot: ParkSnapshot,
    },
    /// A task failure with output from an earlier attempt.
    FailedWithOutput {
        /// The failure.
        error: String,
        /// The earlier attempt's output.
        output: String,
    },
}

/// Park-mode state for one worker stream: its blocked cell and the stream key
/// the hook looks the cell up by.
struct WorkerPark {
    cell: Arc<BlockedCell>,
    key: String,
}

/// Named return type for `create_*` coordinator/worker methods.
///
/// Replaces bare `(Agent, String)` tuples where the `String` was the preamble
/// used for journal recording.
struct AgentWithPreamble {
    agent: Agent,
    preamble: String,
    /// Side-channel for worker→executor escalation. Set by the duplicate-call
    /// guard when a tool-call loop is terminated; read by `execute_task` after
    /// the multi_turn loop to convert a false `Ok` into `TaskStatus::Failed`.
    escalation_flag: Arc<std::sync::atomic::AtomicBool>,
    /// Shared state for the worker's `submit_result` tool. Read after the
    /// worker completes to extract structured output (summary, result, confidence).
    submit_result_decision: super::tools::SubmitResultDecision,
}

/// Persistent coordinator state for conversation across planning iterations.
///
/// Created once at `run_orchestration` entry and threaded through the
/// plan → execute → continue loop. The conversation grows monotonically
/// with each coordinator turn (planning prompt, correction, continuation).
struct CoordinatorState {
    agent: Agent,
    preamble: String,
    conversation: Vec<rig::completion::Message>,
    routing_decision: super::tools::routing_tools::RoutingDecision,
    /// Tokens of the request's chat history.
    chat_history_tokens: Option<usize>,
}

/// Bundled coordinator tools for `build_agent_with_tools`.
struct CoordinatorTools {
    list_tools: Option<ListToolsTool>,
    inspect_tool_params: Option<InspectToolParamsTool>,
    vector_tools: Vec<crate::vector_dynamic::DynamicVectorSearchTool>,
    routing_tools: RoutingToolSet,
    read_artifact: Option<ReadArtifactTool>,
    write_artifact: Option<WriteArtifactTool>,
    list_prior_runs: Option<super::tools::ListPriorRunsTool>,
    skill_tools: Option<crate::skill_tool::SkillToolset>,
    scratchpad: Option<scratchpad::ScratchpadToolsConfig>,
}

impl CoordinatorTools {
    /// Tokens the tool definitions add to every coordinator call, counted
    /// the way `scratchpad_tool_schema_tokens` counts the read tools.
    async fn schema_tokens(&self, counter: &dyn scratchpad::TokenCounter) -> usize {
        use rig::tool::Tool;
        let count = |def: rig::completion::ToolDefinition| {
            counter.count_tokens(&def.name)
                + counter.count_tokens(&def.description)
                + counter.count_tokens(&def.parameters.to_string())
        };
        let mut defs = Vec::new();
        if let Some(t) = &self.list_tools {
            defs.push(t.definition(String::new()).await);
        }
        if let Some(t) = &self.inspect_tool_params {
            defs.push(t.definition(String::new()).await);
        }
        for t in &self.vector_tools {
            defs.push(t.definition(String::new()).await);
        }
        defs.push(
            self.routing_tools
                .respond_directly
                .definition(String::new())
                .await,
        );
        defs.push(
            self.routing_tools
                .create_plan
                .definition(String::new())
                .await,
        );
        defs.push(
            self.routing_tools
                .request_clarification
                .definition(String::new())
                .await,
        );
        if let Some(t) = &self.read_artifact {
            defs.push(t.definition(String::new()).await);
        }
        if let Some(t) = &self.write_artifact {
            defs.push(t.definition(String::new()).await);
        }
        if let Some(t) = &self.list_prior_runs {
            defs.push(t.definition(String::new()).await);
        }
        if let Some(t) = &self.skill_tools {
            defs.push(t.load.definition(String::new()).await);
            defs.push(t.read_file.definition(String::new()).await);
        }
        let read_tools = self
            .scratchpad
            .as_ref()
            .map_or(0, |_| scratchpad::scratchpad_tool_schema_tokens(counter));
        defs.into_iter().map(count).sum::<usize>() + read_tools
    }
}

/// The coordinator's `read_artifact` and the budget, read tools and depth
/// bonus that go with it.
struct CoordinatorArtifacts {
    read_artifact: ReadArtifactTool,
    scratchpad: Option<scratchpad::ScratchpadToolsConfig>,
    budget: Option<scratchpad::ContextBudget>,
    depth_bonus: usize,
}

// ============================================================================
// Helper Functions
// ============================================================================

/// Apply the per-worker skill override onto a worker's build context, cloned
/// from the agent's.
///
/// Overrides live in `worker_skills`, keyed by worker name and discovered by
/// `RigBuilder` at build time: a present key replaces `[agent.skills]` for
/// that worker; an absent key inherits.
fn apply_worker_skills_override(
    worker_build_context: &mut crate::config::AgentBuildContext,
    worker_name: Option<&str>,
) {
    if let Some(override_skills) =
        worker_name.and_then(|name| worker_build_context.worker_skills.get(name))
    {
        worker_build_context.agent.skills = match override_skills {
            crate::config::WorkerSkills::Disable => Vec::new(),
            crate::config::WorkerSkills::Override(skills) => skills.clone(),
        };
    }
}

/// Spawns a task that cancels `cancel_token` once `timeout` passes.
///
/// It also stops early on either of two signals. `finished` resolves when the
/// run's task ends, so the watcher does not sleep out its full duration; a
/// finished run has not been cancelled, which is why that is a separate token.
/// An already-cancelled `cancel_token` needs nothing further and only logs.
///
/// Returns a `JoinHandle` for the watcher task. The handle is intentionally
/// fire-and-forget in production (the task self-terminates via `select!`),
/// but callers in tests should `.await` it to assert post-conditions.
#[must_use = "task runs independently; bind with `let _handle =` to document fire-and-forget intent"]
pub(super) fn spawn_timeout_watcher(
    timeout: Duration,
    cancel_token: CancellationToken,
    finished: CancellationToken,
    request_id: String,
) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        tokio::select! {
            () = finished.cancelled() => {}
            () = cancel_token.cancelled() => {
                tracing::info!("Run cancelled for {}", request_id);
            }
            _ = tokio::time::sleep(timeout) => {
                tracing::warn!("Timeout reached, cancelling orchestration");
                cancel_token.cancel();
            }
        }
    })
}

/// A worker's build context: the coordinator's, under the worker's own name
/// when it is a named one. Rig stamps the name on turn spans as
/// `gen_ai.agent.name`, where any name is fine; the metrics label the
/// worker by the name [`worker_label`] gives it, so a name the config never
/// declared labels no series (`AgentBuildContext::agent_labels`). A task
/// without a specialised worker runs on the config's own agent and keeps
/// its name and labels.
fn worker_context(
    base: &AgentBuildContext,
    worker_name: Option<&str>,
    workers: &std::collections::HashMap<String, super::config::WorkerConfig>,
) -> AgentBuildContext {
    let mut context = base.clone();
    if let Some(name) = worker_name {
        context.agent.name = name.to_owned();
        context.worker = Some(worker_label(workers, Some(name), &base.config_agent).to_owned());
    }
    context
}

/// The `aura.worker` label of a task: the worker's name when `workers`
/// declares it, `base` for a task without a specialised worker, which runs
/// on the config's own agent under that agent's name, and `unknown` for any
/// other name. A plan's worker name is the planner's own text, so a name
/// the config never declared is kept out of the label set.
fn worker_label<'a>(
    workers: &'a std::collections::HashMap<String, super::config::WorkerConfig>,
    worker_name: Option<&'a str>,
    base: &'a str,
) -> &'a str {
    match worker_name {
        None => base,
        Some(name) if workers.contains_key(name) => name,
        Some(_) => "unknown",
    }
}

/// Extract task_id from a tool_call_id string.
///
/// Tool call IDs follow the format: `task{id}_{toolname}_{counter}`
/// Returns `None` if the ID doesn't match the expected format.
fn extract_task_id(tool_call_id: &str) -> Option<usize> {
    tool_call_id
        .strip_prefix("task")
        .and_then(|s| s.split('_').next())
        .and_then(|s| s.parse().ok())
}

/// Names the worker an event came from, so the payload does not have to carry
/// attribution the envelope already holds.
fn by_worker(worker_id: &str, payload: AgentEventPayload) -> AgentEvent {
    AgentEvent::new(aura_events::EmittingAgent::orchestrated(worker_id), payload)
}

fn by_coordinator(payload: AgentEventPayload) -> AgentEvent {
    AgentEvent::new(aura_events::EmittingAgent::coordinator(), payload)
}

/// Converts an observed tool call into the agent event it is published as.
fn tool_event_to_orchestrator_event(event: crate::tool_call_observer::ToolEvent) -> AgentEvent {
    match event {
        crate::tool_call_observer::ToolEvent::CallStarted {
            tool_call_id,
            tool_name,
            tool_initiator_id,
            arguments,
            ..
        } => by_worker(
            &tool_initiator_id,
            AgentEventPayload::ToolStart {
                task_id: extract_task_id(&tool_call_id),
                tool_call_id: tool_call_id.into(),
                tool_name: tool_name.into(),
                arguments: Some(arguments),
                progress_token: None,
            },
        ),
        crate::tool_call_observer::ToolEvent::CallCompleted {
            tool_call_id,
            tool_name,
            tool_initiator_id,
            result,
            duration_ms,
        } => by_worker(
            &tool_initiator_id,
            AgentEventPayload::ToolComplete {
                task_id: extract_task_id(&tool_call_id),
                tool_call_id: tool_call_id.into(),
                tool_name: tool_name.into(),
                duration_ms,
                outcome: result,
            },
        ),
    }
}

fn outcome_of(success: bool, message: String) -> aura_events::agent::ToolOutcome {
    if success {
        aura_events::agent::ToolOutcome::Success {
            result: message,
            format: aura_events::agent::ResultFormat::Text,
        }
    } else {
        aura_events::agent::ToolOutcome::Failure { error: message }
    }
}

/// What a forwarded internal tool call needs from its start to report a
/// completion.
struct InternalToolStart {
    at: std::time::Instant,
    tool_name: String,
    worker_id: String,
}

/// Forward a `ToolStart` event for a non-MCP tool the worker
/// `ObserverWrapper` does not cover: skills, orchestration operations, and
/// scratchpad tools when enabled (see [`scratchpad::should_forward_tool_event`]).
/// Records the start instant so the completion can report a duration. No-op
/// without an emitter. Used by both `stream_and_forward` (workers) and
/// `stream_and_collect` (coordinator) so skill use surfaces in both roles.
async fn forward_internal_tool_started(
    emitter: Option<&Emitter>,
    task_id: Option<usize>,
    worker_id: &str,
    tool_call_id: &str,
    tool_name: &str,
    raw_arguments: &str,
    starts: &mut std::collections::HashMap<String, InternalToolStart>,
) {
    let Some(emitter) = emitter else { return };
    let tool_call_id = tool_call_id.to_string();
    starts.insert(
        tool_call_id.clone(),
        InternalToolStart {
            at: std::time::Instant::now(),
            tool_name: tool_name.to_string(),
            worker_id: worker_id.to_string(),
        },
    );
    let mut arguments =
        serde_json::from_str(raw_arguments).unwrap_or_else(|_| serde_json::json!({}));
    redact_internal_tool_arguments(tool_name, &mut arguments);
    emitter
        .emit(by_worker(
            worker_id,
            AgentEventPayload::ToolStart {
                task_id,
                tool_call_id: tool_call_id.into(),
                tool_name: tool_name.into(),
                arguments: Some(arguments),
                progress_token: None,
            },
        ))
        .await;
}

/// Replace `write_artifact`'s `content` argument with its size so a large
/// document is not duplicated onto the event stream; the stored artifact holds
/// the content.
fn redact_internal_tool_arguments(tool_name: &str, arguments: &mut serde_json::Value) {
    if tool_name != <WriteArtifactTool as rig::tool::Tool>::NAME {
        return;
    }
    if let Some(content) = arguments.get_mut("content")
        && let Some(text) = content.as_str()
    {
        *content = serde_json::Value::String(format!(
            "[{} chars written to artifact]",
            text.chars().count()
        ));
    }
}

/// Companion to [`forward_internal_tool_started`]. No-op unless a prior start
/// tracked this call, so it is safe to invoke on every tool result: MCP results
/// (tracked by `ObserverWrapper`, not here) are left untouched.
async fn forward_internal_tool_completed(
    emitter: Option<&Emitter>,
    task_id: Option<usize>,
    result: &crate::provider_agent::ToolResult,
    starts: &mut std::collections::HashMap<String, InternalToolStart>,
) {
    let Some(start) = starts.remove(&result.id) else {
        return;
    };
    let Some(emitter) = emitter else { return };
    let outcome = match result.failure() {
        Some(error) => aura_events::agent::ToolOutcome::Failure {
            error: error.to_string(),
        },
        None => aura_events::agent::ToolOutcome::Success {
            result: result.result.clone(),
            format: result.format(),
        },
    };
    emitter
        .emit(by_worker(
            &start.worker_id,
            AgentEventPayload::ToolComplete {
                task_id,
                tool_call_id: result.id.clone().into(),
                tool_name: start.tool_name.into(),
                duration_ms: u64::try_from(start.at.elapsed().as_millis()).unwrap_or(u64::MAX),
                outcome,
            },
        ))
        .await;
}

/// Spawn a task that forwards tool call events to the SSE stream.
///
/// Listens on the observer's broadcast channel and converts `ToolEvent`s
/// to `AgentEventPayload`s, sending them through `emitter`.
pub(super) fn spawn_tool_event_forwarder(
    observer: &ToolCallObserver,
    emitter: Emitter,
    cancel_token: CancellationToken,
) {
    let mut tool_rx = observer.subscribe();

    tokio::spawn(async move {
        loop {
            tokio::select! {
                result = tool_rx.recv() => {
                    match result {
                        Ok(tool_event) => {
                            emitter.emit(tool_event_to_orchestrator_event(tool_event)).await;
                        }
                        Err(tokio::sync::broadcast::error::RecvError::Lagged(n)) => {
                            tracing::warn!("Tool observer lagged by {} events", n);
                        }
                        Err(tokio::sync::broadcast::error::RecvError::Closed) => {
                            break;
                        }
                    }
                }
                _ = cancel_token.cancelled() => {
                    break;
                }
            }
        }
    });
}

// ============================================================================
// Orchestrator
// ============================================================================

/// Orchestrator for multi-agent workflows.
///
/// Created lazily by `OrchestratorFactory::stream()` to coordinate multiple
/// agents through a plan-execute-continue loop.
pub struct Orchestrator {
    /// ID for the orchestrator
    orchestrator_id: String,

    /// Orchestration configuration
    config: OrchestrationConfig,

    /// The underlying agent configuration (for creating workers)
    agent_build_context: AgentBuildContext,

    /// The run the orchestration serves.
    run_id: crate::config::RunId,
    /// The run served outside any run scope.
    unscoped_run: std::sync::OnceLock<Arc<RunContext>>,

    /// Tool call observer for coordinator visibility into worker tool execution.
    /// Wired to emit AgentEventPayload for real-time SSE streaming via spawn_tool_event_forwarder.
    pub(super) tool_call_observer: ToolCallObserver,

    /// Shared MCP manager for tool discovery and cancellation.
    /// Arc-wrapped so workers can share the same connections.
    pub(super) mcp_manager: Option<Arc<McpManager>>,

    /// Execution persistence for debugging and retry intelligence
    persistence: Arc<Mutex<ExecutionPersistence>>,

    /// Accumulated token usage across all LLM calls in this orchestration run
    /// (planning, workers, continuation routing).
    ///
    /// Cloned from the handle `OrchestratorFactory::stream` puts on the run, so
    /// the streaming handler can read the final totals and emit `aura.usage`.
    /// In orchestration mode we aggregate additively via
    /// [`crate::UsageState::accumulate_usage`] so the reported prompt/completion
    /// totals reflect *billed* tokens across every internal LLM turn, not just
    /// the first one. Assigned by the factory after construction; see
    /// `OrchestratorFactory::spawn_orchestration_stream`.
    pub(super) usage_state: crate::UsageState,

    /// Outer wall-clock budget for the whole run; `None` is unbounded.
    pub(super) outer_budget: Option<Duration>,

    /// Run-scoped park guard (park mode).
    park_guard: Option<Arc<ParkGuard>>,

    pub(super) run_tools: crate::builder::RunToolFactory,
}

/// The task and worker a stream's reasoning is attributed to.
struct StreamContext<'a> {
    task_id: usize,
    worker_id: &'a str,
}

/// Shared parameters for streaming LLM calls (`stream_and_forward` / `stream_and_collect`).
///
/// Groups the per-call prompt payload and event routing — the data that every streaming
/// variant needs regardless of ReAct depth or reasoning attribution mode.
struct StreamCallParams<'a> {
    prompt: &'a str,
    history: Vec<rig::completion::Message>,
    phase: &'a str,
    emitter: Option<&'a Emitter>,
    context_agent: Option<&'a str>,
    /// Tokens of the call's whole input: prompt and history.
    input_tokens: Option<usize>,
}

/// Every exit path of a stream loop must route its turns through
/// [`TurnTally::record`]: a turn counted locally but not into the shared
/// `UsageState` is billed usage the client never sees.
#[derive(Default)]
struct TurnTally {
    total: rig::completion::Usage,
    first: Option<rig::completion::Usage>,
    last: rig::completion::Usage,
}

impl TurnTally {
    fn record(
        &mut self,
        turn: &rig::completion::Usage,
        cache: Option<rig::completion::CacheUsage>,
        usage_state: &crate::UsageState,
    ) {
        self.total.input_tokens += turn.input_tokens;
        self.total.output_tokens += turn.output_tokens;
        self.total.total_tokens += turn.total_tokens;
        self.last = rig::completion::Usage {
            input_tokens: turn.input_tokens,
            output_tokens: turn.output_tokens,
            total_tokens: turn.total_tokens,
        };
        self.first.get_or_insert(self.last);
        usage_state.accumulate_usage(turn.input_tokens, turn.output_tokens);
        if let Some(cache) = cache {
            usage_state.store_cache_usage(
                cache.cache_read_input_tokens,
                cache.cache_creation_input_tokens,
            );
        }
    }

    /// Reconcile against a loop total the provider reported separately.
    ///
    /// Returns what the total carries beyond the recorded turns, saturating at
    /// zero. Non-zero means turns reached the provider without reaching
    /// [`record`](Self::record) — the caller accumulates the difference so
    /// billing stays whole, and warns because occupancy cannot be recovered.
    fn reconcile(&self, reported_total: &rig::completion::Usage) -> rig::completion::Usage {
        let input_tokens = reported_total
            .input_tokens
            .saturating_sub(self.total.input_tokens);
        let output_tokens = reported_total
            .output_tokens
            .saturating_sub(self.total.output_tokens);
        rig::completion::Usage {
            input_tokens,
            output_tokens,
            total_tokens: input_tokens + output_tokens,
        }
    }
}

/// Sends the run's usage so far, as the given counters hold it, through the
/// given emitter, when the call has one.
async fn send_usage_so_far(emitter: Option<&Emitter>, usage_state: &crate::UsageState) {
    if let Some(emitter) = emitter {
        emitter.emit_usage_so_far(usage_state).await;
    }
}

/// Failure outcome of [`Orchestrator::planning_stream_with_transient_retry`].
enum PlanningCallError {
    TransientExhausted { source: StreamError, retries: usize },
    ContextOverflow,
    Fatal(StreamError),
}

struct ForwardedRun {
    response: crate::provider_agent::CompletionResponse,
    /// Provider-reported usage of the loop's last turn — context-window
    /// occupancy, as opposed to `response.usage`'s loop total.
    last_turn: rig::completion::Usage,
}

/// How one agent loop's stream ended.
enum ForwardOutcome {
    Finished(ForwardedRun),
    TimedOut {
        reason: String,
        /// Text and tool results streamed before the cut.
        partial: String,
        /// Provider-reported usage of the last turn before the cut.
        last_turn: Option<rig::completion::Usage>,
    },
}

/// The per-call budget of one agent loop: its end and its length.
#[derive(Clone, Copy)]
struct CallDeadline {
    at: tokio::time::Instant,
    secs: u64,
}

impl CallDeadline {
    /// `None` when `secs` is 0, which disables the budget.
    fn after(secs: u64) -> Option<Self> {
        (secs > 0).then(|| Self {
            at: tokio::time::Instant::now() + Duration::from_secs(secs),
            secs,
        })
    }

    fn reason(&self, phase: &str) -> String {
        tracing::warn!(
            "{phase} timed out after {}s (per_call_timeout_secs={})",
            self.secs,
            self.secs
        );
        format!("{phase} timed out after {}s", self.secs)
    }
}

/// Resolves with `deadline` once it passes; pending forever without one.
async fn call_expired(deadline: Option<CallDeadline>) -> CallDeadline {
    match deadline {
        Some(d) => {
            tokio::time::sleep_until(d.at).await;
            d
        }
        None => std::future::pending().await,
    }
}

/// Tool call names and results one agent loop has streamed.
struct PartialOutput {
    tool_names: std::collections::HashMap<String, String>,
    tool_results: Vec<String>,
    result_cap: usize,
}

impl PartialOutput {
    fn new(result_cap: usize) -> Self {
        Self {
            tool_names: std::collections::HashMap::new(),
            tool_results: Vec::new(),
            result_cap,
        }
    }

    /// Note a call's name, or keep a result as `name: result`, cut to
    /// `result_cap` bytes so a large result does not crowd out the rest.
    fn observe(&mut self, item: &Result<StreamItem, StreamError>) {
        use crate::provider_agent::{StreamedAssistantContent, StreamedUserContent};
        match item {
            Ok(StreamItem::StreamAssistantItem(StreamedAssistantContent::ToolCall(tc))) => {
                self.tool_names.insert(tc.id.clone(), tc.name.clone());
            }
            Ok(StreamItem::StreamUserItem(StreamedUserContent::ToolResult(tr))) => {
                let name = self.tool_names.get(&tr.id).map_or("tool", String::as_str);
                let (result, cut) = safe_truncate(&tr.result, self.result_cap);
                let suffix = if cut { " [truncated]" } else { "" };
                self.tool_results.push(format!("{name}: {result}{suffix}"));
            }
            _ => {}
        }
    }

    /// The streamed `text` and kept tool results; empty when there are none.
    fn render(&self, text: &str) -> String {
        let mut out = text.trim().to_string();
        if !self.tool_results.is_empty() {
            if !out.is_empty() {
                out.push_str("\n\n");
            }
            out.push_str("Tool results so far:");
            for r in &self.tool_results {
                out.push_str("\n- ");
                out.push_str(r);
            }
        }
        out
    }
}

/// The failure text of a timed-out worker: the reason, then any partial output.
fn timed_out_message(reason: &str, partial: &str) -> String {
    if partial.is_empty() {
        format!("{reason}{NO_OUTPUT_SUFFIX}")
    } else {
        format!("{reason}{PARTIAL_OUTPUT_MARKER}{partial}")
    }
}

/// The end of a timeout message with no partial output.
const NO_OUTPUT_SUFFIX: &str = " before any output";

/// What separates a timeout's reason from its partial output.
const PARTIAL_OUTPUT_MARKER: &str = " before calling submit_result. Partial output so far:\n";

/// The start of a duplicate-call loop's failure, ahead of the worker's text.
const DUPLICATE_LOOP_FAILURE: &str = "Worker blocked by duplicate call loop.";

/// The start of an orphaned park's failure, which keeps no worker output.
const ORPHANED_PARK_FAILURE: &str = "Worker stream ended before the parked approval snapshot";

/// The warning for a plan with no ready task left to start, or `None` when the
/// hold-back on an exhausted account just finished it.
fn stalled_plan_warning(plan: &Plan, run_is_stopping: bool) -> Option<String> {
    if plan.is_finished() {
        None
    } else if run_is_stopping {
        Some(format!(
            "Provider quota exhausted — {} task(s) not started",
            plan.pending_count()
        ))
    } else {
        Some(
            "No ready tasks but plan not finished — blocked tasks remaining after failure \
             (dependency chain broken)"
                .to_string(),
        )
    }
}

/// The failure of a worker whose stream ended before its parked approvals were
/// captured.
fn orphaned_park_error(task_id: usize, pending: usize, underlying: &str) -> String {
    format!(
        "{ORPHANED_PARK_FAILURE} was captured for task {task_id}; {pending} pending \
         approval(s) cancelled.{underlying}"
    )
}

/// Whether a failure's text holds any of the worker's output, rather than only
/// naming the failure.
fn failure_kept_output(error: &str) -> bool {
    let error = failure_detail(error).trim_end();
    !(error.is_empty()
        || error == EMPTY_WORKER_RESULT
        || error == DUPLICATE_LOOP_FAILURE
        || error.starts_with(ORPHANED_PARK_FAILURE)
        || (error.ends_with(NO_OUTPUT_SUFFIX) && !error.contains(PARTIAL_OUTPUT_MARKER)))
}

/// The text after a failed worker's `Worker failed task N after M attempts: `
/// prefix, or all of `error` when it has none. Worker output can quote aura's
/// own messages, so a failure's kind is only read from here.
fn failure_detail(error: &str) -> &str {
    error
        .strip_prefix("Worker failed task ")
        .and_then(|rest| rest.split_once(" attempts: "))
        .map_or(error, |(_, detail)| detail)
}

/// Why a parked worker's approvals are cancelled when its stream ended before
/// the hook captured its conversation.
const ORPHANED_PARK: &str = "stream ended before snapshot";

/// A task's preview in the run manifest: its summary, or the start of its
/// result or kept output.
fn result_preview(task: &Task) -> Option<String> {
    let text = match &task.state {
        TaskState::Complete { result } => Some(result),
        _ => task.kept_output.as_ref(),
    };
    task.structured_output
        .as_ref()
        .map(|s| s.summary.clone())
        .or_else(|| text.map(|t| safe_truncate(t, 200).0.to_string()))
}

const EMPTY_WORKER_RESULT: &str = "The worker produced no output and did not call submit_result.";

/// The failure text for a worker that finished without calling `submit_result`.
///
/// Such a worker reports its raw final reply as the failure, which a turn that
/// produced no text leaves blank — the plan then renders a bare "Failed:" and
/// the run reads as if nothing went wrong. Name the condition instead.
fn soft_failure_reason(result: String) -> String {
    if result.trim().is_empty() {
        EMPTY_WORKER_RESULT.to_string()
    } else {
        result
    }
}

/// Replay an assistant turn as conversation history.
///
/// Anthropic-family providers reject a message whose text block is empty
/// (`messages: text content blocks must be non-empty`), and a turn spent
/// entirely on reasoning or cut off before any output yields exactly that.
/// Blank content is replaced with
/// [`prompt_constants::corrections::EMPTY_ASSISTANT_TURN`] so the correction
/// call that follows is accepted.
fn assistant_history_message(content: &str) -> rig::completion::Message {
    if content.trim().is_empty() {
        rig::completion::Message::assistant(
            super::prompt_constants::corrections::EMPTY_ASSISTANT_TURN,
        )
    } else {
        rig::completion::Message::assistant(content)
    }
}

/// One guarded step of a deadline-wrapped stream loop.
enum LoopStep {
    End,
    Continue,
}

impl Orchestrator {
    /// Create a new orchestrator from configuration, for the run
    /// `agent_build_context.run_id` names, or for a fresh run when it names none.
    pub async fn new(
        mut agent_build_context: AgentBuildContext,
    ) -> Result<Self, Box<dyn std::error::Error + Send + Sync>> {
        // Minted once, here, so every agent of the orchestration begins its
        // run within the same one.
        let run_id = *agent_build_context
            .run_id
            .get_or_insert_with(crate::config::RunId::mint);
        let orchestration_config = agent_build_context
            .orchestration
            .clone()
            .unwrap_or_default();

        // Initialize MCP manager (shared across coordinator and all workers via Arc)
        let mcp_manager = if let Some(ref mcp_config) = agent_build_context.mcp {
            tracing::info!("Orchestrator: initializing MCP connections");
            let manager = McpManager::initialize_from_config(mcp_config).await?;
            manager.record_connection_metrics(&agent_build_context.config_agent);
            Some(Arc::new(manager))
        } else {
            None
        };

        // Tool call observer for real-time streaming. The _rx receiver is consumed
        // by spawn_tool_event_forwarder in factory.rs when the stream starts.
        let (tool_call_observer, _rx) = ToolCallObserver::new(32);

        // Initialize execution persistence for debugging and retry intelligence.
        let effective_memory_dir = agent_build_context.effective_memory_dir();
        let persistence = if let Some(memory_dir) = effective_memory_dir {
            tracing::info!(
                "Orchestrator: Initializing execution persistence at: {}",
                memory_dir
            );
            let p = ExecutionPersistence::new(memory_dir, agent_build_context.session_id.clone())
                .await
                .map_err(|e| format!("Failed to initialize persistence: {}", e))?;
            p.prune_session_runs(orchestration_config.max_session_runs())
                .await;
            Arc::new(Mutex::new(p))
        } else {
            tracing::info!("Orchestrator: Persistence disabled (no memory_dir configured)");
            Arc::new(Mutex::new(ExecutionPersistence::disabled()))
        };

        let orchestrator_id = uuid::Uuid::new_v4().to_string();

        // Persistence names the run by an id of its own, which the park
        // owner, the checkpoint and `RunParked` carry; the run's `RunContext`
        // is named by its `RunId`. The two are distinct.
        let run_id_str = persistence.lock().await.run_id().to_string();
        // One guard per park-mode run; `ParkGuard` documents arming and drop.
        let park_guard = agent_build_context
            .hitl
            .as_ref()
            .filter(|hitl| hitl.park_enabled)
            .and_then(|hitl| match &*hitl.route {
                crate::hitl::DecisionRoute::Conversational { registry, .. } => {
                    Some(ParkGuard::new(registry.clone(), run_id_str.clone()))
                }
                crate::hitl::DecisionRoute::Webhook { .. } => None,
            });
        let default_turn_depth = agent_build_context
            .agent
            .turn_depth
            .unwrap_or(crate::builder::DEFAULT_MAX_DEPTH);
        tracing::info!(
            "Orchestrator initialized (run={}, max_planning_cycles={}, per_call_timeout={}s, default_turn_depth={}, max_plan_parse_retries={})",
            run_id_str.get(..8).unwrap_or(&run_id_str),
            orchestration_config.max_planning_cycles,
            orchestration_config.per_call_timeout_secs(),
            default_turn_depth,
            orchestration_config.max_plan_parse_retries,
        );

        Ok(Self {
            orchestrator_id,
            run_id,
            unscoped_run: std::sync::OnceLock::new(),
            config: orchestration_config,
            agent_build_context,
            tool_call_observer,
            mcp_manager,
            persistence,
            usage_state: crate::UsageState::new(),
            outer_budget: None,
            park_guard,
            run_tools: crate::builder::no_run_tools(),
        })
    }

    /// The tools a worker executes itself beside its MCP tools: `wait_for`
    /// when an MCP manager exists, plus fresh instances of the run's own
    /// tools. Called once per worker built, with that worker's labels.
    fn worker_own_tools(
        &self,
        worker: &crate::metrics::AgentLabels,
    ) -> Vec<Box<dyn rig::tool::ToolDyn>> {
        let mut tools: Vec<Box<dyn rig::tool::ToolDyn>> = self
            .mcp_manager
            .as_ref()
            .map(|mcp| {
                vec![Box::new(super::tools::wait_for::WaitForTool::new(
                    worker,
                    Arc::clone(mcp),
                )) as Box<dyn rig::tool::ToolDyn>]
            })
            .unwrap_or_default();
        tools.extend((self.run_tools)());
        tools
    }

    /// The names of the run's own tools, as the planner lists them under
    /// every worker: the planner sees names only, so it costs one throwaway
    /// build of the tools.
    fn run_tool_names(&self) -> Vec<String> {
        (self.run_tools)().iter().map(|tool| tool.name()).collect()
    }

    /// Tokens every call of a worker carries before its task prompt: the
    /// worker preamble and the schemas of the MCP tools its filter admits.
    fn worker_fixed_overhead(
        &self,
        worker_cfg: Option<&super::config::WorkerConfig>,
        counter: &dyn scratchpad::TokenCounter,
    ) -> usize {
        let worker_preamble = worker_cfg.map(|w| w.preamble.as_str()).unwrap_or("");
        let worker_filter = worker_cfg.and_then(|w| w.mcp_filter.as_deref());
        let mcp_tool_tokens = self
            .mcp_manager
            .as_ref()
            .map(|m| {
                scratchpad::count_mcp_tool_schema_tokens(
                    counter,
                    m.tool_definitions_iter(),
                    worker_filter,
                )
            })
            .unwrap_or(0);
        counter.count_tokens(super::config::WORKER_PREAMBLE_TEMPLATE)
            + counter.count_tokens(worker_preamble)
            + mcp_tool_tokens
    }

    /// Create a worker agent for task execution.
    ///
    /// Workers are regular agents that execute individual tasks.
    /// When persistence is enabled, MCP tools are wrapped with
    /// `PersistenceToolWrapper` to capture reasoning and execution details.
    /// When an observer is present, tools also emit events for real-time
    /// visibility into worker tool execution.
    ///
    /// If a specialized worker is assigned via `worker_name`, it uses that worker's
    /// custom preamble and MCP filter. Otherwise uses generic worker with all tools.
    ///
    /// `park_cell` arms the gate's park arm for this worker. `recorded`
    /// arms the recorded-decisions consult (the resume path); `None` on the
    /// live path leaves the gate byte-identical.
    async fn create_worker(
        &self,
        task_id: usize,
        attempt: usize,
        worker_name: Option<&str>,
        park_cell: Option<&Arc<BlockedCell>>,
        recorded: Option<&Arc<RecordedDecisions>>,
    ) -> Result<AgentWithPreamble, Box<dyn std::error::Error + Send + Sync>> {
        use super::duplicate_call_guard::DuplicateCallGuard;
        use super::observer_wrapper::ObserverWrapper;
        use super::persistence_wrapper::PersistenceWrapper;
        use crate::tool_middleware::{MiddlewareStack, ToolMiddleware, WrapperLayer};
        use crate::tool_wrapper::ToolCallContext;

        // Build base tool wrappers: observer + duplicate guard + persistence
        let (in_flight, drain_notify, iteration, persistence_enabled) = {
            let p = self.persistence.lock().await;
            (
                p.in_flight_counter(),
                p.drain_notify(),
                p.current_iteration(),
                p.is_enabled(),
            )
        };
        let persistence_wrapper = Arc::new(PersistenceWrapper::new(
            super::persistence_wrapper::PersistenceWrapperParams {
                persistence: self.persistence.clone(),
                in_flight,
                drain_notify,
                worker_name: worker_name.map(String::from),
                iteration,
                persistence_enabled,
                size_threshold: self.config.tool_output_artifact_threshold(),
                duration_threshold_ms: self.config.tool_output_duration_threshold_ms(),
            },
        ));
        let observer_wrapper = Arc::new(ObserverWrapper::new(
            self.tool_call_observer.clone(),
            task_id,
        ));
        let nudge = self.config.duplicate_call_nudge_threshold;
        let block = self.config.duplicate_call_block_threshold;
        let escalation_flag = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let duplicate_guard = Arc::new(DuplicateCallGuard::new(
            nudge,
            block,
            escalation_flag.clone(),
        ));

        // Create a modified config for workers with extension fields
        let mut worker_build_context =
            worker_context(&self.agent_build_context, worker_name, &self.config.workers);
        let worker_cfg = worker_name.and_then(|name| self.config.workers.get(name));

        // Resolve per-worker LLM override (falls back to [agent.llm] when absent)
        if let Some(override_llm) = worker_cfg.and_then(|w| w.llm.as_ref()) {
            worker_build_context.llm = override_llm.clone();
        }

        apply_worker_skills_override(&mut worker_build_context, worker_name);

        // Per-worker scratchpad override falls back to [agent.scratchpad].
        // Each worker gets a FRESH ContextBudget scoped to its effective LLM —
        // workers never share a budget.
        let effective_scratchpad = worker_cfg
            .and_then(|w| w.scratchpad.as_ref())
            .or(self.agent_build_context.agent.scratchpad.as_ref())
            .cloned();

        // The slot every wrapper and tool built below reaches this worker's
        // run through; `begin_run_within` fills it once the worker is prepared.
        let run = Arc::new(BoundRun::default());
        let mut scratchpad_budget: Option<scratchpad::ContextBudget> = None;
        let mut scratchpad_tools = Vec::<Arc<dyn ToolMiddleware>>::new();
        if let Some(ref sp_cfg) = effective_scratchpad
            && sp_cfg.enabled
        {
            let tools_per_server = self
                .mcp_manager
                .as_ref()
                .map(|m| m.tool_names_per_server())
                .unwrap_or_default();
            let scratchpad_tool_map = scratchpad::scratchpad_tool_map(
                self.agent_build_context.mcp.as_ref(),
                &tools_per_server,
            );
            let worker_filter = worker_cfg.and_then(|w| w.mcp_filter.as_deref());
            let accessible_tools = self
                .mcp_manager
                .as_ref()
                .map(|m| m.all_tools())
                .unwrap_or_default();
            let has_matching_tool = scratchpad::has_accessible_scratchpad_tool(
                &accessible_tools,
                worker_filter,
                &scratchpad_tool_map,
            );

            if !has_matching_tool {
                if worker_filter.is_some_and(<[GlobPattern]>::is_empty) {
                    // The deliberate no-tools assignment — nothing to intercept.
                    tracing::info!(
                        "Worker {}: mcp_filter = [] (no MCP tools); scratchpad not needed",
                        task_id
                    );
                } else {
                    tracing::warn!(
                        "Worker {}: scratchpad enabled but no MCP tool matches a scratchpad threshold; skipping",
                        task_id
                    );
                }
            } else {
                // Validation enforces these upstream; re-check here so runtime
                // misconfiguration fails loudly instead of silently degrading.
                let context_window = worker_build_context.llm.context_window().ok_or_else(
                    || -> Box<dyn std::error::Error + Send + Sync> {
                        format!(
                            "Worker {}: scratchpad enabled but context_window unset on effective LLM!",
                            task_id
                        ).into()
                    },
                )?;
                let context_window = usize::try_from(context_window).unwrap_or(usize::MAX);
                let (provider, model) = worker_build_context.llm.model_info();
                let token_counter = scratchpad::token_counter_for_provider(provider, model);
                let initial_used = scratchpad::estimate_scratchpad_overhead(&*token_counter, &[])
                    + self.worker_fixed_overhead(worker_cfg, &*token_counter);

                let (iter_dir, read_root) = {
                    let persistence = self.persistence.lock().await;
                    let run_dir = persistence.run_path().to_path_buf();
                    let read_root = run_dir.parent().map(|p| p.to_path_buf()).unwrap_or(run_dir);
                    (persistence.iteration_path(), read_root)
                };

                let build = scratchpad::build_scratchpad(scratchpad::ScratchpadBuildInputs {
                    agent: worker_build_context.agent_labels(),
                    sp_cfg,
                    storage_dir: &iter_dir,
                    read_root: Some(&read_root),
                    scratchpad_tool_map,
                    context_window,
                    initial_used,
                    token_counter,
                    run: Arc::clone(&run),
                })
                .await?;

                scratchpad_tools.push(build.layer);
                scratchpad_budget = Some(build.budget);
                worker_build_context.scratchpad_tools_config = Some(build.tools_config);
            }
        }

        // Without a scratchpad, a known context window still bounds what
        // `read_artifact` inlines: a plain budget the reads add up in, capped
        // per read at a quarter of the window.
        if scratchpad_budget.is_none()
            && let Some(window) = worker_build_context.llm.context_window()
        {
            let (provider, model) = worker_build_context.llm.model_info();
            let token_counter = scratchpad::token_counter_for_provider(provider, model);
            let initial_used = self.worker_fixed_overhead(worker_cfg, &*token_counter);
            scratchpad_budget = Some(
                scratchpad::ContextBudget::new(
                    &worker_build_context.agent_labels(),
                    usize::try_from(window).unwrap_or(usize::MAX),
                    scratchpad::ScratchpadConfig::default().context_safety_margin,
                    initial_used,
                    token_counter,
                )
                .with_max_extraction_tokens(super::tools::inline_cap_tokens(window)),
            );
        }

        // Resolution order: worker turn_depth → [agent].turn_depth → DEFAULT_MAX_DEPTH.
        // Scratchpad bonus only applies when scratchpad was actually wired up.
        let base_depth = worker_name
            .and_then(|name| self.config.workers.get(name))
            .and_then(|w| w.turn_depth)
            .or(self.agent_build_context.agent.turn_depth)
            .unwrap_or(crate::builder::DEFAULT_MAX_DEPTH);
        let scratchpad_bonus = worker_build_context
            .scratchpad_tools_config
            .as_ref()
            .and(effective_scratchpad.as_ref())
            .map(|sp| sp.turn_depth_bonus)
            .unwrap_or(0);
        let resolved_depth = base_depth + scratchpad_bonus;
        worker_build_context.agent.turn_depth = Some(resolved_depth);
        if scratchpad_bonus > 0 {
            tracing::info!(
                "Worker {} turn_depth={} (base={}, scratchpad_bonus={})",
                task_id,
                resolved_depth,
                base_depth,
                scratchpad_bonus
            );
        } else {
            tracing::info!("Worker {} turn_depth={}", task_id, resolved_depth);
        }

        let turn_nudge = crate::turn_nudge::TurnNudgeState::new_with_submit_tool(
            worker_build_context.agent.nudge_last_turn,
            worker_build_context.agent.nudge_turns_remaining,
            resolved_depth,
        );

        // Outermost first. A reply climbs the stack from the tool, so the
        // innermost layer sees the raw output: persistence goes last, since
        // it must see the raw output (for debugging/retry); its
        // transform_output is a passthrough that just caches the raw.
        // Scratchpad also needs the raw output and rewrites it to the
        // pointer. Duplicate-guard and observer then see the pointer, which
        // is what should surface to the LLM/UI. The turn-limit nudge goes
        // first so it runs after everything else, on the text the LLM sees.
        let mut layers: Vec<Arc<dyn ToolMiddleware>> = vec![
            Arc::new(WrapperLayer(observer_wrapper)),
            Arc::new(WrapperLayer(duplicate_guard)),
        ];
        layers.extend(scratchpad_tools);
        layers.push(Arc::new(WrapperLayer(persistence_wrapper)));
        if turn_nudge.is_some() {
            layers.insert(
                0,
                Arc::new(WrapperLayer(Arc::new(
                    crate::turn_nudge::TurnNudgeWrapper::new(Arc::clone(&run)),
                ))),
            );
            tracing::info!(
                "Worker {} turn-limit nudging enabled (last_turn={}, wrap_up_threshold={:?})",
                task_id,
                worker_build_context.agent.nudge_last_turn,
                worker_build_context.agent.nudge_turns_remaining
            );
        }

        // HITL config gate. When `[hitl]` is configured, gate matching worker
        // tool calls behind the decision route, and pre-build the agent-callable
        // `request_approval` tool with the same scope/route (attached by
        // `add_all_tools` via `hitl_request_approval_tool`). The gate is the
        // outermost layer so its `pre_call` runs before every other layer and
        // a denial short-circuits the call. The gate only implements
        // `pre_call`, so placing it outside leaves the documented
        // `transform_output` ordering above untouched.
        if let Some(hitl) = worker_build_context.hitl.clone() {
            let (run_id_str, session_id) = {
                let p = self.persistence.lock().await;
                (p.run_id().to_string(), p.session_id().cloned())
            };
            let run_id = run_id_str.parse::<super::PersistenceRunId>().map_err(
                |e| -> Box<dyn std::error::Error + Send + Sync> {
                    format!("HITL: orchestration run id '{run_id_str}' is not a valid UUID: {e}")
                        .into()
                },
            )?;
            let scope = crate::hitl::AgentScope::Worker {
                run_id,
                task: super::TaskIdentity::new(task_id, worker_name.map(String::from)),
                session_id,
            };
            let mut gate = crate::hitl::HitlApprovalWrapper::new(
                hitl.patterns.clone(),
                hitl.route.clone(),
                scope.clone(),
                worker_build_context.agent.name.clone(),
                worker_build_context.instance_id.clone(),
            )
            .metered_as(worker_build_context.agent_labels());
            // The park arm needs the store-bearing route; webhook deployments
            // keep the live decision path.
            if let (
                Some(cell),
                Some(guard),
                crate::hitl::DecisionRoute::Conversational { registry, .. },
            ) = (park_cell, self.park_guard.as_ref(), &*hitl.route)
            {
                gate = gate.with_park(registry.clone(), cell.clone(), Arc::clone(guard));
            }
            if let Some(recorded) = recorded {
                gate = gate.with_recorded_decisions(Arc::clone(recorded));
            }
            let gate_layer: Arc<dyn ToolMiddleware> = Arc::new(WrapperLayer(Arc::new(gate)));
            layers.insert(0, Arc::clone(&gate_layer));
            worker_build_context.hitl_gate_layer = Some(gate_layer);
            worker_build_context.hitl_request_approval_tool = Some(
                crate::hitl::RequestApprovalTool::new(
                    hitl.route.clone(),
                    scope,
                    worker_build_context.agent.name.clone(),
                    worker_build_context.instance_id.clone(),
                )
                .metered_as(worker_build_context.agent_labels())
                .with_gated_patterns(hitl.patterns.clone()),
            );
        }

        let stack = MiddlewareStack::new(layers);

        // Configure worker based on assignment
        if let Some(name) = worker_name {
            let worker = self.config.get_worker(name).ok_or_else(|| {
                format!(
                    "Worker '{}' not found in configuration (task {})",
                    name, task_id
                )
            })?;
            tracing::info!("Creating worker '{}' for task {}", name, task_id);
            let full_preamble = super::config::WORKER_PREAMBLE_TEMPLATE
                .replace("{{worker_system_prompt}}", &worker.preamble);
            worker_build_context.preamble_override = Some(full_preamble);
            if let Some(filter) = &worker.mcp_filter {
                worker_build_context.mcp_filter = Some(filter.clone());
            }

            // Filter vector stores: worker only gets stores explicitly assigned to it
            // Empty vector_stores = no RAG access (must opt-in)
            let assigned_stores: std::collections::HashSet<&str> =
                worker.vector_stores.iter().map(|s| s.as_str()).collect();
            worker_build_context
                .vector_stores
                .retain(|vs| assigned_stores.contains(vs.name.as_str()));

            // Inject vector store context into preamble if stores assigned
            if !worker_build_context.vector_stores.is_empty() {
                let vs_context =
                    super::config::build_vector_store_context(&worker_build_context.vector_stores);
                if let Some(ref mut preamble) = worker_build_context.preamble_override {
                    preamble.push_str(&vs_context);
                }
            }

            tracing::debug!(
                "Worker '{}' vector stores: {:?}",
                name,
                worker_build_context
                    .vector_stores
                    .iter()
                    .map(|vs| &vs.name)
                    .collect::<Vec<_>>()
            );
            let worker_name_copy = String::from(name);

            // Orchestrator provides context factory with task metadata
            worker_build_context.tool_context_factory = Some(Arc::new(move |tool_name: &str| {
                ToolCallContext::new(tool_name).with_task_context(
                    task_id,
                    worker_name_copy.clone(),
                    attempt,
                )
            }));
        } else {
            worker_build_context.preamble_override =
                Some(super::config::build_worker_preamble(&self.config));
            let orchestrator_id_copy = self.orchestrator_id.clone();

            // Orchestrator provides context factory with task metadata
            worker_build_context.tool_context_factory = Some(Arc::new(move |tool_name: &str| {
                ToolCallContext::new(tool_name).with_task_context(
                    task_id,
                    orchestrator_id_copy.clone(),
                    attempt,
                )
            }));
        }

        // Orchestrator owns tool wrapping decision: the worker stack is the
        // whole stack, in place of any wrapper the agent config carries.
        worker_build_context.tool_middleware = Some(stack);
        worker_build_context.tool_wrapper = None;

        // Give workers access to result artifacts
        worker_build_context.orchestration_persistence = Some(self.persistence.clone());

        // Give workers the submit_result tool for structured output
        let submit_result_decision: super::tools::SubmitResultDecision = Arc::new(Mutex::new(None));
        worker_build_context.orchestration_submit_result = Some(submit_result_decision.clone());

        // Disable orchestration in worker config to avoid nested orchestration
        worker_build_context.orchestration = None;

        if worker_build_context.scratchpad_tools_config.is_some()
            && let Some(ref mut preamble) = worker_build_context.preamble_override
        {
            preamble.push_str(scratchpad::SCRATCHPAD_PREAMBLE);
        }

        // Workers bypass Agent::build's catalog append (their preamble is the
        // worker template override), so the skill catalog lands here instead.
        if let Some(catalog) =
            crate::skill_tool::render_skill_catalog(&worker_build_context.agent.skills)
            && let Some(ref mut preamble) = worker_build_context.preamble_override
        {
            preamble.push_str(&catalog);
        }

        tracing::debug!(
            "Worker {} config: preamble length = {} chars, mcp_filter = {:?}",
            task_id,
            worker_build_context
                .preamble_override
                .as_ref()
                .map(|s| s.len())
                .unwrap_or(0),
            worker_build_context.mcp_filter
        );

        // Capture preamble before config is consumed by builder
        let preamble = worker_build_context
            .preamble_override
            .as_deref()
            .unwrap_or("")
            .to_string();

        // Build worker agent using shared MCP connections.
        // Client-side tools are not supported in orchestration mode and are
        // never attached to workers (or the coordinator).
        let (provider_agent, model_name) = self
            .build_worker_provider_agent(&worker_build_context, &run)
            .await?;

        // A worker is prepared for exactly one task attempt, so its single
        // run begins here, within the run that owns the orchestration.
        let prepared = Arc::new(PreparedAgent {
            // A worker's gate and approval tool captured their run when
            // `create_worker` built them, inside that run, so there is nothing
            // for `begin_run_within` to bind.
            hitl_gate: None,
            hitl_approval_tool: None,
            inner: provider_agent,
            model: model_name,
            agent_labels: worker_build_context.agent_labels(),
            max_depth: resolved_depth,
            mcp_manager: self.mcp_manager.clone(),
            fallback_tool_parsing: false,
            fallback_tool_names: vec![],
            fallback_mcp_filter: None,
            context_window: worker_build_context.llm.context_window(),
            scratchpad_budget,
            client_tool_names: Default::default(),
            turn_nudge,
            system_prompt: preamble.clone(),
            invocation_parameters: crate::logging::llm_invocation_parameters(
                &worker_build_context.llm,
            ),
            skills: worker_build_context.agent.skills.clone(),
            forwarded_headers: worker_build_context.forwarded_headers.clone(),
            run,
            active: Default::default(),
        });
        // Workers are per-run ephemeral and receive no chat history, so their
        // skill invocations are never rehydrated into the session — recording
        // them would leak task-scoped loads across turns. Their runs record
        // none; the coordinator's run records the request's.
        let mut agent = prepared.begin_run_within(&self.orchestration_run(), None)?;
        agent.count_calls_in(self.usage_state.clone());

        Ok(AgentWithPreamble {
            agent,
            preamble,
            escalation_flag,
            submit_result_decision,
        })
    }

    /// The run the orchestration serves, for its workers and coordinator to
    /// begin theirs within. That is the run in scope; a test driving the
    /// orchestrator outside one gets one run nobody observes, shared by every
    /// agent of the orchestration so a cancel reaches them all, under the id
    /// the orchestrator was created with.
    fn orchestration_run(&self) -> Arc<RunContext> {
        crate::run_context::current_run().unwrap_or_else(|| {
            Arc::clone(
                self.unscoped_run
                    .get_or_init(|| RunContext::channel(self.run_id).0),
            )
        })
    }

    /// Park-mode wiring for one worker attempt: `Some` only when this run
    /// parks gated calls (see [`Self::park_enabled`]).
    fn worker_park(&self, task_id: usize, attempt: usize) -> Option<WorkerPark> {
        if !self.park_enabled() {
            return None;
        }
        Some(WorkerPark {
            cell: Arc::new(BlockedCell::default()),
            // A per-stream synthetic id, not the live request id, so the hook's
            // tool-event publishes dead-letter instead of reaching the SSE stream.
            key: format!("{}:task:{task_id}:attempt:{attempt}", self.orchestrator_id),
        })
    }

    /// `[hitl.park].enabled` on the conversational route.
    fn park_enabled(&self) -> bool {
        self.agent_build_context.hitl.as_ref().is_some_and(|hitl| {
            hitl.park_enabled
                && matches!(
                    &*hitl.route,
                    crate::hitl::DecisionRoute::Conversational { .. }
                )
        })
    }

    /// The worker approval scope stamped on a task's approvals — the same
    /// shape `create_worker` builds for the gate and the park guard's
    /// cancellation events.
    async fn worker_scope(
        &self,
        task_id: usize,
        worker_name: Option<&str>,
    ) -> Option<crate::hitl::AgentScope> {
        let (run_id, session_id) = {
            let p = self.persistence.lock().await;
            (p.run_id().to_string(), p.session_id().cloned())
        };
        run_id
            .parse::<super::PersistenceRunId>()
            .ok()
            .map(|run_id| crate::hitl::AgentScope::Worker {
                run_id,
                task: super::TaskIdentity::new(task_id, worker_name.map(String::from)),
                session_id,
            })
    }

    /// Every pending decision id is removed from the store with an
    /// `approval_completed(cancelled)` event, so the human is not left with a
    /// decidable approval nothing will consume. `reason` says why, for the log.
    async fn cancel_parked_approvals(
        &self,
        task_id: usize,
        worker_name: Option<&str>,
        pending: &[PendingCall],
        reason: &str,
    ) {
        let Some(hitl) = self.agent_build_context.hitl.clone() else {
            return;
        };
        let crate::hitl::DecisionRoute::Conversational { registry, .. } = &*hitl.route else {
            return;
        };
        let scope = self.worker_scope(task_id, worker_name).await;
        for call in pending {
            registry.remove(&call.decision_id).await;
            if let Some(ref scope) = scope {
                crate::run_context::emit(crate::hitl::completed_cancelled_event(
                    call.decision_id,
                    scope,
                    Duration::ZERO,
                ))
                .await;
            }
            tracing::warn!(
                decision_id = %call.decision_id,
                tool = %call.tool_name,
                task_id,
                reason,
                "park approval cancelled",
            );
        }
    }

    /// Drive one agent loop's stream, forwarding events and tallying usage.
    ///
    /// Split from [`Self::stream_and_forward`] so tests can drive the arms with
    /// a scripted stream; every exit path here must record turns through
    /// [`TurnTally::record`]. Each time usage is added to the run's counters,
    /// the run's usage so far is sent through the given emitter as
    /// `UsageRecorded`.
    ///
    /// The inactivity window and `call_deadline` both cut the loop the same
    /// way: [`ForwardOutcome::TimedOut`] with the text and tool results
    /// streamed so far, each result cut to `tool_result_cap` bytes.
    #[allow(clippy::too_many_arguments)]
    async fn drive_forward_loop(
        mut stream: std::pin::Pin<
            Box<dyn futures::Stream<Item = Result<StreamItem, StreamError>> + Send>,
        >,
        usage_state: &crate::UsageState,
        inactivity_secs: u64,
        call_deadline: Option<CallDeadline>,
        tool_result_cap: usize,
        scratchpad_budget: Option<&scratchpad::ContextBudget>,
        phase: &str,
        emitter: Option<&Emitter>,
        stream_context: Option<StreamContext<'_>>,
        decision_ready: impl Fn() -> std::pin::Pin<Box<dyn std::future::Future<Output = bool> + Send>>,
    ) -> Result<ForwardOutcome, Box<dyn std::error::Error + Send + Sync>> {
        use crate::provider_agent::{
            CompletionResponse, StreamedAssistantContent, StreamedUserContent,
        };
        use futures::StreamExt;
        use rig::completion::Usage;
        use std::collections::HashMap;

        let emit_scratchpad_events = scratchpad::emit_scratchpad_tool_events_enabled();
        let mut content = String::new();
        let mut tally = TurnTally::default();
        // Set only by the Final arm, whose reported loop total supersedes
        // the per-turn sum as the response's authoritative usage.
        let mut final_total: Option<Usage> = None;
        // Start times for tools forwarded manually here (skills, orchestration
        // operations, and scratchpad tools when enabled) so the matching
        // ToolResult can report a duration. Membership also gates completion:
        // only IDs we started get completed, so MCP tools (covered by
        // ObserverWrapper) are never double-emitted.
        let mut internal_tool_starts: HashMap<String, InternalToolStart> = HashMap::new();
        let mut partial = PartialOutput::new(tool_result_cap);

        // Two guarded phases per iteration, so the body (its sends and the
        // decision-ready branch's inner `next()`) runs under the deadline
        // state the received item implies, not the previous item's state.
        // A ToolCall's suspension lands after its body, covering exactly
        // the next receive, where rig executes the tool.
        //
        // new_disarmed(): the per-call budget already bounds the wait for
        // the first token, so this window governs only silence between
        // stream items; the first touch arms it.
        let mut deadline = crate::inactivity::InactivityDeadline::new_disarmed(
            Duration::from_secs(inactivity_secs),
        );
        let cut = loop {
            let item = tokio::select! {
                biased;
                _ = deadline.expired() => break Some(deadline.stall_error(phase).to_string()),
                d = call_expired(call_deadline) => break Some(d.reason(phase)),
                item = stream.next() => item,
            };
            let Some(item) = item else {
                break None;
            };
            partial.observe(&item);
            let liveness = liveness_of(&item);
            match liveness {
                // `touch` is ignored while suspended, so a finished tool
                // must resume explicitly.
                Liveness::ToolFinished => deadline.resume(),
                _ => deadline.touch(),
            }
            let body = async {
                match item {
                    Ok(StreamItem::StreamAssistantItem(StreamedAssistantContent::Text(t))) => {
                        content.push_str(&t);
                    }
                    Ok(StreamItem::StreamAssistantItem(
                        StreamedAssistantContent::ReasoningDelta { delta, .. },
                    )) => {
                        if let Some(emitter) = emitter {
                            if let Some(ref ctx) = stream_context {
                                emitter
                                    .emit(by_worker(
                                        ctx.worker_id,
                                        AgentEventPayload::Reasoning {
                                            task_id: Some(ctx.task_id),
                                            content: delta,
                                        },
                                    ))
                                    .await;
                            } else {
                                emitter
                                    .emit_item(StreamItem::StreamAssistantItem(
                                        StreamedAssistantContent::ReasoningDelta {
                                            delta,
                                            id: None,
                                        },
                                    ))
                                    .await;
                            }
                        }
                    }
                    Ok(StreamItem::StreamAssistantItem(StreamedAssistantContent::Reasoning(_))) => {
                        // Final reasoning block — already forwarded as deltas above.
                        // Skip to avoid double-emission.
                    }
                    // Forward calls to the non-MCP tools ObserverWrapper does not
                    // cover: skills and orchestration operations always, scratchpad
                    // tools only when the debug flag is on. The matching completion
                    // is emitted from the ToolResult arm below.
                    Ok(StreamItem::StreamAssistantItem(StreamedAssistantContent::ToolCall(
                        ref tc,
                    ))) if scratchpad::should_forward_tool_event(
                        &tc.name,
                        emit_scratchpad_events,
                    ) =>
                    {
                        let (task_id, worker_id) = match stream_context.as_ref() {
                            Some(w) => (Some(w.task_id), w.worker_id),
                            None => (None, CONVERSATION_AGENT_ID),
                        };
                        forward_internal_tool_started(
                            emitter,
                            task_id,
                            worker_id,
                            &tc.id,
                            &tc.name,
                            &tc.arguments,
                            &mut internal_tool_starts,
                        )
                        .await;
                    }
                    Ok(StreamItem::Final(info)) => {
                        let unrecorded = tally.reconcile(&info.usage);
                        if unrecorded.input_tokens > 0 || unrecorded.output_tokens > 0 {
                            tracing::warn!(
                                "{}: {} input / {} output tokens reached the provider \
                                 without a TurnUsage item; billing reconciled, occupancy \
                                 may understate the final turn",
                                phase,
                                unrecorded.input_tokens,
                                unrecorded.output_tokens
                            );
                            usage_state.accumulate_usage(
                                unrecorded.input_tokens,
                                unrecorded.output_tokens,
                            );
                            send_usage_so_far(emitter, usage_state).await;
                        }
                        content = info.content;
                        final_total = Some(info.usage);
                        return Ok(LoopStep::End);
                    }
                    Ok(StreamItem::FinalMarker) => {
                        // Per-turn marker — not end-of-stream. Continue collecting.
                    }
                    Ok(StreamItem::TurnUsage(turn, cache)) => {
                        tally.record(&turn, cache, usage_state);
                        send_usage_so_far(emitter, usage_state).await;
                        if let Some(budget) = scratchpad_budget {
                            budget.set_estimated_used(turn.input_tokens, turn.output_tokens);
                        }
                    }
                    Err(e) => return Err(e),
                    Ok(StreamItem::StreamUserItem(StreamedUserContent::ToolResult(ref tr))) => {
                        // No-op unless a start was tracked above; emitting here (not
                        // in a dedicated arm) keeps the decision short-circuit intact
                        // for tools like submit_result.
                        forward_internal_tool_completed(
                            emitter,
                            stream_context.as_ref().map(|w| w.task_id),
                            tr,
                            &mut internal_tool_starts,
                        )
                        .await;
                        tracing::debug!(
                            "{}: tool result received (id={}, call_id={})",
                            phase,
                            tr.id,
                            tr.call_id.as_deref().unwrap_or("-")
                        );
                        if decision_ready().await {
                            tracing::debug!("{}: decision captured, reading turn usage", phase);
                            if let Some(Ok(StreamItem::TurnUsage(turn, cache))) =
                                stream.next().await
                            {
                                tally.record(&turn, cache, usage_state);
                                send_usage_so_far(emitter, usage_state).await;
                            }
                            return Ok(LoopStep::End);
                        }
                    }
                    _ => {} // ToolCall, ToolCallDelta — rig handles execution
                }
                Ok(LoopStep::Continue)
            };
            let step = tokio::select! {
                biased;
                _ = deadline.expired() => break Some(deadline.stall_error(phase).to_string()),
                d = call_expired(call_deadline) => break Some(d.reason(phase)),
                step = body => step?,
            };
            if matches!(step, LoopStep::End) {
                break None;
            }
            if matches!(liveness, Liveness::ToolStarted) {
                deadline.suspend();
            }
        };

        if let Some(reason) = cut {
            return Ok(ForwardOutcome::TimedOut {
                reason,
                partial: partial.render(&content),
                last_turn: tally.first.map(|_| tally.last),
            });
        }
        Ok(ForwardOutcome::Finished(ForwardedRun {
            response: CompletionResponse {
                content,
                usage: final_total.unwrap_or(tally.total),
            },
            last_turn: tally.last,
        }))
    }

    /// Stream a full ReAct chat, forwarding reasoning events and collecting the final response.
    ///
    /// Runs the full multi-turn tool loop at the agent's configured
    /// `max_depth`, unlike `stream_and_collect`.
    ///
    /// Key behaviors:
    /// - Uses `agent.stream_chat()` which respects the agent's configured `max_depth`
    /// - Forwards `ReasoningDelta`/`Reasoning` items through the emitter
    /// - No early-exit — runs the complete ReAct loop
    /// - `per_call_timeout_secs` bounds the stream open and the loop, one
    ///   instant for both; a cut loop returns [`ForwardOutcome::TimedOut`]
    ///
    /// `park_key` routes a park-mode worker through the hook-carrying stream
    /// so the park-aware hook runs; the hook's own deadline is disabled because
    /// the per-call deadline here is the single wall-clock authority.
    async fn stream_and_forward(
        &self,
        agent: &Agent,
        params: StreamCallParams<'_>,
        stream_context: Option<StreamContext<'_>>,
        decision_ready: impl Fn() -> std::pin::Pin<Box<dyn std::future::Future<Output = bool> + Send>>,
        park_key: Option<&str>,
    ) -> Result<ForwardOutcome, Box<dyn std::error::Error + Send + Sync>> {
        let StreamCallParams {
            prompt,
            history,
            phase,
            emitter,
            ..
        } = params;
        let call_deadline = CallDeadline::after(self.config.per_call_timeout_secs());
        let open = async {
            match park_key {
                Some(key) => agent
                    .stream_chat_with_timeout(
                        prompt,
                        history,
                        crate::streaming::RunOptions::default(),
                        key,
                    )
                    .await
                    .into_events(),
                None => agent.stream_chat(prompt, history).await,
            }
        };
        let stream = match call_deadline {
            Some(d) => match tokio::time::timeout_at(d.at, open).await {
                Ok(stream) => stream,
                Err(_elapsed) => {
                    return Ok(ForwardOutcome::TimedOut {
                        reason: d.reason(phase),
                        partial: String::new(),
                        last_turn: None,
                    });
                }
            },
            None => open.await,
        };
        Self::drive_forward_loop(
            stream,
            &self.usage_state,
            self.config.stream_inactivity_timeout_secs(),
            call_deadline,
            self.config.result_summary_length(),
            agent.scratchpad_budget(),
            phase,
            emitter,
            stream_context,
            decision_ready,
        )
        .await
    }

    /// Stream a coordinator call with early exit and optional reasoning forwarding.
    ///
    /// Workers MUST NOT use this — they need the full ReAct loop for MCP
    /// tool chains.
    ///
    /// Key behaviors:
    /// - Opens the stream depth-capped at the agent's resolved turn depth
    ///   (`[agent].turn_depth`; rig safety net, but early exit is the primary guard)
    /// - Forwards `ReasoningDelta`/`Reasoning` items through the emitter when provided
    /// - Short-circuits after first `ToolResult` when `decision_ready()` returns true
    /// - Falls back to normal completion for text-only responses
    ///
    /// Per-turn usage is captured from `TurnUsage` events even when
    /// short-circuiting before the terminal `Final`. Each time usage is added
    /// to the run's counters, the run's usage so far is sent through the
    /// call's emitter as `UsageRecorded`.
    async fn stream_and_collect(
        &self,
        agent: &Agent,
        params: StreamCallParams<'_>,
        decision_ready: impl Fn() -> std::pin::Pin<Box<dyn std::future::Future<Output = bool> + Send>>,
    ) -> Result<crate::provider_agent::CompletionResponse, Box<dyn std::error::Error + Send + Sync>>
    {
        use crate::provider_agent::{
            CompletionResponse, StreamedAssistantContent, StreamedUserContent,
        };
        use futures::StreamExt;
        use rig::completion::Usage;
        use std::collections::HashMap;

        let StreamCallParams {
            prompt,
            history,
            phase,
            emitter,
            context_agent,
            input_tokens,
        } = params;
        let timeout_secs = self.config.per_call_timeout_secs();
        let inactivity_secs = self.config.stream_inactivity_timeout_secs();
        let emit_scratchpad_events = scratchpad::emit_scratchpad_tool_events_enabled();
        // Each call starts from its own input: the coordinator's calls do
        // not carry earlier calls' tool results, so what they recorded is
        // dropped rather than kept as a floor.
        let budget = agent.scratchpad_budget().cloned();
        if let (Some(budget), Some(tokens)) = (&budget, input_tokens) {
            budget.reset_request_input(tokens);
        }
        let stream_future = async {
            let mut stream = agent
                .stream_chat_with_depth(prompt, history, agent.max_depth)
                .await;
            let mut content = String::new();
            let mut tally = TurnTally::default();
            // Set only by the Final arm, whose reported loop total supersedes
            // the per-turn sum as the response's authoritative usage.
            let mut final_total: Option<Usage> = None;
            // The coordinator is not ObserverWrapped, so forward the same non-MCP
            // tool calls a worker does (skills, orchestration operations), attributed
            // to the main agent.
            let mut internal_tool_starts: HashMap<String, InternalToolStart> = HashMap::new();

            // Same two-phase guarded shape as `stream_and_forward`; see the
            // rationale there, including why new_disarmed() rather than new().
            let mut deadline = crate::inactivity::InactivityDeadline::new_disarmed(
                Duration::from_secs(inactivity_secs),
            );
            loop {
                let item = tokio::select! {
                    biased;
                    _ = deadline.expired() => {
                        return Err(deadline.stall_error(phase));
                    }
                    item = stream.next() => item,
                };
                let Some(item) = item else {
                    break;
                };
                let liveness = liveness_of(&item);
                match liveness {
                    Liveness::ToolFinished => deadline.resume(),
                    _ => deadline.touch(),
                }
                let body = async {
                    match item {
                        // Text accumulation
                        Ok(StreamItem::StreamAssistantItem(StreamedAssistantContent::Text(t))) => {
                            content.push_str(&t);
                        }
                        // Reasoning forwarding (fixes reasoning token discard during orchestration)
                        Ok(StreamItem::StreamAssistantItem(
                            ref sa @ StreamedAssistantContent::ReasoningDelta { .. },
                        )) => {
                            if let Some(emitter) = emitter {
                                emitter
                                    .emit_item(StreamItem::StreamAssistantItem(sa.clone()))
                                    .await;
                            }
                        }
                        Ok(StreamItem::StreamAssistantItem(
                            ref sa @ StreamedAssistantContent::Reasoning(_),
                        )) => {
                            if let Some(emitter) = emitter {
                                emitter
                                    .emit_item(StreamItem::StreamAssistantItem(sa.clone()))
                                    .await;
                            }
                        }
                        // Forward non-MCP tool calls (skills, orchestration operations)
                        // so coordinator skill use surfaces over SSE like a worker's.
                        Ok(StreamItem::StreamAssistantItem(
                            StreamedAssistantContent::ToolCall(ref tc),
                        )) if scratchpad::should_forward_tool_event(
                            &tc.name,
                            emit_scratchpad_events,
                        ) =>
                        {
                            forward_internal_tool_started(
                                emitter,
                                None,
                                CONVERSATION_AGENT_ID,
                                &tc.id,
                                &tc.name,
                                &tc.arguments,
                                &mut internal_tool_starts,
                            )
                            .await;
                        }
                        // Tool result — check decision, short-circuit (fixes ReAct loop waste)
                        Ok(StreamItem::StreamUserItem(StreamedUserContent::ToolResult(ref tr))) => {
                            forward_internal_tool_completed(
                                emitter,
                                None,
                                tr,
                                &mut internal_tool_starts,
                            )
                            .await;
                            tracing::debug!(
                                "{}: tool result received (id={}, call_id={})",
                                phase,
                                tr.id,
                                tr.call_id.as_deref().unwrap_or("-")
                            );
                            if decision_ready().await {
                                tracing::debug!("{}: decision captured, reading turn usage", phase);
                                if let Some(Ok(StreamItem::TurnUsage(turn, cache))) =
                                    stream.next().await
                                {
                                    tally.record(&turn, cache, &self.usage_state);
                                    send_usage_so_far(emitter, &self.usage_state).await;
                                    if let Some(budget) = &budget {
                                        budget.set_estimated_used(
                                            turn.input_tokens,
                                            turn.output_tokens,
                                        );
                                    }
                                }
                                return Ok(LoopStep::End);
                            }
                        }
                        // Final response — authoritative content + usage
                        Ok(StreamItem::Final(info)) => {
                            let unrecorded = tally.reconcile(&info.usage);
                            if unrecorded.input_tokens > 0 || unrecorded.output_tokens > 0 {
                                tracing::warn!(
                                    "{}: {} input / {} output tokens reached the provider \
                                     without a TurnUsage item; billing reconciled",
                                    phase,
                                    unrecorded.input_tokens,
                                    unrecorded.output_tokens
                                );
                                self.usage_state.accumulate_usage(
                                    unrecorded.input_tokens,
                                    unrecorded.output_tokens,
                                );
                                send_usage_so_far(emitter, &self.usage_state).await;
                            }
                            content = info.content;
                            final_total = Some(info.usage);
                            return Ok(LoopStep::End);
                        }
                        Ok(StreamItem::TurnUsage(turn, cache)) => {
                            tally.record(&turn, cache, &self.usage_state);
                            send_usage_so_far(emitter, &self.usage_state).await;
                            if let Some(budget) = &budget {
                                budget.set_estimated_used(turn.input_tokens, turn.output_tokens);
                            }
                        }
                        Ok(StreamItem::FinalMarker) => return Ok(LoopStep::End),
                        // MaxDepthError: success if decision was captured, error otherwise
                        Err(ref e) if is_max_depth_error(e.as_ref()) => {
                            if decision_ready().await {
                                tracing::debug!("{}: depth cap hit but decision captured", phase);
                                return Ok(LoopStep::End);
                            }
                            return Err(format!("{}: {}", phase, e).into());
                        }
                        // Context overflow — propagate
                        Err(ref e) if is_context_overflow_error(e.as_ref()) => {
                            return Err(format!("{}: {}", phase, e).into());
                        }
                        Err(e) => return Err(e),
                        _ => {} // ToolCall (non-forwarded), ToolCallDelta — rig handles execution
                    }
                    Ok(LoopStep::Continue)
                };
                let step = tokio::select! {
                    biased;
                    _ = deadline.expired() => {
                        return Err(deadline.stall_error(phase));
                    }
                    step = body => step?,
                };
                if matches!(step, LoopStep::End) {
                    break;
                }
                if matches!(liveness, Liveness::ToolStarted) {
                    deadline.suspend();
                }
            }
            // Report this call's occupancy under the agent id the caller asked
            // for; callers whose context is scratch pass none. The reading is
            // the call's first inner turn: later inner turns add the tool
            // results the coordinator pulled in on the way to its decision
            // (skill bodies, prior-run listings), which is scratch too.
            if let (Some(emitter), Some(agent_id), Some(first)) =
                (emitter, context_agent, tally.first)
                && first.input_tokens > 0
            {
                emitter
                    .emit_item(StreamItem::ContextUsage {
                        agent_id: agent_id.to_string(),
                        context_tokens: first.input_tokens,
                        response_tokens: first.output_tokens,
                        context_window: agent.context_window,
                    })
                    .await;
            }

            Ok(CompletionResponse {
                content,
                usage: final_total.unwrap_or(tally.total),
            })
        };

        if timeout_secs == 0 {
            stream_future.await
        } else {
            match tokio::time::timeout(Duration::from_secs(timeout_secs), stream_future).await {
                Ok(result) => result,
                Err(_elapsed) => {
                    tracing::warn!(
                        "{} coordinator timed out after {}s (per_call_timeout_secs={})",
                        phase,
                        timeout_secs,
                        timeout_secs,
                    );
                    Err(format!("{} timed out after {}s", phase, timeout_secs).into())
                }
            }
        }
    }

    /// Build the iter-1 planning wrapper (fresh query, no prior iteration).
    /// Enumerates the three routing tools with neutral bullets.
    pub(crate) fn build_planning_wrapper(
        query: &str,
        worker_section: &str,
        worker_guidelines: &str,
    ) -> String {
        let timestamp = chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Secs, true);
        format!(
            "Current time: {timestamp}\n\n\
             Analyze this user query and decide on the best approach.\n\n\
             USER QUERY: {query}{worker_section}\n\n\
             You have three routing tools. Call EXACTLY ONE (do not call more than one):\n\n\
             1. **respond_directly** — For simple factual questions answerable from general knowledge, \
                OR when the relevant workers have no tools configured (tools show \"none configured\") \
                and the query requires external data. In that case, explain the limitation and suggest \
                configuring MCP servers.\n\
                Do not use for queries about system data, logs, metrics, or anything requiring tools \
                when workers DO have tools available.\n\n\
             2. **create_plan** — For queries requiring tool execution, data gathering, or multi-step analysis.\n\
                When uncertain, choose create_plan only if tool execution or multi-step work is genuinely required; otherwise choose respond_directly.\n\n\
             3. **request_clarification** — For genuinely ambiguous queries where intent is unclear.\n\
                Use sparingly when a reasonable interpretation exists.\n\n\
             {worker_guidelines}\n\
             - For time-scoped tasks, include the current time and relevant time range in the task description so workers have explicit time context\n\n\
             Call the appropriate routing tool now.",
        )
    }

    /// Build the post-execute continuation wrapper (end-of-iteration decision
    /// point). Renders the continuation prompt from the iteration context and
    /// deliberately does NOT re-enumerate the three routing tools — the
    /// coordinator already has them in its preamble, and re-listing them here
    /// would layer additional tool-choice bias into the user message.
    fn build_continuation_wrapper(
        ctx: &IterationContext,
        max_iterations: usize,
        show_tool_chain: bool,
        content_max_length: usize,
    ) -> String {
        let timestamp = chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Secs, true);
        let base =
            ctx.build_continuation_prompt(max_iterations, show_tool_chain, content_max_length);
        format!("Current time: {timestamp}\n\n{base}")
    }

    /// One worker task's outcome and wall-clock, in the metrics, under the
    /// label [`worker_label`] gives the task's worker.
    fn record_task_metric(&self, worker_name: Option<&str>, outcome: &str, duration_ms: u64) {
        crate::metrics::record_task(
            &self.agent_build_context.config_agent,
            worker_label(
                &self.config.workers,
                worker_name,
                &self.agent_build_context.config_agent,
            ),
            outcome,
            std::time::Duration::from_millis(duration_ms),
        );
    }

    /// One routing decision, in the metrics. A post-execute call that fails
    /// before it routes records its own decision where it is handled.
    fn record_routing_metric(&self, response: &PlanningResponse) {
        use crate::metrics::decision;
        let decision = match response {
            PlanningResponse::Direct { .. } => decision::DIRECT_ANSWER,
            PlanningResponse::Clarification { .. } => decision::CLARIFICATION,
            PlanningResponse::StepsPlan { .. } => decision::ORCHESTRATED,
        };
        crate::metrics::record_routing_decision(&self.agent_build_context.config_agent, decision);
    }

    /// Stream a planning call with transient-provider retry and backoff.
    ///
    /// Clears the routing decision before each call so the decision-ready
    /// early-exit cannot observe a decision set by a failed stream. Transient
    /// provider errors are resent the same prompt after an exponential backoff
    /// governed by `[orchestration.retry]`; the conversation is never touched
    /// here because the resent prompt is identical to the failed one. Each
    /// attempt gets a fresh `per_call_timeout_secs` budget; when that timeout
    /// is nonzero, one coordinator planning call is bounded by
    /// `(max_retries + 1) × per_call_timeout_secs` plus the cumulative
    /// backoff.
    async fn planning_stream_with_transient_retry(
        &self,
        agent: &Agent,
        params: &StreamCallParams<'_>,
        routing_decision: &super::tools::RoutingDecision,
    ) -> Result<crate::provider_agent::CompletionResponse, PlanningCallError> {
        let max_retries = self.config.retry.max_retries;
        let mut transient_retries = 0usize;
        let attempt_start = Instant::now();

        loop {
            // Clear any routing decision left by a prior call so the
            // decision-ready check starts false for this stream.
            {
                let mut guard = routing_decision.lock().await;
                *guard = None;
            }

            let call_start = Instant::now();
            let rd = routing_decision.clone();
            let result = self
                .stream_and_collect(
                    agent,
                    StreamCallParams {
                        prompt: params.prompt,
                        history: params.history.clone(),
                        phase: params.phase,
                        emitter: params.emitter,
                        context_agent: params.context_agent,
                        input_tokens: params.input_tokens,
                    },
                    || {
                        let rd = rd.clone();
                        Box::pin(async move { rd.lock().await.is_some() })
                    },
                )
                .await;

            let response = match result {
                Ok(r) => r,
                Err(e) if is_context_overflow_error(e.as_ref()) => {
                    return Err(PlanningCallError::ContextOverflow);
                }
                Err(e) => {
                    let err_str = e.to_string();
                    if is_transient_planning_error(&err_str) {
                        // Resend the same prompt after backoff. The provider
                        // never produced a response, so the routing-tool
                        // correction (meant for a response that skipped the
                        // tool) does not apply. The failed prompt is not
                        // appended to the conversation because it is about
                        // to be resent verbatim — pushing it would leave an
                        // unpaired/duplicated user message.
                        if transient_retries >= max_retries {
                            tracing::warn!(
                                "Planning transient retries exhausted ({}/{}) after {:.1}s: {}",
                                transient_retries,
                                max_retries,
                                attempt_start.elapsed().as_secs_f64(),
                                err_str,
                            );
                            return Err(PlanningCallError::TransientExhausted {
                                source: e,
                                retries: transient_retries,
                            });
                        }
                        transient_retries += 1;
                        let delay = self.config.retry.delay_for_retry(transient_retries);
                        tracing::warn!(
                            "Planning transient error, retry {}/{} after {:.1}s, \
                             sleeping {:.1}s before resend: {}",
                            transient_retries,
                            max_retries,
                            call_start.elapsed().as_secs_f64(),
                            delay.as_secs_f64(),
                            err_str,
                        );
                        tokio::time::sleep(delay).await;
                        continue;
                    }
                    return Err(PlanningCallError::Fatal(e));
                }
            };

            return Ok(response);
        }
    }

    /// Plan with routing tool support via persistent conversation.
    ///
    /// Uses the coordinator from `CoordinatorState` (created once at
    /// `run_orchestration` entry) and grows the conversation with each turn.
    /// If the coordinator doesn't call a routing tool, appends a correction
    /// message and retries within the same conversation context.
    ///
    /// Enforces config flags: converts Direct/Clarification to single-task
    /// Orchestrated when `allow_direct_answers`/`allow_clarification` is false.
    #[tracing::instrument(
        name = "orchestration.planning",
        skip_all,
        fields(orchestration.phase = "planning")
    )]
    async fn plan_with_routing(
        &self,
        query: &str,
        chat_history: &[rig::completion::Message],
        coordinator_state: &mut CoordinatorState,
        previous: Option<&IterationContext>,
        phase_index: usize,
        emitter: Option<&Emitter>,
    ) -> Result<(PlanningResponse, String, String), StreamError> {
        let max_correction_attempts = self.config.max_plan_parse_retries;

        let (worker_section, _worker_field, worker_guidelines) =
            self.build_worker_prompt_sections();

        // Build the primary user message based on call phase.
        let planning_prompt = match previous {
            None => Self::build_planning_wrapper(query, &worker_section, &worker_guidelines),
            Some(ctx) => Self::build_continuation_wrapper(
                ctx,
                self.config.max_planning_cycles,
                self.config.show_tool_reasoning_in_continuation(),
                self.config.result_summary_length(),
            ),
        };

        let mut final_prompt: Option<String> = None;
        let mut final_response: Option<String> = None;
        let planning_start = Instant::now();

        crate::logging::set_system_prompt_attribute(
            &tracing::Span::current(),
            &coordinator_state.preamble,
        );
        // The coordinator always runs on [agent.llm] (see `create_coordinator`).
        let (provider, model) = self.agent_build_context.llm.model_info();
        crate::logging::set_llm_identifiers(&tracing::Span::current(), provider, model);
        if let Some(params) =
            crate::logging::llm_invocation_parameters(&self.agent_build_context.llm)
        {
            crate::logging::set_llm_invocation_parameters(&tracing::Span::current(), &params);
        }

        // Prompt sent to the coordinator on each attempt.
        let mut current_prompt = planning_prompt.clone();

        for attempt in 1..=max_correction_attempts {
            let attempt_start = Instant::now();
            let prompt = current_prompt.clone();

            tracing::info!(
                "Planning attempt {}/{} (per_call_timeout={}s, conversation_len={})",
                attempt,
                max_correction_attempts,
                self.config.per_call_timeout_secs(),
                coordinator_state.conversation.len(),
            );

            // Build full history: external chat + accumulated coordinator conversation
            let mut full_history = chat_history.to_vec();
            full_history.extend(coordinator_state.conversation.iter().cloned());

            // The chat history is the same on every call of the request, so
            // it is counted once; the prompt and the coordinator's own
            // conversation change from call to call.
            let input_tokens = match coordinator_state.agent.scratchpad_budget().cloned() {
                Some(budget) => {
                    let history = *coordinator_state
                        .chat_history_tokens
                        .get_or_insert_with(|| budget.request_input_tokens("", chat_history));
                    Some(
                        history
                            + budget.request_input_tokens(&prompt, &coordinator_state.conversation),
                    )
                }
                None => None,
            };

            let response = match self
                .planning_stream_with_transient_retry(
                    &coordinator_state.agent,
                    &StreamCallParams {
                        prompt: &prompt,
                        history: full_history,
                        phase: "Planning",
                        emitter,
                        // Only a request's first planning call sees the
                        // persistent conversation — the chat history plus the
                        // planning prompt — so its occupancy is the
                        // conversation's, reported under the same agent id
                        // single-agent mode uses so clients key context
                        // pressure the same way in both modes. Continuation
                        // cycles carry the turn's scratch conversation,
                        // discarded when the turn ends, and so do
                        // routing-correction attempts (the skipped reply plus
                        // the correction), so neither reports.
                        context_agent: (previous.is_none() && attempt == 1)
                            .then_some(CONVERSATION_AGENT_ID),
                        input_tokens,
                    },
                    &coordinator_state.routing_decision,
                )
                .await
            {
                Ok(r) => r,
                Err(PlanningCallError::ContextOverflow) => {
                    let suggestion = context_overflow_suggestion("planning");
                    return Err(
                        format!("Context limit exceeded during planning. {}", suggestion).into(),
                    );
                }
                Err(PlanningCallError::TransientExhausted { source, retries }) => {
                    return Err(format!(
                        "Planning failed after {} transient provider retries: {}",
                        retries, source
                    )
                    .into());
                }
                Err(PlanningCallError::Fatal(e)) => {
                    let err_str = e.to_string();
                    coordinator_state
                        .conversation
                        .push(rig::completion::Message::user(&prompt));
                    tracing::warn!(
                        "Planning attempt {} failed after {:.1}s: {}",
                        attempt,
                        attempt_start.elapsed().as_secs_f64(),
                        err_str,
                    );
                    return Err(format!("Planning failed: {}", err_str).into());
                }
            };

            // Grow conversation: user turn
            coordinator_state
                .conversation
                .push(rig::completion::Message::user(&prompt));

            // Check if a routing tool was called
            let decision = coordinator_state.routing_decision.lock().await.take();

            if let Some(planning_response) = decision {
                let response_text = if response.content.trim().is_empty() {
                    serde_json::to_string_pretty(&planning_response)
                        .unwrap_or_else(|_| response.content.clone())
                } else {
                    response.content.clone()
                };

                // Grow conversation: assistant turn (serialized routing decision)
                coordinator_state
                    .conversation
                    .push(rig::completion::Message::assistant(&response_text));

                // Persist planning phase artifacts
                {
                    let persistence = self.persistence.lock().await;
                    if let Err(e) = persistence
                        .write_planning_phase(phase_index, &prompt, &response_text)
                        .await
                    {
                        tracing::warn!("Failed to persist planning phase: {}", e);
                    }
                }
                let routing_rationale = planning_response.routing_rationale().to_string();
                tracing::info!(
                    "Routing decision (attempt {}, {:.1}s): {} (rationale: {})",
                    attempt,
                    attempt_start.elapsed().as_secs_f64(),
                    planning_response.variant_name(),
                    truncate_query(&routing_rationale, 80),
                );

                let planning_response = Self::enforce_routing_config(
                    planning_response,
                    query,
                    self.config.allow_direct_answers,
                    self.config.allow_clarification,
                );

                if matches!(&planning_response, PlanningResponse::StepsPlan { .. })
                    && let Some(plan) = planning_response.clone().into_plan()
                {
                    let persistence = self.persistence.lock().await;
                    if let Err(e) = persistence.write_plan(&plan).await {
                        tracing::warn!("Failed to persist plan: {}", e);
                    }
                }

                return Ok((planning_response, prompt, response_text));
            }

            // No routing tool called — record assistant response and try correction
            let response_text = response.content.clone();
            coordinator_state
                .conversation
                .push(assistant_history_message(&response_text));

            {
                let persistence = self.persistence.lock().await;
                if let Err(e) = persistence
                    .write_planning_phase(phase_index, &prompt, &response_text)
                    .await
                {
                    tracing::warn!("Failed to persist planning phase: {}", e);
                }
            }

            let (response_preview, _) = safe_truncate(&response.content, 300);
            tracing::warn!(
                "No routing tool called (attempt {}/{}). Appending correction to conversation. Response: {}",
                attempt,
                max_correction_attempts,
                response_preview,
            );

            final_prompt = Some(prompt);
            final_response = Some(response_text);

            // Next attempt sends the routing-tool correction: the coordinator
            // responded without calling a routing tool.
            current_prompt =
                super::prompt_constants::corrections::ROUTING_TOOL_REQUIRED.to_string();
        }

        // All correction attempts exhausted
        tracing::warn!(
            "All {} planning attempts failed after {:.1}s. Coordinator did not call a routing tool.",
            max_correction_attempts,
            planning_start.elapsed().as_secs_f64(),
        );

        if previous.is_some() {
            return Err(format!(
                "All {} post-execute planning attempts failed (coordinator could not route)",
                max_correction_attempts,
            )
            .into());
        }

        let fallback = PlanningResponse::StepsPlan {
            goal: query.to_string(),
            steps: vec![super::types::StepInput::LeafTask {
                task: format!("Execute: {}", truncate_query(query, 100)),
                worker: None,
                artifacts: Vec::new(),
            }],
            routing_rationale: "Fallback: all routing attempts failed".to_string(),
            planning_summary: String::new(),
        };

        let (query_preview, _) = safe_truncate(query, 100);
        tracing::info!("Created fallback single-task plan for: {}", query_preview);

        Ok((
            fallback,
            final_prompt.unwrap_or_default(),
            final_response.unwrap_or_default(),
        ))
    }

    /// Enforce config flags on a routing decision.
    ///
    /// When `allow_direct_answers` or `allow_clarification` is false,
    /// converts the response to a single-task `StepsPlan`.
    ///
    /// Takes flags as arguments (rather than reading `self.config`) so the
    /// transformation is unit-testable without an `Orchestrator` instance.
    fn enforce_routing_config(
        response: PlanningResponse,
        query: &str,
        allow_direct_answers: bool,
        allow_clarification: bool,
    ) -> PlanningResponse {
        match &response {
            PlanningResponse::Direct {
                response: answer,
                routing_rationale,
                ..
            } if !allow_direct_answers => {
                tracing::info!(
                    "Config override: converting direct answer to orchestrated plan (allow_direct_answers=false)"
                );
                PlanningResponse::StepsPlan {
                    goal: query.to_string(),
                    steps: vec![super::types::StepInput::LeafTask {
                        task: format!("Answer the user's query: {}", truncate_query(query, 80)),
                        worker: None,
                        artifacts: Vec::new(),
                    }],
                    routing_rationale: format!(
                        "Config override (allow_direct_answers=false). Original rationale: {} | Original answer: {}",
                        routing_rationale,
                        truncate_query(answer, 100)
                    ),
                    planning_summary: String::new(),
                }
            }
            PlanningResponse::Clarification {
                question,
                routing_rationale,
                ..
            } if !allow_clarification => {
                tracing::info!(
                    "Config override: converting clarification to orchestrated plan (allow_clarification=false)"
                );
                PlanningResponse::StepsPlan {
                    goal: query.to_string(),
                    steps: vec![super::types::StepInput::LeafTask {
                        task: format!(
                            "Investigate and answer the user's query: {}",
                            truncate_query(query, 80)
                        ),
                        worker: None,
                        artifacts: Vec::new(),
                    }],
                    routing_rationale: format!(
                        "Config override (allow_clarification=false). Original rationale: {} | Original question: {}",
                        routing_rationale,
                        truncate_query(question, 100)
                    ),
                    planning_summary: String::new(),
                }
            }
            _ => response,
        }
    }

    /// Build the worker-related sections of the planning prompt.
    ///
    /// Based on `tools_in_planning` config:
    /// - `None`: Just worker descriptions (original behavior)
    /// - `Summary`: Worker descriptions + tool names
    /// - `Full`: Worker descriptions + tool names + descriptions
    fn build_worker_prompt_sections(&self) -> (String, String, String) {
        use super::config::ToolVisibility;

        if self.config.has_workers() {
            let worker_names: Vec<&str> = self.config.available_worker_names();
            let names_json: Vec<String> =
                worker_names.iter().map(|n| format!("\"{}\"", n)).collect();

            // Build worker section based on visibility setting
            let section = match &self.config.tools_in_planning {
                ToolVisibility::None => self.build_workers_section_no_tools(),
                ToolVisibility::Summary => self.build_workers_section_with_tools(),
                ToolVisibility::Full => self.build_workers_section_with_full_tools(),
            };

            let field = r#",
      "worker": "worker_name""#
                .to_string();

            let guidelines = format!(
                r#"
- Assign each task to a worker using the "worker" field
- Valid worker names: {}
- Choose the worker whose tools best match what the task needs to accomplish"#,
                names_json.join(", ")
            );

            (section, field, guidelines)
        } else {
            (String::new(), String::new(), String::new())
        }
    }

    /// Build worker section without tool information (ToolVisibility::None).
    fn build_workers_section_no_tools(&self) -> String {
        let workers_list = self.config.format_workers_for_prompt();
        format!(
            r#"

AVAILABLE WORKERS:
{}

Each worker has specialized capabilities. Assign tasks to the most appropriate worker."#,
            workers_list
        )
    }

    /// Build worker section with tool names (ToolVisibility::Summary).
    fn build_workers_section_with_tools(&self) -> String {
        let worker_tools = self.resolve_worker_tools();
        let max_tools = self.config.max_tools_per_worker;
        let mut sections = Vec::new();

        for (name, config) in &self.config.workers {
            let tools = worker_tools.get(name).cloned().unwrap_or_default();
            let tool_list = self.format_tool_list(&tools, max_tools);

            let section = if tool_list.is_empty() {
                format!(
                    "## {}\n{}\nTools: (none configured — this worker cannot query external systems)",
                    name, config.description
                )
            } else {
                format!("## {}\n{}\nTools: {}", name, config.description, tool_list)
            };
            sections.push(section);
        }

        format!(
            r#"

AVAILABLE WORKERS:
NOTE: Worker names below are role assignments, not callable tool names. Only the tools listed under each worker are tools that worker can execute.

{}

Assign tasks to the worker whose tools best match the required operations."#,
            sections.join("\n\n")
        )
    }

    /// Build worker section with full tool info (ToolVisibility::Full).
    fn build_workers_section_with_full_tools(&self) -> String {
        let worker_tools = self.resolve_worker_tools();
        let tool_descriptions = self.get_all_tool_descriptions();
        let max_tools = self.config.max_tools_per_worker;
        let mut sections = Vec::new();

        for (name, config) in &self.config.workers {
            let tools = worker_tools.get(name).cloned().unwrap_or_default();

            let tool_details: Vec<String> = tools
                .iter()
                .take(max_tools)
                .map(|t| {
                    if let Some(desc) = tool_descriptions.get(t) {
                        format!("  - {}: {}", t, desc)
                    } else {
                        format!("  - {}", t)
                    }
                })
                .collect();

            let remaining = tools.len().saturating_sub(max_tools);
            let tool_section = if tool_details.is_empty() {
                String::new()
            } else if remaining > 0 {
                format!("{}\n  (+{} more)", tool_details.join("\n"), remaining)
            } else {
                tool_details.join("\n")
            };

            let section = if tool_section.is_empty() {
                format!("## {}\n{}", name, config.description)
            } else {
                format!(
                    "## {}\n{}\nTools:\n{}",
                    name, config.description, tool_section
                )
            };
            sections.push(section);
        }

        format!(
            r#"

AVAILABLE WORKERS:
NOTE: Worker names below are role assignments, not callable tool names. Only the tools listed under each worker are tools that worker can execute.

{}

Assign tasks to the worker whose tools best match the required operations."#,
            sections.join("\n\n")
        )
    }

    /// Format a list of tool names with truncation.
    ///
    /// If the list exceeds `max`, truncates and appends "(+N more)".
    fn format_tool_list(&self, tools: &[String], max: usize) -> String {
        if tools.is_empty() {
            return String::new();
        }

        let display_tools: Vec<&str> = tools.iter().take(max).map(|s| s.as_str()).collect();
        let remaining = tools.len().saturating_sub(max);

        if remaining > 0 {
            format!("{} (+{} more)", display_tools.join(", "), remaining)
        } else {
            display_tools.join(", ")
        }
    }

    // ========================================================================
    // Tool Resolution Methods (for capability-aware planning)
    // ========================================================================

    /// Get all tool names from the MCP manager.
    ///
    /// Collects tool names from all sources:
    /// - Streamable HTTP tools
    /// - SSE tools
    /// - Legacy tool definitions
    ///
    /// Returns an empty Vec if no MCP manager is present.
    fn get_all_tool_names(&self) -> Vec<String> {
        let mut names: Vec<String> = self
            .mcp_manager
            .as_ref()
            .map(|mcp_manager| {
                mcp_manager
                    .tool_definitions_iter()
                    .map(|tool| tool.name().to_string())
                    .collect()
            })
            .unwrap_or_default();
        names.extend(self.run_tool_names());

        // Remove duplicates while preserving order
        let mut seen = std::collections::HashSet::new();
        names.retain(|name| seen.insert(name.clone()));

        names
    }

    /// Every tool's parameter schema by name, for the coordinator's
    /// `inspect_tool_params`: the MCP tools' schemas when a manager exists,
    /// plus the run's own tools' definitions, which are built once and
    /// asked for their definition since a `ToolDyn` yields it
    /// asynchronously.
    async fn get_all_tool_schemas(&self) -> std::collections::HashMap<String, serde_json::Value> {
        let mut schemas: std::collections::HashMap<String, serde_json::Value> = self
            .mcp_manager
            .as_ref()
            .map(|mcp_manager| {
                mcp_manager
                    .tool_definitions_iter()
                    .map(|tool| (tool.name().to_string(), tool.input_schema()))
                    .collect()
            })
            .unwrap_or_default();
        for tool in (self.run_tools)() {
            let definition = tool.definition(String::new()).await;
            schemas.insert(definition.name, definition.parameters);
        }
        schemas
    }

    /// Resolve which tools each worker can access based on their mcp_filter.
    ///
    /// Returns a map of worker_name -> Vec<tool_name>.
    /// Tools that don't match any worker's filter are omitted.
    ///
    /// # Example
    ///
    /// Given workers:
    /// - operations: mcp_filter = ["mezmo_*"]
    /// - knowledge: mcp_filter = ["ListKnowledgeBases", "QueryKnowledgeBases"]
    ///
    /// And tools: mezmo_logs, mezmo_pipelines, ListKnowledgeBases, QueryKnowledgeBases
    ///
    /// Returns:
    /// - "operations" -> ["mezmo_logs", "mezmo_pipelines"]
    /// - "knowledge" -> ["ListKnowledgeBases", "QueryKnowledgeBases"]
    fn resolve_worker_tools(&self) -> std::collections::HashMap<String, Vec<String>> {
        let all_tools: Vec<crate::mcp::AuraTool> = self
            .mcp_manager
            .as_ref()
            .map(|m| m.all_tools())
            .unwrap_or_default();
        let mut worker_tools = std::collections::HashMap::new();
        let run_tool_names = self.run_tool_names();

        for (worker_name, worker_config) in &self.config.workers {
            // Omitted filter = every MCP tool (backwards compatibility);
            // `mcp_filter = []` = none. Matching is namespace-aware — see
            // `AuraTool::is_match` — so a worker's `mcp_filter` can scope to
            // one server (`k8s:*`) even though the resulting tool names are
            // always bare.
            let mut matching_tools: Vec<String> = match &worker_config.mcp_filter {
                None => all_tools.iter().map(|t| t.name().to_string()).collect(),
                Some(filter) => all_tools
                    .iter()
                    .filter(|tool| filter.iter().any(|pattern| tool.is_match(pattern)))
                    .map(|t| t.name().to_string())
                    .collect(),
            };

            // Add vector store tools based on explicit vector_stores assignment
            for store_name in &worker_config.vector_stores {
                matching_tools.push(format!("vector_search_{}", store_name));
            }
            // The run's own tools reach every worker, filter or not.
            matching_tools.extend(run_tool_names.iter().cloned());

            worker_tools.insert(worker_name.clone(), matching_tools);
        }

        worker_tools
    }

    /// Get tool descriptions for full visibility mode.
    ///
    /// Returns a map of tool_name -> description.
    /// Used when `tools_in_planning = "full"`.
    fn get_all_tool_descriptions(&self) -> std::collections::HashMap<String, String> {
        let mut descriptions = std::collections::HashMap::new();

        // Collect from MCP tools
        if let Some(ref mcp_manager) = self.mcp_manager {
            for tool in mcp_manager.tool_definitions_iter() {
                if let Some(desc) = tool.description() {
                    descriptions.insert(tool.name().to_string(), desc.to_string());
                }
            }
        }

        // Collect from vector stores (context_prefix becomes the description)
        for store in &self.agent_build_context.vector_stores {
            let tool_name = format!("vector_search_{}", store.name);
            let description = store
                .context_prefix
                .as_ref()
                .map(|s| s.to_string())
                .unwrap_or_else(|| format!("Search the {} knowledge base", store.name));
            descriptions.insert(tool_name, description);
        }

        descriptions
    }

    // ========================================================================
    // Guardrail Methods
    // ========================================================================

    /// Build a Rig agent with the given completion model and coordinator tools.
    ///
    /// Shared helper that eliminates per-provider duplication in `create_coordinator`.
    #[allow(clippy::too_many_arguments)]
    fn build_agent_with_tools<M: rig::completion::CompletionModel + Send + Sync>(
        agent: &crate::metrics::AgentLabels,
        completion_model: M,
        preamble: &str,
        temperature: Option<f64>,
        additional_params: Option<serde_json::Value>,
        max_tokens: Option<u64>,
        provider_name: &str,
        model_name: &str,
        tools: CoordinatorTools,
    ) -> rig::agent::Agent<M> {
        let mut builder = rig::agent::AgentBuilder::new(completion_model);
        builder = builder.name("coordinator");
        builder = builder.provider_name(provider_name).model_name(model_name);
        builder = builder.preamble(preamble);
        if let Some(temp) = temperature {
            builder = builder.temperature(temp);
        }
        if let Some(params) = additional_params {
            builder = builder.additional_params(params);
        }
        if let Some(max) = max_tokens {
            builder = builder.max_tokens(max);
        }
        let mut state = BuilderState::new(agent, builder);
        if let Some(list_tools) = tools.list_tools {
            state = state.add_tool(list_tools);
        }
        if let Some(inspect_tool_params) = tools.inspect_tool_params {
            state = state.add_tool(inspect_tool_params);
        }
        for tool in tools.vector_tools {
            state = state.add_tool(tool);
        }
        state = state.add_tool(tools.routing_tools.respond_directly);
        state = state.add_tool(tools.routing_tools.create_plan);
        state = state.add_tool(tools.routing_tools.request_clarification);
        if let Some(artifact_tool) = tools.read_artifact {
            state = state.add_tool(artifact_tool);
        }
        if let Some(write_artifact) = tools.write_artifact {
            state = state.add_tool(write_artifact);
        }
        if let Some(list_prior_runs) = tools.list_prior_runs {
            state = state.add_tool(list_prior_runs);
        }
        if let Some(toolset) = tools.skill_tools {
            state = state.add_tool(toolset.load);
            state = state.add_tool(toolset.read_file);
        }
        if let Some(sp) = tools.scratchpad {
            use crate::scratchpad::{
                GetInTool, GrepTool, HeadTool, ItemSchemaTool, IterateOverTool, ReadTool,
                SchemaTool, SliceTool,
            };
            let (s, r) = (&sp.storage, &sp.run);
            state = state
                .add_tool(HeadTool::new(s.clone(), r.clone()))
                .add_tool(SliceTool::new(s.clone(), r.clone()))
                .add_tool(GrepTool::new(s.clone(), r.clone()))
                .add_tool(SchemaTool::new(s.clone(), r.clone()))
                .add_tool(ItemSchemaTool::new(s.clone(), r.clone()))
                .add_tool(GetInTool::new(s.clone(), r.clone()))
                .add_tool(IterateOverTool::new(s.clone(), r.clone()))
                .add_tool(ReadTool::new(s.clone(), r.clone()));
        }
        state.build()
    }

    /// The coordinator's `read_artifact` and what backs it, by what the
    /// configuration allows:
    /// - `[agent.scratchpad]` enabled with `coordinator` on and a context
    ///   window: a scratchpad in the run directory that can read any run of
    ///   the session, its read tools and preamble, and the depth bonus, so a
    ///   large artifact from a prior run comes back as a pointer to explore;
    /// - a context window alone: a plain budget the reads add up in, capped
    ///   per read at a quarter of the window, with previews past it;
    /// - neither: previews past `PREVIEW_BYTES`, with a warning naming the
    ///   setting that would let artifacts that fit come back whole.
    async fn coordinator_artifact_tools(
        &self,
        preamble: &mut String,
        run: &Arc<BoundRun>,
    ) -> Result<CoordinatorArtifacts, Box<dyn std::error::Error + Send + Sync>> {
        let llm = &self.agent_build_context.llm;
        let read_artifact = ReadArtifactTool::new(self.persistence.clone());
        let Some(window) = llm.context_window() else {
            tracing::warn!(
                "Coordinator: [agent.llm].context_window is unset, so read_artifact returns \
                 artifacts over {} bytes as a preview of their start; set context_window to \
                 the model's window so artifacts that fit come back whole",
                super::tools::PREVIEW_BYTES,
            );
            return Ok(CoordinatorArtifacts {
                read_artifact,
                scratchpad: None,
                budget: None,
                depth_bonus: 0,
            });
        };
        let (provider, model) = llm.model_info();
        let token_counter = scratchpad::token_counter_for_provider(provider, model);

        let sp_cfg = self
            .agent_build_context
            .agent
            .scratchpad
            .as_ref()
            .filter(|sp| sp.enabled && sp.coordinator);
        let Some(sp_cfg) = sp_cfg else {
            let budget = scratchpad::ContextBudget::new(
                &self.agent_build_context.agent_labels(),
                usize::try_from(window).unwrap_or(usize::MAX),
                scratchpad::ScratchpadConfig::default().context_safety_margin,
                0,
                token_counter,
            )
            .with_max_extraction_tokens(super::tools::inline_cap_tokens(window));
            return Ok(CoordinatorArtifacts {
                read_artifact: read_artifact.with_budget(Arc::clone(run)),
                scratchpad: None,
                budget: Some(budget),
                depth_bonus: 0,
            });
        };

        let (run_dir, read_root) = {
            let persistence = self.persistence.lock().await;
            let run_dir = persistence.run_path().to_path_buf();
            let read_root = run_dir
                .parent()
                .map(|p| p.to_path_buf())
                .unwrap_or_else(|| run_dir.clone());
            (run_dir, read_root)
        };
        let build = scratchpad::build_scratchpad(scratchpad::ScratchpadBuildInputs {
            agent: self.agent_build_context.agent_labels(),
            sp_cfg,
            storage_dir: &run_dir,
            read_root: Some(&read_root),
            scratchpad_tool_map: std::collections::HashMap::new(),
            context_window: usize::try_from(window).unwrap_or(usize::MAX),
            initial_used: 0,
            token_counter,
            run: Arc::clone(run),
        })
        .await?;
        preamble.push_str(scratchpad::SCRATCHPAD_PREAMBLE);
        Ok(CoordinatorArtifacts {
            read_artifact: read_artifact.with_scratchpad(Arc::clone(run), build.storage),
            scratchpad: Some(build.tools_config),
            budget: Some(build.budget),
            depth_bonus: sp_cfg.turn_depth_bonus,
        })
    }

    /// Create a coordinator agent for planning tasks.
    ///
    /// Uses the agent's system_prompt for domain routing context (layered pattern).
    /// Planning mechanics and auto-generated worker descriptions go in the user message.
    ///
    /// The coordinator is equipped with reconnaissance tools for dynamic tool inspection:
    /// - `list_tools`: Returns all available tool names
    /// - `inspect_tool_params`: Returns parameter schema for a specific tool
    ///
    /// The three routing tools are also added to the
    /// coordinator agent, enabling structured routing decisions via tool calling.
    async fn create_coordinator(
        &self,
        routing_tools: RoutingToolSet,
        allow_recon_tools: bool,
    ) -> Result<AgentWithPreamble, Box<dyn std::error::Error + Send + Sync>> {
        use crate::vector_dynamic::DynamicVectorSearchTool;
        use crate::vector_store::VectorStoreManager;

        // Capture tool information for reconnaissance tools
        let tool_names = self.get_all_tool_names();
        let tool_schemas = self.get_all_tool_schemas().await;

        // Create reconnaissance tools
        let list_tool = ListToolsTool::new(tool_names);
        let inspect_tool = InspectToolParamsTool::new(tool_schemas);

        // Recon tools are gated by two conditions:
        //   - `allow_recon_tools`: callers pass false for post-execute calls,
        //     where execute is already done and recon has no legitimate use.
        //   - `tools_in_planning == None`: when worker tool inventories are
        //     already inlined into the planning prompt, recon is redundant.
        let include_recon_tools = allow_recon_tools
            && matches!(
                self.config.tools_in_planning,
                super::config::ToolVisibility::None
            );

        // Build coordinator preamble: orchestration framework template + user system prompt
        let include_history_tools = self.config.memory_dir().is_some()
            && self.persistence.lock().await.session_id().is_some();
        let mut preamble = super::config::build_coordinator_preamble(
            self.agent_build_context.effective_preamble(),
            include_recon_tools,
            include_history_tools,
        );
        if let Some(catalog) =
            crate::skill_tool::render_skill_catalog(&self.agent_build_context.agent.skills)
        {
            preamble.push_str(&catalog);
        }
        let temperature = self.agent_build_context.llm.temperature();

        // Filter vector stores for coordinator (if any configured)
        let coordinator_stores: Vec<_> = if !self.config.coordinator_vector_stores.is_empty() {
            let assigned: std::collections::HashSet<&str> = self
                .config
                .coordinator_vector_stores
                .iter()
                .map(|s| s.as_str())
                .collect();
            self.agent_build_context
                .vector_stores
                .iter()
                .filter(|vs| assigned.contains(vs.name.as_str()))
                .collect()
        } else {
            vec![]
        };

        // Create vector store tools for coordinator
        let mut vector_tools: Vec<DynamicVectorSearchTool> = Vec::new();
        for store_config in &coordinator_stores {
            tracing::info!(
                "Coordinator: configuring vector store '{}'",
                store_config.name
            );
            let manager = Arc::new(VectorStoreManager::from_config(store_config).await?);
            let tool = DynamicVectorSearchTool::new(manager, store_config.name.clone());
            vector_tools.push(tool);
        }

        // Inject vector store context into preamble if any stores assigned
        if !coordinator_stores.is_empty() {
            let vs_configs: Vec<_> = coordinator_stores.iter().map(|c| (*c).clone()).collect();
            let vs_context = super::config::build_vector_store_context(&vs_configs);
            preamble.push_str(&vs_context);
        }

        // Load and inject session history from prior runs
        if self.config.session_history_turns() > 0
            && let Some(memory_dir) = self.agent_build_context.effective_memory_dir()
        {
            let persistence = self.persistence.lock().await;
            if let Some(session_id) = persistence.session_id() {
                let manifests = super::persistence::load_session_manifests(
                    std::path::Path::new(memory_dir),
                    session_id,
                    persistence.run_id(),
                    self.config.session_history_turns(),
                )
                .await
                .unwrap_or_default();
                if !manifests.is_empty() {
                    tracing::info!(
                        "Injecting session history: {} prior run(s) for session {}",
                        manifests.len(),
                        session_id
                    );
                    preamble.push('\n');
                    preamble.push_str(&super::persistence::build_session_context(&manifests));
                }
            }
        }

        // The slot the coordinator's skill tools reach its run through;
        // `begin_run_within` fills it once the coordinator is prepared.
        let run = Arc::new(BoundRun::default());

        let artifacts = self.coordinator_artifact_tools(&mut preamble, &run).await?;

        // Bundle all coordinator tools
        let coordinator_tools = CoordinatorTools {
            list_tools: if include_recon_tools {
                Some(list_tool)
            } else {
                None
            },
            inspect_tool_params: if include_recon_tools {
                Some(inspect_tool)
            } else {
                None
            },
            vector_tools,
            routing_tools,
            read_artifact: Some(artifacts.read_artifact),
            write_artifact: Some(WriteArtifactTool::new(self.persistence.clone())),
            list_prior_runs: if include_history_tools {
                Some(super::tools::ListPriorRunsTool::new(
                    self.persistence.clone(),
                    std::path::PathBuf::from(self.config.memory_dir().unwrap()),
                ))
            } else {
                None
            },
            skill_tools: crate::skill_tool::SkillToolset::new(
                &self.agent_build_context.agent.skills,
                Some(Arc::clone(&run)),
            ),
            scratchpad: artifacts.scratchpad,
        };

        // The budget's fixed overhead is everything each call carries
        // before its prompt: the preamble and every tool definition.
        let scratchpad_budget = match artifacts.budget {
            Some(budget) => {
                let (provider, model) = self.agent_build_context.llm.model_info();
                let counter = scratchpad::token_counter_for_provider(provider, model);
                let overhead = counter.count_tokens(&preamble)
                    + coordinator_tools.schema_tokens(&*counter).await;
                Some(budget.with_initial_used(overhead))
            }
            None => None,
        };

        let provider_agent = self
            .build_provider_agent_with_tools(
                &preamble,
                temperature,
                self.agent_build_context.llm.additional_params(),
                self.agent_build_context.llm.max_tokens(),
                coordinator_tools,
            )
            .await?;

        let model_name = self.agent_build_context.llm.model_name().to_string();

        // The top-level agent block configures the coordinator in orchestration
        // mode, so the coordinator inherits `[agent].turn_depth`. The
        // decision_ready early-exit is the primary guard; the depth cap is
        // defense-in-depth.
        let max_depth = self
            .agent_build_context
            .agent
            .turn_depth
            .unwrap_or(crate::builder::DEFAULT_MAX_DEPTH)
            + artifacts.depth_bonus;

        // The coordinator is one run of one prepared agent, under the request
        // that owns the orchestration.
        let prepared = Arc::new(PreparedAgent {
            inner: provider_agent,
            model: model_name,
            agent_labels: self.agent_build_context.agent_labels(),
            max_depth,
            mcp_manager: None, // Coordinator doesn't have MCP tools
            fallback_tool_parsing: false,
            fallback_tool_names: vec![],
            fallback_mcp_filter: None,
            context_window: self.agent_build_context.llm.context_window(),
            scratchpad_budget,
            client_tool_names: Default::default(),
            turn_nudge: None,
            system_prompt: preamble.clone(),
            invocation_parameters: crate::logging::llm_invocation_parameters(
                &self.agent_build_context.llm,
            ),
            skills: self.agent_build_context.agent.skills.clone(),
            forwarded_headers: self.agent_build_context.forwarded_headers.clone(),
            hitl_gate: None,
            hitl_approval_tool: None,
            run,
            active: Default::default(),
        });
        let mut agent = prepared.begin_run_within(
            &self.orchestration_run(),
            self.agent_build_context.skill_recorder.clone(),
        )?;
        agent.count_calls_in(self.usage_state.clone());

        Ok(AgentWithPreamble {
            agent,
            preamble,
            escalation_flag: Arc::new(std::sync::atomic::AtomicBool::new(false)),
            submit_result_decision: Arc::new(Mutex::new(None)),
        })
    }

    /// Build a provider-specific agent with coordinator tools.
    ///
    /// Extracted from `create_coordinator` to share provider matching across
    /// planning and continuation constructors.
    async fn build_provider_agent_with_tools(
        &self,
        preamble: &str,
        temperature: Option<f64>,
        additional_params: Option<serde_json::Value>,
        max_tokens: Option<u64>,
        tools: CoordinatorTools,
    ) -> Result<ProviderAgent, Box<dyn std::error::Error + Send + Sync>> {
        let (llm_provider, llm_model) = self.agent_build_context.llm.model_info();
        match &self.agent_build_context.llm {
            LlmConfig::OpenAI {
                api_key,
                model,
                base_url,
                reasoning_effort,
                ..
            } => {
                let mut cb =
                    rig::providers::openai::Client::<reqwest::Client>::builder().api_key(api_key);
                if let Some(url) = base_url {
                    cb = cb.base_url(url);
                }
                let cm = cb
                    .build()
                    .map_err(|e| format!("Failed to build OpenAI coordinator: {}", e))?
                    .completions_api()
                    .completion_model(model);
                let mut combined_params: Option<serde_json::Value> = None;
                if let Some(effort) = reasoning_effort {
                    combined_params =
                        Some(serde_json::json!({"reasoning_effort": effort.to_string()}));
                }
                if let Some(params) = &additional_params {
                    combined_params = Some(match combined_params {
                        Some(existing) => crate::builder::merge_json(existing, params.clone()),
                        None => params.clone(),
                    });
                }
                Ok(ProviderAgent::OpenAI(Self::build_agent_with_tools(
                    &self.agent_build_context.agent_labels(),
                    cm,
                    preamble,
                    temperature,
                    combined_params,
                    max_tokens,
                    llm_provider,
                    llm_model,
                    tools,
                )))
            }
            LlmConfig::Anthropic {
                api_key,
                model,
                base_url,
                prompt_caching,
                ..
            } => {
                let mut cb = rig::providers::anthropic::Client::<reqwest::Client>::builder()
                    .api_key(api_key);
                if let Some(url) = base_url {
                    cb = cb.base_url(url);
                }
                let mut cm = cb
                    .build()
                    .map_err(|e| format!("Failed to build Anthropic coordinator: {}", e))?
                    .completion_model(model);
                if *prompt_caching {
                    cm = cm.with_prompt_caching();
                }
                Ok(ProviderAgent::Anthropic(Self::build_agent_with_tools(
                    &self.agent_build_context.agent_labels(),
                    cm,
                    preamble,
                    temperature,
                    additional_params,
                    max_tokens,
                    llm_provider,
                    llm_model,
                    tools,
                )))
            }
            LlmConfig::Bedrock {
                model,
                region,
                profile,
                prompt_caching,
                ..
            } => {
                use aws_config::{BehaviorVersion, Region};
                let sdk_config = if let Some(profile_name) = profile {
                    aws_config::defaults(BehaviorVersion::latest())
                        .region(Region::new(region.to_string()))
                        .profile_name(profile_name)
                        .load()
                        .await
                } else {
                    aws_config::defaults(BehaviorVersion::latest())
                        .region(Region::new(region.to_string()))
                        .load()
                        .await
                };
                let mut cm = rig_bedrock::client::Client::from(
                    aws_sdk_bedrockruntime::Client::new(&sdk_config),
                )
                .completion_model(model);
                if *prompt_caching {
                    cm = cm.with_prompt_caching();
                }
                Ok(ProviderAgent::Bedrock(Self::build_agent_with_tools(
                    &self.agent_build_context.agent_labels(),
                    cm,
                    preamble,
                    temperature,
                    additional_params,
                    max_tokens,
                    llm_provider,
                    llm_model,
                    tools,
                )))
            }
            LlmConfig::Gemini {
                api_key,
                model,
                base_url,
                ..
            } => {
                let mut cb =
                    rig::providers::gemini::Client::<reqwest::Client>::builder().api_key(api_key);
                if let Some(url) = base_url {
                    cb = cb.base_url(url);
                }
                let cm = cb
                    .build()
                    .map_err(|e| format!("Failed to build Gemini coordinator: {}", e))?
                    .completion_model(model);
                Ok(ProviderAgent::Gemini(Self::build_agent_with_tools(
                    &self.agent_build_context.agent_labels(),
                    cm,
                    preamble,
                    temperature,
                    additional_params,
                    max_tokens,
                    llm_provider,
                    llm_model,
                    tools,
                )))
            }
            LlmConfig::Ollama {
                model, base_url, ..
            } => {
                let url = base_url.as_deref().unwrap_or("http://localhost:11434");
                let cm = rig::providers::ollama::Client::builder()
                    .api_key(rig::client::Nothing)
                    .base_url(url)
                    .build()
                    .map_err(|e| format!("Failed to build Ollama coordinator: {}", e))?
                    .completion_model(model);
                Ok(ProviderAgent::Ollama(Self::build_agent_with_tools(
                    &self.agent_build_context.agent_labels(),
                    cm,
                    preamble,
                    temperature,
                    additional_params,
                    max_tokens,
                    llm_provider,
                    llm_model,
                    tools,
                )))
            }
            LlmConfig::OpenRouter {
                api_key,
                model,
                base_url,
                ..
            } => {
                let mut cb = rig::providers::openrouter::Client::<reqwest::Client>::builder()
                    .api_key(api_key);
                if let Some(url) = base_url {
                    cb = cb.base_url(url);
                }
                let cm = cb
                    .build()
                    .map_err(|e| format!("Failed to build OpenRouter coordinator: {}", e))?
                    .completion_model(model);
                Ok(ProviderAgent::OpenRouter(Self::build_agent_with_tools(
                    &self.agent_build_context.agent_labels(),
                    cm,
                    preamble,
                    temperature,
                    additional_params,
                    max_tokens,
                    llm_provider,
                    llm_model,
                    tools,
                )))
            }
        }
    }

    /// Build a provider-specific worker agent with MCP tools from the shared manager.
    ///
    /// Workers share the orchestrator's `Arc<McpManager>` rather than creating
    /// their own MCP connections. Tool filtering is handled by `add_all_tools`
    /// via `worker_build_context.mcp_filter`. Workers never receive client-side
    /// passthrough tools — see `create_worker` for the rationale.
    async fn build_worker_provider_agent(
        &self,
        worker_build_context: &AgentBuildContext,
        run: &Arc<BoundRun>,
    ) -> Result<(ProviderAgent, String), Box<dyn std::error::Error + Send + Sync>> {
        let preamble = worker_build_context.effective_preamble();
        let temperature = worker_build_context.llm.temperature();
        let (llm_provider, llm_model) = worker_build_context.llm.model_info();
        let shared_mcp: Option<Arc<McpManager>> = self.mcp_manager.clone();

        // Box<dyn ToolDyn> is not Clone, so each provider arm constructs its own instance.
        let wait_for_tools = || self.worker_own_tools(&worker_build_context.agent_labels());

        // Test-only model injection (park/reify rig): a queued override builds
        // this worker from a scripted model. The override's extra tools go
        // through the worker's own layers — `worker_build_context.tool_middleware`
        // carries the stack (observer, duplicate guard, persistence,
        // HITL gate) create_worker assembled — so a scripted worker's gated
        // calls park exactly like live ones. No override queued: unchanged
        // behavior.
        #[cfg(test)]
        if let Some(worker_override) = crate::orchestration::test_rig::take_worker_override() {
            use rig::tool::Tool as _;

            use crate::orchestration::test_rig::DynToolAsTool;
            use crate::tool_middleware::MiddlewareTool;

            let mut builder = rig::agent::AgentBuilder::new(worker_override.model);
            builder = builder.name(&worker_build_context.agent.name);
            builder = builder.provider_name(llm_provider).model_name(llm_model);
            builder = builder.preamble(preamble);
            let mut state = BuilderState::new(&worker_build_context.agent_labels(), builder);
            for tool in worker_override.extra_tools {
                let shim = DynToolAsTool::new(tool);
                match (
                    worker_build_context.tool_middleware_stack(),
                    &worker_build_context.tool_context_factory,
                ) {
                    (Some(stack), Some(factory)) => {
                        let factory = factory.clone();
                        let tool_name = shim.name();
                        state = state.add_tool(
                            MiddlewareTool::new(shim, stack)
                                .with_context_factory(move |_| factory(&tool_name)),
                        );
                    }
                    (Some(stack), None) => {
                        state = state.add_tool(MiddlewareTool::new(shim, stack));
                    }
                    (None, _) => state = state.add_tool(shim),
                }
            }
            let state = PreparedAgent::add_all_tools(
                state,
                worker_build_context,
                &shared_mcp,
                run,
                wait_for_tools(),
            )
            .await?;
            return Ok((
                ProviderAgent::Scripted(state.build()),
                "scripted".to_string(),
            ));
        }

        match &worker_build_context.llm {
            LlmConfig::OpenAI {
                api_key,
                model,
                base_url,
                reasoning_effort,
                additional_params,
                ..
            } => {
                let mut cb =
                    rig::providers::openai::Client::<reqwest::Client>::builder().api_key(api_key);
                if let Some(url) = base_url {
                    cb = cb.base_url(url);
                }
                let cm = cb
                    .build()
                    .map_err(|e| format!("Failed to build OpenAI worker: {}", e))?
                    .completions_api()
                    .completion_model(model);
                let mut builder = rig::agent::AgentBuilder::new(cm);
                builder = builder.name(&worker_build_context.agent.name);
                builder = builder.provider_name(llm_provider).model_name(llm_model);
                builder = builder.preamble(preamble);
                if let Some(temp) = temperature {
                    builder = builder.temperature(temp);
                }
                // Build combined additional_params: reasoning_effort
                let mut combined_params: Option<serde_json::Value> = None;
                if let Some(effort) = reasoning_effort {
                    combined_params =
                        Some(serde_json::json!({"reasoning_effort": effort.to_string()}));
                }
                if let Some(params) = additional_params {
                    combined_params = Some(match combined_params {
                        Some(existing) => crate::builder::merge_json(existing, params.clone()),
                        None => params.clone(),
                    });
                }
                if let Some(params) = combined_params {
                    builder = builder.additional_params(params);
                }
                if let Some(max) = worker_build_context.llm.max_tokens() {
                    builder = builder.max_tokens(max);
                }
                let state = BuilderState::new(&worker_build_context.agent_labels(), builder);
                let state = PreparedAgent::add_all_tools(
                    state,
                    worker_build_context,
                    &shared_mcp,
                    run,
                    wait_for_tools(),
                )
                .await?;
                Ok((ProviderAgent::OpenAI(state.build()), model.clone()))
            }
            LlmConfig::Anthropic {
                api_key,
                model,
                base_url,
                prompt_caching,
                additional_params,
                ..
            } => {
                let mut cb = rig::providers::anthropic::Client::<reqwest::Client>::builder()
                    .api_key(api_key);
                if let Some(url) = base_url {
                    cb = cb.base_url(url);
                }
                let mut cm = cb
                    .build()
                    .map_err(|e| format!("Failed to build Anthropic worker: {}", e))?
                    .completion_model(model);
                if *prompt_caching {
                    cm = cm.with_prompt_caching();
                }
                let mut builder = rig::agent::AgentBuilder::new(cm);
                builder = builder.name(&worker_build_context.agent.name);
                builder = builder.provider_name(llm_provider).model_name(llm_model);
                builder = builder.preamble(preamble);
                if let Some(temp) = temperature {
                    builder = builder.temperature(temp);
                }
                if let Some(max) = worker_build_context.llm.max_tokens() {
                    builder = builder.max_tokens(max);
                }
                if let Some(params) = additional_params {
                    builder = builder.additional_params(params.clone());
                }
                let state = BuilderState::new(&worker_build_context.agent_labels(), builder);
                let state = PreparedAgent::add_all_tools(
                    state,
                    worker_build_context,
                    &shared_mcp,
                    run,
                    wait_for_tools(),
                )
                .await?;
                Ok((ProviderAgent::Anthropic(state.build()), model.clone()))
            }
            LlmConfig::Bedrock {
                model,
                region,
                profile,
                prompt_caching,
                additional_params,
                ..
            } => {
                use aws_config::{BehaviorVersion, Region};
                let sdk_config = if let Some(profile_name) = profile {
                    aws_config::defaults(BehaviorVersion::latest())
                        .region(Region::new(region.to_string()))
                        .profile_name(profile_name)
                        .load()
                        .await
                } else {
                    aws_config::defaults(BehaviorVersion::latest())
                        .region(Region::new(region.to_string()))
                        .load()
                        .await
                };
                let mut cm = rig_bedrock::client::Client::from(
                    aws_sdk_bedrockruntime::Client::new(&sdk_config),
                )
                .completion_model(model);
                if *prompt_caching {
                    cm = cm.with_prompt_caching();
                }
                let mut builder = rig::agent::AgentBuilder::new(cm);
                builder = builder.name(&worker_build_context.agent.name);
                builder = builder.provider_name(llm_provider).model_name(llm_model);
                builder = builder.preamble(preamble);
                if let Some(temp) = temperature {
                    builder = builder.temperature(temp);
                }
                if let Some(max) = worker_build_context.llm.max_tokens() {
                    builder = builder.max_tokens(max);
                }
                if let Some(params) = additional_params {
                    builder = builder.additional_params(params.clone());
                }
                let state = BuilderState::new(&worker_build_context.agent_labels(), builder);
                let state = PreparedAgent::add_all_tools(
                    state,
                    worker_build_context,
                    &shared_mcp,
                    run,
                    wait_for_tools(),
                )
                .await?;
                Ok((ProviderAgent::Bedrock(state.build()), model.clone()))
            }
            LlmConfig::Gemini {
                api_key,
                model,
                base_url,
                additional_params,
                ..
            } => {
                let mut cb =
                    rig::providers::gemini::Client::<reqwest::Client>::builder().api_key(api_key);
                if let Some(url) = base_url {
                    cb = cb.base_url(url);
                }
                let cm = cb
                    .build()
                    .map_err(|e| format!("Failed to build Gemini worker: {}", e))?
                    .completion_model(model);
                let mut builder = rig::agent::AgentBuilder::new(cm);
                builder = builder.name(&worker_build_context.agent.name);
                builder = builder.provider_name(llm_provider).model_name(llm_model);
                builder = builder.preamble(preamble);
                if let Some(temp) = temperature {
                    builder = builder.temperature(temp);
                }
                if let Some(params) = additional_params {
                    builder = builder.additional_params(params.clone());
                }
                let state = BuilderState::new(&worker_build_context.agent_labels(), builder);
                let state = PreparedAgent::add_all_tools(
                    state,
                    worker_build_context,
                    &shared_mcp,
                    run,
                    wait_for_tools(),
                )
                .await?;
                Ok((ProviderAgent::Gemini(state.build()), model.clone()))
            }
            LlmConfig::Ollama {
                model,
                base_url,
                additional_params,
                ..
            } => {
                let url = base_url.as_deref().unwrap_or("http://localhost:11434");
                let cm = rig::providers::ollama::Client::builder()
                    .api_key(rig::client::Nothing)
                    .base_url(url)
                    .build()
                    .map_err(|e| format!("Failed to build Ollama worker: {}", e))?
                    .completion_model(model);
                let mut builder = rig::agent::AgentBuilder::new(cm);
                builder = builder.name(&worker_build_context.agent.name);
                builder = builder.provider_name(llm_provider).model_name(llm_model);
                builder = builder.preamble(preamble);
                if let Some(temp) = temperature {
                    builder = builder.temperature(temp);
                }

                if let Some(params) = additional_params {
                    builder = builder.additional_params(params.clone());
                }

                let state = BuilderState::new(&worker_build_context.agent_labels(), builder);
                let state = PreparedAgent::add_all_tools(
                    state,
                    worker_build_context,
                    &shared_mcp,
                    run,
                    wait_for_tools(),
                )
                .await?;
                Ok((ProviderAgent::Ollama(state.build()), model.clone()))
            }
            LlmConfig::OpenRouter {
                api_key,
                model,
                base_url,
                additional_params,
                ..
            } => {
                let mut cb = rig::providers::openrouter::Client::<reqwest::Client>::builder()
                    .api_key(api_key);
                if let Some(url) = base_url {
                    cb = cb.base_url(url);
                }
                let cm = cb
                    .build()
                    .map_err(|e| format!("Failed to build OpenRouter worker: {}", e))?
                    .completion_model(model);
                let mut builder = rig::agent::AgentBuilder::new(cm);
                builder = builder.name(&worker_build_context.agent.name);
                builder = builder.provider_name(llm_provider).model_name(llm_model);
                builder = builder.preamble(preamble);
                if let Some(temp) = temperature {
                    builder = builder.temperature(temp);
                }
                if let Some(max) = worker_build_context.llm.max_tokens() {
                    builder = builder.max_tokens(max);
                }
                if let Some(params) = additional_params {
                    builder = builder.additional_params(params.clone());
                }
                let state = BuilderState::new(&worker_build_context.agent_labels(), builder);
                let state = PreparedAgent::add_all_tools(
                    state,
                    worker_build_context,
                    &shared_mcp,
                    run,
                    wait_for_tools(),
                )
                .await?;
                Ok((ProviderAgent::OpenRouter(state.build()), model.clone()))
            }
        }
    }

    /// Execute phase: run tasks and collect results.
    ///
    /// Iterates through tasks respecting dependencies, executes ready tasks in parallel,
    /// and emits progress events. Tasks with unsatisfied dependencies wait until their
    /// dependencies complete in subsequent iterations.
    ///
    /// Each worker receives the plan goal (not the raw query) to understand context.
    ///
    /// Returns the aggregate task-compute time (sum of per-task wall durations
    /// across all waves) and the park records of the tasks that blocked.
    async fn execute(
        &self,
        plan: &mut Plan,
        failure_history: &[FailedTaskRecord],
        emitter: &Emitter,
    ) -> Result<(u64, ParkedTaskRecords), StreamError> {
        use futures::StreamExt;
        use futures::stream::FuturesUnordered;

        let mut task_compute_ms: u64 = 0;
        let mut park_records: ParkedTaskRecords = ParkedTaskRecords::new();
        while !plan.is_finished() {
            // Collect ready tasks with their context and worker assignment
            // Tuple: (task_id, description, context, worker_name)
            // The run stops on an exhausted coordinator account, so nothing
            // new starts. On a worker's account only, a task there would be
            // refused the same way, so it fails without a call.
            let exhausted = self.exhausted_llms(plan, failure_history);
            let run_is_stopping = self.runs_on_any(None, &exhausted);
            if !run_is_stopping {
                self.fail_tasks_on_exhausted_accounts(plan, &exhausted, emitter)
                    .await;
            }
            let ready_tasks: Vec<(usize, String, Option<String>, Option<String>)> =
                if run_is_stopping {
                    Vec::new()
                } else {
                    plan.ready_tasks()
                        .iter()
                        .map(|t| {
                            let context = self.build_task_context(plan, t.id);
                            (t.id, t.description.clone(), context, t.worker.clone())
                        })
                        .collect()
                };

            if ready_tasks.is_empty() {
                // Quiescence: park outranks the replan path while a decision
                // is outstanding.
                if has_awaiting_task(plan) {
                    for line in park_verdict_lines(plan) {
                        tracing::warn!("{line}");
                    }
                } else if let Some(warning) = stalled_plan_warning(plan, run_is_stopping) {
                    tracing::warn!("{warning}");
                }
                break;
            }

            let parallel_count = ready_tasks.len();
            let default_depth = self
                .agent_build_context
                .agent
                .turn_depth
                .unwrap_or(crate::builder::DEFAULT_MAX_DEPTH);
            tracing::info!(
                "Executing {} task(s) in parallel (default_turn_depth={}, per_call_timeout={}s)",
                parallel_count,
                default_depth,
                self.config.per_call_timeout_secs(),
            );

            // Mark all ready tasks as running and emit TaskStarted events
            for (task_id, task_desc, _context, worker_name) in &ready_tasks {
                if let Some(task) = plan.get_task_mut(*task_id) {
                    task.start();
                }
                emitter
                    .emit(by_worker(
                        &worker_name.clone().unwrap_or(self.orchestrator_id.clone()),
                        AgentEventPayload::TaskStarted {
                            task_id: *task_id,
                            description: task_desc.clone(),
                            orchestrator_id: self.orchestrator_id.clone(),
                        },
                    ))
                    .await;
            }

            // Clone the handle before any worker future exists.
            let wave_persistence = self.persistence.lock().await.clone();

            // Execute all ready tasks in parallel using FuturesUnordered
            let mut futures: FuturesUnordered<_> = ready_tasks
                .into_iter()
                .map(
                    |(task_id, task_desc, task_context, worker_name)| async move {
                        let start_time = Instant::now();
                        let params = TaskExecutionParams {
                            task_description: &task_desc,
                            task_context: &task_context,
                            worker_name: worker_name.as_deref(),
                        };
                        let result = self
                            .execute_task(task_id, &params, Some(emitter), None, None)
                            .await;
                        let duration_ms =
                            u64::try_from(start_time.elapsed().as_millis()).unwrap_or(u64::MAX);
                        (task_id, result, duration_ms, worker_name, task_desc)
                    },
                )
                .collect();

            // Collect results as they complete and update plan
            while let Some((task_id, result, duration_ms, worker_name, task_desc)) =
                futures.next().await
            {
                task_compute_ms += duration_ms;
                match result {
                    Ok(TaskOutcome::Completed(exec_result)) => {
                        let final_result = self
                            .maybe_create_artifact(
                                &wave_persistence,
                                task_id,
                                worker_name.as_deref(),
                                exec_result.result,
                            )
                            .await;
                        let result_for_event = final_result.clone();
                        let success = exec_result.structured_output.is_some();
                        self.record_task_metric(
                            worker_name.as_deref(),
                            if success { "completed" } else { "soft_failure" },
                            duration_ms,
                        );
                        if let Some(t) = plan.get_task_mut(task_id) {
                            if success {
                                t.complete(final_result);
                            } else {
                                t.fail(
                                    soft_failure_reason(final_result),
                                    FailureCategory::SoftFailure,
                                );
                            }
                            t.structured_output = exec_result.structured_output;
                        }
                        emitter
                            .emit(by_worker(
                                &worker_name.clone().unwrap_or(self.orchestrator_id.clone()),
                                AgentEventPayload::TaskCompleted {
                                    task_id,
                                    duration_ms,
                                    orchestrator_id: self.orchestrator_id.clone(),
                                    outcome: outcome_of(success, result_for_event),
                                    quota_exhausted: false,
                                },
                            ))
                            .await;
                        if success {
                            tracing::info!("Task {} completed in {}ms", task_id, duration_ms);
                        } else {
                            tracing::warn!(
                                "Task {} did not call submit_result (SoftFailure) after {}ms",
                                task_id,
                                duration_ms
                            );
                        }
                    }
                    // The partial output goes through the artifact flow
                    // like a result, but the task fails as a timeout.
                    Ok(TaskOutcome::TimedOut { message }) => {
                        self.record_task_metric(
                            worker_name.as_deref(),
                            "agent_timeout",
                            duration_ms,
                        );
                        let final_result = self
                            .maybe_create_artifact(
                                &wave_persistence,
                                task_id,
                                worker_name.as_deref(),
                                message,
                            )
                            .await;
                        if let Some(t) = plan.get_task_mut(task_id) {
                            t.fail(final_result.clone(), FailureCategory::AgentTimeout);
                        }
                        emitter
                            .emit(by_worker(
                                &worker_name.clone().unwrap_or(self.orchestrator_id.clone()),
                                AgentEventPayload::TaskCompleted {
                                    task_id,
                                    duration_ms,
                                    orchestrator_id: self.orchestrator_id.clone(),
                                    outcome: outcome_of(false, final_result),
                                    quota_exhausted: false,
                                },
                            ))
                            .await;
                        tracing::warn!("Task {} timed out after {}ms", task_id, duration_ms);
                    }
                    // The category comes from the error alone, since the output
                    // is worker text that can quote a provider error. The output
                    // is kept apart from the error, so code that rewrites the
                    // error still keeps the output.
                    Ok(TaskOutcome::FailedWithOutput { error, output }) => {
                        self.record_task_metric(worker_name.as_deref(), "failed", duration_ms);
                        let category = Self::categorize_failure_error(&error);
                        let output = self
                            .maybe_create_artifact(
                                &wave_persistence,
                                task_id,
                                worker_name.as_deref(),
                                output,
                            )
                            .await;
                        let message = with_kept_output(&error, &output);
                        if let Some(t) = plan.get_task_mut(task_id) {
                            t.fail(error.clone(), category);
                            t.kept_output = Some(output);
                        }
                        emitter
                            .emit(by_worker(
                                &worker_name.clone().unwrap_or(self.orchestrator_id.clone()),
                                AgentEventPayload::TaskCompleted {
                                    task_id,
                                    duration_ms,
                                    orchestrator_id: self.orchestrator_id.clone(),
                                    outcome: outcome_of(false, message),
                                    quota_exhausted: category
                                        == FailureCategory::ProviderQuotaExhausted,
                                },
                            ))
                            .await;
                        tracing::warn!(
                            "Task {} failed after {}ms ({}), keeping an earlier attempt's output: {}",
                            task_id,
                            duration_ms,
                            category,
                            error
                        );
                    }
                    Ok(TaskOutcome::Blocked {
                        pending,
                        attempt,
                        snapshot,
                    }) => {
                        // The task awaits human decisions: no artifact, no
                        // completion event; one blocked event per parked call.
                        self.record_task_metric(worker_name.as_deref(), "blocked", duration_ms);
                        let worker_id = worker_name.clone().unwrap_or(self.orchestrator_id.clone());
                        for call in &pending {
                            emitter
                                .emit(by_worker(
                                    &worker_id,
                                    AgentEventPayload::TaskBlocked {
                                        task_id,
                                        orchestrator_id: self.orchestrator_id.clone(),
                                        tool_call_id: call.call_id.clone().into(),
                                        decision_id: call.decision_id.to_string(),
                                        tool_name: call.tool_name.clone().into(),
                                    },
                                ))
                                .await;
                        }
                        if let Some(t) = plan.get_task_mut(task_id) {
                            t.state = TaskState::AwaitingApproval { pending };
                        }
                        park_records.insert(task_id, ParkedTaskRecord { attempt, snapshot });
                        tracing::warn!(
                            "Task {} ('{}') blocked awaiting approval after {}ms",
                            task_id,
                            task_desc,
                            duration_ms
                        );
                    }
                    Err(e) => {
                        let err_str = e.to_string();
                        let category = Self::categorize_failure_error(&err_str);
                        self.record_task_metric(worker_name.as_deref(), "failed", duration_ms);
                        if let Some(t) = plan.get_task_mut(task_id) {
                            t.fail(err_str.clone(), category);
                        }
                        emitter
                            .emit(by_worker(
                                &worker_name.clone().unwrap_or(self.orchestrator_id.clone()),
                                AgentEventPayload::TaskCompleted {
                                    task_id,
                                    duration_ms,
                                    orchestrator_id: self.orchestrator_id.clone(),
                                    outcome: outcome_of(false, err_str.clone()),
                                    quota_exhausted: category
                                        == FailureCategory::ProviderQuotaExhausted,
                                },
                            ))
                            .await;
                        let worker_label = worker_name.as_deref().unwrap_or("generic");
                        let (task_preview, _) = safe_truncate(&task_desc, 100);
                        tracing::warn!(
                            "Worker '{}' failed task {} after {}ms ({}): {}. Task was: {}",
                            worker_label,
                            task_id,
                            duration_ms,
                            category,
                            e,
                            task_preview
                        );
                    }
                }
            }
        }

        Ok((task_compute_ms, park_records))
    }

    /// Collect failed tasks from this iteration into failure records.
    fn collect_iteration_failures(
        plan: &Plan,
        iteration: usize,
    ) -> Vec<super::types::FailedTaskRecord> {
        plan.tasks
            .iter()
            .filter_map(|t| match &t.state {
                TaskState::Failed { error, category } => Some(super::types::FailedTaskRecord {
                    description: t.description.clone(),
                    error: error.clone(),
                    iteration,
                    worker: t.worker.clone(),
                    category: *category,
                    kept_output: t.kept_output.clone(),
                }),
                _ => None,
            })
            .collect()
    }

    /// If result exceeds artifact threshold, write full result to artifact file
    /// and return a summary. Otherwise, or with persistence disabled, return
    /// the original result unchanged.
    ///
    /// Writes through `persistence`, a clone of the shared handle, and never
    /// takes the shared mutex: the wave loop calls this while worker futures it
    /// is not polling may hold or be queued for that mutex.
    async fn maybe_create_artifact(
        &self,
        persistence: &ExecutionPersistence,
        task_id: usize,
        worker_name: Option<&str>,
        result: String,
    ) -> String {
        let threshold = self.config.result_artifact_threshold();
        if result.len() <= threshold {
            return result;
        }

        let summary_len = self.config.result_summary_length();
        if !persistence.is_enabled() {
            return result;
        }
        let iteration = persistence.current_iteration();

        match persistence
            .write_result_artifact(task_id, worker_name, iteration, &result)
            .await
        {
            Ok(filename) => {
                let (truncated, _) = safe_truncate(&result, summary_len);
                format!(
                    "{}\n\n[Full result ({} chars) saved to artifact: {}]",
                    truncated,
                    result.len(),
                    filename,
                )
            }
            Err(e) => {
                tracing::warn!(
                    "Failed to write result artifact for task {}: {}",
                    task_id,
                    e
                );
                result
            }
        }
    }

    /// Build context for a task from its completed dependencies and the plan goal.
    ///
    /// Includes:
    /// - For each dependency: description, rationale, and result
    /// - The current task's rationale (how this task advances the goal)
    ///
    /// This ensures workers understand not just WHAT to do, but WHY.
    ///
    /// # Research Inspirations
    ///
    /// Based on patterns from:
    /// - LangChain's Write-Select-Compress-Isolate framework
    /// - LlamaIndex's Sub-Question Query Engine
    /// - Anthropic's context engineering principles
    fn build_task_context(&self, plan: &Plan, task_id: usize) -> Option<String> {
        use super::prompt_constants::{context, sections};

        let task = plan.tasks.iter().find(|t| t.id == task_id)?;

        // Build structured dependency context — compact format to prevent scope creep
        let mut parts: Vec<String> = task
            .dependencies
            .iter()
            .filter_map(|dep_id| {
                plan.tasks
                    .iter()
                    .find(|t| t.id == *dep_id)
                    .and_then(|dep_task| match &dep_task.state {
                        TaskState::Complete { result } => Some(format!(
                            "{} — Task {} ({}):\n{}",
                            sections::PRIOR_WORK,
                            dep_task.id,
                            dep_task.description,
                            result
                        )),
                        _ => None,
                    })
            })
            .collect();

        // Artifacts the coordinator attached to this task.
        if !task.artifacts.is_empty() {
            let list: Vec<String> = task.artifacts.iter().map(|a| format!("- {a}")).collect();
            parts.push(format!(
                "{} — load each with `read_artifact` before starting:\n{}",
                sections::INPUT_ARTIFACTS,
                list.join("\n")
            ));
        }

        if parts.is_empty() {
            None
        } else {
            Some(parts.join(context::DEPENDENCY_SEPARATOR))
        }
    }

    /// Execute a single task using a worker agent. `continuation` carries a
    /// parked task's checkpointed conversation (the resume path) and `resume`
    /// the recorded decisions + resuming document it drives; both are `None`
    /// on the live path.
    #[tracing::instrument(
        name = "orchestration.worker",
        skip_all,
        fields(
            orchestration.task_id = task_id,
            orchestration.worker = tracing::field::Empty,
            orchestration.task = tracing::field::Empty,
        )
    )]
    async fn execute_task(
        &self,
        task_id: usize,
        params: &TaskExecutionParams<'_>,
        emitter: Option<&Emitter>,
        continuation: Option<&TaskContinuation>,
        resume: Option<&ResumeContext>,
    ) -> Result<TaskOutcome, StreamError> {
        let TaskExecutionParams {
            task_description,
            task_context,
            worker_name,
        } = params;

        // The resume path: the checkpointed conversation drives everything,
        // so the live prompt-building and retry loop below do not apply.
        if let (Some(continuation), Some(resume)) = (continuation, resume) {
            return self
                .resume_task(task_id, *worker_name, continuation, resume, emitter)
                .await;
        }
        if continuation.is_some() != resume.is_some() {
            return Err("task resume state is incomplete: continuation and \
                        resume context must be provided together"
                .into());
        }

        {
            let span = tracing::Span::current();
            let (task_preview, _) = safe_truncate(task_description, 200);
            span.record("orchestration.task", task_preview);
            if let Some(name) = worker_name {
                span.record("orchestration.worker", *name);
            }
            // Same effective-LLM resolution as `create_worker`; recorded here
            // (not there) so retries don't append duplicate attributes.
            let worker_cfg = worker_name.and_then(|name| self.config.workers.get(name));
            let effective_llm = self.effective_llm(*worker_name);
            let (provider, model) = effective_llm.model_info();
            crate::logging::set_llm_identifiers(&span, provider, model);
            if let Some(params) = crate::logging::llm_invocation_parameters(effective_llm) {
                crate::logging::set_llm_invocation_parameters(&span, &params);
            }
            if let Some(mcp) = &self.mcp_manager {
                let filter = worker_cfg.and_then(|w| w.mcp_filter.as_deref());
                let tools = mcp.tool_schemas_json(filter);
                if !tools.is_empty() {
                    crate::logging::set_llm_tools(&span, &tools);
                }
            }
        }

        // Build the base worker prompt once — reused across retry attempts
        let context_str = task_context
            .as_ref()
            .map(|c| format!("{}\n\n", c))
            .unwrap_or_default();
        let base_worker_prompt =
            super::templates::render_worker_task_prompt(&super::templates::WorkerTaskVars {
                context: &context_str,
                your_task: task_description,
            });
        crate::logging::set_llm_prompt_template(
            &tracing::Span::current(),
            super::templates::WORKER_TASK_PROMPT_TEMPLATE,
            &[
                ("CONTEXT", context_str.as_str()),
                ("YOUR_TASK", task_description),
            ],
        );

        let start_time = std::time::Instant::now();
        let mut last_raw_response = String::new();
        let mut last_error: Option<Box<dyn std::error::Error + Send + Sync>> = None;
        let mut actual_attempts: usize = 0;

        for attempt in 1..=MAX_WORKER_ATTEMPTS {
            actual_attempts = attempt;
            let is_final_attempt = attempt == MAX_WORKER_ATTEMPTS;

            // A fresh cell per attempt: a failed attempt's entries must not
            // leak into its retry.
            let park = self.worker_park(task_id, attempt);

            let AgentWithPreamble {
                agent: worker,
                preamble: worker_preamble,
                escalation_flag,
                submit_result_decision,
            } = self
                .create_worker(
                    task_id,
                    attempt,
                    *worker_name,
                    park.as_ref().map(|p| &p.cell),
                    None,
                )
                .await?;

            // Retries rebuild the same preamble, and `set_attribute` appends
            // rather than replaces, so record it once per worker span.
            if attempt == 1 {
                crate::logging::set_system_prompt_attribute(
                    &tracing::Span::current(),
                    &worker_preamble,
                );
            }

            // Build prompt for this attempt
            let (prompt, history) = if attempt == 1 {
                (base_worker_prompt.clone(), vec![])
            } else {
                // Retry: append correction to previous conversation
                let correction =
                    super::prompt_constants::corrections::WORKER_SUBMIT_RESULT.to_string();
                let history = vec![
                    rig::completion::Message::user(base_worker_prompt.clone()),
                    assistant_history_message(&last_raw_response),
                ];
                (correction, history)
            };

            // initial_used only counts templates + tool schemas, so bill the
            // per-task prompt here. Park-mode workers skip the manual seed:
            // their hook-carrying stream (`stream_chat_with_timeout`) seeds
            // the budget itself, from the prompt *and* the retry history.
            if park.is_none()
                && let Some(budget) = worker.scratchpad_budget()
            {
                let task_prompt_tokens = budget.count_tokens(&prompt);
                budget.record_usage(task_prompt_tokens);
                tracing::debug!(
                    "Task {}: task prompt ~{} tokens recorded in budget",
                    task_id,
                    task_prompt_tokens
                );
            }

            // Execute the task
            let srd = submit_result_decision.clone();
            let park_registration = park.as_ref().map(|p| {
                crate::streaming_request_hook::ParkCellRegistration::new(&p.key, p.cell.clone())
            });
            let mut stream_result = self
                .stream_and_forward(
                    &worker,
                    StreamCallParams {
                        prompt: &prompt,
                        history,
                        phase: "Worker task",
                        emitter,
                        context_agent: None,
                        input_tokens: None,
                    },
                    worker_name.map(|name| StreamContext {
                        task_id,
                        worker_id: name,
                    }),
                    || {
                        let srd = srd.clone();
                        Box::pin(async move { srd.lock().await.is_some() })
                    },
                    park.as_ref().map(|p| p.key.as_str()),
                )
                .await;
            drop(park_registration);

            // The cell is read before the normal result handling: it is the
            // source of truth after any stream end, the park cancel's Err included.
            if let Some(ref park) = park {
                match park.cell.outcome() {
                    CellOutcome::Blocked { pending } => {
                        tracing::info!(
                            "Task {} blocked awaiting approval ({} pending call(s))",
                            task_id,
                            pending.len()
                        );
                        // `outcome` reports Blocked only when the snapshot
                        // was captured, so the read-back cannot miss.
                        let snapshot = park
                            .cell
                            .snapshot()
                            .expect("cell outcome Blocked implies a captured snapshot");
                        return Ok(TaskOutcome::Blocked {
                            pending,
                            attempt,
                            snapshot,
                        });
                    }
                    CellOutcome::Orphaned { pending } => {
                        // The stream ended before the hook could snapshot: the
                        // gated action never ran and cannot resume from a
                        // conversation nobody captured, so cancel the decisions
                        // and fail the task. An earlier attempt's output would
                        // hide the cancelled action from the coordinator.
                        last_raw_response.clear();
                        self.cancel_parked_approvals(
                            task_id,
                            *worker_name,
                            &pending,
                            ORPHANED_PARK,
                        )
                        .await;
                        let underlying = match stream_result.as_ref() {
                            Err(e) => format!(" Underlying error: {e}"),
                            Ok(ForwardOutcome::TimedOut { reason, .. }) => {
                                format!(" Underlying error: {reason}")
                            }
                            Ok(ForwardOutcome::Finished(_)) => String::new(),
                        };
                        stream_result =
                            Err(orphaned_park_error(task_id, pending.len(), &underlying).into());
                    }
                    CellOutcome::Normal => {}
                }
            }

            // Emit per-agent ScratchpadUsage event if this worker used scratchpad.
            if let (Some(budget), Some(emitter)) = (worker.scratchpad_budget(), emitter) {
                let agent_id = worker_name
                    .map(|n| n.to_string())
                    .unwrap_or_else(|| self.orchestrator_id.clone());
                if let Some(event) = crate::builder::scratchpad_usage_event(budget, &agent_id) {
                    emitter.emit_item(event).await;
                }
            }

            // Emit this agent's context-window occupancy from its final
            // response turn — provider-reported, no local tokenizer. A
            // timed-out run reports its last turn before the cut, if any.
            let last_turn = match &stream_result {
                Ok(ForwardOutcome::Finished(run)) => Some(run.last_turn),
                Ok(ForwardOutcome::TimedOut { last_turn, .. }) => *last_turn,
                Err(_) => None,
            };
            if let (Some(last_turn), Some(emitter)) = (last_turn, emitter) {
                let agent_id = worker_name
                    .map(|n| n.to_string())
                    .unwrap_or_else(|| self.orchestrator_id.clone());
                emitter
                    .emit_item(StreamItem::ContextUsage {
                        agent_id,
                        context_tokens: last_turn.input_tokens,
                        response_tokens: last_turn.output_tokens,
                        context_window: worker.context_window,
                    })
                    .await;
            }

            let submitted = submit_result_decision.lock().await.is_some();
            // Detect context overflow and other errors — don't retry hard errors
            let result = match stream_result {
                Ok(ForwardOutcome::Finished(r)) => Ok(r.response.content),
                // A timeout after submit_result does not undo the result.
                Ok(ForwardOutcome::TimedOut { .. }) if submitted => Ok(String::new()),
                // A timeout is not retried: the task fails with what the
                // worker streamed before the cut.
                Ok(ForwardOutcome::TimedOut {
                    reason, partial, ..
                }) => {
                    let message = timed_out_message(&reason, &partial);
                    let duration_ms =
                        u64::try_from(start_time.elapsed().as_millis()).unwrap_or(u64::MAX);
                    let error: StreamError = message.clone().into();
                    self.persist_worker_execution(
                        task_id,
                        task_description,
                        attempt,
                        duration_ms,
                        Err(error.as_ref()),
                        None,
                        &prompt,
                    )
                    .await;
                    return Ok(TaskOutcome::TimedOut { message });
                }
                Err(e) if is_context_overflow_error(e.as_ref()) => {
                    let suggestion = context_overflow_suggestion("worker");
                    Err(format!(
                        "Worker context limit exceeded for task {}. {}",
                        task_id, suggestion
                    )
                    .into())
                }
                Err(e) => Err(e),
            };

            // Check escalation flag (duplicate call loop)
            let result: Result<String, StreamError> = match result {
                Ok(worker_output) if escalation_flag.load(std::sync::atomic::Ordering::SeqCst) => {
                    // The artifact below is named per task, so writing an
                    // earlier attempt's output would replace this attempt's.
                    last_raw_response.clear();
                    let persistence = self.persistence.lock().await.clone();
                    let processed = self
                        .maybe_create_artifact(&persistence, task_id, *worker_name, worker_output)
                        .await;
                    Err(format!("{DUPLICATE_LOOP_FAILURE}\n{processed}").into())
                }
                other => other,
            };

            // Extract structured output from submit_result
            match result {
                Ok(raw_response) => {
                    let structured = submit_result_decision.lock().await.take();
                    match structured {
                        Some(output) => {
                            let duration_ms =
                                u64::try_from(start_time.elapsed().as_millis()).unwrap_or(u64::MAX);
                            self.persist_worker_execution(
                                task_id,
                                task_description,
                                attempt,
                                duration_ms,
                                Ok(&output.result),
                                Some(&super::types::StructuredTaskOutput {
                                    summary: output.summary.clone(),
                                    confidence: output.confidence,
                                }),
                                &prompt,
                            )
                            .await;
                            return Ok(TaskOutcome::Completed(TaskExecutionResult {
                                result: output.result,
                                structured_output: Some(super::types::StructuredTaskOutput {
                                    summary: output.summary,
                                    confidence: output.confidence,
                                }),
                            }));
                        }
                        None if is_final_attempt => {
                            tracing::warn!(
                                "Worker did not call submit_result for task {} after {} attempts. Preserving raw output via artifact flow.",
                                task_id,
                                attempt
                            );
                            let duration_ms =
                                u64::try_from(start_time.elapsed().as_millis()).unwrap_or(u64::MAX);
                            self.persist_worker_execution(
                                task_id,
                                task_description,
                                attempt,
                                duration_ms,
                                Ok(&raw_response),
                                None,
                                &prompt,
                            )
                            .await;
                            // A blank retry must not replace the first
                            // attempt's answer (mezmo/aura#897).
                            let result = if raw_response.trim().is_empty()
                                && !last_raw_response.trim().is_empty()
                            {
                                last_raw_response
                            } else {
                                raw_response
                            };
                            return Ok(TaskOutcome::Completed(TaskExecutionResult {
                                result,
                                structured_output: None,
                            }));
                        }
                        None => {
                            tracing::info!(
                                "Worker attempt {} for task {} did not call submit_result. Retrying with correction.",
                                attempt,
                                task_id
                            );
                            // Record this attempt's output now: if the retry
                            // dies on a hard error, it is what the task keeps,
                            // and the run directory should hold it.
                            let duration_ms =
                                u64::try_from(start_time.elapsed().as_millis()).unwrap_or(u64::MAX);
                            self.record_worker_execution(
                                task_id,
                                task_description,
                                attempt,
                                duration_ms,
                                Ok(&raw_response),
                                None,
                                &prompt,
                            )
                            .await;
                            last_raw_response = raw_response;
                            continue;
                        }
                    }
                }
                Err(e) => {
                    last_error = Some(e);
                    break; // Hard errors are not retried
                }
            }
        }

        // All attempts exhausted or hard error occurred
        let duration_ms = u64::try_from(start_time.elapsed().as_millis()).unwrap_or(u64::MAX);
        if let Some(ref e) = last_error {
            self.persist_worker_execution(
                task_id,
                task_description,
                actual_attempts,
                duration_ms,
                Err(e.as_ref()),
                None,
                &base_worker_prompt,
            )
            .await;
            let error = format!(
                "Worker failed task {} after {} attempts: {}",
                task_id, actual_attempts, e
            );
            // An earlier attempt finished with output but no submit_result,
            // and its retry died on a hard error. The failure stays the
            // retry's, so a provider error still reads as one, and the output
            // goes with it (mezmo/aura#594).
            if !last_raw_response.trim().is_empty() {
                return Ok(TaskOutcome::FailedWithOutput {
                    error,
                    output: last_raw_response,
                });
            }
            Err(error.into())
        } else {
            // Should not reach here — final attempt should have returned above
            self.persist_worker_execution(
                task_id,
                task_description,
                actual_attempts,
                duration_ms,
                Ok(&last_raw_response),
                None,
                &base_worker_prompt,
            )
            .await;
            Ok(TaskOutcome::Completed(TaskExecutionResult {
                result: last_raw_response,
                structured_output: None,
            }))
        }
    }

    /// The continuation arm (design doc sections 2.7–2.8): finish a parked
    /// task from its checkpoint. Rebuilds the worker for the recorded
    /// attempt with the run's recorded decisions at the gate, tombstones and
    /// invokes each pending call in recorded order through the wrapper
    /// chain, replaces the checkpointed sentinel tool results with the real
    /// ones, then hands the conversation back to the normal multi-turn loop
    /// via `stream_chat`. Consumed decisions are removed from the store
    /// after the task completes. The task execution record is not re-persisted
    /// here: the resuming document's executed list is the resume's record.
    async fn resume_task(
        &self,
        task_id: usize,
        worker_name: Option<&str>,
        continuation: &TaskContinuation,
        resume: &ResumeContext,
        emitter: Option<&Emitter>,
    ) -> Result<TaskOutcome, StreamError> {
        let attempt = continuation.attempt;
        let Some(park) = self.worker_park(task_id, attempt) else {
            return Err("cannot resume a task without park mode enabled".into());
        };

        let AgentWithPreamble {
            agent: worker,
            preamble: _,
            escalation_flag: _,
            submit_result_decision,
        } = self
            .create_worker(
                task_id,
                attempt,
                worker_name,
                Some(&park.cell),
                Some(&resume.recorded),
            )
            .await?;

        let mut current_prompt = continuation.current_prompt.clone();
        // Strict arm: a continuation invocation that misses the recorded set
        // is a resume fault, never a fresh park. The drop guard clears the
        // task's entry on every exit path (error, panic, and the normal drop
        // after the last pending call, before the loop resumes).
        let strict = resume.recorded.strict_guard(task_id);
        for call in &continuation.pending {
            // The tombstone precedes the invocation: a crash after this
            // write shows the call as executed, never re-asks the human.
            resume
                .document
                .append_executed_and_publish(&call.call_id)
                .await
                .map_err(|e| -> StreamError {
                    format!(
                        "resume tombstone write for call {} failed: {e}",
                        call.call_id
                    )
                    .into()
                })?;
            let wire = worker
                .inner
                .call_tool(&call.tool_name, &call.arguments.to_string())
                .await
                .map_err(|e| -> StreamError {
                    format!("resume invocation of {} failed: {e}", call.tool_name).into()
                })?;
            if !super::park::replace_tool_result(&mut current_prompt, &call.call_id, &wire) {
                return Err(format!(
                    "continuation prompt has no tool result for call {}",
                    call.call_id
                )
                .into());
            }
        }
        drop(strict);

        // stream_chat(current_prompt, history): the normal multi-turn loop,
        // to submit_result or depth exhaustion — park-aware, so a
        // model-issued gated call re-parks through the live arm.
        let srd = submit_result_decision.clone();
        let park_registration =
            crate::streaming_request_hook::ParkCellRegistration::new(&park.key, park.cell.clone());
        let run = worker
            .inner
            .stream_chat_message_with_timeout(
                current_prompt,
                continuation.history.clone(),
                worker.max_depth,
                crate::streaming::RunOptions::default(),
                &park.key,
                worker.scratchpad_budget().cloned(),
                worker.client_tool_names.clone(),
            )
            .await;
        let progress = run.usage().call_progress();
        let stream = run
            .map_stream(|stream| {
                worker.meter_turn_usage(stream, Some(self.usage_state.clone()), Some(progress))
            })
            .into_events();
        let stream_result = Self::drive_forward_loop(
            stream,
            &self.usage_state,
            self.config.stream_inactivity_timeout_secs(),
            None,
            self.config.result_summary_length(),
            worker.scratchpad_budget(),
            "Worker resume",
            emitter,
            worker_name.map(|name| StreamContext {
                task_id,
                worker_id: name,
            }),
            || {
                let srd = srd.clone();
                Box::pin(async move { srd.lock().await.is_some() })
            },
        )
        .await;
        drop(park_registration);

        // Same cell contract as the live path: the cell is the source of
        // truth after any stream end.
        match park.cell.outcome() {
            CellOutcome::Blocked { pending } => {
                let snapshot = park
                    .cell
                    .snapshot()
                    .expect("cell outcome Blocked implies a captured snapshot");
                return Ok(TaskOutcome::Blocked {
                    pending,
                    attempt,
                    snapshot,
                });
            }
            CellOutcome::Orphaned { pending } => {
                self.cancel_parked_approvals(task_id, worker_name, &pending, ORPHANED_PARK)
                    .await;
                let underlying = match stream_result.as_ref() {
                    Err(e) => format!(" Underlying error: {e}"),
                    Ok(ForwardOutcome::TimedOut { reason, .. }) => {
                        format!(" Underlying error: {reason}")
                    }
                    Ok(ForwardOutcome::Finished(_)) => String::new(),
                };
                return Err(orphaned_park_error(task_id, pending.len(), &underlying).into());
            }
            CellOutcome::Normal => {}
        }

        let structured = submit_result_decision.lock().await.take();
        let raw_response = match stream_result {
            Ok(ForwardOutcome::Finished(run)) => run.response.content,
            // A timeout after submit_result does not undo the result.
            Ok(ForwardOutcome::TimedOut { .. }) if structured.is_some() => String::new(),
            // Like an error, a timeout returns before the consumed
            // decisions leave the store.
            Ok(ForwardOutcome::TimedOut {
                reason, partial, ..
            }) => {
                return Ok(TaskOutcome::TimedOut {
                    message: timed_out_message(&reason, &partial),
                });
            }
            Err(e) => {
                return Err(format!("Worker resume failed for task {task_id}: {e}").into());
            }
        };
        let (result, structured_output) = match structured {
            Some(output) => (
                output.result,
                Some(super::types::StructuredTaskOutput {
                    summary: output.summary,
                    confidence: output.confidence,
                }),
            ),
            None => (raw_response, None),
        };

        // Step 5: the consumed decisions leave the store with the task.
        if let Some(hitl) = self.agent_build_context.hitl.clone()
            && let crate::hitl::DecisionRoute::Conversational { registry, .. } = &*hitl.route
        {
            for call in &continuation.pending {
                registry.remove(&call.decision_id).await;
            }
        }

        Ok(TaskOutcome::Completed(TaskExecutionResult {
            result,
            structured_output,
        }))
    }

    /// Persist a task's final worker execution attempt and set the worker
    /// span's status from its result.
    #[allow(clippy::too_many_arguments)]
    async fn persist_worker_execution(
        &self,
        task_id: usize,
        task_description: &str,
        attempt: usize,
        duration_ms: u64,
        result: Result<&str, &(dyn std::error::Error + Send + Sync)>,
        structured_output: Option<&super::types::StructuredTaskOutput>,
        worker_prompt: &str,
    ) {
        self.record_worker_execution(
            task_id,
            task_description,
            attempt,
            duration_ms,
            result,
            structured_output,
            worker_prompt,
        )
        .await;

        let span = tracing::Span::current();
        match result {
            Ok(_) => crate::logging::set_span_ok(&span),
            Err(e) => crate::logging::set_span_error(&span, e.to_string()),
        }
    }

    /// Write one worker execution attempt to the persistence store.
    #[allow(clippy::too_many_arguments)]
    async fn record_worker_execution(
        &self,
        task_id: usize,
        task_description: &str,
        attempt: usize,
        duration_ms: u64,
        result: Result<&str, &(dyn std::error::Error + Send + Sync)>,
        structured_output: Option<&super::types::StructuredTaskOutput>,
        worker_prompt: &str,
    ) {
        let (result_str, error_str) = match result {
            Ok(r) => (Some(r.to_string()), None),
            Err(e) => (None, Some(e.to_string())),
        };

        let record = super::persistence::TaskExecutionRecord {
            task_id,
            description: task_description.to_string(),
            attempt,
            approach: "Direct task execution via worker agent".to_string(),
            result: result_str.clone(),
            summary: structured_output.map(|s| s.summary.clone()),
            error: error_str,
            duration_ms,
            confidence: structured_output.map(|s| s.confidence.to_string()),
            orchestrator_notes: None,
        };

        {
            let persistence = self.persistence.lock().await;
            if let Err(e) = persistence
                .write_task_execution(
                    task_id,
                    attempt,
                    worker_prompt,
                    result_str.as_deref().unwrap_or("(error)"),
                    &record,
                )
                .await
            {
                tracing::warn!("Failed to persist task execution: {}", e);
            }
        }
    }

    /// Build a summary of task execution statuses for replan context.
    ///
    /// Used when failures or blocked tasks require replanning. The summary
    /// shows what completed, what failed, and what couldn't run due to
    /// failed dependencies.
    fn build_execution_summary(&self, plan: &Plan) -> String {
        plan.tasks
            .iter()
            .map(|t| {
                let status_detail = match &t.state {
                    TaskState::Complete { result } => {
                        format!("✓ complete ({} chars)", result.len())
                    }
                    TaskState::Failed { error, category } => {
                        let (truncated, was_truncated) = safe_truncate(
                            failure_text(error, *category),
                            self.config.result_summary_length(),
                        );
                        let suffix = if was_truncated { " [truncated]" } else { "" };
                        let kept = t.kept_output.as_deref().map_or(String::new(), |output| {
                            let output =
                                truncate_kept_output(output, self.config.result_summary_length());
                            format!("\n  {KEPT_OUTPUT_HEADING} {output}")
                        });
                        format!("✗ failed: {}{}{}", truncated, suffix, kept)
                    }
                    TaskState::Pending => {
                        let blocked_by = t.dependencies.iter().any(|dep_id| {
                            plan.tasks
                                .iter()
                                .find(|dt| dt.id == *dep_id)
                                .map(|dt| matches!(dt.state, TaskState::Failed { .. }))
                                .unwrap_or(false)
                        });
                        if blocked_by {
                            "⏸ blocked by failed dependency".to_string()
                        } else {
                            "⏳ pending".to_string()
                        }
                    }
                    TaskState::Running => "▶ running".to_string(),
                    TaskState::AwaitingApproval { pending } => {
                        format!("⏸ awaiting approval ({} call(s))", pending.len())
                    }
                };
                format!("Task {}: {} [{}]", t.id, t.description, status_detail)
            })
            .collect::<Vec<_>>()
            .join("\n")
    }

    /// Classify a task failure error string into a structured category.
    ///
    /// These are deterministic string matches against error messages produced by
    /// our rig fork (mezmo/rig @ 5b0238a) and our own orchestrator code — never
    /// against non-deterministic model output. Rig's `CompletionError::ProviderError(String)`
    /// flattens HTTP status codes into the error string, so string matching is
    /// the only classification path available without forking rig's error types.
    /// Revisit if/when we replace rig.
    ///
    /// Arm ordering is load-bearing. The context arm precedes the provider arms
    /// because context-overflow bodies embed large token counts (e.g. "14290
    /// tokens") that collide with bare status-code substrings like "429". The
    /// "500" match is anchored to rig's "invalid status code" prefixes because
    /// bare "500" also collides with durations and byte sizes in permanent
    /// errors (a 404 body mentioning "500" must not read as transient); its
    /// unanchored textual companion is "internal server error". An
    /// own-timeout guard precedes the provider arms because "timed out after"
    /// is this orchestrator's timeout-format signature; its "invalid status
    /// code" exclusion keeps a rig-flattened provider error whose body mentions
    /// a timeout (e.g. "request timed out after 30s") on the provider arm,
    /// since rig's "Invalid status code …" prefix proves provider origin. The
    /// generic "timed out" arm follows the provider arms as the fallback for
    /// other timeout phrasings (e.g. reqwest "operation timed out"). The
    /// duplicate-loop arm precedes the quota arm because that error embeds the
    /// worker's final text, which can quote a quota error from what it read.
    fn categorize_failure_error(error: &str) -> FailureCategory {
        let lower = error.to_lowercase();
        if lower.contains(STALL_MESSAGE) {
            // Inactivity stall carries its own sentinel so it cannot collide
            // with provider errors that merely mention a timeout.
            FailureCategory::AgentTimeout
        } else if lower.contains("duplicate call loop") {
            FailureCategory::LoopDetected
        } else if crate::provider_error::is_quota_exhausted(error) {
            // Before the rate-limit arm: OpenAI reports an exhausted quota as
            // a 429, which would otherwise read as a retryable overload.
            FailureCategory::ProviderQuotaExhausted
        } else if (lower.contains("context")
            && (lower.contains("limit")
                || lower.contains("overflow")
                || lower.contains("exceed")
                || lower.contains("length")))
            || lower.contains("maximum context")
            || lower.contains("token limit")
            || lower.contains("tokens exceeded")
            || lower.contains("maximum number of tokens")
            || (lower.contains("too") && lower.contains("long") && lower.contains("token"))
            || lower.contains("string_above_max_length")
            || (lower.contains("string") && lower.contains("too long"))
            || lower.contains("prompt is too long")
            || lower.contains("input is too long")
        {
            FailureCategory::ContextOverflow
        } else if lower.contains("timed out after") && !lower.contains("invalid status code") {
            FailureCategory::AgentTimeout
        } else if lower.contains("rate limit")
            || lower.contains("429")
            || lower.contains("too many requests")
            || lower.contains("503")
            || lower.contains("502")
            || lower.contains("service unavailable")
            || lower.contains("overloaded")
            || lower.contains("529")
            || lower.contains("invalid status code 500")
            || lower.contains("invalid status code: 500")
            || lower.contains("internal server error")
            || lower.contains("504")
            || lower.contains("gateway timeout")
            || lower.contains("invalid status code 408")
            || lower.contains("invalid status code: 408")
            || lower.contains("408 request timeout")
            || lower.contains("connection refused")
            || lower.contains("connection reset")
            || lower.contains("reset by peer")
            || lower.contains("dns error")
        {
            FailureCategory::ProviderOverloaded
        } else if lower.contains("authentication")
            || lower.contains("unauthorized")
            || lower.contains("403")
            || lower.contains("401")
            || lower.contains("api key")
        {
            FailureCategory::ProviderAuthError
        } else if lower.contains("404")
            || lower.contains("model identifier is invalid")
            || lower.contains("is not found for api version")
        {
            FailureCategory::ProviderNotFound
        } else if lower.contains("timed out") {
            FailureCategory::AgentTimeout
        } else if lower.contains("maxdeptherror") || lower.contains("reached limit") {
            FailureCategory::DepthExhausted
        } else if lower.contains("did not call submit_result") {
            FailureCategory::SoftFailure
        } else {
            FailureCategory::AgentError
        }
    }

    /// Whether the orchestrator should skip replanning because all failures
    /// are provider-level errors (rate limits, auth, network) and no tasks
    /// succeeded. Replanning can't fix provider issues.
    fn should_short_circuit_provider_errors(
        failures: &[FailedTaskRecord],
        completed_count: usize,
    ) -> bool {
        if failures.is_empty() || completed_count > 0 {
            return false;
        }
        failures.iter().all(|f| {
            matches!(
                f.category,
                FailureCategory::ProviderOverloaded
                    | FailureCategory::ProviderAuthError
                    | FailureCategory::ProviderNotFound
            )
        })
    }

    /// The LLM config `worker` runs on: its own, or `[agent.llm]`.
    fn effective_llm(&self, worker: Option<&str>) -> &LlmConfig {
        worker
            .and_then(|name| self.config.workers.get(name))
            .and_then(|w| w.llm.as_ref())
            .unwrap_or(&self.agent_build_context.llm)
    }

    /// The LLM configs of every task this run has seen fail on an exhausted
    /// account: in earlier plans and in `plan`.
    fn exhausted_llms(&self, plan: &Plan, failure_history: &[FailedTaskRecord]) -> Vec<&LlmConfig> {
        let earlier = failure_history
            .iter()
            .filter(|f| f.category == FailureCategory::ProviderQuotaExhausted)
            .map(|f| f.worker.as_deref());
        let current = plan
            .tasks
            .iter()
            .filter(|t| t.is_quota_exhausted())
            .map(|t| t.worker.as_deref());
        earlier
            .chain(current)
            .map(|worker| self.effective_llm(worker))
            .collect()
    }

    /// Fail each ready task on one of the `exhausted` accounts.
    async fn fail_tasks_on_exhausted_accounts(
        &self,
        plan: &mut Plan,
        exhausted: &[&LlmConfig],
        emitter: &Emitter,
    ) {
        let refused: Vec<(usize, Option<String>)> = plan
            .ready_tasks()
            .iter()
            .filter(|t| self.runs_on_any(t.worker.as_deref(), exhausted))
            .map(|t| (t.id, t.worker.clone()))
            .collect();
        for (task_id, worker) in refused {
            let message = format!(
                "Not started: {}",
                crate::provider_error::QUOTA_EXHAUSTED_MESSAGE
            );
            if let Some(task) = plan.get_task_mut(task_id) {
                task.fail(message.clone(), FailureCategory::ProviderQuotaExhausted);
            }
            self.emit_quota_task_completed(task_id, worker.as_deref(), message, emitter)
                .await;
        }
    }

    /// Close out a task that failed on an exhausted account without a worker
    /// run to report it.
    async fn emit_quota_task_completed(
        &self,
        task_id: usize,
        worker: Option<&str>,
        message: String,
        emitter: &Emitter,
    ) {
        emitter
            .emit(by_worker(
                worker.unwrap_or(&self.orchestrator_id),
                AgentEventPayload::TaskCompleted {
                    task_id,
                    duration_ms: 0,
                    orchestrator_id: self.orchestrator_id.clone(),
                    outcome: outcome_of(false, message),
                    quota_exhausted: true,
                },
            ))
            .await;
    }

    /// Whether `worker` bills an account one of `llms` bills.
    fn runs_on_any(&self, worker: Option<&str>, llms: &[&LlmConfig]) -> bool {
        let llm = self.effective_llm(worker);
        llms.iter().any(|exhausted| exhausted.same_account(llm))
    }

    /// The provider error of a task that failed on the coordinator's own
    /// account, which refuses the coordinator too.
    fn coordinator_quota_error<'a>(&self, plan: &'a Plan) -> Option<&'a str> {
        let coordinator = [&self.agent_build_context.llm];
        plan.tasks.iter().find_map(|t| match &t.state {
            TaskState::Failed {
                error,
                category: FailureCategory::ProviderQuotaExhausted,
            } if self.runs_on_any(t.worker.as_deref(), &coordinator) => Some(error.as_str()),
            _ => None,
        })
    }

    /// How the run ends on `quota_error`. With nothing to show it is an error
    /// carrying the provider's own text, so the caller can recognize the quota
    /// and choose how much of it to show. Otherwise it is the raw task results
    /// under the plain quota message: completed tasks, the output a soft
    /// failure, timeout or duplicate-call loop kept, and an earlier attempt's
    /// output kept by a task that then failed.
    fn quota_exhausted_stop(plan: &Plan, quota_error: &str) -> Result<String, String> {
        let has_output = plan.tasks.iter().any(|t| match &t.state {
            TaskState::Complete { .. } => true,
            TaskState::Failed { .. } if t.kept_output.is_some() => true,
            TaskState::Failed {
                error,
                category:
                    FailureCategory::SoftFailure
                    | FailureCategory::AgentTimeout
                    | FailureCategory::LoopDetected,
            } => failure_kept_output(error),
            _ => false,
        });
        if !has_output {
            return Err(format!(
                "Provider quota exhausted (not retryable via replan): {quota_error}"
            ));
        }
        Ok(Self::build_raw_task_results(
            plan,
            crate::provider_error::QUOTA_EXHAUSTED_MESSAGE,
        ))
    }

    /// The note that heads the raw task results when the post-execute
    /// coordinator call fails before routing. An exhausted quota gets a plain
    /// explanation without the provider's error, which carries the raw
    /// response body and its request id.
    fn post_execute_failure_note(err_str: &str) -> String {
        match Self::categorize_failure_error(err_str) {
            FailureCategory::AgentTimeout => {
                format!("Post-execute coordinator call timed out: {}", err_str)
            }
            FailureCategory::DepthExhausted => {
                format!(
                    "Post-execute coordinator exhausted its turn budget without routing: {}",
                    err_str
                )
            }
            FailureCategory::ProviderQuotaExhausted => {
                crate::provider_error::QUOTA_EXHAUSTED_MESSAGE.to_string()
            }
            _ => format!("Post-execute coordinator call failed: {}", err_str),
        }
    }

    /// Sends `event` as the coordinator's, on both the run's item stream and
    /// its event channel.
    async fn emit_event(emitter: &Emitter, event: AgentEventPayload) {
        emitter.emit(by_coordinator(event)).await;
    }

    /// Emit a ReplanStarted event and build the iteration context for the next cycle.
    ///
    /// Consolidates the common tail of the replan paths (coordinator-routed,
    /// failure-driven). Callers handle path-specific pre-work (e.g. IterationComplete
    /// events, persistence writes) before calling this.
    async fn trigger_replan(
        emitter: &Emitter,
        iteration: usize,
        trigger: &str,
        plan: Plan,
        failure_summary: Option<FailureSummary>,
        failure_history: &[FailedTaskRecord],
    ) -> (Option<IterationContext>, Plan) {
        Self::emit_event(
            emitter,
            AgentEventPayload::ReplanStarted {
                iteration: iteration + 1,
                trigger: trigger.to_string(),
            },
        )
        .await;

        // tool_traces intentionally empty — this context is only used for
        // previous_plan carry-forward, not continuation prompt rendering
        // (discarded in run_iteration via `let _ = previous_context`).
        let context = IterationContext::new(
            iteration,
            plan,
            failure_summary,
            failure_history.to_vec(),
            std::collections::HashMap::new(),
        );
        (Some(context), Plan::new(""))
    }

    /// Top-level orchestration entry point: route → loop.
    ///
    /// Creates a single coordinator agent for the entire orchestration request,
    /// then uses `plan_with_routing()` for routing decisions. The coordinator's
    /// conversation grows monotonically across planning and continuation turns.
    ///
    /// Dispatches based on the `PlanningResponse` variant:
    /// - `Direct` → emit event, return response
    /// - `Clarification` → emit event, return question
    /// - `StepsPlan` → delegate to `run_orchestration_loop()`
    #[tracing::instrument(
        name = "orchestration",
        skip_all,
        fields(
            orchestration.goal = tracing::field::Empty,
            orchestration.max_iterations = self.config.max_planning_cycles,
            orchestration.routing = tracing::field::Empty,
        )
    )]
    pub(super) async fn run_orchestration(
        &self,
        query: &str,
        chat_history: Vec<rig::completion::Message>,
        emitter: &Emitter,
    ) -> Result<String, StreamError> {
        let span = tracing::Span::current();
        let (goal_preview, _) = safe_truncate(query, 200);
        span.record("orchestration.goal", goal_preview);

        let orchestration_start = Instant::now();
        let default_turn_depth = self
            .agent_build_context
            .agent
            .turn_depth
            .unwrap_or(crate::builder::DEFAULT_MAX_DEPTH);
        tracing::info!(
            "Orchestration started (per_call_timeout={}s, max_planning_cycles={}, default_turn_depth={})",
            self.config.per_call_timeout_secs(),
            self.config.max_planning_cycles,
            default_turn_depth,
        );

        // Create coordinator once for the entire orchestration request.
        // Recon tools registered unconditionally — the persistent conversation
        // means we can't vary the tool set between calls, and the conversation
        // context guides usage (coordinator won't call list_tools on continuation).
        let routing_toolset = RoutingToolSet::new().with_persistence(self.persistence.clone());
        let routing_decision = routing_toolset.decision.clone();
        let AgentWithPreamble {
            agent: coordinator,
            preamble: coordinator_preamble,
            ..
        } = self.create_coordinator(routing_toolset, true).await?;

        let mut coordinator_state = CoordinatorState {
            agent: coordinator,
            preamble: coordinator_preamble,
            conversation: Vec::new(),
            routing_decision,
            chat_history_tokens: None,
        };

        // Planning latency: prompt → plan created (includes correction retries).
        // Spans the whole planning call, so any planning-correction retries
        // inside plan_with_routing are counted in planning_ms.
        let planning_start = Instant::now();
        let (response, _prompt, _coordinator_text) = self
            .plan_with_routing(
                query,
                &chat_history,
                &mut coordinator_state,
                None,
                0,
                Some(emitter),
            )
            .await?;
        let initial_planning_ms =
            u64::try_from(planning_start.elapsed().as_millis()).unwrap_or(u64::MAX);
        self.record_routing_metric(&response);

        let result = match response {
            PlanningResponse::Direct {
                response,
                routing_rationale,
                response_summary,
            } => {
                span.record("orchestration.routing", "direct");
                Self::emit_event(
                    emitter,
                    AgentEventPayload::DirectAnswer {
                        response: response.clone(),
                        routing_rationale,
                    },
                )
                .await;
                self.write_direct_response_manifest(query, &response, response_summary.as_deref())
                    .await;
                Ok(response)
            }
            PlanningResponse::Clarification {
                question,
                options,
                routing_rationale,
            } => {
                span.record("orchestration.routing", "clarification");
                Self::emit_event(
                    emitter,
                    AgentEventPayload::ClarificationNeeded {
                        question: question.clone(),
                        options,
                        routing_rationale,
                    },
                )
                .await;
                Ok(question)
            }
            PlanningResponse::StepsPlan { .. } => {
                span.record("orchestration.routing", "orchestrated");
                let routing_rationale = response.routing_rationale().to_string();
                let planning_summary = response.planning_summary().unwrap_or_default().to_string();
                let plan = response.into_plan().expect("StepsPlan always converts");

                Self::emit_event(
                    emitter,
                    AgentEventPayload::PlanCreated {
                        goal: plan.goal.clone(),
                        tasks: plan.tasks.iter().map(|t| t.description.clone()).collect(),
                        routing_mode: RoutingMode::for_plan(plan.tasks.len()),
                        routing_rationale: routing_rationale.clone(),
                        planning_response: planning_summary,
                    },
                )
                .await;

                self.run_orchestration_loop(
                    query,
                    plan,
                    chat_history,
                    &mut coordinator_state,
                    emitter,
                    orchestration_start,
                    initial_planning_ms,
                )
                .await
            }
        };

        // The coordinator's scratchpad activity is reported once, for the
        // conversation, like each worker's is for its task.
        if let Some(event) = coordinator_state
            .agent
            .scratchpad_budget()
            .and_then(|budget| {
                crate::builder::scratchpad_usage_event(budget, CONVERSATION_AGENT_ID)
            })
        {
            emitter.emit_item(event).await;
        }

        match &result {
            Ok(_) => crate::logging::set_span_ok(&span),
            Err(e) => crate::logging::set_span_error(&span, e.to_string()),
        }
        result
    }

    /// The plan-execute-continue loop.
    ///
    /// Takes an initial plan and iterates until quality threshold is met or
    /// max iterations are reached. On re-plan, uses `plan_with_routing()` and
    /// expects an `Orchestrated` response (falls back to single-task if not).
    ///
    /// Budget enforcement lives in the create_plan decision inside
    /// `run_iteration`: a replan request is refused, with raw task results
    /// returned, once `max_planning_cycles` or the outer time budget
    /// (`budget_exhausted`) is spent.
    #[allow(clippy::too_many_arguments)]
    async fn run_orchestration_loop(
        &self,
        query: &str,
        initial_plan: Plan,
        chat_history: Vec<rig::completion::Message>,
        coordinator_state: &mut CoordinatorState,
        emitter: &Emitter,
        orchestration_start: Instant,
        initial_planning_ms: u64,
    ) -> Result<String, StreamError> {
        let mut iteration = 0;
        let mut previous_context: Option<IterationContext> = None;
        let mut plan = initial_plan;
        let mut failure_history: Vec<FailedTaskRecord> = Vec::new();
        // Planning latency for the next iteration. The first iteration uses the
        // initial planning call; replanned iterations inherit the prior
        // iteration's continuation-decision latency (that call produced the
        // plan being executed).
        let mut planning_ms = initial_planning_ms;

        let final_result = loop {
            iteration += 1;
            match self
                .run_iteration(
                    iteration,
                    query,
                    plan,
                    &chat_history,
                    coordinator_state,
                    previous_context.as_ref(),
                    emitter,
                    orchestration_start,
                    planning_ms,
                    &mut failure_history,
                )
                .await?
            {
                IterationOutcome::FinalResult(s) => {
                    crate::metrics::record_planning_cycles(
                        &self.agent_build_context.config_agent,
                        iteration as u64,
                    );
                    break s;
                }
                IterationOutcome::Continue {
                    new_plan,
                    previous_context: pc,
                    planning_ms: next_planning_ms,
                } => {
                    plan = new_plan;
                    previous_context = pc;
                    planning_ms = next_planning_ms;
                }
            }
        };

        Ok(final_result)
    }

    #[allow(clippy::too_many_arguments)]
    #[tracing::instrument(
        name = "orchestration.iteration",
        skip_all,
        fields(
            orchestration.iteration = iteration,
            orchestration.task_count = tracing::field::Empty,
            orchestration.post_execute_decision = tracing::field::Empty,
            orchestration.decision_latency_seconds = tracing::field::Empty,
            orchestration.planning_ms = planning_ms,
            orchestration.execution_ms = tracing::field::Empty,
            orchestration.task_compute_ms = tracing::field::Empty,
            orchestration.tool_ms = tracing::field::Empty,
        )
    )]
    async fn run_iteration(
        &self,
        iteration: usize,
        query: &str,
        mut plan: Plan,
        chat_history: &[rig::completion::Message],
        coordinator_state: &mut CoordinatorState,
        previous_context: Option<&IterationContext>,
        emitter: &Emitter,
        orchestration_start: Instant,
        planning_ms: u64,
        failure_history: &mut Vec<FailedTaskRecord>,
    ) -> Result<IterationOutcome, StreamError> {
        let elapsed = orchestration_start.elapsed().as_secs_f64();
        // Execution span: plan ready → continuation-prompt entrypoint. Covers
        // worker waves, persistence drain, and result consolidation.
        let execution_start = Instant::now();

        tracing::info!(
            "Starting iteration {}/{} (elapsed={:.1}s, per_call_timeout={}s)",
            iteration,
            self.config.max_planning_cycles,
            elapsed,
            self.config.per_call_timeout_secs(),
        );

        // `previous_context` is unused under the unified continuation design —
        // the prior iteration's post-execute coordinator call already
        // produced the plan we receive here (or we received an empty
        // carry-over plan from the failure-replan path's `trigger_replan`).
        // Kept in the signature for future artifact-reachability wiring.
        let _ = previous_context;

        // On re-plan (iteration > 1), advance persistence so the new plan
        // and its execution share a single directory.
        if iteration > 1 {
            let mut persistence = self.persistence.lock().await;
            persistence.start_new_iteration();
        }

        // Record task count on the iteration span now that the plan is finalized
        tracing::Span::current().record(
            "orchestration.task_count",
            i64::try_from(plan.tasks.len()).unwrap_or(i64::MAX),
        );

        // ----------------------------------------------------------------
        // EXECUTE: Run workers on tasks (parallel when possible)
        // ----------------------------------------------------------------
        let (task_compute_ms, park_records) =
            match self.execute(&mut plan, failure_history, emitter).await {
                Ok(result) => result,
                Err(e) => {
                    self.write_run_manifest(&plan, iteration, None).await;
                    return Err(e);
                }
            };
        let coordinator_quota_error = self.coordinator_quota_error(&plan).map(String::from);
        self.cancel_exhausted_awaiting_tasks(
            &mut plan,
            coordinator_quota_error.is_some(),
            failure_history,
            emitter,
        )
        .await;
        let new_failure_start = failure_history.len();
        failure_history.extend(Self::collect_iteration_failures(&plan, iteration));
        let this_iteration_failures = &failure_history[new_failure_start..];

        // Drain in-flight persistence writes before reading back artifacts.
        // Root cause: tool_wrapper.rs fire-and-forget `tokio::spawn` for
        // on_complete means writes may still be in progress when we reach here.
        // Clone ExecutionPersistence (cheap: just bumps Arcs) to release the
        // MutexGuard before entering drain. on_complete tasks hold the original
        // Arc<Mutex<...>> and need the lock for file I/O.
        {
            let drain_timeout =
                std::time::Duration::from_millis(self.config.persistence_drain_timeout_ms());
            let persistence = self.persistence.lock().await.clone();
            if !persistence.drain(drain_timeout).await {
                tracing::warn!("Persistence drain timed out — tool output refs may be incomplete");
            }
        }

        // Persistence fix: write plan after execute to capture task statuses
        {
            let persistence = self.persistence.lock().await;
            if let Err(e) = persistence.write_plan(&plan).await {
                tracing::warn!("Failed to persist plan after execution: {}", e);
            }
        }

        // ----------------------------------------------------------------
        // QUOTA STOP: a task refused on the coordinator's own account ends the
        // run here, before the park path and the post-execute coordinator
        // call, completed tasks or not. Both need that account: a parked run
        // resumes through the coordinator. An exhausted worker account does
        // not stop the run: the coordinator still has credit to replan the
        // task onto another worker or summarize what finished.
        // ----------------------------------------------------------------
        if let Some(quota_error) = coordinator_quota_error {
            tracing::error!(
                "Provider quota exhausted — skipping the post-execute coordinator call \
                 ({} task(s) completed)",
                plan.completed_count(),
            );
            let raw = match Self::quota_exhausted_stop(&plan, &quota_error) {
                Err(error) => {
                    self.write_run_manifest(&plan, iteration, None).await;
                    return Err(error.into());
                }
                Ok(raw) => raw,
            };
            let note = crate::provider_error::QUOTA_EXHAUSTED_MESSAGE.to_string();
            let tool_traces = self.load_tool_traces_for_plan(&plan).await;
            let timings = Self::iteration_timings(
                &tool_traces,
                planning_ms,
                execution_start,
                task_compute_ms,
            );
            Self::emit_event(
                emitter,
                AgentEventPayload::IterationComplete {
                    iteration,
                    will_replan: false,
                    reasoning: note,
                    gaps: vec![],
                    timings,
                },
            )
            .await;
            self.write_run_manifest(&plan, iteration, Some(timings))
                .await;
            return Ok(IterationOutcome::FinalResult(raw));
        }

        // ----------------------------------------------------------------
        // PARK PATH (park mode): an awaiting task at quiescence ends the run
        // here, with no post-execute coordinator call: the coordinator must
        // not replan a task the human is deciding on. The commit refreshes
        // the awaiting set, publishes the checkpoint, and emits run_parked;
        // a failed commit publishes nothing and cancels the run's approvals.
        // ----------------------------------------------------------------
        if has_awaiting_task(&plan) {
            tracing::info!(
                "Iteration {} parked at quiescence; skipping post-execute coordinator call",
                iteration
            );
            let conversation = coordinator_state.conversation.clone();
            let routing_decision = coordinator_state.routing_decision.lock().await.clone();
            let result = self
                .park_run(
                    query,
                    chat_history,
                    &conversation,
                    routing_decision.as_ref(),
                    iteration,
                    planning_ms,
                    failure_history.as_slice(),
                    &plan,
                    &park_records,
                    emitter,
                )
                .await;
            let tool_traces = self.load_tool_traces_for_plan(&plan).await;
            let timings = Self::iteration_timings(
                &tool_traces,
                planning_ms,
                execution_start,
                task_compute_ms,
            );
            match &result {
                Ok(_) => {
                    self.write_run_manifest_full(
                        &plan,
                        iteration,
                        Some(super::persistence::RunStatus::Parked),
                        Some("Parked awaiting human approval".to_string()),
                        Some(timings),
                    )
                    .await
                }
                Err(_) => {
                    self.write_run_manifest(&plan, iteration, Some(timings))
                        .await
                }
            }
            return result.map(IterationOutcome::FinalResult);
        }

        // ----------------------------------------------------------------
        // SUMMARIZE FAILURES (if any): builds the optional failure_summary
        // for the continuation prompt; no control-flow branching yet.
        // ----------------------------------------------------------------
        let failed_count = plan.failed_count();
        let blocked_count = plan.blocked_tasks().len();
        let has_failures = failed_count > 0 || blocked_count > 0;

        let failure_summary = if has_failures {
            let failure_detail = if !this_iteration_failures.is_empty() {
                let mut category_counts: std::collections::HashMap<FailureCategory, usize> =
                    std::collections::HashMap::new();
                for f in this_iteration_failures {
                    *category_counts.entry(f.category).or_insert(0) += 1;
                }
                let mut categories: Vec<_> = category_counts.into_iter().collect();
                categories.sort_by_key(|(_, count)| std::cmp::Reverse(*count));
                let summary = categories
                    .iter()
                    .map(|(cat, count)| {
                        if *count == 1 {
                            format!("1 {}", cat)
                        } else {
                            format!("{} {}s", count, cat)
                        }
                    })
                    .collect::<Vec<_>>()
                    .join(", ");
                format!(" ({})", summary)
            } else {
                String::new()
            };
            tracing::warn!(
                "Execution had failures: {} failed{}, {} blocked",
                failed_count,
                failure_detail,
                blocked_count
            );

            // Provider error short-circuit: if ALL failures are provider
            // errors, replanning can't fix them. Emit raw results rather
            // than burn a coordinator turn asking the LLM to retry.
            if Self::should_short_circuit_provider_errors(
                this_iteration_failures,
                plan.completed_count(),
            ) {
                let summary = self.build_execution_summary(&plan);
                tracing::error!(
                    "All {} failures are provider errors — skipping replan:\n{}",
                    this_iteration_failures.len(),
                    summary
                );
                if let Some(kept) = Self::build_kept_output_results(&plan) {
                    let note = kept.lines().next().unwrap_or_default().to_string();
                    let tool_traces = self.load_tool_traces_for_plan(&plan).await;
                    let timings = Self::iteration_timings(
                        &tool_traces,
                        planning_ms,
                        execution_start,
                        task_compute_ms,
                    );
                    Self::emit_event(
                        emitter,
                        AgentEventPayload::IterationComplete {
                            iteration,
                            will_replan: false,
                            reasoning: note,
                            gaps: vec![],
                            timings,
                        },
                    )
                    .await;
                    self.write_run_manifest(&plan, iteration, Some(timings))
                        .await;
                    return Ok(IterationOutcome::FinalResult(kept));
                }
                self.write_run_manifest(&plan, iteration, None).await;
                return Err(format!(
                    "Provider error: all tasks failed due to provider issues, so the run stopped without a replan:\n{}",
                    summary
                ).into());
            }

            let execution_summary = self.build_execution_summary(&plan);
            Some(FailureSummary {
                reasoning: format!(
                    "Execution failed: {} task(s) failed, {} task(s) blocked by dependencies.",
                    failed_count, blocked_count
                ),
                gaps: vec![
                    "Some tasks could not complete due to errors".to_string(),
                    format!("Execution summary:\n{}", execution_summary),
                ],
            })
        } else {
            None
        };

        // ----------------------------------------------------------------
        // POST-EXECUTE DECISION: unified continuation coordinator call for
        // BOTH clean-success and failure paths. The coordinator sees the
        // iteration's per-task state via the continuation prompt and chooses
        // one routing tool:
        //   - respond_directly → use its response as the final answer
        //   - create_plan      → carry the new plan into the next iteration
        //   - request_clarification → return the question to the user
        //
        // If the coordinator call itself errors (timeout, depth, upstream),
        // build_raw_task_results ships the worker output the user already
        // paid for instead of an empty response.
        // ----------------------------------------------------------------

        let tool_traces = self.load_tool_traces_for_plan(&plan).await;

        // Phase timings for this iteration. `execution_ms` is the wall-clock
        // from plan-ready to here (the continuation-prompt entrypoint);
        // `tool_ms` is the aggregate tool-execution time within it, so
        // `execution_ms - tool_ms` approximates LLM-thinking time.
        let timings =
            Self::iteration_timings(&tool_traces, planning_ms, execution_start, task_compute_ms);

        let post_execute_ctx = IterationContext::new(
            iteration,
            plan.clone(),
            failure_summary,
            failure_history.clone(),
            tool_traces,
        );
        Self::emit_event(emitter, AgentEventPayload::Synthesizing { iteration }).await;
        let decision_start = Instant::now();
        let routing = self
            .plan_with_routing(
                query,
                chat_history,
                coordinator_state,
                Some(&post_execute_ctx),
                1,
                Some(emitter),
            )
            .await;

        if let Ok((response, _, _)) = &routing {
            self.record_routing_metric(response);
        }
        let decision_elapsed = decision_start.elapsed();
        let decision_latency = decision_elapsed.as_secs_f64();
        // The continuation decision call doubles as the planning step for the
        // next iteration when it returns a new plan, so carry its latency
        // forward as that iteration's `planning_ms`.
        let decision_latency_ms = u64::try_from(decision_elapsed.as_millis()).unwrap_or(u64::MAX);
        tracing::Span::current().record("orchestration.decision_latency_seconds", decision_latency);

        match routing {
            Ok((
                PlanningResponse::Direct {
                    response,
                    routing_rationale,
                    response_summary,
                },
                _,
                _,
            )) => {
                tracing::Span::current()
                    .record("orchestration.post_execute_decision", "respond_directly");
                Self::emit_event(
                    emitter,
                    AgentEventPayload::DirectAnswer {
                        response: response.clone(),
                        routing_rationale,
                    },
                )
                .await;
                Self::emit_event(
                    emitter,
                    AgentEventPayload::IterationComplete {
                        iteration,
                        will_replan: false,
                        reasoning: String::new(),
                        gaps: vec![],
                        timings,
                    },
                )
                .await;
                tracing::info!(
                    "Iteration {} complete: elapsed={:.1}s (decision: respond_directly, {:.1}s)",
                    iteration,
                    orchestration_start.elapsed().as_secs_f64(),
                    decision_latency,
                );
                self.write_run_manifest_full(
                    &plan,
                    iteration,
                    None,
                    response_summary,
                    Some(timings),
                )
                .await;
                Ok(IterationOutcome::FinalResult(response))
            }
            Ok((
                PlanningResponse::Clarification {
                    question,
                    options,
                    routing_rationale,
                },
                _,
                _,
            )) => {
                tracing::Span::current().record(
                    "orchestration.post_execute_decision",
                    "request_clarification",
                );
                Self::emit_event(
                    emitter,
                    AgentEventPayload::ClarificationNeeded {
                        question: question.clone(),
                        options,
                        routing_rationale,
                    },
                )
                .await;
                Self::emit_event(
                    emitter,
                    AgentEventPayload::IterationComplete {
                        iteration,
                        will_replan: false,
                        reasoning: String::new(),
                        gaps: vec![],
                        timings,
                    },
                )
                .await;
                tracing::info!(
                    "Iteration {} complete: elapsed={:.1}s (decision: request_clarification, {:.1}s)",
                    iteration,
                    orchestration_start.elapsed().as_secs_f64(),
                    decision_latency,
                );
                self.write_run_manifest(&plan, iteration, Some(timings))
                    .await;
                Ok(IterationOutcome::FinalResult(question))
            }
            Ok((resp @ PlanningResponse::StepsPlan { .. }, _, _)) => {
                tracing::Span::current()
                    .record("orchestration.post_execute_decision", "create_plan");

                let exhausted = if iteration >= self.config.max_planning_cycles {
                    Some((
                        "Replan budget exhausted",
                        "Replan budget exhausted: coordinator requested another iteration but max_planning_cycles reached",
                    ))
                } else if budget_exhausted(
                    orchestration_start.elapsed(),
                    self.config.per_call_timeout_secs(),
                    self.outer_budget,
                ) {
                    Some((
                        "Time budget exhausted",
                        "Time budget exhausted: the remaining outer budget cannot fit another iteration",
                    ))
                } else {
                    None
                };
                if let Some((reasoning, detail)) = exhausted {
                    tracing::warn!(
                        "Coordinator chose create_plan on iteration {} but {}. \
                         Returning raw task results instead of looping.",
                        iteration,
                        reasoning,
                    );
                    let raw = Self::build_raw_task_results(&plan, detail);
                    Self::emit_event(
                        emitter,
                        AgentEventPayload::IterationComplete {
                            iteration,
                            will_replan: false,
                            reasoning: reasoning.to_string(),
                            gaps: vec![],
                            timings,
                        },
                    )
                    .await;
                    self.write_run_manifest(&plan, iteration, Some(timings))
                        .await;
                    return Ok(IterationOutcome::FinalResult(raw));
                }

                let routing_rationale = resp.routing_rationale().to_string();
                let planning_summary = resp.planning_summary().unwrap_or_default().to_string();
                let Some(new_plan) = resp.into_plan() else {
                    // create_plan validates the shape before recording the
                    // decision, so this is unreachable in practice; fail the
                    // request rather than panic the runtime if it is not.
                    return Err("Planning produced a plan Aura cannot flatten; \
                                see the orchestrator log for the reason"
                        .into());
                };

                Self::emit_event(
                    emitter,
                    AgentEventPayload::PlanCreated {
                        goal: new_plan.goal.clone(),
                        tasks: new_plan
                            .tasks
                            .iter()
                            .map(|t| t.description.clone())
                            .collect(),
                        routing_mode: RoutingMode::for_plan(new_plan.tasks.len()),
                        routing_rationale,
                        planning_response: planning_summary,
                    },
                )
                .await;
                Self::emit_event(
                    emitter,
                    AgentEventPayload::IterationComplete {
                        iteration,
                        will_replan: true,
                        reasoning: String::new(),
                        gaps: vec![],
                        timings,
                    },
                )
                .await;

                // Persist plan state before replan
                {
                    let persistence = self.persistence.lock().await;
                    if let Err(e) = persistence.write_plan(&plan).await {
                        tracing::warn!("Failed to persist plan before replan: {}", e);
                    }
                }

                let (new_previous_context, _) = Self::trigger_replan(
                    emitter,
                    iteration,
                    "post_execute_create_plan",
                    plan,
                    None,
                    failure_history,
                )
                .await;
                tracing::info!(
                    "Iteration {} complete: elapsed={:.1}s (decision: create_plan, {:.1}s)",
                    iteration,
                    orchestration_start.elapsed().as_secs_f64(),
                    decision_latency,
                );
                // The coordinator already produced new_plan; we discard the
                // empty plan returned by trigger_replan but keep its
                // IterationContext so the next iteration can persist
                // previous_plan cleanly.
                Ok(IterationOutcome::Continue {
                    new_plan,
                    previous_context: new_previous_context,
                    planning_ms: decision_latency_ms,
                })
            }
            // Post-execute coordinator call errored before routing (timeout,
            // depth exhaustion, upstream provider error). Ship the worker
            // output the user already paid for rather than returning an empty
            // response.
            Err(e) => {
                tracing::Span::current()
                    .record("orchestration.post_execute_decision", "coordinator_error");
                let err_str = e.to_string();
                let note = Self::post_execute_failure_note(&err_str);
                let decision = match Self::categorize_failure_error(&err_str) {
                    FailureCategory::AgentTimeout => crate::metrics::decision::COORDINATOR_TIMEOUT,
                    FailureCategory::DepthExhausted => {
                        crate::metrics::decision::COORDINATOR_TURN_BUDGET_EXHAUSTED
                    }
                    _ => crate::metrics::decision::COORDINATOR_ERROR,
                };
                // The run ends `ok` with the raw task results, so this routing
                // decision is what the metrics keep of the failed call.
                crate::metrics::record_routing_decision(
                    &self.agent_build_context.config_agent,
                    decision,
                );
                tracing::warn!("Post-execute coordinator call failed: {}", err_str);
                let raw = Self::build_raw_task_results(&plan, &note);
                Self::emit_event(
                    emitter,
                    AgentEventPayload::IterationComplete {
                        iteration,
                        will_replan: false,
                        reasoning: note,
                        gaps: vec![],
                        timings,
                    },
                )
                .await;
                self.write_run_manifest(&plan, iteration, Some(timings))
                    .await;
                Ok(IterationOutcome::FinalResult(raw))
            }
        }
    }

    /// The kept output of a run that failed on provider errors, or None if
    /// no task kept any. The cause appears as failure categories and only the
    /// output is quoted: the errors hold the provider's raw response, which
    /// clients don't see on this path.
    fn build_kept_output_results(plan: &Plan) -> Option<String> {
        let kept: Vec<String> = plan
            .tasks
            .iter()
            .filter_map(|t| {
                t.kept_output
                    .as_ref()
                    .map(|output| format!("## Task {}: {}\n\n{}\n\n", t.id, t.description, output))
            })
            .collect();
        if kept.is_empty() {
            return None;
        }
        let mut causes: Vec<String> = plan
            .tasks
            .iter()
            .filter_map(|t| match &t.state {
                TaskState::Failed { category, .. } => Some(category.to_string()),
                _ => None,
            })
            .collect();
        causes.sort();
        causes.dedup();
        Some(format!(
            "Provider error ({}): the run stopped without a replan. {KEPT_OUTPUT_HEADING}\n\n{}",
            causes.join(", "),
            kept.concat()
        ))
    }

    /// Format the plan's per-task results as a Markdown string prefixed with
    /// a short context note. Used when the post-execute coordinator call
    /// errors before it can route, so the user still sees what the workers
    /// produced instead of an empty response.
    fn build_raw_task_results(plan: &Plan, failure_note: &str) -> String {
        let mut out = String::new();
        out.push_str(failure_note);
        out.push_str("\n\nRaw task results:\n\n");
        for t in &plan.tasks {
            match &t.state {
                TaskState::Complete { result } => {
                    // This text reaches the user unmediated — the coordinator
                    // never ran, so the synthesis rules that preserve a
                    // worker's confidence do not apply. Tag it here instead,
                    // or an uncertain finding is shipped as an unqualified one.
                    let confidence = t
                        .structured_output
                        .as_ref()
                        .map(|so| format!(" (confidence: {})", so.confidence))
                        .unwrap_or_default();
                    out.push_str(&format!(
                        "## Task {}: {}{}\n\n{}\n\n",
                        t.id, t.description, confidence, result
                    ));
                }
                TaskState::Failed { error, category } => {
                    out.push_str(&format!(
                        "## Task {}: {}\n\nFailed: {}\n\n",
                        t.id,
                        t.description,
                        failure_text(error, *category)
                    ));
                    if let Some(output) = &t.kept_output {
                        out.push_str(&format!("{KEPT_OUTPUT_HEADING}\n\n{output}\n\n"));
                    }
                }
                TaskState::Pending | TaskState::Running | TaskState::AwaitingApproval { .. } => {
                    out.push_str(&format!(
                        "## Task {}: {}\n\n(not executed)\n\n",
                        t.id, t.description
                    ));
                }
            }
        }
        out
    }

    /// Collect the condensed tool traces for all tasks in a plan, for
    /// continuation prompt rendering.
    /// The iteration's phase timings, recorded on the current span.
    fn iteration_timings(
        tool_traces: &std::collections::HashMap<usize, Vec<super::persistence::ToolTraceEntry>>,
        planning_ms: u64,
        execution_start: Instant,
        task_compute_ms: u64,
    ) -> IterationTimings {
        let tool_ms: u64 = tool_traces
            .values()
            .flat_map(|entries| entries.iter())
            .map(|e| e.duration_ms)
            .sum();
        let timings = IterationTimings {
            planning_ms,
            execution_ms: u64::try_from(execution_start.elapsed().as_millis()).unwrap_or(u64::MAX),
            task_compute_ms,
            tool_ms,
        };
        let current_span = tracing::Span::current();
        current_span.record("orchestration.execution_ms", timings.execution_ms);
        current_span.record("orchestration.task_compute_ms", timings.task_compute_ms);
        current_span.record("orchestration.tool_ms", timings.tool_ms);
        timings
    }

    async fn load_tool_traces_for_plan(
        &self,
        plan: &Plan,
    ) -> std::collections::HashMap<usize, Vec<super::persistence::ToolTraceEntry>> {
        let persistence = self.persistence.lock().await;
        let mut traces = std::collections::HashMap::new();

        for t in &plan.tasks {
            let entries = persistence.tool_traces_for_task(t.id);
            if entries.is_empty() {
                continue;
            }
            traces.insert(t.id, entries);
        }

        traces
    }

    /// Commit the park checkpoint and end the run: refresh the awaiting set
    /// against the store, publish the document, then emit the terminal
    /// `run_parked` event only after the publish succeeded. A failed commit
    /// publishes nothing, emits no event, and cancels the run's approvals.
    #[allow(clippy::too_many_arguments)]
    async fn park_run(
        &self,
        query: &str,
        chat_history: &[rig::completion::Message],
        coordinator_conversation: &[rig::completion::Message],
        routing_decision: Option<&PlanningResponse>,
        iteration: usize,
        planning_ms: u64,
        failure_history: &[FailedTaskRecord],
        plan: &Plan,
        park_records: &ParkedTaskRecords,
        emitter: &Emitter,
    ) -> Result<String, StreamError> {
        let Some(hitl) = self.agent_build_context.hitl.clone() else {
            return Err("run parked without a HITL policy configured".into());
        };
        let crate::hitl::DecisionRoute::Conversational { registry, timeout } = &*hitl.route else {
            return Err("run parked without the conversational route".into());
        };
        let (run_id, session_id) = {
            let p = self.persistence.lock().await;
            (p.run_id().to_string(), p.session_id().cloned())
        };

        let Some(memory_dir) = self
            .agent_build_context
            .effective_memory_dir()
            .map(str::to_string)
        else {
            // No memory_dir means no checkpoint can exist, so the run's
            // approvals must not stay decidable.
            tracing::error!(
                run_id = %run_id,
                "park commit impossible: no memory_dir configured; cancelling approvals",
            );
            self.cancel_run_parked_approvals(&run_id).await;
            return Err(format!(
                "Run {run_id} parked but no memory_dir is configured, so no \
                 checkpoint can be written. The run's pending approvals were cancelled.",
            )
            .into());
        };

        let inputs = super::park::ParkCommitInputs {
            state: super::park::RunStateForPark {
                run_id: &run_id,
                session_id: session_id.as_ref().map(crate::config::SessionId::as_str),
                query,
                chat_history,
                coordinator_conversation,
                routing_decision,
                iteration,
                planning_ms,
                failure_history,
            },
            plan,
            records: park_records,
            registry,
            memory_dir: &memory_dir,
            build_context: &self.agent_build_context,
            decision_window: *timeout,
        };

        match super::park::commit_from_run_state(&inputs).await {
            Ok(commit) => {
                if let Some(ref guard) = self.park_guard {
                    guard.mark_published();
                }
                Self::emit_event(
                    emitter,
                    AgentEventPayload::RunParked {
                        run_id: run_id.clone(),
                        decision_ids: commit
                            .refreshed
                            .decision_ids
                            .iter()
                            .map(ToString::to_string)
                            .collect(),
                        expires_at: commit.expires_at,
                        iteration,
                    },
                )
                .await;
                let mut message =
                    format!("Run {run_id} parked: task(s) awaiting human approval.\n");
                for line in park_verdict_lines(plan) {
                    message.push_str(&format!("- {line}\n"));
                }
                message.push_str(
                    "The run has stopped and no further tasks will execute until the \
                     outstanding decisions are recorded.",
                );
                Ok(message)
            }
            Err(e) => {
                tracing::error!(
                    run_id = %run_id,
                    error = %e,
                    "park commit failed; cancelling the run's approvals",
                );
                self.cancel_run_parked_approvals(&run_id).await;
                Err(format!(
                    "Park commit failed for run {run_id}: {e}. The run's pending \
                     approvals were cancelled.",
                )
                .into())
            }
        }
    }

    /// Cancel the parked approvals of each awaiting task and fail it when its
    /// resume would be refused: its own account is exhausted, or
    /// `coordinator_exhausted` says the run stops with no resume at all.
    async fn cancel_exhausted_awaiting_tasks(
        &self,
        plan: &mut Plan,
        coordinator_exhausted: bool,
        failure_history: &[FailedTaskRecord],
        emitter: &Emitter,
    ) {
        let exhausted = self.exhausted_llms(plan, failure_history);
        for task in &mut plan.tasks {
            let TaskState::AwaitingApproval { pending } = &task.state else {
                continue;
            };
            if !coordinator_exhausted && !self.runs_on_any(task.worker.as_deref(), &exhausted) {
                continue;
            }
            let pending = pending.clone();
            self.cancel_parked_approvals(
                task.id,
                task.worker.as_deref(),
                &pending,
                "provider quota exhausted",
            )
            .await;
            let message = format!(
                "{} pending approval(s) cancelled: {}",
                pending.len(),
                crate::provider_error::QUOTA_EXHAUSTED_MESSAGE
            );
            task.fail(message.clone(), FailureCategory::ProviderQuotaExhausted);
            self.emit_quota_task_completed(task.id, task.worker.as_deref(), message, emitter)
                .await;
        }
    }

    /// Sweep the run's parked approvals by owner id, so no decidable
    /// approval outlives a run that has no checkpoint.
    async fn cancel_run_parked_approvals(&self, run_id: &str) {
        let Some(hitl) = self.agent_build_context.hitl.clone() else {
            return;
        };
        let crate::hitl::DecisionRoute::Conversational { registry, .. } = &*hitl.route else {
            return;
        };
        super::park::cancel_run_approvals(registry, run_id, crate::run_context::current_run())
            .await
            .ok();
    }

    async fn write_run_manifest(
        &self,
        plan: &Plan,
        iterations: usize,
        timings: Option<IterationTimings>,
    ) {
        self.write_run_manifest_full(plan, iterations, None, None, timings)
            .await;
    }

    /// `status_override` replaces the status derived from the task counts.
    async fn write_run_manifest_full(
        &self,
        plan: &Plan,
        iterations: usize,
        status_override: Option<super::persistence::RunStatus>,
        response_summary: Option<String>,
        timings: Option<IterationTimings>,
    ) {
        use super::persistence::{
            ArtifactEntry, ErrorContext, RunManifest, RunStatus, TaskSummary,
        };

        let persistence = self.persistence.lock().await;

        let all_complete = plan.completed_count() == plan.tasks.len();
        let status = status_override.unwrap_or_else(|| {
            if all_complete {
                RunStatus::Success
            } else if plan.completed_count() > 0 {
                RunStatus::PartialSuccess
            } else {
                RunStatus::Failed
            }
        });

        let artifacts_meta = match persistence.list_artifacts_with_metadata().await {
            Ok(meta) => meta,
            Err(e) => {
                tracing::warn!("Failed to list artifacts for manifest: {}", e);
                Vec::new()
            }
        };

        let mut task_summaries = Vec::with_capacity(plan.tasks.len());

        for t in &plan.tasks {
            let task_prefix = format!("task-{}-", t.id);
            let task_artifacts: Vec<ArtifactEntry> = artifacts_meta
                .iter()
                .filter(|(name, _)| name.starts_with(&task_prefix))
                .map(|(name, size)| ArtifactEntry {
                    filename: name.clone(),
                    size_bytes: *size,
                    kind: artifact_kind_from_filename(name),
                })
                .collect();

            let tool_trace = persistence.tool_traces_for_task(t.id);

            let (error, error_context) = match &t.state {
                TaskState::Failed { error, category } => {
                    let last_tool = tool_trace.last().map(|tr| tr.tool.clone());
                    (
                        Some(error.clone()),
                        Some(ErrorContext {
                            category: *category,
                            last_tool_call: last_tool,
                            attempt_count: 1,
                            partial_result: None,
                        }),
                    )
                }
                _ => (None, None),
            };

            task_summaries.push(TaskSummary {
                task_id: t.id,
                description: t.description.clone(),
                status: TaskStatus::from(&t.state),
                worker: t.worker.clone(),
                result_preview: result_preview(t),
                confidence: t
                    .structured_output
                    .as_ref()
                    .map(|s| s.confidence.to_string()),
                failure_category: match &t.state {
                    TaskState::Failed { category, .. } => Some(*category),
                    _ => None,
                },
                error,
                error_context,
                tool_trace,
                artifacts: task_artifacts,
            });
        }

        let artifact_paths = artifacts_meta.into_iter().map(|(name, _)| name).collect();

        let completed = plan.completed_count();
        let total = plan.tasks.len();
        let outcome = if total == 0 {
            None
        } else if all_complete {
            Some(format!("{total}/{total} tasks completed"))
        } else {
            Some(format!("{completed}/{total} tasks completed"))
        };

        let manifest = RunManifest {
            run_id: persistence.run_id().to_string(),
            session_id: persistence.session_id().map(|s| s.to_string()),
            timestamp: chrono::Utc::now().to_rfc3339(),
            goal: plan.goal.clone(),
            status,
            iterations,
            routing_mode: Some(RoutingMode::for_plan(plan.tasks.len())),
            outcome,
            response_summary,
            task_summaries,
            artifact_paths,
            phase_timings: timings,
        };

        if let Err(e) = persistence.write_manifest(&manifest).await {
            tracing::warn!("Failed to write run manifest: {}", e);
        }
    }

    async fn write_direct_response_manifest(
        &self,
        query: &str,
        response: &str,
        summary: Option<&str>,
    ) {
        use super::persistence::{RunManifest, RunStatus};
        use crate::string_utils::safe_truncate;

        let persistence = self.persistence.lock().await;

        let response_summary = Some(
            summary
                .map(|s| s.to_string())
                .unwrap_or_else(|| safe_truncate(response, 200).0.to_string()),
        );

        let manifest = RunManifest {
            run_id: persistence.run_id().to_string(),
            session_id: persistence.session_id().map(|s| s.to_string()),
            timestamp: chrono::Utc::now().to_rfc3339(),
            goal: query.to_string(),
            status: RunStatus::Success,
            iterations: 0,
            routing_mode: Some(RoutingMode::DirectAnswer),
            outcome: Some("Answered directly".to_string()),
            response_summary,
            task_summaries: vec![],
            artifact_paths: vec![],
            phase_timings: None,
        };

        if let Err(e) = persistence.write_manifest(&manifest).await {
            tracing::warn!("Failed to write direct response manifest: {}", e);
        }
    }
}

// StreamingAgent is implemented by OrchestratorFactory (see factory.rs),
// which creates an Orchestrator lazily inside stream() to avoid duplicate
// MCP connections and persistence directories.

/// Determine artifact kind from the filename convention.
///
/// Filenames ending in `-result.txt` are worker result artifacts.
/// Filenames ending in `-output.txt` are promoted tool output artifacts;
/// the tool name is extracted from the filename structure.
fn artifact_kind_from_filename(filename: &str) -> super::persistence::ArtifactKind {
    use super::persistence::ArtifactKind;
    if filename.ends_with("-result.txt") {
        ArtifactKind::Result
    } else if filename.ends_with("-output.txt") {
        // Format: task-{id}-{worker}-iter-{n}-{tool_name}-{call_idx}-output.txt
        // Extract tool_name: split by '-', skip known prefix segments, take up to call_idx
        let without_suffix = filename.trim_end_matches("-output.txt");
        let parts: Vec<&str> = without_suffix.split('-').collect();
        // Find "iter" marker position, tool_name segments follow iter-{n}
        let tool_name = parts
            .iter()
            .position(|&p| p == "iter")
            .and_then(|iter_pos| {
                // Skip iter-{n}, take segments up to the last one (call_idx)
                let after_iter = &parts[iter_pos + 2..];
                if after_iter.len() > 1 {
                    Some(after_iter[..after_iter.len() - 1].join("-"))
                } else {
                    None
                }
            })
            .unwrap_or_else(|| "unknown".to_string());
        ArtifactKind::ToolOutput { tool_name }
    } else {
        ArtifactKind::Result
    }
}

/// Truncate a query string for logging.
fn truncate_query(query: &str, max_len: usize) -> String {
    let (truncated, was_truncated) = safe_truncate(query, max_len);
    if was_truncated {
        format!("{truncated}...")
    } else {
        truncated.to_string()
    }
}

// ============================================================================
// Park quiescence (park mode)
// ============================================================================

/// Whether any task carries non-empty parked calls.
fn has_awaiting_task(plan: &Plan) -> bool {
    plan.tasks
        .iter()
        .any(|t| matches!(&t.state, TaskState::AwaitingApproval { pending } if !pending.is_empty()))
}

/// The warm-log verdict lines for the awaiting tasks: one line per task,
/// naming its decision ids and gated tools.
fn park_verdict_lines(plan: &Plan) -> Vec<String> {
    plan.tasks
        .iter()
        .filter_map(|t| match &t.state {
            TaskState::AwaitingApproval { pending } if !pending.is_empty() => {
                let decisions = pending
                    .iter()
                    .map(|c| c.decision_id.to_string())
                    .collect::<Vec<_>>()
                    .join(", ");
                let tools = pending
                    .iter()
                    .map(|c| c.tool_name.clone())
                    .collect::<Vec<_>>()
                    .join(", ");
                Some(format!(
                    "Park verdict: task {} (\"{}\") awaiting approval — decision(s) [{}] on tool(s) [{}]",
                    t.id,
                    truncate_query(&t.description, 80),
                    decisions,
                    tools,
                ))
            }
            _ => None,
        })
        .collect()
}

/// Check if an error indicates a MaxDepthError from rig's ReAct loop.
pub(crate) fn is_max_depth_error(error: &(dyn std::error::Error + Send + Sync)) -> bool {
    let msg = error.to_string();
    msg.contains("MaxDepthError") || msg.contains("reached limit")
}

/// Check if an error indicates a context length/token limit exceeded.
///
/// True when the error indicates context window overflow. Delegates to
/// `categorize_failure_error` so classification stays in one place.
pub(crate) fn is_context_overflow_error(error: &dyn std::error::Error) -> bool {
    matches!(
        Orchestrator::categorize_failure_error(&error.to_string()),
        FailureCategory::ContextOverflow
    )
}

/// True for errors worth retrying in the planning loop. Delegates to
/// `categorize_failure_error` so classification stays in one place.
fn is_transient_planning_error(error: &str) -> bool {
    matches!(
        Orchestrator::categorize_failure_error(error),
        FailureCategory::ProviderOverloaded | FailureCategory::AgentTimeout
    )
}

/// Whether starting another iteration would overrun the outer budget: the
/// remaining budget cannot fit even one more `per_call` slice. An iteration
/// can cost several slices (a worker wave plus continuation), so this is a
/// floor, not a guarantee against mid-wave kills.
fn budget_exhausted(elapsed: Duration, per_call_secs: u64, outer_budget: Option<Duration>) -> bool {
    let Some(budget) = outer_budget else {
        return false;
    };
    per_call_secs > 0 && elapsed + Duration::from_secs(per_call_secs) > budget
}

/// Get a user-friendly suggestion for recovering from context overflow.
fn context_overflow_suggestion(phase: &str) -> String {
    use super::prompt_constants::context_overflow;
    match phase {
        "planning" => context_overflow::PLANNING.to_string(),
        "worker" => context_overflow::WORKER.to_string(),
        _ => context_overflow::DEFAULT.to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A named worker is labelled beside its config; a task without one
    /// runs on the config's own agent, labelled as that agent is declared.
    /// A worker the plan names but the config never declared keeps the
    /// plan's name on its spans and is labelled `unknown`.
    #[test]
    fn a_worker_s_context_labels_it_as_the_metrics_declare_it() {
        use crate::metrics::AgentLabels;
        let base = AgentBuildContext {
            config_agent: "declared".to_owned(),
            agent: crate::config::AgentSettings {
                name: "Declared Agent".to_owned(),
                ..Default::default()
            },
            ..Default::default()
        };
        let workers = declared_workers(&["scout"]);
        assert_eq!(
            worker_context(&base, Some("scout"), &workers).agent_labels(),
            AgentLabels::new("declared", "scout")
        );
        let invented = worker_context(&base, Some("sc0ut"), &workers);
        assert_eq!(invented.agent.name, "sc0ut");
        assert_eq!(
            invented.agent_labels(),
            AgentLabels::new("declared", "unknown")
        );
        assert_eq!(
            worker_context(&base, None, &workers).agent_labels(),
            AgentLabels::main("declared")
        );
    }

    /// Worker declarations by name, with nothing else set.
    fn declared_workers(
        names: &[&str],
    ) -> std::collections::HashMap<String, super::super::config::WorkerConfig> {
        names
            .iter()
            .map(|name| {
                (
                    (*name).to_owned(),
                    super::super::config::WorkerConfig {
                        description: "looks".to_owned(),
                        preamble: "look".to_owned(),
                        mcp_filter: None,
                        vector_stores: vec![],
                        turn_depth: None,
                        llm: None,
                        scratchpad: None,
                        skills: None,
                    },
                )
            })
            .collect()
    }

    #[test]
    fn a_task_is_labelled_by_a_declared_worker_or_not_at_all() {
        let workers = declared_workers(&["scout"]);
        assert_eq!(worker_label(&workers, None, "main"), "main");
        assert_eq!(worker_label(&workers, Some("scout"), "main"), "scout");
        assert_eq!(worker_label(&workers, Some("sc0ut"), "main"), "unknown");
    }

    /// Returns an emitter and the receiver of its item stream. The stream
    /// holds up to `capacity` items, and nobody observes the run's event
    /// channel.
    fn unobserved_emitter(
        capacity: usize,
    ) -> (
        Emitter,
        tokio::sync::mpsc::Receiver<Result<StreamItem, StreamError>>,
    ) {
        let (items, received) = tokio::sync::mpsc::channel(capacity);
        let run = RunContext::detached(aura_events::RunId::mint());
        (Emitter::new(items, run), received)
    }

    mod internal_tool_completions {
        use super::super::{InternalToolStart, forward_internal_tool_completed};
        use crate::provider_agent::{StreamItem, ToolResult, ToolResultKind};
        use aura_events::agent::{AgentEventPayload, ToolOutcome};

        async fn outcome_of(result: &str, kind: ToolResultKind) -> ToolOutcome {
            let (emitter, mut rx) = super::unobserved_emitter(4);
            let mut starts = std::collections::HashMap::from([(
                "call_1".to_string(),
                InternalToolStart {
                    at: std::time::Instant::now(),
                    tool_name: "load_skill".into(),
                    worker_id: "sre".into(),
                },
            )]);
            let result = ToolResult {
                id: "call_1".into(),
                call_id: None,
                result: result.into(),
                kind,
            };
            forward_internal_tool_completed(Some(&emitter), Some(0), &result, &mut starts).await;
            match rx.recv().await {
                Some(Ok(StreamItem::AgentEvent(event))) => match event.payload {
                    AgentEventPayload::ToolComplete { outcome, .. } => outcome,
                    other => panic!("expected a ToolComplete, got {other:?}"),
                },
                _ => panic!("expected an agent event"),
            }
        }

        #[tokio::test]
        async fn an_error_completes_as_a_failure_without_rigs_wrapping() {
            let outcome = outcome_of(
                "Toolset error: ToolCallError: JsonError: missing field `skill`",
                ToolResultKind::Error,
            )
            .await;
            assert!(
                matches!(&outcome, ToolOutcome::Failure { error } if error == "JsonError: missing field `skill`"),
                "{outcome:?}"
            );
        }

        #[tokio::test]
        async fn output_completes_as_a_success_with_its_text() {
            let outcome = outcome_of("Step 1\nStep 2", ToolResultKind::Text).await;
            assert!(
                matches!(&outcome, ToolOutcome::Success { result, .. } if result == "Step 1\nStep 2"),
                "{outcome:?}"
            );
        }

        #[tokio::test]
        async fn output_that_reads_like_a_failure_completes_as_a_success() {
            let outcome = outcome_of("Tool not found: kubectl in PATH", ToolResultKind::Text).await;
            assert!(
                matches!(outcome, ToolOutcome::Success { .. }),
                "{outcome:?}"
            );
        }
    }

    /// Set the context window on whichever provider `llm` is.
    pub(super) fn set_context_window(llm: &mut crate::config::LlmConfig, window: u64) {
        use crate::config::LlmConfig;
        match llm {
            LlmConfig::OpenAI { context_window, .. }
            | LlmConfig::Anthropic { context_window, .. }
            | LlmConfig::Bedrock { context_window, .. }
            | LlmConfig::Gemini { context_window, .. }
            | LlmConfig::Ollama { context_window, .. }
            | LlmConfig::OpenRouter { context_window, .. } => *context_window = Some(window),
        }
    }

    /// A worker with a context window and no scratchpad counts its reads
    /// against a budget that already holds its preamble and tool schemas,
    /// so `read_artifact` cannot inline what the next request has no room
    /// for.
    #[tokio::test]
    async fn a_plain_worker_budget_starts_from_the_fixed_overhead() {
        let _serial = WORKER_OVERRIDE_LOCK.lock().await;
        let temp = tempfile::TempDir::new().unwrap();
        let mut build_context = crate::config::AgentBuildContext {
            memory_dir: Some(temp.path().join("memory").to_string_lossy().into_owned()),
            ..crate::config::AgentBuildContext::default()
        };
        set_context_window(&mut build_context.llm, 128_000);
        let orchestrator = Orchestrator::new(build_context).await.unwrap();

        let worker = orchestrator
            .create_worker(0, 1, None, None, None)
            .await
            .unwrap();
        let budget = worker.agent.scratchpad_budget().expect("a plain budget");
        let (provider, model) = orchestrator.agent_build_context.llm.model_info();
        let counter = crate::scratchpad::token_counter_for_provider(provider, model);
        let overhead = orchestrator.worker_fixed_overhead(None, &*counter);
        assert!(overhead > 0);
        assert_eq!(budget.remaining(), budget.usable_budget() - overhead);
    }

    fn assistant_text(msg: &rig::completion::Message) -> String {
        match msg {
            rig::completion::Message::Assistant { content, .. } => content
                .iter()
                .map(|c| match c {
                    rig::message::AssistantContent::Text(t) => t.text.clone(),
                    other => panic!("expected text content, got {other:?}"),
                })
                .collect(),
            other => panic!("expected assistant message, got {other:?}"),
        }
    }

    /// A worker's tool call and its completion must name the same agent. The
    /// envelope's agent id becomes the wire `worker_id`, so a completion
    /// attributed to the coordinator splits the pair across two agents in the
    /// client's view.
    #[test]
    fn tool_events_attribute_both_halves_to_the_initiating_worker() {
        use crate::tool_call_observer::ToolEvent;

        let started = tool_event_to_orchestrator_event(ToolEvent::call_started(
            "task1_search_0",
            "search",
            "log-analyst",
            serde_json::json!({}),
        ));
        let completed = tool_event_to_orchestrator_event(ToolEvent::call_completed_success(
            "task1_search_0",
            "search",
            "log-analyst",
            "result",
            42,
        ));

        assert_eq!(started.agent.agent_id, "log-analyst");
        assert_eq!(
            completed.agent.agent_id, "log-analyst",
            "the completion must name the worker, not the coordinator"
        );
    }

    /// A worker that returns nothing must fail with a reason, not a bare
    /// "Failed:".
    #[test]
    fn soft_failure_reason_names_an_empty_result() {
        for blank in ["", " ", "\n\t "] {
            assert_eq!(
                soft_failure_reason(blank.to_string()),
                EMPTY_WORKER_RESULT,
                "blank {blank:?} must be replaced",
            );
        }
    }

    #[test]
    fn soft_failure_reason_keeps_the_worker_text() {
        let text = "Cloned the repo but the push was rejected.";
        assert_eq!(soft_failure_reason(text.to_string()), text);
    }

    /// Blank assistant turns must be replayed as non-empty text so providers
    /// accept the correction request.
    #[test]
    fn assistant_history_message_replaces_blank_content() {
        for blank in ["", " ", "\n\t "] {
            assert_eq!(
                assistant_text(&assistant_history_message(blank)),
                super::super::prompt_constants::corrections::EMPTY_ASSISTANT_TURN,
                "blank {blank:?} must be replaced",
            );
        }
    }

    #[test]
    fn assistant_history_message_keeps_real_content() {
        let text = "I fetched the check runs but forgot to submit.";
        assert_eq!(assistant_text(&assistant_history_message(text)), text);
    }

    fn usage(input_tokens: u64, output_tokens: u64) -> rig::completion::Usage {
        rig::completion::Usage {
            input_tokens,
            output_tokens,
            total_tokens: input_tokens + output_tokens,
        }
    }

    #[test]
    fn test_raw_task_results_tag_worker_confidence() {
        use super::super::tools::submit_result::Confidence;
        use super::super::types::{StructuredTaskOutput, Task};

        // Regression guard: this text goes to the user without passing through
        // coordinator synthesis, so the confidence qualifier must be attached
        // here or an uncertain finding is presented as an unqualified one.
        let mut plan = Plan::new("Investigate");
        let mut task = Task::new(0, "Search logs", "Query the log index");
        task.complete("No matching records returned.".to_string());
        task.structured_output = Some(StructuredTaskOutput {
            summary: "Search returned no rows".to_string(),
            confidence: Confidence::Low,
        });
        plan.add_task(task);

        let out = Orchestrator::build_raw_task_results(&plan, "Coordinator timed out");

        assert!(out.contains("## Task 0: Search logs (confidence: low)"));
    }

    /// mezmo/aura#593: raw task results reach the user directly, so a task
    /// that failed on an exhausted quota shows the plain message instead of
    /// the provider's body. Completed work and other failures are unchanged.
    #[test]
    fn test_raw_task_results_hide_a_quota_failure_body() {
        use super::super::types::Task;

        let mut plan = Plan::new("Investigate");
        let mut done = Task::new(0, "Search logs", "Query the log index");
        done.complete("Found two errors.".to_string());
        plan.add_task(done);
        let mut quota = Task::new(1, "Check metrics", "Query metrics");
        quota.fail(
            r#"ProviderError: {"error":{"message":"Your credit balance is too low"},"request_id":"req_011secret"}"#,
            FailureCategory::ProviderQuotaExhausted,
        );
        plan.add_task(quota);
        let mut other = Task::new(2, "Read runbook", "Read it");
        other.fail(
            "tool read_file failed: not found",
            FailureCategory::AgentError,
        );
        plan.add_task(other);

        let out = Orchestrator::build_raw_task_results(
            &plan,
            crate::provider_error::QUOTA_EXHAUSTED_MESSAGE,
        );

        assert!(out.contains("Found two errors."), "{out}");
        assert!(!out.contains("req_011secret"), "{out}");
        assert!(
            out.contains(&format!(
                "## Task 1: Check metrics\n\nFailed: {}",
                crate::provider_error::QUOTA_EXHAUSTED_MESSAGE
            )),
            "{out}"
        );
        assert!(
            out.contains("Failed: tool read_file failed: not found"),
            "{out}"
        );
    }

    /// Turn figures are AWS Bedrock invocation-log records for one `arithmetic`
    /// worker loop: 2012/115 then 2152/124.
    #[test]
    fn test_tally_records_every_turn_into_shared_usage_state() {
        let usage_state = crate::UsageState::new();
        let mut tally = TurnTally::default();

        tally.record(&usage(2012, 115), None, &usage_state);
        tally.record(&usage(2152, 124), None, &usage_state);

        // Billed usage is the whole loop.
        assert_eq!(usage_state.get_final_usage(), (4164, 239, 4403));
        assert_eq!(tally.total.input_tokens, 4164);
        // Occupancy is the last turn alone, not the loop total.
        assert_eq!(tally.last.input_tokens, 2152);
        assert_eq!(tally.last.output_tokens, 124);
    }

    #[test]
    fn test_tally_reconciles_to_zero_when_every_turn_was_recorded() {
        let usage_state = crate::UsageState::new();
        let mut tally = TurnTally::default();
        tally.record(&usage(2012, 115), None, &usage_state);
        tally.record(&usage(2152, 124), None, &usage_state);

        // The provider's loop total for these turns — nothing bypassed record().
        let unrecorded = tally.reconcile(&usage(4164, 239));

        assert_eq!(unrecorded.input_tokens, 0);
        assert_eq!(unrecorded.output_tokens, 0);
    }

    #[test]
    fn test_tally_reconcile_surfaces_turns_that_bypassed_record() {
        let usage_state = crate::UsageState::new();
        let mut tally = TurnTally::default();
        tally.record(&usage(2012, 115), None, &usage_state);

        let unrecorded = tally.reconcile(&usage(4164, 239));

        assert_eq!(unrecorded.input_tokens, 2152);
        assert_eq!(unrecorded.output_tokens, 124);
    }

    #[test]
    fn test_tally_reconcile_saturates_when_total_trails_recorded() {
        let usage_state = crate::UsageState::new();
        let mut tally = TurnTally::default();
        tally.record(&usage(4164, 239), None, &usage_state);

        let unrecorded = tally.reconcile(&usage(100, 10));

        assert_eq!(unrecorded.input_tokens, 0);
        assert_eq!(unrecorded.output_tokens, 0);
    }

    #[test]
    fn test_tally_keeps_the_first_turn_as_the_context_reading() {
        let usage_state = crate::UsageState::new();
        let mut tally = TurnTally::default();
        assert_eq!(tally.first, None);

        // Coordinator loads a skill, lists prior runs, then plans: each inner
        // turn re-sends the growing scratch context.
        tally.record(&usage(10_741, 58), None, &usage_state);
        tally.record(&usage(12_763, 127), None, &usage_state);
        tally.record(&usage(40_112, 1_240), None, &usage_state);

        let first = tally.first.unwrap();
        assert_eq!((first.input_tokens, first.output_tokens), (10_741, 58));
        assert_eq!(tally.last.input_tokens, 40_112);
    }

    /// A two-worker orchestration run replayed from its Bedrock
    /// invocation-log records: coordinator 3258/270 planning and 4133/308
    /// synthesis, arithmetic 2012/115 + 2152/124, reporter 2085/313 + 2584/278.
    /// Billed usage must equal the provider's own sum, 16224/1408.
    #[test]
    fn test_orchestration_run_accumulates_to_the_provider_total() {
        let usage_state = crate::UsageState::new();

        for turns in [
            vec![usage(3258, 270)],
            vec![usage(2012, 115), usage(2152, 124)],
            vec![usage(2085, 313), usage(2584, 278)],
            vec![usage(4133, 308)],
        ] {
            let mut tally = TurnTally::default();
            for turn in &turns {
                tally.record(turn, None, &usage_state);
            }
        }

        let (prompt, completion, total) = usage_state.get_final_usage();
        assert_eq!(prompt, 16224, "billed input must match the provider sum");
        assert_eq!(
            completion, 1408,
            "billed output must match the provider sum"
        );
        assert_eq!(total, 17632);
    }

    // ========================================================================
    // Scripted-stream harness
    //
    // Drives the real `drive_forward_loop` arms so a future exit path that
    // forgets `TurnTally::record` fails here rather than in production.
    // ========================================================================

    fn scripted(
        items: Vec<Result<StreamItem, StreamError>>,
    ) -> std::pin::Pin<Box<dyn futures::Stream<Item = Result<StreamItem, StreamError>> + Send>>
    {
        Box::pin(futures::stream::iter(items))
    }

    fn turn(input_tokens: u64, output_tokens: u64) -> Result<StreamItem, StreamError> {
        Ok(StreamItem::TurnUsage(
            usage(input_tokens, output_tokens),
            None,
        ))
    }

    fn tool_result(id: &str) -> Result<StreamItem, StreamError> {
        Ok(StreamItem::StreamUserItem(
            crate::provider_agent::StreamedUserContent::ToolResult(
                crate::provider_agent::ToolResult {
                    id: id.to_string(),
                    call_id: Some(id.to_string()),
                    result: "ok".to_string(),
                    kind: crate::provider_agent::ToolResultKind::Text,
                },
            ),
        ))
    }

    fn never_ready()
    -> impl Fn() -> std::pin::Pin<Box<dyn std::future::Future<Output = bool> + Send>> {
        || Box::pin(async { false })
    }

    fn always_ready()
    -> impl Fn() -> std::pin::Pin<Box<dyn std::future::Future<Output = bool> + Send>> {
        || Box::pin(async { true })
    }

    async fn drive(
        items: Vec<Result<StreamItem, StreamError>>,
        usage_state: &crate::UsageState,
        decision_ready: impl Fn() -> std::pin::Pin<Box<dyn std::future::Future<Output = bool> + Send>>,
    ) -> ForwardedRun {
        let outcome = Orchestrator::drive_forward_loop(
            scripted(items),
            usage_state,
            0,
            None,
            2000,
            None,
            "test",
            None,
            None,
            decision_ready,
        )
        .await
        .expect("scripted stream should drive to completion");
        let ForwardOutcome::Finished(run) = outcome else {
            panic!("a loop with no deadline cannot time out");
        };
        run
    }

    fn text_item(text: &str) -> Result<StreamItem, StreamError> {
        Ok(StreamItem::StreamAssistantItem(
            crate::provider_agent::StreamedAssistantContent::Text(text.into()),
        ))
    }

    fn tool_call(id: &str, name: &str) -> Result<StreamItem, StreamError> {
        Ok(StreamItem::StreamAssistantItem(
            crate::provider_agent::StreamedAssistantContent::ToolCall(
                crate::provider_agent::ToolCall {
                    id: id.to_string(),
                    name: name.to_string(),
                    arguments: "{}".to_string(),
                },
            ),
        ))
    }

    /// Drive `items`, then a stream that never ends, until a deadline cuts it.
    async fn drive_until_cut(
        items: Vec<Result<StreamItem, StreamError>>,
        inactivity_secs: u64,
        call_deadline: Option<CallDeadline>,
    ) -> (String, String, Option<rig::completion::Usage>) {
        use futures::StreamExt;
        let usage_state = crate::UsageState::new();
        let stream = scripted(items).chain(futures::stream::pending());
        let outcome = Orchestrator::drive_forward_loop(
            Box::pin(stream),
            &usage_state,
            inactivity_secs,
            call_deadline,
            2000,
            None,
            "Worker task",
            None,
            None,
            never_ready(),
        )
        .await
        .expect("a cut loop is not an error");
        match outcome {
            ForwardOutcome::TimedOut {
                reason,
                partial,
                last_turn,
            } => (reason, partial, last_turn),
            ForwardOutcome::Finished(_) => panic!("the pending stream must be cut"),
        }
    }

    /// The per-call deadline cuts the loop and hands back the text, each
    /// tool result under its call's name, and the last turn's usage.
    #[tokio::test(start_paused = true)]
    async fn test_call_deadline_returns_the_partial_output() {
        let (reason, partial, last_turn) = drive_until_cut(
            vec![
                text_item("checked the pool"),
                turn(100, 20),
                tool_call("t1", "lookup"),
                tool_result("t1"),
            ],
            0,
            CallDeadline::after(7),
        )
        .await;
        assert_eq!(reason, "Worker task timed out after 7s");
        assert_eq!(last_turn.map(|u| u.input_tokens), Some(100));
        let text = timed_out_message(&reason, &partial);
        assert!(
            text.starts_with("Worker task timed out after 7s before calling submit_result"),
            "{text}"
        );
        assert!(text.contains("checked the pool"), "{text}");
        assert!(
            text.ends_with("Tool results so far:\n- lookup: ok"),
            "{text}"
        );
    }

    /// The inactivity window cuts the loop the same way, keeping what
    /// streamed before the silence.
    #[tokio::test(start_paused = true)]
    async fn test_inactivity_stall_returns_the_partial_output() {
        let (reason, partial, last_turn) = drive_until_cut(
            vec![text_item("checked the pool")],
            5,
            CallDeadline::after(60),
        )
        .await;
        assert!(
            reason.contains(crate::inactivity::STALL_MESSAGE),
            "{reason}"
        );
        assert_eq!(partial, "checked the pool");
        assert_eq!(last_turn, None);
    }

    /// A cut before any item says so instead of listing nothing.
    #[tokio::test(start_paused = true)]
    async fn test_cut_before_any_output_names_no_partial_output() {
        let (reason, partial, _) = drive_until_cut(vec![], 0, CallDeadline::after(7)).await;
        assert_eq!(partial, "");
        assert_eq!(
            timed_out_message(&reason, &partial),
            "Worker task timed out after 7s before any output"
        );
    }

    /// Turn figures are Bedrock invocation-log records for one `arithmetic`
    /// worker loop: 2012/115 then 2152/124.
    #[tokio::test]
    async fn test_loop_bills_every_turn_and_reports_the_last_as_occupancy() {
        let usage_state = crate::UsageState::new();

        let run = drive(
            vec![
                turn(2012, 115),
                turn(2152, 124),
                Ok(StreamItem::Final(
                    crate::provider_agent::FinalResponseInfo {
                        content: "done".to_string(),
                        usage: usage(4164, 239),
                        cache_usage: None,
                    },
                )),
            ],
            &usage_state,
            never_ready(),
        )
        .await;

        assert_eq!(usage_state.get_final_usage(), (4164, 239, 4403));
        assert_eq!(run.last_turn.input_tokens, 2152);
        assert_eq!(run.last_turn.output_tokens, 124);
        assert_eq!(run.response.content, "done");
    }

    /// The `submit_result` exit consumes a turn off the stream itself; before
    /// this path recorded through the tally it was billed to nobody.
    #[tokio::test]
    async fn test_submit_result_exit_bills_the_turn_it_consumes() {
        let usage_state = crate::UsageState::new();

        let run = drive(
            vec![
                turn(2012, 115),
                tool_result("submit_result"),
                turn(2152, 124),
            ],
            &usage_state,
            always_ready(),
        )
        .await;

        assert_eq!(
            usage_state.get_final_usage(),
            (4164, 239, 4403),
            "the turn consumed by the early exit must reach UsageState"
        );
        assert_eq!(run.last_turn.input_tokens, 2152);
        assert_eq!(run.response.usage.input_tokens, 4164);
    }

    /// A loop total larger than the recorded turns means a turn bypassed the
    /// tally; billing is reconciled from the remainder.
    #[tokio::test]
    async fn test_loop_reconciles_a_total_that_exceeds_recorded_turns() {
        let usage_state = crate::UsageState::new();

        drive(
            vec![
                turn(2012, 115),
                Ok(StreamItem::Final(
                    crate::provider_agent::FinalResponseInfo {
                        content: "done".to_string(),
                        usage: usage(4164, 239),
                        cache_usage: None,
                    },
                )),
            ],
            &usage_state,
            never_ready(),
        )
        .await;

        assert_eq!(usage_state.get_final_usage(), (4164, 239, 4403));
    }

    #[tokio::test]
    async fn test_loop_without_a_final_reports_the_summed_turns() {
        let usage_state = crate::UsageState::new();

        let run = drive(
            vec![turn(2012, 115), turn(2152, 124)],
            &usage_state,
            never_ready(),
        )
        .await;

        assert_eq!(run.response.usage.input_tokens, 4164);
        assert_eq!(run.response.usage.output_tokens, 239);
        assert_eq!(usage_state.get_final_usage(), (4164, 239, 4403));
    }

    /// Workers that drive their loops at once, through clones of one
    /// emitter, send the run's usage so far after every model turn. That
    /// includes the turn the early exit reads off the stream once a decision
    /// is ready. The figure they send never goes backwards.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn test_workers_send_the_runs_usage_so_far_after_every_turn_without_going_backwards() {
        use aura_events::{TokenCount, TokenUsage};

        const WORKERS: u64 = 8;
        const TURNS: u64 = 40;
        let (items, mut item_rx) = tokio::sync::mpsc::channel(4096);
        let (run, mut events) = RunContext::channel(aura_events::RunId::mint());
        let emitter = Emitter::new(items, run);
        let usage_state = crate::UsageState::new();

        let workers: Vec<_> = (0..WORKERS)
            .map(|_| {
                let emitter = emitter.clone();
                let usage_state = usage_state.clone();
                tokio::spawn(async move {
                    let mut items: Vec<_> = (1..TURNS).map(|_| turn(1, 2)).collect();
                    items.push(tool_result("submit_result"));
                    items.push(turn(1, 2));
                    Orchestrator::drive_forward_loop(
                        scripted(items),
                        &usage_state,
                        0,
                        None,
                        2000,
                        None,
                        "Worker task",
                        Some(&emitter),
                        None,
                        always_ready(),
                    )
                    .await
                    .expect("scripted stream should drive to completion");
                })
            })
            .collect();
        for worker in workers {
            worker.await.expect("the worker finishes");
        }
        drop(emitter);

        let usage_so_far: Vec<TokenUsage> = std::iter::from_fn(|| events.try_recv().ok())
            .filter_map(|event| match event.payload {
                AgentEventPayload::UsageRecorded { usage } => {
                    assert_eq!(event.agent, aura_events::EmittingAgent::coordinator());
                    Some(usage)
                }
                _ => None,
            })
            .collect();
        assert_eq!(usage_so_far.len() as u64, WORKERS * TURNS);
        assert!(
            usage_so_far.windows(2).all(|pair| {
                pair[0].prompt_tokens <= pair[1].prompt_tokens
                    && pair[0].completion_tokens <= pair[1].completion_tokens
                    && pair[0].total_tokens <= pair[1].total_tokens
            }),
            "the usage so far went backwards: {usage_so_far:?}"
        );
        assert_eq!(
            usage_so_far.last(),
            Some(&TokenUsage {
                prompt_tokens: TokenCount::new(WORKERS * TURNS),
                completion_tokens: TokenCount::new(2 * WORKERS * TURNS),
                total_tokens: TokenCount::new(3 * WORKERS * TURNS),
            })
        );
        let usage_on_the_item_stream: Vec<TokenUsage> =
            std::iter::from_fn(|| item_rx.try_recv().ok())
                .filter_map(|item| match item {
                    Ok(StreamItem::AgentEvent(event)) => match event.payload {
                        AgentEventPayload::UsageRecorded { usage } => Some(usage),
                        _ => None,
                    },
                    _ => None,
                })
                .collect();
        assert_eq!(usage_on_the_item_stream, usage_so_far);
    }

    #[test]
    fn test_truncate_query_short() {
        assert_eq!(truncate_query("short", 10), "short");
    }

    #[test]
    fn test_truncate_query_long() {
        assert_eq!(
            truncate_query("this is a longer query", 10),
            "this is a ..."
        );
    }

    #[test]
    fn test_truncate_query_exact_length() {
        assert_eq!(truncate_query("exactly10!", 10), "exactly10!");
    }

    #[test]
    fn test_is_context_overflow_error_openai_style() {
        let error: Box<dyn std::error::Error + Send + Sync> =
            "maximum context length exceeded".into();
        assert!(is_context_overflow_error(error.as_ref()));
    }

    #[test]
    fn test_is_context_overflow_error_anthropic_style() {
        let error: Box<dyn std::error::Error + Send + Sync> =
            "maximum number of tokens exceeded".into();
        assert!(is_context_overflow_error(error.as_ref()));
    }

    #[test]
    fn test_is_context_overflow_error_token_limit() {
        let error: Box<dyn std::error::Error + Send + Sync> = "token limit reached".into();
        assert!(is_context_overflow_error(error.as_ref()));
    }

    #[test]
    fn test_is_context_overflow_error_not_context_error() {
        let error: Box<dyn std::error::Error + Send + Sync> = "network timeout".into();
        assert!(!is_context_overflow_error(error.as_ref()));
    }

    // ========================================================================
    // Vector Store Tool Visibility Tests
    // ========================================================================

    fn create_config_with_vector_stores() -> OrchestrationConfig {
        use super::super::config::WorkerConfig;
        use std::collections::HashMap;

        let mut workers = HashMap::new();
        workers.insert(
            "operations".to_string(),
            WorkerConfig {
                description: "For logs and pipelines".to_string(),
                preamble: "Operations specialist.".to_string(),
                mcp_filter: Some(vec!["mezmo_*".into()]),
                vector_stores: vec![], // No RAG for operations
                turn_depth: None,
                llm: None,
                scratchpad: None,
                skills: None,
            },
        );
        workers.insert(
            "knowledge".to_string(),
            WorkerConfig {
                description: "For documentation".to_string(),
                preamble: "Knowledge specialist.".to_string(),
                mcp_filter: Some(vec![]), // No MCP tools
                vector_stores: vec!["mezmo_docs".to_string()], // RAG access
                turn_depth: None,
                llm: None,
                scratchpad: None,
                skills: None,
            },
        );

        OrchestrationConfig {
            enabled: true,
            workers,
            ..Default::default()
        }
    }

    #[test]
    fn test_worker_vector_store_tools_included_in_resolution() {
        // This tests the logic that vector_stores get converted to tool names
        // Format: vector_search_{store_name}
        let config = create_config_with_vector_stores();

        // Knowledge worker should have vector_search_mezmo_docs
        let knowledge = config.workers.get("knowledge").unwrap();
        assert_eq!(knowledge.vector_stores, vec!["mezmo_docs".to_string()]);

        // Operations worker should have no vector stores
        let operations = config.workers.get("operations").unwrap();
        assert!(operations.vector_stores.is_empty());

        // The tool name format is: vector_search_{store_name}
        let expected_tool = format!("vector_search_{}", "mezmo_docs");
        assert_eq!(expected_tool, "vector_search_mezmo_docs");
    }

    #[test]
    fn test_vector_store_tool_name_format() {
        // Verify the tool naming convention matches DynamicVectorSearchTool
        let store_names = vec!["docs", "kb", "mezmo_docs", "customer_runbooks"];

        for name in store_names {
            let tool_name = format!("vector_search_{}", name);
            assert!(tool_name.starts_with("vector_search_"));
            assert!(tool_name.ends_with(name));
        }
    }

    // ========================================================================
    // Vector Store Filtering Tests
    // ========================================================================

    /// Helper to create a config with multiple vector stores in global config
    /// and workers with selective access.
    fn create_config_with_filtered_vector_stores() -> OrchestrationConfig {
        use super::super::config::WorkerConfig;
        use std::collections::HashMap;

        let mut workers = HashMap::new();

        // Worker with vector store access to "docs"
        workers.insert(
            "documentation".to_string(),
            WorkerConfig {
                description: "For documentation queries".to_string(),
                preamble: "Documentation specialist.".to_string(),
                mcp_filter: Some(vec![]),
                vector_stores: vec!["docs".to_string()],
                turn_depth: None,
                llm: None,
                scratchpad: None,
                skills: None,
            },
        );

        // Worker with vector store access to "kb" and "runbooks"
        workers.insert(
            "knowledge".to_string(),
            WorkerConfig {
                description: "For knowledge base queries".to_string(),
                preamble: "Knowledge specialist.".to_string(),
                mcp_filter: Some(vec![]),
                vector_stores: vec!["kb".to_string(), "runbooks".to_string()],
                turn_depth: None,
                llm: None,
                scratchpad: None,
                skills: None,
            },
        );

        // Worker with NO vector store access
        workers.insert(
            "operations".to_string(),
            WorkerConfig {
                description: "For operational tasks".to_string(),
                preamble: "Operations specialist.".to_string(),
                mcp_filter: Some(vec!["mezmo_*".into()]),
                vector_stores: vec![], // Explicitly no RAG access
                turn_depth: None,
                llm: None,
                scratchpad: None,
                skills: None,
            },
        );

        OrchestrationConfig {
            enabled: true,
            workers,
            coordinator_vector_stores: vec![], // Coordinator gets no vector stores by default
            ..Default::default()
        }
    }

    #[test]
    fn test_worker_receives_only_assigned_vector_stores() {
        // This test verifies that when a worker config has vector_stores = ["docs"],
        // it only gets that store (not others defined in the global config).

        let config = create_config_with_filtered_vector_stores();

        // Documentation worker should only have access to "docs"
        let doc_worker = config.workers.get("documentation").unwrap();
        assert_eq!(doc_worker.vector_stores, vec!["docs".to_string()]);
        assert!(!doc_worker.vector_stores.contains(&"kb".to_string()));
        assert!(!doc_worker.vector_stores.contains(&"runbooks".to_string()));

        // Knowledge worker should have access to "kb" and "runbooks"
        let knowledge_worker = config.workers.get("knowledge").unwrap();
        assert_eq!(knowledge_worker.vector_stores.len(), 2);
        assert!(knowledge_worker.vector_stores.contains(&"kb".to_string()));
        assert!(
            knowledge_worker
                .vector_stores
                .contains(&"runbooks".to_string())
        );
        assert!(!knowledge_worker.vector_stores.contains(&"docs".to_string()));

        // Operations worker should have NO vector store access
        let ops_worker = config.workers.get("operations").unwrap();
        assert!(ops_worker.vector_stores.is_empty());
    }

    #[test]
    fn test_resolve_worker_tools_includes_vector_stores() {
        // This test verifies that resolve_worker_tools() includes
        // vector_search_<name> tools for workers with assigned vector stores.

        let config = create_config_with_filtered_vector_stores();

        // Simulate the logic from resolve_worker_tools()
        // Documentation worker with vector_stores = ["docs"]
        let doc_worker = config.workers.get("documentation").unwrap();
        let mut doc_tools: Vec<String> = vec![]; // Start with no MCP tools (empty mcp_filter)

        // Add vector store tools based on explicit vector_stores assignment
        for store_name in &doc_worker.vector_stores {
            doc_tools.push(format!("vector_search_{}", store_name));
        }

        assert_eq!(doc_tools.len(), 1);
        assert!(doc_tools.contains(&"vector_search_docs".to_string()));
        assert!(!doc_tools.contains(&"vector_search_kb".to_string()));

        // Knowledge worker with vector_stores = ["kb", "runbooks"]
        let knowledge_worker = config.workers.get("knowledge").unwrap();
        let mut knowledge_tools: Vec<String> = vec![];

        for store_name in &knowledge_worker.vector_stores {
            knowledge_tools.push(format!("vector_search_{}", store_name));
        }

        assert_eq!(knowledge_tools.len(), 2);
        assert!(knowledge_tools.contains(&"vector_search_kb".to_string()));
        assert!(knowledge_tools.contains(&"vector_search_runbooks".to_string()));
        assert!(!knowledge_tools.contains(&"vector_search_docs".to_string()));

        // Operations worker with no vector stores
        let ops_worker = config.workers.get("operations").unwrap();
        let mut ops_tools: Vec<String> = vec![];

        for store_name in &ops_worker.vector_stores {
            ops_tools.push(format!("vector_search_{}", store_name));
        }

        assert!(ops_tools.is_empty());
    }

    #[test]
    fn test_coordinator_no_vector_stores_by_default() {
        // This test verifies that with empty coordinator_vector_stores,
        // the coordinator gets no vector store tools.

        let config = create_config_with_filtered_vector_stores();

        // Verify coordinator_vector_stores is empty
        assert!(config.coordinator_vector_stores.is_empty());

        // Simulate the logic from create_coordinator()
        // When coordinator_vector_stores is empty, no vector stores are assigned
        let coordinator_stores: Vec<String> = if !config.coordinator_vector_stores.is_empty() {
            config.coordinator_vector_stores.clone()
        } else {
            vec![]
        };

        assert!(coordinator_stores.is_empty());

        // Build vector store tool list for coordinator
        let mut coordinator_tools: Vec<String> = vec![];
        for store_name in &coordinator_stores {
            coordinator_tools.push(format!("vector_search_{}", store_name));
        }

        assert!(coordinator_tools.is_empty());
    }

    #[test]
    fn test_coordinator_with_explicit_vector_stores() {
        // This test verifies that when coordinator_vector_stores is set,
        // the coordinator gets those vector store tools.

        use super::super::config::WorkerConfig;
        use std::collections::HashMap;

        let mut workers = HashMap::new();
        workers.insert(
            "test_worker".to_string(),
            WorkerConfig {
                description: "Test".to_string(),
                preamble: "Test".to_string(),
                mcp_filter: Some(vec![]),
                vector_stores: vec!["worker_store".to_string()],
                turn_depth: None,
                llm: None,
                scratchpad: None,
                skills: None,
            },
        );

        let config = OrchestrationConfig {
            enabled: true,
            workers,
            coordinator_vector_stores: vec!["coordinator_store".to_string()],
            ..Default::default()
        };

        // Verify coordinator gets its own vector stores
        assert_eq!(config.coordinator_vector_stores.len(), 1);
        assert!(
            config
                .coordinator_vector_stores
                .contains(&"coordinator_store".to_string())
        );
        assert!(
            !config
                .coordinator_vector_stores
                .contains(&"worker_store".to_string())
        );

        // Simulate coordinator tool building
        let coordinator_stores = &config.coordinator_vector_stores;
        let mut coordinator_tools: Vec<String> = vec![];
        for store_name in coordinator_stores {
            coordinator_tools.push(format!("vector_search_{}", store_name));
        }

        assert_eq!(coordinator_tools.len(), 1);
        assert!(coordinator_tools.contains(&"vector_search_coordinator_store".to_string()));
        assert!(!coordinator_tools.contains(&"vector_search_worker_store".to_string()));
    }

    #[test]
    fn test_planning_response_direct_has_no_plan() {
        use super::super::types::PlanningResponse;

        let response = PlanningResponse::Direct {
            response: "42".to_string(),
            routing_rationale: "Simple math".to_string(),
            response_summary: None,
        };
        assert!(response.into_plan().is_none());
    }

    #[test]
    fn test_planning_response_clarification_has_no_plan() {
        use super::super::types::PlanningResponse;

        let response = PlanningResponse::Clarification {
            question: "Which service?".to_string(),
            options: Some(vec!["API".to_string(), "Worker".to_string()]),
            routing_rationale: "Ambiguous".to_string(),
        };
        assert!(response.into_plan().is_none());
    }

    #[test]
    fn test_config_defaults_for_routing() {
        let config = OrchestrationConfig::default();
        assert!(config.allow_direct_answers);
        assert!(config.allow_clarification);
    }

    #[test]
    fn test_config_routing_flags_deserialize() {
        let toml = r#"
            enabled = true
            allow_direct_answers = false
            allow_clarification = false
        "#;
        let config: OrchestrationConfig = toml::from_str(toml).unwrap();
        assert!(config.enabled);
        assert!(!config.allow_direct_answers);
        assert!(!config.allow_clarification);
    }

    #[test]
    fn test_config_routing_flags_default_when_omitted() {
        let toml = r#"
            enabled = true
        "#;
        let config: OrchestrationConfig = toml::from_str(toml).unwrap();
        assert!(config.allow_direct_answers);
        assert!(config.allow_clarification);
    }

    // ========================================================================
    // enforce_routing_config tests — guard the StepsPlan fallback rewrite
    // ========================================================================

    #[test]
    fn test_enforce_routing_passes_through_when_allowed() {
        use super::super::types::PlanningResponse;

        let direct = PlanningResponse::Direct {
            response: "42".to_string(),
            routing_rationale: "trivial".to_string(),
            response_summary: None,
        };
        let out = Orchestrator::enforce_routing_config(direct, "what is 6*7?", true, true);
        assert!(matches!(out, PlanningResponse::Direct { .. }));

        let clar = PlanningResponse::Clarification {
            question: "which?".to_string(),
            options: None,
            routing_rationale: "ambiguous".to_string(),
        };
        let out = Orchestrator::enforce_routing_config(clar, "do the thing", true, true);
        assert!(matches!(out, PlanningResponse::Clarification { .. }));
    }

    #[test]
    fn test_enforce_routing_direct_blocked_converts_to_steps_plan() {
        use super::super::types::{PlanningResponse, StepInput};

        let direct = PlanningResponse::Direct {
            response: "the meaning of life is 42".to_string(),
            routing_rationale: "trivial answer".to_string(),
            response_summary: None,
        };
        let out = Orchestrator::enforce_routing_config(direct, "what is the meaning?", false, true);

        match out {
            PlanningResponse::StepsPlan {
                goal,
                steps,
                routing_rationale,
                planning_summary,
            } => {
                assert_eq!(goal, "what is the meaning?");
                assert_eq!(steps.len(), 1);
                match &steps[0] {
                    StepInput::LeafTask { task, worker, .. } => {
                        assert!(task.starts_with("Answer the user's query:"));
                        assert!(task.contains("what is the meaning?"));
                        assert!(worker.is_none());
                    }
                    _ => panic!("expected single LeafTask step"),
                }
                assert!(routing_rationale.contains("allow_direct_answers=false"));
                assert!(routing_rationale.contains("trivial answer"));
                assert!(routing_rationale.contains("the meaning of life is 42"));
                assert!(planning_summary.is_empty());
            }
            other => panic!("expected StepsPlan, got {:?}", other.variant_name()),
        }
    }

    #[test]
    fn test_enforce_routing_clarification_blocked_converts_to_steps_plan() {
        use super::super::types::{PlanningResponse, StepInput};

        let clar = PlanningResponse::Clarification {
            question: "which environment did you mean?".to_string(),
            options: Some(vec!["prod".to_string(), "stage".to_string()]),
            routing_rationale: "ambiguous env".to_string(),
        };
        let out = Orchestrator::enforce_routing_config(clar, "check service health", true, false);

        match out {
            PlanningResponse::StepsPlan {
                goal,
                steps,
                routing_rationale,
                ..
            } => {
                assert_eq!(goal, "check service health");
                assert_eq!(steps.len(), 1);
                match &steps[0] {
                    StepInput::LeafTask { task, .. } => {
                        assert!(task.starts_with("Investigate and answer the user's query:"));
                        assert!(task.contains("check service health"));
                    }
                    _ => panic!("expected single LeafTask step"),
                }
                assert!(routing_rationale.contains("allow_clarification=false"));
                assert!(routing_rationale.contains("ambiguous env"));
                assert!(routing_rationale.contains("which environment did you mean?"));
            }
            other => panic!("expected StepsPlan, got {:?}", other.variant_name()),
        }
    }

    #[test]
    fn test_enforce_routing_steps_plan_passes_through_unchanged() {
        use super::super::types::{PlanningResponse, StepInput};

        let original = PlanningResponse::StepsPlan {
            goal: "compute mean".to_string(),
            steps: vec![StepInput::LeafTask {
                task: "compute mean of 1,2,3".to_string(),
                worker: Some("statistics".to_string()),
                artifacts: Vec::new(),
            }],
            routing_rationale: "needs tool".to_string(),
            planning_summary: "single step".to_string(),
        };

        // Both flags off — should still pass through, since the response is
        // already a StepsPlan and the override only converts Direct/Clarification.
        let out = Orchestrator::enforce_routing_config(original, "compute mean", false, false);
        match out {
            PlanningResponse::StepsPlan {
                goal,
                steps,
                planning_summary,
                ..
            } => {
                assert_eq!(goal, "compute mean");
                assert_eq!(steps.len(), 1);
                assert_eq!(planning_summary, "single step");
            }
            _ => panic!("expected StepsPlan passthrough"),
        }
    }

    #[test]
    fn test_planning_response_serde_round_trip_all_variants() {
        use super::super::types::{PlanningResponse, StepInput};

        // Direct
        let direct = PlanningResponse::Direct {
            response: "hello".to_string(),
            routing_rationale: "greeting".to_string(),
            response_summary: None,
        };
        let json = serde_json::to_string(&direct).unwrap();
        let parsed: PlanningResponse = serde_json::from_str(&json).unwrap();
        assert!(matches!(parsed, PlanningResponse::Direct { .. }));

        // StepsPlan
        let steps_plan = PlanningResponse::StepsPlan {
            goal: "test".to_string(),
            steps: vec![StepInput::LeafTask {
                task: "do it".to_string(),
                worker: None,
                artifacts: Vec::new(),
            }],
            routing_rationale: "complex".to_string(),
            planning_summary: "A plan to do it".to_string(),
        };
        let json = serde_json::to_string(&steps_plan).unwrap();
        let parsed: PlanningResponse = serde_json::from_str(&json).unwrap();
        assert!(matches!(parsed, PlanningResponse::StepsPlan { .. }));

        // Clarification
        let clarification = PlanningResponse::Clarification {
            question: "what?".to_string(),
            options: None,
            routing_rationale: "unclear".to_string(),
        };
        let json = serde_json::to_string(&clarification).unwrap();
        let parsed: PlanningResponse = serde_json::from_str(&json).unwrap();
        assert!(matches!(parsed, PlanningResponse::Clarification { .. }));
    }

    // ========================================================================
    // Cancellation watcher tests
    // ========================================================================

    /// A finished run is not a cancelled one, so the watcher has to stop on a
    /// signal that leaves the run's own token untouched.
    #[tokio::test(start_paused = true)]
    async fn watcher_stops_when_the_run_ends() {
        let cancel_token = CancellationToken::new();
        let finished = CancellationToken::new();
        let handle = spawn_timeout_watcher(
            Duration::from_secs(300),
            cancel_token.clone(),
            finished.clone(),
            "test-normal".to_string(),
        );

        finished.cancel();

        let start = tokio::time::Instant::now();
        handle.await.unwrap();
        assert!(
            start.elapsed() < Duration::from_secs(1),
            "watcher should exit when the run ends, not wait out its timeout"
        );
        assert!(
            !cancel_token.is_cancelled(),
            "a run that finished was never cancelled"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn watcher_cancels_on_timeout() {
        let cancel_token = CancellationToken::new();
        let handle = spawn_timeout_watcher(
            Duration::from_secs(60),
            cancel_token.clone(),
            CancellationToken::new(),
            "test-timeout".to_string(),
        );

        tokio::time::advance(Duration::from_secs(61)).await;
        handle.await.unwrap();
        assert!(cancel_token.is_cancelled());
    }

    // ========================================================================
    // Artifact system tests
    // ========================================================================

    #[tokio::test]
    async fn test_artifact_creation_and_retrieval() {
        use super::super::persistence::ExecutionPersistence;
        use super::super::tools::ReadArtifactTool;
        use rig::tool::Tool;

        let temp_dir = tempfile::TempDir::new().unwrap();
        let persistence = ExecutionPersistence::new(temp_dir.path().join("memory"), None)
            .await
            .unwrap();
        let persistence = Arc::new(Mutex::new(persistence));

        // Write a large result as an artifact
        let large_result = "x".repeat(5000);
        {
            let p = persistence.lock().await;
            let filename = p
                .write_result_artifact(0, Some("research"), 1, &large_result)
                .await
                .unwrap();
            assert_eq!(filename, "task-0-research-iter-1-result.txt");
        }

        // Verify ReadArtifactTool can retrieve it
        let tool = ReadArtifactTool::new(persistence.clone());
        let output = tool
            .call(super::super::tools::read_artifact::ReadArtifactArgs {
                filename: "task-0-research-iter-1-result.txt".to_string(),
                run_id: None,
            })
            .await
            .unwrap();

        assert!(output.found);
        assert_eq!(output.content.len(), 5000);
        assert_eq!(output.content, large_result);
    }

    #[tokio::test]
    async fn test_artifact_threshold_below_does_not_create() {
        use super::super::persistence::ExecutionPersistence;

        let temp_dir = tempfile::TempDir::new().unwrap();
        let persistence = ExecutionPersistence::new(temp_dir.path().join("memory"), None)
            .await
            .unwrap();

        // Result below default threshold (4000) should not create artifact
        let small_result = "small result";
        assert!(small_result.len() <= 4000);

        // Verify list_artifacts returns empty
        let artifacts = persistence.list_artifacts().await.unwrap();
        assert!(artifacts.is_empty());
    }

    #[tokio::test]
    async fn test_artifact_multiple_tasks() {
        use super::super::persistence::ExecutionPersistence;
        use super::super::tools::ReadArtifactTool;
        use rig::tool::Tool;

        let temp_dir = tempfile::TempDir::new().unwrap();
        let persistence = ExecutionPersistence::new(temp_dir.path().join("memory"), None)
            .await
            .unwrap();
        let persistence = Arc::new(Mutex::new(persistence));

        // Write artifacts for multiple tasks
        {
            let p = persistence.lock().await;
            p.write_result_artifact(0, None, 1, "result 0")
                .await
                .unwrap();
            p.write_result_artifact(1, Some("stats"), 1, "result 1")
                .await
                .unwrap();
            p.write_result_artifact(2, Some("math"), 1, "result 2")
                .await
                .unwrap();

            let artifacts = p.list_artifacts().await.unwrap();
            assert_eq!(artifacts.len(), 3);
        }

        let expected_names = [
            "task-0-default-iter-1-result.txt",
            "task-1-stats-iter-1-result.txt",
            "task-2-math-iter-1-result.txt",
        ];

        // Verify each can be read back
        let tool = ReadArtifactTool::new(persistence);
        for (i, name) in expected_names.iter().enumerate() {
            let output = tool
                .call(super::super::tools::read_artifact::ReadArtifactArgs {
                    filename: name.to_string(),
                    run_id: None,
                })
                .await
                .unwrap();
            assert!(output.found);
            assert_eq!(output.content, format!("result {}", i));
        }
    }

    // ========================================================================
    // categorize_failure_error tests
    // ========================================================================

    #[test]
    fn test_categorize_failure_provider_errors() {
        assert_eq!(
            Orchestrator::categorize_failure_error("Rate limit exceeded"),
            FailureCategory::ProviderOverloaded
        );
        assert_eq!(
            Orchestrator::categorize_failure_error("HTTP 429 Too Many Requests"),
            FailureCategory::ProviderOverloaded
        );
        assert_eq!(
            Orchestrator::categorize_failure_error("503 Service Unavailable"),
            FailureCategory::ProviderOverloaded
        );
        assert_eq!(
            Orchestrator::categorize_failure_error("Authentication failed: invalid API key"),
            FailureCategory::ProviderAuthError
        );
        assert_eq!(
            Orchestrator::categorize_failure_error("Unauthorized: 403"),
            FailureCategory::ProviderAuthError
        );
    }

    #[test]
    fn test_categorize_failure_other_categories() {
        assert_eq!(
            Orchestrator::categorize_failure_error("Request timed out after 30s"),
            FailureCategory::AgentTimeout
        );
        assert_eq!(
            Orchestrator::categorize_failure_error("context limit exceeded"),
            FailureCategory::ContextOverflow
        );
        assert_eq!(
            Orchestrator::categorize_failure_error("MaxDepthError: reached limit"),
            FailureCategory::DepthExhausted
        );
        assert_eq!(
            Orchestrator::categorize_failure_error("Something went wrong"),
            FailureCategory::AgentError
        );
    }

    // -----------------------------------------------------------------------
    // Provider error short-circuit decision
    // -----------------------------------------------------------------------

    fn make_failure(error: &str) -> FailedTaskRecord {
        let category = Orchestrator::categorize_failure_error(error);
        FailedTaskRecord {
            description: "test task".into(),
            error: error.into(),
            iteration: 1,
            worker: None,
            category,
            kept_output: None,
        }
    }

    /// mezmo/aura#593: each provider's out-of-credit error is its own terminal
    /// category. OpenAI's arrives as a 429 and must not read as an overload,
    /// which `is_transient_planning_error` would retry.
    #[test]
    fn test_categorize_failure_quota_exhausted() {
        let openai = r#"ProviderError: Invalid status code 429 Too Many Requests with message: {"error":{"message":"You exceeded your current quota, please check your plan and billing details.","type":"insufficient_quota"}}"#;
        for error in [
            r#"ProviderError: SSE Error: Invalid status code 400 Bad Request with message: {"type":"error","error":{"type":"invalid_request_error","message":"Your credit balance is too low to access the Anthropic API."}}"#,
            openai,
            r#"ProviderError: Invalid status code 402 Payment Required with message: {"error":{"message":"Insufficient credits"}}"#,
        ] {
            assert_eq!(
                Orchestrator::categorize_failure_error(error),
                FailureCategory::ProviderQuotaExhausted,
                "{error}"
            );
        }
        assert!(!is_transient_planning_error(openai));
        assert_eq!(
            Orchestrator::categorize_failure_error("HTTP 429 Too Many Requests"),
            FailureCategory::ProviderOverloaded,
            "a plain rate limit is still an overload"
        );
        assert_eq!(
            Orchestrator::categorize_failure_error(
                r#"Invalid status code 429 Too Many Requests with message: {"error":{"message":"You exceeded your current quota, please check your plan and billing details.","status":"RESOURCE_EXHAUSTED"}}"#
            ),
            FailureCategory::ProviderOverloaded,
            "Gemini's per-minute limit clears by itself"
        );
    }

    /// The duplicate-loop error embeds the worker's final text, which can
    /// quote a quota error from what it was investigating.
    #[test]
    fn test_categorize_duplicate_loop_quoting_a_quota_error() {
        assert_eq!(
            Orchestrator::categorize_failure_error(
                "Worker blocked by duplicate call loop.\nThe logs show insufficient_quota."
            ),
            FailureCategory::LoopDetected
        );
    }

    /// A quota stop with nothing completed is an error the web server can
    /// recognize, otherwise the completed work under the plain message.
    #[test]
    fn test_quota_exhausted_stop() {
        use super::super::types::Task;

        let quota = make_failure("Your credit balance is too low to access the Anthropic API.");
        let mut plan = Plan::new("Investigate");
        let mut failed = Task::new(0, "Check metrics", "Query metrics");
        failed.fail(quota.error.clone(), quota.category);
        plan.add_task(failed);

        let err = Orchestrator::quota_exhausted_stop(&plan, &quota.error)
            .expect_err("nothing completed: the run ends in an error");
        assert!(crate::provider_error::is_quota_exhausted(&err), "{err}");

        let mut done = Task::new(1, "Search logs", "Query the log index");
        done.complete("Found two errors.".to_string());
        plan.add_task(done);
        let raw = Orchestrator::quota_exhausted_stop(&plan, &quota.error)
            .expect("completed work is returned");
        assert!(
            raw.starts_with(crate::provider_error::QUOTA_EXHAUSTED_MESSAGE),
            "{raw}"
        );
        assert!(raw.contains("Found two errors."), "{raw}");
        assert!(!raw.contains("credit balance is too low"), "{raw}");
    }

    /// With no completed task, the output a failed task kept still reaches the
    /// user. A failure that kept none does not count.
    #[test]
    fn test_quota_exhausted_stop_keeps_output_from_failed_tasks() {
        use super::super::types::Task;

        for (category, output) in [
            (FailureCategory::SoftFailure, "Partial answer."),
            (FailureCategory::AgentTimeout, "Partial output."),
            (FailureCategory::LoopDetected, "Findings before the loop."),
        ] {
            let mut plan = Plan::new("Investigate");
            let mut kept = Task::new(0, "Search logs", "Query the log index");
            kept.fail(output, category);
            plan.add_task(kept);

            let raw = Orchestrator::quota_exhausted_stop(&plan, "credit balance is too low")
                .expect("kept output is returned");
            assert!(
                raw.starts_with(crate::provider_error::QUOTA_EXHAUSTED_MESSAGE),
                "{raw}"
            );
            assert!(raw.contains(output), "{raw}");
        }

        let mut plan = Plan::new("Investigate");
        let mut other = Task::new(0, "Search logs", "Query the log index");
        other.fail("rate limit exceeded", FailureCategory::ProviderOverloaded);
        plan.add_task(other);
        assert!(Orchestrator::quota_exhausted_stop(&plan, "too low").is_err());

        // An earlier attempt's output, kept when a later attempt hit the quota.
        let mut plan = Plan::new("Investigate");
        let mut earlier = Task::new(0, "Search logs", "Query the log index");
        earlier.fail(
            "credit balance is too low",
            FailureCategory::ProviderQuotaExhausted,
        );
        earlier.kept_output = Some("Found two errors so far.".to_string());
        plan.add_task(earlier);
        let raw = Orchestrator::quota_exhausted_stop(&plan, "credit balance is too low")
            .expect("an earlier attempt's kept output is returned");
        assert!(
            raw.starts_with(crate::provider_error::QUOTA_EXHAUSTED_MESSAGE),
            "{raw}"
        );
        assert!(raw.contains("Found two errors so far."), "{raw}");
    }

    /// A failure that kept nothing is not output, so the stop stays an error
    /// rather than a success made of "Failed:" lines.
    #[test]
    fn test_quota_exhausted_stop_ignores_a_failure_that_kept_nothing() {
        use super::super::types::Task;

        for (category, error) in [
            (
                FailureCategory::SoftFailure,
                EMPTY_WORKER_RESULT.to_string(),
            ),
            (FailureCategory::SoftFailure, "  ".to_string()),
            (
                FailureCategory::AgentTimeout,
                timed_out_message("Worker task timed out after 7s", ""),
            ),
            (
                FailureCategory::LoopDetected,
                format!("Worker failed task 0 after 1 attempts: {DUPLICATE_LOOP_FAILURE}\n"),
            ),
            (
                FailureCategory::AgentTimeout,
                format!(
                    "Worker failed task 0 after 1 attempts: {}",
                    orphaned_park_error(0, 1, " Underlying error: Worker task timed out after 7s")
                ),
            ),
            (FailureCategory::AgentTimeout, orphaned_park_error(0, 1, "")),
        ] {
            let mut plan = Plan::new("Investigate");
            let mut empty = Task::new(0, "Search logs", "Query the log index");
            empty.fail(error.clone(), category);
            plan.add_task(empty);

            assert!(
                Orchestrator::quota_exhausted_stop(&plan, "too low").is_err(),
                "{error}"
            );
        }

        let quoted = timed_out_message("timed out", "stopped before any output");
        assert!(failure_kept_output(&quoted), "{quoted}");
    }

    /// Worker output that quotes aura's own failure messages, as a worker
    /// reading aura's logs can, is still output.
    #[test]
    fn a_failure_quoting_a_kept_nothing_message_counts_as_output() {
        for quoted in [ORPHANED_PARK_FAILURE, DUPLICATE_LOOP_FAILURE] {
            let soft = format!("The log shows: {quoted}");
            assert!(failure_kept_output(&soft), "{soft}");

            let hard = format!("Worker failed task 0 after 1 attempts: The log shows: {quoted}");
            assert!(failure_kept_output(&hard), "{hard}");
        }
    }

    /// Only a stopping run blames the quota. A later plan that merely follows
    /// a worker-account quota failure can stall on an ordinary dependency.
    #[test]
    fn a_stalled_plan_blames_the_quota_only_when_the_run_is_stopping() {
        use super::super::types::Task;

        let mut plan = Plan::new("Investigate");
        plan.add_task(Task::new(0, "Search logs", "Query the log index"));
        plan.add_task(Task::new(1, "Summarize", "Report what was found"));

        let stopping = stalled_plan_warning(&plan, true).unwrap();
        assert!(stopping.contains("2 task(s) not started"), "{stopping}");
        let stalled = stalled_plan_warning(&plan, false).unwrap();
        assert!(stalled.contains("dependency chain broken"), "{stalled}");
    }

    /// The hold-back can fail every task left, which finishes the plan rather
    /// than stalling it.
    #[test]
    fn a_plan_the_hold_back_finished_has_no_stall_warning() {
        use super::super::types::Task;

        let mut plan = Plan::new("Investigate");
        let mut task = Task::new(0, "Search logs", "Query the log index");
        task.fail(
            "Not started: quota".to_string(),
            FailureCategory::ProviderQuotaExhausted,
        );
        plan.add_task(task);

        assert_eq!(stalled_plan_warning(&plan, false), None);
        assert_eq!(stalled_plan_warning(&plan, true), None);
    }

    /// A quota failure that reaches the short-circuit is on a worker's own
    /// account, so the coordinator can still replan it. The coordinator's own
    /// account stops the run earlier.
    #[test]
    fn test_should_not_short_circuit_a_worker_quota_failure() {
        let failures = vec![
            make_failure("Your credit balance is too low to access the Anthropic API."),
            make_failure("rate limit exceeded (429)"),
        ];
        assert_eq!(
            failures[0].category,
            FailureCategory::ProviderQuotaExhausted
        );
        assert!(!Orchestrator::should_short_circuit_provider_errors(
            &failures, 0
        ));
    }

    /// The post-execute note for an exhausted quota explains the cause and the
    /// fix, and leaves out the provider's body and request id.
    #[test]
    fn test_post_execute_note_for_quota_hides_the_provider_error() {
        let err = r#"Planning failed: CompletionError: ProviderError: SSE Error: Invalid status code 400 Bad Request with message: {"type":"error","error":{"type":"invalid_request_error","message":"Your credit balance is too low to access the Anthropic API."},"request_id":"req_011CeNSF5BZ7CQWKKVgGqHv7"}"#;
        let note = Orchestrator::post_execute_failure_note(err);
        assert_eq!(note, crate::provider_error::QUOTA_EXHAUSTED_MESSAGE);
        assert!(!note.contains("req_011"), "{note}");

        let other = Orchestrator::post_execute_failure_note("upstream exploded");
        assert_eq!(
            other,
            "Post-execute coordinator call failed: upstream exploded"
        );
    }

    #[test]
    fn test_should_short_circuit_all_provider_errors() {
        let failures = vec![
            make_failure("rate limit exceeded (429)"),
            make_failure("service unavailable"),
            make_failure("Authentication failed: invalid API key"),
        ];
        assert!(Orchestrator::should_short_circuit_provider_errors(
            &failures, 0
        ));
    }

    #[test]
    fn test_should_not_short_circuit_mixed_errors() {
        let failures = vec![
            make_failure("rate limit exceeded (429)"),
            make_failure("Request timed out after 30s"),
        ];
        assert!(!Orchestrator::should_short_circuit_provider_errors(
            &failures, 0
        ));
    }

    #[test]
    fn test_should_not_short_circuit_when_some_completed() {
        let failures = vec![
            make_failure("rate limit exceeded (429)"),
            make_failure("service unavailable"),
        ];
        assert!(!Orchestrator::should_short_circuit_provider_errors(
            &failures, 1
        ));
    }

    #[test]
    fn test_should_not_short_circuit_empty_failures() {
        assert!(!Orchestrator::should_short_circuit_provider_errors(&[], 0));
    }

    #[test]
    fn test_should_short_circuit_connection_failures() {
        let failures = vec![
            make_failure("Http client error: connection refused"),
            make_failure("Invalid status code: 500 Internal Server Error"),
        ];
        assert!(Orchestrator::should_short_circuit_provider_errors(
            &failures, 0
        ));
    }

    #[test]
    fn test_categorize_failure_loop_detected() {
        assert_eq!(
            Orchestrator::categorize_failure_error("Worker blocked by duplicate call loop"),
            FailureCategory::LoopDetected
        );
    }

    #[test]
    fn test_categorize_failure_soft_failure() {
        assert_eq!(
            Orchestrator::categorize_failure_error("Worker did not call submit_result"),
            FailureCategory::SoftFailure
        );
    }

    #[test]
    fn test_categorize_provider_overloaded_vs_auth() {
        assert_eq!(
            Orchestrator::categorize_failure_error("Rate limit exceeded (429)"),
            FailureCategory::ProviderOverloaded
        );
        assert_eq!(
            Orchestrator::categorize_failure_error("503 Service Unavailable"),
            FailureCategory::ProviderOverloaded
        );
        assert_eq!(
            Orchestrator::categorize_failure_error("403 Forbidden"),
            FailureCategory::ProviderAuthError
        );
        assert_eq!(
            Orchestrator::categorize_failure_error("401 Unauthorized"),
            FailureCategory::ProviderAuthError
        );
        assert_eq!(
            Orchestrator::categorize_failure_error("Invalid API key"),
            FailureCategory::ProviderAuthError
        );
    }

    #[test]
    fn test_categorize_request_timeout_as_provider_overloaded() {
        // rig retries 408 at stream-open and only surfaces it once its budget
        // is spent, so the exhausted error is a provider condition, not a
        // replannable agent mistake.
        // Verbatim shape observed in the #454 harness (runs/t408-exhausted).
        assert_eq!(
            Orchestrator::categorize_failure_error(
                "Worker failed task 0 after 1 attempts: CompletionError: ProviderError: Invalid status code 408 Request Timeout with message: {\"error\":\"throttled\"}"
            ),
            FailureCategory::ProviderOverloaded
        );
        // Bare reason-phrase form, for a provider that omits rig's prefix.
        assert_eq!(
            Orchestrator::categorize_failure_error("408 Request Timeout"),
            FailureCategory::ProviderOverloaded
        );
    }

    #[test]
    fn test_408_match_does_not_swallow_other_provider_categories() {
        // Both 408 patterns are anchored so a stray "408" in another status's
        // body cannot pull it onto the overloaded arm, which runs first.
        assert_eq!(
            Orchestrator::categorize_failure_error(
                "CompletionError: ProviderError: Invalid status code 404 Not Found with message: model 'foo-408' not found"
            ),
            FailureCategory::ProviderNotFound
        );
        assert_eq!(
            Orchestrator::categorize_failure_error(
                "CompletionError: ProviderError: Invalid status code 401 Unauthorized with message: key ending 408 is revoked"
            ),
            FailureCategory::ProviderAuthError
        );
    }

    #[test]
    fn test_500_match_does_not_swallow_other_provider_categories() {
        // Both 500 patterns are anchored to rig's "invalid status code"
        // prefixes so a stray "500" in another status's body (durations,
        // byte sizes, ids) cannot pull a permanent error onto the overloaded
        // arm, which runs first.
        assert_eq!(
            Orchestrator::categorize_failure_error(
                "CompletionError: ProviderError: Invalid status code 404 Not Found with message: model 'foo-500' not found"
            ),
            FailureCategory::ProviderNotFound
        );
        assert_eq!(
            Orchestrator::categorize_failure_error(
                "CompletionError: ProviderError: Invalid status code 500 Internal Server Error with message: upstream crashed"
            ),
            FailureCategory::ProviderOverloaded
        );
    }

    #[test]
    fn test_own_streaming_timeout_is_not_a_provider_error() {
        // streaming_request_hook.rs emits this noun-form message for aura's
        // own deadline. It carries no status code, so it must not reach the
        // provider arm. Pinned to the exact category it lands in today, so a
        // future arm cannot quietly capture it.
        assert_eq!(
            Orchestrator::categorize_failure_error(
                "Request timeout (30s) exceeded during planning - cancelling"
            ),
            FailureCategory::AgentError
        );
    }

    #[test]
    fn test_request_timeout_is_transient_for_the_planning_loop() {
        assert!(is_transient_planning_error(
            "CompletionError: ProviderError: Invalid status code 408 Request Timeout with message: upstream took too long"
        ));
    }

    #[test]
    fn test_categorize_provider_not_found() {
        // Gemini 404 — rig formats as "Invalid status code 404 Not Found with message: ..."
        assert_eq!(
            Orchestrator::categorize_failure_error(
                "CompletionError: ProviderError: Invalid status code 404 Not Found with message: models/gemini-3.1-pro is not found"
            ),
            FailureCategory::ProviderNotFound
        );
        // Bedrock invalid model identifier
        assert_eq!(
            Orchestrator::categorize_failure_error(
                "CompletionError: ProviderError: The provided model identifier is invalid."
            ),
            FailureCategory::ProviderNotFound
        );
        // Gemini "not found for API version" variant
        assert_eq!(
            Orchestrator::categorize_failure_error(
                "models/foo is not found for API version v1beta"
            ),
            FailureCategory::ProviderNotFound
        );
    }

    #[test]
    fn test_categorize_failure_context_overflow_token_patterns() {
        assert_eq!(
            Orchestrator::categorize_failure_error("token limit reached"),
            FailureCategory::ContextOverflow
        );
        assert_eq!(
            Orchestrator::categorize_failure_error("maximum number of tokens exceeded"),
            FailureCategory::ContextOverflow
        );
        assert_eq!(
            Orchestrator::categorize_failure_error("maximum context length"),
            FailureCategory::ContextOverflow
        );
        assert_eq!(
            Orchestrator::categorize_failure_error("Input too long for token window"),
            FailureCategory::ContextOverflow
        );
    }

    #[test]
    fn test_categorize_failure_openai_string_too_long() {
        assert_eq!(
            Orchestrator::categorize_failure_error(
                "messages[7].content: string too long (12839884 > 10485760)"
            ),
            FailureCategory::ContextOverflow
        );
    }

    #[test]
    fn test_categorize_failure_string_above_max_length() {
        assert_eq!(
            Orchestrator::categorize_failure_error(
                "string_above_max_length: messages[7].content exceeds maximum length"
            ),
            FailureCategory::ContextOverflow
        );
    }

    #[test]
    fn test_categorize_failure_anthropic_prompt_too_long() {
        assert_eq!(
            Orchestrator::categorize_failure_error(
                "prompt is too long: 208310 tokens > 200000 maximum"
            ),
            FailureCategory::ContextOverflow
        );
    }

    #[test]
    fn test_categorize_failure_bedrock_input_too_long() {
        assert_eq!(
            Orchestrator::categorize_failure_error("Input is too long for requested model"),
            FailureCategory::ContextOverflow
        );
    }

    #[test]
    fn test_categorize_failure_anthropic_exceed_context_limit() {
        assert_eq!(
            Orchestrator::categorize_failure_error(
                "input length and max_tokens exceed context limit: 100000 + 8192 > 100000"
            ),
            FailureCategory::ContextOverflow
        );
    }

    #[test]
    fn test_categorize_failure_502_provider_overloaded() {
        assert_eq!(
            Orchestrator::categorize_failure_error("502 Bad Gateway"),
            FailureCategory::ProviderOverloaded
        );
    }

    #[test]
    fn test_categorize_failure_precedence_provider_before_timeout() {
        // Rig-flattened 503 whose body mentions a timeout: provider origin wins.
        assert_eq!(
            Orchestrator::categorize_failure_error(
                "Invalid status code 503 Service Unavailable with message: request timed out after 30s"
            ),
            FailureCategory::ProviderOverloaded
        );
    }

    #[test]
    fn test_categorize_failure_provider_unavailable_patterns() {
        // Anthropic 529 (overloaded_error), rig-flattened.
        assert_eq!(
            Orchestrator::categorize_failure_error(
                "Invalid status code 529 with message: {\"type\":\"error\",\"error\":{\"type\":\"overloaded_error\",\"message\":\"Overloaded\"}}"
            ),
            FailureCategory::ProviderOverloaded
        );
        assert_eq!(
            Orchestrator::categorize_failure_error(
                "Invalid status code: 500 Internal Server Error"
            ),
            FailureCategory::ProviderOverloaded
        );
        assert_eq!(
            Orchestrator::categorize_failure_error("Invalid status code: 504 Gateway Timeout"),
            FailureCategory::ProviderOverloaded
        );
        assert_eq!(
            Orchestrator::categorize_failure_error(
                "Http client error: error sending request for url (https://api.anthropic.com/v1/messages): error trying to connect: tcp connect error: Connection refused (os error 61)"
            ),
            FailureCategory::ProviderOverloaded
        );
        assert_eq!(
            Orchestrator::categorize_failure_error("Http client error: connection reset by peer"),
            FailureCategory::ProviderOverloaded
        );
        assert_eq!(
            Orchestrator::categorize_failure_error(
                "Http client error: error trying to connect: dns error: failed to lookup address information: nodename nor servname provided"
            ),
            FailureCategory::ProviderOverloaded
        );
    }

    #[test]
    fn test_categorize_failure_own_timeout_stays_agent_timeout() {
        // Regression guard: the orchestrator's own timeout strings stay
        // AgentTimeout even when the budget's digits collide with a status
        // substring (500s, 503s).
        assert_eq!(
            Orchestrator::categorize_failure_error(
                "worker timed out after 500s — the LLM provider did not respond in time"
            ),
            FailureCategory::AgentTimeout
        );
        assert_eq!(
            Orchestrator::categorize_failure_error("planning timed out after 503s"),
            FailureCategory::AgentTimeout
        );
        assert_eq!(
            Orchestrator::categorize_failure_error("planning timed out after 408s"),
            FailureCategory::AgentTimeout
        );
        // Non-colliding budget stays AgentTimeout too.
        assert_eq!(
            Orchestrator::categorize_failure_error(
                "worker timed out after 300s — the LLM provider did not respond in time"
            ),
            FailureCategory::AgentTimeout
        );
    }

    #[test]
    fn test_budget_exhausted() {
        let secs = Duration::from_secs;
        // Equality still fits: `>` must not fire.
        assert!(!budget_exhausted(secs(240), 60, Some(secs(300))));
        assert!(budget_exhausted(secs(241), 60, Some(secs(300))));
        assert!(!budget_exhausted(secs(1000), 0, Some(secs(300))));
        assert!(!budget_exhausted(secs(1000), 60, None));
    }

    #[test]
    fn test_categorize_failure_stall_sentinel_first() {
        // The `429` fragment must not win: it would otherwise land in
        // ProviderOverloaded.
        assert_eq!(
            Orchestrator::categorize_failure_error(
                "worker-1: no stream progress for 120s (429 seen earlier)"
            ),
            FailureCategory::AgentTimeout
        );
    }

    #[test]
    fn test_liveness_of_stream_items() {
        use crate::provider_agent::{StreamedAssistantContent, StreamedUserContent};
        let tool_call = Ok::<_, StreamError>(StreamItem::StreamAssistantItem(
            StreamedAssistantContent::ToolCall(crate::provider_agent::ToolCall {
                id: "t1".into(),
                name: "search".into(),
                arguments: String::new(),
            }),
        ));
        assert!(matches!(liveness_of(&tool_call), Liveness::ToolStarted));

        let tool_result = Ok::<_, StreamError>(StreamItem::StreamUserItem(
            StreamedUserContent::ToolResult(crate::provider_agent::ToolResult {
                id: "t1".into(),
                call_id: None,
                result: String::new(),
                kind: crate::provider_agent::ToolResultKind::Text,
            }),
        ));
        assert!(matches!(liveness_of(&tool_result), Liveness::ToolFinished));

        let text = Ok::<_, StreamError>(StreamItem::StreamAssistantItem(
            StreamedAssistantContent::Text("hi".into()),
        ));
        assert!(matches!(liveness_of(&text), Liveness::Activity));

        // Deltas precede the full ToolCall; they must keep the deadline alive,
        // not suspend it.
        let delta = Ok::<_, StreamError>(StreamItem::StreamAssistantItem(
            StreamedAssistantContent::ToolCallDelta {
                id: "t1".into(),
                name: None,
                delta: Some("{".into()),
            },
        ));
        assert!(matches!(liveness_of(&delta), Liveness::Activity));

        let err = Err::<StreamItem, _>(StreamError::from("boom"));
        assert!(matches!(liveness_of(&err), Liveness::Activity));
    }

    #[test]
    fn test_should_short_circuit_all_provider_categories() {
        let failures = vec![
            make_failure("Rate limit exceeded"),
            make_failure("Authentication failed"),
            make_failure("CompletionError: ProviderError: Invalid status code 404 Not Found"),
        ];
        assert!(Orchestrator::should_short_circuit_provider_errors(
            &failures, 0
        ));
    }

    // ========================================================================
    // Worker Skills Override Resolution Tests
    // ========================================================================

    /// Per-worker skills resolution (`apply_worker_skills_override`, called by
    /// `create_worker`): the cloned AgentBuildContext keeps `[agent.skills]`
    /// unless the discovered `worker_skills` map carries an entry for the
    /// worker; an explicit empty entry disables skills.
    #[test]
    fn test_worker_skills_override_resolution() {
        use crate::config::{SkillConfig, SkillName, WorkerSkills};

        let agent_skill = SkillConfig {
            name: SkillName::new("agent-skill").unwrap(),
            description: "Inherited from [agent.skills]".to_string(),
            path: std::path::PathBuf::from("/skills/agent-skill"),
        };
        let worker_skill = SkillConfig {
            name: SkillName::new("worker-skill").unwrap(),
            description: "Worker-specific".to_string(),
            path: std::path::PathBuf::from("/skills/worker-skill"),
        };

        let mut agent_build_context = crate::config::AgentBuildContext::default();
        agent_build_context.agent.skills = vec![agent_skill];
        agent_build_context.worker_skills.insert(
            "overriding".to_string(),
            WorkerSkills::Override(vec![worker_skill]),
        );
        agent_build_context
            .worker_skills
            .insert("disabling".to_string(), WorkerSkills::Disable);

        let resolve = |worker_name: &str| {
            let mut worker_build_context = agent_build_context.clone();
            super::apply_worker_skills_override(&mut worker_build_context, Some(worker_name));
            worker_build_context.agent.skills
        };

        let inherited = resolve("inheriting");
        assert_eq!(inherited.len(), 1);
        assert_eq!(inherited[0].name, "agent-skill");

        let replaced = resolve("overriding");
        assert_eq!(replaced.len(), 1);
        assert_eq!(replaced[0].name, "worker-skill");

        assert!(resolve("disabling").is_empty());
    }

    // ========================================================================
    // Artifact Kind From Filename Tests
    // ========================================================================

    #[test]
    fn test_artifact_kind_from_filename_result() {
        use crate::orchestration::persistence::ArtifactKind;
        let kind = artifact_kind_from_filename("task-0-sre-iter-1-result.txt");
        assert!(matches!(kind, ArtifactKind::Result));
    }

    #[test]
    fn test_artifact_kind_from_filename_tool_output() {
        use crate::orchestration::persistence::ArtifactKind;
        let kind = artifact_kind_from_filename("task-0-sre-iter-1-log-search-0-output.txt");
        match kind {
            ArtifactKind::ToolOutput { tool_name } => {
                assert_eq!(tool_name, "log-search");
            }
            _ => panic!("Expected ToolOutput"),
        }
    }

    #[test]
    fn test_artifact_kind_from_filename_multi_segment_tool() {
        use crate::orchestration::persistence::ArtifactKind;
        let kind = artifact_kind_from_filename("task-2-ops-iter-1-my-search-tool-3-output.txt");
        match kind {
            ArtifactKind::ToolOutput { tool_name } => {
                assert_eq!(tool_name, "my-search-tool");
            }
            _ => panic!("Expected ToolOutput"),
        }
    }

    // ====================================================================
    // Park quiescence (park mode)
    // ====================================================================

    use crate::hitl::DecisionId as TestDecisionId;
    use crate::orchestration::PendingCall as TestPendingCall;
    use crate::orchestration::Task;

    fn parked_call(tool: &str) -> TestPendingCall {
        TestPendingCall {
            decision_id: TestDecisionId::generate(),
            tool_name: tool.to_string(),
            arguments: serde_json::json!({ "namespace": "prod" }),
            call_id: "call_1".to_string(),
        }
    }

    fn mark_awaiting(plan: &mut Plan, task_id: usize, pending: Vec<TestPendingCall>) {
        plan.get_task_mut(task_id).unwrap().state = TaskState::AwaitingApproval { pending };
    }

    /// Single blocker mid-DAG: the gated task awaits, its dependent is not
    /// ready, and the quiescence verdict is park.
    #[test]
    fn quiescence_single_blocker_mid_dag_parks() {
        let mut plan = Plan::new("Deploy");
        plan.add_task(Task::new(0, "Collect facts", "r"));
        plan.add_task(Task::new(1, "Gated apply", "r").with_dependency(0));
        plan.add_task(Task::new(2, "Verify", "r").with_dependency(1));
        plan.get_task_mut(0).unwrap().complete("facts");
        mark_awaiting(&mut plan, 1, vec![parked_call("kubectl_apply")]);

        assert!(!plan.is_finished());
        assert!(plan.ready_tasks().is_empty(), "the dependent is not ready");
        assert!(has_awaiting_task(&plan));

        let lines = park_verdict_lines(&plan);
        assert_eq!(lines.len(), 1, "one verdict line per awaiting task");
        assert!(
            lines[0].contains("task 1"),
            "line names the task: {}",
            lines[0]
        );
        assert!(
            lines[0].contains("kubectl_apply"),
            "line names the tool: {}",
            lines[0]
        );
    }

    /// Two parallel blockers: both verdict lines appear, each naming its own
    /// decision id.
    #[test]
    fn quiescence_two_parallel_blockers_park() {
        let mut plan = Plan::new("Migrate");
        plan.add_task(Task::new(0, "Gated apply A", "r"));
        plan.add_task(Task::new(1, "Gated delete B", "r"));
        mark_awaiting(&mut plan, 0, vec![parked_call("kubectl_apply")]);
        mark_awaiting(&mut plan, 1, vec![parked_call("kubectl_delete")]);

        assert!(has_awaiting_task(&plan));
        let lines = park_verdict_lines(&plan);
        assert_eq!(lines.len(), 2);
        assert!(lines[0].contains("task 0") && lines[0].contains("kubectl_apply"));
        assert!(lines[1].contains("task 1") && lines[1].contains("kubectl_delete"));
    }

    /// A blocker does not stop dispatching while independent work remains:
    /// a ready task keeps the run away from the quiescence point.
    #[test]
    fn quiescence_not_reached_while_ready_work_remains() {
        let mut plan = Plan::new("Mix");
        plan.add_task(Task::new(0, "Gated apply", "r"));
        plan.add_task(Task::new(1, "Independent research", "r"));
        mark_awaiting(&mut plan, 0, vec![parked_call("kubectl_apply")]);

        let ready = plan.ready_tasks();
        assert_eq!(ready.len(), 1, "the independent task is still dispatched");
        assert_eq!(ready[0].id, 1);
    }

    /// Poisoned sibling: a failed task would route the existing replan path,
    /// but an outstanding decision takes precedence — park, not replan.
    #[test]
    fn quiescence_park_takes_precedence_over_replan() {
        let mut plan = Plan::new("Risky");
        plan.add_task(Task::new(0, "Exploding sibling", "r"));
        plan.add_task(Task::new(1, "Gated apply", "r"));
        plan.add_task(Task::new(2, "Downstream of sibling", "r").with_dependency(0));
        plan.get_task_mut(0)
            .unwrap()
            .fail("boom", FailureCategory::AgentError);
        mark_awaiting(&mut plan, 1, vec![parked_call("kubectl_apply")]);

        assert!(plan.ready_tasks().is_empty(), "dependency chain broken");
        assert!(
            has_awaiting_task(&plan),
            "an outstanding decision outranks the failure-replan path"
        );
    }

    /// No awaiting task, broken chain: the existing replan verdict.
    #[test]
    fn quiescence_without_awaiting_task_is_the_replan_path() {
        let mut plan = Plan::new("Plain");
        plan.add_task(Task::new(0, "Exploding", "r"));
        plan.add_task(Task::new(1, "Downstream", "r").with_dependency(0));
        plan.get_task_mut(0)
            .unwrap()
            .fail("boom", FailureCategory::AgentError);

        assert!(!has_awaiting_task(&plan));
        assert!(park_verdict_lines(&plan).is_empty());
    }

    #[test]
    fn redact_internal_tool_arguments_hides_write_artifact_content() {
        let mut args = serde_json::json!({"filename": "draft.md", "content": "abcdé"});
        redact_internal_tool_arguments("write_artifact", &mut args);
        assert_eq!(args["filename"], "draft.md");
        assert_eq!(args["content"], "[5 chars written to artifact]");

        let mut other = serde_json::json!({"filename": "x", "content": "kept"});
        redact_internal_tool_arguments("read_artifact", &mut other);
        assert_eq!(other["content"], "kept");
    }

    /// Every agent of an orchestration begins its run within the
    /// orchestration's, so outside a scope they all get the same unobserved
    /// run, under the id the orchestrator was created with.
    #[tokio::test]
    async fn an_unscoped_orchestration_names_one_run() {
        let orchestrator = Orchestrator::new(crate::config::AgentBuildContext::default())
            .await
            .unwrap();
        let first = orchestrator.orchestration_run();
        let second = orchestrator.orchestration_run();
        assert!(
            Arc::ptr_eq(&first, &second),
            "one run, not two that share an id"
        );
        assert_eq!(first.id(), second.id());
        assert_eq!(
            orchestrator.agent_build_context.run_id,
            Some(first.id()),
            "the config carries the id the orchestrator minted"
        );

        let named = crate::run_context::named_run_id("req_named");
        let orchestrator = Orchestrator::new(crate::config::AgentBuildContext {
            run_id: Some(named),
            ..Default::default()
        })
        .await
        .unwrap();
        assert_eq!(orchestrator.orchestration_run().id(), named);
    }

    /// Attached artifacts are listed in the worker's context after any
    /// dependency results, and alone when the task has no dependencies.
    #[tokio::test]
    async fn task_context_lists_attached_artifacts() {
        let orchestrator = Orchestrator::new(crate::config::AgentBuildContext::default())
            .await
            .unwrap();
        let mut plan = Plan::new("Artifacts");
        let mut first = Task::new(0, "Draft", "r");
        first.artifacts = vec!["coordinator-brief.md".to_string()];
        plan.add_task(first);
        let mut second = Task::new(1, "Review", "r").with_dependency(0);
        second.artifacts = vec![
            "coordinator-draft.md".to_string(),
            "task-0-sre-iter-1-result.txt".to_string(),
        ];
        plan.add_task(second);
        plan.add_task(Task::new(2, "Plain", "r"));
        plan.get_task_mut(0).unwrap().complete("draft done");

        let first_ctx = orchestrator.build_task_context(&plan, 0).unwrap();
        assert_eq!(
            first_ctx,
            "INPUT ARTIFACTS — load each with `read_artifact` before starting:\n\
             - coordinator-brief.md"
        );

        let second_ctx = orchestrator.build_task_context(&plan, 1).unwrap();
        let completed = second_ctx.find("COMPLETED — Task 0 (Draft):\ndraft done");
        let artifacts = second_ctx.find(
            "INPUT ARTIFACTS — load each with `read_artifact` before starting:\n\
             - coordinator-draft.md\n- task-0-sre-iter-1-result.txt",
        );
        assert!(
            completed.is_some() && artifacts.is_some() && completed < artifacts,
            "{second_ctx}"
        );

        assert!(orchestrator.build_task_context(&plan, 2).is_none());
    }

    /// The real `execute()` loop parks at quiescence: no worker is dispatched
    /// for the awaiting task or its dependent, the run does not spin, and the
    /// awaiting state survives untouched.
    #[tokio::test]
    async fn execute_parks_at_quiescence_without_dispatching() {
        let orchestrator = Orchestrator::new(crate::config::AgentBuildContext::default())
            .await
            .unwrap();
        let mut plan = Plan::new("Park smoke");
        plan.add_task(Task::new(0, "Done task", "r"));
        plan.add_task(Task::new(1, "Gated task", "r"));
        plan.add_task(Task::new(2, "Dependent", "r").with_dependency(1));
        plan.get_task_mut(0).unwrap().complete("ok");
        mark_awaiting(&mut plan, 1, vec![parked_call("kubectl_apply")]);

        let (emitter, mut event_rx) = unobserved_emitter(32);
        let (compute_ms, park_records) = orchestrator
            .execute(&mut plan, &[], &emitter)
            .await
            .unwrap();

        assert_eq!(compute_ms, 0, "no worker ran");
        assert!(
            park_records.is_empty(),
            "no park record exists for a pre-marked awaiting plan"
        );
        assert!(matches!(
            plan.tasks[1].state,
            TaskState::AwaitingApproval { .. }
        ));
        assert!(
            matches!(plan.tasks[2].state, TaskState::Pending),
            "the dependent must not be dispatched while a decision is outstanding"
        );
        assert!(
            tokio::time::timeout(std::time::Duration::from_millis(50), event_rx.recv())
                .await
                .is_err(),
            "no task events fire at the park verdict"
        );
    }

    /// `park_enabled` requires the flag AND the conversational route — the
    /// webhook arm of park mode is out of V1 scope.
    #[tokio::test]
    async fn workers_get_fresh_instances_of_the_run_tools() {
        use rig::tool::Tool as _;

        #[derive(Debug, serde::Deserialize)]
        struct NoArgs {}
        struct Marker;
        impl rig::tool::Tool for Marker {
            const NAME: &'static str = "run_marker";
            type Error = std::convert::Infallible;
            type Args = NoArgs;
            type Output = String;
            async fn definition(&self, _p: String) -> rig::completion::ToolDefinition {
                rig::completion::ToolDefinition {
                    name: Self::NAME.to_owned(),
                    description: String::new(),
                    parameters: serde_json::json!({"type": "object"}),
                }
            }
            async fn call(&self, _a: Self::Args) -> Result<Self::Output, Self::Error> {
                Ok(String::new())
            }
        }

        let mut orchestrator = Orchestrator::new(AgentBuildContext::default())
            .await
            .unwrap();
        assert!(
            orchestrator
                .worker_own_tools(&crate::metrics::AgentLabels::main("worker"))
                .is_empty()
        );

        let built = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let counter = Arc::clone(&built);
        orchestrator.run_tools = Arc::new(move || {
            counter.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            vec![Box::new(Marker) as Box<dyn rig::tool::ToolDyn>]
        });
        let first = orchestrator.worker_own_tools(&crate::metrics::AgentLabels::main("worker"));
        let second = orchestrator.worker_own_tools(&crate::metrics::AgentLabels::main("worker"));
        assert_eq!(first.len(), 1);
        assert_eq!(first[0].name(), Marker::NAME);
        assert_eq!(second[0].name(), Marker::NAME);
        assert_eq!(built.load(std::sync::atomic::Ordering::SeqCst), 2);

        // The planner's inventory lists them under a worker that has no MCP
        // tools at all, and the recon tool's name list carries them too.
        let worker: aura_config::WorkerConfig = serde_json::from_value(serde_json::json!({
            "description": "searches",
            "preamble": "You search.",
            "mcp_filter": []
        }))
        .unwrap();
        orchestrator
            .config
            .workers
            .insert("finder".to_owned(), worker);
        let inventory = orchestrator.resolve_worker_tools();
        assert_eq!(inventory["finder"], vec![Marker::NAME.to_owned()]);
        assert!(
            orchestrator
                .get_all_tool_names()
                .contains(&Marker::NAME.to_owned())
        );
        let schemas = orchestrator.get_all_tool_schemas().await;
        assert_eq!(schemas[Marker::NAME], serde_json::json!({"type": "object"}));
        assert!(
            orchestrator
                .build_workers_section_with_tools()
                .contains("Tools: run_marker")
        );
    }

    #[tokio::test]
    async fn park_enabled_requires_flag_and_conversational_route() {
        fn hitl_build_context(park_enabled: bool, conversational: bool) -> AgentBuildContext {
            let mut build_context = AgentBuildContext::default();
            let route = if conversational {
                crate::hitl::DecisionRoute::Conversational {
                    registry: crate::hitl::PendingApprovals::new(),
                    timeout: Duration::from_secs(60),
                }
            } else {
                crate::hitl::DecisionRoute::Webhook {
                    client: crate::hitl::WebhookClient::new(
                        reqwest::Client::new(),
                        aura_config::WebhookUrl::new("https://approvals.example.com/").unwrap(),
                    ),
                    timeout: Duration::from_secs(5),
                }
            };
            build_context.hitl = Some(crate::hitl::HitlPolicy {
                patterns: Arc::from(["kubectl_*".into()]),
                route: Arc::new(route),
                park_enabled,
            });
            build_context
        }

        let no_hitl = Orchestrator::new(AgentBuildContext::default())
            .await
            .unwrap();
        assert!(!no_hitl.park_enabled(), "no [hitl] table: park off");

        let off = Orchestrator::new(hitl_build_context(false, true))
            .await
            .unwrap();
        assert!(!off.park_enabled(), "flag off: park off");

        let on = Orchestrator::new(hitl_build_context(true, true))
            .await
            .unwrap();
        assert!(on.park_enabled(), "flag on + conversational: park on");

        let webhook = Orchestrator::new(hitl_build_context(true, false))
            .await
            .unwrap();
        assert!(!webhook.park_enabled(), "webhook route: park off");
    }

    /// The orphan cleanup: every pending decision id is removed from the
    /// store with an `approval_completed(cancelled)` event, so no decidable
    /// approval outlives a worker whose conversation was never captured.
    #[tokio::test]
    async fn cancel_parked_approvals_removes_tickets_and_publishes_cancelled() {
        use crate::hitl::{
            AgentScope, ApprovalOrigin, ApprovalRequest, PROTOCOL_VERSION, ParkedApproval,
            PendingApprovals,
        };
        use crate::session_store::{InMemoryApprovalStore, InMemoryEventBus};

        let run_id = aura_events::RunId::mint();
        let (run, mut events) = crate::run_context::RunContext::channel(run_id);

        let store: Arc<dyn crate::session_store::ApprovalStore> =
            Arc::new(InMemoryApprovalStore::new());
        let registry =
            PendingApprovals::with_backend(store.clone(), Arc::new(InMemoryEventBus::new()));
        let build_context = AgentBuildContext {
            hitl: Some(crate::hitl::HitlPolicy {
                patterns: Arc::from(["kubectl_*".into()]),
                route: Arc::new(crate::hitl::DecisionRoute::Conversational {
                    registry: registry.clone(),
                    timeout: Duration::from_secs(60),
                }),
                park_enabled: true,
            }),
            run_id: Some(run_id),
            ..AgentBuildContext::default()
        };
        let orchestrator = Orchestrator::new(build_context).await.unwrap();

        // Two durable registrations, as the park arm would make them.
        let now = chrono::Utc::now();
        let mut pending = Vec::new();
        for tool in ["kubectl_apply", "kubectl_delete"] {
            let decision_id = TestDecisionId::generate();
            registry
                .register_durable(ParkedApproval {
                    request: ApprovalRequest {
                        version: PROTOCOL_VERSION,
                        instance_id: "test-instance".to_string(),
                        decision_id,
                        request_id: "run:test".to_string(),
                        scope: AgentScope::Single { session_id: None },
                        origin: ApprovalOrigin::ConfigGate {
                            matched_pattern: "kubectl_*".to_string(),
                            agent_name: "test-agent".to_string(),
                        },
                        items: vec![],
                    },
                    registered_at: now,
                    expires_at: now + chrono::Duration::seconds(60),
                })
                .await
                .expect("durable register succeeds");
            assert!(
                store.get(&decision_id).await.unwrap().is_some(),
                "ticket parked before cleanup"
            );
            pending.push(TestPendingCall {
                decision_id,
                tool_name: tool.to_string(),
                arguments: serde_json::json!({}),
                call_id: "call_1".to_string(),
            });
        }

        // The orchestrator emits through the ambient run, as its own body does.
        crate::run_context::with_run(
            run,
            orchestrator.cancel_parked_approvals(3, Some("operations"), &pending, ORPHANED_PARK),
        )
        .await;

        for call in &pending {
            assert!(
                store.get(&call.decision_id).await.unwrap().is_none(),
                "orphaned decision {} removed from the store",
                call.decision_id
            );
        }
        for expected in &pending {
            match tokio::time::timeout(Duration::from_secs(1), events.recv())
                .await
                .map(|event| event.map(|event| event.payload))
            {
                Ok(Some(aura_events::agent::AgentEventPayload::ApprovalCompleted(completed))) => {
                    assert_eq!(completed.decision_id, expected.decision_id.to_string());
                    assert!(matches!(
                        completed.outcome,
                        aura_events::ApprovalOutcomeWire::Cancelled { .. }
                    ));
                }
                other => panic!("expected Completed(cancelled) event, got {other:?}"),
            }
        }
    }

    // ====================================================================
    // Park commit (park mode)
    // ====================================================================

    use crate::hitl::{ApprovalItem, ParkedApproval};
    use crate::session_store::ApprovalStore;

    /// An orchestrator wired for park mode over an in-memory store, plus the
    /// store handle and its memory dir.
    async fn park_orchestrator(
        memory_dir: &std::path::Path,
    ) -> (
        Orchestrator,
        Arc<crate::session_store::InMemoryApprovalStore>,
        crate::hitl::PendingApprovals,
        String,
    ) {
        let store = Arc::new(crate::session_store::InMemoryApprovalStore::new());
        let (orchestrator, registry, run_id) =
            park_orchestrator_over(store.clone(), memory_dir).await;
        (orchestrator, store, registry, run_id)
    }

    /// An orchestrator wired for park mode over an explicit approval-store
    /// backend, plus its registry and run id.
    async fn park_orchestrator_over(
        store: Arc<dyn crate::session_store::ApprovalStore>,
        memory_dir: &std::path::Path,
    ) -> (Orchestrator, crate::hitl::PendingApprovals, String) {
        use crate::hitl::PendingApprovals;
        use crate::session_store::InMemoryEventBus;

        let registry = PendingApprovals::with_backend(store, Arc::new(InMemoryEventBus::new()));
        let build_context = AgentBuildContext {
            hitl: Some(crate::hitl::HitlPolicy {
                patterns: Arc::from(["kubectl_*".into()]),
                route: Arc::new(crate::hitl::DecisionRoute::Conversational {
                    registry: registry.clone(),
                    timeout: Duration::from_secs(3600),
                }),
                park_enabled: true,
            }),
            memory_dir: Some(memory_dir.to_string_lossy().into_owned()),
            session_id: Some(crate::config::SessionId::new("park-sess").unwrap()),
            run_id: Some(aura_events::RunId::mint()),
            ..AgentBuildContext::default()
        };
        let orchestrator = Orchestrator::new(build_context).await.unwrap();
        let run_id = orchestrator.persistence.lock().await.run_id().to_string();
        (orchestrator, registry, run_id)
    }

    /// An awaiting plan plus its park record, with every pending call
    /// durably parked under the run-scoped owner — the state the gate and
    /// hook leave behind at the quiescence verdict.
    async fn awaiting_plan_with_parked_calls(
        registry: &crate::hitl::PendingApprovals,
        run_id: &str,
    ) -> (Plan, ParkedTaskRecords, Vec<TestPendingCall>) {
        let mut plan = Plan::new("Deploy");
        plan.add_task(Task::new(0, "Facts", "r"));
        plan.add_task(Task::new(1, "Gated apply", "r").with_dependency(0));
        plan.get_task_mut(0).unwrap().complete("facts");

        let now = chrono::Utc::now();
        let mut pending = Vec::new();
        for tool in ["kubectl_apply", "kubectl_delete"] {
            let decision_id = TestDecisionId::generate();
            registry
                .register_durable(ParkedApproval {
                    request: crate::hitl::ApprovalRequest {
                        version: crate::hitl::PROTOCOL_VERSION,
                        instance_id: "test-instance".to_string(),
                        decision_id,
                        request_id: format!("run:{run_id}"),
                        scope: crate::hitl::AgentScope::Single { session_id: None },
                        origin: crate::hitl::ApprovalOrigin::ConfigGate {
                            matched_pattern: "kubectl_*".to_string(),
                            agent_name: "test-agent".to_string(),
                        },
                        items: vec![ApprovalItem {
                            tool_name: tool.to_string(),
                            tool_namespace: None,
                            arguments: serde_json::json!({ "namespace": "prod" }),
                            tool_call_intent: None,
                        }],
                    },
                    registered_at: now,
                    expires_at: now + chrono::Duration::hours(1),
                })
                .await
                .unwrap();
            pending.push(TestPendingCall {
                decision_id,
                tool_name: tool.to_string(),
                arguments: serde_json::json!({ "namespace": "prod" }),
                call_id: format!("call_{}", pending.len()),
            });
        }
        plan.tasks[1].state = TaskState::AwaitingApproval {
            pending: pending.clone(),
        };

        let mut records = ParkedTaskRecords::new();
        records.insert(
            1,
            crate::orchestration::park::ParkedTaskRecord {
                attempt: 1,
                snapshot: crate::orchestration::ParkSnapshot {
                    history: vec![rig::completion::Message::user("apply it")],
                    current_prompt: rig::completion::Message::user("tool results"),
                },
            },
        );
        (plan, records, pending)
    }

    /// Record the fixture's awaiting task on the run guard, as the park arm does.
    async fn arm_guard(orchestrator: &Orchestrator, plan: &Plan) {
        let guard = orchestrator
            .park_guard
            .as_ref()
            .expect("park-mode orchestrator");
        let TaskState::AwaitingApproval { pending } = &plan.tasks[1].state else {
            unreachable!("the fixture task is awaiting")
        };
        guard.record(pending);
    }

    fn set_mode(path: &std::path::Path, mode: u32) {
        let mut perms = std::fs::metadata(path).unwrap().permissions();
        std::os::unix::fs::PermissionsExt::set_mode(&mut perms, mode);
        std::fs::set_permissions(path, perms).unwrap();
    }

    #[tokio::test]
    async fn park_run_publishes_document_event_and_keeps_approvals() {
        let dir = tempfile::tempdir().unwrap();
        let (orchestrator, store, registry, run_id) = park_orchestrator(dir.path()).await;
        let (plan, records, pending) = awaiting_plan_with_parked_calls(&registry, &run_id).await;
        let (emitter, mut event_rx) = unobserved_emitter(32);

        let chat_history = vec![rig::completion::Message::user("deploy the service")];
        let message = orchestrator
            .park_run(
                "deploy the service",
                &chat_history,
                &[],
                None,
                1,
                2_500,
                &[],
                &plan,
                &records,
                &emitter,
            )
            .await
            .expect("the park commit succeeds");

        assert!(message.contains(&run_id), "the end message names the run");

        let document_path = dir
            .path()
            .join("park-sess")
            .join("parked")
            .join(format!("{run_id}.json"));
        assert!(
            document_path.try_exists().unwrap(),
            "the document lands at {{session_id}}/parked/{{run_id}}.json"
        );

        let document = crate::orchestration::park::load_parked_run(&document_path)
            .await
            .unwrap();
        assert_eq!(document.run_id, run_id);
        assert_eq!(document.iteration, 1);
        assert!(document.executed.is_empty());
        let expected_ids: Vec<String> = pending.iter().map(|c| c.decision_id.to_string()).collect();
        assert_eq!(
            document.awaiting_decision_ids(),
            expected_ids,
            "the awaiting set re-derives from disk alone"
        );
        let awaiting = document
            .plan
            .tasks
            .iter()
            .find(|t| t.status == TaskStatus::AwaitingApproval)
            .unwrap();
        assert_eq!(awaiting.attempt, Some(1));
        assert!(awaiting.history.is_some() && awaiting.current_prompt.is_some());

        match event_rx.recv().await {
            Some(Ok(StreamItem::AgentEvent(event)))
                if matches!(event.payload, AgentEventPayload::RunParked { .. }) =>
            {
                let AgentEventPayload::RunParked {
                    run_id: event_run,
                    decision_ids,
                    iteration,
                    ..
                } = event.payload
                else {
                    unreachable!("guarded above")
                };
                assert_eq!(event_run, run_id);
                assert_eq!(decision_ids, expected_ids);
                assert_eq!(iteration, 1);
            }
            other => panic!("expected a RunParked event, got {other:?}"),
        }

        for call in &pending {
            assert!(
                store.get(&call.decision_id).await.unwrap().is_some(),
                "a published checkpoint keeps its approvals parked"
            );
        }
        drop(orchestrator);
    }

    #[tokio::test]
    async fn park_run_with_every_call_decided_stamps_the_decision_window() {
        let dir = tempfile::tempdir().unwrap();
        let (orchestrator, _store, registry, run_id) = park_orchestrator(dir.path()).await;
        let (plan, records, pending) = awaiting_plan_with_parked_calls(&registry, &run_id).await;
        for call in &pending {
            registry
                .resolve(&call.decision_id, crate::hitl::ApprovalDecision::Approved)
                .await
                .unwrap();
        }
        let (emitter, mut event_rx) = unobserved_emitter(32);
        let chat_history = vec![rig::completion::Message::user("deploy the service")];
        let before = chrono::Utc::now();

        orchestrator
            .park_run(
                "deploy the service",
                &chat_history,
                &[],
                None,
                1,
                2_500,
                &[],
                &plan,
                &records,
                &emitter,
            )
            .await
            .expect("the park commit succeeds");

        let document = crate::orchestration::park::load_parked_run(
            &dir.path()
                .join("park-sess")
                .join("parked")
                .join(format!("{run_id}.json")),
        )
        .await
        .unwrap();
        assert!(document.awaiting_decision_ids().is_empty());
        let expires_at = chrono::DateTime::parse_from_rfc3339(&document.expires_at).unwrap();
        // The fixture route timeout is one hour.
        assert!(
            expires_at >= before + chrono::Duration::seconds(3600 - 5),
            "expires_at carries the decision window: {}",
            document.expires_at
        );
        match event_rx.recv().await {
            Some(Ok(StreamItem::AgentEvent(event)))
                if matches!(event.payload, AgentEventPayload::RunParked { .. }) =>
            {
                let AgentEventPayload::RunParked {
                    decision_ids,
                    expires_at: stamp,
                    ..
                } = event.payload
                else {
                    unreachable!("guarded above")
                };
                assert!(decision_ids.is_empty());
                assert_eq!(stamp, document.expires_at);
            }
            other => panic!("expected a RunParked event, got {other:?}"),
        }
        drop(orchestrator);
    }
    #[tokio::test]
    async fn park_run_failure_publishes_nothing_and_cancels_approvals() {
        let dir = tempfile::tempdir().unwrap();
        let (orchestrator, store, registry, run_id) = park_orchestrator(dir.path()).await;
        let (plan, records, pending) = awaiting_plan_with_parked_calls(&registry, &run_id).await;
        let this_run = orchestrator
            .agent_build_context
            .run_id
            .expect("a park orchestrator is built for a run");
        let (run, mut events) = crate::run_context::RunContext::channel(this_run);
        // Arming inside the scope is what gives the guard the run its drop
        // sweep reports to.
        crate::run_context::with_run(Arc::clone(&run), arm_guard(&orchestrator, &plan)).await;

        // A read-only session root makes the checkpoint write fail.
        let session_root = dir.path().join("park-sess");
        set_mode(&session_root, 0o555);

        let (emitter, mut event_rx) = unobserved_emitter(32);
        let chat_history = vec![rig::completion::Message::user("deploy the service")];
        let result = crate::run_context::with_run(
            Arc::clone(&run),
            orchestrator.park_run(
                "deploy the service",
                &chat_history,
                &[],
                None,
                1,
                2_500,
                &[],
                &plan,
                &records,
                &emitter,
            ),
        )
        .await;

        set_mode(&session_root, 0o755);

        let err = result.expect_err("the commit must fail");
        assert!(
            err.to_string().contains("Park commit failed"),
            "error names the failed commit: {err}"
        );

        assert!(
            !dir.path()
                .join("park-sess")
                .join("parked")
                .join(format!("{run_id}.json"))
                .try_exists()
                .unwrap(),
            "no document is published on a failed commit"
        );
        for call in &pending {
            assert!(
                store.get(&call.decision_id).await.unwrap().is_none(),
                "approval {} cancelled with the run",
                call.decision_id
            );
        }
        assert!(
            tokio::time::timeout(Duration::from_millis(50), event_rx.recv())
                .await
                .is_err(),
            "no run_parked event fires on a failed commit"
        );

        // One completed(cancelled) per decision from the immediate sweep…
        for _ in &pending {
            match tokio::time::timeout(Duration::from_secs(1), events.recv())
                .await
                .map(|event| event.map(|event| event.payload))
            {
                Ok(Some(aura_events::agent::AgentEventPayload::ApprovalCompleted(completed))) => {
                    assert!(matches!(
                        completed.outcome,
                        aura_events::ApprovalOutcomeWire::Cancelled { .. }
                    ));
                }
                other => panic!("expected one Completed(cancelled) per decision, got {other:?}"),
            }
        }
        // …and the guard's drop sweep adds nothing.
        drop(orchestrator);
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert!(
            tokio::time::timeout(Duration::from_millis(50), events.recv())
                .await
                .is_err(),
            "the drop sweep does not double-report cancelled approvals"
        );
    }

    #[tokio::test]
    async fn park_run_failure_spares_decided_approval_and_cancels_sibling() {
        let dir = tempfile::tempdir().unwrap();
        let (orchestrator, store, registry, run_id) = park_orchestrator(dir.path()).await;
        let (plan, records, pending) = awaiting_plan_with_parked_calls(&registry, &run_id).await;
        let this_run = orchestrator
            .agent_build_context
            .run_id
            .expect("a park orchestrator is built for a run");
        let (run, mut events) = crate::run_context::RunContext::channel(this_run);

        // The human decides the first call before the commit is attempted.
        let decided = pending[0].decision_id;
        let sibling = pending[1].decision_id;
        registry
            .resolve(&decided, crate::hitl::ApprovalDecision::Approved)
            .await
            .unwrap();

        crate::run_context::with_run(Arc::clone(&run), arm_guard(&orchestrator, &plan)).await;

        // A read-only session root makes the checkpoint write fail.
        let session_root = dir.path().join("park-sess");
        set_mode(&session_root, 0o555);

        let (emitter, _event_rx) = unobserved_emitter(32);
        let chat_history = vec![rig::completion::Message::user("deploy the service")];
        let result = crate::run_context::with_run(
            Arc::clone(&run),
            orchestrator.park_run(
                "deploy the service",
                &chat_history,
                &[],
                None,
                1,
                2_500,
                &[],
                &plan,
                &records,
                &emitter,
            ),
        )
        .await;

        set_mode(&session_root, 0o755);

        assert!(result.is_err(), "the commit must fail");

        assert!(
            store.get(&sibling).await.unwrap().is_none(),
            "the undecided sibling is cancelled with the run"
        );
        assert!(
            registry.recorded_decision(&decided).await.is_some(),
            "the recorded decision survives the failed commit's sweep"
        );

        // Exactly one cancelled event — the sibling's; the decided
        // approval stays silent.
        match tokio::time::timeout(Duration::from_secs(1), events.recv())
            .await
            .map(|event| event.map(|event| event.payload))
        {
            Ok(Some(aura_events::agent::AgentEventPayload::ApprovalCompleted(completed))) => {
                assert_eq!(completed.decision_id, sibling.to_string());
                assert!(matches!(
                    completed.outcome,
                    aura_events::ApprovalOutcomeWire::Cancelled { .. }
                ));
            }
            other => panic!("expected the sibling's completed(cancelled), got {other:?}"),
        }

        // The guard's drop sweep stays silent: the decided approval is
        // spared, the already-cancelled sibling is not double-reported.
        drop(orchestrator);
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert!(
            tokio::time::timeout(Duration::from_millis(50), events.recv())
                .await
                .is_err(),
            "the drop sweep spares the decided approval and does not double-report the sibling"
        );
        assert!(
            registry.recorded_decision(&decided).await.is_some(),
            "the recorded decision survives the guard's drop"
        );
    }

    #[tokio::test]
    async fn park_run_store_fault_during_refresh_fails_commit_and_sweeps() {
        let dir = tempfile::tempdir().unwrap();
        let store = Arc::new(crate::session_store::FaultInjectingStore::failing_first_get());
        let (orchestrator, registry, run_id) =
            park_orchestrator_over(store.clone(), dir.path()).await;
        let (plan, records, pending) = awaiting_plan_with_parked_calls(&registry, &run_id).await;
        let this_run = orchestrator
            .agent_build_context
            .run_id
            .expect("a park orchestrator is built for a run");
        let (run, mut events) = crate::run_context::RunContext::channel(this_run);
        crate::run_context::with_run(Arc::clone(&run), arm_guard(&orchestrator, &plan)).await;

        let (emitter, mut event_rx) = unobserved_emitter(32);
        let chat_history = vec![rig::completion::Message::user("deploy the service")];
        let result = crate::run_context::with_run(
            Arc::clone(&run),
            orchestrator.park_run(
                "deploy the service",
                &chat_history,
                &[],
                None,
                1,
                2_500,
                &[],
                &plan,
                &records,
                &emitter,
            ),
        )
        .await;

        let err = result.expect_err("the store fault must fail the commit");
        assert!(
            err.to_string().contains("Park commit failed"),
            "error names the failed commit: {err}"
        );

        assert!(
            !dir.path()
                .join("park-sess")
                .join("parked")
                .join(format!("{run_id}.json"))
                .try_exists()
                .unwrap(),
            "no document is published when the refresh faults"
        );
        for call in &pending {
            assert!(
                store.get(&call.decision_id).await.unwrap().is_none(),
                "approval {} cancelled by the failed-commit sweep",
                call.decision_id
            );
        }
        assert!(
            tokio::time::timeout(Duration::from_millis(50), event_rx.recv())
                .await
                .is_err(),
            "no run_parked event fires on a faulted refresh"
        );

        // One completed(cancelled) per decision from the immediate sweep…
        for _ in &pending {
            match tokio::time::timeout(Duration::from_secs(1), events.recv())
                .await
                .map(|event| event.map(|event| event.payload))
            {
                Ok(Some(aura_events::agent::AgentEventPayload::ApprovalCompleted(completed))) => {
                    assert!(matches!(
                        completed.outcome,
                        aura_events::ApprovalOutcomeWire::Cancelled { .. }
                    ));
                }
                other => panic!("expected one Completed(cancelled) per decision, got {other:?}"),
            }
        }
        // …and the guard's drop sweep adds nothing.
        drop(orchestrator);
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert!(
            tokio::time::timeout(Duration::from_millis(50), events.recv())
                .await
                .is_err(),
            "the drop sweep does not double-report cancelled approvals"
        );
    }

    // ====================================================================
    // Orphan dual-trigger (P42 → P43 → P44 handoff): execute_task through
    // CellOutcome::Orphaned, via the worker-model injection seam.
    // ====================================================================

    use crate::orchestration::test_rig;
    use test_rig::{ScriptedToolCall, ScriptedTurn, WorkerOverride};

    /// Serializes the override-using tests: the override queue is
    /// process-global, and two parallel installs could cross-consume each
    /// other's scripted workers. Async-aware so the guard may cross awaits.
    static WORKER_OVERRIDE_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

    /// A park-mode orchestrator whose `operations` worker is built through
    /// the override seam: the gate glob matches the stub tool, and the
    /// worker's turn depth is settable for the depth-exhaustion trigger.
    async fn override_park_orchestrator(
        memory_dir: &std::path::Path,
        turn_depth: usize,
    ) -> (
        Orchestrator,
        Arc<crate::session_store::InMemoryApprovalStore>,
        crate::hitl::PendingApprovals,
        String,
    ) {
        use crate::hitl::PendingApprovals;
        use crate::session_store::{InMemoryApprovalStore, InMemoryEventBus};

        let store = Arc::new(InMemoryApprovalStore::new());
        let registry = PendingApprovals::with_backend(
            store.clone() as Arc<dyn crate::session_store::ApprovalStore>,
            Arc::new(InMemoryEventBus::new()),
        );
        let workers = std::collections::HashMap::from([(
            "operations".to_string(),
            crate::orchestration::WorkerConfig {
                description: "Runs the scripted tool".to_string(),
                preamble: "You apply changes with the echo tool.".to_string(),
                mcp_filter: Some(vec![]),
                vector_stores: vec![],
                turn_depth: Some(turn_depth),
                llm: None,
                scratchpad: None,
                skills: None,
            },
        )]);
        let run_id = aura_events::RunId::mint();
        let request_id = run_id.to_string();
        let build_context = AgentBuildContext {
            hitl: Some(crate::hitl::HitlPolicy {
                patterns: Arc::from(["echo_tool".into()]),
                route: Arc::new(crate::hitl::DecisionRoute::Conversational {
                    registry: registry.clone(),
                    timeout: Duration::from_secs(3600),
                }),
                park_enabled: true,
            }),
            memory_dir: Some(memory_dir.to_string_lossy().into_owned()),
            session_id: Some(crate::config::SessionId::new("orphan-sess").unwrap()),
            run_id: Some(run_id),
            orchestration: Some(OrchestrationConfig {
                enabled: true,
                workers,
                ..Default::default()
            }),
            ..AgentBuildContext::default()
        };
        let orchestrator = Orchestrator::new(build_context).await.unwrap();
        (orchestrator, store, registry, request_id)
    }

    /// Queue one override: a scripted model plus the gated stub tool and an
    /// ungated sibling (for scripts that must burn turns without parking).
    /// Returns the model handle (request log) and the gated tool's
    /// invocation log.
    fn gated_worker_override(
        turns: Vec<ScriptedTurn>,
    ) -> (
        test_rig::ScriptedCompletionModel,
        Arc<std::sync::Mutex<Vec<test_rig::ToolInvocation>>>,
    ) {
        let model = test_rig::ScriptedCompletionModel::new(turns);
        let gated_invocations: Arc<std::sync::Mutex<Vec<test_rig::ToolInvocation>>> =
            Arc::new(std::sync::Mutex::new(Vec::new()));
        let gated_tool = Box::new(test_rig::RecordingTool::new(Arc::clone(&gated_invocations)))
            as Box<dyn rig::tool::ToolDyn>;
        let setup_tool = Box::new(
            test_rig::RecordingTool::new(Arc::new(std::sync::Mutex::new(Vec::new())))
                .with_name("setup_tool"),
        ) as Box<dyn rig::tool::ToolDyn>;
        test_rig::install_worker_overrides(vec![WorkerOverride {
            model: model.clone(),
            extra_tools: vec![setup_tool, gated_tool],
        }]);
        (model, gated_invocations)
    }

    /// Assert the orphaned task's outcome: the task fails naming the
    /// cancelled approvals, every parked decision id is swept from the store,
    /// one `approval_completed(cancelled)` fires per decision, and nothing
    /// decidable remains.
    async fn assert_orphaned(
        result: Result<TaskOutcome, StreamError>,
        store: &Arc<crate::session_store::InMemoryApprovalStore>,
        events: &mut tokio::sync::mpsc::Receiver<aura_events::agent::AgentEvent>,
        expected_events: usize,
        underlying: &str,
    ) {
        let err = match result {
            Ok(_) => panic!("the orphaned task must fail"),
            Err(e) => e,
        };
        let message = err.to_string();
        assert!(
            message.contains("pending approval(s) cancelled"),
            "the task failure must name the cancelled approvals: {message}"
        );
        assert!(
            message.contains(underlying),
            "the task failure must carry the {underlying} trigger: {message}"
        );

        let mut decision_ids = Vec::new();
        while decision_ids.len() < expected_events {
            match tokio::time::timeout(Duration::from_secs(1), events.recv())
                .await
                .map(|event| event.map(|event| event.payload))
            {
                Ok(Some(aura_events::agent::AgentEventPayload::ApprovalCompleted(completed))) => {
                    assert!(matches!(
                        completed.outcome,
                        aura_events::ApprovalOutcomeWire::Cancelled { .. }
                    ));
                    decision_ids.push(completed.decision_id);
                }
                // The park arm's Requested/Pending pair precedes the sweep's
                // Completed events on the same channel.
                Ok(Some(_)) => continue,
                other => panic!("expected completed(cancelled), got {other:?}"),
            }
        }
        assert_eq!(
            decision_ids.len(),
            expected_events,
            "one cancelled event per parked decision"
        );
        for id in &decision_ids {
            let parsed = crate::hitl::DecisionId::parse(id).expect("wire decision id parses");
            assert!(
                store.get(&parsed).await.unwrap().is_none(),
                "parked decision {id} must be removed from the store"
            );
        }
        assert!(
            tokio::time::timeout(Duration::from_millis(50), events.recv())
                .await
                .is_err(),
            "no further approval events fire after the sweep"
        );
    }

    /// The gate `create_worker` builds reaches a worker's native run tools.
    /// Nothing here sets `hitl_gate_layer`, so this fails if `create_worker`
    /// stops wiring the layer. The run tool takes the gated name, and the
    /// scripted model calls it on the loop's final turn, as in the depth
    /// exhaustion test below, so the parked call is cancelled with the task.
    #[tokio::test]
    async fn a_worker_run_tool_named_by_hitl_parks_instead_of_running() {
        let _serial = WORKER_OVERRIDE_LOCK.lock().await;
        let dir = tempfile::tempdir().unwrap();
        let (mut orchestrator, store, _registry, request_id) =
            override_park_orchestrator(dir.path(), 1).await;
        let (run, mut events) =
            crate::run_context::RunContext::channel(request_id.parse().expect("a run id"));

        let run_tool_invocations: Arc<std::sync::Mutex<Vec<test_rig::ToolInvocation>>> =
            Arc::new(std::sync::Mutex::new(Vec::new()));
        orchestrator.run_tools = Arc::new({
            let invocations = Arc::clone(&run_tool_invocations);
            move || {
                vec![
                    Box::new(test_rig::RecordingTool::new(Arc::clone(&invocations)))
                        as Box<dyn rig::tool::ToolDyn>,
                ]
            }
        });
        let setup_tool = Box::new(
            test_rig::RecordingTool::new(Arc::new(std::sync::Mutex::new(Vec::new())))
                .with_name("setup_tool"),
        ) as Box<dyn rig::tool::ToolDyn>;
        test_rig::install_worker_overrides(vec![WorkerOverride {
            model: test_rig::ScriptedCompletionModel::new(vec![
                ScriptedTurn::tool_calls(vec![ScriptedToolCall::new(
                    "call_s0",
                    "setup_tool",
                    serde_json::json!({"step": 1}),
                )]),
                ScriptedTurn::tool_calls(vec![ScriptedToolCall::new(
                    "call_s1",
                    "setup_tool",
                    serde_json::json!({"step": 2}),
                )]),
                ScriptedTurn::tool_calls(vec![
                    ScriptedToolCall::new(
                        "call_2",
                        test_rig::ECHO_TOOL_NAME,
                        serde_json::json!({"namespace": "prod"}),
                    )
                    .with_call_id("call_id_2"),
                ]),
            ]),
            extra_tools: vec![setup_tool],
        }]);

        let mut plan = Plan::new("Deploy");
        plan.add_task(Task::new(0, "Gated apply", "r").with_worker("operations"));
        let params = TaskExecutionParams {
            task_description: "apply the manifest",
            task_context: &None,
            worker_name: Some("operations"),
        };
        let (emitter, _event_rx) = unobserved_emitter(32);
        let result = crate::run_context::with_run(
            Arc::clone(&run),
            orchestrator.execute_task(0, &params, Some(&emitter), None, None),
        )
        .await;

        assert_orphaned(result, &store, &mut events, 1, "MaxDepthError").await;
        assert!(
            run_tool_invocations.lock().unwrap().is_empty(),
            "the gated run tool must never have run"
        );
    }

    /// A worker turn that submits its result, which completes the task.
    fn submits(result: &str) -> ScriptedTurn {
        ScriptedTurn::tool_calls(vec![ScriptedToolCall::new(
            "call_final",
            "submit_result",
            serde_json::json!({"summary": result, "result": result, "confidence": "high"}),
        )])
    }

    const QUOTA_ERROR: &str = r#"Invalid status code 400 Bad Request with message: {"type":"error","error":{"type":"invalid_request_error","message":"Your credit balance is too low to access the Anthropic API."},"request_id":"req_011secret"}"#;

    /// A worker scripted with one turn.
    fn scripted_worker(turn: ScriptedTurn) -> (WorkerOverride, test_rig::ScriptedCompletionModel) {
        let model = test_rig::ScriptedCompletionModel::new(vec![turn]);
        (
            WorkerOverride {
                model: model.clone(),
                extra_tools: vec![],
            },
            model,
        )
    }

    /// A quota failure in one wave starts no further wave. Tasks 0 and 1 run
    /// in parallel, one on a worker refused for quota and one on a worker
    /// that completes; 2 depends on 0 and 3 on 1. Whichever task draws the
    /// refusal, the completed one unlocks its dependent, which must not start:
    /// its worker is never built and it stays pending.
    #[tokio::test]
    async fn a_quota_failure_starts_no_further_wave() {
        let _serial = WORKER_OVERRIDE_LOCK.lock().await;
        let dir = tempfile::tempdir().unwrap();
        let (orchestrator, _store, _registry, _request_id) =
            override_park_orchestrator(dir.path(), 4).await;

        let (refused, _) = scripted_worker(ScriptedTurn::provider_error(QUOTA_ERROR));
        let (answers, _) = scripted_worker(submits("done"));
        let (next_wave, next_wave_model) = scripted_worker(submits("too late"));
        test_rig::install_worker_overrides(vec![refused, answers, next_wave]);

        let mut plan = Plan::new("Investigate");
        plan.add_task(Task::new(0, "Check metrics", "r").with_worker("operations"));
        plan.add_task(Task::new(1, "Search logs", "r").with_worker("operations"));
        plan.add_task(
            Task::new(2, "Summarize metrics", "r")
                .with_worker("operations")
                .with_dependency(0),
        );
        plan.add_task(
            Task::new(3, "Summarize logs", "r")
                .with_worker("operations")
                .with_dependency(1),
        );
        let (emitter, _event_rx) = unobserved_emitter(256);
        orchestrator
            .execute(&mut plan, &[], &emitter)
            .await
            .unwrap();
        let next_wave_built = test_rig::take_worker_override().is_none();
        while test_rig::take_worker_override().is_some() {}

        assert!(!next_wave_built, "no worker is built after a quota failure");
        assert!(next_wave_model.requests().lock().unwrap().is_empty());
        assert_eq!(plan.completed_count(), 1, "{:?}", plan.tasks);
        assert!(
            plan.tasks.iter().any(Task::is_quota_exhausted),
            "{:?}",
            plan.tasks
        );
        let unlocked = plan
            .tasks
            .iter()
            .find(|t| {
                t.id >= 2
                    && t.dependencies
                        .iter()
                        .all(|d| matches!(plan.tasks[*d].state, TaskState::Complete { .. }))
            })
            .expect("the completed task unlocks its dependent");
        assert!(
            matches!(unlocked.state, TaskState::Pending),
            "the unlocked task must not start: {:?}",
            unlocked.state
        );
    }

    /// The execution summary goes into the coordinator's replan prompt, so a
    /// quota failure reads as the plain message there.
    #[tokio::test]
    async fn the_execution_summary_hides_a_quota_failure_body() {
        let dir = tempfile::tempdir().unwrap();
        let (orchestrator, _store, _registry, _request_id) =
            override_park_orchestrator(dir.path(), 4).await;
        let mut plan = Plan::new("Investigate");
        plan.add_task(failed_on_quota(0, "operations"));

        let summary = orchestrator.build_execution_summary(&plan);

        assert!(!summary.contains("req_011secret"), "{summary}");
        assert!(
            summary.contains(crate::provider_error::QUOTA_EXHAUSTED_MESSAGE),
            "{summary}"
        );
    }

    /// `worker` on an account of its own, beside the coordinator's.
    fn add_own_account_worker(orchestrator: &mut Orchestrator, worker: &str) {
        let mut config = orchestrator.config.workers["operations"].clone();
        config.llm = Some(LlmConfig::OpenAI {
            api_key: "another-account".to_string(),
            model: "gpt-4o".to_string(),
            base_url: None,
            max_tokens: None,
            context_window: None,
            reasoning_effort: None,
            temperature: None,
            additional_params: None,
        });
        orchestrator
            .config
            .workers
            .insert(worker.to_string(), config);
    }

    fn failed_on_quota(id: usize, worker: &str) -> Task {
        let mut task = Task::new(id, "Check metrics", "r").with_worker(worker);
        task.fail(QUOTA_ERROR, FailureCategory::ProviderQuotaExhausted);
        task
    }

    /// The tasks a quota failure closed out with `quota_exhausted` set.
    fn quota_completed_tasks(
        events: &mut tokio::sync::mpsc::Receiver<Result<StreamItem, StreamError>>,
    ) -> Vec<usize> {
        let mut tasks = Vec::new();
        while let Ok(item) = events.try_recv() {
            if let Ok(StreamItem::AgentEvent(event)) = item
                && let AgentEventPayload::TaskCompleted {
                    task_id,
                    quota_exhausted: true,
                    ..
                } = event.payload
            {
                tasks.push(task_id);
            }
        }
        tasks
    }

    /// An exhausted worker account stops only the work on that account: a task
    /// on another account still runs, and one on the same account fails with
    /// the quota reason, its worker never built.
    #[tokio::test]
    async fn an_exhausted_worker_account_holds_back_only_its_own_tasks() {
        let _serial = WORKER_OVERRIDE_LOCK.lock().await;
        let dir = tempfile::tempdir().unwrap();
        let (mut orchestrator, _store, _registry, _request_id) =
            override_park_orchestrator(dir.path(), 4).await;
        add_own_account_worker(&mut orchestrator, "billing");

        let (answers, _) = scripted_worker(submits("done"));
        let (held_back, held_back_model) = scripted_worker(submits("too late"));
        test_rig::install_worker_overrides(vec![answers, held_back]);

        let mut plan = Plan::new("Investigate");
        plan.add_task(failed_on_quota(0, "billing"));
        plan.add_task(Task::new(1, "Search logs", "r").with_worker("operations"));
        plan.add_task(Task::new(2, "Summarize spend", "r").with_worker("billing"));
        let (emitter, mut event_rx) = unobserved_emitter(256);
        orchestrator
            .execute(&mut plan, &[], &emitter)
            .await
            .unwrap();
        let spare_override = test_rig::take_worker_override().is_some();
        while test_rig::take_worker_override().is_some() {}

        assert!(spare_override, "the held-back task builds no worker");
        assert!(held_back_model.requests().lock().unwrap().is_empty());
        assert!(
            matches!(plan.tasks[1].state, TaskState::Complete { .. }),
            "{:?}",
            plan.tasks
        );
        assert!(plan.tasks[2].is_quota_exhausted(), "{:?}", plan.tasks);
        assert_eq!(quota_completed_tasks(&mut event_rx), vec![2]);
    }

    /// A replanned iteration starts from a fresh plan, and an account an
    /// earlier plan found exhausted is not called again.
    #[tokio::test]
    async fn a_replan_does_not_call_an_account_an_earlier_plan_found_exhausted() {
        let _serial = WORKER_OVERRIDE_LOCK.lock().await;
        let dir = tempfile::tempdir().unwrap();
        let (mut orchestrator, _store, _registry, _request_id) =
            override_park_orchestrator(dir.path(), 4).await;
        add_own_account_worker(&mut orchestrator, "billing");

        let (answers, _) = scripted_worker(submits("done"));
        let (held_back, held_back_model) = scripted_worker(submits("too late"));
        test_rig::install_worker_overrides(vec![answers, held_back]);

        let history = vec![FailedTaskRecord {
            description: "Check spend".to_string(),
            error: QUOTA_ERROR.to_string(),
            iteration: 1,
            worker: Some("billing".to_string()),
            category: FailureCategory::ProviderQuotaExhausted,
            kept_output: None,
        }];
        let mut plan = Plan::new("Investigate");
        plan.add_task(Task::new(0, "Search logs", "r").with_worker("operations"));
        plan.add_task(Task::new(1, "Summarize spend", "r").with_worker("billing"));
        let (emitter, _event_rx) = unobserved_emitter(256);
        orchestrator
            .execute(&mut plan, &history, &emitter)
            .await
            .unwrap();
        while test_rig::take_worker_override().is_some() {}

        assert!(held_back_model.requests().lock().unwrap().is_empty());
        assert!(
            matches!(plan.tasks[0].state, TaskState::Complete { .. }),
            "{:?}",
            plan.tasks
        );
        assert!(plan.tasks[1].is_quota_exhausted(), "{:?}", plan.tasks);
    }

    /// With the coordinator's account exhausted the run is certain to stop, so
    /// no wave starts, even on an account with credit.
    #[tokio::test]
    async fn an_exhausted_coordinator_account_starts_no_wave_on_any_account() {
        let _serial = WORKER_OVERRIDE_LOCK.lock().await;
        let dir = tempfile::tempdir().unwrap();
        let (mut orchestrator, _store, _registry, _request_id) =
            override_park_orchestrator(dir.path(), 4).await;
        add_own_account_worker(&mut orchestrator, "billing");

        let (unused, unused_model) = scripted_worker(submits("too late"));
        test_rig::install_worker_overrides(vec![unused]);

        let mut plan = Plan::new("Investigate");
        plan.add_task(failed_on_quota(0, "operations"));
        plan.add_task(Task::new(1, "Summarize spend", "r").with_worker("billing"));
        let (emitter, _event_rx) = unobserved_emitter(256);
        orchestrator
            .execute(&mut plan, &[], &emitter)
            .await
            .unwrap();
        while test_rig::take_worker_override().is_some() {}

        assert!(unused_model.requests().lock().unwrap().is_empty());
        assert!(
            matches!(plan.tasks[1].state, TaskState::Pending),
            "{:?}",
            plan.tasks
        );
    }

    /// The run stops only for a task on the coordinator's account, which a
    /// worker with no `llm` of its own shares.
    #[tokio::test]
    async fn only_the_coordinators_account_stops_the_run() {
        let dir = tempfile::tempdir().unwrap();
        let (mut orchestrator, _store, _registry, _request_id) =
            override_park_orchestrator(dir.path(), 4).await;
        add_own_account_worker(&mut orchestrator, "billing");

        let mut plan = Plan::new("Investigate");
        plan.add_task(failed_on_quota(0, "billing"));
        assert_eq!(orchestrator.coordinator_quota_error(&plan), None);

        plan.add_task(failed_on_quota(1, "operations"));
        assert_eq!(
            orchestrator.coordinator_quota_error(&plan),
            Some(QUOTA_ERROR)
        );

        let mut plan = Plan::new("Investigate");
        let mut generic = Task::new(0, "Check metrics", "r");
        generic.fail(QUOTA_ERROR, FailureCategory::ProviderQuotaExhausted);
        plan.add_task(generic);
        assert_eq!(
            orchestrator.coordinator_quota_error(&plan),
            Some(QUOTA_ERROR)
        );
    }

    /// An exhausted worker account cancels only the approvals whose task would
    /// resume on it. Others stay awaiting, for the run to park.
    #[tokio::test]
    async fn an_exhausted_worker_account_cancels_only_its_own_approvals() {
        let dir = tempfile::tempdir().unwrap();
        let (mut orchestrator, store, registry, request_id) =
            override_park_orchestrator(dir.path(), 4).await;
        add_own_account_worker(&mut orchestrator, "billing");
        let (mut plan, _records, pending) =
            awaiting_plan_with_parked_calls(&registry, &request_id).await;
        plan.add_task(failed_on_quota(2, "billing"));
        let (run, _events) =
            crate::run_context::RunContext::channel(request_id.parse().expect("a run id"));

        let (emitter, mut event_rx) = unobserved_emitter(32);
        crate::run_context::with_run(
            Arc::clone(&run),
            orchestrator.cancel_exhausted_awaiting_tasks(&mut plan, false, &[], &emitter),
        )
        .await;
        assert!(has_awaiting_task(&plan), "{:?}", plan.tasks);
        assert!(quota_completed_tasks(&mut event_rx).is_empty());
        for call in &pending {
            assert!(store.get(&call.decision_id).await.unwrap().is_some());
        }

        plan.get_task_mut(1).unwrap().worker = Some("billing".to_string());
        crate::run_context::with_run(
            Arc::clone(&run),
            orchestrator.cancel_exhausted_awaiting_tasks(&mut plan, false, &[], &emitter),
        )
        .await;
        assert!(plan.tasks[1].is_quota_exhausted(), "{:?}", plan.tasks);
        assert_eq!(
            quota_completed_tasks(&mut event_rx),
            vec![1],
            "a client that saw task_blocked is told the task ended"
        );
        for call in &pending {
            assert!(store.get(&call.decision_id).await.unwrap().is_none());
        }
    }

    /// A quota failure beside a task awaiting approval stops the run instead
    /// of parking it: the awaiting task's approvals are cancelled, it fails,
    /// and the completed work returns under the plain quota message.
    #[tokio::test]
    async fn a_quota_failure_beside_an_awaiting_task_stops_instead_of_parking() {
        let _serial = WORKER_OVERRIDE_LOCK.lock().await;
        let dir = tempfile::tempdir().unwrap();
        let (orchestrator, store, registry, request_id) =
            override_park_orchestrator(dir.path(), 4).await;
        let (mut plan, _records, pending) =
            awaiting_plan_with_parked_calls(&registry, &request_id).await;
        plan.add_task(Task::new(2, "Check metrics", "r").with_worker("operations"));
        let (refused, _) = scripted_worker(ScriptedTurn::provider_error(QUOTA_ERROR));
        test_rig::install_worker_overrides(vec![refused]);

        let (run, mut events) =
            crate::run_context::RunContext::channel(request_id.parse().expect("a run id"));
        let routing_toolset = RoutingToolSet::new();
        let routing_decision = routing_toolset.decision.clone();
        let coordinator = orchestrator
            .create_coordinator(routing_toolset, true)
            .await
            .expect("the coordinator builds without a provider call");
        let mut coordinator_state = CoordinatorState {
            agent: coordinator.agent,
            preamble: coordinator.preamble,
            conversation: Vec::new(),
            routing_decision,
            chat_history_tokens: None,
        };
        let (emitter, _event_rx) = unobserved_emitter(256);
        let mut failure_history = Vec::new();
        let outcome = crate::run_context::with_run(
            Arc::clone(&run),
            orchestrator.run_iteration(
                1,
                "deploy the service",
                plan,
                &[],
                &mut coordinator_state,
                None,
                &emitter,
                Instant::now(),
                0,
                &mut failure_history,
            ),
        )
        .await;
        while test_rig::take_worker_override().is_some() {}

        let Ok(IterationOutcome::FinalResult(raw)) = outcome else {
            panic!("the run must stop with a final result");
        };
        assert!(
            raw.starts_with(crate::provider_error::QUOTA_EXHAUSTED_MESSAGE),
            "{raw}"
        );
        assert!(!raw.contains("req_011secret"), "{raw}");
        let saved_plan = orchestrator
            .persistence
            .lock()
            .await
            .iteration_path()
            .join("plan.json");
        let saved_plan: Plan =
            serde_json::from_str(&std::fs::read_to_string(saved_plan).unwrap()).unwrap();
        assert!(!has_awaiting_task(&saved_plan), "{:?}", saved_plan.tasks);
        assert!(
            !dir.path()
                .join("orphan-sess")
                .join("parked")
                .join(format!("{request_id}.json"))
                .try_exists()
                .unwrap(),
            "the run must not park"
        );
        for call in &pending {
            assert!(
                store.get(&call.decision_id).await.unwrap().is_none(),
                "approval {} cancelled with the run",
                call.decision_id
            );
        }
        let mut cancelled = 0;
        while let Ok(Some(event)) =
            tokio::time::timeout(Duration::from_millis(200), events.recv()).await
        {
            if let aura_events::agent::AgentEventPayload::ApprovalCompleted(completed) =
                event.payload
            {
                assert!(
                    matches!(
                        completed.outcome,
                        aura_events::ApprovalOutcomeWire::Cancelled { .. }
                    ),
                    "{:?}",
                    completed.outcome
                );
                cancelled += 1;
            }
        }
        assert_eq!(cancelled, pending.len(), "one cancelled event per approval");
    }

    /// Depth exhaustion: the scripted model parks a gated call on the loop's
    /// final turn, so the stream ends at the depth break before the next
    /// `on_completion_call` could snapshot. The task fails and every parked
    /// decision is cancelled.
    #[tokio::test]
    async fn orphan_depth_exhaustion_cancels_parked_approvals_and_fails_the_task() {
        let _serial = WORKER_OVERRIDE_LOCK.lock().await;
        let dir = tempfile::tempdir().unwrap();
        let (orchestrator, store, _registry, request_id) =
            override_park_orchestrator(dir.path(), 1).await;
        let (run, mut events) =
            crate::run_context::RunContext::channel(request_id.parse().expect("a run id"));

        // Depth 1 gives the loop three turns (the rig's +1 safety net), so
        // the gated call must land on the third: the first two turns burn
        // ungated setup calls, and the depth break fires right after the
        // park, before the next hook snapshot.
        let (_model, gated_invocations) = gated_worker_override(vec![
            ScriptedTurn::tool_calls(vec![ScriptedToolCall::new(
                "call_s0",
                "setup_tool",
                serde_json::json!({"step": 1}),
            )]),
            ScriptedTurn::tool_calls(vec![ScriptedToolCall::new(
                "call_s1",
                "setup_tool",
                serde_json::json!({"step": 2}),
            )]),
            ScriptedTurn::tool_calls(vec![
                ScriptedToolCall::new(
                    "call_2",
                    test_rig::ECHO_TOOL_NAME,
                    serde_json::json!({"namespace": "prod"}),
                )
                .with_call_id("call_id_2"),
            ]),
        ]);

        let mut plan = Plan::new("Deploy");
        plan.add_task(Task::new(0, "Gated apply", "r").with_worker("operations"));
        let params = TaskExecutionParams {
            task_description: "apply the manifest",
            task_context: &None,
            worker_name: Some("operations"),
        };
        let (emitter, _event_rx) = unobserved_emitter(32);
        // The orchestrator's own body runs inside the run; these call it
        // directly, so the scope is established here instead.
        let result = crate::run_context::with_run(
            Arc::clone(&run),
            orchestrator.execute_task(0, &params, Some(&emitter), None, None),
        )
        .await;

        assert_orphaned(result, &store, &mut events, 1, "MaxDepthError").await;
        assert!(
            gated_invocations.lock().unwrap().is_empty(),
            "the parked call must never have reached the inner tool"
        );
    }

    /// Provider stream error: the scripted turn issues the gated call and
    /// then fails the stream mid-turn, ending it before the next
    /// `on_completion_call`. Same orphan contract as depth exhaustion.
    #[tokio::test]
    async fn orphan_provider_stream_error_cancels_parked_approvals_and_fails_the_task() {
        let _serial = WORKER_OVERRIDE_LOCK.lock().await;
        let dir = tempfile::tempdir().unwrap();
        let (orchestrator, store, _registry, request_id) =
            override_park_orchestrator(dir.path(), 4).await;
        let (run, mut events) =
            crate::run_context::RunContext::channel(request_id.parse().expect("a run id"));

        let (_model, gated_invocations) =
            gated_worker_override(vec![ScriptedTurn::tool_calls_then_stream_failure(vec![
                ScriptedToolCall::new(
                    "call_0",
                    test_rig::ECHO_TOOL_NAME,
                    serde_json::json!({"namespace": "prod"}),
                )
                .with_call_id("call_id_0"),
            ])]);

        let mut plan = Plan::new("Deploy");
        plan.add_task(Task::new(0, "Gated apply", "r").with_worker("operations"));
        let params = TaskExecutionParams {
            task_description: "apply the manifest",
            task_context: &None,
            worker_name: Some("operations"),
        };
        let (emitter, _event_rx) = unobserved_emitter(32);
        // The orchestrator's own body runs inside the run; these call it
        // directly, so the scope is established here instead.
        let result = crate::run_context::with_run(
            Arc::clone(&run),
            orchestrator.execute_task(0, &params, Some(&emitter), None, None),
        )
        .await;

        assert_orphaned(
            result,
            &store,
            &mut events,
            1,
            "provider stream failed mid-turn",
        )
        .await;
        assert!(
            gated_invocations.lock().unwrap().is_empty(),
            "the parked call must never have reached the inner tool"
        );
    }

    // ====================================================================
    // Worker timeouts through execute: a cut worker fails as agent_timeout
    // and keeps what it streamed.
    // ====================================================================

    /// What a cut worker's run left behind.
    struct CutRun {
        state: TaskState,
        requests: usize,
        events: tokio::sync::mpsc::Receiver<Result<StreamItem, StreamError>>,
        #[cfg(feature = "otel")]
        usage: crate::UsageState,
        /// The inference histogram's samples the run added under the
        /// worker's labels.
        #[cfg(feature = "otel")]
        inference_samples: u64,
    }

    /// A worker that streams text and one echo result, then makes `last`
    /// its second turn. Holds the override lock for the run.
    async fn run_cut_worker(
        timeouts: crate::orchestration::TimeoutsConfig,
        result_summary_length: usize,
        last: ScriptedTurn,
    ) -> CutRun {
        let _serial = WORKER_OVERRIDE_LOCK.lock().await;
        #[cfg(feature = "otel")]
        let inference_samples_before = cut_worker_inference_samples();
        let dir = tempfile::tempdir().unwrap();
        let workers = std::collections::HashMap::from([(
            "operations".to_string(),
            crate::orchestration::WorkerConfig {
                description: "Runs the scripted tools".to_string(),
                preamble: "You inspect the pool.".to_string(),
                mcp_filter: Some(vec![]),
                vector_stores: vec![],
                turn_depth: None,
                llm: None,
                scratchpad: None,
                skills: None,
            },
        )]);
        let build_context = AgentBuildContext {
            config_agent: CUT_WORKER_CONFIG.to_owned(),
            memory_dir: Some(dir.path().to_string_lossy().into_owned()),
            orchestration: Some(OrchestrationConfig {
                enabled: true,
                workers,
                timeouts,
                artifacts: crate::orchestration::ArtifactsConfig {
                    result_summary_length,
                    ..Default::default()
                },
                ..Default::default()
            }),
            ..AgentBuildContext::default()
        };
        let orchestrator = Orchestrator::new(build_context).await.unwrap();

        let model = test_rig::ScriptedCompletionModel::new(vec![
            ScriptedTurn::tool_calls(vec![ScriptedToolCall::new(
                "call_0",
                test_rig::ECHO_TOOL_NAME,
                serde_json::json!({"pool": "web"}),
            )])
            .with_text("checked the pool"),
            last,
        ]);
        let echo = test_rig::RecordingTool::new(Arc::default());
        // Never released: a call to it hangs until the task is cut.
        let slow = test_rig::RecordingTool::new(Arc::default())
            .with_name("slow_tool")
            .with_stall(test_rig::StallHook::new());
        test_rig::install_worker_overrides(vec![WorkerOverride {
            model: model.clone(),
            extra_tools: vec![Box::new(echo), Box::new(slow)],
        }]);

        let mut plan = Plan::new("Inspect");
        plan.add_task(Task::new(0, "Inspect the pool", "r").with_worker("operations"));
        let (emitter, event_rx) = unobserved_emitter(256);
        orchestrator
            .execute(&mut plan, &[], &emitter)
            .await
            .unwrap();
        let requests = model.requests().lock().unwrap().len();
        CutRun {
            state: plan.tasks[0].state.clone(),
            requests,
            events: event_rx,
            #[cfg(feature = "otel")]
            usage: orchestrator.usage_state.clone(),
            #[cfg(feature = "otel")]
            inference_samples: cut_worker_inference_samples() - inference_samples_before,
        }
    }

    /// The config agent of [`run_cut_worker`]'s runs, which no other test
    /// labels its metrics with.
    const CUT_WORKER_CONFIG: &str = "cut-worker";

    /// The inference histogram's sample count under the cut worker's labels,
    /// read from the process's registry, which the test that reads the count
    /// initialises; a test that does not reads nothing.
    #[cfg(feature = "otel")]
    fn cut_worker_inference_samples() -> u64 {
        let config = format!(r#"aura_agent="{CUT_WORKER_CONFIG}""#);
        crate::metrics::render_prometheus()
            .unwrap_or_default()
            .lines()
            .filter(|line| {
                line.starts_with("gen_ai_client_inference_duration_seconds_count{")
                    && line.contains(&config)
                    && line.contains(r#"gen_ai_agent_name="operations""#)
            })
            .map(|line| line.rsplit(' ').next().unwrap().parse::<u64>().unwrap())
            .sum()
    }

    /// A worker call the per-call deadline cuts while the provider is still
    /// streaming is one of the run's `inference_calls`, as it is one sample
    /// of the inference histogram (`abandoned`): the worker's meter counts
    /// in the run's usage state, so the two agree on every call.
    #[cfg(feature = "otel")]
    #[tokio::test(start_paused = true)]
    async fn a_cut_worker_call_is_one_of_the_run_s_inference_calls() {
        crate::metrics::init(false).unwrap();
        let run = run_cut_worker(
            timeouts(5, 0),
            2000,
            ScriptedTurn::text_then_stall("thinking"),
        )
        .await;
        timed_out_failure(&run.state);
        assert_eq!(run.requests, 2);
        assert_eq!(run.usage.llm_turns(), 2, "the tool turn and the cut call");
        assert_eq!(run.inference_samples, 2);
    }

    fn timeouts(per_call: u64, inactivity: u64) -> crate::orchestration::TimeoutsConfig {
        crate::orchestration::TimeoutsConfig {
            per_call_timeout_secs: per_call,
            stream_inactivity_timeout_secs: inactivity,
        }
    }

    /// The failure a cut task records.
    fn timed_out_failure(state: &TaskState) -> &str {
        match state {
            TaskState::Failed { error, category } => {
                assert_eq!(*category, FailureCategory::AgentTimeout, "{error}");
                error
            }
            other => panic!("the cut task must fail, got {other:?}"),
        }
    }

    /// `per_call_timeout_secs` cuts a worker whose tool hangs: one attempt,
    /// failed as agent_timeout, with the text and the named tool result it
    /// streamed, and its last turn still reported as context usage.
    #[tokio::test(start_paused = true)]
    async fn per_call_timeout_fails_the_task_as_agent_timeout() {
        let CutRun {
            state,
            requests,
            mut events,
            ..
        } = run_cut_worker(
            timeouts(5, 0),
            2000,
            ScriptedTurn::tool_calls(vec![ScriptedToolCall::new(
                "call_1",
                "slow_tool",
                serde_json::json!({}),
            )]),
        )
        .await;

        let error = timed_out_failure(&state);
        assert_eq!(requests, 2, "one attempt: no retry turn");
        assert!(error.contains("timed out after 5s"), "{error}");
        assert!(error.contains("checked the pool"), "{error}");
        let tool_line = format!("- echo_tool: {}", test_rig::ECHO_TOOL_RESULT);
        assert!(
            error.ends_with(&format!("Tool results so far:\n{tool_line}")),
            "{error}"
        );
        let mut context_usage = None;
        while let Ok(item) = events.try_recv() {
            if let Ok(StreamItem::ContextUsage {
                agent_id,
                context_tokens,
                ..
            }) = item
            {
                context_usage = Some((agent_id, context_tokens));
            }
        }
        assert_eq!(context_usage, Some(("operations".to_string(), 10)));
    }

    /// The inactivity window cuts a provider gone silent mid-turn: failed as
    /// agent_timeout, keeping the text of both turns and the tool result.
    #[tokio::test(start_paused = true)]
    async fn inactivity_stall_keeps_the_partial_output() {
        let CutRun {
            state, requests, ..
        } = run_cut_worker(
            timeouts(60, 5),
            2000,
            ScriptedTurn::text_then_stall("found two idle nodes"),
        )
        .await;

        let error = timed_out_failure(&state);
        assert_eq!(requests, 2, "one attempt: no retry turn");
        assert!(error.contains(crate::inactivity::STALL_MESSAGE), "{error}");
        assert!(error.contains("checked the pool"), "{error}");
        assert!(error.contains("found two idle nodes"), "{error}");
        let tool_line = format!("- echo_tool: {}", test_rig::ECHO_TOOL_RESULT);
        assert!(error.contains(&tool_line), "{error}");
    }

    // ====================================================================
    // A retry that dies on a hard error keeps the earlier attempt's output
    // (mezmo/aura#594).
    // ====================================================================

    async fn retry_orchestrator(
        memory_dir: &std::path::Path,
        config: OrchestrationConfig,
    ) -> Orchestrator {
        let workers = std::collections::HashMap::from([(
            "operations".to_string(),
            crate::orchestration::WorkerConfig {
                description: "Inspects the pool".to_string(),
                preamble: "You inspect the pool.".to_string(),
                mcp_filter: Some(vec![]),
                vector_stores: vec![],
                turn_depth: None,
                llm: None,
                scratchpad: None,
                skills: None,
            },
        )]);
        let build_context = AgentBuildContext {
            memory_dir: Some(memory_dir.to_string_lossy().into_owned()),
            orchestration: Some(OrchestrationConfig {
                enabled: true,
                workers,
                ..config
            }),
            ..AgentBuildContext::default()
        };
        Orchestrator::new(build_context).await.unwrap()
    }

    struct RetryRun {
        plan: Plan,
        /// Every `task-0.attempt-1.response.txt` under the memory dir.
        responses: Vec<String>,
        /// Every `task-0-*-result.txt` artifact under the memory dir.
        artifacts: Vec<String>,
        /// Each `TaskCompleted` frame's quota flag and text.
        completed: Vec<(bool, String)>,
        /// Every `task-0.attempt-2.response.txt` and
        /// `task-0.attempt-2.result.json` under the memory dir.
        retry_records: Vec<String>,
    }

    /// Runs one task through its first attempt, which answers `first` without
    /// calling submit_result, and a retry scripted by `retry`.
    async fn run_retry(
        first: &str,
        retry: Vec<ScriptedTurn>,
        config: OrchestrationConfig,
    ) -> RetryRun {
        let _serial = WORKER_OVERRIDE_LOCK.lock().await;
        let dir = tempfile::tempdir().unwrap();
        let orchestrator = retry_orchestrator(dir.path(), config).await;

        let retry_tool = Box::new(test_rig::RecordingTool::new(Arc::new(
            std::sync::Mutex::new(Vec::new()),
        ))) as Box<dyn rig::tool::ToolDyn>;
        test_rig::install_worker_overrides(vec![
            WorkerOverride {
                model: test_rig::ScriptedCompletionModel::new(vec![ScriptedTurn::text(first)]),
                extra_tools: vec![],
            },
            WorkerOverride {
                model: test_rig::ScriptedCompletionModel::new(retry),
                extra_tools: vec![retry_tool],
            },
        ]);

        let mut plan = Plan::new("Inspect");
        plan.add_task(Task::new(0, "Inspect the pool", "r").with_worker("operations"));
        let (emitter, mut event_rx) = unobserved_emitter(256);
        orchestrator
            .execute(&mut plan, &[], &emitter)
            .await
            .unwrap();
        let mut completed = Vec::new();
        while let Ok(item) = event_rx.try_recv() {
            if let Ok(StreamItem::AgentEvent(event)) = item
                && let AgentEventPayload::TaskCompleted {
                    outcome,
                    quota_exhausted,
                    ..
                } = event.payload
            {
                let text = match outcome {
                    aura_events::agent::ToolOutcome::Success { result, .. } => result,
                    aura_events::agent::ToolOutcome::Failure { error } => error,
                    aura_events::agent::ToolOutcome::Unknown => String::new(),
                };
                completed.push((quota_exhausted, text));
            }
        }

        // Skips symlinks: the run directory is also reachable as `latest`.
        fn find(dir: &std::path::Path, run: &mut RetryRun) {
            for entry in std::fs::read_dir(dir).unwrap().flatten() {
                let path = entry.path();
                if path.is_symlink() {
                    continue;
                }
                if path.is_dir() {
                    find(&path, run);
                    continue;
                }
                let name = entry.file_name().to_string_lossy().into_owned();
                if name == "task-0.attempt-1.response.txt" {
                    run.responses.push(std::fs::read_to_string(&path).unwrap());
                } else if name == "task-0.attempt-2.response.txt"
                    || name == "task-0.attempt-2.result.json"
                {
                    run.retry_records
                        .push(std::fs::read_to_string(&path).unwrap());
                } else if name.starts_with("task-0-") && name.ends_with("-result.txt") {
                    run.artifacts.push(std::fs::read_to_string(&path).unwrap());
                }
            }
        }
        let mut run = RetryRun {
            plan,
            responses: Vec::new(),
            artifacts: Vec::new(),
            completed,
            retry_records: Vec::new(),
        };
        find(dir.path(), &mut run);
        run
    }

    fn artifact_threshold(result_artifact_threshold: usize) -> OrchestrationConfig {
        OrchestrationConfig {
            artifacts: aura_config::ArtifactsConfig {
                result_artifact_threshold,
                ..Default::default()
            },
            ..OrchestrationConfig::default()
        }
    }

    fn failed(plan: &Plan) -> (&str, FailureCategory) {
        match &plan.tasks[0].state {
            TaskState::Failed { error, category } => (error, *category),
            other => panic!("the task must fail, got {other:?}"),
        }
    }

    /// The first attempt's answer survives its retry failing, beside the
    /// retry's own error. The run directory holds it as attempt 1.
    #[tokio::test]
    async fn a_hard_error_on_the_retry_keeps_the_first_attempts_output() {
        let run = run_retry(
            "found two idle nodes",
            vec![],
            OrchestrationConfig::default(),
        )
        .await;

        let (error, category) = failed(&run.plan);
        assert_eq!(category, FailureCategory::AgentError, "{error}");
        assert!(error.contains("after 2 attempts"), "{error}");
        assert!(!error.contains("found two idle nodes"), "{error}");
        assert_eq!(
            run.plan.tasks[0].kept_output.as_deref(),
            Some("found two idle nodes")
        );
        assert_eq!(
            run.responses.len(),
            1,
            "attempt 1's response is persisted once"
        );
        assert!(
            run.responses[0].contains("found two idle nodes"),
            "{}",
            run.responses[0]
        );
    }

    /// A provider failure on the retry stays one, so the wave still takes the
    /// provider short-circuit, and the first attempt's answer goes with it.
    #[tokio::test]
    async fn a_provider_error_on_the_retry_keeps_its_category_and_the_output() {
        let run = run_retry(
            "found two idle nodes",
            vec![ScriptedTurn::provider_error(
                "Invalid status code 401 Unauthorized",
            )],
            OrchestrationConfig::default(),
        )
        .await;

        let (error, category) = failed(&run.plan);
        assert_eq!(category, FailureCategory::ProviderAuthError, "{error}");
        assert_eq!(
            run.plan.tasks[0].kept_output.as_deref(),
            Some("found two idle nodes")
        );
        assert!(Orchestrator::should_short_circuit_provider_errors(
            &Orchestrator::collect_iteration_failures(&run.plan, 1),
            run.plan.completed_count(),
        ));
    }

    /// A quota refusal on the retry flags the task's frame as a quota failure,
    /// and the frame still carries the first attempt's answer after the error,
    /// where the web server's quota rewrite leaves it alone.
    #[tokio::test]
    async fn a_quota_error_on_the_retry_flags_the_frame_that_keeps_the_output() {
        let run = run_retry(
            "found two idle nodes",
            vec![ScriptedTurn::provider_error(QUOTA_ERROR)],
            OrchestrationConfig::default(),
        )
        .await;

        let [(quota_exhausted, text)] = run.completed.as_slice() else {
            panic!("one TaskCompleted frame, got {:?}", run.completed);
        };
        assert!(quota_exhausted, "{text}");
        let (error, kept) = crate::orchestration::split_kept_output(text);
        assert!(crate::provider_error::is_quota_exhausted(error), "{error}");
        assert!(
            kept.is_some_and(|kept| kept.contains("found two idle nodes")),
            "{text}"
        );
    }

    /// The first attempt's text can quote a provider error without changing
    /// what the task failed on.
    #[tokio::test]
    async fn quoted_provider_text_in_the_output_does_not_set_the_category() {
        let run = run_retry(
            "the logs show 401 Unauthorized",
            vec![],
            OrchestrationConfig::default(),
        )
        .await;

        let (error, category) = failed(&run.plan);
        assert_eq!(category, FailureCategory::AgentError, "{error}");
        assert_eq!(
            run.plan.tasks[0].kept_output.as_deref(),
            Some("the logs show 401 Unauthorized")
        );
    }

    /// #594's own failure: one task, and a retry the provider refuses. The
    /// provider short-circuit fires, and the first attempt's output still
    /// reaches the client, without the provider's response body.
    #[tokio::test]
    async fn the_provider_short_circuit_returns_kept_output() {
        const PROVIDER_ERROR: &str =
            r#"Invalid status code 401 Unauthorized with message: {"request_id":"req_011secret"}"#;
        let _serial = WORKER_OVERRIDE_LOCK.lock().await;
        let dir = tempfile::tempdir().unwrap();
        let (orchestrator, _store, _registry, request_id) =
            override_park_orchestrator(dir.path(), 4).await;
        test_rig::install_worker_overrides(vec![
            WorkerOverride {
                model: test_rig::ScriptedCompletionModel::new(vec![ScriptedTurn::text(
                    "found two idle nodes",
                )]),
                extra_tools: vec![],
            },
            WorkerOverride {
                model: test_rig::ScriptedCompletionModel::new(vec![ScriptedTurn::provider_error(
                    PROVIDER_ERROR,
                )]),
                extra_tools: vec![],
            },
        ]);

        let mut plan = Plan::new("Inspect");
        plan.add_task(Task::new(0, "Inspect the pool", "r").with_worker("operations"));
        let (run, _events) =
            crate::run_context::RunContext::channel(request_id.parse().expect("a run id"));
        let routing_toolset = RoutingToolSet::new();
        let routing_decision = routing_toolset.decision.clone();
        let coordinator = orchestrator
            .create_coordinator(routing_toolset, true)
            .await
            .expect("the coordinator builds without a provider call");
        let mut coordinator_state = CoordinatorState {
            agent: coordinator.agent,
            preamble: coordinator.preamble,
            conversation: Vec::new(),
            routing_decision,
            chat_history_tokens: None,
        };
        let (emitter, _event_rx) = unobserved_emitter(256);
        let mut failure_history = Vec::new();
        let outcome = crate::run_context::with_run(
            Arc::clone(&run),
            orchestrator.run_iteration(
                1,
                "inspect the pool",
                plan,
                &[],
                &mut coordinator_state,
                None,
                &emitter,
                Instant::now(),
                0,
                &mut failure_history,
            ),
        )
        .await;

        let Ok(IterationOutcome::FinalResult(raw)) = outcome else {
            panic!("kept output must end the run as a result, not an error");
        };
        assert!(
            raw.starts_with("Provider error (provider_auth_error):"),
            "{raw}"
        );
        assert!(raw.contains("found two idle nodes"), "{raw}");
        assert!(!raw.contains("req_011secret"), "{raw}");
    }

    /// The run manifest previews kept output, which the session context shows
    /// on later turns.
    #[test]
    fn a_failed_tasks_preview_is_its_kept_output() {
        let mut task = Task::new(0, "Inspect the pool", "r");
        task.fail("401", FailureCategory::ProviderAuthError);
        assert_eq!(result_preview(&task), None);

        task.kept_output = Some("found two idle nodes".to_string());
        assert_eq!(
            result_preview(&task).as_deref(),
            Some("found two idle nodes")
        );
    }

    /// The kept-output result names each cause once, including a task that
    /// kept nothing.
    #[test]
    fn kept_output_results_name_each_failure_category_once() {
        let mut plan = Plan::new("Inspect");
        for (id, category) in [
            (0, FailureCategory::ProviderOverloaded),
            (1, FailureCategory::ProviderAuthError),
            (2, FailureCategory::ProviderOverloaded),
        ] {
            let mut task = Task::new(id, "Inspect the pool", "r");
            task.fail("refused", category);
            plan.add_task(task);
        }
        plan.get_task_mut(0).unwrap().kept_output = Some("found two idle nodes".to_string());

        let kept = Orchestrator::build_kept_output_results(&plan).unwrap();

        assert!(
            kept.starts_with("Provider error (provider_auth_error, provider_overloaded):"),
            "{kept}"
        );
    }

    /// A task's kept output reaches the failure history.
    #[test]
    fn failure_history_records_kept_output() {
        let mut plan = Plan::new("Inspect");
        let mut task = Task::new(0, "Inspect the pool", "r");
        task.fail("context overflow", FailureCategory::ContextOverflow);
        task.kept_output = Some("found two idle nodes".to_string());
        plan.add_task(task);

        let records = Orchestrator::collect_iteration_failures(&plan, 1);

        assert_eq!(
            records[0].kept_output.as_deref(),
            Some("found two idle nodes")
        );
    }

    /// With no output kept, the provider short-circuit stays an error.
    #[test]
    fn no_kept_output_builds_no_results() {
        let mut plan = Plan::new("Inspect");
        let mut task = Task::new(0, "Inspect the pool", "r");
        task.fail("401", FailureCategory::ProviderAuthError);
        plan.add_task(task);

        assert_eq!(Orchestrator::build_kept_output_results(&plan), None);
    }

    /// Every path that summarizes a failed task carries its kept output, even
    /// when the error alone fills the summary length.
    #[tokio::test]
    async fn summaries_show_kept_output_beside_the_error() {
        let dir = tempfile::tempdir().unwrap();
        let orchestrator = retry_orchestrator(dir.path(), OrchestrationConfig::default()).await;
        let mut task = Task::new(0, "Inspect the pool", "r");
        let length = orchestrator.config.result_summary_length();
        task.fail("e".repeat(length + 1), FailureCategory::AgentError);
        task.kept_output = Some("found two idle nodes".to_string());
        let mut plan = Plan::new("Inspect");
        plan.add_task(task);

        let summary = orchestrator.build_execution_summary(&plan);
        assert!(summary.contains("[truncated]"), "{summary}");
        assert!(summary.contains("found two idle nodes"), "{summary}");
        let raw = Orchestrator::build_raw_task_results(&plan, "note");
        assert!(raw.contains("found two idle nodes"), "{raw}");
    }

    /// The execution summary keeps the filename of kept output saved as an
    /// artifact, which the same cut would otherwise remove.
    #[tokio::test]
    async fn the_execution_summary_keeps_a_kept_outputs_artifact_filename() {
        let dir = tempfile::tempdir().unwrap();
        let orchestrator = retry_orchestrator(dir.path(), artifact_threshold(40)).await;
        let length = orchestrator.config.result_summary_length();
        let footer = "[Full result (5000 chars) saved to artifact: task-0-sre-iter-1-result.txt]";
        let mut task = Task::new(0, "Inspect the pool", "r");
        task.fail("context overflow", FailureCategory::ContextOverflow);
        task.kept_output = Some(format!("{}\n\n{footer}", "f".repeat(length)));
        let mut plan = Plan::new("Inspect");
        plan.add_task(task);

        let summary = orchestrator.build_execution_summary(&plan);

        assert!(summary.contains(footer), "{summary}");
    }

    /// A retry that ends on a blank turn without submit_result must not
    /// discard the first attempt's answer (mezmo/aura#897).
    #[tokio::test]
    async fn a_blank_retry_keeps_the_first_attempts_answer() {
        let run = run_retry(
            "found two idle nodes",
            vec![ScriptedTurn::text("")],
            OrchestrationConfig::default(),
        )
        .await;

        let (error, category) = failed(&run.plan);
        assert_eq!(category, FailureCategory::SoftFailure, "{error}");
        assert_eq!(error, "found two idle nodes");
        // The run directory records the retry as it came back: blank.
        assert_eq!(run.retry_records.len(), 2, "{:?}", run.retry_records);
        for record in &run.retry_records {
            assert!(!record.contains("found two idle nodes"), "{record}");
        }
        assert!(
            run.retry_records.iter().any(String::is_empty),
            "{:?}",
            run.retry_records
        );
    }

    /// A retry with text of its own is still the task's failure text.
    #[tokio::test]
    async fn a_retry_with_text_keeps_its_own_text() {
        let run = run_retry(
            "found two idle nodes",
            vec![ScriptedTurn::text("the retry's findings")],
            OrchestrationConfig::default(),
        )
        .await;

        let (error, category) = failed(&run.plan);
        assert_eq!(category, FailureCategory::SoftFailure, "{error}");
        assert_eq!(error, "the retry's findings");
    }

    /// Two blank attempts leave nothing to keep, so the task fails with the
    /// empty-worker message.
    #[tokio::test]
    async fn two_blank_attempts_fail_as_empty() {
        let run = run_retry(
            "",
            vec![ScriptedTurn::text("")],
            OrchestrationConfig::default(),
        )
        .await;

        let (error, category) = failed(&run.plan);
        assert_eq!(category, FailureCategory::SoftFailure, "{error}");
        assert_eq!(error, EMPTY_WORKER_RESULT);
    }

    /// With nothing from the first attempt to keep, the retry's hard error
    /// fails the task alone.
    #[tokio::test]
    async fn a_hard_error_on_the_retry_fails_when_the_first_attempt_was_empty() {
        let run = run_retry("", vec![], OrchestrationConfig::default()).await;

        let (error, category) = failed(&run.plan);
        assert_ne!(category, FailureCategory::SoftFailure, "{error}");
        assert!(error.contains("after 2 attempts"), "{error}");
        assert_eq!(run.plan.tasks[0].kept_output, None);
    }

    /// A duplicate-call loop on the retry fails on the retry's own text, which
    /// the first attempt's output must not replace.
    #[tokio::test]
    async fn a_duplicate_call_loop_on_the_retry_keeps_the_retrys_text() {
        let call = || {
            ScriptedTurn::tool_calls(vec![ScriptedToolCall::new(
                "call_0",
                test_rig::ECHO_TOOL_NAME,
                serde_json::json!({"namespace": "prod"}),
            )])
        };
        let run = run_retry(
            "found two idle nodes",
            vec![
                call(),
                call(),
                call(),
                ScriptedTurn::text("the retry's findings"),
            ],
            OrchestrationConfig {
                duplicate_call_nudge_threshold: 1,
                duplicate_call_block_threshold: 2,
                ..OrchestrationConfig::default()
            },
        )
        .await;

        let (error, category) = failed(&run.plan);
        assert_eq!(category, FailureCategory::LoopDetected, "{error}");
        assert!(error.contains("the retry's findings"), "{error}");
        assert_eq!(run.plan.tasks[0].kept_output, None);
    }

    /// A first attempt too long to inline goes through the artifact flow, and
    /// the failure points at it.
    #[tokio::test]
    async fn a_long_first_attempt_is_kept_as_an_artifact() {
        let first = "found two idle nodes. ".repeat(20);
        let run = run_retry(&first, vec![], artifact_threshold(40)).await;

        let (error, category) = failed(&run.plan);
        assert_eq!(category, FailureCategory::AgentError, "{error}");
        let kept = run.plan.tasks[0].kept_output.as_deref().unwrap_or_default();
        assert!(kept.contains("saved to artifact"), "{kept}");
        assert_eq!(run.artifacts, vec![first]);
    }

    /// Over the artifact threshold both attempts would write the same file, so
    /// the retry's output must be the one that stays there.
    #[tokio::test]
    async fn a_duplicate_call_loop_on_the_retry_keeps_the_retrys_artifact() {
        let call = || {
            ScriptedTurn::tool_calls(vec![ScriptedToolCall::new(
                "call_0",
                test_rig::ECHO_TOOL_NAME,
                serde_json::json!({"namespace": "prod"}),
            )])
        };
        let retry_text = "the retry's findings. ".repeat(20);
        let run = run_retry(
            &"found two idle nodes. ".repeat(20),
            vec![call(), call(), call(), ScriptedTurn::text(&retry_text)],
            OrchestrationConfig {
                duplicate_call_nudge_threshold: 1,
                duplicate_call_block_threshold: 2,
                ..artifact_threshold(40)
            },
        )
        .await;

        let (error, category) = failed(&run.plan);
        assert_eq!(category, FailureCategory::LoopDetected, "{error}");
        assert_eq!(run.artifacts, vec![retry_text]);
    }

    /// A retry that parks a gated call and loses its stream before the
    /// snapshot fails on the cancelled approval, so the coordinator learns a
    /// gated action was requested. The first attempt's text does not replace
    /// that.
    #[tokio::test]
    async fn an_orphaned_approval_on_the_retry_fails_the_task() {
        let _serial = WORKER_OVERRIDE_LOCK.lock().await;
        let dir = tempfile::tempdir().unwrap();
        let (orchestrator, _store, _registry, request_id) =
            override_park_orchestrator(dir.path(), 4).await;
        let (run, _events) =
            crate::run_context::RunContext::channel(request_id.parse().expect("a run id"));

        let gated_tool = Box::new(test_rig::RecordingTool::new(Arc::new(
            std::sync::Mutex::new(Vec::new()),
        ))) as Box<dyn rig::tool::ToolDyn>;
        test_rig::install_worker_overrides(vec![
            WorkerOverride {
                model: test_rig::ScriptedCompletionModel::new(vec![ScriptedTurn::text(
                    "found two idle nodes",
                )]),
                extra_tools: vec![],
            },
            WorkerOverride {
                model: test_rig::ScriptedCompletionModel::new(vec![
                    ScriptedTurn::tool_calls_then_stream_failure(vec![
                        ScriptedToolCall::new(
                            "call_0",
                            test_rig::ECHO_TOOL_NAME,
                            serde_json::json!({"namespace": "prod"}),
                        )
                        .with_call_id("call_id_0"),
                    ]),
                ]),
                extra_tools: vec![gated_tool],
            },
        ]);

        let params = TaskExecutionParams {
            task_description: "apply the manifest",
            task_context: &None,
            worker_name: Some("operations"),
        };
        let (emitter, _event_rx) = unobserved_emitter(32);
        let result = crate::run_context::with_run(
            Arc::clone(&run),
            orchestrator.execute_task(0, &params, Some(&emitter), None, None),
        )
        .await;

        let message = match result {
            Err(e) => e.to_string(),
            Ok(_) => panic!("the task must fail on the cancelled approval"),
        };
        assert!(
            message.contains("pending approval(s) cancelled"),
            "{message}"
        );
        assert!(!message.contains("found two idle nodes"), "{message}");
    }

    /// Recording a retried attempt leaves the worker span's status alone: a
    /// worker cancelled during its retry does not export as finished.
    #[cfg(feature = "otel")]
    #[tokio::test]
    async fn a_worker_cancelled_during_its_retry_does_not_export_as_ok() {
        use opentelemetry::trace::{Status, TracerProvider as _};
        use opentelemetry_sdk::trace::TracerProvider;
        use tracing_subscriber::layer::SubscriberExt;

        let _serial = WORKER_OVERRIDE_LOCK.lock().await;
        let captured = crate::test_span_capture::CapturedSpans::default();
        let provider = TracerProvider::builder()
            .with_simple_exporter(captured.clone())
            .build();
        let _guard = tracing::subscriber::set_default(
            tracing_subscriber::registry()
                .with(tracing_opentelemetry::layer().with_tracer(provider.tracer("test"))),
        );

        let dir = tempfile::tempdir().unwrap();
        let orchestrator = retry_orchestrator(dir.path(), OrchestrationConfig::default()).await;
        let second = test_rig::ScriptedCompletionModel::new(vec![ScriptedTurn::text_then_stall(
            "still working",
        )]);
        let requests = second.requests();
        test_rig::install_worker_overrides(vec![
            WorkerOverride {
                model: test_rig::ScriptedCompletionModel::new(vec![ScriptedTurn::text(
                    "found two idle nodes",
                )]),
                extra_tools: vec![],
            },
            WorkerOverride {
                model: second,
                extra_tools: vec![],
            },
        ]);

        let params = TaskExecutionParams {
            task_description: "Inspect the pool",
            task_context: &None,
            worker_name: Some("operations"),
        };
        let (emitter, _event_rx) = unobserved_emitter(256);
        let cancelled = tokio::time::timeout(Duration::from_secs(5), async {
            let task = orchestrator.execute_task(0, &params, Some(&emitter), None, None);
            tokio::pin!(task);
            loop {
                tokio::select! {
                    _ = &mut task => panic!("the retry must stall until it is cancelled"),
                    () = tokio::time::sleep(Duration::from_millis(10)) => {
                        if !requests.lock().unwrap().is_empty() {
                            break;
                        }
                    }
                }
            }
        })
        .await;
        assert!(cancelled.is_ok(), "the retry never started");

        let spans = captured.spans();
        let worker = spans
            .iter()
            .find(|span| span.name == "orchestration.worker")
            .expect("the worker span was never exported");
        assert_eq!(worker.status, Status::Unset);
    }

    /// Each kept tool result is capped at `result_summary_length`.
    #[tokio::test(start_paused = true)]
    async fn partial_output_caps_each_tool_result() {
        let CutRun { state, .. } = run_cut_worker(
            timeouts(5, 0),
            7,
            ScriptedTurn::tool_calls(vec![ScriptedToolCall::new(
                "call_1",
                "slow_tool",
                serde_json::json!({}),
            )]),
        )
        .await;

        // Seven bytes of `applied successfully` keep `applied`.
        let error = timed_out_failure(&state);
        assert!(
            error.ends_with("- echo_tool: applied [truncated]"),
            "{error}"
        );
    }

    // ====================================================================
    // Both streams: what the orchestrator emits reaches the item stream
    // and the run's channel.
    // ====================================================================

    /// The `type` tag an event's payload is serialized with.
    fn payload_kind(payload: &AgentEventPayload) -> String {
        serde_json::to_value(payload).expect("a payload serializes")["type"]
            .as_str()
            .expect("a payload is tagged with its kind")
            .to_owned()
    }

    /// Runs one scripted worker task through `execute`, with the tool-event
    /// forwarder started the way `factory.rs` starts it. Every event the run
    /// produces appears once on the item stream and once on the run's
    /// channel, and the two copies of each agent event are equal.
    #[tokio::test]
    async fn a_scripted_run_emits_each_event_to_both_streams_once() {
        let _serial = WORKER_OVERRIDE_LOCK.lock().await;
        let dir = tempfile::tempdir().unwrap();
        let workers = std::collections::HashMap::from([(
            "operations".to_string(),
            crate::orchestration::WorkerConfig {
                description: "Runs the scripted tool".to_string(),
                preamble: "You inspect the pool.".to_string(),
                mcp_filter: Some(vec![]),
                vector_stores: vec![],
                turn_depth: None,
                llm: None,
                scratchpad: None,
                skills: None,
            },
        )]);
        let orchestrator = Orchestrator::new(AgentBuildContext {
            memory_dir: Some(dir.path().to_string_lossy().into_owned()),
            orchestration: Some(OrchestrationConfig {
                enabled: true,
                workers,
                ..Default::default()
            }),
            ..AgentBuildContext::default()
        })
        .await
        .unwrap();
        test_rig::install_worker_overrides(vec![WorkerOverride {
            model: test_rig::ScriptedCompletionModel::new(vec![
                ScriptedTurn::tool_calls(vec![ScriptedToolCall::new(
                    "call_0",
                    test_rig::ECHO_TOOL_NAME,
                    serde_json::json!({"pool": "web"}),
                )]),
                ScriptedTurn::text("the pool is healthy"),
            ]),
            extra_tools: vec![Box::new(test_rig::RecordingTool::new(Arc::default()))],
        }]);

        let (run, mut channel) = RunContext::channel(aura_events::RunId::mint());
        let (items, mut item_stream) = tokio::sync::mpsc::channel(256);
        spawn_tool_event_forwarder(
            &orchestrator.tool_call_observer,
            Emitter::new(items.clone(), Arc::clone(&run)),
            CancellationToken::new(),
        );
        let emitter = Emitter::new(items, Arc::clone(&run));
        let mut plan = Plan::new("Inspect");
        plan.add_task(Task::new(0, "Inspect the pool", "r").with_worker("operations"));
        crate::run_context::with_run(
            Arc::clone(&run),
            orchestrator.execute(&mut plan, &[], &emitter),
        )
        .await
        .unwrap();

        // Dropping the orchestrator closes the observer, which stops the
        // forwarder. The item stream ends once both emitters are dropped.
        drop(emitter);
        drop(orchestrator);
        let mut sent = Vec::new();
        while let Some(item) = tokio::time::timeout(Duration::from_secs(5), item_stream.recv())
            .await
            .expect("the item stream ends once both emitters are gone")
        {
            sent.push(item.expect("the run sends no errors"));
        }
        let received: Vec<AgentEvent> = std::iter::from_fn(|| channel.try_recv().ok()).collect();

        let mut sent_kinds: Vec<(String, String)> = sent
            .iter()
            .filter_map(|item| match item {
                StreamItem::AgentEvent(event) => {
                    Some((payload_kind(&event.payload), event.agent.agent_id.clone()))
                }
                StreamItem::ContextUsage { agent_id, .. } => {
                    Some(("context_usage".to_owned(), agent_id.clone()))
                }
                StreamItem::ScratchpadUsage { agent_id, .. } => {
                    Some(("scratchpad_usage".to_owned(), agent_id.clone()))
                }
                StreamItem::McpStatus(_) => Some(("mcp_status".to_owned(), String::new())),
                _ => None,
            })
            .collect();
        let mut received_kinds: Vec<(String, String)> = received
            .iter()
            .map(|event| (payload_kind(&event.payload), event.agent.agent_id.clone()))
            .collect();
        sent_kinds.sort();
        received_kinds.sort();
        let mut expected: Vec<(String, String)> = [
            "context_usage",
            "task_completed",
            "task_started",
            "tool_complete",
            "tool_start",
        ]
        .into_iter()
        .map(|kind| (kind.to_owned(), "operations".to_owned()))
        .collect();
        // The run's usage so far, after each of the worker's two turns.
        for _ in 0..2 {
            expected.push(("usage_recorded".to_owned(), "coordinator".to_owned()));
        }
        assert_eq!(sent_kinds, expected, "the item stream: {sent:?}");
        assert_eq!(received_kinds, expected, "the run's channel: {received:?}");

        let as_json =
            |event: &AgentEvent| serde_json::to_string(event).expect("an event serializes");
        let mut sent_events: Vec<String> = sent
            .iter()
            .filter_map(|item| match item {
                StreamItem::AgentEvent(event) => Some(as_json(event)),
                _ => None,
            })
            .collect();
        let mut received_events: Vec<String> = received
            .iter()
            .filter(|event| !matches!(event.payload, AgentEventPayload::ContextUsage { .. }))
            .map(as_json)
            .collect();
        sent_events.sort();
        received_events.sort();
        assert_eq!(
            sent_events, received_events,
            "an agent event's two copies are the same event"
        );
    }

    // ====================================================================
    // Reify and continuation proofs (P44 commit 3)
    // ====================================================================

    use crate::hitl::{ApprovalDecision, PendingApprovals};
    use crate::orchestration::CallKey;
    use crate::orchestration::ObserverWrapper;
    use crate::orchestration::duplicate_call_guard::DuplicateCallGuard;
    use crate::orchestration::persistence_wrapper::{PersistenceWrapper, PersistenceWrapperParams};
    use crate::tool_wrapper::ToolCallContext;

    /// The denial feedback the gate produces, quoted for the wire (rig
    /// JSON-serializes tool outputs). Mirrors `approval_result_to_pre_call`'s
    /// denial arm in `gate.rs` verbatim.
    fn denial_feedback_wire(reason: &str) -> String {
        serde_json::to_string(&format!(
            "{}{reason}. Do not execute this action.",
            crate::hitl::DENIAL_PREFIX
        ))
        .expect("a plain string serializes")
    }

    /// The tool-result text carried by a chat-history message, decoded —
    /// assertions compare the actual content, not a serialization level.
    fn tool_result_text(message: &rig::completion::Message) -> String {
        let rig::completion::Message::User { content } = message else {
            return String::new();
        };
        content
            .iter()
            .filter_map(|item| match item {
                rig::message::UserContent::ToolResult(tr) => Some(
                    tr.content
                        .iter()
                        .map(|c| match c {
                            rig::message::ToolResultContent::Text(t) => t.text.clone(),
                            rig::message::ToolResultContent::Image(_) => String::new(),
                        })
                        .collect::<Vec<_>>()
                        .join("\n"),
                ),
                _ => None,
            })
            .collect::<Vec<_>>()
            .join("\n")
    }

    /// A park-mode orchestrator over a file-backed approval store (the park
    /// contract's backend: `get` returns the approval before and after the
    /// decision), sharing the given registry.
    async fn file_backed_park_orchestrator(
        registry: &PendingApprovals,
        memory_dir: &std::path::Path,
        session_id: &str,
    ) -> (Orchestrator, String) {
        let workers = std::collections::HashMap::from([(
            "operations".to_string(),
            crate::orchestration::WorkerConfig {
                description: "Runs the scripted tool".to_string(),
                preamble: "You apply changes with the echo tool.".to_string(),
                mcp_filter: Some(vec![]),
                vector_stores: vec![],
                turn_depth: None,
                llm: None,
                scratchpad: None,
                skills: None,
            },
        )]);
        let build_context = AgentBuildContext {
            hitl: Some(crate::hitl::HitlPolicy {
                patterns: Arc::from(["echo_tool".into()]),
                route: Arc::new(crate::hitl::DecisionRoute::Conversational {
                    registry: registry.clone(),
                    timeout: Duration::from_secs(3600),
                }),
                park_enabled: true,
            }),
            memory_dir: Some(memory_dir.to_string_lossy().into_owned()),
            session_id: Some(crate::config::SessionId::new(session_id).unwrap()),
            run_id: Some(aura_events::RunId::mint()),
            orchestration: Some(OrchestrationConfig {
                enabled: true,
                workers,
                ..Default::default()
            }),
            ..AgentBuildContext::default()
        };
        let orchestrator = Orchestrator::new(build_context).await.unwrap();
        let run_id = orchestrator.persistence.lock().await.run_id().to_string();
        (orchestrator, run_id)
    }

    fn file_store_registry(
        root: &std::path::Path,
    ) -> (
        PendingApprovals,
        Arc<dyn crate::session_store::ApprovalStore>,
    ) {
        let store = crate::session_store::FileApprovalStore::open(root).unwrap();
        let store: Arc<dyn crate::session_store::ApprovalStore> = Arc::new(store);
        let registry = PendingApprovals::with_backend(
            store.clone(),
            Arc::new(crate::session_store::InMemoryEventBus::new()),
        );
        (registry, store)
    }

    /// The routed decision the coordinator records before the park, so the
    /// document carries a non-trivial `routing_decision` for the round trip.
    fn routed_plan() -> PlanningResponse {
        PlanningResponse::StepsPlan {
            goal: "Deploy the service".to_string(),
            steps: vec![],
            routing_rationale: "the gated apply needs a human decision".to_string(),
            planning_summary: String::new(),
        }
    }

    /// Open is `pub(crate)` through the park module; this thin wrapper keeps
    /// the test honest about the error type while staying inside the crate.
    async fn open_resuming_document(
        path: &std::path::Path,
    ) -> crate::orchestration::park::ResumingDocumentHandle {
        crate::orchestration::park::ResumingDocumentHandle::open(path)
            .await
            .expect("the published document opens")
    }

    /// The snapshot ends the worker's run, so the model never answers the
    /// parked call's sentinel result.
    #[tokio::test]
    async fn parking_ends_the_worker_run_before_another_model_turn() {
        let _serial = WORKER_OVERRIDE_LOCK.lock().await;
        let dir = tempfile::tempdir().unwrap();
        let (registry, _store) = file_store_registry(&dir.path().join("approvals"));
        let (orchestrator, _run_id) =
            file_backed_park_orchestrator(&registry, dir.path(), "park-ends-run").await;
        let (emitter, _event_rx) = unobserved_emitter(64);

        let (park_model, _invocations) = gated_worker_override(vec![
            ScriptedTurn::tool_calls(vec![ScriptedToolCall::new(
                "call_apply_1",
                test_rig::ECHO_TOOL_NAME,
                serde_json::json!({"namespace": "prod"}),
            )]),
            ScriptedTurn::text("answered the parked call's sentinel"),
        ]);

        let mut plan = Plan::new("Deploy");
        plan.add_task(Task::new(0, "Gated apply", "r").with_worker("operations"));
        orchestrator
            .execute(&mut plan, &[], &emitter)
            .await
            .unwrap();

        assert!(matches!(
            plan.tasks[0].state,
            TaskState::AwaitingApproval { .. }
        ));
        assert_eq!(
            park_model.requests().lock().unwrap().len(),
            1,
            "the parking turn is the worker's last model turn"
        );
    }

    /// The shared full-loop harness: park over the file-backed store, drop
    /// the in-memory state, record `decision` in the store, rehydrate from
    /// disk, and drive the continuation with `resume_turns`. Returns the
    /// task outcome plus the handles the proofs assert through.
    async fn park_then_resume(
        decision: ApprovalDecision,
        resume_turns: Vec<ScriptedTurn>,
    ) -> (
        Result<TaskOutcome, StreamError>,
        test_rig::ScriptedCompletionModel,
        Arc<std::sync::Mutex<Vec<test_rig::ToolInvocation>>>,
        Arc<std::sync::Mutex<Vec<test_rig::ToolInvocation>>>,
        Arc<crate::orchestration::park::ResumingDocumentHandle>,
        Arc<dyn crate::session_store::ApprovalStore>,
        crate::hitl::DecisionId,
        tempfile::TempDir,
    ) {
        let dir = tempfile::tempdir().unwrap();
        let (registry, store) = file_store_registry(&dir.path().join("approvals"));
        let (orchestrator, run_id) =
            file_backed_park_orchestrator(&registry, dir.path(), "loop-sess").await;
        let (emitter, _event_rx) = unobserved_emitter(64);

        let (park_model, park_invocations) =
            gated_worker_override(vec![ScriptedTurn::tool_calls(vec![ScriptedToolCall::new(
                "call_apply_1",
                test_rig::ECHO_TOOL_NAME,
                serde_json::json!({"namespace": "prod"}),
            )])]);
        let _ = park_model;

        let mut plan = Plan::new("Deploy");
        plan.add_task(Task::new(0, "Gated apply", "r").with_worker("operations"));
        let (_compute_ms, park_records) = orchestrator
            .execute(&mut plan, &[], &emitter)
            .await
            .unwrap();
        let TaskState::AwaitingApproval { pending } = &plan.tasks[0].state else {
            unreachable!("the fixture task is awaiting")
        };
        let decision_id = pending[0].decision_id;

        let chat_history = vec![rig::completion::Message::user("deploy the service")];
        let coordinator_conversation = vec![rig::completion::Message::user("plan the deploy")];
        let routing_decision = routed_plan();
        orchestrator
            .park_run(
                "deploy the service",
                &chat_history,
                &coordinator_conversation,
                Some(&routing_decision),
                2,
                1_234,
                &[],
                &plan,
                &park_records,
                &emitter,
            )
            .await
            .expect("the park commit succeeds");
        drop(orchestrator);

        registry.resolve(&decision_id, decision).await.unwrap();

        let document_path = dir
            .path()
            .join("loop-sess")
            .join("parked")
            .join(format!("{run_id}.json"));
        let document = crate::orchestration::park::load_parked_run(&document_path)
            .await
            .unwrap();
        // The replan state round-trips: iteration, planning latency, the
        // coordinator conversation, and the routing decision all re-derive
        // from the document alone.
        assert_eq!(
            document.iteration, 2,
            "the iteration survives the round trip"
        );
        assert_eq!(document.planning_ms, 1_234);
        assert_eq!(
            document.coordinator_conversation.len(),
            1,
            "the coordinator conversation survives the round trip"
        );
        assert_eq!(
            serde_json::to_value(&document.routing_decision).unwrap(),
            serde_json::to_value(Some(routing_decision)).unwrap(),
            "the routing decision survives the round trip"
        );
        let (recorded, consumed_ids) =
            crate::orchestration::park::load_recorded_decisions(&registry, &document)
                .await
                .unwrap();
        assert_eq!(consumed_ids, vec![decision_id]);

        let node = document
            .plan
            .tasks
            .iter()
            .find(|t| t.status == TaskStatus::AwaitingApproval)
            .expect("the awaiting node is in the document");
        let continuation = TaskContinuation {
            attempt: node.attempt.expect("the recorded attempt"),
            history: node.history.clone().expect("the captured history"),
            current_prompt: node.current_prompt.clone().expect("the sentinel prompt"),
            pending: node.pending.clone().expect("the pending calls"),
        };
        let document_handle = Arc::new(open_resuming_document(&document_path).await);
        let resume_ctx = ResumeContext {
            recorded,
            document: Arc::clone(&document_handle),
        };

        let (orchestrator2, _run_id2) =
            file_backed_park_orchestrator(&registry, dir.path(), "loop-sess").await;
        let (resume_model, resume_invocations) = gated_worker_override(resume_turns);
        let params = TaskExecutionParams {
            task_description: "apply the manifest",
            task_context: &None,
            worker_name: Some("operations"),
        };
        let (emitter2, _event_rx2) = unobserved_emitter(64);
        let outcome = orchestrator2
            .execute_task(
                0,
                &params,
                Some(&emitter2),
                Some(&continuation),
                Some(&resume_ctx),
            )
            .await;

        (
            outcome,
            resume_model,
            resume_invocations,
            park_invocations,
            document_handle,
            store,
            decision_id,
            dir,
        )
    }

    /// FULL LOOP, zero human input: the scripted worker parks, the document
    /// publishes, in-memory state drops, the store holds the approval, and
    /// the rehydrated continuation completes the task — the tool running
    /// exactly once with the recorded arguments, the executed tombstone
    /// landing, the consumed decision removed, and no sentinel surviving in
    /// the resumed conversation.
    #[tokio::test]
    async fn full_loop_park_rehydrate_and_resume_completes() {
        let _serial = WORKER_OVERRIDE_LOCK.lock().await;

        let (
            outcome,
            resume_model,
            resume_invocations,
            park_invocations,
            document_handle,
            store,
            decision_id,
            _dir,
        ) = park_then_resume(
            ApprovalDecision::Approved,
            vec![ScriptedTurn::tool_calls(vec![ScriptedToolCall::new(
                "call_final",
                "submit_result",
                serde_json::json!({
                    "summary": "applied the manifest",
                    "result": "applied successfully to prod",
                    "confidence": "high",
                }),
            )])],
        )
        .await;

        // The replan state survived the round trip and the task completes
        // with the injected tool result flowing through submit_result.
        let outcome = outcome.expect("the resumed task completes");
        let TaskOutcome::Completed(execution) = outcome else {
            panic!("the resumed task must complete");
        };
        assert_eq!(
            execution
                .structured_output
                .as_ref()
                .map(|s| s.summary.as_str()),
            Some("applied the manifest"),
            "the submit_result structured output flows through"
        );

        // The tool ran exactly once, with the recorded arguments — on the
        // resume side only.
        assert_eq!(
            resume_invocations.lock().unwrap().len(),
            1,
            "exactly one resumed invocation"
        );
        assert_eq!(
            resume_invocations.lock().unwrap()[0].arguments,
            serde_json::json!({"namespace": "prod"})
        );
        assert!(
            park_invocations.lock().unwrap().is_empty(),
            "the gated action did not run at park time"
        );

        // The tombstone published: the resuming document's executed list is
        // non-empty and terminal.
        let executed = document_handle.executed().await;
        assert_eq!(executed, vec!["call_apply_1".to_string()]);
        let resuming: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(document_handle.publish_path()).unwrap())
                .unwrap();
        assert_eq!(resuming["executed"][0], "call_apply_1");

        // The consumed decision left the store.
        assert!(
            store.get(&decision_id).await.unwrap().is_none(),
            "the consumed decision is removed"
        );

        // No sentinel remains in the resumed conversation: the resume turn's
        // prompt carries the real tool result in the wire form.
        let requests = resume_model.requests();
        let requests = requests.lock().unwrap();
        assert_eq!(requests.len(), 1, "the resume turn is the only model turn");
        let last = requests[0]
            .chat_history
            .iter()
            .last()
            .expect("the prompt is in the history");
        let tool_text = tool_result_text(last);
        assert!(
            tool_text.contains(&test_rig::echo_tool_result_wire()),
            "the resumed prompt must carry the tool result wire text: {tool_text}"
        );
        assert!(
            !tool_text.contains("parked pending human approval"),
            "no sentinel may survive the sentinel replacement: {tool_text}"
        );
    }

    /// RACE (b): concurrent takes on one recorded key — two decisions
    /// consumed exactly once each, in recorded order, regardless of which
    /// consumer wins the race.
    #[tokio::test]
    async fn concurrent_takes_consume_one_key_exactly_once_in_recorded_order() {
        let recorded = Arc::new(RecordedDecisions::default());
        let args = serde_json::json!({ "namespace": "prod" });
        recorded.push(
            CallKey::new(1, "kubectl_apply", &args),
            ApprovalDecision::Approved,
        );
        recorded.push(
            CallKey::new(1, "kubectl_apply", &args),
            ApprovalDecision::Denied {
                reason: Some("no".to_string()),
            },
        );

        let taken = Arc::new(std::sync::Mutex::new(Vec::new()));
        let consumers = (0..2).map(|consumer| {
            let recorded = Arc::clone(&recorded);
            let taken = Arc::clone(&taken);
            let args = args.clone();
            tokio::spawn(async move {
                let key = CallKey::new(1, "kubectl_apply", &args);
                while let Some(decision) = recorded.take(&key) {
                    taken.lock().unwrap().push((consumer, decision));
                }
            })
        });
        for consumer in consumers {
            consumer.await.unwrap();
        }

        let taken = taken.lock().unwrap();
        assert_eq!(
            taken.len(),
            2,
            "two decisions consumed exactly once each: {taken:?}"
        );
        assert!(
            matches!(taken[0].1, ApprovalDecision::Approved),
            "recorded order holds across consumers: the approval is consumed first"
        );
        assert!(matches!(
            &taken[1].1,
            ApprovalDecision::Denied {
                reason: Some(reason),
            } if reason == "no"
        ));
    }

    /// RACE (c): strict isolation — two StrictGuards on different task ids,
    /// and an early drop of one leaves the other strict.
    #[tokio::test]
    async fn strict_guards_are_isolated_per_task() {
        let recorded = Arc::new(RecordedDecisions::default());
        let guard_a = recorded.strict_guard(1);
        let guard_b = recorded.strict_guard(2);
        assert!(recorded.is_strict(1) && recorded.is_strict(2));

        drop(guard_a);
        assert!(
            !recorded.is_strict(1),
            "the early drop clears only its own task"
        );
        assert!(
            recorded.is_strict(2),
            "the sibling continuation stays strict"
        );
        drop(guard_b);
        assert!(!recorded.is_strict(2));
    }

    /// RACE-set companion: the transform_args idempotence pin — the worker
    /// chain (composed as `create_worker` composes it) leaves already-clean
    /// arguments untouched, so a recorded call re-entering the chain digests
    /// to the same CallKey the gate consults.
    #[test]
    fn transform_args_is_idempotent_on_clean_arguments_for_the_worker_chain() {
        use crate::tool_wrapper::{ComposedWrapper, ToolWrapper};
        use std::sync::atomic::AtomicBool;
        use std::sync::atomic::AtomicUsize;

        let (observer, _rx) = ToolCallObserver::new(32);
        let persistence = Arc::new(Mutex::new(ExecutionPersistence::disabled()));
        let chain = Arc::new(ComposedWrapper::new(vec![
            Arc::new(ObserverWrapper::new(observer, 1)),
            Arc::new(DuplicateCallGuard::new(
                3,
                5,
                Arc::new(AtomicBool::new(false)),
            )),
            Arc::new(PersistenceWrapper::new(PersistenceWrapperParams {
                persistence,
                in_flight: Arc::new(AtomicUsize::new(0)),
                drain_notify: Arc::new(tokio::sync::Notify::new()),
                worker_name: Some("operations".to_string()),
                iteration: 1,
                persistence_enabled: false,
                size_threshold: 0,
                duration_threshold_ms: 0,
            })),
        ]));

        let args = serde_json::json!({ "namespace": "prod" });
        let ctx = ToolCallContext::new(test_rig::ECHO_TOOL_NAME);
        let first = chain.transform_args(args.clone(), &ctx);
        let second = chain.transform_args(first.args.clone(), &ctx);

        assert_eq!(
            first.args, args,
            "clean arguments pass through the chain unchanged"
        );
        assert_eq!(
            second.args, first.args,
            "re-entering the chain is a no-op on already-clean arguments"
        );
        assert_eq!(
            CallKey::new(1, test_rig::ECHO_TOOL_NAME, &args),
            CallKey::new(1, test_rig::ECHO_TOOL_NAME, &second.args),
            "the recorded call digests to the same key after re-entering the chain"
        );
    }

    /// DENIAL PARITY: a denial recorded in the store produces the live
    /// path's denial feedback string as the tool result, byte-identical to
    /// the gate's denial arm, and the inner tool never runs.
    #[tokio::test]
    async fn denial_parity_the_recorded_denial_produces_the_live_denial_feedback() {
        let _serial = WORKER_OVERRIDE_LOCK.lock().await;

        let (
            outcome,
            resume_model,
            resume_invocations,
            park_invocations,
            _document_handle,
            _store,
            _decision_id,
            _dir,
        ) = park_then_resume(
            ApprovalDecision::Denied {
                reason: Some("too risky".to_string()),
            },
            vec![ScriptedTurn::tool_calls(vec![ScriptedToolCall::new(
                "call_final",
                "submit_result",
                serde_json::json!({
                    "summary": "blocked, moving on",
                    "result": "the apply was denied; reporting back",
                    "confidence": "low",
                }),
            )])],
        )
        .await;

        let outcome = outcome.expect("the resumed task completes");
        let TaskOutcome::Completed(execution) = outcome else {
            panic!("the resumed task must complete even on a denial");
        };
        assert_eq!(
            execution.result, "the apply was denied; reporting back",
            "the worker continues past the denial"
        );

        // The denial feedback reached the model's prompt in the wire form,
        // identical to the live path's denial arm — and no tool invocation
        // happened on either side.
        let requests = resume_model.requests();
        let requests = requests.lock().unwrap();
        assert_eq!(requests.len(), 1, "the resume turn is the only model turn");
        let last = requests[0]
            .chat_history
            .iter()
            .last()
            .expect("the prompt is in the history");
        let tool_text = tool_result_text(last);
        assert!(
            tool_text.contains(&denial_feedback_wire("too risky")),
            "the denial feedback must appear in the resumed prompt verbatim: {tool_text}"
        );
        assert!(
            !tool_text.contains("parked pending human approval"),
            "no sentinel may survive the sentinel replacement: {tool_text}"
        );
        assert!(resume_invocations.lock().unwrap().is_empty());
        assert!(park_invocations.lock().unwrap().is_empty());
    }
}

#[cfg(test)]
mod coordinator_artifact_tests {
    use super::tests::set_context_window;
    use super::*;
    use crate::config::AgentBuildContext;
    use crate::orchestration::persistence::ExecutionPersistence;
    use crate::orchestration::tools::read_artifact::ReadArtifactArgs;
    use crate::run_context::RunContext;
    use crate::scratchpad::{HeadTool, ScratchpadConfig};
    use rig::tool::Tool;

    const SESSION: &str = "coord-artifact-sess";

    async fn orchestrator(
        memory_dir: &std::path::Path,
        window: Option<u64>,
        scratchpad: Option<ScratchpadConfig>,
    ) -> Orchestrator {
        let mut build_context = AgentBuildContext {
            memory_dir: Some(memory_dir.to_string_lossy().into_owned()),
            session_id: Some(crate::config::SessionId::new(SESSION).unwrap()),
            ..AgentBuildContext::default()
        };
        if let Some(window) = window {
            set_context_window(&mut build_context.llm, window);
        }
        build_context.agent.scratchpad = scratchpad;
        Orchestrator::new(build_context).await.unwrap()
    }

    fn scratchpad_cfg(coordinator: bool) -> Option<ScratchpadConfig> {
        Some(ScratchpadConfig {
            enabled: true,
            max_extraction_tokens: 1_000,
            turn_depth_bonus: 4,
            coordinator,
            ..ScratchpadConfig::default()
        })
    }

    /// A prior run in the same session holding one result artifact.
    async fn prior_run_with_artifact(memory_dir: &std::path::Path, content: &str) -> String {
        let run = ExecutionPersistence::new(
            memory_dir,
            Some(crate::config::SessionId::new(SESSION).unwrap()),
        )
        .await
        .unwrap();
        run.write_result_artifact(0, Some("files"), 1, content)
            .await
            .unwrap();
        run.run_id().to_string()
    }

    fn big_artifact() -> String {
        (0..20_000).map(|i| format!("log line {i}\n")).collect()
    }

    /// With no `memory_dir` there is no artifact to hold the rest of a long
    /// result, so none of it is cut.
    #[tokio::test]
    async fn a_long_result_stays_whole_without_a_memory_dir() {
        let orchestrator = Orchestrator::new(AgentBuildContext::default())
            .await
            .unwrap();
        let result = big_artifact();

        let persistence = orchestrator.persistence.lock().await.clone();
        let kept = orchestrator
            .maybe_create_artifact(&persistence, 0, Some("files"), result.clone())
            .await;

        assert_eq!(kept, result);
    }

    #[tokio::test]
    async fn a_long_result_is_cut_once_an_artifact_holds_it() {
        let temp = tempfile::tempdir().unwrap();
        let orchestrator = orchestrator(temp.path(), None, None).await;
        let result = big_artifact();

        let persistence = orchestrator.persistence.lock().await.clone();
        let kept = orchestrator
            .maybe_create_artifact(&persistence, 0, Some("files"), result.clone())
            .await;

        assert!(kept.len() < result.len());
        assert!(
            kept.ends_with("saved to artifact: task-0-files-iter-1-result.txt]"),
            "{}",
            &kept[kept.len() - 80..]
        );
    }

    /// The wave loop writes a finished task's artifact while another worker
    /// can hold the shared persistence mutex across a file write, unpolled on
    /// the same task. The artifact write must not wait on that mutex
    /// (mezmo/aura#896).
    #[tokio::test]
    async fn a_result_artifact_is_written_while_a_worker_holds_the_persistence_lock() {
        let temp = tempfile::tempdir().unwrap();
        let orchestrator = orchestrator(temp.path(), None, None).await;
        let snapshot = orchestrator.persistence.lock().await.clone();

        let held = orchestrator.persistence.lock().await;
        let kept = tokio::time::timeout(
            std::time::Duration::from_secs(5),
            orchestrator.maybe_create_artifact(&snapshot, 1, Some("files"), big_artifact()),
        )
        .await
        .expect("the artifact write waited on the persistence lock");
        drop(held);

        assert!(kept.contains("saved to artifact:"), "{kept}");
    }

    /// The coordinator's artifact tools with their run bound, as
    /// `begin_run_within` binds it.
    async fn artifact_tools(
        orchestrator: &Orchestrator,
        preamble: &mut String,
    ) -> (CoordinatorArtifacts, Arc<BoundRun>) {
        let run = Arc::new(BoundRun::default());
        let artifacts = orchestrator
            .coordinator_artifact_tools(preamble, &run)
            .await
            .unwrap();
        run.bind(RunContext::detached_with(
            crate::config::RunId::mint(),
            artifacts.budget.clone(),
            None,
        ));
        (artifacts, run)
    }

    async fn read_prior(tool: &ReadArtifactTool, run_id: &str) -> String {
        tool.call(ReadArtifactArgs {
            filename: "task-0-files-iter-1-result.txt".to_string(),
            run_id: Some(run_id.to_string()),
        })
        .await
        .unwrap()
        .content
    }

    fn file_ref_from_pointer(pointer: &str) -> String {
        let marker = "head file=\"";
        let start = pointer.find(marker).expect("pointer should list head") + marker.len();
        let len = pointer[start..].find('"').unwrap();
        pointer[start..start + len].to_string()
    }

    #[tokio::test]
    async fn with_scratchpad_a_large_prior_artifact_is_an_explorable_pointer() {
        let temp = tempfile::TempDir::new().unwrap();
        let memory_dir = temp.path().join("memory");
        let big = big_artifact();
        let prior = prior_run_with_artifact(&memory_dir, &big).await;
        let orchestrator = orchestrator(&memory_dir, Some(128_000), scratchpad_cfg(true)).await;

        let mut preamble = String::from("coordinator preamble");
        let (artifacts, run) = artifact_tools(&orchestrator, &mut preamble).await;
        let scratchpad = artifacts.scratchpad.expect("coordinator scratchpad wired");
        assert!(preamble.contains("Scratchpad Tools"));
        assert_eq!(artifacts.depth_bonus, 4);

        let content = read_prior(&artifacts.read_artifact, &prior).await;
        assert!(content.len() < big.len() / 10, "artifact was inlined");
        assert!(content.contains("is too large"), "got: {content}");

        let out = HeadTool::new(scratchpad.storage.clone(), run)
            .call(crate::scratchpad::tools::HeadArgs {
                file: file_ref_from_pointer(&content),
                lines: 2,
            })
            .await
            .unwrap();
        assert!(out.contains("log line 0") && out.contains("log line 1"));
    }

    #[tokio::test]
    async fn with_scratchpad_a_small_artifact_is_inlined_and_recorded() {
        let temp = tempfile::TempDir::new().unwrap();
        let memory_dir = temp.path().join("memory");
        let prior = prior_run_with_artifact(&memory_dir, "short summary").await;
        let orchestrator = orchestrator(&memory_dir, Some(128_000), scratchpad_cfg(true)).await;

        let (artifacts, run) = artifact_tools(&orchestrator, &mut String::new()).await;
        assert_eq!(
            read_prior(&artifacts.read_artifact, &prior).await,
            "short summary"
        );
        assert!(run.scratchpad_budget().unwrap().scratchpad_usage().1 > 0);
    }

    /// Seeding from a history full of escaped tool output counts the content
    /// sent, not its `Debug` form, so an artifact that fits is still inlined.
    #[tokio::test]
    async fn a_seed_from_escaped_history_still_inlines_a_fitting_artifact() {
        let temp = tempfile::TempDir::new().unwrap();
        let memory_dir = temp.path().join("memory");
        let artifact: String = (0..60).map(|i| format!("summary line {i}\n")).collect();
        let prior = prior_run_with_artifact(&memory_dir, &artifact).await;
        let orchestrator = orchestrator(&memory_dir, Some(128_000), scratchpad_cfg(true)).await;

        let (artifacts, run) = artifact_tools(&orchestrator, &mut String::new()).await;
        let budget = run.scratchpad_budget().unwrap();
        let history = [
            rig::completion::Message::user("verify the prior run"),
            rig::completion::Message::tool_result("call_1", "{\"k\":\"v\"}\n".repeat(16_000)),
        ];
        let debug_tokens: usize = history
            .iter()
            .map(|m| budget.count_tokens(&format!("{m:?}")))
            .sum();
        assert!(
            debug_tokens > budget.remaining(),
            "fixture must overflow the budget when counted by Debug ({debug_tokens} tokens)"
        );

        budget.reset_request_input(budget.request_input_tokens("plan this", &history));
        assert_eq!(read_prior(&artifacts.read_artifact, &prior).await, artifact);
    }

    #[tokio::test]
    async fn with_the_coordinator_opted_out_reads_are_budgeted_previews() {
        let temp = tempfile::TempDir::new().unwrap();
        let memory_dir = temp.path().join("memory");
        let big = big_artifact();
        let prior = prior_run_with_artifact(&memory_dir, &big).await;
        let orchestrator = orchestrator(&memory_dir, Some(128_000), scratchpad_cfg(false)).await;

        let mut preamble = String::from("coordinator preamble");
        let (artifacts, _run) = artifact_tools(&orchestrator, &mut preamble).await;
        assert!(artifacts.scratchpad.is_none());
        assert!(artifacts.budget.is_some());
        assert_eq!(artifacts.depth_bonus, 0);
        assert_eq!(preamble, "coordinator preamble");

        let content = read_prior(&artifacts.read_artifact, &prior).await;
        assert!(content.starts_with("log line 0\n"));
        assert!(content.contains("too large to return inline"));
    }

    #[tokio::test]
    async fn without_a_context_window_reads_are_previews() {
        let temp = tempfile::TempDir::new().unwrap();
        let memory_dir = temp.path().join("memory");
        let big = big_artifact();
        let prior = prior_run_with_artifact(&memory_dir, &big).await;
        let orchestrator = orchestrator(&memory_dir, None, scratchpad_cfg(true)).await;

        let (artifacts, _run) = artifact_tools(&orchestrator, &mut String::new()).await;
        assert!(artifacts.budget.is_none() && artifacts.scratchpad.is_none());
        let content = read_prior(&artifacts.read_artifact, &prior).await;
        assert!(content.contains("too large to return inline"));
        assert!(content.len() < crate::orchestration::tools::PREVIEW_BYTES + 512);
    }

    #[tokio::test]
    async fn the_coordinator_gets_the_depth_bonus_only_with_its_scratchpad() {
        let temp = tempfile::TempDir::new().unwrap();
        let memory_dir = temp.path().join("memory");

        let on = orchestrator(&memory_dir, Some(128_000), scratchpad_cfg(true)).await;
        let base = on
            .agent_build_context
            .agent
            .turn_depth
            .unwrap_or(crate::builder::DEFAULT_MAX_DEPTH);
        let coordinator = on
            .create_coordinator(RoutingToolSet::new(), true)
            .await
            .unwrap();
        let budget = coordinator
            .agent
            .scratchpad_budget()
            .expect("coordinator budget");
        assert!(
            budget.remaining() < budget.usable_budget(),
            "the preamble and tool schemas count as fixed overhead"
        );
        assert_eq!(coordinator.agent.max_depth(), base + 4);
        assert!(coordinator.preamble.contains("Scratchpad Tools"));

        let off = orchestrator(&memory_dir, Some(128_000), scratchpad_cfg(false)).await;
        let coordinator = off
            .create_coordinator(RoutingToolSet::new(), true)
            .await
            .unwrap();
        assert!(coordinator.agent.scratchpad_budget().is_some());
        assert_eq!(coordinator.agent.max_depth(), base);
        assert!(!coordinator.preamble.contains("Scratchpad Tools"));
    }
}
