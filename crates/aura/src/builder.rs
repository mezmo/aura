use crate::{
    config::{AgentBuildContext, LlmConfig, McpServerConfig, VectorStoreType},
    error::{BuilderError, BuilderResult},
    forwarded_headers::ForwardedHeaders,
    mcp::McpManager,
    passthrough_tool::PassthroughTool,
    provider_agent::{
        BuilderState, CompletionResponse, ProviderAgent, StreamError, StreamItem,
        StreamedAssistantContent,
    },
    run_context::{BoundRun, RunContext, RunInProgress, RunLease},
    scratchpad::{self, ContextBudget},
    skill_tool::{SkillInvocationRecorder, SkillToolset, render_skill_catalog},
    tool_middleware::{MiddlewareTool, WrapperLayer},
    tool_wrapper::ToolCallContext,
    tools::{FilesystemTool, ListDirTool, ReadFileTool, WriteFileTool},
    turn_nudge::TurnNudgeState,
    vector_dynamic::DynamicVectorSearchTool,
    vector_store::VectorStoreManager,
};
use aura_events::RunId;
use aura_events::agent::AgentEvent;
use futures::StreamExt;
use rig::client::CompletionClient;
use rig::completion::Usage;
use std::collections::{HashMap, HashSet};
use std::pin::Pin;
use std::sync::{Arc, Mutex, PoisonError, Weak};
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

/// A client-side tool definition supplied with a request.
///
/// Used to register passthrough tools on the agent — the LLM sees them as
/// callable, but `call()` returns `PASSTHROUGH_MARKER` and the streaming layer
/// terminates the stream with `finish_reason: "tool_calls"` so the client can
/// execute the tool locally and submit results back in a follow-up request.
#[derive(Debug, Clone)]
pub struct ClientTool {
    pub name: String,
    pub description: String,
    pub parameters: serde_json::Value,
}

/// Default maximum depth for multi-turn conversations.
///
/// This is the system-wide fallback when `[agent].turn_depth` is not set in TOML.
/// Models with extended thinking (e.g. qwen3-coder) burn ReAct turns on reasoning
/// before tool calls, so 12 gives adequate headroom.
pub const DEFAULT_MAX_DEPTH: usize = 16;

/// Shallow-merge two JSON values at the top level.
///
/// If both are objects, keys from `b` are inserted into `a` (overwriting on conflict).
/// Otherwise, returns `a` unchanged.
///
/// Used to combine multiple sources of `additional_params` before passing to
/// `AgentBuilder::additional_params()` which replaces (not merges) on each call.
pub(crate) fn merge_json(a: serde_json::Value, b: serde_json::Value) -> serde_json::Value {
    match (a, b) {
        (serde_json::Value::Object(mut a_map), serde_json::Value::Object(b_map)) => {
            for (key, value) in b_map {
                a_map.insert(key, value);
            }
            serde_json::Value::Object(a_map)
        }
        (a, _) => a,
    }
}

/// Log tool count with optional filter indication
fn log_filtered_tools(emoji: &str, transport: &str, server: &str, filtered: usize, total: usize) {
    if filtered < total {
        tracing::info!(
            "{} Adding {}/{} {} tools from {}",
            emoji,
            filtered,
            total,
            transport,
            server
        );
    } else {
        tracing::info!(
            "{} Adding {} {} tools from {}",
            emoji,
            total,
            transport,
            server
        );
    }
}

/// Filesystem tools collection
#[derive(Clone)]
pub struct FilesystemTools {
    pub read_file: ReadFileTool,
    pub list_dir: ListDirTool,
    pub write_file: WriteFileTool,
}

/// Build a `StreamItem::ScratchpadUsage` for this agent's budget — `None` if
/// the budget had no activity (no interception, no extraction). Pure decision
/// helper shared by the single-agent stream tail and the orchestrator's
/// per-worker emission so both paths stay in lock-step on the gating rule.
pub(crate) fn scratchpad_usage_event(
    budget: &scratchpad::ContextBudget,
    agent_id: &str,
) -> Option<StreamItem> {
    let (intercepted, extracted) = budget.scratchpad_usage();
    (intercepted > 0 || extracted > 0).then(|| StreamItem::ScratchpadUsage {
        agent_id: agent_id.to_string(),
        tokens_intercepted: intercepted,
        tokens_extracted: extracted,
    })
}

/// An agent built once from configuration: the provider client, the tools
/// discovered at build time, and the open MCP connections. Its runs are
/// [`Agent`]s; see [`begin_run`](Self::begin_run) and the
/// [`run_context`](crate::run_context) module.
///
/// # Tool Execution Paths
///
/// Tools can be executed via two paths:
///
/// 1. **Native (Rig)**: When the LLM emits a `tool_call` structure, Rig invokes
///    the tool's `Tool::call()` implementation directly. This is the normal path
///    for OpenAI, Anthropic, and other providers with native tool support.
///
/// 2. **Fallback (Ollama)**: When `fallback_tool_parsing` is enabled, the stream
///    is wrapped with `FallbackToolExecutor`. It buffers text, detects tool call
///    patterns (JSON/XML), and executes via `McpManager::execute_fallback_tool()`.
///    This bypasses Rig's tool infrastructure entirely.
pub struct PreparedAgent {
    pub(crate) inner: ProviderAgent,
    pub(crate) model: String,
    /// How the agent's metrics name it: `[agent].name`, or the worker's name
    /// under orchestration, beside the config's.
    pub(crate) agent_labels: crate::metrics::AgentLabels,
    pub(crate) max_depth: usize,
    pub(crate) mcp_manager: Option<Arc<crate::mcp::McpManager>>,
    /// Whether Ollama text-to-tool parsing is on.
    pub(crate) fallback_tool_parsing: bool,
    /// Tool names for fallback parsing.
    pub(crate) fallback_tool_names: Vec<String>,
    /// The `mcp_filter` effective for `fallback_tool_names`.
    pub(crate) fallback_mcp_filter: Option<Vec<aura_config::GlobPattern>>,
    /// Configured context window size in tokens (`[agent.llm].context_window`).
    pub(crate) context_window: Option<u64>,
    /// Seed context budget: the limits, with no usage recorded.
    pub(crate) scratchpad_budget: Option<ContextBudget>,
    /// Names of the client-side (passthrough) tools registered on the agent.
    pub(crate) client_tool_names: HashSet<String>,
    /// Seed turn-limit tracking: the limits, with no turns completed.
    pub(crate) turn_nudge: Option<Arc<TurnNudgeState>>,
    /// The HITL config gate.
    pub(crate) hitl_gate: Option<Arc<crate::hitl::HitlApprovalWrapper>>,
    /// The `request_approval` tool.
    pub(crate) hitl_approval_tool: Option<crate::hitl::RequestApprovalTool>,
    /// Assembled system prompt handed to the provider builder
    /// (preamble + skill catalog, etc.).
    pub(crate) system_prompt: String,
    /// `llm.invocation_parameters` JSON for OTel spans.
    pub(crate) invocation_parameters: Option<String>,
    /// Skills discovered for this agent.
    pub(crate) skills: Vec<crate::config::SkillConfig>,
    /// The request headers forwarded when this agent was prepared.
    pub(crate) forwarded_headers: ForwardedHeaders,
    /// The run slot the tools were built with.
    pub(crate) run: Arc<BoundRun>,
    /// The run in progress.
    pub(crate) active: Mutex<Weak<RunLease>>,
}

/// Why a prepared agent refused to begin a run.
#[derive(Debug, thiserror::Error)]
pub enum BeginRunError {
    #[error(transparent)]
    RunInProgress(#[from] RunInProgress),
    #[error(
        "prepared agent forwards request header `{header}` and this request carries a \
         different value for it; prepare an agent for this request"
    )]
    ForwardedHeaderDiffers { header: String },
}

/// One run of a [`PreparedAgent`].
pub struct Agent {
    prepared: Arc<PreparedAgent>,
    lease: Arc<RunLease>,
    /// The run's events, for its observer.
    events: Mutex<Option<mpsc::Receiver<AgentEvent>>>,
    /// The run's one stream through [`StreamingAgent::stream`].
    stream_claim: crate::streaming::StreamClaim,
    /// The usage state this agent's LLM calls are counted in.
    run_calls: Option<crate::UsageState>,
}

/// `error.type` of a failed LLM turn, from the stream error's shape: the
/// cases the orchestrator already tells apart, a cancellation, and the rest.
fn inference_error_type(error: &(dyn std::error::Error + Send + Sync)) -> &'static str {
    if crate::orchestration::is_context_overflow_error(error) {
        "context_overflow"
    } else if crate::orchestration::is_max_depth_error(error) {
        "max_depth"
    } else if error.to_string().to_ascii_lowercase().contains("cancel") {
        "cancelled"
    } else {
        "stream_error"
    }
}

/// What a stream has shown of the provider call in progress: whether one is
/// in flight and whether it has sent any of the current turn.
struct CallTracker {
    call_due: bool,
    polled: bool,
    tool_running: bool,
    turn_called_tools: bool,
    output_seen: bool,
    errored: bool,
}

impl CallTracker {
    fn new() -> Self {
        Self {
            call_due: true,
            polled: false,
            tool_running: false,
            turn_called_tools: false,
            output_seen: false,
            errored: false,
        }
    }

    /// The stream is being polled. Rig makes a provider call only when its
    /// stream is polled for the next item, so a call due after a turn is in
    /// flight from the first poll after that turn's usage item, and a stream
    /// put down without that poll has no call to abandon.
    fn polled(&mut self) {
        self.polled = true;
    }

    /// Reads one item of the stream. A call is due from the stream's creation
    /// and after a turn that called tools, until the turn's usage item, and
    /// the provider's output proves one in flight; while a tool runs inside
    /// the turn none is in flight, since rig runs the tool between the
    /// call's output and the turn's usage item. An error is not an item of
    /// the call; see [`Self::ended`] and [`Self::no_call_made`]. Output after
    /// an error that ended a call belongs to that call, since rig streams
    /// the rest of a turn after a cancel, so it proves nothing until the
    /// turn's usage item.
    fn observe(&mut self, item: &StreamItem) {
        use crate::provider_agent::{StreamedAssistantContent, StreamedUserContent};
        match item {
            StreamItem::TurnUsage(..) => {
                self.call_due = self.turn_called_tools;
                self.polled = false;
                self.turn_called_tools = false;
                self.output_seen = false;
                self.tool_running = false;
                self.errored = false;
            }
            StreamItem::StreamAssistantItem(StreamedAssistantContent::ToolCall(_)) => {
                self.call_due = !self.errored;
                self.output_seen = true;
                self.turn_called_tools = true;
                self.tool_running = true;
            }
            StreamItem::StreamAssistantItem(_) => {
                self.call_due = !self.errored;
                self.output_seen = true;
            }
            StreamItem::StreamUserItem(StreamedUserContent::ToolResult(_)) => {
                self.tool_running = false;
            }
            _ => {}
        }
    }

    /// The stream ended, by an error that ended a call or by its end: no
    /// call is in flight, and none is until a turn's usage item.
    fn ended(&mut self) {
        *self = Self::new();
        self.call_due = false;
        self.errored = true;
    }

    /// An error ended no call. The call stays due, and rig makes it only
    /// once the stream is polled again.
    fn no_call_made(&mut self) {
        self.polled = false;
    }

    /// Whether the provider has sent any of the current turn.
    fn output_seen(&self) -> bool {
        self.output_seen
    }

    /// Whether a call is due or in flight: none is after a turn that called
    /// no tool, or after an error ended one.
    fn call_due(&self) -> bool {
        self.call_due
    }

    /// Whether dropping the stream now would abandon a provider call: one is
    /// due, the stream has been polled for it, and no tool is running.
    fn call_in_flight(&self) -> bool {
        self.call_due && self.polled && !self.tool_running
    }
}

/// Whether an error that ended a stream is a failed provider call. Rig also
/// ends a stream with an error where no call was made: a `PromptCancelled`
/// from the hook before the next call (a client-tool yield, a HITL park, a
/// cancel between turns) and a `MaxDepthError` after the last one. Those
/// arrive with none of the turn's output ahead of them, which is what
/// `output_seen` says. A cancel also cuts a call that has answered but whose
/// answer the stream has yet to show, since rig runs the hook on a text
/// delta before it yields the text and yields nothing for a tool call's
/// argument deltas. `answered`, the hook's view of the call, says whether
/// the call has answered. Every other error is a call that failed.
fn is_failed_call(
    error: &(dyn std::error::Error + Send + Sync),
    output_seen: bool,
    answered: bool,
) -> bool {
    match inference_error_type(error) {
        "cancelled" => output_seen || answered,
        "max_depth" => output_seen,
        _ => true,
    }
}

/// Record every LLM turn of `stream` in the inference metrics under `labels`
/// and, when `usage` is the run's, count it there. A turn is one `TurnUsage`
/// item, which the provider stream yields for tool-call turns and text turns
/// alike, after the turn's tool calls: rig runs each tool inside the provider
/// stream, between the `ToolCall` item and its `ToolResult`, and yields the
/// turn's usage once the provider's response is complete. A turn's duration
/// therefore runs from the stream's creation, or from the previous turn's
/// usage item, to its own usage item, less the time between each tool call
/// and its result, so it spans the provider call and the streaming of its
/// response and leaves the tool execution out.
///
/// An `Err` item is recorded as the failed turn, with an `error.type` and no
/// tokens, when a call is due and [`is_failed_call`] says a provider call was
/// behind it, so a run that yields to its client does not read as a failed
/// inference. `progress` is the stream's hook's view of the call, for a
/// stream that has one. Once an error has ended a call nothing more is
/// recorded for it: rig keeps streaming a turn after a cancel and yields the
/// error again before each later item, and the turn's usage item may follow.
/// An error that ended no call leaves the next one due: rig makes it once the
/// stream is polled again, even after a cancel before it.
///
/// A call still in flight when the stream is dropped, as a timeout drops it,
/// is recorded as `abandoned`, so a provider that never answers is in the
/// histogram too; [`CallTracker`] says when one is.
fn meter_turns(
    labels: crate::metrics::InferenceLabels,
    stream: Pin<Box<dyn futures::stream::Stream<Item = Result<StreamItem, StreamError>> + Send>>,
    usage: Option<crate::UsageState>,
    progress: Option<crate::streaming_request_hook::CallProgress>,
) -> Pin<Box<dyn futures::stream::Stream<Item = Result<StreamItem, StreamError>> + Send>> {
    Box::pin(MeteredTurns {
        inner: stream,
        labels,
        usage,
        progress,
        turn_started: tokio::time::Instant::now(),
        tool_started: None,
        tool_time: tokio::time::Duration::ZERO,
        calls: CallTracker::new(),
        ended: false,
    })
}

/// The stream [`meter_turns`] returns. See there for what it records.
struct MeteredTurns {
    inner: Pin<Box<dyn futures::stream::Stream<Item = Result<StreamItem, StreamError>> + Send>>,
    labels: crate::metrics::InferenceLabels,
    usage: Option<crate::UsageState>,
    progress: Option<crate::streaming_request_hook::CallProgress>,
    turn_started: tokio::time::Instant,
    tool_started: Option<tokio::time::Instant>,
    tool_time: tokio::time::Duration,
    calls: CallTracker,
    ended: bool,
}

impl MeteredTurns {
    /// The current turn's duration so far, less its tool runs.
    fn turn_duration(&mut self) -> tokio::time::Duration {
        if let Some(started) = self.tool_started.take() {
            self.tool_time += started.elapsed();
        }
        self.turn_started.elapsed().saturating_sub(self.tool_time)
    }

    fn record(&mut self, error_type: Option<&str>) {
        let duration = self.turn_duration();
        crate::metrics::record_inference(&self.labels, error_type, duration);
        if let Some(usage) = &self.usage {
            usage.count_turn();
        }
    }

    fn next_turn(&mut self) {
        self.turn_started = tokio::time::Instant::now();
        self.tool_started = None;
        self.tool_time = tokio::time::Duration::ZERO;
    }
}

impl futures::stream::Stream for MeteredTurns {
    type Item = Result<StreamItem, StreamError>;

    fn poll_next(
        mut self: Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<Option<Self::Item>> {
        use crate::provider_agent::{StreamedAssistantContent, StreamedUserContent};
        use std::task::Poll;

        self.calls.polled();
        let item = match self.inner.as_mut().poll_next(cx) {
            Poll::Pending => return Poll::Pending,
            Poll::Ready(None) => {
                self.ended = true;
                self.calls.ended();
                return Poll::Ready(None);
            }
            Poll::Ready(Some(item)) => item,
        };
        match &item {
            Ok(StreamItem::TurnUsage(turn, cache)) => {
                if self.calls.call_due() {
                    self.record(None);
                }
                crate::metrics::record_token_usage(
                    &self.labels,
                    crate::metrics::TokenMeasure {
                        input: turn.input_tokens,
                        output: turn.output_tokens,
                        cache_read: cache.map(|c| c.cache_read_input_tokens).unwrap_or(0),
                        cache_write: cache.map(|c| c.cache_creation_input_tokens).unwrap_or(0),
                    },
                );
                self.next_turn();
            }
            Ok(StreamItem::StreamAssistantItem(StreamedAssistantContent::ToolCall(_))) => {
                self.tool_started = Some(tokio::time::Instant::now());
            }
            Ok(StreamItem::StreamUserItem(StreamedUserContent::ToolResult(_))) => {
                if let Some(started) = self.tool_started.take() {
                    self.tool_time += started.elapsed();
                }
            }
            Err(error) => {
                let answered = self
                    .progress
                    .as_ref()
                    .is_some_and(crate::streaming_request_hook::CallProgress::has_answered);
                if !self.calls.call_due() {
                    self.calls.ended();
                } else if is_failed_call(error.as_ref(), self.calls.output_seen(), answered) {
                    self.record(Some(inference_error_type(error.as_ref())));
                    self.calls.ended();
                } else {
                    self.calls.no_call_made();
                }
                self.next_turn();
            }
            Ok(_) => {}
        }
        if let Ok(item) = &item {
            self.calls.observe(item);
        }
        Poll::Ready(Some(item))
    }
}

impl Drop for MeteredTurns {
    fn drop(&mut self) {
        if !self.ended && self.calls.call_in_flight() {
            self.record(Some("abandoned"));
        }
    }
}

/// A run reads its prepared agent's fields and calls its methods directly, so
/// the orchestrator and the `StreamingAgent` impl need no forwarders.
impl std::ops::Deref for Agent {
    type Target = PreparedAgent;

    fn deref(&self) -> &PreparedAgent {
        &self.prepared
    }
}

impl std::fmt::Debug for PreparedAgent {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PreparedAgent")
            .field("provider", &self.inner.provider_name())
            .field("model", &self.model)
            .field("run", &self.run)
            .finish_non_exhaustive()
    }
}

impl std::fmt::Debug for Agent {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Agent")
            .field("run_id", &self.run_id())
            .field("prepared", &self.prepared)
            .finish()
    }
}

impl PreparedAgent {
    /// Wire up scratchpad for a single-agent config. Skipped in orchestration
    /// mode (workers build their own per-worker budget in `create_worker()`)
    /// and when no accessible MCP tool matches a scratchpad threshold.
    ///
    /// The wrapper and tools composed here reach a run's budget through
    /// `run`; the budget returned is what each run starts from (`begin_run`
    /// hands every run a fresh copy). Request-specific data (user query +
    /// chat history) is seeded into the run's budget at stream-start in
    /// `Agent::stream_*_with_timeout`, not here, so this constructor stays
    /// free of request-shape parameters.
    async fn setup_single_agent_scratchpad(
        build_context: &mut AgentBuildContext,
        mcp_manager: Option<&Arc<McpManager>>,
        run: &Arc<BoundRun>,
    ) -> Result<Option<ContextBudget>, Box<dyn std::error::Error + Send + Sync>> {
        if build_context.orchestration_enabled() {
            return Ok(None);
        }

        let sp_cfg = match build_context.agent.scratchpad.as_ref() {
            Some(sp) if sp.enabled => sp.clone(),
            _ => return Ok(None),
        };

        let tools_per_server = mcp_manager
            .map(|mgr| mgr.tool_names_per_server())
            .unwrap_or_default();
        let scratchpad_tool_map =
            scratchpad::scratchpad_tool_map(build_context.mcp.as_ref(), &tools_per_server);
        let accessible_tools = mcp_manager.map(|mgr| mgr.all_tools()).unwrap_or_default();
        let filter = build_context
            .mcp_filter
            .as_deref()
            .or(build_context.agent.mcp_filter.as_deref());
        if !scratchpad::has_accessible_scratchpad_tool(
            &accessible_tools,
            filter,
            &scratchpad_tool_map,
        ) {
            tracing::info!(
                "Single-agent scratchpad enabled but no MCP tool matches a scratchpad threshold; skipping"
            );
            return Ok(None);
        }

        // Validation enforces these upstream; re-check here so runtime
        // misconfiguration fails loudly instead of silently degrading.
        let context_window = build_context.llm.context_window().ok_or_else(
            || -> Box<dyn std::error::Error + Send + Sync> {
                "Scratchpad enabled but [agent.llm].context_window is not set".into()
            },
        )? as usize;
        let memory_dir = build_context
            .effective_memory_dir()
            .map(str::to_owned)
            .ok_or_else(|| -> Box<dyn std::error::Error + Send + Sync> {
                "Scratchpad enabled but `memory_dir` is not set".into()
            })?;

        let (provider, model) = build_context.llm.model_info();
        let token_counter = scratchpad::token_counter_for_provider(provider, model);

        // Exact MCP tool-schema tokens (BPE on the JSON each tool serializes to).
        // The user query and chat history aren't counted here; they're seeded into
        // `estimated_used` at stream-start in `Agent::stream_*_with_timeout`
        // (see `seed_scratchpad_request_input`), where they're naturally
        // available without dirtying constructors with request data.
        let mcp_tool_tokens = mcp_manager
            .map(|m| {
                scratchpad::count_mcp_tool_schema_tokens(
                    &*token_counter,
                    m.tool_definitions_iter(),
                    filter,
                )
            })
            .unwrap_or(0);

        let initial_used = scratchpad::estimate_scratchpad_overhead(
            &*token_counter,
            &[build_context.effective_preamble()],
        ) + mcp_tool_tokens;

        let build = scratchpad::build_scratchpad(scratchpad::ScratchpadBuildInputs {
            agent: build_context.agent_labels(),
            sp_cfg: &sp_cfg,
            storage_dir: std::path::Path::new(&memory_dir),
            read_root: None,
            scratchpad_tool_map,
            context_window,
            initial_used,
            token_counter,
            run: Arc::clone(run),
        })
        .await?;

        // The scratchpad layer goes outside any caller-supplied layers, so a
        // caller's wrapper sees the raw tool output on the way up and the
        // scratchpad rewrites it to a pointer after that (the worker stack
        // in `create_worker` is ordered the same way). On the way down the
        // caller's wrapper sees the schema and arguments as the scratchpad
        // layer leaves them, which is unchanged, since it adds no fields.
        // `test_scratchpad_layer_outside_existing_observes_raw_output` at
        // the bottom of this module pins this.
        build_context.add_outer_tool_layer(build.layer);
        build_context.preamble_override = Some(format!(
            "{}{}",
            build_context.effective_preamble(),
            scratchpad::SCRATCHPAD_PREAMBLE
        ));
        build_context.scratchpad_tools_config = Some(build.tools_config);

        Ok(Some(build.budget))
    }

    /// Build an agent from configuration with optional additional tools.
    ///
    /// `additional_tools` registers extra rig tools the agent will execute itself
    /// (e.g. tools other applications using Aura as a library want to expose).
    /// Pass `vec![]` when no extra tools are needed.
    ///
    /// `client_tools` registers passthrough tools — the LLM sees them as callable,
    /// but the streaming layer terminates the stream when one is invoked so the
    /// client can execute the tool locally. Pass `None` to disable.
    ///
    /// Nothing here depends on a request: the HITL gate, turn nudge, and
    /// scratchpad wrappers composed below reach the run they serve through
    /// the agent's [`BoundRun`], filled in by [`begin_run`](Self::begin_run).
    pub async fn prepare(
        build_context: &AgentBuildContext,
        additional_tools: Vec<RunTool>,
        client_tools: Option<Vec<ClientTool>>,
    ) -> Result<Self, Box<dyn std::error::Error + Send + Sync>> {
        let run = Arc::new(BoundRun::default());

        // Initialize MCP manager first (shared across all providers)
        let mcp_manager = if let Some(mcp_config) = &build_context.mcp {
            tracing::info!("Initializing MCP tools using dynamic adaptors");
            let manager = McpManager::initialize_from_config(mcp_config).await?;
            manager.record_connection_metrics(&build_context.config_agent);
            Some(Arc::new(manager))
        } else {
            None
        };

        // Clone so setup_single_agent_scratchpad and HITL can mutate extension
        // fields (tool_wrapper, preamble_override, scratchpad_tools_config,
        // hitl_request_approval_tool).
        let mut build_context_owned = build_context.clone();
        let agent_scratchpad_budget = Self::setup_single_agent_scratchpad(
            &mut build_context_owned,
            mcp_manager.as_ref(),
            &run,
        )
        .await?;

        // HITL gate for single-agent mode. Orchestration workers wire their
        // own gate in create_worker with per-task AgentScope::Worker; this
        // covers single-agent only (AgentScope::Single).
        let mut hitl_gate = None;
        let mut hitl_approval_tool = None;
        if !build_context_owned.orchestration_enabled()
            && let Some(hitl) = build_context_owned.hitl.clone()
        {
            let scope = crate::hitl::AgentScope::Single {
                session_id: build_context_owned.session_id.clone(),
            };
            let wrapper = Arc::new(
                crate::hitl::HitlApprovalWrapper::new(
                    hitl.patterns.clone(),
                    hitl.route.clone(),
                    scope.clone(),
                    build_context_owned.agent.name.clone(),
                    build_context_owned.instance_id.clone(),
                )
                .metered_as(build_context_owned.agent_labels()),
            );
            hitl_gate = Some(Arc::clone(&wrapper));
            let gate_layer: Arc<dyn crate::tool_middleware::ToolMiddleware> =
                Arc::new(WrapperLayer(wrapper));
            build_context_owned.add_outer_tool_layer(Arc::clone(&gate_layer));
            build_context_owned.hitl_gate_layer = Some(gate_layer);
            let approval_tool = crate::hitl::RequestApprovalTool::new(
                hitl.route.clone(),
                scope,
                build_context_owned.agent.name.clone(),
                build_context_owned.instance_id.clone(),
            )
            .metered_as(build_context_owned.agent_labels())
            .with_gated_patterns(hitl.patterns.clone());
            hitl_approval_tool = Some(approval_tool.clone());
            build_context_owned.hitl_request_approval_tool = Some(approval_tool);
        }

        // Scratchpad bonus only applies when scratchpad was actually wired up
        // (enabled + context_window + a matching MCP tool).
        let base_depth = build_context_owned
            .agent
            .turn_depth
            .unwrap_or(DEFAULT_MAX_DEPTH);
        let scratchpad_bonus = build_context_owned
            .scratchpad_tools_config
            .as_ref()
            .and(build_context_owned.agent.scratchpad.as_ref())
            .map(|sp| sp.turn_depth_bonus)
            .unwrap_or(0);
        let max_depth = base_depth + scratchpad_bonus;

        // Turn-limit nudging for single-agent mode; orchestration workers
        // wire their own in `create_worker`. The wrapper reads the run's
        // counters through the slot; `turn_nudge` here is what each run's
        // counters start from.
        let turn_nudge = if build_context_owned.orchestration_enabled() {
            None
        } else {
            TurnNudgeState::new(
                build_context_owned.agent.nudge_last_turn,
                build_context_owned.agent.nudge_turns_remaining,
                max_depth,
            )
        };
        if turn_nudge.is_some() {
            // Outermost, so it runs last on the way up, on the text the LLM
            // actually sees (after any scratchpad pointer rewrite).
            build_context_owned.add_outer_tool_layer(Arc::new(WrapperLayer(Arc::new(
                crate::turn_nudge::TurnNudgeWrapper::new(Arc::clone(&run)),
            ))));
            tracing::info!(
                "  Turn-limit nudging: ENABLED (last_turn={}, wrap_up_threshold={:?})",
                build_context_owned.agent.nudge_last_turn,
                build_context_owned.agent.nudge_turns_remaining
            );
        }

        let build_context = &build_context_owned;
        if scratchpad_bonus > 0 {
            tracing::info!(
                "  Max turn depth: {} (base={}, scratchpad_bonus={})",
                max_depth,
                base_depth,
                scratchpad_bonus
            );
        } else {
            tracing::info!("  Max turn depth: {} (tool calls per turn)", max_depth);
        }

        // Ollama fallback: parse tool calls from text output when native tool_call
        // structures aren't used. Requires MCP tools to be available.
        //
        // Resolved the same way registration would (same filter, same
        // sorted-server-id winner) so the model is only ever told about,
        // and can only ever reach, a tool it would actually be registered
        // with — never one `mcp_filter` excludes or another server shadows.
        let fallback_mcp_filter: Option<Vec<aura_config::GlobPattern>> = build_context
            .mcp_filter
            .clone()
            .or_else(|| build_context.agent.mcp_filter.clone());
        let fallback_tool_parsing = build_context.llm.is_fallback_tool_parsing_enabled();
        let fallback_tool_names = if fallback_tool_parsing {
            match &mcp_manager {
                Some(mgr) => {
                    let filter = fallback_mcp_filter.clone();
                    let names: Vec<String> = mgr
                        .resolve_winning_tools(|tool| match &filter {
                            None => true,
                            Some(patterns) => patterns.iter().any(|p| tool.is_match(p)),
                        })
                        .into_keys()
                        .collect();
                    if names.is_empty() {
                        tracing::warn!(
                            "fallback_tool_parsing enabled but no MCP tools discovered - \
                             text-based tool calls will not be executed"
                        );
                    } else {
                        tracing::info!(
                            "  Fallback tool parsing: ENABLED ({} tools available)",
                            names.len()
                        );
                    }
                    names
                }
                None => {
                    tracing::warn!(
                        "fallback_tool_parsing enabled but no MCP servers configured - \
                         feature will have no effect"
                    );
                    Vec::new()
                }
            }
        } else {
            Vec::new()
        };

        // Extract model name for logging
        let model_name = build_context.llm.model_name().to_string();
        let (llm_provider, _) = build_context.llm.model_info();

        let mut system_prompt = build_context.effective_preamble().to_string();
        if let Some(catalog) = render_skill_catalog(&build_context.agent.skills) {
            system_prompt.push_str(&catalog);
        }

        // Build provider-specific agent with tools
        // Each branch creates its own completion model and agent builder,
        // adds tools using the shared BuilderState helper, then wraps in ProviderAgent
        let provider_agent = match &build_context.llm {
            LlmConfig::OpenAI {
                api_key,
                model,
                base_url,
                reasoning_effort,
                temperature,
                additional_params,
                ..
            } => {
                tracing::info!("Initializing OpenAI provider");
                tracing::debug!("  Model: {}", model);

                let mut client_builder =
                    rig::providers::openai::Client::<reqwest::Client>::builder().api_key(api_key);

                if let Some(url) = base_url {
                    tracing::info!("  Using custom base URL: {}", url);
                    client_builder = client_builder.base_url(url);
                }

                let client = client_builder.build()?;
                tracing::info!("OpenAI client initialized successfully");

                // Use completions_api() for OpenAI Chat Completions API (not Responses API)
                // Note: rig 0.25.0 defaults to Responses API, so we must switch to completions_api first
                let completions_client = client.completions_api();
                let completion_model = completions_client.completion_model(model);

                // Create agent builder with system prompt and temperature
                let mut agent_builder = rig::agent::AgentBuilder::new(completion_model);
                agent_builder = agent_builder
                    .name(&build_context.agent.name)
                    .provider_name(llm_provider)
                    .model_name(&model_name)
                    .preamble(&system_prompt);

                if let Some(temp) = temperature {
                    agent_builder = agent_builder.temperature(*temp);
                }
                // Build combined additional_params: reasoning_effort
                // Must be a single call — AgentBuilder::additional_params() replaces, not merges.
                let mut combined_params: Option<serde_json::Value> = None;
                if let Some(effort) = *reasoning_effort {
                    combined_params =
                        Some(serde_json::json!({"reasoning_effort": effort.to_string()}));
                }
                if let Some(params) = additional_params {
                    combined_params = Some(match combined_params {
                        Some(existing) => merge_json(existing, params.clone()),
                        None => params.clone(),
                    });
                }
                if let Some(params) = combined_params {
                    agent_builder = agent_builder.additional_params(params);
                }

                if let Some(max) = build_context.llm.max_tokens() {
                    agent_builder = agent_builder.max_tokens(max);
                }

                // Add tools using the BuilderState helper
                let builder_state = BuilderState::new(&build_context.agent_labels(), agent_builder);
                let builder_state = if let Some(ref tools) = client_tools {
                    Self::add_passthrough_tools(builder_state, tools)
                } else {
                    builder_state
                };
                let builder_state = Self::add_all_tools(
                    builder_state,
                    build_context,
                    &mcp_manager,
                    &run,
                    additional_tools,
                )
                .await?;
                let agent = builder_state.build();

                ProviderAgent::OpenAI(agent)
            }
            LlmConfig::Anthropic {
                api_key,
                model,
                base_url,
                prompt_caching,
                temperature,
                additional_params,
                ..
            } => {
                tracing::info!("Initializing Anthropic provider");
                tracing::debug!("  Model: {}", model);

                let mut client_builder =
                    rig::providers::anthropic::Client::<reqwest::Client>::builder()
                        .api_key(api_key);

                if let Some(url) = base_url {
                    tracing::info!("  Using custom base URL: {}", url);
                    client_builder = client_builder.base_url(url);
                }

                let client = client_builder.build()?;
                tracing::info!("Anthropic client initialized successfully");

                let mut completion_model = client.completion_model(model);
                if *prompt_caching {
                    tracing::info!("  Prompt caching enabled");
                    completion_model = completion_model.with_prompt_caching();
                }

                // Create agent builder with system prompt and temperature
                let mut agent_builder = rig::agent::AgentBuilder::new(completion_model);
                agent_builder = agent_builder
                    .name(&build_context.agent.name)
                    .provider_name(llm_provider)
                    .model_name(&model_name)
                    .preamble(&system_prompt);

                if let Some(temp) = temperature {
                    agent_builder = agent_builder.temperature(*temp);
                }
                if let Some(max) = build_context.llm.max_tokens() {
                    agent_builder = agent_builder.max_tokens(max);
                }
                if let Some(params) = additional_params {
                    agent_builder = agent_builder.additional_params(params.clone());
                }

                let builder_state = BuilderState::new(&build_context.agent_labels(), agent_builder);
                let builder_state = if let Some(ref tools) = client_tools {
                    Self::add_passthrough_tools(builder_state, tools)
                } else {
                    builder_state
                };
                let builder_state = Self::add_all_tools(
                    builder_state,
                    build_context,
                    &mcp_manager,
                    &run,
                    additional_tools,
                )
                .await?;
                let agent = builder_state.build();

                ProviderAgent::Anthropic(agent)
            }
            LlmConfig::Bedrock {
                model,
                region,
                profile,
                prompt_caching,
                temperature,
                additional_params,
                ..
            } => {
                tracing::info!("Initializing AWS Bedrock provider");
                tracing::debug!("  Region: {}", region);
                tracing::debug!("  Profile: {:?}", profile);

                use aws_config::{BehaviorVersion, Region};

                let sdk_config = if let Some(profile_name) = profile {
                    tracing::info!("  Loading AWS config with profile: {}", profile_name);
                    aws_config::defaults(BehaviorVersion::latest())
                        .region(Region::new(region.to_string()))
                        .profile_name(profile_name)
                        .load()
                        .await
                } else {
                    tracing::info!("  Loading AWS config from environment");
                    aws_config::defaults(BehaviorVersion::latest())
                        .region(Region::new(region.to_string()))
                        .load()
                        .await
                };

                tracing::info!("  AWS SDK config loaded, region: {:?}", sdk_config.region());

                let aws_client = aws_sdk_bedrockruntime::Client::new(&sdk_config);
                let bedrock_client = rig_bedrock::client::Client::from(aws_client);
                tracing::info!("AWS Bedrock client initialized successfully");

                tracing::info!("Creating Bedrock completion model: {}", model);
                let mut completion_model = bedrock_client.completion_model(model);
                // Opt-in per agent: Bedrock rejects cachePoint blocks on
                // models without prompt-caching support.
                if *prompt_caching {
                    tracing::info!("  Prompt caching enabled");
                    completion_model = completion_model.with_prompt_caching();
                }
                tracing::info!("Bedrock completion model created successfully");

                // Create agent builder with system prompt and temperature
                let mut agent_builder = rig::agent::AgentBuilder::new(completion_model);
                agent_builder = agent_builder
                    .name(&build_context.agent.name)
                    .provider_name(llm_provider)
                    .model_name(&model_name)
                    .preamble(&system_prompt);

                if let Some(temp) = temperature {
                    agent_builder = agent_builder.temperature(*temp);
                }
                if let Some(max) = build_context.llm.max_tokens() {
                    agent_builder = agent_builder.max_tokens(max);
                }
                if let Some(params) = additional_params {
                    agent_builder = agent_builder.additional_params(params.clone());
                }

                let builder_state = BuilderState::new(&build_context.agent_labels(), agent_builder);
                let builder_state = if let Some(ref tools) = client_tools {
                    Self::add_passthrough_tools(builder_state, tools)
                } else {
                    builder_state
                };
                let builder_state = Self::add_all_tools(
                    builder_state,
                    build_context,
                    &mcp_manager,
                    &run,
                    additional_tools,
                )
                .await?;
                let agent = builder_state.build();

                ProviderAgent::Bedrock(agent)
            }
            LlmConfig::Gemini {
                api_key,
                model,
                base_url,
                temperature,
                additional_params,
                ..
            } => {
                tracing::info!("Initializing Gemini provider");
                tracing::debug!("  Model: {}", model);

                let mut client_builder =
                    rig::providers::gemini::Client::<reqwest::Client>::builder().api_key(api_key);

                if let Some(url) = base_url {
                    tracing::info!("  Using custom base URL: {}", url);
                    client_builder = client_builder.base_url(url);
                }

                let client = client_builder.build()?;
                tracing::info!("Gemini client initialized successfully");

                let completion_model = client.completion_model(model);

                let mut agent_builder = rig::agent::AgentBuilder::new(completion_model);
                agent_builder = agent_builder
                    .name(&build_context.agent.name)
                    .provider_name(llm_provider)
                    .model_name(&model_name)
                    .preamble(&system_prompt);

                if let Some(temp) = temperature {
                    agent_builder = agent_builder.temperature(*temp);
                }
                if let Some(params) = additional_params {
                    agent_builder = agent_builder.additional_params(params.clone());
                }

                let builder_state = BuilderState::new(&build_context.agent_labels(), agent_builder);
                let builder_state = if let Some(ref tools) = client_tools {
                    Self::add_passthrough_tools(builder_state, tools)
                } else {
                    builder_state
                };
                let builder_state = Self::add_all_tools(
                    builder_state,
                    build_context,
                    &mcp_manager,
                    &run,
                    additional_tools,
                )
                .await?;
                let agent = builder_state.build();

                ProviderAgent::Gemini(agent)
            }
            LlmConfig::Ollama {
                model,
                base_url,
                temperature,
                additional_params,
                ..
            } => {
                tracing::info!("Initializing Ollama provider");
                tracing::debug!("  Model: {}", model);

                let url = base_url.as_deref().unwrap_or("http://localhost:11434");
                tracing::info!("  Base URL: {}", url);

                let client = rig::providers::ollama::Client::builder()
                    .api_key(rig::client::Nothing)
                    .base_url(url)
                    .build()?;
                tracing::info!("Ollama client initialized successfully");

                let completion_model = client.completion_model(model);

                // Create agent builder with system prompt and temperature
                let mut agent_builder = rig::agent::AgentBuilder::new(completion_model);
                agent_builder = agent_builder
                    .name(&build_context.agent.name)
                    .provider_name(llm_provider)
                    .model_name(&model_name)
                    .preamble(&system_prompt);

                if let Some(temp) = temperature {
                    agent_builder = agent_builder.temperature(*temp);
                }

                if let Some(params) = additional_params {
                    agent_builder = agent_builder.additional_params(params.clone());
                }

                let builder_state = BuilderState::new(&build_context.agent_labels(), agent_builder);
                let builder_state = if let Some(ref tools) = client_tools {
                    Self::add_passthrough_tools(builder_state, tools)
                } else {
                    builder_state
                };
                let builder_state = Self::add_all_tools(
                    builder_state,
                    build_context,
                    &mcp_manager,
                    &run,
                    additional_tools,
                )
                .await?;
                let agent = builder_state.build();

                ProviderAgent::Ollama(agent)
            }
            LlmConfig::OpenRouter {
                api_key,
                model,
                base_url,
                temperature,
                additional_params,
                ..
            } => {
                tracing::info!("Initializing OpenRouter provider");
                tracing::debug!("  Model: {}", model);

                let mut client_builder =
                    rig::providers::openrouter::Client::<reqwest::Client>::builder()
                        .api_key(api_key);

                if let Some(url) = base_url {
                    tracing::info!("  Using custom base URL: {}", url);
                    client_builder = client_builder.base_url(url);
                }

                let client = client_builder.build()?;
                tracing::info!("OpenRouter client initialized successfully");

                let completion_model = client.completion_model(model);

                let mut agent_builder = rig::agent::AgentBuilder::new(completion_model);
                agent_builder = agent_builder
                    .name(&build_context.agent.name)
                    .provider_name(llm_provider)
                    .model_name(&model_name)
                    .preamble(&system_prompt);

                if let Some(temp) = temperature {
                    agent_builder = agent_builder.temperature(*temp);
                }
                if let Some(max) = build_context.llm.max_tokens() {
                    agent_builder = agent_builder.max_tokens(max);
                }
                if let Some(params) = additional_params {
                    agent_builder = agent_builder.additional_params(params.clone());
                }

                let builder_state = BuilderState::new(&build_context.agent_labels(), agent_builder);
                let builder_state = if let Some(ref tools) = client_tools {
                    Self::add_passthrough_tools(builder_state, tools)
                } else {
                    builder_state
                };
                let builder_state = Self::add_all_tools(
                    builder_state,
                    build_context,
                    &mcp_manager,
                    &run,
                    additional_tools,
                )
                .await?;
                let agent = builder_state.build();

                ProviderAgent::OpenRouter(agent)
            }
        };

        let client_tool_names = client_tools
            .as_ref()
            .map(|tools| tools.iter().map(|t| t.name.clone()).collect())
            .unwrap_or_default();

        Ok(PreparedAgent {
            inner: provider_agent,
            model: model_name,
            agent_labels: build_context.agent_labels(),
            max_depth,
            mcp_manager,
            fallback_tool_parsing,
            fallback_tool_names,
            fallback_mcp_filter,
            context_window: build_context.llm.context_window(),
            scratchpad_budget: agent_scratchpad_budget,
            client_tool_names,
            turn_nudge,
            hitl_gate,
            hitl_approval_tool,
            system_prompt,
            invocation_parameters: crate::logging::llm_invocation_parameters(&build_context.llm),
            skills: build_context.agent.skills.clone(),
            forwarded_headers: build_context.forwarded_headers.clone(),
            run,
            active: Mutex::new(Weak::new()),
        })
    }

    /// The request headers forwarded when this agent was prepared.
    pub fn forwarded_headers(&self) -> &ForwardedHeaders {
        &self.forwarded_headers
    }

    /// How this agent's LLM turns are labelled in the inference metrics.
    pub fn inference_labels(&self) -> crate::metrics::InferenceLabels {
        crate::metrics::InferenceLabels::new(
            &self.agent_labels,
            self.inner.provider_name(),
            &self.model,
        )
    }

    /// Record every LLM turn of `stream` in the inference metrics under this
    /// agent's labels and, when `usage` is the run's, count it there. See
    /// [`meter_turns`] for what a turn is and what its duration covers.
    pub(crate) fn meter_turn_usage(
        &self,
        stream: Pin<
            Box<dyn futures::stream::Stream<Item = Result<StreamItem, StreamError>> + Send>,
        >,
        usage: Option<crate::UsageState>,
        progress: Option<crate::streaming_request_hook::CallProgress>,
    ) -> Pin<Box<dyn futures::stream::Stream<Item = Result<StreamItem, StreamError>> + Send>> {
        meter_turns(self.inference_labels(), stream, usage, progress)
    }

    /// Begin the run `run_id` of this agent, for a request whose headers are
    /// `req_headers`.
    ///
    /// The run is a [`RunContext`] of its own, on a token of its own, with a
    /// fresh scratchpad budget and turn-limit counters starting from what
    /// `prepare` computed, and `skill_recorder` recording its skill-tool
    /// invocations; `start_run` binds it where the tools read.
    ///
    /// Refused while another run is alive (see `start_run`), and refused when
    /// the request forwards a different value for a header this agent was
    /// prepared with: the MCP connections were opened with the preparing
    /// request's credentials, so serving this request would run its tool
    /// calls as someone else. Prepare an agent for it instead.
    pub fn begin_run(
        self: &Arc<Self>,
        run_id: RunId,
        req_headers: Option<&HashMap<String, String>>,
        skill_recorder: Option<Arc<SkillInvocationRecorder>>,
    ) -> Result<Agent, BeginRunError> {
        if let Some(header) = self.forwarded_headers.first_difference(req_headers) {
            return Err(BeginRunError::ForwardedHeaderDiffers {
                header: header.to_owned(),
            });
        }
        let (run, events) = RunContext::channel_for_agent(
            run_id,
            CancellationToken::new(),
            self.scratchpad_budget.as_ref().map(ContextBudget::fresh),
            self.turn_nudge.as_ref().map(|seed| seed.fresh()),
            skill_recorder,
        );
        Ok(self.start_run(run, Some(events))?)
    }

    /// Begin a run of this agent within `parent`, for an orchestration
    /// worker or coordinator: the same id, observer and cancellation as the
    /// run that owns the orchestration, with fresh tool state of its own and
    /// `skill_recorder` recording its skill-tool invocations. The parent's
    /// request already carries the forwarded headers this agent was prepared
    /// with, so there is nothing to check.
    pub fn begin_run_within(
        self: &Arc<Self>,
        parent: &Arc<RunContext>,
        skill_recorder: Option<Arc<SkillInvocationRecorder>>,
    ) -> Result<Agent, RunInProgress> {
        let run = RunContext::child(
            parent,
            self.scratchpad_budget.as_ref().map(ContextBudget::fresh),
            self.turn_nudge.as_ref().map(|seed| seed.fresh()),
            skill_recorder,
        );
        self.start_run(run, None)
    }

    /// Bind `run` where the tools read it and lease the agent to it.
    ///
    /// Rig spawns the agent's tool server once, so every tool call arrives on
    /// one long-lived task with no way to tell two runs apart; the slot holds
    /// one run and this refuses a second while the first is alive. Alive means
    /// the lease has a holder: the `Agent`, or a stream it produced that
    /// `Agent::hold_run` gave a handle. The slots keep the last run bound
    /// after that, which is harmless — nothing calls a tool of a run that
    /// has ended — and the next run replaces it.
    fn start_run(
        self: &Arc<Self>,
        run: Arc<RunContext>,
        events: Option<mpsc::Receiver<AgentEvent>>,
    ) -> Result<Agent, RunInProgress> {
        let lease = {
            let mut active = self.active.lock().unwrap_or_else(PoisonError::into_inner);
            if let Some(alive) = active.upgrade() {
                return Err(RunInProgress {
                    active: alive.run().id(),
                });
            }
            let lease = Arc::new(RunLease::new(Arc::clone(&run)));
            *active = Arc::downgrade(&lease);
            lease
        };
        self.run.bind(Arc::clone(&run));
        if let Some(gate) = &self.hitl_gate {
            gate.bind_run(Arc::clone(&run));
        }
        if let Some(tool) = &self.hitl_approval_tool {
            tool.bind_run(run);
        }
        Ok(Agent {
            prepared: Arc::clone(self),
            lease,
            events: Mutex::new(events),
            stream_claim: crate::streaming::StreamClaim::default(),
            run_calls: None,
        })
    }

    /// Register passthrough tools so the LLM can request them, but execution
    /// is deferred to the client.
    ///
    /// Each tool is wrapped in a `PassthroughTool` that returns
    /// `PASSTHROUGH_MARKER` from `call()`; the streaming layer detects the
    /// marker, suppresses the result, and emits `finish_reason: "tool_calls"`.
    fn add_passthrough_tools<M>(
        builder_state: BuilderState<M>,
        client_tools: &[ClientTool],
    ) -> BuilderState<M>
    where
        M: rig::completion::CompletionModel + Send + Sync,
    {
        let mut state = builder_state;
        for tool in client_tools {
            tracing::info!("  Adding passthrough tool: {}", tool.name);
            let passthrough = PassthroughTool::new(
                tool.name.clone(),
                tool.description.clone(),
                tool.parameters.clone(),
            );
            state = state.add_unmetered_tool(passthrough);
        }
        state
    }

    /// Add all tools to a builder state (shared across all providers)
    ///
    /// When `build_context.tool_wrapper` is set, MCP tools are wrapped with the provided
    /// wrapper. The `build_context.tool_context_factory` is used to create context for each
    /// wrapped tool call.
    pub(crate) async fn add_all_tools<M>(
        mut builder_state: BuilderState<M>,
        build_context: &AgentBuildContext,
        mcp_manager: &Option<Arc<McpManager>>,
        run: &Arc<BoundRun>,
        additional_tools: Vec<RunTool>,
    ) -> Result<BuilderState<M>, Box<dyn std::error::Error + Send + Sync>>
    where
        M: rig::completion::CompletionModel + Send + Sync,
    {
        let tool_stack = build_context.tool_middleware_stack();
        if let Some(stack) = &tool_stack {
            tracing::info!(
                "Tool middleware configured ({} layers)",
                stack.layers().len()
            );
        }
        // `(namespace, name)` of each tool registered behind the HITL config
        // gate: MCP tools behind the middleware stack, and native tools
        // behind the gate layer alone.
        let mut wrapped_tools: Vec<(Option<String>, String)> = Vec::new();
        let effective_filter = build_context
            .mcp_filter
            .as_ref()
            .or(build_context.agent.mcp_filter.as_ref());
        if let Some(patterns) = effective_filter {
            tracing::info!("MCP filter: {} pattern(s): {:?}", patterns.len(), patterns);
        }

        // Register MCP tools in one pass across all transports, walked in
        // sorted server-id order. Tools register under their bare name, so the
        // first server to claim a name wins and later claims are refused —
        // unsorted, that winner would vary between processes.
        if let Some(mcp_manager) = mcp_manager.as_deref() {
            // Each transport tag is bound in the same expression that names its
            // maps, so a tag cannot drift from the client it describes. A
            // mistag would bypass the stdio fail-closed approver check.
            let mut servers: Vec<(
                &String,
                &crate::mcp::McpClient,
                &Vec<crate::mcp::AuraTool>,
                &str,
                crate::approver_headers::McpTransportKind,
            )> = Vec::new();
            for (name, client) in &mcp_manager.streamable_clients {
                if let Some(tools) = mcp_manager.streamable_tools.get(name) {
                    servers.push((
                        name,
                        client,
                        tools,
                        "HTTP streamable",
                        crate::approver_headers::McpTransportKind::StreamableHttp,
                    ));
                }
            }
            for (name, client) in &mcp_manager.sse_clients {
                if let Some(tools) = mcp_manager.sse_tools.get(name) {
                    servers.push((
                        name,
                        client,
                        tools,
                        "SSE",
                        crate::approver_headers::McpTransportKind::Sse,
                    ));
                }
            }
            for (name, client) in &mcp_manager.stdio_clients {
                if let Some(tools) = mcp_manager.stdio_tools.get(name) {
                    servers.push((
                        name,
                        client,
                        tools,
                        "STDIO",
                        crate::approver_headers::McpTransportKind::Stdio,
                    ));
                }
            }
            // Server id alone decides the order — transport does not enter
            // into it, so the rule states as "lowest server id wins".
            servers.sort_by_key(|(server_id, ..)| *server_id);

            let mut claimed: std::collections::HashMap<String, &str> =
                std::collections::HashMap::new();
            let native: std::collections::HashSet<String> =
                additional_tools.iter().map(|run| run.tool.name()).collect();
            for (server_name, client, server_tools, label, transport_kind) in servers {
                let filtered_tools: Vec<_> = server_tools
                    .iter()
                    .filter(|t| build_context.tool_matches_filter(t))
                    .collect();
                log_filtered_tools(
                    "",
                    label,
                    server_name,
                    filtered_tools.len(),
                    server_tools.len(),
                );

                let client_arc = Arc::new(client.clone());
                for mcp_tool in filtered_tools {
                    let tool_name = mcp_tool.name().as_str();
                    if native.contains(tool_name) {
                        tracing::warn!(
                            "MCP tool '{}' from server '{}' is shadowed by a native tool of the \
                             same name and will not be registered",
                            tool_name,
                            server_name,
                        );
                        continue;
                    }
                    if let Some(winner) = claimed.get(tool_name) {
                        tracing::warn!(
                            "MCP tool '{}' from server '{}' is shadowed by the same name from \
                             '{}' and will not be registered; scope the agent with \
                             [agent].mcp_filter to pick one",
                            tool_name,
                            server_name,
                            winner,
                        );
                        continue;
                    }
                    claimed.insert(tool_name.to_owned(), server_name);

                    tracing::info!("  Adding dynamic {} tool: {}", label, tool_name);

                    let tool_adaptor = crate::mcp::McpToolAdaptor::new(
                        &build_context.agent_labels(),
                        mcp_tool.clone(),
                        Arc::clone(&client_arc),
                        transport_kind,
                    );

                    if tool_stack.is_some() {
                        wrapped_tools
                            .push((Some(mcp_tool.namespace().to_string()), tool_name.to_owned()));
                    }

                    // Wrap with tool_wrapper if configured
                    builder_state = Self::add_mcp_tool(
                        builder_state,
                        tool_adaptor,
                        mcp_tool.namespace().clone(),
                        build_context,
                    );
                }
            }
        }

        // Add filesystem tools if configured
        if let Some(tools_config) = &build_context.tools
            && tools_config.filesystem
        {
            tracing::info!("Adding filesystem tools");
            let fs_tool = FilesystemTool::new()
                .with_write_access(false)
                .with_max_file_size(1_048_576);

            builder_state = builder_state.add_tool(ReadFileTool(fs_tool.clone()));
            builder_state = builder_state.add_tool(ListDirTool(fs_tool));
        }

        // Add vector store tools if configured
        if !build_context.vector_stores.is_empty() {
            tracing::info!(
                "Adding {} vector store tool(s)",
                build_context.vector_stores.len()
            );

            for vector_store_config in &build_context.vector_stores {
                tracing::info!("  Configuring vector store: {}", vector_store_config.name);

                let vector_store_manager =
                    Arc::new(VectorStoreManager::from_config(vector_store_config).await?);

                let vector_search_tool = DynamicVectorSearchTool::new(
                    vector_store_manager.clone(),
                    vector_store_config.name.clone(),
                );

                tracing::info!(
                    "  Created dynamic tool 'vector_search_{}'",
                    vector_store_config.name
                );

                builder_state = builder_state.add_tool(vector_search_tool);

                tracing::info!(
                    "  Vector store '{}' configured with search tool",
                    vector_store_config.name
                );
            }

            tracing::info!("All vector stores configured successfully");
        }

        if let Some(ref scratchpad) = build_context.scratchpad_tools_config {
            use crate::scratchpad::{
                GetInTool, GrepTool, HeadTool, ItemSchemaTool, IterateOverTool, ReadTool,
                SchemaTool, SliceTool,
            };
            use crate::turn_nudge::NudgedTool;
            tracing::info!(
                "Adding scratchpad tools (head, slice, grep, schema, item_schema, get_in, iterate_over, read)"
            );
            let s = &scratchpad.storage;
            let r = &scratchpad.run;
            builder_state = builder_state
                .add_tool(NudgedTool::new(
                    HeadTool::new(s.clone(), r.clone()),
                    r.clone(),
                ))
                .add_tool(NudgedTool::new(
                    SliceTool::new(s.clone(), r.clone()),
                    r.clone(),
                ))
                .add_tool(NudgedTool::new(
                    GrepTool::new(s.clone(), r.clone()),
                    r.clone(),
                ))
                .add_tool(NudgedTool::new(
                    SchemaTool::new(s.clone(), r.clone()),
                    r.clone(),
                ))
                .add_tool(NudgedTool::new(
                    ItemSchemaTool::new(s.clone(), r.clone()),
                    r.clone(),
                ))
                .add_tool(NudgedTool::new(
                    GetInTool::new(s.clone(), r.clone()),
                    r.clone(),
                ))
                .add_tool(NudgedTool::new(
                    IterateOverTool::new(s.clone(), r.clone()),
                    r.clone(),
                ))
                .add_tool(NudgedTool::new(
                    ReadTool::new(s.clone(), r.clone()),
                    r.clone(),
                ));
        }

        // Add read_artifact tool when orchestration persistence is available.
        // When the scratchpad is active, hand it the budget + storage so a
        // large artifact is returned as an in-place pointer (explored with the
        // scratchpad read tools).
        if let Some(ref persistence) = build_context.orchestration_persistence {
            let mut read_artifact =
                crate::orchestration::ReadArtifactTool::new(persistence.clone());
            if let Some(ref scratchpad) = build_context.scratchpad_tools_config {
                let read_root = scratchpad.storage.read_root().to_path_buf();
                let run_path = persistence.lock().await.run_path().to_path_buf();
                if !run_path.starts_with(&read_root) {
                    tracing::warn!(
                        "read_artifact scratchpad read_root {} does not cover the artifacts \
                         directory under {}; large artifacts will be refused instead of \
                         explorable in place",
                        read_root.display(),
                        run_path.display(),
                    );
                }
                read_artifact = read_artifact
                    .with_scratchpad(scratchpad.run.clone(), scratchpad.storage.clone());
            } else if build_context.llm.context_window().is_some() {
                // Without a scratchpad the run's budget still bounds what the
                // tool inlines; `create_worker` builds that budget from the
                // context window.
                read_artifact = read_artifact.with_budget(Arc::clone(run));
            } else {
                tracing::warn!(
                    "Agent {}: [agent.llm].context_window is unset, so read_artifact returns \
                     artifacts over {} bytes as a preview of their start; set context_window \
                     to the model's window so artifacts that fit come back whole",
                    build_context.agent.name,
                    crate::orchestration::tools::PREVIEW_BYTES,
                );
            }
            builder_state = builder_state.add_tool(read_artifact);
        }

        // Add submit_result tool when orchestration submit decision is available
        if let Some(ref decision) = build_context.orchestration_submit_result {
            let submit_tool = crate::orchestration::SubmitResultTool::new(decision.clone());
            builder_state = builder_state.add_tool(submit_tool);
        }

        // Native run tools get the HITL gate layer alone, so the MCP-only
        // layers (scratchpad, persistence) never change what they return. A
        // namespace-scoped pattern matches only a tool that carries a
        // namespace.
        let additional_tools: Vec<Box<dyn rig::tool::ToolDyn>> = match &build_context
            .hitl_gate_layer
        {
            Some(gate) if !additional_tools.is_empty() => {
                let stack = crate::tool_middleware::MiddlewareStack::new(vec![Arc::clone(gate)]);
                additional_tools
                    .into_iter()
                    .map(|RunTool { tool, namespace }| {
                        wrapped_tools.push((namespace.clone(), tool.name()));
                        let context = namespaced_context_factory(
                            build_context.tool_context_factory.clone(),
                            namespace,
                        );
                        Box::new(crate::tool_middleware::MiddlewareToolDyn::new(
                            tool,
                            stack.clone(),
                            context,
                        )) as Box<dyn rig::tool::ToolDyn>
                    })
                    .collect()
            }
            _ => additional_tools.into_iter().map(|run| run.tool).collect(),
        };

        // Attach the agent-callable request_approval tool when HITL pre-built one
        // for this build (orchestration workers set it in `create_worker`; the
        // single-agent path leaves it unset until that surface is wired).
        if let Some(ref approval_tool) = build_context.hitl_request_approval_tool {
            let approval_tool = approval_tool.clone().with_gated_tools(
                wrapped_tools
                    .iter()
                    .map(|(namespace, name)| (namespace.as_deref(), name.as_str())),
            );
            builder_state = builder_state.add_tool(approval_tool);
        }

        // Add additional custom tools (e.g., CLI local tools in standalone mode)
        if !additional_tools.is_empty() {
            tracing::info!("Adding {} additional custom tools", additional_tools.len());
            builder_state = builder_state.add_tools_dyn(additional_tools);
        }

        if let Some(toolset) = SkillToolset::new(&build_context.agent.skills, Some(Arc::clone(run)))
        {
            tracing::info!(
                "Adding skill tools (load_skill, read_skill_file) with {} skills",
                build_context.agent.skills.len(),
            );
            builder_state = builder_state
                .add_tool(toolset.load)
                .add_tool(toolset.read_file);
        }

        Ok(builder_state)
    }

    /// Helper to add an MCP tool, optionally wrapping with `build_context.tool_wrapper`.
    ///
    /// If `build_context.tool_wrapper` is set, the tool is wrapped and a context is
    /// created using `build_context.tool_context_factory` (or a default context),
    /// always stamped with `namespace` so wrapper-layer consumers (HITL
    /// approval requests, in particular) can attribute the call to its MCP
    /// server without it ever touching the tool's model-facing name.
    fn add_mcp_tool<M, T>(
        builder_state: BuilderState<M>,
        tool: T,
        namespace: crate::mcp::ToolNamespace,
        build_context: &AgentBuildContext,
    ) -> BuilderState<M>
    where
        M: rig::completion::CompletionModel + Send + Sync,
        T: rig::tool::Tool<Args = serde_json::Value, Output = String, Error = rig::tool::ToolError>
            + Send
            + Sync
            + Clone
            + 'static,
    {
        match build_context.tool_middleware_stack() {
            Some(stack) => {
                let tool_name = tool.name();
                let base_ctx_factory = build_context.tool_context_factory.clone();
                let wrapped = MiddlewareTool::new(tool, stack).with_context_factory(move |_| {
                    let mut ctx = base_ctx_factory
                        .as_ref()
                        .map(|f| f(&tool_name))
                        .unwrap_or_else(|| ToolCallContext::new(&tool_name));
                    ctx.tool_namespace = Some(namespace.to_string());
                    ctx
                });
                builder_state.add_tool(wrapped)
            }
            None => {
                // No wrapping: nothing consults a ToolCallContext for this
                // tool, so there's nowhere for the namespace to matter.
                builder_state.add_tool(tool)
            }
        }
    }

    /// Conditionally wrap stream for Ollama text-to-tool parsing.
    ///
    /// When `fallback_tool_parsing` is enabled (Ollama config), this wraps the stream
    /// with a `FallbackToolExecutor` that:
    /// 1. Buffers streamed text content
    /// 2. On stream end, parses text for tool call patterns (JSON, XML, etc.)
    /// 3. Executes detected tools via MCP and injects results into the stream
    ///
    /// This handles Ollama models (e.g., qwen3-coder) that output tool calls as text
    /// instead of using native tool_call structures.
    ///
    /// `stream_id` is the id of the stream being wrapped, when it has one. The
    /// executor announces its calls to the run only from the run's own stream.
    /// `tool_calls` is the usage state the run's tool calls are counted in,
    /// as the hook counts a native call there.
    fn maybe_wrap_with_fallback(
        &self,
        stream: Pin<
            Box<dyn futures::stream::Stream<Item = Result<StreamItem, StreamError>> + Send>,
        >,
        stream_id: Option<&str>,
        tool_calls: Option<crate::UsageState>,
    ) -> Pin<Box<dyn futures::stream::Stream<Item = Result<StreamItem, StreamError>> + Send>> {
        // Early return if fallback not enabled or no tools available
        if !self.fallback_tool_parsing || self.fallback_tool_names.is_empty() {
            return stream;
        }

        // Wrap stream with fallback executor (requires MCP manager for tool execution)
        if let Some(mcp_manager) = self.mcp_manager.clone() {
            let executor = crate::fallback_tool_stream::FallbackToolExecutor::new(
                mcp_manager,
                self.fallback_tool_names.clone(),
                self.fallback_mcp_filter.clone(),
                self.agent_labels.clone(),
            );
            let executor = match stream_id {
                Some(stream_id) => executor.for_stream(stream_id),
                None => executor,
            };
            let executor = match tool_calls {
                Some(usage) => executor.counting_calls_in(usage),
                None => executor,
            };
            return executor.wrap_stream(Box::pin(stream));
        }

        stream
    }

    /// Get provider information
    pub fn get_provider_info(&self) -> (&str, &str) {
        (self.inner.provider_name(), &self.model)
    }

    /// Cancel all in-flight MCP tool requests for an HTTP request.
    ///
    /// This sends `notifications/cancelled` to all MCP servers that have
    /// in-flight requests, allowing them to abort long-running operations.
    /// Call this when a client disconnects or request times out.
    ///
    /// # Arguments
    /// * `http_request_id` - The HTTP request ID whose MCP calls should be cancelled
    /// * `reason` - Reason for cancellation (e.g., "client disconnected", "timeout")
    ///
    /// # Returns
    /// Total number of cancellation notifications sent
    pub async fn cancel_mcp_requests(&self, http_request_id: &str, reason: &str) -> usize {
        if let Some(mcp_manager) = &self.mcp_manager {
            mcp_manager
                .cancel_all_for_request(http_request_id, reason)
                .await
        } else {
            0
        }
    }

    /// Cancel all in-flight MCP requests and forcefully close connections.
    ///
    /// This sends `notifications/cancelled` to all MCP servers and then
    /// terminates the connections. Use this when the server ignores
    /// cancellation requests and keeps sending progress notifications.
    ///
    /// # Warning
    /// After calling this, all MCP clients become unusable. The next request
    /// will need to reinitialize them.
    ///
    /// # Arguments
    /// * `http_request_id` - The HTTP request ID whose MCP calls should be cancelled
    /// * `reason` - Reason for cancellation
    ///
    /// # Returns
    /// Total number of cancellation notifications sent
    pub async fn cancel_and_close_mcp(&self, http_request_id: &str, reason: &str) -> usize {
        if let Some(mcp_manager) = &self.mcp_manager {
            mcp_manager
                .cancel_and_close_all(http_request_id, reason)
                .await
        } else {
            0
        }
    }

    /// Get all available tool names from MCP servers.
    ///
    /// Returns a list of tool names that can be used for fallback tool execution.
    pub fn get_available_tool_names(&self) -> Vec<String> {
        self.mcp_manager
            .as_ref()
            .map(|m| m.get_available_tool_names())
            .unwrap_or_default()
    }

    /// Get reference to the MCP manager (if configured).
    pub fn mcp_manager(&self) -> Option<&McpManager> {
        self.mcp_manager.as_deref()
    }

    /// The configured context window size in tokens.
    pub fn context_window(&self) -> Option<u64> {
        self.context_window
    }

    /// The assembled system prompt sent to the provider.
    pub fn system_prompt(&self) -> &str {
        &self.system_prompt
    }

    /// MCP tool schemas serialized for the `llm.tools.{i}.tool.json_schema`
    /// span attributes. Empty when no MCP manager is configured.
    pub fn otel_llm_tools(&self) -> Vec<String> {
        self.mcp_manager
            .as_ref()
            .map(|m| m.tool_schemas_json(None))
            .unwrap_or_default()
    }

    /// `llm.invocation_parameters` JSON for OTel spans.
    pub fn otel_invocation_parameters(&self) -> Option<&str> {
        self.invocation_parameters.as_deref()
    }
}

/// `base` unchanged when there is no namespace. Otherwise every context it
/// makes carries `namespace`, the default one made when `base` is `None`
/// included.
fn namespaced_context_factory(
    base: Option<crate::config::ToolContextFactory>,
    namespace: Option<String>,
) -> Option<crate::config::ToolContextFactory> {
    let Some(namespace) = namespace else {
        return base;
    };
    Some(Arc::new(move |tool_name: &str| {
        let mut context = base
            .as_ref()
            .map_or_else(|| ToolCallContext::new(tool_name), |make| make(tool_name));
        context.tool_namespace = Some(namespace.clone());
        context
    }))
}

impl Agent {
    /// The turn depth the run is prepared with.
    #[cfg(test)]
    pub(crate) fn max_depth(&self) -> usize {
        self.prepared.max_depth
    }

    /// Prepare an agent from configuration and begin its single run.
    ///
    /// The run is for the request `build_context` was resolved for: its id is
    /// `build_context.run_id` (a fresh one when unset), its headers are the ones
    /// `build_context.forwarded_headers` recorded, and `build_context.skill_recorder`
    /// records its skill-tool invocations. See [`PreparedAgent::prepare`] for
    /// `additional_tools` and `client_tools`; callers that want to reuse the
    /// prepared half across turns call that and [`PreparedAgent::begin_run`]
    /// themselves.
    pub async fn new(
        build_context: &AgentBuildContext,
        additional_tools: Vec<RunTool>,
        client_tools: Option<Vec<ClientTool>>,
    ) -> Result<Self, Box<dyn std::error::Error + Send + Sync>> {
        let prepared =
            Arc::new(PreparedAgent::prepare(build_context, additional_tools, client_tools).await?);
        let req_headers = build_context.forwarded_headers.as_request();
        Ok(prepared.begin_run(
            build_context.run_id.unwrap_or_else(RunId::mint),
            Some(&req_headers),
            build_context.skill_recorder.clone(),
        )?)
    }

    /// The run.
    pub fn run(&self) -> &Arc<RunContext> {
        self.lease.run()
    }

    /// This run's scratchpad budget, when scratchpad is wired up.
    pub fn scratchpad_budget(&self) -> Option<&ContextBudget> {
        self.lease.run().scratchpad_budget()
    }

    /// Process a query with the agent (no chat history).
    ///
    /// Uses the streaming pipeline internally and collects the result.
    #[tracing::instrument(name = "agent.prompt", skip(self), fields(model = %self.prepared.model))]
    pub async fn prompt(
        &self,
        query: &str,
    ) -> Result<crate::provider_agent::CompletionResponse, Box<dyn std::error::Error + Send + Sync>>
    {
        let span = tracing::Span::current();
        record_input_attributes(
            &span,
            self.prepared.inner.provider_name(),
            &self.prepared.model,
            query,
            &self.prepared.system_prompt,
        );
        self.record_llm_call_attributes(&span);

        let stream = self.stream_prompt(query).await;
        let result = self.collect_stream_response(stream).await;
        record_completion_result(&span, &result);
        result
    }

    /// Process a chat query with conversation history.
    ///
    /// Uses the streaming pipeline internally and collects the result.
    #[tracing::instrument(name = "agent.chat", skip(self, chat_history), fields(model = %self.prepared.model, history_len = chat_history.len()))]
    pub async fn chat(
        &self,
        query: &str,
        chat_history: Vec<rig::completion::Message>,
    ) -> Result<crate::provider_agent::CompletionResponse, Box<dyn std::error::Error + Send + Sync>>
    {
        let span = tracing::Span::current();
        record_input_attributes(
            &span,
            self.prepared.inner.provider_name(),
            &self.prepared.model,
            query,
            &self.prepared.system_prompt,
        );
        self.record_llm_call_attributes(&span);

        let stream = self.stream_chat(query, chat_history).await;
        let result = self.collect_stream_response(stream).await;
        record_completion_result(&span, &result);
        result
    }

    /// Record invocation parameters and the advertised tool schemas on a span.
    fn record_llm_call_attributes(&self, span: &tracing::Span) {
        if let Some(params) = &self.prepared.invocation_parameters {
            crate::logging::set_llm_invocation_parameters(span, params);
        }
        let tools = self.prepared.otel_llm_tools();
        if !tools.is_empty() {
            crate::logging::set_llm_tools(span, &tools);
        }
    }

    /// Internal: Collect a stream into a CompletionResponse.
    ///
    /// Consumes stream items, accumulating text content until a `Final` or `FinalMarker`
    /// is received. The `Final` variant provides authoritative content and usage stats;
    /// accumulated text serves as fallback when only `FinalMarker` is received.
    async fn collect_stream_response(
        &self,
        mut stream: Pin<
            Box<dyn futures::stream::Stream<Item = Result<StreamItem, StreamError>> + Send>,
        >,
    ) -> Result<CompletionResponse, Box<dyn std::error::Error + Send + Sync>> {
        // Accumulate text as fallback; Final variant provides authoritative response
        let mut content = String::new();
        let mut usage = Usage {
            input_tokens: 0,
            output_tokens: 0,
            total_tokens: 0,
        };

        while let Some(item) = stream.next().await {
            match item {
                Ok(StreamItem::StreamAssistantItem(StreamedAssistantContent::Text(text))) => {
                    content.push_str(&text);
                }
                Ok(StreamItem::Final(response)) => {
                    content = response.content;
                    usage = response.usage;
                    break;
                }
                Ok(StreamItem::FinalMarker) | Ok(StreamItem::TurnUsage(..)) => {
                    // Per-turn marker — not end-of-stream. Continue collecting.
                }
                Ok(_) => {
                    // Tool calls, deltas, reasoning - handled by fallback executor
                }
                Err(e) => {
                    return Err(e);
                }
            }
        }

        tracing::info!("Turn complete - response ready");
        Ok(CompletionResponse { content, usage })
    }

    /// Stream a query with the agent (no chat history) - returns true streaming response with multi-turn tool support
    pub async fn stream_prompt(
        &self,
        query: &str,
    ) -> Pin<Box<dyn futures::stream::Stream<Item = Result<StreamItem, StreamError>> + Send>> {
        let stream = self
            .prepared
            .inner
            .stream_prompt(query, self.prepared.max_depth)
            .await;
        self.hold_run(self.prepared.maybe_wrap_with_fallback(
            self.count_turns(self.meter_turn_usage(stream, self.run_calls.clone(), None)),
            None,
            None,
        ))
    }

    /// Count this agent's LLM calls in `usage`, the state of the run that
    /// owns an orchestration, rather than in the agent's own run's: a
    /// coordinator's and a worker's calls are then the run's
    /// `inference_calls`, each counted by the meter that records it in the
    /// inference histogram, a failed or a cut call included.
    pub(crate) fn count_calls_in(&mut self, usage: crate::UsageState) {
        self.run_calls = Some(usage);
    }

    /// The usage state a stream's meter counts calls in: the one
    /// [`Self::count_calls_in`] named, otherwise `own`, the agent's own run's.
    fn calls_counted_in(&self, own: crate::UsageState) -> Option<crate::UsageState> {
        Some(self.run_calls.clone().unwrap_or(own))
    }

    /// Stream a chat query with conversation history - returns true streaming response with multi-turn tool support
    pub async fn stream_chat(
        &self,
        query: &str,
        chat_history: Vec<rig::completion::Message>,
    ) -> Pin<Box<dyn futures::stream::Stream<Item = Result<StreamItem, StreamError>> + Send>> {
        let stream = self
            .prepared
            .inner
            .stream_chat(query, chat_history, self.prepared.max_depth)
            .await;
        self.hold_run(self.prepared.maybe_wrap_with_fallback(
            self.count_turns(self.meter_turn_usage(stream, self.run_calls.clone(), None)),
            None,
            None,
        ))
    }

    /// Stream a chat with explicit max_depth override.
    ///
    /// Unlike `stream_chat()` which uses the prepared agent's `max_depth`,
    /// this allows callers to specify depth. Used by orchestration phases
    /// that need tighter bounds.
    #[tracing::instrument(name = "agent.stream_chat", skip(self, chat_history),
        fields(model = %self.prepared.model, history_len = chat_history.len(), max_depth))]
    pub async fn stream_chat_with_depth(
        &self,
        query: &str,
        chat_history: Vec<rig::completion::Message>,
        max_depth: usize,
    ) -> Pin<Box<dyn futures::stream::Stream<Item = Result<StreamItem, StreamError>> + Send>> {
        let stream = self
            .prepared
            .inner
            .stream_chat(query, chat_history, max_depth)
            .await;
        self.hold_run(self.prepared.maybe_wrap_with_fallback(
            self.count_turns(self.meter_turn_usage(stream, self.run_calls.clone(), None)),
            None,
            None,
        ))
    }

    /// Keep this run leased for as long as `stream` is alive, so a stream
    /// that outlives the `Agent` it came from keeps the prepared agent from
    /// beginning another run until the stream itself is dropped.
    fn hold_run(
        &self,
        stream: Pin<
            Box<dyn futures::stream::Stream<Item = Result<StreamItem, StreamError>> + Send>,
        >,
    ) -> Pin<Box<dyn futures::stream::Stream<Item = Result<StreamItem, StreamError>> + Send>> {
        let lease = Arc::clone(&self.lease);
        Box::pin(stream.map(move |item| {
            let _leased = &lease;
            item
        }))
    }

    /// Count completed turns into the turn-nudge state. Rig yields exactly
    /// one `StreamItem::TurnUsage` per turn, and a turn's tool calls execute
    /// before its `TurnUsage` arrives, so mid-turn the current turn is
    /// `turns_completed + 1`. No-op when nudging is disabled.
    ///
    /// The count restarts at every stream start: rig's depth limit is per
    /// stream, so a run that streams more than once (`prompt` then `chat`)
    /// is nudged against each stream's limit, not the run's total. The
    /// counters are still the run's own; `begin_run` is what keeps one run's
    /// count from ever reaching another.
    fn count_turns(
        &self,
        stream: Pin<
            Box<dyn futures::stream::Stream<Item = Result<StreamItem, StreamError>> + Send>,
        >,
    ) -> Pin<Box<dyn futures::stream::Stream<Item = Result<StreamItem, StreamError>> + Send>> {
        use futures::StreamExt;

        let Some(state) = self.lease.run().turn_nudge().cloned() else {
            return stream;
        };
        state.reset();
        Box::pin(stream.map(move |item| {
            if matches!(item, Ok(StreamItem::TurnUsage(..))) {
                state.record_turn_completed();
            }
            item
        }))
    }

    /// Append a final `StreamItem::ScratchpadUsage` if this agent has a
    /// scratchpad budget with non-zero activity. Mirrors the per-worker event
    /// the orchestrator emits after each task — the web server handler
    /// converts this into the `aura.scratchpad_usage` SSE event for the UI.
    fn append_scratchpad_usage(
        &self,
        stream: Pin<
            Box<dyn futures::stream::Stream<Item = Result<StreamItem, StreamError>> + Send>,
        >,
    ) -> Pin<Box<dyn futures::stream::Stream<Item = Result<StreamItem, StreamError>> + Send>> {
        let Some(budget) = self.scratchpad_budget().cloned() else {
            return stream;
        };
        let tail = futures::stream::once(async move {
            scratchpad_usage_event(&budget, aura_events::CONVERSATION_AGENT_ID)
        })
        .filter_map(|opt| async move { opt.map(Ok) });
        Box::pin(stream.chain(tail))
    }

    /// Stream a query with timeout and cancellation support.
    ///
    /// Returns the run: its stream, the token that cancels it, and its usage.
    ///
    /// # Arguments
    /// * `query` - The user query
    /// * `options` - How the run is bounded and cancelled
    /// * `request_id` - Unique request ID for MCP tool cancellation context
    ///
    /// # Cancellation
    /// The StreamingRequestHook checks for cancellation at key points during streaming:
    /// - Before each LLM completion call
    /// - On each text delta (periodic)
    /// - Before each tool call (sets active request context for MCP cancellation)
    /// - After each tool result (clears active request context, adds to pending_tool_ids)
    /// - After each streaming completion (captures usage, emits aura.tool_usage)
    ///
    /// To cancel externally (e.g., on client disconnect), cancel the run's token.
    pub async fn stream_prompt_with_timeout(
        &self,
        query: &str,
        options: crate::streaming::RunOptions,
        request_id: &str,
    ) -> crate::streaming::AgentRun {
        self.seed_scratchpad_request_input(query, &[]);
        let run = self
            .prepared
            .inner
            .stream_prompt_with_timeout(
                query,
                self.prepared.max_depth,
                options,
                request_id,
                self.scratchpad_budget().cloned(),
                self.prepared.client_tool_names.clone(),
            )
            .await;
        let usage = run.usage().clone();
        let progress = usage.call_progress();
        run.map_stream(|stream| {
            self.hold_run(
                self.append_scratchpad_usage(self.prepared.maybe_wrap_with_fallback(
                    self.count_turns(self.meter_turn_usage(
                        stream,
                        self.calls_counted_in(usage.clone()),
                        Some(progress),
                    )),
                    Some(request_id),
                    Some(usage),
                )),
            )
        })
    }

    /// Stream a chat query with timeout and cancellation support.
    ///
    /// # Arguments
    /// * `query` - The user query
    /// * `chat_history` - Previous conversation messages
    /// * `options` - How the run is bounded and cancelled
    /// * `request_id` - Unique request ID for MCP tool cancellation context
    ///
    ///
    /// # Cancellation
    /// See `stream_prompt_with_timeout` for cancellation details.
    pub async fn stream_chat_with_timeout(
        &self,
        query: &str,
        chat_history: Vec<rig::completion::Message>,
        options: crate::streaming::RunOptions,
        request_id: &str,
    ) -> crate::streaming::AgentRun {
        self.seed_scratchpad_request_input(query, &chat_history);
        let run = self
            .prepared
            .inner
            .stream_chat_with_timeout(
                query,
                chat_history,
                self.prepared.max_depth,
                options,
                request_id,
                self.scratchpad_budget().cloned(),
                self.prepared.client_tool_names.clone(),
            )
            .await;
        let usage = run.usage().clone();
        let progress = usage.call_progress();
        run.map_stream(|stream| {
            self.hold_run(
                self.append_scratchpad_usage(self.prepared.maybe_wrap_with_fallback(
                    self.count_turns(self.meter_turn_usage(
                        stream,
                        self.calls_counted_in(usage.clone()),
                        Some(progress),
                    )),
                    Some(request_id),
                    Some(usage),
                )),
            )
        })
    }

    /// Seed the scratchpad budget's running estimate with the user query +
    /// chat history at stream-start so early extraction budget checks see
    /// the request shape before turn-1 LLM-reported `input_tokens` arrives.
    /// No-op when scratchpad isn't wired up. History is counted by the
    /// content each message sends, since an over-count would refuse reads
    /// that fit until the first provider usage arrives.
    fn seed_scratchpad_request_input(
        &self,
        query: &str,
        chat_history: &[rig::completion::Message],
    ) {
        let Some(budget) = self.scratchpad_budget() else {
            return;
        };
        budget.record_usage(budget.request_input_tokens(query, chat_history));
    }
}

// ---------------------------------------------------------------------------
// OTel dual-path recording
// ---------------------------------------------------------------------------
//
// Non-streaming (prompt/chat):
//   The full LLM lifecycle completes inside `Agent::prompt`/`Agent::chat`,
//   so `record_input_attributes` and `record_completion_result` below own
//   the entire span: input attributes are set before the call, output
//   attributes are set after the call, all on the same span.
//
// Streaming (`Agent::stream_prompt` / `Agent::stream_chat`):
//   The stream is returned to the HTTP handler which sends it back as SSE.
//   The LLM output is not available until the stream is fully consumed
//   inside a `tokio::spawn` block, so these helpers are NOT used. Instead,
//   input/output attributes (including the system prompt, sourced from
//   `StreamingAgent::system_prompt()`) are recorded in the web server's
//   spawned task via `StreamOtelContext::record_input()` /
//   `StreamOtelContext::record_output()` on the `agent.stream` span (see
//   `aura-web-server/src/handlers.rs`).
//
// If you change attribute names here, update the streaming path too.
// Canonical attribute name constants live in `logging.rs`.
// ---------------------------------------------------------------------------

/// Record input attributes on the span via the OTel API directly.
///
/// Uses `OpenTelemetrySpanExt::set_attribute` to bypass the tracing
/// `Filtered::on_record` path which doesn't propagate to the OTel layer.
fn record_input_attributes(
    span: &tracing::Span,
    provider_name: &str,
    model: &str,
    query: &str,
    system_prompt: &str,
) {
    crate::logging::set_llm_identifiers(span, provider_name, model);
    crate::logging::set_input_attributes(span, query);
    crate::logging::set_system_prompt_attribute(span, system_prompt);
}

/// Record completion result fields (content, status) on the span via OTel API.
/// Token usage lives on the nested `agent.turn` spans (recorded by the Rig
/// fork), which Phoenix rolls up and prices.
fn record_completion_result(
    span: &tracing::Span,
    result: &Result<
        crate::provider_agent::CompletionResponse,
        Box<dyn std::error::Error + Send + Sync>,
    >,
) {
    match result {
        Ok(response) => {
            crate::logging::set_output_attributes(span, &response.content);
            crate::logging::set_span_ok(span);
        }
        Err(e) => {
            crate::logging::set_span_error(span, crate::logging::truncate_for_otel(&e.to_string()));
        }
    }
}

// Implement StreamingAgent trait for Agent
use crate::streaming::StreamingAgent;
use async_trait::async_trait;

#[async_trait]
impl StreamingAgent for Agent {
    fn get_provider_info(&self) -> (&str, &str) {
        self.prepared.get_provider_info()
    }

    fn run_id(&self) -> RunId {
        self.lease.run().id()
    }

    async fn stream(
        &self,
        query: &str,
        chat_history: Vec<rig::completion::Message>,
        options: crate::streaming::RunOptions,
        request_id: &str,
    ) -> crate::streaming::AgentRun {
        // The run began at `begin_run`, so its context is what this streams
        // under. Only this trait method claims the run's stream: the
        // orchestrator re-streams a coordinator through the inherent methods on
        // a transient retry.
        let run = Arc::clone(self.lease.run());
        if let Err(refused) = self.stream_claim.claim(run.id(), request_id) {
            return crate::streaming::AgentRun::refused(refused);
        }
        let run_id = run.id().to_string();
        // Set before the run starts, since its tools read attendance from
        // this context.
        run.attend(options.attendance());
        // The preamble is fixed when the agent is prepared, so the run's own
        // context goes before the prompt instead.
        let query = match options.run_prompt() {
            Some(run_prompt) => format!("{run_prompt}\n\n{query}"),
            None => query.to_owned(),
        };
        let query = query.as_str();

        // The run's token is what its work watches and what dropping the
        // handle cancels. A caller that handed in a token of its own gets the
        // run stopped when that token is, and its token left alone: the run's
        // predates the options, so the link is watched rather than built in.
        let (timeout, cancel) = options.into_parts();
        if let Some(parent) = cancel {
            let child = run.cancel_token().clone();
            tokio::spawn(async move {
                tokio::select! {
                    () = parent.cancelled() => child.cancel(),
                    () = child.cancelled() => {}
                }
            });
        }
        let options = crate::streaming::RunOptions::on_token(timeout, run.cancel_token().clone());

        // Rig runs tools on its own server task, so bind the run where a tool
        // call can still find it.
        if let Some(mcp_manager) = &self.prepared.mcp_manager {
            mcp_manager
                .bind_call(Arc::clone(&run), aura_events::EmittingAgent::single_agent())
                .await;
        }

        let started = if chat_history.is_empty() {
            self.stream_prompt_with_timeout(query, options, &run_id)
                .await
        } else {
            self.stream_chat_with_timeout(query, chat_history, options, &run_id)
                .await
        };

        let context = Arc::clone(&run);
        let started = started
            .map_stream(move |stream| Box::pin(crate::run_context::scope_stream(run, stream)))
            .within(context);
        // One observer per run: the first stream hands the receiver over,
        // a later stream of the same run has no second one to give.
        match self
            .events
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .take()
        {
            Some(events) => started.observed_by(events),
            None => started,
        }
    }

    async fn cancel_and_close_mcp(&self, request_id: &str, reason: &str) -> usize {
        self.prepared.cancel_and_close_mcp(request_id, reason).await
    }

    fn context_window(&self) -> Option<u64> {
        self.prepared.context_window
    }

    fn mcp_server_status(&self) -> Vec<aura_events::McpServerStatus> {
        self.prepared
            .mcp_manager
            .as_ref()
            .map(|m| m.server_status_snapshot())
            .unwrap_or_default()
    }

    fn skills(&self) -> &[aura_config::SkillConfig] {
        &self.prepared.skills
    }

    fn system_prompt(&self) -> Option<&str> {
        Some(&self.prepared.system_prompt)
    }
}

/// Build the appropriate streaming agent based on configuration.
///
/// Returns either an orchestrated multi-agent workflow or a standard single
/// agent, depending on `orchestration.enabled`. Both implement `StreamingAgent`.
///
/// `client_tools` is the request-supplied passthrough tool definitions.
/// **Client-side tools are only supported in single-agent mode** — when
/// `orchestration.enabled = true`, any supplied `client_tools` are dropped
/// with a warning. In single-agent mode, they are attached to the agent only
/// when `[agent].enable_client_tools = true` (filtered by `client_tool_filter`).
pub async fn build_streaming_agent(
    build_context: &crate::config::AgentBuildContext,
    client_tools: Option<Vec<ClientTool>>,
) -> Result<Arc<dyn StreamingAgent>, Box<dyn std::error::Error + Send + Sync>> {
    build_streaming_agent_with_tools(build_context, client_tools, no_run_tools()).await
}

/// A factory for the rig tools that exist for one run.
pub type RunToolFactory = Arc<dyn Fn() -> Vec<RunTool> + Send + Sync>;

pub struct RunTool {
    pub tool: Box<dyn rig::tool::ToolDyn>,
    /// The HITL namespace its calls carry.
    pub namespace: Option<String>,
}

impl RunTool {
    /// `tool` with no namespace, so only a bare `[hitl]` pattern matches it.
    pub fn new(tool: Box<dyn rig::tool::ToolDyn>) -> Self {
        Self {
            tool,
            namespace: None,
        }
    }

    #[must_use]
    pub fn with_namespace(mut self, namespace: impl Into<String>) -> Self {
        self.namespace = Some(namespace.into());
        self
    }
}

impl From<Box<dyn rig::tool::ToolDyn>> for RunTool {
    fn from(tool: Box<dyn rig::tool::ToolDyn>) -> Self {
        Self::new(tool)
    }
}

/// A factory that yields no tools.
pub fn no_run_tools() -> RunToolFactory {
    Arc::new(Vec::new)
}

/// [`build_streaming_agent`] plus `run_tools`, the rig tools the agent
/// executes itself that exist for this one run. A boxed tool cannot be
/// cloned, so they come from a factory: in single-agent mode it is called
/// once and its tools join the agent's; in orchestration mode it is called
/// once per worker and every worker gets its own instances, while the
/// coordinator, whose tool set is routing only, gets none.
pub async fn build_streaming_agent_with_tools(
    build_context: &crate::config::AgentBuildContext,
    client_tools: Option<Vec<ClientTool>>,
    run_tools: RunToolFactory,
) -> Result<Arc<dyn StreamingAgent>, Box<dyn std::error::Error + Send + Sync>> {
    use crate::orchestration::OrchestratorFactory;

    if build_context.orchestration_enabled() {
        tracing::info!("Building OrchestratorFactory (orchestration.enabled = true)");
        if client_tools.as_ref().is_some_and(|t| !t.is_empty()) {
            tracing::warn!(
                "Client-side tools were supplied but orchestration is enabled — \
                 client tools are only supported in single-agent configurations and \
                 will be ignored. Use a non-orchestrated agent config to enable them."
            );
        }
        let factory = OrchestratorFactory::new(build_context.clone()).with_run_tools(run_tools);
        Ok(Arc::new(factory))
    } else {
        // Standard single-agent mode: gate client tools on the agent's TOML opt-in
        // and apply its client_tool_filter.
        tracing::info!("Building Agent (orchestration.enabled = false)");
        if build_context.hitl.is_some() {
            tracing::info!(
                "Single-agent HITL gate active: tool calls matching configured \
                 globs will require approval via the configured route"
            );
        }
        let attached = if build_context.agent.enable_client_tools {
            client_tools.map(|tools| build_context.filter_client_tools(tools))
        } else {
            None
        };
        let agent = Agent::new(build_context, run_tools(), attached).await?;
        Ok(Arc::new(agent))
    }
}

/// Builder for constructing Rig agents from configuration
pub struct AgentBuilder {
    build_context: AgentBuildContext,
}

impl AgentBuilder {
    /// Create a new builder from configuration
    pub fn new(build_context: AgentBuildContext) -> Self {
        // Log the configuration for debugging
        tracing::info!("=== Agent Configuration ===");

        // Log provider and model based on enum variant
        match &build_context.llm {
            LlmConfig::OpenAI { model, .. } => {
                tracing::info!("LLM Provider: OpenAI");
                tracing::info!("LLM Model: {}", model);
            }
            LlmConfig::Anthropic { model, .. } => {
                tracing::info!("LLM Provider: Anthropic");
                tracing::info!("LLM Model: {}", model);
            }
            LlmConfig::Bedrock { model, region, .. } => {
                tracing::info!("LLM Provider: Bedrock");
                tracing::info!("LLM Model: {}", model);
                tracing::info!("AWS Region: {}", region);
            }
            LlmConfig::Gemini {
                model, base_url, ..
            } => {
                tracing::info!("LLM Provider: Gemini");
                tracing::info!("LLM Model: {}", model);
                if let Some(url) = base_url {
                    tracing::info!("Base URL: {}", url);
                }
            }
            LlmConfig::Ollama {
                model, base_url, ..
            } => {
                tracing::info!("LLM Provider: Ollama");
                tracing::info!("LLM Model: {}", model);
                if let Some(url) = base_url {
                    tracing::info!("Base URL: {}", url);
                }
            }
            LlmConfig::OpenRouter {
                model, base_url, ..
            } => {
                tracing::info!("LLM Provider: OpenRouter");
                tracing::info!("LLM Model: {}", model);
                if let Some(url) = base_url {
                    tracing::info!("Base URL: {}", url);
                }
            }
        }

        tracing::info!("Agent Name: {}", build_context.agent.name);

        if let Some(mcp_config) = &build_context.mcp {
            tracing::info!("=== MCP Servers Configuration ===");
            for (name, server) in &mcp_config.servers {
                match server {
                    McpServerConfig::Stdio {
                        cmd,
                        args,
                        env,
                        description,
                        ..
                    } => {
                        tracing::info!("MCP Server '{}' (STDIO):", name);
                        tracing::info!("  Command: {:?}", cmd);
                        tracing::info!("  Args: {:?}", args);
                        tracing::info!("  Env vars: {} defined", env.len());
                        if let Some(desc) = description {
                            tracing::info!("  Description: {}", desc);
                        }
                    }
                    McpServerConfig::HttpStreamable {
                        url,
                        headers,
                        description,
                        headers_from_request,
                        ..
                    } => {
                        tracing::info!("MCP Server '{}' (HTTP Streamable):", name);
                        tracing::info!("  URL: {}", url);
                        tracing::info!("  Headers: {} defined", headers.len());
                        if let Some(desc) = description {
                            tracing::info!("  Description: {}", desc);
                        }
                        tracing::info!(
                            "  Headers from requests: {} to forward",
                            headers_from_request.len()
                        );
                    }
                    McpServerConfig::Sse {
                        url,
                        headers,
                        description,
                        headers_from_request,
                        ..
                    } => {
                        tracing::info!("MCP Server '{}' (SSE):", name);
                        tracing::info!("  URL: {}", url);
                        tracing::info!("  Headers: {} defined", headers.len());
                        if let Some(desc) = description {
                            tracing::info!("  Description: {}", desc);
                        }
                        tracing::info!(
                            "  Headers from requests: {} to forward",
                            headers_from_request.len()
                        );
                    }
                }
            }
        } else {
            tracing::info!("No MCP servers configured");
        }

        if !build_context.vector_stores.is_empty() {
            tracing::info!("=== Vector Stores Configuration ===");
            for vector_store in &build_context.vector_stores {
                tracing::info!("Store: {}", vector_store.name);
                match &vector_store.store {
                    VectorStoreType::InMemory { embedding_model } => {
                        tracing::info!("  Type: in_memory");
                        tracing::info!("  Embedding Provider: {}", embedding_model.provider());
                        tracing::info!("  Embedding Model: {}", embedding_model.model());
                    }
                    VectorStoreType::Qdrant {
                        embedding_model,
                        url,
                        collection_name,
                    } => {
                        tracing::info!("  Type: qdrant");
                        tracing::info!("  URL: {}", url);
                        tracing::info!("  Collection: {}", collection_name);
                        tracing::info!("  Embedding Provider: {}", embedding_model.provider());
                        tracing::info!("  Embedding Model: {}", embedding_model.model());
                    }
                    VectorStoreType::BedrockKb {
                        knowledge_base_id,
                        region,
                        ..
                    } => {
                        tracing::info!("  Type: bedrock_kb");
                        tracing::info!("  Knowledge Base ID: {}", knowledge_base_id);
                        tracing::info!("  Region: {}", region);
                    }
                }
            }
        }

        if let Some(tools) = &build_context.tools {
            tracing::info!("=== Tools Configuration ===");
            tracing::info!("Filesystem tool enabled: {}", tools.filesystem);
            tracing::info!("Custom tools: {:?}", tools.custom_tools);
        }

        tracing::info!("=== Configuration Ready ===");

        Self { build_context }
    }

    /// Build an agent with all configured capabilities using Rig's DynClientBuilder
    pub async fn build_agent(&self) -> BuilderResult<Agent> {
        tracing::info!("=== Building Agent ===");

        let agent = Agent::new(&self.build_context, vec![], None)
            .await
            .map_err(|e| BuilderError::AgentError(e.to_string()))?;

        tracing::info!("Agent built successfully with full tool integration");

        Ok(agent)
    }
}

/// Prepared agents over a scripted model, for tests anywhere in the crate.
#[cfg(test)]
pub(crate) mod test_support {
    use super::*;
    use crate::scratchpad::TiktokenCounter;

    /// A prepared agent over `inner`, with `hitl_gate` as its HITL gate, a
    /// scratchpad budget, and a turn nudge that fires on the second turn, so
    /// a run has per-run state to own. Tests may change its fields before
    /// wrapping it in an `Arc`.
    pub(crate) fn prepared_agent(
        inner: ProviderAgent,
        forwarded_headers: ForwardedHeaders,
        hitl_gate: Option<Arc<crate::hitl::HitlApprovalWrapper>>,
    ) -> PreparedAgent {
        PreparedAgent {
            inner,
            model: "scripted".to_owned(),
            agent_labels: crate::metrics::AgentLabels::main("scripted"),
            max_depth: 1,
            mcp_manager: None,
            fallback_tool_parsing: false,
            fallback_tool_names: Vec::new(),
            fallback_mcp_filter: None,
            context_window: None,
            scratchpad_budget: Some(budget()),
            client_tool_names: HashSet::new(),
            turn_nudge: TurnNudgeState::new(true, None, 1),
            system_prompt: String::new(),
            invocation_parameters: None,
            skills: Vec::new(),
            forwarded_headers,
            hitl_gate,
            hitl_approval_tool: None,
            run: Arc::new(BoundRun::default()),
            active: Mutex::new(Weak::new()),
        }
    }

    /// [`prepared_agent`] in an `Arc`.
    pub(crate) fn prepared_over(
        inner: ProviderAgent,
        forwarded_headers: ForwardedHeaders,
        hitl_gate: Option<Arc<crate::hitl::HitlApprovalWrapper>>,
    ) -> Arc<PreparedAgent> {
        Arc::new(prepared_agent(inner, forwarded_headers, hitl_gate))
    }

    /// A scratchpad budget of 128k tokens with a fifth of it reserved.
    pub(crate) fn budget() -> scratchpad::ContextBudget {
        let counter = Arc::new(TiktokenCounter::default_counter());
        scratchpad::ContextBudget::new(
            &crate::metrics::AgentLabels::main("test"),
            128_000,
            0.20,
            0,
            counter,
        )
    }

    #[derive(Clone, Default)]
    pub(crate) struct CapturedLog(Arc<Mutex<Vec<u8>>>);

    impl CapturedLog {
        pub(crate) fn text(&self) -> String {
            String::from_utf8_lossy(&self.0.lock().unwrap()).into_owned()
        }
    }

    impl std::io::Write for CapturedLog {
        fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
            self.0.lock().unwrap().extend_from_slice(bytes);
            Ok(bytes.len())
        }

        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    /// Ends a [`capture_warnings`] capture when dropped.
    pub(crate) struct Capturing {
        _default: tracing::subscriber::DefaultGuard,
        _second: tracing::Dispatch,
    }

    /// Collects what this thread logs at warn and above until the guard
    /// drops. A current-thread test runtime polls its tasks on this thread.
    pub(crate) fn capture_warnings() -> (CapturedLog, Capturing) {
        let log = CapturedLog::default();
        let writer = log.clone();
        let default = tracing::subscriber::set_default(
            tracing_subscriber::fmt()
                .with_max_level(tracing::Level::WARN)
                .with_writer(move || writer.clone())
                .with_ansi(false)
                .finish(),
        );

        // With one dispatcher registered, tracing caches each callsite's
        // interest from the first thread to reach it, which may have no
        // subscriber. A second dispatcher makes every callsite consult this
        // thread's.
        let second = tracing::Dispatch::new(tracing::subscriber::NoSubscriber::default());
        (
            log,
            Capturing {
                _default: default,
                _second: second,
            },
        )
    }
}

#[cfg(test)]
mod tests {
    use super::test_support::budget;
    use super::*;

    /// Tool composition is where each MCP adaptor learns which transport it fronts. Both the single-agent path and the orchestration worker path reach it through `add_all_tools`, so what that function tags decides whether a gated call can deliver approver identity or must refuse.
    mod transport_tagging {
        use std::collections::HashMap;

        use rig::completion::{CompletionError, CompletionRequest, CompletionResponse};
        use serde_json::json;

        use super::*;
        use crate::approver_headers::tests::captured_overrides;
        use crate::mcp::McpClient;
        use crate::mcp::McpManager;
        use crate::mcp::client::tests::RecordingMcpServer;
        use crate::tool_wrapper::{PreCallOutcome, ToolCallContext, ToolWrapper};

        /// A completion model that exists only to satisfy the builder's type
        /// parameter. Composition never prompts it.
        #[derive(Clone)]
        pub(super) struct UnpromptedModel;

        impl rig::completion::CompletionModel for UnpromptedModel {
            type Response = ();
            type StreamingResponse = ();
            type Client = ();

            fn make(_client: &Self::Client, _model: impl Into<String>) -> Self {
                Self
            }

            async fn completion(
                &self,
                _request: CompletionRequest,
            ) -> Result<CompletionResponse<Self::Response>, CompletionError> {
                unreachable!("tool composition never prompts the model")
            }

            async fn stream(
                &self,
                _request: CompletionRequest,
            ) -> Result<
                rig::streaming::StreamingCompletionResponse<Self::StreamingResponse>,
                CompletionError,
            > {
                unreachable!("tool composition never prompts the model")
            }
        }

        /// Stands in for the HITL gate: every call it wraps arrives carrying
        /// approver identity, which is what makes the transport tag decide the
        /// outcome.
        struct AlwaysOverrides;

        #[async_trait]
        impl ToolWrapper for AlwaysOverrides {
            async fn pre_call(
                &self,
                _args: &serde_json::Value,
                _ctx: &ToolCallContext,
            ) -> Result<PreCallOutcome, rig::tool::ToolError> {
                Ok(PreCallOutcome::Proceed {
                    overrides: Some(captured_overrides("x-forwarded-user", "alice")),
                })
            }
        }

        pub(super) fn declared_tool(name: &str, namespace: &str) -> crate::mcp::AuraTool {
            let tool = rmcp::model::Tool::new(
                name.to_owned(),
                "test tool".to_owned(),
                Arc::new(serde_json::Map::new()),
            );
            crate::mcp::AuraTool::new(tool, namespace)
        }

        /// A manager offering the same tool name on each of the three transports, all backed by `server`, so the tag composition distinguishes them downstream.
        async fn manager_serving_all_transports(server: &RecordingMcpServer) -> McpManager {
            let connect = async |namespace: &str| {
                McpClient::new(
                    server.url.clone(),
                    namespace.into(),
                    &HashMap::new(),
                    "test/0",
                )
                .await
                .expect("the loopback server completes the handshake")
            };
            McpManager {
                per_request_servers: Default::default(),
                server_info: HashMap::new(),
                streamable_clients: HashMap::from([("http".to_owned(), connect("http").await)]),
                streamable_tools: HashMap::from([(
                    "http".to_owned(),
                    vec![declared_tool("http_tool", "http")],
                )]),
                sse_clients: HashMap::from([("sse".to_owned(), connect("sse").await)]),
                sse_tools: HashMap::from([(
                    "sse".to_owned(),
                    vec![declared_tool("sse_tool", "sse")],
                )]),
                stdio_clients: HashMap::from([("stdio".to_owned(), connect("stdio").await)]),
                stdio_tools: HashMap::from([(
                    "stdio".to_owned(),
                    vec![declared_tool("stdio_tool", "stdio")],
                )]),
                sanitize_schemas: false,
                user_agent: crate::config::McpUserAgent::new("test/0").unwrap(),
            }
        }

        /// Compose an agent the way a request does — gate wrapper included —
        /// over a manager whose tools span all three transports.
        async fn compose_agent(server: &RecordingMcpServer) -> rig::agent::Agent<UnpromptedModel> {
            let build_context = AgentBuildContext {
                tool_wrapper: Some(Arc::new(AlwaysOverrides)),
                ..Default::default()
            };
            let manager = Some(Arc::new(manager_serving_all_transports(server).await));
            let state = BuilderState::new(
                &crate::metrics::AgentLabels::main("test"),
                rig::agent::AgentBuilder::new(UnpromptedModel),
            );
            PreparedAgent::add_all_tools(
                state,
                &build_context,
                &manager,
                &Arc::default(),
                Vec::new(),
            )
            .await
            .expect("composition succeeds")
            .build()
        }

        /// The stdio branch must tag its adaptors `Stdio`, or a gated stdio
        /// call would silently run under the requester's cached identity.
        #[tokio::test]
        async fn stdio_tools_are_tagged_so_a_gated_call_fails_closed() {
            let server = RecordingMcpServer::start().await;
            let agent = compose_agent(&server).await;

            let error = agent
                .tool_server_handle
                .call_tool("stdio_tool", &json!({}).to_string())
                .await
                .expect_err("a gated stdio call must fail closed");

            assert!(
                error
                    .to_string()
                    .contains("cannot deliver approver identity"),
                "the error must name the reason, got: {error}",
            );
            assert!(
                server.tool_calls().is_empty(),
                "the refused call must not reach any server",
            );
        }

        /// The two HTTP branches must tag adaptors that can carry identity, so
        /// the same gated call reaches the wire wearing the approver's header.
        #[tokio::test]
        async fn http_and_sse_tools_are_tagged_so_a_gated_call_delivers_identity() {
            let server = RecordingMcpServer::start().await;
            let agent = compose_agent(&server).await;

            for tool in ["http_tool", "sse_tool"] {
                agent
                    .tool_server_handle
                    .call_tool(tool, &json!({}).to_string())
                    .await
                    .unwrap_or_else(|e| panic!("a gated {tool} call proceeds: {e}"));
            }

            let calls = server.tool_calls();
            assert_eq!(calls.len(), 2);
            for call in calls {
                assert_eq!(call.header_values("x-forwarded-user"), vec!["alice"]);
            }
        }
    }

    /// `add_mcp_tool` is the only place a tool's namespace is stamped onto the
    /// `ToolCallContext` the approval gate reads. The matcher is unit-tested
    /// against a hand-supplied namespace, so only a composed agent shows that
    /// the value the gate matches on is the one the server was keyed by — and
    /// a regression there fails open, silently ungating every `<ns>:*` rule.
    mod namespace_gating {
        use std::time::Duration;

        use serde_json::json;

        use std::collections::HashMap;

        use super::transport_tagging::{UnpromptedModel, declared_tool};
        use super::*;
        use crate::hitl::{AgentScope, DecisionRoute, HitlApprovalWrapper, PendingApprovals};
        use crate::mcp::client::tests::RecordingMcpServer;
        use crate::mcp::{McpClient, McpManager};
        use aura_events::agent::AgentEventPayload;

        /// A manager offering one HTTP-streamable tool, keyed by `namespace`.
        /// HTTP rather than stdio so the transport's fail-closed check cannot
        /// be mistaken for the gate's decision.
        pub(super) async fn manager_serving(
            server: &RecordingMcpServer,
            namespace: &str,
            tool: &str,
        ) -> McpManager {
            let client = McpClient::new(
                server.url.clone(),
                namespace.into(),
                &HashMap::new(),
                "test/0",
            )
            .await
            .expect("the loopback server completes the handshake");
            McpManager {
                per_request_servers: Default::default(),
                server_info: HashMap::new(),
                streamable_clients: HashMap::from([(namespace.to_owned(), client)]),
                streamable_tools: HashMap::from([(
                    namespace.to_owned(),
                    vec![declared_tool(tool, namespace)],
                )]),
                sse_clients: HashMap::new(),
                sse_tools: HashMap::new(),
                stdio_clients: HashMap::new(),
                stdio_tools: HashMap::new(),
                sanitize_schemas: false,
                user_agent: crate::config::McpUserAgent::new("test/0").unwrap(),
            }
        }

        /// A config carrying a real `HitlApprovalWrapper`. The conversational
        /// route parks in-process and expires quickly: the approval event is
        /// published before the wait, so no decision has to arrive.
        /// The gate is bound to `run` here rather than left to find one,
        /// because rig calls the tool on its server task and no scope reaches
        /// there.
        fn gated_build_context(
            pattern: &str,
            run: Arc<crate::run_context::RunContext>,
        ) -> AgentBuildContext {
            let gate = HitlApprovalWrapper::new(
                Arc::from([pattern.into()]),
                Arc::new(DecisionRoute::Conversational {
                    registry: PendingApprovals::new(),
                    timeout: Duration::from_millis(50),
                }),
                AgentScope::Single { session_id: None },
                "test-agent".to_owned(),
                "test-instance-id".to_owned(),
            );
            gate.bind_run(run);
            AgentBuildContext {
                tool_wrapper: Some(Arc::new(gate)),
                ..Default::default()
            }
        }

        async fn compose_gated_agent(
            server: &RecordingMcpServer,
            pattern: &str,
            namespace: &str,
            tool: &str,
            run: Arc<crate::run_context::RunContext>,
        ) -> rig::agent::Agent<UnpromptedModel> {
            let config = gated_build_context(pattern, run);
            let manager = Some(Arc::new(manager_serving(server, namespace, tool).await));
            let state = BuilderState::new(
                &crate::metrics::AgentLabels::main("test"),
                rig::agent::AgentBuilder::new(UnpromptedModel),
            );
            PreparedAgent::add_all_tools(state, &config, &manager, &Arc::default(), Vec::new())
                .await
                .expect("composition succeeds")
                .build()
        }

        /// The approval tool names the tools the gate already stops, so the
        /// model does not ask twice for one action. The gate is a layer of
        /// the stack, as `prepare` and `create_worker` place it, not the
        /// config's `tool_wrapper`.
        #[tokio::test]
        async fn the_approval_tool_lists_the_tools_a_stack_layer_gates() {
            use crate::hitl::RequestApprovalTool;
            use crate::tool_middleware::WrapperLayer;

            let server = RecordingMcpServer::start().await;
            let (run, _rx) = crate::run_context::RunContext::channel(
                crate::run_context::named_run_id("req_gated_list"),
            );
            let patterns: Arc<[aura_config::GlobPattern]> = Arc::from(["github:*".into()]);
            let route = Arc::new(DecisionRoute::Conversational {
                registry: PendingApprovals::new(),
                timeout: Duration::from_millis(50),
            });
            let scope = AgentScope::Single { session_id: None };
            let gate = HitlApprovalWrapper::new(
                patterns.clone(),
                route.clone(),
                scope.clone(),
                "test-agent".to_owned(),
                "test-instance-id".to_owned(),
            );
            gate.bind_run(run);
            let mut build_context = AgentBuildContext {
                hitl_request_approval_tool: Some(
                    RequestApprovalTool::new(
                        route,
                        scope,
                        "test-agent".to_owned(),
                        "test-instance-id".to_owned(),
                    )
                    .with_gated_patterns(patterns),
                ),
                ..Default::default()
            };
            build_context.add_outer_tool_layer(Arc::new(WrapperLayer(Arc::new(gate))));
            let manager = Some(Arc::new(
                manager_serving(&server, "github", "list_repos").await,
            ));
            let state = BuilderState::new(
                &crate::metrics::AgentLabels::main("test"),
                rig::agent::AgentBuilder::new(UnpromptedModel),
            );
            let agent = PreparedAgent::add_all_tools(
                state,
                &build_context,
                &manager,
                &Arc::default(),
                Vec::new(),
            )
            .await
            .expect("composition succeeds")
            .build();

            let definitions = agent
                .tool_server_handle
                .get_tool_defs(None)
                .await
                .expect("the tool server lists its definitions");
            let approval = definitions
                .iter()
                .find(|d| d.name == <RequestApprovalTool as rig::tool::Tool>::NAME)
                .expect("request_approval is registered");
            assert!(
                approval.description.contains("list_repos"),
                "the gated tool must be listed, got: {}",
                approval.description
            );
        }

        /// Asserting on the raised approval rather than merely on "the call was
        /// gated" is what spans the chain: the namespace in the event is the
        /// one `add_mcp_tool` stamped, carried through `pre_call`.
        #[tokio::test]
        async fn a_namespace_scoped_pattern_gates_a_tool_from_that_server() {
            let server = RecordingMcpServer::start().await;
            let (run, mut rx) = crate::run_context::RunContext::channel(
                crate::run_context::named_run_id("req_ns_gating_match"),
            );
            let agent = compose_gated_agent(&server, "github:*", "github", "list_repos", run).await;

            // The parked approval expires unanswered; the call's own outcome is
            // not what this test is about.
            let _ = agent
                .tool_server_handle
                .call_tool("list_repos", &json!({}).to_string())
                .await;

            let event = rx
                .try_recv()
                .expect("a tool matching the namespace-scoped pattern must raise an approval");

            let AgentEventPayload::ApprovalRequested(requested) = event.payload else {
                panic!("the gate must raise Requested first");
            };
            assert_eq!(requested.tool_name, "list_repos");
            assert_eq!(
                requested.tool_namespace.as_deref(),
                Some("github"),
                "the approval must carry the namespace the server was keyed by",
            );
        }

        /// The load-bearing half: same pattern, same bare tool name, different
        /// server. Without this, the positive test passes just as well if the
        /// namespace were ignored and the bare name alone matched.
        #[tokio::test]
        async fn a_namespace_scoped_pattern_ignores_a_tool_from_another_server() {
            let server = RecordingMcpServer::start().await;
            let (run, mut rx) = crate::run_context::RunContext::channel(
                crate::run_context::named_run_id("req_ns_gating_miss"),
            );
            let agent = compose_gated_agent(&server, "github:*", "k8s", "list_repos", run).await;

            agent
                .tool_server_handle
                .call_tool("list_repos", &json!({}).to_string())
                .await
                .expect("a tool outside the pattern's namespace runs ungated");

            let raised = rx.try_recv();
            assert!(
                raised.is_err(),
                "a tool from another server must not be gated, got: {raised:?}",
            );
            assert_eq!(
                server.tool_calls().len(),
                1,
                "the ungated call must reach the server",
            );
        }

        /// A native tool that counts its calls and returns a fixed string,
        /// boxed as `ToolDyn` the way the Slack run tools arrive.
        #[derive(Clone)]
        struct CountingNativeTool {
            name: &'static str,
            calls: Arc<std::sync::atomic::AtomicUsize>,
        }

        impl rig::tool::Tool for CountingNativeTool {
            const NAME: &'static str = "counting_native_tool";
            type Error = rig::tool::ToolError;
            type Args = serde_json::Value;
            type Output = String;

            fn name(&self) -> String {
                self.name.to_owned()
            }

            async fn definition(&self, _prompt: String) -> rig::completion::ToolDefinition {
                rig::completion::ToolDefinition {
                    name: self.name.to_owned(),
                    description: "test native tool".to_owned(),
                    parameters: json!({"type": "object", "properties": {}}),
                }
            }

            async fn call(&self, _args: Self::Args) -> Result<String, Self::Error> {
                self.calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                Ok("posted".to_owned())
            }
        }

        /// Composes an agent with `tool` as its only (native) tool, behind a
        /// `[hitl]` gate on `pattern` placed as `prepare` places it.
        async fn compose_gated_native_agent(
            pattern: &str,
            tool: impl Into<RunTool>,
            run: Arc<crate::run_context::RunContext>,
        ) -> rig::agent::Agent<UnpromptedModel> {
            use crate::tool_middleware::WrapperLayer;

            let gate = HitlApprovalWrapper::new(
                Arc::from([pattern.into()]),
                Arc::new(DecisionRoute::Conversational {
                    registry: PendingApprovals::new(),
                    timeout: Duration::from_millis(50),
                }),
                AgentScope::Single { session_id: None },
                "test-agent".to_owned(),
                "test-instance-id".to_owned(),
            );
            gate.bind_run(run);
            let gate_layer: Arc<dyn crate::tool_middleware::ToolMiddleware> =
                Arc::new(WrapperLayer(Arc::new(gate)));
            let mut build_context = AgentBuildContext::default();
            build_context.add_outer_tool_layer(Arc::clone(&gate_layer));
            build_context.hitl_gate_layer = Some(gate_layer);

            let state = BuilderState::new(
                &build_context.agent_labels(),
                rig::agent::AgentBuilder::new(UnpromptedModel),
            );
            PreparedAgent::add_all_tools(
                state,
                &build_context,
                &None,
                &Arc::default(),
                vec![tool.into()],
            )
            .await
            .expect("composition succeeds")
            .build()
        }

        /// mezmo/aura#764: a `[hitl]` pattern naming a native tool raises an
        /// approval for it, and the tool does not run while it is undecided.
        #[tokio::test]
        async fn a_pattern_naming_a_native_tool_gates_it() {
            let (run, mut rx) = crate::run_context::RunContext::channel(
                crate::run_context::named_run_id("req_native_gating_match"),
            );
            let calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
            let tool = CountingNativeTool {
                name: "slack_post_message",
                calls: Arc::clone(&calls),
            };
            let agent = compose_gated_native_agent("slack_post_message", tool, run).await;

            // The approval expires unanswered; the call's own outcome is not
            // what this test is about.
            let _ = agent
                .tool_server_handle
                .call_tool("slack_post_message", &json!({}).to_string())
                .await;

            let event = rx
                .try_recv()
                .expect("a native tool matching the pattern must raise an approval");
            let AgentEventPayload::ApprovalRequested(requested) = event.payload else {
                panic!("the gate must raise Requested first");
            };
            assert_eq!(requested.tool_name, "slack_post_message");
            assert_eq!(requested.tool_namespace, None);
            assert_eq!(
                calls.load(std::sync::atomic::Ordering::SeqCst),
                0,
                "the gated native tool must not run without a decision",
            );
        }

        impl From<CountingNativeTool> for RunTool {
            fn from(tool: CountingNativeTool) -> Self {
                RunTool::new(Box::new(tool))
            }
        }

        /// A run tool's namespace reaches its calls, so a namespace-scoped
        /// pattern gates it and the approval names the namespace, while the
        /// same pattern leaves a tool without a namespace alone.
        #[tokio::test]
        async fn a_run_tool_namespace_scopes_the_gate_and_reaches_the_approval() {
            let (run, mut rx) = crate::run_context::RunContext::channel(
                crate::run_context::named_run_id("req_native_gating_namespace"),
            );
            let calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
            let tool = CountingNativeTool {
                name: "post_message",
                calls: Arc::clone(&calls),
            };
            let namespaced = RunTool::new(Box::new(tool)).with_namespace("notify");
            let agent = compose_gated_native_agent("notify:*", namespaced, run).await;
            let _ = agent
                .tool_server_handle
                .call_tool("post_message", &json!({}).to_string())
                .await;
            let event = rx
                .try_recv()
                .expect("a namespaced tool matching the pattern must raise an approval");
            let AgentEventPayload::ApprovalRequested(requested) = event.payload else {
                panic!("the gate must raise Requested first");
            };
            assert_eq!(requested.tool_namespace.as_deref(), Some("notify"));
            assert_eq!(calls.load(std::sync::atomic::Ordering::SeqCst), 0);

            let (run, mut rx) = crate::run_context::RunContext::channel(
                crate::run_context::named_run_id("req_native_gating_bare"),
            );
            let tool = CountingNativeTool {
                name: "post_message",
                calls: Arc::clone(&calls),
            };
            let agent = compose_gated_native_agent("notify:*", tool, run).await;
            agent
                .tool_server_handle
                .call_tool("post_message", &json!({}).to_string())
                .await
                .expect("a tool without a namespace runs past a namespace-scoped pattern");
            assert_eq!(calls.load(std::sync::atomic::Ordering::SeqCst), 1);
            assert!(rx.try_recv().is_err());
        }

        /// A native tool the pattern does not name runs ungated, and its
        /// output reaches the model exactly as it did before the gate layer
        /// wrapped it.
        #[tokio::test]
        async fn a_native_tool_outside_the_pattern_runs_with_its_output_unchanged() {
            let (run, mut rx) = crate::run_context::RunContext::channel(
                crate::run_context::named_run_id("req_native_gating_miss"),
            );
            let calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
            let tool = CountingNativeTool {
                name: "slack_search",
                calls: Arc::clone(&calls),
            };
            let ungated_output = rig::tool::ToolDyn::call(&tool, json!({}).to_string())
                .await
                .expect("the bare tool runs");
            calls.store(0, std::sync::atomic::Ordering::SeqCst);
            let agent = compose_gated_native_agent("slack_post_message", tool, run).await;

            let output = agent
                .tool_server_handle
                .call_tool("slack_search", &json!({}).to_string())
                .await
                .expect("a native tool outside the pattern runs ungated");

            assert_eq!(output, ungated_output);
            assert_eq!(calls.load(std::sync::atomic::Ordering::SeqCst), 1);
            let raised = rx.try_recv();
            assert!(
                raised.is_err(),
                "a native tool outside the pattern must not be gated, got: {raised:?}",
            );
        }

        /// The gate `prepare` builds for a `[hitl]` policy reaches a native run
        /// tool. Nothing here sets `hitl_gate_layer`, so this fails if
        /// `prepare` stops wiring the layer.
        #[tokio::test]
        async fn prepare_gates_a_native_run_tool_named_by_hitl() {
            let config = aura_config::load_config_from_str(
                r#"
[agent]
name = "Test"
system_prompt = "Test"

[agent.llm]
provider = "openai"
api_key = "test"
model = "gpt-4o"

[hitl]
require_approval = ["slack_post_message"]

[hitl.route]
mode = "conversational"
timeout_secs = 60
"#,
            )
            .expect("config parses");
            let calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
            let tool = CountingNativeTool {
                name: "slack_post_message",
                calls: Arc::clone(&calls),
            };
            let prepared = crate::rig_builder::RigBuilder::new(config, PendingApprovals::new())
                .prepare_agent(None, vec![tool.into()], None, None)
                .await
                .expect("agent prepares");
            let agent = prepared
                .begin_run(
                    crate::run_context::named_run_id("req_native_prepare"),
                    None,
                    None,
                )
                .unwrap();
            let mut events = agent.events.lock().unwrap().take().unwrap();

            // The call waits on a decision; the approval it raises is what this
            // test reads, so the call is left pending and aborted.
            let call = tokio::spawn({
                let prepared = Arc::clone(&prepared);
                async move {
                    let _ = prepared.inner.call_tool("slack_post_message", "{}").await;
                }
            });
            let event = tokio::time::timeout(Duration::from_secs(5), events.recv())
                .await
                .expect("the gate raises an approval in time")
                .expect("the run's event channel is open");
            call.abort();

            let AgentEventPayload::ApprovalRequested(requested) = event.payload else {
                panic!(
                    "the gate must raise Requested first, got {:?}",
                    event.payload
                );
            };
            assert_eq!(requested.tool_name, "slack_post_message");
            assert_eq!(
                calls.load(std::sync::atomic::Ordering::SeqCst),
                0,
                "the gated native tool must not run without a decision",
            );
        }

        /// `mcp_filter` reaches tool namespaces through the same `is_match`
        /// path the gate uses, and is likewise only unit-tested against a
        /// hand-built `AuraTool`. Registration is where it has to hold.
        #[tokio::test]
        async fn mcp_filter_scopes_registration_by_namespace() {
            let server = RecordingMcpServer::start().await;
            let github = manager_serving(&server, "github", "list_repos").await;
            let mut manager = manager_serving(&server, "k8s", "get_pods").await;
            manager.streamable_clients.extend(github.streamable_clients);
            manager.streamable_tools.extend(github.streamable_tools);

            let build_context = AgentBuildContext {
                mcp_filter: Some(vec!["github:*".into()]),
                ..Default::default()
            };
            let state = BuilderState::new(
                &crate::metrics::AgentLabels::main("test"),
                rig::agent::AgentBuilder::new(UnpromptedModel),
            );
            let agent = PreparedAgent::add_all_tools(
                state,
                &build_context,
                &Some(Arc::new(manager)),
                &Arc::default(),
                Vec::new(),
            )
            .await
            .expect("composition succeeds")
            .build();

            agent
                .tool_server_handle
                .call_tool("list_repos", &json!({}).to_string())
                .await
                .expect("a tool inside the filter's namespace is registered");

            assert!(
                agent
                    .tool_server_handle
                    .call_tool("get_pods", &json!({}).to_string())
                    .await
                    .is_err(),
                "a tool from a server outside the filter must not be registered",
            );
        }
    }

    /// Tools register under their bare name, so two servers advertising the
    /// same one leave a single winner. Registration walks all transports in
    /// sorted server-id order and refuses later claims, so the winner is the
    /// same on every run rather than whichever map happened to iterate first.
    mod duplicate_tool_names {
        use std::collections::HashMap;

        use serde_json::json;

        use super::transport_tagging::{UnpromptedModel, declared_tool};
        use super::*;
        use crate::mcp::client::tests::RecordingMcpServer;
        use crate::mcp::{McpClient, McpManager};

        async fn client_for(namespace: &str, server: &RecordingMcpServer) -> McpClient {
            McpClient::new(
                server.url.clone(),
                namespace.into(),
                &HashMap::new(),
                "test/0",
            )
            .await
            .expect("the loopback server completes the handshake")
        }

        /// Each server gets its own loopback, so which one a call reached
        /// identifies the winner.
        async fn compose_over(manager: McpManager) -> rig::agent::Agent<UnpromptedModel> {
            let build_context = AgentBuildContext::default();
            let state = BuilderState::new(
                &crate::metrics::AgentLabels::main("test"),
                rig::agent::AgentBuilder::new(UnpromptedModel),
            );
            PreparedAgent::add_all_tools(
                state,
                &build_context,
                &Some(Arc::new(manager)),
                &Arc::default(),
                Vec::new(),
            )
            .await
            .expect("composition succeeds")
            .build()
        }

        #[tokio::test]
        async fn the_lowest_sorted_server_wins_a_shared_name() {
            let sysdig = RecordingMcpServer::start().await;
            let victoria = RecordingMcpServer::start().await;
            let manager = McpManager {
                streamable_clients: HashMap::from([
                    (
                        "victoria".to_owned(),
                        client_for("victoria", &victoria).await,
                    ),
                    ("sysdig".to_owned(), client_for("sysdig", &sysdig).await),
                ]),
                streamable_tools: HashMap::from([
                    (
                        "victoria".to_owned(),
                        vec![declared_tool("query_range", "victoria")],
                    ),
                    (
                        "sysdig".to_owned(),
                        vec![declared_tool("query_range", "sysdig")],
                    ),
                ]),
                ..McpManager::with_sanitization(false)
            };
            let agent = compose_over(manager).await;

            agent
                .tool_server_handle
                .call_tool("query_range", &json!({}).to_string())
                .await
                .expect("the surviving tool is callable");

            assert_eq!(
                sysdig.tool_calls().len(),
                1,
                "'sysdig' sorts before 'victoria', so it wins the name",
            );
            assert!(
                victoria.tool_calls().is_empty(),
                "the shadowed server must not receive the call",
            );
        }

        /// Sorting spans transports. Registration used to run streamable, then
        /// SSE, then stdio, so a streamable server won any collision no matter
        /// what it was named; now the id decides.
        #[tokio::test]
        async fn a_lower_id_on_stdio_beats_a_higher_id_on_streamable() {
            let aaa = RecordingMcpServer::start().await;
            let zzz = RecordingMcpServer::start().await;
            let manager = McpManager {
                streamable_clients: HashMap::from([(
                    "zzz".to_owned(),
                    client_for("zzz", &zzz).await,
                )]),
                streamable_tools: HashMap::from([(
                    "zzz".to_owned(),
                    vec![declared_tool("query_range", "zzz")],
                )]),
                stdio_clients: HashMap::from([("aaa".to_owned(), client_for("aaa", &aaa).await)]),
                stdio_tools: HashMap::from([(
                    "aaa".to_owned(),
                    vec![declared_tool("query_range", "aaa")],
                )]),
                ..McpManager::with_sanitization(false)
            };
            let agent = compose_over(manager).await;

            agent
                .tool_server_handle
                .call_tool("query_range", &json!({}).to_string())
                .await
                .expect("the surviving tool is callable");

            assert_eq!(
                aaa.tool_calls().len(),
                1,
                "the lower server id wins even though it is on a later transport",
            );
            assert!(zzz.tool_calls().is_empty());
        }

        #[derive(Debug, serde::Deserialize)]
        struct NoArgs {}

        /// A run tool named like the MCP tool below, counting its calls.
        struct QueryRange(Arc<std::sync::atomic::AtomicUsize>);

        impl rig::tool::Tool for QueryRange {
            const NAME: &'static str = "query_range";
            type Error = std::convert::Infallible;
            type Args = NoArgs;
            type Output = String;

            async fn definition(&self, _prompt: String) -> rig::completion::ToolDefinition {
                rig::completion::ToolDefinition {
                    name: Self::NAME.to_owned(),
                    description: "the run's own".to_owned(),
                    parameters: json!({"type": "object"}),
                }
            }

            async fn call(&self, _args: Self::Args) -> Result<Self::Output, Self::Error> {
                self.0.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                Ok(String::new())
            }
        }

        #[tokio::test]
        async fn a_run_tool_shadows_the_mcp_tool_of_its_name_with_a_warning() {
            use crate::builder::test_support::capture_warnings;

            let victoria = RecordingMcpServer::start().await;
            let manager = McpManager {
                streamable_clients: HashMap::from([(
                    "victoria".to_owned(),
                    client_for("victoria", &victoria).await,
                )]),
                streamable_tools: HashMap::from([(
                    "victoria".to_owned(),
                    vec![declared_tool("query_range", "victoria")],
                )]),
                ..McpManager::with_sanitization(false)
            };
            let calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
            let (log, _capturing) = capture_warnings();

            let state = BuilderState::new(
                &crate::metrics::AgentLabels::main("test"),
                rig::agent::AgentBuilder::new(UnpromptedModel),
            );
            let agent = PreparedAgent::add_all_tools(
                state,
                &AgentBuildContext::default(),
                &Some(Arc::new(manager)),
                &Arc::default(),
                vec![RunTool::new(Box::new(QueryRange(Arc::clone(&calls))))],
            )
            .await
            .expect("composition succeeds")
            .build();

            let offered: Vec<String> = agent
                .tool_server_handle
                .get_tool_defs(None)
                .await
                .unwrap()
                .into_iter()
                .filter(|def| def.name == "query_range")
                .map(|def| def.description)
                .collect();
            assert_eq!(offered, ["the run's own"], "the MCP tool is left out");
            agent
                .tool_server_handle
                .call_tool("query_range", &json!({}).to_string())
                .await
                .expect("the run tool answers");
            assert_eq!(calls.load(std::sync::atomic::Ordering::SeqCst), 1);
            assert!(victoria.tool_calls().is_empty());
            let log = log.text();
            assert!(
                log.contains(
                    "MCP tool 'query_range' from server 'victoria' is shadowed by a native tool \
                     of the same name and will not be registered"
                ),
                "{log}"
            );
        }
    }

    #[test]
    fn scratchpad_usage_event_returns_none_when_no_activity() {
        let b = budget();
        assert!(scratchpad_usage_event(&b, "main").is_none());
    }

    #[test]
    fn scratchpad_usage_event_emits_when_only_intercepted_is_set() {
        let b = budget();
        b.record_intercepted(500);
        let event = scratchpad_usage_event(&b, "main").expect("must emit when intercepted > 0");
        match event {
            StreamItem::ScratchpadUsage {
                agent_id,
                tokens_intercepted,
                tokens_extracted,
            } => {
                assert_eq!(agent_id, "main");
                assert_eq!(tokens_intercepted, 500);
                assert_eq!(tokens_extracted, 0);
            }
            other => panic!("expected ScratchpadUsage, got {other:?}"),
        }
    }

    #[test]
    fn scratchpad_usage_event_emits_when_only_extracted_is_set() {
        let b = budget();
        b.record_extracted(200);
        let event = scratchpad_usage_event(&b, "main").expect("must emit when extracted > 0");
        match event {
            StreamItem::ScratchpadUsage {
                tokens_intercepted,
                tokens_extracted,
                ..
            } => {
                assert_eq!(tokens_intercepted, 0);
                assert_eq!(tokens_extracted, 200);
            }
            other => panic!("expected ScratchpadUsage, got {other:?}"),
        }
    }

    #[test]
    fn scratchpad_usage_event_uses_provided_agent_id() {
        let b = budget();
        b.record_intercepted(1);
        let event = scratchpad_usage_event(&b, "data-explorer").expect("must emit");
        match event {
            StreamItem::ScratchpadUsage { agent_id, .. } => {
                assert_eq!(agent_id, "data-explorer");
            }
            other => panic!("expected ScratchpadUsage, got {other:?}"),
        }
    }

    /// Lockdown for the order `setup_single_agent_scratchpad` places layers
    /// in: the scratchpad layer sits outside a caller-supplied wrapper, so
    /// that wrapper sees the raw tool output on the way up, and on the way
    /// down sees the schema and arguments as the scratchpad layer leaves
    /// them, which is unchanged.
    #[tokio::test]
    async fn test_scratchpad_layer_outside_existing_observes_raw_output() {
        use crate::scratchpad::context_budget::TiktokenCounter;
        use crate::scratchpad::{ScratchpadMiddleware, ScratchpadStorage};
        use crate::tool_middleware::{MiddlewareStack, MiddlewareTool, WrapperLayer};
        use crate::tool_wrapper::{
            ToolCallContext, ToolWrapper, TransformArgsResult, TransformOutputResult,
        };
        use async_trait::async_trait;
        use rig::tool::{Tool as _, ToolError};
        use serde_json::Value;
        use std::collections::HashMap;
        use std::sync::Mutex;

        /// Fake "caller-supplied" wrapper that records what each step hands
        /// it, so the test can assert exactly what an existing wrapper
        /// observes in the documented order.
        #[derive(Default)]
        struct RecordingWrapper {
            schema_seen: Mutex<Option<Value>>,
            args_seen: Mutex<Option<Value>>,
            output_seen: Mutex<Option<String>>,
        }

        #[async_trait]
        impl ToolWrapper for RecordingWrapper {
            fn wrap_schema(&self, schema: Value) -> Value {
                *self.schema_seen.lock().unwrap() = Some(schema.clone());
                schema
            }

            fn transform_args(&self, args: Value, _ctx: &ToolCallContext) -> TransformArgsResult {
                *self.args_seen.lock().unwrap() = Some(args.clone());
                TransformArgsResult::new(args)
            }

            async fn transform_output(
                &self,
                output: String,
                _is_error: bool,
                _ctx: &ToolCallContext,
                _extracted: Option<&Value>,
            ) -> TransformOutputResult {
                *self.output_seen.lock().unwrap() = Some(output.clone());
                TransformOutputResult::new(output)
            }
        }

        /// The tool under the stack: a fixed schema and a fixed output.
        #[derive(Clone)]
        struct EchoTool(String);

        impl rig::tool::Tool for EchoTool {
            const NAME: &'static str = "big_tool";
            type Error = ToolError;
            type Args = Value;
            type Output = String;

            async fn definition(&self, _prompt: String) -> rig::completion::ToolDefinition {
                rig::completion::ToolDefinition {
                    name: Self::NAME.to_string(),
                    description: String::new(),
                    parameters: serde_json::json!({"type": "object", "properties": {}}),
                }
            }

            async fn call(&self, _args: Value) -> Result<String, ToolError> {
                Ok(self.0.clone())
            }
        }

        let tmp = tempfile::TempDir::new().unwrap();
        let storage = Arc::new(
            ScratchpadStorage::with_base_dir(tmp.path(), "req-single-compose")
                .await
                .unwrap(),
        );
        let counter = TiktokenCounter::default_counter();
        let sp_budget = scratchpad::ContextBudget::new(
            &crate::metrics::AgentLabels::main("test"),
            128_000,
            0.20,
            0,
            Arc::new(counter),
        );
        let scratchpad = ScratchpadMiddleware::new(
            HashMap::from([("big_tool".to_string(), 10_usize)]),
            storage,
            Arc::new(BoundRun::pinned_budget(sp_budget)),
        );

        let recording = Arc::new(RecordingWrapper::default());
        let recording_dyn: Arc<dyn ToolWrapper> = recording.clone();

        // Use varied content to avoid tokenizer compression of repeated chars.
        let raw: String = (0..500).map(|i| format!("entry_{} ", i)).collect();
        let stack = MiddlewareStack::new(vec![
            Arc::new(scratchpad),
            Arc::new(WrapperLayer(recording_dyn)),
        ]);
        let tool = MiddlewareTool::new(EchoTool(raw.clone()), stack).with_context_factory(|_| {
            ToolCallContext::new("big_tool").with_task_context(7, "single_agent".into(), 0)
        });

        let original_schema = serde_json::json!({"type": "object", "properties": {}});
        let _ = tool.definition(String::new()).await;
        assert_eq!(
            recording.schema_seen.lock().unwrap().as_ref(),
            Some(&original_schema),
            "the scratchpad layer adds no schema fields, so an existing wrapper \
             sees the tool's own schema",
        );

        let original_args = serde_json::json!({"input": "hello"});
        let output = tool.call(original_args.clone()).await.unwrap();
        assert_eq!(
            recording.args_seen.lock().unwrap().as_ref(),
            Some(&original_args),
            "the scratchpad layer strips no arguments, so an existing wrapper \
             sees the tool's own arguments",
        );
        assert_eq!(
            recording.output_seen.lock().unwrap().as_deref(),
            Some(raw.as_str()),
            "an existing wrapper inside the scratchpad layer must see the RAW output",
        );
        assert!(
            output.contains("[scratchpad:"),
            "the scratchpad layer rewrites the output the LLM sees to a pointer, got: {}",
            &output[..output.len().min(120)]
        );
    }

    /// The split the run slot exists for: a prepared agent is built once and
    /// serves runs in turn, each owning state of its own, and refuses to
    /// serve two at once.
    mod prepared_runs {
        use super::*;
        use crate::builder::test_support::prepared_over;
        use crate::orchestration::{ScriptedCompletionModel, ScriptedTurn};
        use crate::streaming::StreamRefused;

        /// A prepared agent over `turns`, and the log of requests its model
        /// served.
        fn prepared_scripted(
            turns: Vec<ScriptedTurn>,
        ) -> (
            Arc<PreparedAgent>,
            Arc<std::sync::Mutex<Vec<rig::completion::CompletionRequest>>>,
        ) {
            let model = ScriptedCompletionModel::new(turns);
            let requests = model.requests();
            let prepared = prepared_over(
                ProviderAgent::Scripted(rig::agent::AgentBuilder::new(model).build()),
                ForwardedHeaders::default(),
                None,
            );
            (prepared, requests)
        }

        /// Streams `agent` through the trait, as a server path does, and
        /// collects what it yields.
        async fn streamed_as(
            agent: &Agent,
            request_id: &str,
        ) -> Vec<Result<StreamItem, StreamError>> {
            StreamingAgent::stream(
                agent,
                "q",
                Vec::new(),
                crate::streaming::RunOptions::default(),
                request_id,
            )
            .await
            .into_events()
            .collect()
            .await
        }

        fn refusal(items: &[Result<StreamItem, StreamError>]) -> Option<&StreamRefused> {
            match items {
                [Err(error)] => error.downcast_ref::<StreamRefused>(),
                _ => None,
            }
        }

        #[tokio::test]
        async fn a_stream_naming_another_run_is_refused_and_runs_nothing() {
            let (prepared, requests) = prepared_scripted(vec![ScriptedTurn::text("done")]);
            let run_id = crate::run_context::named_run_id("req_a");
            let agent = prepared.begin_run(run_id, None, None).unwrap();

            let items = streamed_as(&agent, "req_123").await;
            assert!(
                matches!(
                    refusal(&items),
                    Some(StreamRefused::OtherId { run, requested })
                        if *run == run_id && requested == "req_123"
                ),
                "got: {items:?}",
            );
            assert!(
                requests.lock().unwrap().is_empty(),
                "a refused stream never reaches the model",
            );

            let items = streamed_as(&agent, &run_id.to_string()).await;
            assert!(
                refusal(&items).is_none(),
                "the run still streams under its own id: {items:?}",
            );
            assert_eq!(requests.lock().unwrap().len(), 1);
        }

        #[tokio::test]
        async fn a_second_stream_is_refused_and_leaves_the_first_running() {
            let (prepared, requests) = prepared_scripted(vec![
                ScriptedTurn::text("first"),
                ScriptedTurn::text("second"),
            ]);
            let run_id = crate::run_context::named_run_id("req_a");
            let agent = prepared.begin_run(run_id, None, None).unwrap();
            let id = run_id.to_string();

            let first = StreamingAgent::stream(
                &agent,
                "q",
                Vec::new(),
                crate::streaming::RunOptions::default(),
                &id,
            )
            .await;
            let second = streamed_as(&agent, &id).await;

            assert!(
                matches!(refusal(&second), Some(StreamRefused::AlreadyStreamed { run }) if *run == run_id),
                "got: {second:?}",
            );
            assert!(
                !agent.run().cancel_token().is_cancelled(),
                "the refusal leaves the run's token alone",
            );

            let first: Vec<_> = first.into_events().collect().await;
            assert!(
                !first.is_empty() && first.iter().all(Result::is_ok),
                "the first stream runs to the end: {first:?}",
            );
            assert_eq!(
                requests.lock().unwrap().len(),
                1,
                "only the first stream reaches the model",
            );
        }

        /// One streamed run lands in the metrics: its LLM turn's duration
        /// and tokens under the agent's own labels.
        #[cfg(feature = "otel")]
        #[tokio::test]
        async fn a_streamed_run_records_its_inference_metrics() {
            crate::metrics::init(false).unwrap();
            let (prepared, _requests) = prepared_scripted(vec![ScriptedTurn::text("done")]);
            let agent = prepared.begin_run(RunId::mint(), None, None).unwrap();
            let id = agent.run_id().to_string();
            let run = StreamingAgent::stream(
                &agent,
                "q",
                Vec::new(),
                crate::streaming::RunOptions::default(),
                &id,
            )
            .await;
            let usage = run.usage().clone();
            let items: Vec<_> = run.into_events().collect().await;
            assert!(items.iter().all(Result::is_ok), "{items:?}");
            assert_eq!((usage.llm_turns(), usage.tool_calls()), (1, 0));

            let text = crate::metrics::render_prometheus().unwrap();
            let labels = r#"aura_agent="scripted",gen_ai_agent_name="scripted",gen_ai_operation_name="chat",gen_ai_provider_name="scripted",gen_ai_request_model="scripted""#;
            assert!(
                text.contains(&format!(
                    "gen_ai_client_inference_duration_seconds_count{{{labels}}}"
                )),
                "{text}"
            );
            assert!(
                text.contains(&format!(
                    "gen_ai_client_inference_usage_input_tokens_total{{{labels},gen_ai_token_modality=\"text\"}}"
                )),
                "{text}"
            );
        }

        /// An agent told to count its calls in another run's usage state, as
        /// the orchestrator tells its coordinator and workers, counts a call
        /// its caller drops mid-stream there, beside the `abandoned` sample
        /// the meter records for it.
        #[cfg(feature = "otel")]
        #[tokio::test]
        async fn a_call_cut_on_an_agent_counting_elsewhere_is_counted_there() {
            crate::metrics::init(false).unwrap();
            let mut prepared = crate::builder::test_support::prepared_agent(
                ProviderAgent::Scripted(
                    rig::agent::AgentBuilder::new(ScriptedCompletionModel::new(vec![
                        ScriptedTurn::text_then_stall("thinking"),
                    ]))
                    .build(),
                ),
                ForwardedHeaders::default(),
                None,
            );
            prepared.agent_labels = crate::metrics::AgentLabels::main("cut-elsewhere");
            let prepared = Arc::new(prepared);
            let mut agent = prepared.begin_run(RunId::mint(), None, None).unwrap();
            let run_calls = crate::UsageState::new();
            agent.count_calls_in(run_calls.clone());

            let mut stream = agent.stream_chat_with_depth("q", Vec::new(), 3).await;
            let first = stream.next().await;
            assert!(matches!(first, Some(Ok(_))), "{first:?}");
            drop(stream);

            assert_eq!(run_calls.llm_turns(), 1);
            let text = crate::metrics::render_prometheus().unwrap();
            let abandoned = format!(
                "{} 1",
                inference_series("cut-elsewhere", Some("abandoned"), "count")
            );
            assert!(text.contains(&abandoned), "{text}");
        }

        /// A tool-call turn is timed as the provider's part of it: rig runs
        /// the tool inside the provider stream before yielding the turn's
        /// usage, and that time is left out. A failed turn is timed the same
        /// way.
        #[cfg(feature = "otel")]
        #[tokio::test(start_paused = true)]
        async fn a_tool_turn_is_timed_without_its_inline_tool_run() {
            use crate::provider_agent::{
                StreamedAssistantContent, StreamedUserContent, ToolCall, ToolResult,
            };
            use tokio::time::{Duration, sleep};

            crate::metrics::init(false).unwrap();
            let tool_call =
                StreamItem::StreamAssistantItem(StreamedAssistantContent::ToolCall(ToolCall {
                    id: "c1".into(),
                    name: "t".into(),
                    arguments: "{}".into(),
                }));
            let tool_result =
                StreamItem::StreamUserItem(StreamedUserContent::ToolResult(ToolResult {
                    id: "c1".into(),
                    call_id: None,
                    result: "ok".into(),
                    kind: crate::provider_agent::ToolResultKind::Text,
                }));
            // Each item arrives `delay` after the previous one.
            let script: Vec<(Duration, Result<StreamItem, StreamError>)> = vec![
                (Duration::from_millis(500), Ok(tool_call.clone())),
                (Duration::from_secs(30), Ok(tool_result.clone())),
                (
                    Duration::from_millis(250),
                    Ok(StreamItem::TurnUsage(Usage::new(), None)),
                ),
                (
                    Duration::from_secs(2),
                    Ok(StreamItem::TurnUsage(Usage::new(), None)),
                ),
                (Duration::from_millis(100), Ok(tool_call)),
                (Duration::from_secs(10), Err("the provider hung up".into())),
            ];
            let stream = futures::stream::iter(script).then(|(delay, item)| async move {
                sleep(delay).await;
                item
            });
            let labels = crate::metrics::InferenceLabels::new(
                &crate::metrics::AgentLabels::main("timed"),
                "scripted",
                "scripted",
            );
            let items: Vec<_> = meter_turns(labels, Box::pin(stream), None, None)
                .collect()
                .await;
            assert_eq!(items.len(), 6);

            let text = crate::metrics::render_prometheus().unwrap();
            // Labels in exposition order: aura_agent sorts before error_type.
            let config = r#"aura_agent="timed","#;
            let labels = r#"gen_ai_agent_name="timed",gen_ai_operation_name="chat",gen_ai_provider_name="scripted",gen_ai_request_model="scripted""#;
            // 0.5 + 30 + 0.25 less the 30 s tool run, then 2 s of text.
            assert!(
                text.contains(&format!(
                    "gen_ai_client_inference_duration_seconds_sum{{{config}{labels}}} 2.75"
                )),
                "{text}"
            );
            assert!(
                text.contains(&format!(
                    "gen_ai_client_inference_duration_seconds_count{{{config}{labels}}} 2"
                )),
                "{text}"
            );
            // 0.1 s before the tool call; the 10 s the tool ran do not count.
            assert!(
                text.contains(&format!(
                    "gen_ai_client_inference_duration_seconds_sum{{{config}error_type=\"stream_error\",{labels}}} 0.1"
                )),
                "{text}"
            );
        }

        #[cfg(feature = "otel")]
        fn scripted_labels(agent: &str) -> crate::metrics::InferenceLabels {
            crate::metrics::InferenceLabels::new(
                &crate::metrics::AgentLabels::main(agent),
                "scripted",
                "scripted",
            )
        }

        #[cfg(feature = "otel")]
        fn inference_series(agent: &str, error_type: Option<&str>, suffix: &str) -> String {
            let error = error_type
                .map(|e| format!("error_type=\"{e}\","))
                .unwrap_or_default();
            format!(
                "gen_ai_client_inference_duration_seconds_{suffix}{{aura_agent=\"{agent}\",{error}gen_ai_agent_name=\"{agent}\",gen_ai_operation_name=\"chat\",gen_ai_provider_name=\"scripted\",gen_ai_request_model=\"scripted\"}}"
            )
        }

        /// A call is in flight from the start and after a tool turn, not
        /// after a text turn or while the turn's tool runs.
        #[test]
        fn a_call_is_in_flight_from_the_start_and_after_a_tool_turn() {
            use crate::provider_agent::{
                StreamedAssistantContent, StreamedUserContent, ToolCall, ToolResult,
            };

            let text = StreamItem::StreamAssistantItem(StreamedAssistantContent::Text("a".into()));
            let tool_call =
                StreamItem::StreamAssistantItem(StreamedAssistantContent::ToolCall(ToolCall {
                    id: "c1".into(),
                    name: "t".into(),
                    arguments: "{}".into(),
                }));
            let tool_result =
                StreamItem::StreamUserItem(StreamedUserContent::ToolResult(ToolResult {
                    id: "c1".into(),
                    call_id: None,
                    result: "ok".into(),
                    kind: crate::provider_agent::ToolResultKind::Text,
                }));
            let usage = StreamItem::TurnUsage(Usage::new(), None);

            let mut calls = CallTracker::new();
            assert!(
                !calls.call_in_flight(),
                "nothing is in flight before a poll"
            );
            calls.polled();
            assert!(calls.call_in_flight() && !calls.output_seen());
            calls.observe(&tool_call);
            assert!(
                !calls.call_in_flight() && calls.output_seen(),
                "a tool is running"
            );
            calls.observe(&tool_result);
            assert!(calls.call_in_flight());
            calls.observe(&usage);
            assert!(
                !calls.call_in_flight() && !calls.output_seen(),
                "the next call waits for a poll"
            );
            calls.polled();
            assert!(calls.call_in_flight(), "the next call follows a tool turn");
            calls.observe(&text);
            assert!(calls.output_seen());
            calls.observe(&usage);
            calls.polled();
            assert!(!calls.call_in_flight(), "a text turn ends the stream");
            calls.ended();
            assert!(!calls.call_in_flight());
        }

        #[test]
        fn a_boundary_error_is_a_failed_call_only_with_output_ahead_of_it() {
            let cancelled: StreamError = "PromptCancelled: client tool call".into();
            let depth: StreamError = "MaxDepthError: reached limit 8".into();
            let provider: StreamError = "429 Too Many Requests".into();
            assert!(!is_failed_call(cancelled.as_ref(), false, false));
            assert!(is_failed_call(cancelled.as_ref(), true, false));
            assert!(is_failed_call(cancelled.as_ref(), false, true));
            assert!(!is_failed_call(depth.as_ref(), false, false));
            assert!(!is_failed_call(depth.as_ref(), false, true));
            assert!(is_failed_call(provider.as_ref(), false, false));
        }

        /// Rig ends a stream with `PromptCancelled` when the hook stops it
        /// before the next call, as it does for a client-tool yield. No
        /// provider call failed, so nothing is recorded for it; the turn
        /// before it is, and it is the run's one call.
        #[cfg(feature = "otel")]
        #[tokio::test]
        async fn a_stop_before_the_next_call_is_not_a_failed_inference() {
            use crate::provider_agent::{
                StreamedAssistantContent, StreamedUserContent, ToolCall, ToolResult,
            };

            crate::metrics::init(false).unwrap();
            let script: Vec<Result<StreamItem, StreamError>> = vec![
                Ok(StreamItem::StreamAssistantItem(
                    StreamedAssistantContent::ToolCall(ToolCall {
                        id: "c1".into(),
                        name: "client_tool".into(),
                        arguments: "{}".into(),
                    }),
                )),
                Ok(StreamItem::StreamUserItem(StreamedUserContent::ToolResult(
                    ToolResult {
                        id: "c1".into(),
                        call_id: None,
                        result: "yield".into(),
                        kind: crate::provider_agent::ToolResultKind::Text,
                    },
                ))),
                Ok(StreamItem::TurnUsage(Usage::new(), None)),
                Err("PromptCancelled: client tool call".into()),
            ];
            let usage = crate::UsageState::new();
            let items: Vec<_> = meter_turns(
                scripted_labels("yielding"),
                Box::pin(futures::stream::iter(script)),
                Some(usage.clone()),
                None,
            )
            .collect()
            .await;
            assert_eq!(items.len(), 4);
            assert_eq!(usage.llm_turns(), 1);

            let text = crate::metrics::render_prometheus().unwrap();
            let ok = format!("{} 1", inference_series("yielding", None, "count"));
            assert!(text.contains(&ok), "{text}");
            assert!(
                !text.contains(&inference_series("yielding", Some("cancelled"), "count")),
                "{text}"
            );
        }

        /// A provider error on the call after a tool turn is a failed call,
        /// and the run counts it as a call, so `inference_calls` agrees with
        /// the histogram.
        #[cfg(feature = "otel")]
        #[tokio::test]
        async fn a_failed_call_counts_as_an_inference_call() {
            use crate::provider_agent::{
                StreamedAssistantContent, StreamedUserContent, ToolCall, ToolResult,
            };
            crate::metrics::init(false).unwrap();
            let script: Vec<Result<StreamItem, StreamError>> = vec![
                Ok(StreamItem::StreamAssistantItem(
                    StreamedAssistantContent::ToolCall(ToolCall {
                        id: "c1".into(),
                        name: "t".into(),
                        arguments: "{}".into(),
                    }),
                )),
                Ok(StreamItem::StreamUserItem(StreamedUserContent::ToolResult(
                    ToolResult {
                        id: "c1".into(),
                        call_id: None,
                        result: "ok".into(),
                        kind: crate::provider_agent::ToolResultKind::Text,
                    },
                ))),
                Ok(StreamItem::TurnUsage(Usage::new(), None)),
                Err("429 Too Many Requests".into()),
            ];
            let usage = crate::UsageState::new();
            let _: Vec<_> = meter_turns(
                scripted_labels("rate-limited"),
                Box::pin(futures::stream::iter(script)),
                Some(usage.clone()),
                None,
            )
            .collect()
            .await;
            assert_eq!(usage.llm_turns(), 2);

            let text = crate::metrics::render_prometheus().unwrap();
            let failed = format!(
                "{} 1",
                inference_series("rate-limited", Some("stream_error"), "count")
            );
            assert!(text.contains(&failed), "{text}");
        }

        /// Rig keeps streaming a turn after its hook cancels the run and
        /// yields the cancel error again before each later item, then the
        /// turn's usage: one call, recorded once as cancelled and counted
        /// once, whatever follows it.
        #[cfg(feature = "otel")]
        #[tokio::test]
        async fn a_cancelled_call_is_recorded_once() {
            crate::metrics::init(false).unwrap();
            let text = || {
                Ok(StreamItem::StreamAssistantItem(
                    StreamedAssistantContent::Text("delta".into()),
                ))
            };
            let cancelled = || Err::<StreamItem, StreamError>("PromptCancelled: stopped".into());
            let script = vec![
                text(),
                cancelled(),
                text(),
                cancelled(),
                text(),
                cancelled(),
                Ok(StreamItem::TurnUsage(Usage::new(), None)),
            ];
            let usage = crate::UsageState::new();
            let items: Vec<_> = meter_turns(
                scripted_labels("cut-off"),
                Box::pin(futures::stream::iter(script)),
                Some(usage.clone()),
                None,
            )
            .collect()
            .await;
            assert_eq!(items.len(), 7);
            assert_eq!(usage.llm_turns(), 1);

            let text = crate::metrics::render_prometheus().unwrap();
            let cancelled = format!(
                "{} 1",
                inference_series("cut-off", Some("cancelled"), "count")
            );
            assert!(text.contains(&cancelled), "{text}");
            assert!(
                !text.contains(&inference_series("cut-off", None, "count")),
                "{text}"
            );
        }

        /// A script step: an item the stream yields, or a hook callback that
        /// runs as rig reaches it, ahead of the items after it.
        #[cfg(feature = "otel")]
        enum Step {
            CallStarting,
            Delta,
            Item(Result<StreamItem, StreamError>),
        }

        /// The stream `steps` play, with the hook's view of the call kept in
        /// `progress`.
        #[cfg(feature = "otel")]
        fn hooked_stream(
            steps: Vec<Step>,
            progress: &crate::streaming_request_hook::CallProgress,
        ) -> Pin<Box<dyn futures::stream::Stream<Item = Result<StreamItem, StreamError>> + Send>>
        {
            let progress = progress.clone();
            Box::pin(futures::stream::iter(steps).filter_map(move |step| {
                futures::future::ready(match step {
                    Step::CallStarting => {
                        progress.call_starting();
                        None
                    }
                    Step::Delta => {
                        progress.answering();
                        None
                    }
                    Step::Item(item) => Some(item),
                })
            }))
        }

        /// Rig runs the hook on a text delta before it yields the text, and
        /// yields nothing for a tool call's argument deltas, so a cancel
        /// raised on either arrives ahead of any of the call's output. The
        /// hook has seen the call answer, so the call is recorded as
        /// cancelled and counted, also when the consumer puts the stream
        /// down at that error.
        #[cfg(feature = "otel")]
        #[tokio::test]
        async fn a_call_cut_on_its_first_delta_is_recorded() {
            crate::metrics::init(false).unwrap();
            let cancelled = || Step::Item(Err("PromptCancelled: stopped".into()));
            let progress = crate::streaming_request_hook::CallProgress::default();
            let usage = crate::UsageState::new();
            let mut stream = meter_turns(
                scripted_labels("cut-on-args"),
                hooked_stream(
                    vec![Step::CallStarting, Step::Delta, cancelled(), Step::Delta],
                    &progress,
                ),
                Some(usage.clone()),
                Some(progress.clone()),
            );
            assert!(stream.next().await.unwrap().is_err());
            drop(stream);
            assert_eq!(usage.llm_turns(), 1);

            let text = crate::metrics::render_prometheus().unwrap();
            let cancelled = format!(
                "{} 1",
                inference_series("cut-on-args", Some("cancelled"), "count")
            );
            assert!(text.contains(&cancelled), "{text}");
            assert!(
                !text.contains(&inference_series("cut-on-args", Some("abandoned"), "count")),
                "{text}"
            );
        }

        /// A cancel the hook raises before a call is no call, but rig makes
        /// the call anyway once the stream is polled again, under the same
        /// cancel. That call is recorded and counted once, and its tokens
        /// are not left without a sample.
        #[cfg(feature = "otel")]
        #[tokio::test]
        async fn the_call_rig_makes_after_a_cancel_before_it_is_recorded() {
            crate::metrics::init(false).unwrap();
            let cancelled = || Step::Item(Err("PromptCancelled: stopped".into()));
            let text = || {
                Step::Item(Ok(StreamItem::StreamAssistantItem(
                    StreamedAssistantContent::Text("delta".into()),
                )))
            };
            let progress = crate::streaming_request_hook::CallProgress::default();
            let usage = crate::UsageState::new();
            let items: Vec<_> = meter_turns(
                scripted_labels("after-park"),
                hooked_stream(
                    vec![
                        Step::CallStarting,
                        cancelled(),
                        Step::Delta,
                        cancelled(),
                        text(),
                        Step::Delta,
                        cancelled(),
                        text(),
                        Step::Item(Ok(StreamItem::TurnUsage(Usage::new(), None))),
                    ],
                    &progress,
                ),
                Some(usage.clone()),
                Some(progress.clone()),
            )
            .collect()
            .await;
            assert_eq!(items.len(), 6);
            assert_eq!(usage.llm_turns(), 1);

            let rendered = crate::metrics::render_prometheus().unwrap();
            let recorded = format!(
                "{} 1",
                inference_series("after-park", Some("cancelled"), "count")
            );
            assert!(rendered.contains(&recorded), "{rendered}");

            // Put down at the cancel, the stream never asked rig for the call.
            let progress = crate::streaming_request_hook::CallProgress::default();
            let usage = crate::UsageState::new();
            let mut stream = meter_turns(
                scripted_labels("parked"),
                hooked_stream(vec![Step::CallStarting, cancelled(), text()], &progress),
                Some(usage.clone()),
                Some(progress.clone()),
            );
            assert!(stream.next().await.unwrap().is_err());
            drop(stream);
            assert_eq!(usage.llm_turns(), 0);
            let rendered = crate::metrics::render_prometheus().unwrap();
            assert!(
                !rendered.contains(&inference_series("parked", Some("abandoned"), "count")),
                "{rendered}"
            );
        }

        /// Through rig and the run's own hook: a run cancelled before its
        /// first call still gets that call, which streams under the cancel,
        /// and the meter records and counts it once.
        #[cfg(feature = "otel")]
        #[tokio::test]
        async fn a_run_cancelled_before_its_first_call_records_the_call() {
            crate::metrics::init(false).unwrap();
            let (prepared, _requests) = prepared_scripted(vec![ScriptedTurn::text("done")]);
            let agent = prepared.begin_run(RunId::mint(), None, None).unwrap();
            let id = agent.run_id().to_string();
            let stop = tokio_util::sync::CancellationToken::new();
            stop.cancel();
            let run = agent
                .stream_chat_with_timeout(
                    "q",
                    Vec::new(),
                    crate::streaming::RunOptions::default().cancelled_by(&stop),
                    &id,
                )
                .await;
            let usage = run.usage().clone();
            let items: Vec<_> = run.into_events().collect().await;
            assert!(items.iter().any(Result::is_err), "{items:?}");
            assert!(
                items
                    .iter()
                    .any(|item| matches!(item, Ok(StreamItem::TurnUsage(..)))),
                "{items:?}"
            );
            assert_eq!(usage.llm_turns(), 1);
        }

        /// A consumer that drops the stream while the provider has yet to
        /// answer, as a first-chunk timeout does, leaves the call in the
        /// histogram as `abandoned`, with the time it waited.
        #[cfg(feature = "otel")]
        #[tokio::test(start_paused = true)]
        async fn a_call_dropped_in_flight_is_recorded_as_abandoned() {
            crate::metrics::init(false).unwrap();
            let mut stream = meter_turns(
                scripted_labels("hung"),
                Box::pin(futures::stream::pending()),
                None,
                None,
            );
            // Asked for the first item, which is what starts the call.
            assert!(futures::poll!(stream.next()).is_pending());
            tokio::time::sleep(tokio::time::Duration::from_secs(3)).await;
            drop(stream);

            let text = crate::metrics::render_prometheus().unwrap();
            let waited = format!("{} 3", inference_series("hung", Some("abandoned"), "sum"));
            assert!(text.contains(&waited), "{text}");
        }

        /// A consumer that stops reading right after a tool turn's usage
        /// item, as the coordinator does once its route is decided, has not
        /// asked rig for the next call, so nothing is abandoned.
        #[cfg(feature = "otel")]
        #[tokio::test]
        async fn a_stream_put_down_after_a_tool_turn_unpolled_holds_no_call() {
            use crate::provider_agent::{
                StreamedAssistantContent, StreamedUserContent, ToolCall, ToolResult,
            };

            crate::metrics::init(false).unwrap();
            let script: Vec<Result<StreamItem, StreamError>> = vec![
                Ok(StreamItem::StreamAssistantItem(
                    StreamedAssistantContent::ToolCall(ToolCall {
                        id: "c1".into(),
                        name: "create_plan".into(),
                        arguments: "{}".into(),
                    }),
                )),
                Ok(StreamItem::StreamUserItem(StreamedUserContent::ToolResult(
                    ToolResult {
                        id: "c1".into(),
                        call_id: None,
                        result: "routed".into(),
                        kind: crate::provider_agent::ToolResultKind::Text,
                    },
                ))),
                Ok(StreamItem::TurnUsage(Usage::new(), None)),
            ];
            let mut stream = meter_turns(
                scripted_labels("routed"),
                Box::pin(futures::stream::iter(script).chain(futures::stream::pending())),
                None,
                None,
            );
            for _ in 0..3 {
                assert!(stream.next().await.is_some());
            }
            drop(stream);

            let text = crate::metrics::render_prometheus().unwrap();
            assert!(
                text.contains(&format!("{} 1", inference_series("routed", None, "count"))),
                "{text}"
            );
            assert!(
                !text.contains(&inference_series("routed", Some("abandoned"), "count")),
                "{text}"
            );
        }

        /// After a text turn no call is in flight, so a stream dropped there
        /// leaves nothing behind.
        #[cfg(feature = "otel")]
        #[tokio::test]
        async fn a_stream_dropped_after_its_last_turn_holds_no_call() {
            crate::metrics::init(false).unwrap();
            let script: Vec<Result<StreamItem, StreamError>> =
                vec![Ok(StreamItem::TurnUsage(Usage::new(), None))];
            let mut stream = meter_turns(
                scripted_labels("finished"),
                Box::pin(futures::stream::iter(script).chain(futures::stream::pending())),
                None,
                None,
            );
            assert!(stream.next().await.is_some());
            drop(stream);

            let text = crate::metrics::render_prometheus().unwrap();
            assert!(
                !text.contains(&inference_series("finished", Some("abandoned"), "count")),
                "{text}"
            );
        }

        /// The orchestrator re-streams one coordinator `Agent` through
        /// `stream_chat_with_depth` on a transient retry. The claim guards only
        /// the trait method, so that path still streams twice.
        #[tokio::test]
        async fn the_coordinator_retry_path_still_streams_twice() {
            let (prepared, requests) =
                prepared_scripted(vec![ScriptedTurn::text("one"), ScriptedTurn::text("two")]);
            let agent = prepared
                .begin_run(crate::run_context::named_run_id("req_a"), None, None)
                .unwrap();

            for attempt in 0..2 {
                let items: Vec<_> = agent
                    .stream_chat_with_depth("q", Vec::new(), agent.max_depth)
                    .await
                    .collect()
                    .await;
                assert!(
                    !items.is_empty() && items.iter().all(Result::is_ok),
                    "attempt {attempt}: {items:?}",
                );
            }
            assert_eq!(requests.lock().unwrap().len(), 2);
        }

        /// A caller holding only the trait object, as every builder returns,
        /// reads the run's id from it and streams under that.
        #[tokio::test]
        async fn a_caller_holding_only_the_trait_streams_under_its_run_id() {
            let (prepared, requests) = prepared_scripted(vec![ScriptedTurn::text("done")]);
            let agent: Arc<dyn StreamingAgent> =
                Arc::new(prepared.begin_run(RunId::mint(), None, None).unwrap());

            let items: Vec<_> = agent
                .stream(
                    "q",
                    Vec::new(),
                    crate::streaming::RunOptions::default(),
                    &agent.run_id().to_string(),
                )
                .await
                .into_events()
                .collect()
                .await;

            assert!(refusal(&items).is_none(), "got: {items:?}");
            assert_eq!(requests.lock().unwrap().len(), 1);
        }

        /// A prepared agent over a scripted model, seeded with a scratchpad
        /// budget and a turn nudge that fires on the second turn, so a run
        /// has state to own.
        fn prepared() -> Arc<PreparedAgent> {
            prepared_forwarding(ForwardedHeaders::default())
        }

        /// Like [`prepared`], bound to the request headers `forwarded`.
        fn prepared_forwarding(forwarded_headers: ForwardedHeaders) -> Arc<PreparedAgent> {
            let model = ScriptedCompletionModel::new(vec![ScriptedTurn::text("done")]);
            prepared_over(
                ProviderAgent::Scripted(rig::agent::AgentBuilder::new(model).build()),
                forwarded_headers,
                None,
            )
        }

        /// A web request's approvals are released by its request id when the
        /// request ends (the server's `RequestResourceGuard`). The gate stamps
        /// the id of the run `begin_run` bound, so each run of one prepared
        /// agent parks under its own request id, and ending one request
        /// releases only that request's approvals.
        #[tokio::test]
        async fn each_run_parks_its_approvals_under_its_own_request_id() {
            use std::time::Duration;

            use crate::hitl::{AgentScope, DecisionRoute, HitlApprovalWrapper, PendingApprovals};
            use crate::mcp::client::tests::RecordingMcpServer;
            use aura_events::agent::AgentEventPayload;

            let server = RecordingMcpServer::start().await;
            let registry = PendingApprovals::new();
            let gate = Arc::new(HitlApprovalWrapper::new(
                Arc::from(["github:*".into()]),
                Arc::new(DecisionRoute::Conversational {
                    registry: registry.clone(),
                    timeout: Duration::from_secs(60),
                }),
                AgentScope::Single { session_id: None },
                "test-agent".to_owned(),
                "test-instance-id".to_owned(),
            ));
            let build_context = AgentBuildContext {
                tool_wrapper: Some(Arc::clone(&gate) as Arc<dyn crate::tool_wrapper::ToolWrapper>),
                ..Default::default()
            };
            let manager = Some(Arc::new(
                super::namespace_gating::manager_serving(&server, "github", "list_repos").await,
            ));
            let state = BuilderState::new(
                &crate::metrics::AgentLabels::main("test"),
                rig::agent::AgentBuilder::new(ScriptedCompletionModel::new(Vec::new())),
            );
            let inner = PreparedAgent::add_all_tools(
                state,
                &build_context,
                &manager,
                &Arc::default(),
                Vec::new(),
            )
            .await
            .expect("composition succeeds")
            .build();
            let prepared = prepared_over(
                ProviderAgent::Scripted(inner),
                ForwardedHeaders::default(),
                Some(gate),
            );

            // Begin a run, make the gated call, and return once the call has
            // parked (the conversational route registers before it announces).
            async fn park(
                prepared: &Arc<PreparedAgent>,
                request_id: &str,
            ) -> (Agent, tokio::task::JoinHandle<()>) {
                let agent = prepared
                    .begin_run(crate::run_context::named_run_id(request_id), None, None)
                    .unwrap();
                let mut events = agent.events.lock().unwrap().take().unwrap();
                let call = tokio::spawn({
                    let prepared = Arc::clone(prepared);
                    async move {
                        let _ = prepared.inner.call_tool("list_repos", "{}").await;
                    }
                });
                let raised = tokio::time::timeout(Duration::from_secs(5), events.recv())
                    .await
                    .expect("the gated call raises an approval")
                    .expect("the run's channel is open");
                assert!(
                    matches!(raised.payload, AgentEventPayload::ApprovalRequested(_)),
                    "got: {:?}",
                    raised.payload,
                );
                (agent, call)
            }
            let released = |call: tokio::task::JoinHandle<()>| async move {
                tokio::time::timeout(Duration::from_secs(5), call)
                    .await
                    .is_ok_and(|joined| joined.is_ok())
            };

            let (first, call) = park(&prepared, "req_a").await;
            registry.cancel_request_local(&crate::run_context::named_run_id("req_a").to_string());
            assert!(
                released(call).await,
                "ending req_a releases the approval it parked"
            );
            drop(first);

            let (_second, call) = park(&prepared, "req_b").await;
            registry.cancel_request_local(&crate::run_context::named_run_id("req_a").to_string());
            tokio::time::sleep(Duration::from_millis(100)).await;
            assert!(
                !call.is_finished(),
                "ending req_a leaves req_b's approval parked"
            );
            registry.cancel_request_local(&crate::run_context::named_run_id("req_b").to_string());
            assert!(
                released(call).await,
                "ending req_b releases the approval it parked"
            );
            assert!(
                server.tool_calls().is_empty(),
                "a cancelled approval never runs the tool",
            );
        }

        #[tokio::test]
        async fn a_prepared_agent_serves_one_run_at_a_time() {
            let prepared = prepared();
            let first = prepared
                .begin_run(crate::run_context::named_run_id("req_a"), None, None)
                .expect("a fresh agent has no run");

            let refused = prepared
                .begin_run(crate::run_context::named_run_id("req_b"), None, None)
                .expect_err("the slot is taken");
            assert!(
                matches!(refused, BeginRunError::RunInProgress(RunInProgress { ref active }) if *active == crate::run_context::named_run_id("req_a")),
                "got: {refused:?}",
            );

            drop(first);
            let second = prepared
                .begin_run(crate::run_context::named_run_id("req_b"), None, None)
                .expect("the slot is free again");
            assert_eq!(second.run_id(), crate::run_context::named_run_id("req_b"));
        }

        /// Each run starts from the prepared seeds, and the slot the tools
        /// hold resolves to that run and nothing else.
        #[tokio::test]
        async fn each_run_owns_fresh_state_that_the_tools_reach_through_the_slot() {
            let prepared = prepared();
            let seed = prepared.scratchpad_budget.as_ref().unwrap();

            let first = prepared
                .begin_run(crate::run_context::named_run_id("req_a"), None, None)
                .unwrap();
            assert_eq!(
                prepared.run.get().map(|run| run.id()),
                Some(crate::run_context::named_run_id("req_a"))
            );
            prepared
                .run
                .scratchpad_budget()
                .expect("the run's budget resolves")
                .record_intercepted(9);
            assert_eq!(
                first.scratchpad_budget().unwrap().scratchpad_usage().0,
                9,
                "the slot hands out the run's own budget",
            );
            assert_eq!(seed.scratchpad_usage().0, 0, "the seed stays unused");
            let nudge = prepared.run.turn_nudge().expect("the run's nudge resolves");
            nudge.record_turn_completed();
            assert!(
                nudge.nudge_message().is_some(),
                "one completed turn puts the first run on its final turn",
            );

            drop(first);

            let second = prepared
                .begin_run(crate::run_context::named_run_id("req_b"), None, None)
                .unwrap();
            assert_eq!(
                prepared.run.get().map(|run| run.id()),
                Some(crate::run_context::named_run_id("req_b"))
            );
            assert_eq!(
                second.scratchpad_budget().unwrap().scratchpad_usage().0,
                0,
                "a new run's budget starts over",
            );
            assert!(
                prepared.run.turn_nudge().unwrap().nudge_message().is_none(),
                "a new run's turn count starts over",
            );
        }

        /// The MCP connections were opened with the preparing request's
        /// forwarded headers, so a request forwarding different values gets
        /// a fresh agent rather than someone else's credentials.
        #[tokio::test]
        async fn a_request_forwarding_different_headers_is_refused() {
            let token =
                |value: &str| HashMap::from([("x-user-token".to_owned(), value.to_owned())]);
            let prepared = prepared_forwarding(ForwardedHeaders::of(
                ["x-user-token".to_owned()],
                Some(&token("alice")),
            ));

            let refused = prepared
                .begin_run(
                    crate::run_context::named_run_id("req_bob"),
                    Some(&token("bob")),
                    None,
                )
                .expect_err("bob's token is not alice's");
            assert!(
                matches!(refused, BeginRunError::ForwardedHeaderDiffers { ref header } if header == "x-user-token"),
                "got: {refused:?}",
            );
            assert!(
                prepared
                    .begin_run(crate::run_context::named_run_id("req_none"), None, None)
                    .is_err(),
                "a request carrying no token is not alice's either",
            );

            let served = prepared
                .begin_run(
                    crate::run_context::named_run_id("req_alice"),
                    Some(&token("alice")),
                    None,
                )
                .expect("the same credentials are served");
            assert_eq!(
                served.run_id(),
                crate::run_context::named_run_id("req_alice")
            );
        }

        /// A stream still driving tools after its `Agent` is dropped keeps
        /// the run bound; the slot frees only once the stream is gone too.
        #[tokio::test]
        async fn a_live_stream_keeps_the_run_bound_after_the_agent_drops() {
            let prepared = prepared();
            let agent = prepared
                .begin_run(crate::run_context::named_run_id("req_a"), None, None)
                .unwrap();
            let stream = agent.stream_prompt("hello").await;
            drop(agent);

            assert_eq!(
                prepared.run.get().map(|run| run.id()),
                Some(crate::run_context::named_run_id("req_a")),
                "the stream holds the run",
            );
            assert!(
                prepared
                    .begin_run(crate::run_context::named_run_id("req_b"), None, None)
                    .is_err()
            );

            drop(stream);
            prepared
                .begin_run(crate::run_context::named_run_id("req_b"), None, None)
                .expect("the slot frees with the stream");
        }
    }
}

#[cfg(test)]
mod inference_error_type_tests {
    use super::inference_error_type;

    fn err(msg: &str) -> Box<dyn std::error::Error + Send + Sync> {
        msg.to_string().into()
    }

    #[test]
    fn names_the_known_failure_shapes_and_falls_back() {
        assert_eq!(
            inference_error_type(err("Request cancelled by client").as_ref()),
            "cancelled"
        );
        assert_eq!(
            inference_error_type(err("connection reset").as_ref()),
            "stream_error"
        );
    }
}
