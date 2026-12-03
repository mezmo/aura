//! Streaming request hook for request lifecycle management.
//!
//! This hook manages the full lifecycle of streaming requests:
//! 1. Parked approvals (park mode) - snapshot + cancel when the blocked cell is set
//! 2. Timeout/cancellation - External cancellation signal (e.g., client disconnect)
//! 3. Event emission - `TurnStarted` before each completion call, and the
//!    `aura.tool_requested` and `aura.tool_usage` events
//! 4. Usage state tracking - Token counts for billing/metrics
//! 5. Tool ID FIFO correlation - Associates tool calls with results
//!
//! # Tool Event Flow
//!
//! - `on_tool_call`: Pushes tool_call_id to FIFO queue, emits `aura.tool_requested`
//! - MCP execution: Peeks tool_call_id for `aura.tool_start` event
//! - `on_tool_result`: Pops tool_call_id from queue (cleanup), adds to pending_tool_ids
//! - `on_stream_completion_response_finish`: Captures usage, emits `aura.tool_usage` for pending tools
//!
//! This relies on Rig's streaming mode executing tools sequentially.
//! See `docs/rig-fork-changes.md` for analysis.
//!
//! # Park mode
//!
//! A worker stream in park mode has a [`BlockedCell`] registered under its
//! request id; `on_completion_call` checks it before every other check.
//!
//! # Usage
//!
//! ```ignore
//! let options = RunOptions::bounded(Some(Duration::from_secs(60)));
//! // Keyed by the run's id, so this stream owns the run's tool-call queue.
//! let (hook, cancel, usage_state) = StreamingRequestHook::new(options, run_id.to_string());
//!
//! // Pass hook to streaming request
//! agent.stream_prompt(query).with_hook(hook).multi_turn(depth).await;
//!
//! // To cancel externally (e.g., on client disconnect):
//! cancel.cancel();
//!
//! // At stream end, read final usage from usage_state
//! let (prompt, completion, total) = usage_state.get_final_usage();
//! ```

use crate::hooks::{AgentHook, ClientTools, Deadline, Hooks, StopReason};
use aura_events::agent::{AgentEvent, AgentEventPayload};
use rig::agent::{CancelSignal, StreamingPromptHook};
use rig::completion::{CompletionModel, GetTokenUsage, Message};
use std::collections::{HashMap, HashSet};
use std::future::Future;
use std::sync::OnceLock;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use tokio_util::sync::CancellationToken;

use crate::orchestration::BlockedCell;
use crate::run_context::current_run;
use crate::scratchpad::{self, ContextBudget};
use aura_events::{TokenUsage, ToolCallId, ToolName};

/// Maximum pending tool IDs before warning. Prevents unbounded growth if
/// usage events never fire (e.g., provider doesn't return token counts).
const MAX_PENDING_TOOL_IDS: usize = 256;

// ============================================================================
// Park cells (park mode)
// ============================================================================

/// Cancel reason the hook stamps when a parked call ends the worker stream.
pub(crate) const PARK_CANCEL_REASON: &str = "parked";

/// Blocked cells of the worker streams in park mode, keyed by the per-stream
/// id the orchestrator passes as the hook's `request_id`. The hook is built
/// inside the streaming layer and cannot take the cell as a parameter, so it
/// travels through this request-keyed global.
static PARK_CELLS: OnceLock<std::sync::RwLock<HashMap<String, Arc<BlockedCell>>>> = OnceLock::new();

fn park_cells() -> &'static std::sync::RwLock<HashMap<String, Arc<BlockedCell>>> {
    PARK_CELLS.get_or_init(|| std::sync::RwLock::new(HashMap::new()))
}

/// A worker stream's park-cell registration; dropping it removes the cell.
pub(crate) struct ParkCellRegistration(String);

impl ParkCellRegistration {
    pub(crate) fn new(key: &str, cell: Arc<BlockedCell>) -> Self {
        park_cells()
            .write()
            .expect("park cell registry poisoned")
            .insert(key.to_string(), cell);
        Self(key.to_string())
    }
}

impl Drop for ParkCellRegistration {
    fn drop(&mut self) {
        park_cells()
            .write()
            .expect("park cell registry poisoned")
            .remove(&self.0);
    }
}

/// The run whose tool-call queue and tool events this stream may use, which is
/// the run only when the stream *is* the run.
///
/// MCP reads the queue under the run id, its only identity, so a queue filled
/// by some other stream of the same run would hand a tool call the id of a
/// sibling's. An orchestration worker streams under a key of its own and so
/// correlates nothing until #732. Its tool events stay off the run for the same
/// reason, and orchestration reports the worker's calls itself.
fn queue_owner(stream_id: &str) -> Option<Arc<crate::run_context::RunContext>> {
    current_run().filter(|run| run.has_id(stream_id))
}

/// Sends a tool event raised by this stream to the run [`queue_owner`] gives it.
pub(crate) async fn emit_from_stream(stream_id: &str, event: AgentEvent) {
    if let Some(run) = queue_owner(stream_id) {
        let _ = run.emit(event).await;
    }
}

/// The blocked cell for `key`, if this stream is in park mode.
pub(crate) fn park_cell_for(key: &str) -> Option<Arc<BlockedCell>> {
    park_cells()
        .read()
        .expect("park cell registry poisoned")
        .get(key)
        .cloned()
}

/// Shared usage state that survives hook cloning.
///
/// Tracks two quantities clients read independently: **billed usage** (input and
/// output summed across every turn, surfaced as `aura.usage`) and **context
/// occupancy** (the most recent turn's input/output, surfaced as
/// `aura.context_usage`).
#[derive(Clone, Default)]
pub struct UsageState {
    /// Whether any usage has been recorded.
    initialized: Arc<AtomicBool>,
    /// Cumulative provider-billed input tokens across all LLM turns.
    billed_prompt_tokens: Arc<AtomicU64>,
    /// Cumulative provider-billed output tokens across all LLM turns.
    accumulated_completion_tokens: Arc<AtomicU64>,
    /// Completion tokens spent on tool-call turns.
    tool_completion_tokens: Arc<AtomicU64>,
    /// Whether any turn reported prompt-cache usage.
    cache_seen: Arc<AtomicBool>,
    /// Cumulative input tokens served from the provider's prompt cache.
    cache_read_tokens: Arc<AtomicU64>,
    /// Cumulative input tokens written to the provider's prompt cache.
    cache_creation_tokens: Arc<AtomicU64>,
    /// Input tokens of the most recent turn.
    last_input_tokens: Arc<AtomicU64>,
    /// Output tokens of the most recent turn.
    last_output_tokens: Arc<AtomicU64>,
    /// Tool IDs completed since the last usage event (for aura.tool_usage correlation)
    pending_tool_ids: Arc<Mutex<Vec<ToolCallId>>>,
    /// LLM turns recorded.
    llm_turns: Arc<AtomicU64>,
    /// Tool calls the model issued.
    tool_calls: Arc<AtomicU64>,
    /// The hook's view of the provider call in progress.
    call_progress: CallProgress,
}

/// Whether the provider call in progress has sent anything, as the stream's
/// hook sees it.
#[derive(Clone, Default)]
pub struct CallProgress(Arc<AtomicBool>);

impl CallProgress {
    /// Rig is about to make a provider call: none of it has arrived yet.
    pub(crate) fn call_starting(&self) {
        self.0.store(false, Ordering::Release);
    }

    /// The provider sent a delta.
    pub(crate) fn answering(&self) {
        self.0.store(true, Ordering::Release);
    }

    /// Whether the provider has sent any of the current call.
    pub fn has_answered(&self) -> bool {
        self.0.load(Ordering::Acquire)
    }
}

impl UsageState {
    /// Create a new empty usage state.
    pub fn new() -> Self {
        Self::default()
    }

    /// Cumulative provider-billed usage for the whole request as
    /// `(prompt, completion, total)`, summed across every LLM turn. Powers
    /// `aura.usage`. See [`get_context_usage`](Self::get_context_usage) for
    /// context-window occupancy.
    pub fn get_final_usage(&self) -> (u64, u64, u64) {
        let prompt = self.billed_prompt_tokens.load(Ordering::Acquire);
        let completion = self.accumulated_completion_tokens.load(Ordering::Acquire);
        (prompt, completion, prompt + completion)
    }

    /// The most recent turn's context-window occupancy as
    /// `(context_tokens, response_tokens)` — the provider-reported input/output
    /// of the last LLM call. `(0, 0)` until a turn is recorded via `store_usage`,
    /// so the orchestration path (`accumulate_usage`) reports zero here.
    pub fn get_context_usage(&self) -> (u64, u64) {
        (
            self.last_input_tokens.load(Ordering::Acquire),
            self.last_output_tokens.load(Ordering::Acquire),
        )
    }

    /// Get the completion tokens spent on tool-call turns.
    ///
    /// This is a subset of the total completion tokens returned by `get_final_usage()`.
    /// The response completion tokens can be derived as `completion - tool_completion`.
    pub fn get_tool_completion_tokens(&self) -> u64 {
        self.tool_completion_tokens.load(Ordering::Acquire)
    }

    /// Cumulative prompt-cache usage as `(cache_read, cache_creation)`, summed
    /// across every LLM turn. `None` until a provider reports cache counts, so
    /// providers without prompt caching (or with it disabled) stay silent. Both
    /// counts are subsets of the billed prompt tokens in `get_final_usage`.
    pub fn get_cache_usage(&self) -> Option<(u64, u64)> {
        if !self.cache_seen.load(Ordering::Acquire) {
            return None;
        }
        Some((
            self.cache_read_tokens.load(Ordering::Acquire),
            self.cache_creation_tokens.load(Ordering::Acquire),
        ))
    }

    /// Accumulate one turn's prompt-cache counts (both the single-agent and
    /// orchestration paths).
    pub fn store_cache_usage(&self, cache_read: u64, cache_creation: u64) {
        self.cache_seen.store(true, Ordering::Release);
        self.cache_read_tokens
            .fetch_add(cache_read, Ordering::AcqRel);
        self.cache_creation_tokens
            .fetch_add(cache_creation, Ordering::AcqRel);
    }

    /// Record one completion turn (single-agent path): accumulate billed
    /// prompt/completion across turns and overwrite the latest context-window
    /// occupancy with this turn's input/output. `is_tool_turn` also accumulates
    /// the tool-completion counter. `_total` is ignored — derived as
    /// prompt + completion.
    pub fn store_usage(&self, prompt: u64, completion: u64, _total: u64, is_tool_turn: bool) {
        self.initialized.store(true, Ordering::Release);

        // Cumulative billed input across every turn.
        self.billed_prompt_tokens
            .fetch_add(prompt, Ordering::AcqRel);

        // Latest turn defines current context-window occupancy.
        self.last_input_tokens.store(prompt, Ordering::Release);
        self.last_output_tokens.store(completion, Ordering::Release);

        // Accumulate all completion tokens (everything streams to frontend)
        let prev = self
            .accumulated_completion_tokens
            .fetch_add(completion, Ordering::AcqRel);
        tracing::debug!(
            "Accumulated completion tokens: {} + {} = {} (tool_turn={})",
            prev,
            completion,
            prev + completion,
            is_tool_turn,
        );

        // Track tool-call completion tokens separately
        if is_tool_turn {
            self.tool_completion_tokens
                .fetch_add(completion, Ordering::AcqRel);
        }
    }

    /// LLM calls recorded so far: one per call the meters of the run's
    /// streams recorded (`PreparedAgent::meter_turn_usage`), a call that
    /// failed or was cut included, so the count agrees with the inference
    /// histogram.
    pub fn llm_turns(&self) -> u64 {
        self.llm_turns.load(Ordering::Acquire)
    }

    pub(crate) fn count_turn(&self) {
        self.llm_turns.fetch_add(1, Ordering::AcqRel);
    }

    /// Tool calls the model issued so far, as the hook saw them.
    pub fn tool_calls(&self) -> u64 {
        self.tool_calls.load(Ordering::Acquire)
    }

    pub(crate) fn count_tool_call(&self) {
        self.tool_calls.fetch_add(1, Ordering::AcqRel);
    }

    /// What the hook has seen of the provider call in progress.
    pub fn call_progress(&self) -> CallProgress {
        self.call_progress.clone()
    }

    /// Accumulate billed usage across independent LLM calls (orchestration path).
    ///
    /// Adds to the billed counters like [`store_usage`](Self::store_usage) but
    /// does not touch context-window occupancy: the orchestrator sums usage
    /// across planning, workers, and synthesis — separate context windows — so a
    /// single "latest turn" is meaningless. Per-agent `aura.context_usage` is
    /// emitted from each agent's final response instead. The call itself is
    /// counted by the stream's meter, not here.
    pub fn accumulate_usage(&self, prompt: u64, completion: u64) {
        self.initialized.store(true, Ordering::Release);
        self.billed_prompt_tokens
            .fetch_add(prompt, Ordering::AcqRel);
        self.accumulated_completion_tokens
            .fetch_add(completion, Ordering::AcqRel);
    }

    /// Add a tool ID to the pending list.
    ///
    /// Called from on_tool_result when a tool completes.
    pub fn add_pending_tool_id(&self, tool_id: ToolCallId) {
        match self.pending_tool_ids.lock() {
            Ok(mut pending) => {
                if pending.len() >= MAX_PENDING_TOOL_IDS {
                    tracing::warn!(
                        "pending_tool_ids at capacity ({}), dropping oldest",
                        MAX_PENDING_TOOL_IDS
                    );
                    pending.remove(0); // Drop oldest to make room
                }
                pending.push(tool_id);
            }
            Err(poisoned) => {
                // Recover from poisoned mutex - this only happens if a thread panicked
                // while holding the lock. We log the error and recover the data.
                tracing::error!(
                    "UsageState mutex poisoned in add_pending_tool_id - recovering. \
                     This indicates a prior panic during tool tracking."
                );
                let mut pending = poisoned.into_inner();
                pending.push(tool_id);
            }
        }
    }

    /// Take all pending tool IDs, leaving the list empty.
    ///
    /// Called when usage becomes available to associate tools with usage snapshot.
    pub fn take_pending_tool_ids(&self) -> Vec<ToolCallId> {
        match self.pending_tool_ids.lock() {
            Ok(mut pending) => std::mem::take(&mut *pending),
            Err(poisoned) => {
                // Recover from poisoned mutex - take the data and clear the list
                tracing::error!(
                    "UsageState mutex poisoned in take_pending_tool_ids - recovering. \
                     This indicates a prior panic during tool tracking."
                );
                let mut pending = poisoned.into_inner();
                std::mem::take(&mut *pending)
            }
        }
    }
}

/// A provider's prompt-cache split: the tokens read from the cache and the
/// tokens written to it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CacheSplit {
    pub read: aura_events::TokenCount,
    pub creation: aura_events::TokenCount,
}

/// The tokens a provider billed for a whole run, and its prompt-cache
/// split.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BilledUsage {
    pub usage: aura_events::TokenUsage,
    pub cache: Option<CacheSplit>,
}

/// Turns a tool call's argument text into the `arguments` and
/// `unparsed_arguments` fields of `ToolRequested`. Text that parses as JSON
/// becomes the value, with no unparsed text. Text that does not parse
/// becomes an empty object, and the text is returned alongside it so a reader
/// can still show the call as the provider sent it.
pub(crate) fn requested_arguments(text: String) -> (serde_json::Value, Option<String>) {
    match serde_json::from_str(&text) {
        Ok(arguments) => (arguments, None),
        Err(_) => (serde_json::json!({}), Some(text)),
    }
}

/// Works out what a run billed from the two places that report usage.
///
/// The final response carries rig's usage summed over every turn, including
/// turns that only called tools. The hook counts only the turns that
/// produced text. So when the final response reports any prompt tokens, its
/// usage and its cache split are used. When there is no final response, or
/// it reports zero prompt tokens, the hook's running totals and cache split
/// are used. In both cases the total is the prompt tokens plus the completion
/// tokens.
pub fn resolve_billed_usage(
    final_response: Option<&crate::provider_agent::FinalResponseInfo>,
    usage_state: &UsageState,
) -> BilledUsage {
    use aura_events::TokenCount;

    let usage = |prompt: u64, completion: u64| TokenUsage {
        prompt_tokens: TokenCount::new(prompt),
        completion_tokens: TokenCount::new(completion),
        total_tokens: TokenCount::new(prompt + completion),
    };
    let split = |(read, creation): (u64, u64)| CacheSplit {
        read: TokenCount::new(read),
        creation: TokenCount::new(creation),
    };
    match final_response {
        Some(response) if response.usage.input_tokens > 0 => BilledUsage {
            usage: usage(response.usage.input_tokens, response.usage.output_tokens),
            cache: response.cache_usage.map(|cache| {
                split((
                    cache.cache_read_input_tokens,
                    cache.cache_creation_input_tokens,
                ))
            }),
        },
        _ => {
            let (prompt, completion, _) = usage_state.get_final_usage();
            BilledUsage {
                usage: usage(prompt, completion),
                cache: usage_state.get_cache_usage().map(split),
            }
        }
    }
}

/// Shared container for the final response content captured during streaming.
///
/// **Why this exists:** Bridges the stream processing loop and OTel span
/// recording across an async boundary. The stream loop (in `handlers.rs`)
/// captures the final accumulated response text when it sees
/// `StreamItem::Final`, and the OTel recorder (in `main.rs`
/// `StreamOtelContext::record_output()`) reads it after the stream ends to
/// set `output.value` on the `agent.stream` span.
///
/// **Without OTel this type is unnecessary** — it exists solely to carry
/// response content from the stream consumer to the span recorder.
///
/// - **Write site:** `handlers.rs`, `process_sse_stream_full` on `StreamItem::Final`
/// - **Read site:** `main.rs`, `StreamOtelContext::record_output()` after stream ends
#[derive(Clone, Default)]
pub struct ResponseContent {
    inner: Arc<Mutex<Option<String>>>,
}

impl ResponseContent {
    pub fn new() -> Self {
        Self::default()
    }

    /// Store the final accumulated response content.
    pub fn set(&self, content: String) {
        match self.inner.lock() {
            Ok(mut slot) => *slot = Some(content),
            Err(poisoned) => {
                tracing::error!("ResponseContent mutex poisoned in set - recovering.");
                let mut slot = poisoned.into_inner();
                *slot = Some(content);
            }
        }
    }

    /// Get the final accumulated response content, if available.
    ///
    /// Returns `None` if the stream ended before producing a `Final` item
    /// (e.g., client disconnect or timeout).
    pub fn get(&self) -> Option<String> {
        match self.inner.lock() {
            Ok(slot) => slot.clone(),
            Err(poisoned) => {
                tracing::error!("ResponseContent mutex poisoned in get - recovering.");
                poisoned.into_inner().clone()
            }
        }
    }
}

/// Hook for managing streaming request lifecycle.
///
/// Handles timeout/cancellation, tool event emission, and usage tracking.
/// Checked at key points during streaming:
/// - Before each LLM completion call
/// - On each text delta
/// - Before each tool call (emits aura.tool_requested, registers tool_call_id)
/// - After each tool result (adds tool_id to pending_tool_ids)
/// - After each streaming completion (captures usage, emits aura.tool_usage)
///
/// Cancellation happens between operations, not mid-tool execution.
/// MCP cancellation is handled separately via client-level tracking (Arc-based).
#[derive(Clone)]
pub struct StreamingRequestHook {
    /// Everything watching this run.
    hooks: Hooks,
    /// Request ID for event correlation
    request_id: String,
    /// Shared usage state (returned separately for handler access)
    usage_state: UsageState,
    /// Optional per-agent scratchpad budget. When set, the hook feeds the
    /// LLM-reported per-turn input/output tokens into the budget as ground
    /// truth so `remaining()` reflects actual context pressure.
    scratchpad_budget: Option<ContextBudget>,
    /// Model turns this stream has begun.
    turns: Arc<AtomicUsize>,
}

impl StreamingRequestHook {
    /// Create a new streaming request hook for one request.
    pub fn new(
        options: crate::streaming::RunOptions,
        request_id: impl Into<String>,
    ) -> (Self, CancellationToken, UsageState) {
        Self::with_scratchpad_budget(options, request_id, None, HashSet::new())
    }

    /// Like `new`, but additionally wires a scratchpad `ContextBudget` so the
    /// hook can feed LLM-reported per-turn token counts back into the budget
    /// after each completion turn (mirrors what orchestration workers do via
    /// `StreamItem::TurnUsage`).
    pub fn with_scratchpad_budget(
        options: crate::streaming::RunOptions,
        request_id: impl Into<String>,
        scratchpad_budget: Option<ContextBudget>,
        client_tool_names: HashSet<String>,
    ) -> (Self, CancellationToken, UsageState) {
        let (timeout, cancel) = options.into_parts();
        // A caller that supplied one can cancel before the run exists.
        let cancel = cancel.unwrap_or_default();
        let usage_state = UsageState::new();
        let hook = Self {
            hooks: Hooks::new()
                .with(Arc::new(Deadline::new(timeout, cancel.clone())))
                .with(Arc::new(ClientTools::new(client_tool_names))),
            request_id: request_id.into(),
            usage_state: usage_state.clone(),
            scratchpad_budget,
            turns: Arc::default(),
        };
        (hook, cancel, usage_state)
    }

    /// Registers another observer for this run, alongside the deadline and
    /// client-tool concerns the hook starts with.
    #[must_use]
    pub fn with_hook(mut self, hook: Arc<dyn AgentHook>) -> Self {
        self.hooks = self.hooks.with(hook);
        self
    }

    fn should_cancel(&self) -> Option<StopReason> {
        AgentHook::should_cancel(&self.hooks)
    }

    /// Should the SSE event surface (`aura.tool_requested` / `aura.tool_complete`
    /// / `aura.tool_usage`) publish events for `tool_name`?
    ///
    /// Returns `false` for scratchpad exploration tools so single-agent
    /// matches orchestration behavior — orchestration's `ObserverWrapper`
    /// doesn't wrap these tools, so they don't surface in
    /// `aura.orchestrator.tool_call_*` events either.
    ///
    /// Debug override: when `AURA_EMIT_SCRATCHPAD_TOOL_EVENTS` is truthy,
    /// scratchpad tools are *not* suppressed (caller can observe their
    /// lifecycle in the same SSE events as MCP tools).
    ///
    /// Extracted as an associated function so the gating logic is unit
    /// testable without constructing a `CancelSignal` (which is not part of
    /// rig's public API).
    pub(crate) fn should_publish_tool_event(tool_name: &str) -> bool {
        if scratchpad::emit_scratchpad_tool_events_enabled() {
            return true;
        }
        !scratchpad::is_scratchpad_tool(tool_name)
    }

    /// Check and cancel if needed, logging the reason.
    fn check_and_cancel(&self, cancel_sig: CancelSignal, context: &str) {
        let Some(reason) = self.should_cancel() else {
            return;
        };
        // A blown deadline is an operator's problem; the rest are routine.
        match reason {
            StopReason::Deadline { after } => tracing::warn!(
                "Request timeout ({:?}) exceeded during {} - cancelling",
                after,
                context
            ),
            StopReason::External => {
                tracing::info!("Request cancelled externally during {}", context)
            }
            // Raised by `before_turn`, which logs it and ends the run itself, so
            // reaching the cancel path means a hook also reports it here.
            StopReason::ClientTool => {
                tracing::info!("Run yielding to a client tool during {}", context)
            }
        }
        cancel_sig.cancel();
    }
}

// Allow manual_async_fn because we're matching the Rig trait's return type pattern
#[allow(clippy::manual_async_fn)]
impl<M> StreamingPromptHook<M> for StreamingRequestHook
where
    M: CompletionModel,
{
    fn on_completion_call(
        &self,
        prompt: &Message,
        history: &[Message],
        cancel_sig: CancelSignal,
    ) -> impl Future<Output = ()> + Send {
        async move {
            self.usage_state.call_progress.call_starting();
            // Checked before the hooks: a waiting parked call must get its
            // snapshot whatever else is true.
            if let Some(cell) = park_cell_for(&self.request_id)
                && cell.snapshot_if_pending(history, prompt)
            {
                tracing::info!(
                    request_id = %self.request_id,
                    "Parked approval pending — cancelling stream (reason: {})",
                    PARK_CANCEL_REASON
                );
                // `cancel_with_reason` only labels the cancellation; `cancel` stops the run.
                cancel_sig.cancel_with_reason(PARK_CANCEL_REASON);
                cancel_sig.cancel();
                return;
            }

            // A hook ending the run says why, so the log names it. Only a
            // passthrough tool call leaves the marker the streaming layer reads
            // for `finish_reason: "tool_calls"`; another reason ends the run
            // without one.
            if let Some(reason) = self.hooks.before_turn().await {
                tracing::info!("Run ended before the next LLM completion call ({reason:?})");

                cancel_sig.cancel();
                return;
            }

            let turn = self.turns.fetch_add(1, Ordering::Relaxed) + 1;
            emit_from_stream(
                &self.request_id,
                AgentEvent::single_agent(AgentEventPayload::TurnStarted { turn }),
            )
            .await;
            self.check_and_cancel(cancel_sig, "completion call");
        }
    }

    fn on_text_delta(
        &self,
        _text_delta: &str,
        _aggregated_text: &str,
        cancel_sig: CancelSignal,
    ) -> impl Future<Output = ()> + Send {
        async move {
            self.usage_state.call_progress.answering();
            self.check_and_cancel(cancel_sig, "text streaming");
        }
    }

    fn on_tool_call_delta(
        &self,
        _tool_call_id: &str,
        _tool_call_name: Option<&str>,
        _tool_call_delta: &str,
        cancel_sig: CancelSignal,
    ) -> impl Future<Output = ()> + Send {
        async move {
            self.usage_state.call_progress.answering();
            self.check_and_cancel(cancel_sig, "tool call delta");
        }
    }

    fn on_tool_call(
        &self,
        tool_name: &str,
        id: Option<String>,
        args: &str,
        cancel_sig: CancelSignal,
    ) -> impl Future<Output = ()> + Send {
        let tool_name = tool_name.to_string();
        let request_id = self.request_id.clone();
        let tool_call_id = id;
        let args_str = args.to_string();
        // Scratchpad exploration tools are suppressed from the event surface
        // so single-agent matches orchestration behavior. See
        // `should_publish_tool_event` for the rationale and unit tests.
        // Skip the FIFO push + `aura.tool_requested` publish; `on_tool_result`
        // makes the matching skip so push/pop stay symmetric. Cancellation
        // is still checked.
        let publish_event = Self::should_publish_tool_event(&tool_name);
        // The tool count follows the event surface: a suppressed scratchpad
        // read is context management, not a tool call the model made.
        if publish_event {
            self.usage_state.count_tool_call();
        }
        async move {
            // Stash the call id so the park arm can record it on the cell entry.
            if let Some(cell) = park_cell_for(&request_id) {
                cell.set_current_call_id(tool_call_id.clone());
            }

            self.hooks.on_tool_call(&tool_name).await;

            if publish_event {
                let (arguments, unparsed_arguments) = requested_arguments(args_str);

                // Rig 0.28+ passes correct tool_call_id; register for event correlation
                if let Some(id) = &tool_call_id {
                    let id = ToolCallId::new(id);
                    if let Some(run) = queue_owner(&request_id) {
                        run.push_tool_call(id.clone());
                    }
                    emit_from_stream(
                        &request_id,
                        AgentEvent::single_agent(AgentEventPayload::ToolRequested {
                            tool_call_id: id,
                            tool_name: ToolName::new(&tool_name),
                            arguments,
                            unparsed_arguments,
                        }),
                    )
                    .await;
                } else {
                    tracing::warn!(
                        "Tool '{}' called without tool_call_id for request '{}' - event correlation unavailable",
                        tool_name,
                        request_id
                    );
                }
            }

            tracing::debug!(
                "Tool '{}' requested for request '{}' (tool_call_id: {:?})",
                tool_name,
                request_id,
                tool_call_id
            );

            self.check_and_cancel(cancel_sig, &format!("tool call ({})", tool_name));
        }
    }

    fn on_tool_result(
        &self,
        tool_name: &str,
        id: Option<String>,
        _args: &str,
        _result: &str,
        cancel_sig: CancelSignal,
    ) -> impl Future<Output = ()> + Send {
        let tool_name = tool_name.to_string();
        let request_id = self.request_id.clone();
        let tool_call_id = id.clone();
        let had_tool_call_id = id.is_some();
        let usage_state = self.usage_state.clone();
        // Mirror the suppression in `on_tool_call`: skip pop + pending-id
        // tracking for scratchpad tools so the FIFO queue stays symmetric
        // and these tools don't surface in `aura.tool_usage` correlations.
        // Cancellation is still checked.
        let track_event = Self::should_publish_tool_event(&tool_name);

        async move {
            if track_event {
                // Note: error status is NOT set on Rig's execute_tool span here.
                // Tool errors are captured on the child mcp.tool_call span by
                // mcp_tool_execution.rs::record_tool_call_result(), which is the
                // canonical TOOL span for Phoenix.

                // Only pop if on_tool_call pushed (i.e., tool_call_id was Some).
                // This maintains push/pop symmetry and prevents popping IDs belonging
                // to other tool calls when a tool arrives without an ID.
                if had_tool_call_id
                    && let Some(run) = queue_owner(&request_id)
                    && run.pop_tool_call().is_none()
                {
                    tracing::warn!(
                        "Queue desync: pop returned None for tool '{}' on request '{}' \
                         (possible duplicate on_tool_result or Rig version issue)",
                        tool_name,
                        request_id
                    );
                }

                // Add tool_id to pending list for usage association
                // This allows us to correlate tools with the usage snapshot when
                // on_stream_completion_response_finish fires
                if let Some(id) = tool_call_id {
                    usage_state.add_pending_tool_id(ToolCallId::new(id));
                }

                tracing::debug!(
                    "Tool '{}' completed (had_tool_call_id: {})",
                    tool_name,
                    had_tool_call_id
                );
            }

            self.check_and_cancel(cancel_sig, &format!("tool result ({})", tool_name));
        }
    }

    fn on_stream_completion_response_finish(
        &self,
        _prompt: &Message,
        response: &M::StreamingResponse,
        _cancel_sig: CancelSignal,
    ) -> impl Future<Output = ()> + Send
    where
        M::StreamingResponse: GetTokenUsage,
    {
        let usage_state = self.usage_state.clone();
        let request_id = self.request_id.clone();
        let scratchpad_budget = self.scratchpad_budget.clone();

        // Extract usage if the response type supports it
        // StreamingResponse implements GetTokenUsage which has token_usage()
        let usage = response.token_usage();
        let cache_usage = response.cache_token_usage();

        async move {
            if let Some(usage) = usage {
                // Emit aura.tool_usage for pending tools
                // Take pending tool IDs BEFORE store_usage so we know if this is a tool turn
                let tool_ids = usage_state.take_pending_tool_ids();
                let is_tool_turn = !tool_ids.is_empty();

                // Store usage for handler to read at stream end
                // Note: Rig uses input_tokens/output_tokens, we normalize to prompt/completion
                usage_state.store_usage(
                    usage.input_tokens,
                    usage.output_tokens,
                    usage.total_tokens,
                    is_tool_turn,
                );
                if let Some(cache) = cache_usage {
                    usage_state.store_cache_usage(
                        cache.cache_read_input_tokens,
                        cache.cache_creation_input_tokens,
                    );
                }

                // Feed LLM ground-truth into the scratchpad budget so its
                // remaining-budget hints reflect real context pressure (the
                // intercept/extract counters keep their own totals).
                if let Some(ref budget) = scratchpad_budget {
                    budget.set_estimated_used(usage.input_tokens, usage.output_tokens);
                }

                if is_tool_turn {
                    tracing::debug!(
                        "Publishing tool_usage for {} tools: {:?}",
                        tool_ids.len(),
                        tool_ids
                    );
                    emit_from_stream(
                        &request_id,
                        AgentEvent::single_agent(AgentEventPayload::ToolUsage {
                            tool_call_ids: tool_ids,
                            usage: TokenUsage {
                                prompt_tokens: usage.input_tokens.into(),
                                completion_tokens: usage.output_tokens.into(),
                                total_tokens: usage.total_tokens.into(),
                            },
                        }),
                    )
                    .await;
                }

                tracing::info!(
                    request_id = %request_id,
                    prompt_tokens = usage.input_tokens,
                    completion_tokens = usage.output_tokens,
                    total_tokens = usage.total_tokens,
                    cache_read_input_tokens = cache_usage.map(|c| c.cache_read_input_tokens),
                    cache_creation_input_tokens =
                        cache_usage.map(|c| c.cache_creation_input_tokens),
                    "Token usage captured"
                );
            }
        }
    }
}

#[cfg(test)]
mod tests {
    /// MCP reads the tool-call queue under the run id, its only identity, so a
    /// queue filled by another stream of the same run hands a tool call a
    /// sibling's id. Only the stream that *is* the run may fill it.
    mod queue_ownership {
        use super::super::{emit_from_stream, queue_owner};
        use crate::run_context::{RunContext, with_run};
        use aura_events::agent::{AgentEvent, AgentEventPayload};
        use aura_events::{ToolCallId, ToolName};

        fn requested(id: &str) -> AgentEvent {
            AgentEvent::single_agent(AgentEventPayload::ToolRequested {
                tool_call_id: ToolCallId::new(id),
                tool_name: ToolName::new("lookup"),
                arguments: serde_json::json!({}),
                unparsed_arguments: None,
            })
        }

        /// A park-mode worker streams under its task attempt inside the run's
        /// scope, and its tool events must not reach the run as the run's own.
        #[tokio::test]
        async fn only_the_run_s_own_stream_sends_it_tool_events() {
            let id = crate::run_context::named_run_id("req_1").to_string();
            let (run, mut events) = RunContext::channel(id.parse().unwrap());
            with_run(run, async {
                emit_from_stream(&format!("{id}:task:0:attempt:1"), requested("worker")).await;
                emit_from_stream(&id, requested("own")).await;
            })
            .await;

            let first = events.try_recv().expect("the run's own event arrives");
            assert!(
                matches!(
                    &first.payload,
                    AgentEventPayload::ToolRequested { tool_call_id, .. }
                        if tool_call_id.as_str() == "own"
                ),
                "the worker's event reached the run: {first:?}"
            );
            assert!(events.try_recv().is_err(), "nothing else reaches the run");
        }

        #[tokio::test]
        async fn the_run_s_own_stream_owns_the_queue() {
            let id = crate::run_context::named_run_id("req_1");
            let run = RunContext::detached(id);
            let owned = with_run(run, async { queue_owner(&id.to_string()).is_some() }).await;
            assert!(owned);
        }

        /// An orchestration worker streams under its task attempt.
        #[tokio::test]
        async fn a_worker_s_stream_owns_no_queue() {
            let id = crate::run_context::named_run_id("req_1");
            let run = RunContext::detached(id);
            let owned = with_run(run, async {
                queue_owner(&format!("{id}:task:0:attempt:1")).is_some()
            })
            .await;
            assert!(
                !owned,
                "a stream that is not the run leaves its queue alone"
            );
        }

        #[tokio::test]
        async fn no_run_owns_nothing() {
            assert!(queue_owner("req_1").is_none());
        }
    }

    use super::*;
    use std::time::Duration;

    /// A hook a caller registers has to be asked alongside the ones the hook
    /// starts with, or the registration is decorative.
    #[test]
    fn a_registered_hook_is_asked() {
        struct AlwaysCancel;

        #[async_trait::async_trait]
        impl AgentHook for AlwaysCancel {
            fn should_cancel(&self) -> Option<StopReason> {
                Some(StopReason::External)
            }
        }

        let (hook, _cancel, _usage) = StreamingRequestHook::new(
            crate::streaming::RunOptions::bounded(Some(Duration::from_secs(300))),
            "req_registered",
        );
        assert!(
            hook.should_cancel().is_none(),
            "nothing has asked for cancellation yet"
        );

        let hook = hook.with_hook(Arc::new(AlwaysCancel));
        assert!(hook.should_cancel().is_some());
    }

    #[test]
    fn test_streaming_request_hook_creation() {
        let (hook, _tx, _usage_state) = StreamingRequestHook::new(
            crate::streaming::RunOptions::bounded(Some(Duration::from_secs(60))),
            "test_req_1",
        );
        assert!(hook.should_cancel().is_none());
        assert_eq!(hook.request_id, "test_req_1");
    }

    // ---------------------------------------------------------------------
    // Park-cell registry
    // ---------------------------------------------------------------------

    #[tokio::test]
    async fn park_cell_registration_isolates_keys_and_removes_on_drop() {
        let cell_a = Arc::new(BlockedCell::default());
        let cell_b = Arc::new(BlockedCell::default());
        let key_a = format!("park_reg_{}", uuid::Uuid::new_v4().simple());
        let key_b = format!("park_reg_{}", uuid::Uuid::new_v4().simple());

        assert!(park_cell_for(&key_a).is_none());
        let reg_a = ParkCellRegistration::new(&key_a, cell_a.clone());
        let reg_b = ParkCellRegistration::new(&key_b, cell_b.clone());

        park_cell_for(&key_a)
            .expect("registered cell")
            .push(crate::orchestration::PendingCall {
                decision_id: crate::hitl::DecisionId::generate(),
                tool_name: "kubectl_apply".to_string(),
                arguments: serde_json::json!({}),
                call_id: "call_1".to_string(),
            });
        assert!(cell_b.is_empty(), "keys are isolated");

        drop(reg_a);
        assert!(
            park_cell_for(&key_a).is_none(),
            "a dropped registration is gone"
        );
        assert!(park_cell_for(&key_b).is_some(), "the sibling survives");
        drop(reg_b);
    }

    #[test]
    fn test_external_cancellation() {
        let (hook, cancel, _usage_state) = StreamingRequestHook::new(
            crate::streaming::RunOptions::bounded(Some(Duration::from_secs(60))),
            "test_req_2",
        );
        assert!(hook.should_cancel().is_none());

        cancel.cancel();
        assert!(hook.should_cancel().is_some());
    }

    #[test]
    fn test_timeout_detection() {
        // Create hook with very short timeout
        let (hook, _tx, _usage_state) = StreamingRequestHook::new(
            crate::streaming::RunOptions::bounded(Some(Duration::from_millis(1))),
            "test_req_3",
        );

        // Wait for timeout
        std::thread::sleep(Duration::from_millis(5));
        assert!(hook.should_cancel().is_some());
    }

    #[test]
    fn test_usage_state_creation() {
        let (_hook, _tx, usage_state) = StreamingRequestHook::new(
            crate::streaming::RunOptions::bounded(Some(Duration::from_secs(60))),
            "test_req_4",
        );

        // Initially all zeros
        let (prompt, completion, total) = usage_state.get_final_usage();
        assert_eq!(prompt, 0);
        assert_eq!(completion, 0);
        assert_eq!(total, 0);
        assert_eq!(usage_state.get_tool_completion_tokens(), 0);
    }

    #[test]
    fn test_usage_state_store_and_retrieve() {
        let usage_state = UsageState::new();

        usage_state.store_usage(1000, 200, 1200, false);

        let (prompt, completion, total) = usage_state.get_final_usage();
        assert_eq!(prompt, 1000);
        assert_eq!(completion, 200);
        assert_eq!(total, 1200);
        assert_eq!(usage_state.get_tool_completion_tokens(), 0);
    }

    #[test]
    fn test_usage_state_accumulate_aggregates_prompt_and_completion() {
        let usage_state = UsageState::new();

        // Multiple calls (as orchestration emits across planning/workers/synthesis)
        usage_state.accumulate_usage(100, 50);
        usage_state.accumulate_usage(400, 200);
        usage_state.accumulate_usage(250, 75);

        let (prompt, completion, total) = usage_state.get_final_usage();
        assert_eq!(prompt, 750, "prompt should be the sum of all inputs");
        assert_eq!(
            completion, 325,
            "completion should be the sum of all outputs"
        );
        assert_eq!(total, 1075);
    }

    #[test]
    fn test_store_usage_accumulates_billed_and_tracks_last_turn() {
        let usage_state = UsageState::new();

        // Multi-turn single-agent loop: prompt grows each turn, final turn is
        // the response after a tool turn.
        usage_state.store_usage(1000, 80, 0, true); // tool turn
        usage_state.store_usage(1300, 250, 0, false); // final response turn

        // Billed usage sums every turn's input and output.
        let (prompt, completion, total) = usage_state.get_final_usage();
        assert_eq!(prompt, 2300, "billed prompt = sum of all turn inputs");
        assert_eq!(
            completion, 330,
            "billed completion = sum of all turn outputs"
        );
        assert_eq!(total, 2630);

        // Context occupancy reflects only the latest turn.
        assert_eq!(
            usage_state.get_context_usage(),
            (1300, 250),
            "context usage = most recent turn's input/output"
        );
    }

    #[test]
    fn test_accumulate_usage_leaves_context_usage_zero() {
        // Orchestration path: billed usage accrues, but context occupancy stays
        // zero so the single-agent context_usage emission is correctly skipped.
        let usage_state = UsageState::new();
        usage_state.accumulate_usage(5000, 200);
        usage_state.accumulate_usage(8000, 400);

        assert_eq!(usage_state.get_final_usage(), (13_000, 600, 13_600));
        assert_eq!(usage_state.get_context_usage(), (0, 0));
    }

    #[test]
    fn test_usage_state_accumulate_marks_initialized() {
        let usage_state = UsageState::new();
        // Before any usage, get_final_usage returns 0 — handler would skip aura.usage.
        assert_eq!(usage_state.get_final_usage(), (0, 0, 0));

        usage_state.accumulate_usage(500, 100);
        let (prompt, _, _) = usage_state.get_final_usage();
        assert!(
            prompt > 0,
            "handler uses prompt > 0 to gate aura.usage emission"
        );
    }

    #[test]
    fn test_cache_usage_accumulates_and_is_none_until_reported() {
        let usage_state = UsageState::new();
        assert_eq!(
            usage_state.get_cache_usage(),
            None,
            "no cache usage reported yet — event must omit the fields"
        );

        // Turn 1: cold cache — everything written. Turn 2: full read-back.
        usage_state.store_cache_usage(0, 18_000);
        usage_state.store_cache_usage(18_000, 500);

        assert_eq!(usage_state.get_cache_usage(), Some((18_000, 18_500)));
    }

    #[test]
    fn test_usage_state_pending_tool_ids() {
        let usage_state = UsageState::new();

        usage_state.add_pending_tool_id(ToolCallId::new("call_abc"));
        usage_state.add_pending_tool_id(ToolCallId::new("call_def"));

        let tool_ids = usage_state.take_pending_tool_ids();
        assert_eq!(tool_ids, vec!["call_abc", "call_def"]);

        // After take, list should be empty
        let tool_ids = usage_state.take_pending_tool_ids();
        assert!(tool_ids.is_empty());
    }

    #[test]
    fn test_usage_state_shared_between_clones() {
        let (_hook, _tx, usage_state) = StreamingRequestHook::new(
            crate::streaming::RunOptions::bounded(Some(Duration::from_secs(60))),
            "test_req_5",
        );
        let usage_state_clone = usage_state.clone();

        // Modify through original (tool turn)
        usage_state.store_usage(500, 100, 600, true);

        // Read through clone - should see the same values including tool completion
        let (prompt, completion, total) = usage_state_clone.get_final_usage();
        assert_eq!(prompt, 500);
        assert_eq!(completion, 100);
        assert_eq!(total, 600);
        assert_eq!(usage_state_clone.get_tool_completion_tokens(), 100);
    }

    #[test]
    fn test_pending_tool_ids_capacity_limit() {
        let usage_state = UsageState::new();

        // Fill to capacity
        for i in 0..MAX_PENDING_TOOL_IDS {
            usage_state.add_pending_tool_id(ToolCallId::new(format!("call_{}", i)));
        }

        // Add one more - should drop oldest
        usage_state.add_pending_tool_id(ToolCallId::new("call_overflow"));

        let tool_ids = usage_state.take_pending_tool_ids();
        assert_eq!(tool_ids.len(), MAX_PENDING_TOOL_IDS);
        assert_eq!(tool_ids[0], "call_1"); // First one was dropped
        assert_eq!(tool_ids[MAX_PENDING_TOOL_IDS - 1], "call_overflow");
    }

    #[test]
    fn test_response_content_set_and_get() {
        let rc = ResponseContent::new();
        assert!(rc.get().is_none());

        rc.set("Hello, world!".to_string());
        assert_eq!(rc.get().as_deref(), Some("Hello, world!"));
    }

    #[test]
    fn test_response_content_shared_between_clones() {
        let rc = ResponseContent::new();
        let clone = rc.clone();

        rc.set("response text".to_string());
        assert_eq!(clone.get().as_deref(), Some("response text"));
    }

    #[test]
    fn test_response_content_overwrites() {
        let rc = ResponseContent::new();
        rc.set("first".to_string());
        rc.set("second".to_string());
        assert_eq!(rc.get().as_deref(), Some("second"));
    }

    #[test]
    fn test_with_scratchpad_budget_none_matches_new() {
        let (hook_a, _, _) = StreamingRequestHook::new(
            crate::streaming::RunOptions::bounded(Some(Duration::from_secs(60))),
            "req_a",
        );
        let (hook_b, _, _) = StreamingRequestHook::with_scratchpad_budget(
            crate::streaming::RunOptions::bounded(Some(Duration::from_secs(60))),
            "req_b",
            None,
            HashSet::new(),
        );
        // Both hooks should report no scratchpad budget.
        assert!(hook_a.scratchpad_budget.is_none());
        assert!(hook_b.scratchpad_budget.is_none());
    }

    #[test]
    fn test_with_scratchpad_budget_stores_budget() {
        use crate::scratchpad::TiktokenCounter;
        let counter = Arc::new(TiktokenCounter::default_counter());
        let budget = ContextBudget::new(
            &crate::metrics::AgentLabels::main("test"),
            128_000,
            0.20,
            0,
            counter,
        );
        let (hook, _, _) = StreamingRequestHook::with_scratchpad_budget(
            crate::streaming::RunOptions::bounded(Some(Duration::from_secs(60))),
            "req_with_budget",
            Some(budget.clone()),
            HashSet::new(),
        );
        let stored = hook
            .scratchpad_budget
            .as_ref()
            .expect("budget must be stored");
        // Mutate the original; the hook's clone shares atomics so it sees the change.
        budget.record_intercepted(123);
        let (intercepted, _) = stored.scratchpad_usage();
        assert_eq!(
            intercepted, 123,
            "hook's budget must share state with caller's"
        );
    }

    // ---------------------------------------------------------------------
    // Scratchpad-tool event suppression
    //
    // `on_tool_call` and `on_tool_result` consult
    // `should_publish_tool_event` before pushing/popping the FIFO queue or
    // publishing `aura.tool_*` events. Rig's `CancelSignal::new` is private
    // so we can't drive the hook methods end-to-end from a unit test —
    // instead we lock in the gating predicate and verify it's wired to the
    // canonical `is_scratchpad_tool` set.
    // ---------------------------------------------------------------------

    #[test]
    fn should_publish_tool_event_suppresses_every_scratchpad_tool() {
        // Loops over the canonical set so the test auto-tracks any add /
        // rename / remove in `scratchpad/tools.rs::all_tool_definitions()`.
        for def in scratchpad::all_tool_definitions() {
            assert!(
                !StreamingRequestHook::should_publish_tool_event(&def.name),
                "scratchpad tool '{}' must NOT publish to the SSE event surface",
                def.name,
            );
        }
    }

    #[test]
    fn should_publish_tool_event_allows_mcp_tool_names() {
        // Representative MCP tools from the integration suites — none of
        // these are in the scratchpad set, so all should publish.
        for name in [
            "list_pipelines",
            "group_logs_by_field",
            "get_log_histogram",
            "sp_get_large_json",
            "search_repositories",
            "get_current_time",
        ] {
            assert!(
                StreamingRequestHook::should_publish_tool_event(name),
                "MCP tool '{name}' should publish to the SSE event surface",
            );
        }
    }

    #[test]
    fn should_publish_tool_event_is_case_sensitive() {
        // `is_scratchpad_tool` lookup is exact-name (matches Tool::NAME),
        // so case-mismatched names are NOT suppressed. Lock that in so a
        // future case-insensitive change doesn't silently widen suppression
        // to MCP tools that happen to share a case-folded prefix.
        assert!(StreamingRequestHook::should_publish_tool_event("HEAD"));
        assert!(StreamingRequestHook::should_publish_tool_event("Head"));
        assert!(StreamingRequestHook::should_publish_tool_event("head_x"));
    }

    #[test]
    fn should_publish_tool_event_handles_edge_cases() {
        // Empty / whitespace / punctuation should not match any scratchpad
        // tool name and so should publish (matches MCP-tool default).
        assert!(StreamingRequestHook::should_publish_tool_event(""));
        assert!(StreamingRequestHook::should_publish_tool_event(" "));
        assert!(StreamingRequestHook::should_publish_tool_event("head "));
        assert!(StreamingRequestHook::should_publish_tool_event(" head"));
    }

    #[test]
    fn test_usage_state_zero_tokens() {
        // Verify zero-token responses are handled correctly
        let usage_state = UsageState::new();

        usage_state.store_usage(0, 0, 0, false);

        let (prompt, completion, total) = usage_state.get_final_usage();
        assert_eq!(prompt, 0);
        assert_eq!(completion, 0);
        assert_eq!(total, 0);
        assert_eq!(usage_state.get_tool_completion_tokens(), 0);
    }

    #[test]
    fn test_multi_turn_billed_and_context_tracking() {
        // Multi-turn tool-call scenario within a SINGLE request:
        // Turn 1: LLM calls a tool, Turn 2: another tool, Turn 3: final text.
        // Billed usage sums every turn; context occupancy follows the latest turn.
        let usage_state = UsageState::new();

        // Turn 1: tool call. prompt=5000 (history + system + user), completion=50.
        usage_state.store_usage(5000, 50, 5050, true);
        assert_eq!(usage_state.get_final_usage(), (5000, 50, 5050));
        assert_eq!(usage_state.get_context_usage(), (5000, 50));
        assert_eq!(usage_state.get_tool_completion_tokens(), 50);

        // Turn 2: another tool call. prompt grows to 7000 as the context fills.
        usage_state.store_usage(7000, 60, 7060, true);
        assert_eq!(
            usage_state.get_final_usage(),
            (12_000, 110, 12_110),
            "billed = (5000+7000, 50+60)"
        );
        assert_eq!(
            usage_state.get_context_usage(),
            (7000, 60),
            "context follows the most recent turn"
        );
        assert_eq!(usage_state.get_tool_completion_tokens(), 110);

        // Turn 3: final response (no tool call). prompt=9000.
        usage_state.store_usage(9000, 200, 9200, false);
        assert_eq!(
            usage_state.get_final_usage(),
            (21_000, 310, 21_310),
            "billed = (5000+7000+9000, 50+60+200)"
        );
        assert_eq!(
            usage_state.get_context_usage(),
            (9000, 200),
            "final turn defines context-window occupancy"
        );
        assert_eq!(
            usage_state.get_tool_completion_tokens(),
            110,
            "tool completion unchanged after the final response turn"
        );
    }

    #[test]
    fn arguments_that_parse_carry_no_text() {
        let (arguments, unparsed) = requested_arguments(r#"{"path":"/mock"}"#.to_owned());
        assert_eq!(arguments, serde_json::json!({ "path": "/mock" }));
        assert_eq!(unparsed, None);
    }

    /// A provider can cut arguments short. The event still gets an object,
    /// and the text the provider sent is kept alongside it.
    #[test]
    fn arguments_that_do_not_parse_keep_their_text() {
        let (arguments, unparsed) = requested_arguments(r#"{"path":"/mo"#.to_owned());
        assert_eq!(arguments, serde_json::json!({}));
        assert_eq!(unparsed.as_deref(), Some(r#"{"path":"/mo"#));
    }

    mod billed_usage {
        use super::super::{BilledUsage, CacheSplit, UsageState, resolve_billed_usage};
        use crate::provider_agent::FinalResponseInfo;
        use aura_events::{TokenCount, TokenUsage};

        fn response(input: u64, output: u64, cache: Option<(u64, u64)>) -> FinalResponseInfo {
            FinalResponseInfo {
                content: "the answer".to_owned(),
                usage: rig::completion::Usage {
                    input_tokens: input,
                    output_tokens: output,
                    total_tokens: input + output,
                },
                cache_usage: cache.map(|(read, creation)| rig::completion::CacheUsage {
                    cache_read_input_tokens: read,
                    cache_creation_input_tokens: creation,
                }),
            }
        }

        fn billed(prompt: u64, completion: u64, cache: Option<(u64, u64)>) -> BilledUsage {
            BilledUsage {
                usage: TokenUsage {
                    prompt_tokens: TokenCount::new(prompt),
                    completion_tokens: TokenCount::new(completion),
                    total_tokens: TokenCount::new(prompt + completion),
                },
                cache: cache.map(|(read, creation)| CacheSplit {
                    read: TokenCount::new(read),
                    creation: TokenCount::new(creation),
                }),
            }
        }

        /// The hook never sees a tool turn that has no text, so its total is
        /// too low. The final response's usage counts every turn, so it wins,
        /// and its cache split is used with it.
        #[test]
        fn the_final_response_wins_over_the_hooks_under_count() {
            let usage_state = UsageState::new();
            usage_state.store_usage(7_000, 200, 7_200, false);
            usage_state.store_cache_usage(3_000, 500);

            assert_eq!(
                resolve_billed_usage(
                    Some(&response(12_000, 250, Some((9_000, 2_000)))),
                    &usage_state
                ),
                billed(12_000, 250, Some((9_000, 2_000)))
            );
        }

        /// When the final response reports no prompt tokens, the hook's totals
        /// and its cache split are used.
        #[test]
        fn a_response_reporting_zero_leaves_the_hooks_totals() {
            let usage_state = UsageState::new();
            usage_state.accumulate_usage(5_000, 200);
            usage_state.accumulate_usage(8_000, 400);
            usage_state.store_cache_usage(4_000, 1_000);

            assert_eq!(
                resolve_billed_usage(Some(&response(0, 0, None)), &usage_state),
                billed(13_000, 600, Some((4_000, 1_000)))
            );
        }

        /// A run that ended before its final response has only what the
        /// hook recorded.
        #[test]
        fn no_final_response_leaves_the_hooks_totals() {
            let usage_state = UsageState::new();
            usage_state.store_usage(1_500, 100, 1_600, false);

            assert_eq!(
                resolve_billed_usage(None, &usage_state),
                billed(1_500, 100, None)
            );
        }

        /// The cache split always comes from the same source as the totals, so
        /// the cached tokens are always part of the prompt tokens reported with
        /// them. Here the final response wins and reports no split, so the
        /// result has none, even though the hook recorded one.
        #[test]
        fn the_cache_split_comes_from_the_totals_source() {
            let usage_state = UsageState::new();
            usage_state.store_usage(4_000, 150, 4_150, false);
            usage_state.store_cache_usage(3_000, 500);

            assert_eq!(
                resolve_billed_usage(Some(&response(12_000, 250, None)), &usage_state).cache,
                None,
                "the response's own split, even when it reports none"
            );
        }
    }
}

#[cfg(test)]
mod usage_counter_tests {
    use super::UsageState;

    #[test]
    fn only_a_counted_call_is_a_turn_and_tool_calls_count_separately() {
        let usage = UsageState::new();
        assert_eq!((usage.llm_turns(), usage.tool_calls()), (0, 0));
        usage.store_usage(10, 5, 15, false);
        usage.accumulate_usage(30, 5);
        assert_eq!(usage.llm_turns(), 0, "neither usage path is a call count");
        usage.count_turn();
        usage.count_turn();
        usage.count_tool_call();
        assert_eq!((usage.llm_turns(), usage.tool_calls()), (2, 1));
    }
}
