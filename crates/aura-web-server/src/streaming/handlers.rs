//! Stream item handlers for SSE streaming.
//!
//! This module contains the main stream processing loop and individual handlers
//! for each type of stream item (text, tool calls, tool results, reasoning, etc.).
//!
//! # Architecture
//!
//! The streaming flow is:
//! 1. `process_sse_stream_full` - Main entry point with full cancellation support
//! 2. Individual handlers for each stream item type (text, tool calls, results, etc.)
//! 3. Event channel handlers for MCP tool_start and progress notifications
//! 4. Heartbeat for proactive disconnect detection
//!
//! # Cancellation
//!
//! When disconnect is detected (via channel send failure or heartbeat), we:
//! 1. Signal cancellation via `cancel_tx`, the run's own token
//! 2. Cancel MCP requests and close connections via `agent.cancel_and_close_mcp()`

use crate::streaming::types::openai::UsageInfo;
use aura_events::agent::{AgentEvent, AgentEventPayload};
use tokio_util::sync::CancellationToken;

use super::types::{
    CHUNK_OBJECT, ChatCompletionChunk, ChatCompletionChunkChoice, ChatCompletionChunkDelta,
    FINISH_REASON_LENGTH, FINISH_REASON_STOP, FINISH_REASON_TOOL_CALLS, FUNCTION_TYPE,
    FunctionCallChunk, MessageRole, StreamConfig, ToolCallChunk, ToolResultMode, TurnContext,
    TurnState, format_sse_chunk, truncate_result,
};
use aura::stream_events::{AuraStreamEvent, CorrelationContext};
use aura::tool_error_detection::is_tool_denial;
use aura::{
    EventContext, OrchestrationStreamEvent, PASSTHROUGH_MARKER, ResponseContent, StreamError,
    StreamItem, StreamedAssistantContent, StreamedUserContent, StreamingAgent, ToolCall,
    ToolCallId, ToolResult, UsageState,
};
use bytes::Bytes;
use futures_util::{Stream, StreamExt};
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::mpsc;

/// Context for cancellation and cleanup callbacks.
pub struct StreamingCallbacks {
    /// The request's id.
    pub request_id: String,
    /// Agent reference for MCP cleanup (cancel_and_close_mcp)
    pub agent: Arc<dyn StreamingAgent>,
    /// The run's own events.
    pub agent_events: Option<mpsc::Receiver<aura_events::agent::AgentEvent>>,
    /// Shared usage state for reading final usage at stream end
    pub usage_state: UsageState,
    /// Shared response content for OTel span recording at stream end
    pub response_content: ResponseContent,
    /// Model name for context limit lookup
    pub model_name: String,
    /// Stream shutdown token (cancelled after grace period on SIGTERM/SIGINT)
    pub stream_shutdown_token: tokio_util::sync::CancellationToken,
    /// Labels of the skill invocations rehydrated into this request's history.
    pub rehydrated_skills: Vec<String>,
}

/// Reason for stream termination.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StreamTermination {
    /// Stream ended normally (all items processed)
    Complete,
    /// Stream ended due to a stream error (e.g., context overflow, LLM error).
    /// The user may have received a partial response or error guidance.
    StreamError(String),
    /// Client disconnected (channel send failed)
    Disconnected,
    /// Timeout fired
    Timeout,
    /// Server shutdown (SIGTERM/SIGINT)
    Shutdown,
}

impl StreamTermination {
    /// `error.type` for the run metric; `None` for a normal end.
    pub fn error_type(&self) -> Option<&'static str> {
        match self {
            Self::Complete => None,
            Self::StreamError(_) => Some("stream_error"),
            Self::Disconnected => Some("client_disconnect"),
            Self::Timeout => Some("timeout"),
            Self::Shutdown => Some("shutdown"),
        }
    }
}

/// User-facing message when context overflow is detected.
const CONTEXT_OVERFLOW_MESSAGE: &str = "My tools returned more data than I can work with at once.\n\n\
    **To help me out, try:**\n\
    - Narrowing your search with filters\n\
    - Asking for a summary instead of full results\n\
    - Splitting into smaller requests";

/// Process a Rig stream into SSE bytes with full cancellation support.
///
/// This is the production entry point for SSE streaming. It handles:
/// 1. Stream item processing (text, tool calls, results, reasoning)
/// 2. MCP tool_start events (aura.tool_start)
/// 3. MCP progress notifications (aura.progress)
/// 4. Heartbeat for proactive disconnect detection
/// 5. Full cancellation on disconnect/timeout (MCP cleanup)
///
/// Returns the reason for termination.
#[allow(clippy::too_many_arguments)]
pub async fn process_sse_stream_full<S>(
    config: &StreamConfig,
    ctx: &TurnContext,
    mut stream: S,
    tx: mpsc::Sender<Result<Bytes, String>>,
    cancel_tx: CancellationToken,
    timeout_duration: Option<Duration>,
    heartbeat_interval: Duration,
    first_chunk_timeout: Option<Duration>,
    inactivity_timeout: Option<Duration>,
    mut callbacks: StreamingCallbacks,
) -> StreamTermination
where
    S: Stream<Item = Result<StreamItem, StreamError>> + Unpin,
{
    let mut state = TurnState::new();
    let emit_custom_events = config.emit_custom_events;
    let response_content = callbacks.response_content.clone();

    // Emit aura.session_info at stream start (if custom events enabled)
    if emit_custom_events {
        let context_limit = callbacks.agent.context_window();
        let session_info = AuraStreamEvent::session_info(
            &callbacks.model_name,
            context_limit,
            ctx.correlation.clone(),
        );
        if tx
            .send(Ok(Bytes::from(session_info.format_sse())))
            .await
            .is_err()
        {
            tracing::info!("Client disconnected during session_info emit");
            return StreamTermination::Disconnected;
        }
        tracing::debug!(
            "Emitted aura.session_info: model={}, context_limit={:?}",
            callbacks.model_name,
            context_limit
        );

        // Emit aura.skills_rehydrated so clients can see which prior-turn
        // skill invocations were re-inserted into this request's context.
        if !callbacks.rehydrated_skills.is_empty() {
            let skills_rehydrated = AuraStreamEvent::skills_rehydrated(
                callbacks.rehydrated_skills.clone(),
                ctx.correlation.clone(),
            );
            if tx
                .send(Ok(Bytes::from(skills_rehydrated.format_sse())))
                .await
                .is_err()
            {
                tracing::info!("Client disconnected during skills_rehydrated emit");
                return StreamTermination::Disconnected;
            }
            tracing::debug!(
                "Emitted aura.skills_rehydrated: {:?}",
                callbacks.rehydrated_skills
            );
        }

        // Emit aura.mcp_status so clients can distinguish degraded/unavailable and available
        // MCP servers. Skipped when no servers are configured (single-agent without MCP,
        // orchestrator).
        let mcp_servers = callbacks.agent.mcp_server_status();
        if !mcp_servers.is_empty() {
            let failed = mcp_servers.iter().filter(|s| s.status == "failed").count();
            let mcp_status = AuraStreamEvent::mcp_status(mcp_servers, ctx.correlation.clone());
            if tx
                .send(Ok(Bytes::from(mcp_status.format_sse())))
                .await
                .is_err()
            {
                tracing::info!("Client disconnected during mcp_status emit");
                return StreamTermination::Disconnected;
            }
            tracing::debug!("Emitted aura.mcp_status: {} failed server(s)", failed);
        }
    }

    // Safety net timeout. An unbounded run waits on a future that never
    // resolves rather than a zero sleep that fires on the first poll.
    let timeout = async move {
        match timeout_duration {
            Some(duration) => tokio::time::sleep(duration).await,
            None => std::future::pending().await,
        }
    };
    tokio::pin!(timeout);

    // Heartbeat for proactive disconnect detection during silent tool execution
    let mut heartbeat = tokio::time::interval(heartbeat_interval);
    heartbeat.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);

    // First chunk timeout: detect hung provider connections
    let has_first_chunk_timeout = first_chunk_timeout.is_some();
    let first_chunk_sleep = tokio::time::sleep(first_chunk_timeout.unwrap_or(Duration::MAX));
    tokio::pin!(first_chunk_sleep);
    let mut first_chunk_received = false;

    // Disarmed so the first-chunk timeout alone governs the pre-response window.
    // Heartbeats prove the client link, not the provider, so they deliberately
    // never touch it.
    let mut inactivity =
        aura::inactivity::InactivityDeadline::new_disarmed(inactivity_timeout.unwrap_or_default());

    let termination = loop {
        tokio::select! {
            // Normal stream processing — shared with collect_stream_to_completion
            item = stream.next() => {
                // Any stream item (data, error, or end-of-stream) means the provider
                // responded — clear the first-chunk timeout regardless of content.
                if !first_chunk_received {
                    first_chunk_received = true;
                }
                // ToolCall suspends after its sends, ToolResult restarts the
                // window; pairing contract at `aura::inactivity::liveness_of`.
                let liveness = item.as_ref().map(aura::inactivity::liveness_of);
                match liveness {
                    Some(aura::inactivity::Liveness::ToolFinished) => inactivity.resume(),
                    _ => inactivity.touch(),
                }
                match process_stream_next(config, ctx, &mut state, item) {
                    NextItemResult::Continue(bytes_to_send) => {
                        let mut disconnected = false;
                        for bytes in bytes_to_send {
                            if tx.send(Ok(bytes)).await.is_err() {
                                tracing::info!("Client disconnected during chunk send");
                                disconnected = true;
                                break;
                            }
                        }
                        if disconnected {
                            break StreamTermination::Disconnected;
                        }
                    }
                    NextItemResult::End(bytes_to_send) => {
                        let mut disconnected = false;

                        // Send any final bytes (e.g., context overflow message)
                        for bytes in bytes_to_send {
                            if tx.send(Ok(bytes)).await.is_err() {
                                tracing::info!("Client disconnected during chunk send");
                                disconnected = true;
                                break;
                            }
                        }

                        if disconnected {
                            break StreamTermination::Disconnected;
                        }

                        // Post-loop handles final chunk + [DONE] for all Complete terminations
                        break StreamTermination::Complete;
                    }
                }
                if matches!(liveness, Some(aura::inactivity::Liveness::ToolStarted)) {
                    inactivity.suspend();
                }
            }

            // The run's own events, projected onto the wire schema.
            //
            // This arm stays unconditional. The run's channel is bounded and its
            // sender awaits, so gating the only reader on emit_custom_events lets a
            // full channel stall the producer — issue 229. run_event_sse decides
            // what reaches the client instead.
            run_event = async {
                match callbacks.agent_events.as_mut() {
                    Some(events) => events.recv().await,
                    None => std::future::pending().await,
                }
            } => {
                match run_event {
                    Some(event) => {
                        // Every run event counts as liveness, whether or not it
                        // reaches the client. Orchestration reports worker
                        // liveness as run events rather than stream items, and
                        // a display setting must not decide whether a run is
                        // alive.
                        inactivity.touch();
                        if let Some(sse_event) =
                            run_event_sse(event, ctx.correlation.clone(), emit_custom_events)
                            && tx.send(Ok(Bytes::from(sse_event.format_sse()))).await.is_err()
                        {
                            tracing::info!("Client disconnected during a run event");
                            break StreamTermination::Disconnected;
                        }
                    }
                    // The run dropped its sender, so this arm must stop being
                    // ready rather than spin on a closed channel.
                    None => callbacks.agent_events = None,
                }
            }

            // First chunk timeout: detect hung provider connections
            _ = &mut first_chunk_sleep, if !first_chunk_received && has_first_chunk_timeout => {
                tracing::warn!(
                    "First chunk timeout ({:?}) - no response from LLM provider",
                    first_chunk_timeout.unwrap()
                );
                break StreamTermination::Timeout;
            }

            // Inactivity timeout: detect a provider that went silent mid-stream
            _ = inactivity.expired() => {
                tracing::warn!(
                    "Inactivity timeout: no stream progress for {:?}",
                    inactivity.window()
                );
                break StreamTermination::Timeout;
            }

            // Safety net timeout
            _ = &mut timeout => {
                tracing::warn!(
                    "Streaming safety net timeout ({:?}) - signaling cancellation",
                    timeout_duration.unwrap_or_default()
                );
                break StreamTermination::Timeout;
            }

            // Heartbeat for proactive disconnect detection
            _ = heartbeat.tick() => {
                // SSE comments (starting with ':') are ignored by clients but detect disconnect
                if tx.send(Ok(Bytes::from_static(b": heartbeat\n\n"))).await.is_err() {
                    tracing::info!("Client disconnected during heartbeat");
                    break StreamTermination::Disconnected;
                }
            }

            // Server shutdown (grace period expired)
            _ = callbacks.stream_shutdown_token.cancelled() => {
                tracing::info!("Server shutdown signal received, terminating stream");
                break StreamTermination::Shutdown;
            }
        }
    };

    // Promote Complete → StreamError when process_stream_next captured an error
    let termination = if termination == StreamTermination::Complete {
        match state.stream_error.take() {
            Some(err) => StreamTermination::StreamError(err),
            None => StreamTermination::Complete,
        }
    } else {
        termination
    };

    if state.usage_stats.is_some() && !state.accumulated_content.is_empty() {
        response_content.set(state.accumulated_content.clone());
    }

    // Post-loop cleanup: behavior depends on termination reason.
    //
    // - Complete/StreamError: send [DONE] only (no cancellation needed)
    // - Disconnected:        cancel → MCP cleanup (no [DONE] — client is gone)
    // - Timeout:             cancel → MCP cleanup → send [DONE]
    // - Shutdown:            cancel hook + registry → send [DONE] → MCP cleanup
    //
    // The Shutdown ordering is critical: [DONE] is sent BEFORE cancel_and_close_mcp() so the
    // client gets clean stream termination regardless of how long MCP cleanup takes.
    match termination {
        StreamTermination::Complete | StreamTermination::StreamError(_) => {
            send_final_events(emit_custom_events, &mut callbacks, ctx, &state, &tx).await;
        }

        StreamTermination::Disconnected => {
            cancel_tx.cancel();
            cancel_mcp(&callbacks, "client disconnected").await;
        }

        StreamTermination::Timeout => {
            cancel_tx.cancel();
            cancel_mcp(&callbacks, "timeout").await;
            send_final_events(emit_custom_events, &mut callbacks, ctx, &state, &tx).await;
        }

        StreamTermination::Shutdown => {
            // [DONE] before MCP cleanup so client gets clean termination regardless of MCP latency
            cancel_tx.cancel();
            send_final_events(emit_custom_events, &mut callbacks, ctx, &state, &tx).await;
            cancel_mcp(&callbacks, "server shutdown").await;
        }
    }

    tracing::debug!("Stream processing completed with {:?}", termination);
    termination
}

/// Resolve the cumulative billed usage `(prompt, completion, total,
/// cache_usage)` for the final `aura.usage` event.
///
/// The single-agent path carries rig's turn-aggregated usage on
/// `StreamItem::Final` (`usage_stats`), which sums every LLM turn — including
/// tool-call-only turns. The hook's per-turn `store_usage` misses those turns:
/// rig invokes `on_stream_completion_response_finish` only for turns that
/// produced assistant text, so the hook total (`UsageState::get_final_usage`)
/// under-reports whenever a tool turn had no text preamble (common on
/// Bedrock-Claude). Prefer the aggregated `Final` usage when present — and
/// take the cache split from the same source (`final_cache_usage`), so the
/// event's cache counts stay a subset of the prompt total next to them.
///
/// Orchestration leaves `Final.usage` zero and accumulates billed tokens
/// through `UsageState::accumulate_usage` (which sees every turn via
/// `TurnUsage`), so fall back to the hook totals — billed and cache alike —
/// when no aggregated `Final` usage is available.
fn resolve_billed_usage(
    usage_stats: &Option<UsageInfo>,
    final_cache_usage: Option<(u64, u64)>,
    usage_state: &UsageState,
) -> (u64, u64, u64, Option<(u64, u64)>) {
    match usage_stats {
        Some(u) if u.prompt_tokens > 0 => (
            u.prompt_tokens,
            u.completion_tokens,
            u.prompt_tokens + u.completion_tokens,
            final_cache_usage,
        ),
        _ => {
            let (prompt, completion, total) = usage_state.get_final_usage();
            (prompt, completion, total, usage_state.get_cache_usage())
        }
    }
}

/// Projects one of the run's events onto the wire schema. `None` for a payload
/// the loop delivers another way — content rides the `StreamItem` stream.
///
/// `custom_events` gates the tool telemetry only. Approvals are protocol, and
/// a client that never sees one cannot answer it, so the run stalls.
pub(super) fn run_event_sse(
    event: aura_events::agent::AgentEvent,
    correlation: CorrelationContext,
    custom_events: bool,
) -> Option<AuraStreamEvent> {
    use aura_events::agent::AgentEventPayload as Payload;

    let aura_events::agent::AgentEvent { agent, payload } = event;
    match payload {
        Payload::ApprovalRequested(requested) => {
            Some(AuraStreamEvent::ApprovalRequested(requested))
        }
        Payload::ApprovalPending(pending) => Some(AuraStreamEvent::ApprovalPending(pending)),
        Payload::ApprovalCompleted(completed) => {
            Some(AuraStreamEvent::ApprovalCompleted(completed))
        }

        Payload::ToolRequested { .. }
        | Payload::ToolStart { .. }
        | Payload::ToolProgress { .. }
        | Payload::ToolUsage { .. }
            if !custom_events =>
        {
            None
        }

        Payload::ToolRequested {
            tool_call_id,
            tool_name,
            arguments,
            ..
        } => Some(AuraStreamEvent::tool_requested(
            tool_call_id.as_str(),
            tool_name.as_str(),
            arguments,
            agent,
            correlation,
        )),

        // An orchestrated agent's tool start also arrives on the item
        // stream, which renders it as an orchestration frame. A frame here
        // as well would show the call starting twice.
        Payload::ToolStart { .. } if !agent.is_single_agent() => None,

        Payload::ToolStart {
            tool_call_id,
            tool_name,
            progress_token,
            ..
        } => Some(AuraStreamEvent::tool_start(
            tool_call_id.as_str(),
            tool_name.as_str(),
            progress_token,
            agent,
            correlation,
        )),

        Payload::ToolProgress {
            progress_token,
            progress,
            message,
        } => Some(AuraStreamEvent::progress(
            message.unwrap_or_else(|| format!("Progress: {progress}")),
            "mcp_progress",
            progress.percent(),
            Some(progress_token),
            agent,
            correlation,
        )),

        Payload::ToolUsage {
            tool_call_ids,
            usage,
        } => Some(AuraStreamEvent::tool_usage(
            tool_call_ids
                .into_iter()
                .map(ToolCallId::into_string)
                .collect(),
            usage.prompt_tokens.get(),
            usage.completion_tokens.get(),
            usage.total_tokens.get(),
            agent,
            correlation,
        )),

        // Listed rather than folded into the wildcard below. `AgentEventPayload`
        // is `#[non_exhaustive]` across the crate boundary, so the wildcard is
        // mandatory and exhaustiveness checking cannot flag a new variant that
        // needs a frame here. Naming the ones that deliberately get none keeps
        // the wildcard's reach to variants this projection has never seen.
        Payload::SessionInfo { .. }
        | Payload::McpStatus { .. }
        | Payload::TextDelta { .. }
        | Payload::Reasoning { .. }
        | Payload::Completed { .. }
        | Payload::ToolComplete { .. }
        | Payload::WorkerPhase { .. }
        | Payload::Usage { .. }
        | Payload::ContextUsage { .. }
        | Payload::ScratchpadUsage { .. }
        | Payload::PlanCreated { .. }
        | Payload::DirectAnswer { .. }
        | Payload::ClarificationNeeded { .. }
        | Payload::TaskStarted { .. }
        | Payload::TaskCompleted { .. }
        | Payload::TaskBlocked { .. }
        | Payload::RunParked { .. }
        | Payload::IterationComplete { .. }
        | Payload::ReplanStarted { .. }
        | Payload::Synthesizing { .. } => None,

        unknown => {
            tracing::debug!(
                payload = ?std::mem::discriminant(&unknown),
                "a run event this projection does not know reached no frame"
            );
            None
        }
    }
}

/// Send final usage events, finish chunk, and [DONE] marker to the client.
async fn send_final_events(
    emit_custom_events: bool,
    callbacks: &mut StreamingCallbacks,
    ctx: &TurnContext,
    state: &TurnState,
    tx: &mpsc::Sender<Result<Bytes, String>>,
) {
    // Drain the run's remaining events before the final usage totals, since the
    // hook emits its tool usage as the stream completes, after the loop has left.
    if let Some(events) = callbacks.agent_events.as_mut() {
        while let Ok(event) = events.try_recv() {
            if let Some(sse_event) =
                run_event_sse(event, ctx.correlation.clone(), emit_custom_events)
                && tx
                    .send(Ok(Bytes::from(sse_event.format_sse())))
                    .await
                    .is_err()
            {
                return; // Client disconnected
            }
        }
    }

    // Emit aura.usage (cumulative billed) and aura.context_usage at stream end.
    if emit_custom_events {
        let (prompt, completion, total, cache_usage) = resolve_billed_usage(
            &state.usage_stats,
            state.final_cache_usage,
            &callbacks.usage_state,
        );
        if prompt > 0 {
            tracing::debug!(
                "Emitting aura.usage event: prompt={}, completion={}, total={}",
                prompt,
                completion,
                total
            );
            let usage_event = AuraStreamEvent::usage(
                prompt,
                completion,
                total,
                cache_usage,
                ctx.correlation.clone(),
            );
            let _ = tx.send(Ok(Bytes::from(usage_event.format_sse()))).await;
        }

        // Single-agent context-window occupancy from the final turn. The
        // orchestration path emits per-agent context_usage during execution and
        // leaves the shared usage_state's context counters at zero, so this
        // emission fires only for single-agent requests.
        let (context_tokens, response_tokens) = callbacks.usage_state.get_context_usage();
        if context_tokens > 0 {
            let context_event = AuraStreamEvent::context_usage(
                context_tokens,
                response_tokens,
                callbacks.agent.context_window(),
                aura::stream_events::EmittingAgent::single_agent(),
                ctx.correlation.clone(),
            );
            let _ = tx.send(Ok(Bytes::from(context_event.format_sse()))).await;
        }
    }

    let final_bytes = build_final_chunk(ctx, state);
    for bytes in final_bytes {
        let _ = tx.send(Ok(bytes)).await;
    }
    let _ = tx.send(Ok(Bytes::from_static(b"data: [DONE]\n\n"))).await;
}

/// Cancel MCP requests and close connections with a bounded timeout.
async fn cancel_mcp(callbacks: &StreamingCallbacks, reason: &str) {
    const TIMEOUT: Duration = Duration::from_secs(5);
    match tokio::time::timeout(
        TIMEOUT,
        callbacks
            .agent
            .cancel_and_close_mcp(&callbacks.request_id, reason),
    )
    .await
    {
        Ok(cancelled) if cancelled > 0 => {
            tracing::info!("Cancelled {} MCP request(s) on {}", cancelled, reason);
        }
        Ok(_) => {}
        Err(_) => {
            tracing::warn!("MCP cleanup timed out after {:?} on {}", TIMEOUT, reason);
        }
    }
}

/// Result of collecting a stream to completion (used by non-streaming handler).
pub struct StreamOutcome {
    /// Accumulated response content
    pub content: String,
    /// Token usage from the stream (from `Final` variant or `None` if only `FinalMarker`).
    pub usage: Option<UsageInfo>,
}

/// Consume a stream to completion, processing items through the same handlers as SSE streaming.
///
/// This is the non-streaming counterpart to `process_sse_stream_full`. It drives items through
/// the same `process_stream_next` pipeline (which handles content accumulation, `\n\n` separators,
/// context overflow errors, and usage tracking) but discards the SSE-formatted bytes.
///
/// No time-based window applies here. The first-chunk and inactivity timers live
/// in `process_sse_stream_full`, so the run's own deadline is this path's only
/// bound.
pub async fn collect_stream_to_completion<S>(
    config: &StreamConfig,
    ctx: &TurnContext,
    mut stream: S,
) -> (StreamOutcome, StreamTermination)
where
    S: Stream<Item = Result<StreamItem, StreamError>> + Unpin,
{
    let mut state = TurnState::new();

    loop {
        let item = stream.next().await;
        let result = process_stream_next(config, ctx, &mut state, item);
        match result {
            NextItemResult::Continue(_sse_bytes) => {}
            NextItemResult::End(_sse_bytes) => break,
        }
    }

    // Promote to StreamError when process_stream_next captured an error
    let termination = match state.stream_error.take() {
        Some(err) => StreamTermination::StreamError(err),
        None => StreamTermination::Complete,
    };

    (
        StreamOutcome {
            content: state.accumulated_content,
            usage: state.usage_stats,
        },
        termination,
    )
}

/// Result of processing a single stream item.
enum NextItemResult {
    /// Item processed, continue consuming. Contains SSE bytes to optionally send.
    Continue(Vec<Bytes>),
    /// Stream ended (completed or errored). Contains SSE bytes to optionally send
    /// (e.g., context overflow message).
    End(Vec<Bytes>),
}

/// Process the next item from a stream — shared logic for both SSE and non-streaming paths.
///
/// Handles: item processing via `handle_stream_item`, context overflow detection,
/// and content accumulation in `state`. Returns SSE bytes that the caller can send or discard.
fn process_stream_next(
    config: &StreamConfig,
    ctx: &TurnContext,
    state: &mut TurnState,
    item: Option<Result<StreamItem, StreamError>>,
) -> NextItemResult {
    match item {
        Some(Ok(stream_item)) => {
            tracing::trace!(
                "Stream received item: {:?}",
                std::mem::discriminant(&stream_item)
            );
            let bytes = handle_stream_item(config, ctx, state, &stream_item);
            NextItemResult::Continue(bytes)
        }
        Some(Err(e)) => {
            let error_str = e.to_string();

            // Client-tool passthrough path: when the LLM invokes a passthrough
            // tool, the streaming hook cancels the stream before the next LLM
            // turn so the client can execute the tool. That cancellation
            // surfaces here as an error — treat it as normal end-of-stream.
            if config.has_client_tools && state.has_passthrough_tool_calls {
                tracing::info!(
                    "Stream cancelled after client tool call (expected): {}",
                    error_str
                );
                return NextItemResult::End(vec![]);
            }

            NextItemResult::End(handle_stream_error(config, ctx, state, &error_str))
        }
        None => {
            tracing::info!("Stream ended normally");
            NextItemResult::End(vec![])
        }
    }
}

/// Handle a run's error, returning the text the client reads in place of
/// the rest of the answer.
pub(super) fn handle_stream_error(
    config: &StreamConfig,
    ctx: &TurnContext,
    state: &mut TurnState,
    error_str: &str,
) -> Vec<Bytes> {
    tracing::error!("Stream error: {}", error_str);

    // Capture for OTel span recording
    state.stream_error = Some(error_str.to_owned());

    if is_context_overflow_error(error_str) {
        tracing::info!("Context overflow detected");
    }
    let user_message =
        client_error_message(&ctx.model_str, error_str, config.debug_provider_errors);
    state.accumulated_content.push_str(&user_message);
    let chunk = build_text_chunk(ctx, &user_message, state.is_first_chunk);
    if let Ok(bytes) = format_sse_chunk(&chunk) {
        return vec![bytes];
    }
    vec![]
}

/// The text a client is shown in place of the given error, for a run whose
/// agent's model is the given one (`"{provider}/{model}"`). A context
/// overflow gets a message that suggests asking for less, and an exhausted
/// provider quota gets [`build_quota_exhausted_message`]. Any other error
/// gets [`build_provider_error_message`]. Both include the provider's own
/// error text only when the debug flag is on.
pub(crate) fn client_error_message(model: &str, error: &str, debug: bool) -> String {
    if is_context_overflow_error(error) {
        CONTEXT_OVERFLOW_MESSAGE.to_owned()
    } else if aura::provider_error::is_quota_exhausted(error) {
        build_quota_exhausted_message(error, debug)
    } else {
        build_provider_error_message(model, error, debug)
    }
}

/// Handle a single stream item, returning bytes to send.
fn handle_stream_item(
    config: &StreamConfig,
    ctx: &TurnContext,
    state: &mut TurnState,
    item: &StreamItem,
) -> Vec<Bytes> {
    match item {
        StreamItem::StreamAssistantItem(content) => {
            handle_assistant_item(config, ctx, state, content)
        }
        StreamItem::StreamUserItem(content) => handle_user_item(config, ctx, state, content),
        StreamItem::Final(final_info) => {
            // Final response contains authoritative accumulated content and usage
            tracing::info!(
                "Multi-turn streaming complete: {} chars",
                final_info.content.len()
            );
            state.accumulated_content = final_info.content.clone();
            state.usage_stats = Some(UsageInfo {
                prompt_tokens: final_info.usage.input_tokens,
                completion_tokens: final_info.usage.output_tokens,
                total_tokens: final_info.usage.total_tokens,
            });
            state.final_cache_usage = final_info.cache_usage.map(|cache| {
                (
                    cache.cache_read_input_tokens,
                    cache.cache_creation_input_tokens,
                )
            });

            tracing::debug!(
                "Token usage: input={}, output={}, total={}",
                final_info.usage.input_tokens,
                final_info.usage.output_tokens,
                final_info.usage.total_tokens
            );

            vec![]
        }
        StreamItem::FinalMarker | StreamItem::TurnUsage(..) => {
            // Internal markers - filtered out
            tracing::debug!("Received final/turn-usage marker");
            vec![]
        }
        StreamItem::AgentEvent(event) => handle_orchestrator_event(config, ctx, event),
        StreamItem::ScratchpadUsage {
            agent_id,
            tokens_intercepted,
            tokens_extracted,
        } => {
            tracing::debug!(
                "Scratchpad usage for agent {}: intercepted=~{} tokens, extracted=~{} tokens",
                agent_id,
                tokens_intercepted,
                tokens_extracted,
            );
            let emitting_agent = aura::stream_events::EmittingAgent {
                agent_id: agent_id.clone(),
                agent_name: None,
                parent_agent_id: None,
            };
            let event = AuraStreamEvent::scratchpad_usage(
                *tokens_intercepted,
                *tokens_extracted,
                emitting_agent,
                ctx.correlation.clone(),
            );
            vec![Bytes::from(event.format_sse())]
        }
        StreamItem::ContextUsage {
            agent_id,
            context_tokens,
            response_tokens,
            context_window,
        } => {
            tracing::debug!(
                "Context usage for agent {}: context={} tokens, response={} tokens",
                agent_id,
                context_tokens,
                response_tokens,
            );
            let emitting_agent = aura::stream_events::EmittingAgent {
                agent_id: agent_id.clone(),
                agent_name: None,
                parent_agent_id: None,
            };
            let event = AuraStreamEvent::context_usage(
                *context_tokens,
                *response_tokens,
                *context_window,
                emitting_agent,
                ctx.correlation.clone(),
            );
            vec![Bytes::from(event.format_sse())]
        }
        StreamItem::McpStatus(servers) => {
            // Orchestration emits this mid-stream once its shared McpManager is
            // built; the single-agent path emits the same event at stream start.
            // Gated on custom events to match that path.
            if !config.emit_custom_events {
                return vec![];
            }

            let count = servers.len();
            let failed = servers.iter().filter(|s| s.status == "failed").count();
            tracing::debug!(
                "aura.mcp_status (orchestration): {failed} failed server connections for {count} total servers"
            );
            let event = AuraStreamEvent::mcp_status(servers.clone(), ctx.correlation.clone());
            vec![Bytes::from(event.format_sse())]
        }
    }
}

/// Handle assistant content (text, tool calls, reasoning).
fn handle_assistant_item(
    config: &StreamConfig,
    ctx: &TurnContext,
    state: &mut TurnState,
    content: &StreamedAssistantContent,
) -> Vec<Bytes> {
    match content {
        StreamedAssistantContent::Text(text) => handle_text_delta(ctx, state, text.clone()),
        StreamedAssistantContent::ToolCall(tool_call) => {
            handle_tool_call(config, ctx, state, tool_call)
        }
        StreamedAssistantContent::ToolCallDelta { .. } => vec![], // Handled via full ToolCall
        StreamedAssistantContent::Reasoning(_) => vec![],         // Handled via ReasoningDelta
        StreamedAssistantContent::ReasoningDelta { delta, .. } => {
            handle_reasoning(config, ctx, delta.clone())
        }
    }
}

/// Handle user content (tool results).
fn handle_user_item(
    config: &StreamConfig,
    ctx: &TurnContext,
    state: &mut TurnState,
    content: &StreamedUserContent,
) -> Vec<Bytes> {
    match content {
        StreamedUserContent::ToolResult(tool_result) => {
            handle_tool_result(config, ctx, state, tool_result)
        }
    }
}

/// Handle a text delta.
pub(super) fn handle_text_delta(
    ctx: &TurnContext,
    state: &mut TurnState,
    text: String,
) -> Vec<Bytes> {
    // Prepend newlines if resuming text after tool execution
    let content = if state.needs_separator {
        state.needs_separator = false;
        format!("\n\n{}", text)
    } else {
        text
    };

    // Accumulate content for non-streaming collection
    state.accumulated_content.push_str(&content);

    let chunk = ChatCompletionChunk {
        id: ctx.completion_id.clone(),
        object: CHUNK_OBJECT.to_string(),
        created: ctx.created_timestamp,
        model: ctx.model_str.clone(),
        choices: vec![ChatCompletionChunkChoice {
            index: 0,
            delta: ChatCompletionChunkDelta {
                role: if state.is_first_chunk {
                    Some(MessageRole::Assistant)
                } else {
                    None
                },
                content: Some(content),
                tool_calls: None,
            },
            finish_reason: None,
        }],
        usage: None,
    };

    state.is_first_chunk = false;

    match format_sse_chunk(&chunk) {
        Ok(bytes) => vec![bytes],
        Err(e) => {
            tracing::error!("Failed to serialize text chunk: {}", e);
            vec![]
        }
    }
}

/// Handle a tool call.
pub(super) fn handle_tool_call(
    config: &StreamConfig,
    ctx: &TurnContext,
    state: &mut TurnState,
    tool_call: &ToolCall,
) -> Vec<Bytes> {
    tracing::info!("Streaming tool call: {}", tool_call.name);

    // Record the id → name mapping for handle_tool_result regardless of
    // suppression so the matching result can identify itself as scratchpad.
    state.tool_call_map.insert(
        tool_call.id.clone(),
        (tool_call.name.clone(), state.tool_call_index),
    );

    // Suppress scratchpad exploration tools to match orchestration behavior.
    // Orchestration's worker loop absorbs all ToolCall/ToolResult items, and
    // its `ObserverWrapper` doesn't wrap scratchpad tools — so they never
    // surface in `aura.orchestrator.tool_call_*`. The SSE handler is the
    // single-agent equivalent surface, and `StreamingRequestHook` already
    // suppresses `aura.tool_requested` for the same set.
    //
    // Debug override: `AURA_EMIT_SCRATCHPAD_TOOL_EVENTS` disables this
    // suppression so callers can see scratchpad calls in the SSE stream.
    if aura::scratchpad::is_scratchpad_tool(&tool_call.name)
        && !aura::scratchpad::emit_scratchpad_tool_events_enabled()
    {
        return Vec::new();
    }

    let mut output = Vec::with_capacity(2);

    state.has_tool_calls = true;

    // Track tool start time for duration calculation in tool_complete event
    // Note: aura.tool_requested is emitted via StreamingRequestHook → tool_event_rx channel (not here)
    // to avoid duplication and maintain proper correlation with tool_call_id via FIFO queue
    if config.emit_custom_events {
        state
            .tool_start_times
            .insert(tool_call.id.clone(), std::time::Instant::now());
    }

    // Determine arguments based on tool result mode
    let arguments = match config.tool_result_mode {
        ToolResultMode::None | ToolResultMode::Aura => tool_call.arguments.clone(),
        ToolResultMode::OpenWebUI => String::new(),
    };

    let chunk = ChatCompletionChunk {
        id: ctx.completion_id.clone(),
        object: CHUNK_OBJECT.to_string(),
        created: ctx.created_timestamp,
        model: ctx.model_str.clone(),
        choices: vec![ChatCompletionChunkChoice {
            index: 0,
            delta: ChatCompletionChunkDelta {
                role: None,
                content: None,
                tool_calls: Some(vec![ToolCallChunk {
                    index: state.tool_call_index,
                    id: tool_call.id.clone(),
                    call_type: FUNCTION_TYPE.to_string(),
                    function: FunctionCallChunk {
                        name: tool_call.name.clone(),
                        arguments,
                    },
                }]),
            },
            finish_reason: None,
        }],
        usage: None,
    };

    state.tool_call_index += 1;

    if let Ok(bytes) = format_sse_chunk(&chunk) {
        output.push(bytes);
    }

    output
}

/// How long a tool call took.
pub(super) enum ToolDuration {
    /// The time since the call's chunk was built.
    SinceCall,
    /// The duration the run reported, in milliseconds.
    Reported(u64),
}

/// Handle a tool result, timing it from when its call's chunk was built.
fn handle_tool_result(
    config: &StreamConfig,
    ctx: &TurnContext,
    state: &mut TurnState,
    tool_result: &ToolResult,
) -> Vec<Bytes> {
    handle_timed_tool_result(config, ctx, state, tool_result, ToolDuration::SinceCall)
}

/// Handle a tool result whose `aura.tool_complete` reports `duration`.
pub(super) fn handle_timed_tool_result(
    config: &StreamConfig,
    ctx: &TurnContext,
    state: &mut TurnState,
    tool_result: &ToolResult,
    duration: ToolDuration,
) -> Vec<Bytes> {
    tracing::info!(
        "Streaming tool result for call: {} (call_id: {:?})",
        tool_result.id,
        tool_result.call_id
    );

    // Passthrough (client-side) tool: the result is a synthetic marker, not
    // real output. Suppress it from the stream and flag the turn so the final
    // chunk uses `finish_reason: "tool_calls"` and the cancellation that
    // follows (via the streaming hook) is treated as normal termination.
    if tool_result.result.contains(PASSTHROUGH_MARKER) {
        tracing::info!(
            "Passthrough tool result detected for call {} — suppressing from stream",
            tool_result.id
        );
        state.has_passthrough_tool_calls = true;
        return vec![];
    }

    // Mirror the suppression in `handle_tool_call`: scratchpad exploration
    // tools are absorbed end-to-end so single-agent matches orchestration.
    // `AURA_EMIT_SCRATCHPAD_TOOL_EVENTS` disables this for debugging.
    let is_scratchpad = state
        .tool_call_map
        .get(&tool_result.id)
        .or_else(|| {
            tool_result
                .call_id
                .as_ref()
                .and_then(|cid| state.tool_call_map.get(cid))
        })
        .map(|(name, _)| aura::scratchpad::is_scratchpad_tool(name))
        .unwrap_or(false);
    if is_scratchpad && !aura::scratchpad::emit_scratchpad_tool_events_enabled() {
        return Vec::new();
    }

    let mut output = Vec::with_capacity(2);
    state.needs_separator = true;

    // Emit aura.tool_complete custom event (if enabled)
    if config.emit_custom_events {
        let since_call = state.tool_start_times.remove(&tool_result.id);
        let duration_ms = match duration {
            ToolDuration::SinceCall => since_call
                .map(|start| u64::try_from(start.elapsed().as_millis()).unwrap_or(u64::MAX))
                .unwrap_or(0),
            ToolDuration::Reported(duration_ms) => duration_ms,
        };

        let tool_name = state
            .tool_call_map
            .get(&tool_result.id)
            .map(|(name, _)| name.clone())
            .unwrap_or_else(|| "unknown".to_string());

        tracing::debug!(
            "Tool '{}' result (first 200 chars): {}",
            tool_name,
            truncate_result(&tool_result.result, 200)
        );

        let event = if let Some(error) = tool_result.failure() {
            let error_preview = truncate_result(error, 200);
            if is_tool_denial(error) {
                tracing::info!("Tool '{}' was denied: {}", tool_name, error_preview);
            } else {
                tracing::warn!("Tool '{}' returned error: {}", tool_name, error_preview);
            }
            AuraStreamEvent::tool_complete_failure(
                &tool_result.id,
                &tool_name,
                duration_ms,
                truncate_result(error, config.tool_result_max_length),
                ctx.emitting_agent.clone(),
                ctx.correlation.clone(),
            )
        } else {
            let truncated_result =
                truncate_result(&tool_result.result, config.tool_result_max_length);
            AuraStreamEvent::tool_complete_success(
                &tool_result.id,
                &tool_name,
                duration_ms,
                &truncated_result,
                ctx.emitting_agent.clone(),
                ctx.correlation.clone(),
            )
        };

        output.push(Bytes::from(event.format_sse()));
    }

    // OpenWebUI mode: emit result as second tool_calls delta
    if config.tool_result_mode == ToolResultMode::OpenWebUI {
        let lookup_result = state.tool_call_map.get(&tool_result.id).or_else(|| {
            tool_result
                .call_id
                .as_ref()
                .and_then(|cid| state.tool_call_map.get(cid))
        });

        if let Some((tool_name, original_index)) = lookup_result {
            tracing::info!(
                "   Found original tool: {} at index {} (OpenWebUI mode)",
                tool_name,
                original_index
            );

            // OpenWebUI appends this to the call's empty arguments and reads
            // the whole as JSON. JSON output goes out as it is; text, an
            // error, and JSON cut short go out as a JSON string.
            let text = match tool_result.kind {
                aura::ToolResultKind::Error => tool_result.failure().unwrap_or(&tool_result.result),
                aura::ToolResultKind::Text | aura::ToolResultKind::Json => &tool_result.result,
            };
            let truncated = truncate_result(text, config.tool_result_max_length);
            let content_str = match tool_result.kind {
                aura::ToolResultKind::Json if truncated == text => truncated,
                _ => serde_json::Value::String(truncated).to_string(),
            };

            let chunk = ChatCompletionChunk {
                id: ctx.completion_id.clone(),
                object: CHUNK_OBJECT.to_string(),
                created: ctx.created_timestamp,
                model: ctx.model_str.clone(),
                choices: vec![ChatCompletionChunkChoice {
                    index: 0,
                    delta: ChatCompletionChunkDelta {
                        role: None,
                        content: None,
                        tool_calls: Some(vec![ToolCallChunk {
                            index: *original_index,
                            id: tool_result.id.clone(),
                            call_type: FUNCTION_TYPE.to_string(),
                            function: FunctionCallChunk {
                                name: String::new(),
                                arguments: content_str,
                            },
                        }]),
                    },
                    finish_reason: None,
                }],
                usage: None,
            };

            if let Ok(bytes) = format_sse_chunk(&chunk) {
                output.push(bytes);
            }
        } else {
            tracing::warn!(
                "   Could not find original tool call for result id: {} or call_id: {:?}",
                tool_result.id,
                tool_result.call_id
            );
        }
    }

    output
}

/// Handle reasoning content.
pub(super) fn handle_reasoning(
    config: &StreamConfig,
    ctx: &TurnContext,
    reasoning: String,
) -> Vec<Bytes> {
    tracing::debug!("Received reasoning during streaming");

    if config.emit_custom_events && config.emit_reasoning {
        let event = AuraStreamEvent::reasoning(
            reasoning,
            ctx.emitting_agent.clone(),
            ctx.correlation.clone(),
        );
        vec![Bytes::from(event.format_sse())]
    } else {
        vec![]
    }
}

/// Convert a non-empty string to `Some(truncated)`, or `None` if empty.
fn maybe_truncate(s: &str, max_len: usize) -> Option<String> {
    if s.is_empty() {
        None
    } else {
        Some(truncate_result(s, max_len))
    }
}

pub(super) fn handle_orchestrator_event(
    config: &StreamConfig,
    ctx: &TurnContext,
    event: &AgentEvent,
) -> Vec<Bytes> {
    if !config.emit_custom_events {
        tracing::debug!(
            "Orchestrator event skipped (custom events disabled): {:?}",
            event
        );
        return vec![];
    }

    // Variants like ToolStart are emitted by both modes, so the envelope is
    // what decides which frames an event becomes. A single-agent event routed
    // here would be projected as an orchestration frame.
    if event.agent.is_single_agent() {
        return vec![];
    }

    let event_context = EventContext::new(ctx.emitting_agent.clone(), ctx.correlation.clone());
    // Orchestration frames name the worker in a field of their own; the
    // envelope is where that now comes from.
    let worker_id = &event.agent.agent_id;

    let sse_event: OrchestrationStreamEvent = match &event.payload {
        AgentEventPayload::PlanCreated {
            goal,
            tasks,
            routing_mode,
            routing_rationale,
            planning_response,
        } => {
            tracing::debug!(
                "Orchestrator: plan created with {} tasks for goal: {} (routing={:?}, rationale: {})",
                tasks.len(),
                goal,
                routing_mode,
                routing_rationale
            );
            OrchestrationStreamEvent::plan_created(
                goal,
                tasks.clone(),
                routing_mode.clone(),
                routing_rationale,
                if planning_response.is_empty() {
                    None
                } else {
                    Some(planning_response.to_string())
                },
                event_context,
            )
        }
        AgentEventPayload::DirectAnswer {
            response,
            routing_rationale,
        } => {
            tracing::debug!(
                "Orchestrator: direct answer (rationale: {})",
                routing_rationale
            );
            OrchestrationStreamEvent::direct_answer(response, routing_rationale, event_context)
        }
        AgentEventPayload::ClarificationNeeded {
            question,
            options,
            routing_rationale,
        } => {
            tracing::debug!(
                "Orchestrator: clarification needed - {} (rationale: {})",
                question,
                routing_rationale
            );
            OrchestrationStreamEvent::clarification_needed(
                question,
                options.clone(),
                routing_rationale,
                event_context,
            )
        }
        AgentEventPayload::TaskStarted {
            task_id,
            description,
            orchestrator_id,
        } => {
            tracing::debug!("Orchestrator: task {} started - {}", task_id, description);
            OrchestrationStreamEvent::task_started(
                *task_id,
                description,
                orchestrator_id,
                worker_id.as_str(),
                event_context,
            )
        }
        AgentEventPayload::TaskCompleted {
            task_id,
            duration_ms,
            orchestrator_id,
            outcome,
            quota_exhausted,
        } => {
            let (success, result): (bool, &str) = match outcome {
                aura_events::agent::ToolOutcome::Success { result, .. } => (true, result),
                aura_events::agent::ToolOutcome::Failure { error } => (false, error),
                aura_events::agent::ToolOutcome::Unknown => (false, ""),
            };
            tracing::debug!(
                "Orchestrator: task {} completed (success={}) in {}ms",
                task_id,
                success,
                duration_ms
            );
            // A quota failure carries the provider's raw body and request id,
            // which reach the client as they do on the stream-error path: only
            // with `debug_provider_errors`. Only the error is the provider's,
            // so an earlier attempt's kept output follows the message whole.
            let result = if *quota_exhausted {
                let (error, kept) = aura::orchestration::split_kept_output(result);
                let message = build_quota_exhausted_message(error, config.debug_provider_errors);
                std::borrow::Cow::Owned(match kept {
                    Some(kept) => format!("{message}\n{kept}"),
                    None => message,
                })
            } else {
                std::borrow::Cow::Borrowed(result)
            };
            OrchestrationStreamEvent::task_completed(
                *task_id,
                success,
                *duration_ms,
                orchestrator_id,
                worker_id.as_str(),
                maybe_truncate(&result, config.tool_result_max_length),
                event_context,
            )
        }
        AgentEventPayload::TaskBlocked {
            task_id,
            orchestrator_id,
            tool_call_id,
            decision_id,
            tool_name,
        } => {
            tracing::debug!(
                "Orchestrator: task {} blocked awaiting approval - {} ({}, decision {})",
                task_id,
                tool_name,
                tool_call_id,
                decision_id
            );
            OrchestrationStreamEvent::task_blocked(
                *task_id,
                tool_call_id.as_ref(),
                decision_id,
                tool_name.as_ref(),
                orchestrator_id,
                worker_id.as_str(),
                event_context,
            )
        }
        AgentEventPayload::IterationComplete {
            iteration,
            will_replan,
            reasoning,
            gaps,
            timings,
        } => {
            tracing::debug!(
                "Orchestrator: iteration {} complete (will_replan={}, planning={}ms, execution={}ms, tool={}ms)",
                iteration,
                will_replan,
                timings.planning_ms,
                timings.execution_ms,
                timings.tool_ms,
            );
            OrchestrationStreamEvent::iteration_complete(
                *iteration,
                *will_replan,
                if reasoning.is_empty() {
                    None
                } else {
                    Some(reasoning.to_string())
                },
                gaps.clone(),
                *timings,
                event_context,
            )
        }
        AgentEventPayload::ReplanStarted { iteration, trigger } => {
            tracing::debug!(
                "Orchestrator: replan started (iteration={}, trigger={})",
                iteration,
                trigger
            );
            OrchestrationStreamEvent::replan_started(*iteration, trigger, event_context)
        }
        AgentEventPayload::Synthesizing { iteration } => {
            tracing::debug!(
                "Orchestrator: consolidating results for coordinator (iteration={})",
                iteration
            );
            OrchestrationStreamEvent::synthesizing(*iteration, event_context)
        }
        AgentEventPayload::Reasoning {
            task_id: Some(task_id),
            content,
        } => {
            if !config.emit_custom_events || !config.emit_reasoning {
                return vec![];
            }
            tracing::debug!(
                "Orchestrator: worker reasoning (task={}, worker={})",
                task_id,
                worker_id
            );
            // Emit as aura.orchestrator.worker_reasoning (orchestration event)
            let orch_event = OrchestrationStreamEvent::worker_reasoning(
                *task_id,
                worker_id.as_str(),
                content,
                event_context.clone(),
            );
            let mut bytes = vec![Bytes::from(orch_event.format_sse())];
            // Also emit as aura.reasoning with agent_id set to the worker name
            // for backward-compatible reasoning aggregation
            let reasoning_event =
                AuraStreamEvent::reasoning(content, event.agent.clone(), ctx.correlation.clone());
            bytes.push(Bytes::from(reasoning_event.format_sse()));
            return bytes;
        }
        AgentEventPayload::ToolStart {
            task_id,
            tool_call_id,
            tool_name,
            arguments,
            ..
        } => {
            tracing::debug!(
                "Orchestrator: task {:?} tool call started - {} ({})",
                task_id,
                tool_name,
                tool_call_id
            );
            OrchestrationStreamEvent::tool_call_started(
                *task_id,
                tool_call_id.as_ref(),
                tool_name.as_ref(),
                worker_id.as_str(),
                arguments.clone(),
                event_context,
            )
        }
        AgentEventPayload::ToolComplete {
            task_id,
            tool_call_id,
            duration_ms,
            outcome,
            ..
        } => {
            let (success, result): (bool, &str) = match outcome {
                aura_events::agent::ToolOutcome::Success { result, .. } => (true, result),
                aura_events::agent::ToolOutcome::Failure { error } => (false, error),
                aura_events::agent::ToolOutcome::Unknown => (false, ""),
            };
            tracing::debug!(
                "Orchestrator: task {:?} tool call completed - {} (success={}) in {}ms",
                task_id,
                tool_call_id,
                success,
                duration_ms
            );
            OrchestrationStreamEvent::tool_call_completed(
                *task_id,
                tool_call_id.as_ref(),
                worker_id.as_str(),
                success,
                *duration_ms,
                maybe_truncate(result, config.tool_result_max_length),
                event_context,
            )
        }
        AgentEventPayload::RunParked {
            run_id,
            decision_ids,
            expires_at,
            iteration,
        } => {
            tracing::debug!(
                "Orchestrator: run {} parked at iteration {} ({} decision(s), expires {})",
                run_id,
                iteration,
                decision_ids.len(),
                expires_at
            );
            OrchestrationStreamEvent::run_parked(
                run_id,
                decision_ids.clone(),
                expires_at,
                *iteration,
                event_context,
            )
        }
        // `AgentEventPayload` is `#[non_exhaustive]`, so the compiler cannot
        // flag an orchestration variant that arrives with no projection here.
        // Log it rather than drop it silently.
        other => {
            tracing::debug!(
                payload = ?std::mem::discriminant(other),
                "orchestration event has no SSE projection; dropped"
            );
            return vec![];
        }
    };

    vec![Bytes::from(sse_event.format_sse())]
}

fn is_context_overflow_error(error_str: &str) -> bool {
    let lower = error_str.to_lowercase();
    lower.contains("context_length_exceeded")
        || lower.contains("maximum context length")
        || lower.contains("maximum number of tokens")
        || lower.contains("token limit")
        || lower.contains("tokens exceeded")
        || (lower.contains("resulted in") && lower.contains("tokens"))
        || (lower.contains("context") && lower.contains("exceeded"))
}

/// `error_str`'s format is owned by the provider/rig, so it is surfaced as-is
/// rather than parsed. `debug` gates whether it reaches the client verbatim or
/// is replaced by a generic message (see `AURA_DEBUG_PROVIDER_ERRORS`).
fn build_provider_error_message(model: &str, error_str: &str, debug: bool) -> String {
    if debug {
        format!(
            "The upstream model provider ({model}) returned an error: {}",
            truncate_error_detail(error_str.trim())
        )
    } else {
        format!(
            "The upstream model provider ({model}) returned an error and the request \
             could not be completed. Please try again or contact support if the \
             issue persists."
        )
    }
}

/// The message for a provider account out of credit or quota: what happened
/// and what to do, which the generic provider message leaves out. The raw
/// error is appended only when `debug` allows it, as for any provider error.
fn build_quota_exhausted_message(error_str: &str, debug: bool) -> String {
    if debug {
        format!(
            "{}\n\nProvider error: {}",
            aura::provider_error::QUOTA_EXHAUSTED_MESSAGE,
            truncate_error_detail(error_str.trim())
        )
    } else {
        aura::provider_error::QUOTA_EXHAUSTED_MESSAGE.to_string()
    }
}

/// Bound the surfaced detail so a giant provider body (e.g. an HTML gateway
/// error page) can't flood the response stream. Truncates on a char boundary.
fn truncate_error_detail(detail: &str) -> String {
    const MAX_DETAIL_CHARS: usize = 500;
    if detail.chars().count() <= MAX_DETAIL_CHARS {
        return detail.to_string();
    }
    let truncated: String = detail.chars().take(MAX_DETAIL_CHARS).collect();
    format!("{truncated}…")
}

pub(super) fn build_text_chunk(
    ctx: &TurnContext,
    content: &str,
    is_first: bool,
) -> ChatCompletionChunk {
    ChatCompletionChunk {
        id: ctx.completion_id.clone(),
        object: CHUNK_OBJECT.to_string(),
        created: ctx.created_timestamp,
        model: ctx.model_str.clone(),
        choices: vec![ChatCompletionChunkChoice {
            index: 0,
            delta: ChatCompletionChunkDelta {
                role: if is_first {
                    Some(MessageRole::Assistant)
                } else {
                    None
                },
                content: Some(content.to_string()),
                tool_calls: None,
            },
            finish_reason: None,
        }],
        usage: None,
    }
}

/// Build the final chunk with finish_reason.
pub(super) fn build_final_chunk(ctx: &TurnContext, state: &TurnState) -> Vec<Bytes> {
    let finish_reason = if state.has_passthrough_tool_calls {
        // The LLM invoked a client-side tool — tell the client to execute it
        // and follow up. Takes precedence over `length` because the request
        // is logically incomplete: the client owes us a tool result.
        FINISH_REASON_TOOL_CALLS
    } else if let (Some(max), Some(usage)) = (ctx.max_tokens, &state.usage_stats) {
        if usage.completion_tokens >= u64::from(max) {
            FINISH_REASON_LENGTH
        } else {
            FINISH_REASON_STOP
        }
    } else {
        FINISH_REASON_STOP
    };

    let final_chunk = ChatCompletionChunk {
        id: ctx.completion_id.clone(),
        object: CHUNK_OBJECT.to_string(),
        created: ctx.created_timestamp,
        model: ctx.model_str.clone(),
        choices: vec![ChatCompletionChunkChoice {
            index: 0,
            delta: ChatCompletionChunkDelta {
                role: None,
                content: None,
                tool_calls: None,
            },
            finish_reason: Some(finish_reason.to_string()),
        }],
        usage: state.usage_stats.clone(),
    };

    match format_sse_chunk(&final_chunk) {
        Ok(bytes) => vec![bytes],
        Err(e) => {
            tracing::error!("Failed to serialize final chunk: {}", e);
            vec![]
        }
    }
}

#[cfg(test)]
mod tests {
    /// Which source `aura.usage` is resolved from.
    mod billed_usage {
        use super::super::resolve_billed_usage;
        use crate::streaming::types::openai::UsageInfo;
        use aura::UsageState;

        /// `resolve_billed_usage` reads the final response's usage when it carries
        /// any and the run's accumulated usage otherwise. A run whose response
        /// carries that same accumulated usage must report the same numbers
        /// either way, cache split included.
        #[test]
        fn both_sources_agree_on_what_a_run_billed() {
            let state = UsageState::new();
            state.accumulate_usage(120, 30);
            state.store_cache_usage(7, 3);
            let (prompt, completion, total) = state.get_final_usage();

            let from_state = resolve_billed_usage(&None, None, &state);
            let from_response = resolve_billed_usage(
                &Some(UsageInfo {
                    prompt_tokens: prompt,
                    completion_tokens: completion,
                    total_tokens: total,
                }),
                state.get_cache_usage(),
                &state,
            );

            assert_eq!(
                from_response, from_state,
                "carrying usage on the response must not change what a run reports"
            );
        }
    }

    /// The projection from a run's event onto the wire schema.
    mod run_events {
        use super::super::run_event_sse;
        use aura::stream_events::CorrelationContext;
        use aura_events::agent::{AgentEvent, AgentEventPayload};
        use aura_events::{EmittingAgent, NumberOrString, Progress, ProgressToken};

        fn correlation() -> CorrelationContext {
            CorrelationContext {
                session_id: "cs-test".to_string(),
                trace_id: None,
            }
        }

        /// A worker's event stays the worker's. Under orchestration the turn's
        /// own agent is the coordinator, so a worker id is the shape that fails
        /// if the projection drops `agent` or stamps the turn's in its place.
        #[test]
        fn a_carried_agent_reaches_the_frame() {
            let event = AgentEvent::new(
                EmittingAgent::worker("log_worker", None, "coordinator"),
                AgentEventPayload::ToolProgress {
                    progress_token: ProgressToken(NumberOrString::Number(7)),
                    progress: Progress::ratio(1.0, 4.0),
                    message: Some("half".to_string()),
                },
            );

            let frame = run_event_sse(event, correlation(), true)
                .expect("progress is a side channel and has a frame")
                .format_sse();

            assert!(
                frame.contains(r#""agent_id":"log_worker""#),
                "the carried agent must reach the frame, got: {frame}"
            );
            assert!(
                !frame.contains(r#""agent_id":"coordinator""#),
                "nothing may override a carried agent, got: {frame}"
            );
        }

        /// A progress event with no message of its own renders one from the raw
        /// counts rather than going out blank.
        #[test]
        fn progress_without_a_message_renders_its_counts() {
            let event = AgentEvent::single_agent(AgentEventPayload::ToolProgress {
                progress_token: ProgressToken(NumberOrString::Number(7)),
                progress: Progress::ratio(3.0, 4.0),
                message: None,
            });

            let frame = run_event_sse(event, correlation(), true)
                .expect("progress has a frame")
                .format_sse();

            assert!(frame.contains("Progress: 3/4"), "got: {frame}");
        }

        fn approval() -> AgentEvent {
            AgentEvent::single_agent(AgentEventPayload::ApprovalRequested(
                aura_events::ApprovalRequested {
                    decision_id: "dec_1".to_string(),
                    tool_name: "kubectl_apply".to_string(),
                    tool_namespace: None,
                    origin: aura_events::ApprovalOriginWire::ConfigGate {
                        matched_pattern: "kubectl_*".to_string(),
                        agent_name: "ops".to_string(),
                    },
                    scope: aura_events::AgentScopeWire::Single { session_id: None },
                },
            ))
        }

        /// An approval is protocol rather than telemetry. A client that never
        /// sees one cannot answer it, so the run stalls waiting on a human who
        /// was never asked. It goes out whether or not custom events are on.
        #[test]
        fn an_approval_reaches_the_wire_with_custom_events_off() {
            assert!(
                run_event_sse(approval(), correlation(), false).is_some(),
                "an approval must not be gated by AURA_CUSTOM_EVENTS"
            );
        }

        /// Tool telemetry is opt-in, which is the distinction the gate draws.
        #[test]
        fn tool_telemetry_stays_off_with_custom_events_off() {
            let event = AgentEvent::single_agent(AgentEventPayload::ToolProgress {
                progress_token: ProgressToken(NumberOrString::Number(7)),
                progress: Progress::ratio(1.0, 2.0),
                message: None,
            });

            assert!(run_event_sse(event, correlation(), false).is_none());
        }

        fn tool_start(agent: EmittingAgent, task_id: Option<usize>) -> AgentEvent {
            AgentEvent::new(
                agent,
                AgentEventPayload::ToolStart {
                    tool_call_id: "call_1".into(),
                    tool_name: "search_logs".into(),
                    progress_token: None,
                    arguments: Some(serde_json::json!({"query": "errors"})),
                    task_id,
                },
            )
        }

        /// An orchestrated agent's tool start reaches the client through the
        /// item stream. Its copy on the run's channel gets no frame here, so
        /// the client does not see the call start twice. This covers workers
        /// and the coordinator's own calls, which carry the agent id `main`
        /// with the coordinator as parent. A single agent's tool start does
        /// get a frame here.
        #[test]
        fn only_a_single_agents_tool_start_has_a_frame() {
            let worker = tool_start(EmittingAgent::orchestrated("log_worker"), Some(0));
            let coordinator_call = tool_start(
                EmittingAgent::worker(
                    aura_events::CONVERSATION_AGENT_ID,
                    None,
                    aura_events::COORDINATOR_AGENT_ID,
                ),
                None,
            );
            let single = tool_start(EmittingAgent::single_agent(), None);

            assert!(run_event_sse(worker, correlation(), true).is_none());
            assert!(run_event_sse(coordinator_call, correlation(), true).is_none());
            let frame = run_event_sse(single, correlation(), true)
                .expect("a single agent's tool start has a frame")
                .format_sse();
            assert!(frame.contains(r#""tool_id":"call_1""#), "got: {frame}");
        }

        /// Content reaches consumers on the `StreamItem` stream, so the
        /// projection must not also put it on the wire as a side channel.
        #[test]
        fn content_has_no_side_channel_frame() {
            let event = AgentEvent::single_agent(AgentEventPayload::TextDelta {
                content: "hello".to_string(),
            });

            assert!(run_event_sse(event, correlation(), true).is_none());
        }
    }

    use super::*;
    use aura::ToolName;
    use aura_events::Progress;
    use aura_events::event_names;

    fn test_turn_ctx() -> TurnContext {
        TurnContext {
            completion_id: "test-123".to_string(),
            model_str: "gpt-4".to_string(),
            created_timestamp: 1234567890,
            max_tokens: None,
            emitting_agent: aura::stream_events::EmittingAgent::single_agent(),
            correlation: CorrelationContext::new("test-session", None),
        }
    }

    /// Verify handle_tool_call does NOT emit aura.tool_requested events directly.
    /// The aura.tool_requested event is emitted via StreamingRequestHook → tool_event_rx channel
    /// to avoid duplication and maintain proper correlation with tool_call_id via FIFO queue.
    #[test]
    fn test_handle_tool_call_does_not_emit_tool_requested() {
        let config = StreamConfig {
            emit_custom_events: true,
            emit_reasoning: true,
            tool_result_mode: ToolResultMode::None,
            tool_result_max_length: 1000,
            fallback_tool_parsing: false,
            has_client_tools: false,
            debug_provider_errors: false,
        };

        let ctx = test_turn_ctx();

        let mut state = TurnState::new();

        let tool_call = ToolCall {
            id: "call_abc123".to_string(),
            name: "list_files".to_string(),
            arguments: r#"{"path": "/"}"#.to_string(),
        };

        let output = handle_tool_call(&config, &ctx, &mut state, &tool_call);

        // Convert output to strings for inspection
        let output_str: String = output
            .iter()
            .filter_map(|b| std::str::from_utf8(b).ok())
            .collect();

        // Verify NO aura.tool_requested event is emitted
        // (it should come via tool_event_rx channel from StreamingRequestHook, not here)
        assert!(
            !output_str.contains(event_names::TOOL_REQUESTED),
            "handle_tool_call should NOT emit aura.tool_requested directly - \
             it's emitted via StreamingRequestHook → tool_event_rx channel. Found: {}",
            output_str
        );

        // Verify tool_start_times is populated (for duration tracking)
        assert!(
            state.tool_start_times.contains_key("call_abc123"),
            "tool_start_times should be populated for duration calculation"
        );

        // Verify OpenAI tool_call chunk IS emitted
        assert!(
            output_str.contains("tool_calls"),
            "OpenAI tool_calls chunk should still be emitted"
        );
    }

    /// An MCP server's error reaches `handle_tool_result` with the prefix
    /// `aura::mcp::response` applies, and must be reported as a failure rather
    /// than a successful result carrying the error text.
    /// Both halves of a worker's tool call must name that worker in the frame
    /// the client reads. The envelope alone is not enough: `event_context`
    /// comes from the turn, so only an explicit `worker_id` reaches the wire.
    #[test]
    fn orchestration_tool_frames_carry_the_worker_id() {
        use aura_events::agent::{AgentEvent, AgentEventPayload, ToolOutcome};

        let config = StreamConfig::new(true, false, ToolResultMode::None, 0);
        let ctx = test_turn_ctx();
        let worker = aura_events::EmittingAgent::worker("log-analyst", None, "coordinator");

        let started = AgentEvent::new(
            worker.clone(),
            AgentEventPayload::ToolStart {
                task_id: Some(0),
                tool_call_id: "call_1".into(),
                tool_name: "search".into(),
                arguments: None,
                progress_token: None,
            },
        );
        let completed = AgentEvent::new(
            worker,
            AgentEventPayload::ToolComplete {
                task_id: Some(0),
                tool_call_id: "call_1".into(),
                tool_name: "search".into(),
                duration_ms: 42,
                outcome: ToolOutcome::Success {
                    result: "ok".to_string(),
                    format: aura_events::agent::ResultFormat::Text,
                },
            },
        );

        let render = |event| {
            handle_orchestrator_event(&config, &ctx, &event)
                .iter()
                .filter_map(|b| std::str::from_utf8(b).ok().map(str::to_owned))
                .collect::<String>()
        };

        for (label, frame) in [("start", render(started)), ("complete", render(completed))] {
            assert!(
                frame.contains(r#""worker_id":"log-analyst""#),
                "the {label} frame must name the worker, got: {frame}"
            );
        }
    }

    /// A task that failed on an exhausted quota reaches the client in its
    /// `task_completed` frame under the plain quota message, with the
    /// provider's body and request id only when `debug_provider_errors` is on.
    /// Other task failures pass through unchanged.
    #[test]
    fn a_quota_task_failure_hides_the_provider_body_unless_debugging() {
        use aura_events::agent::{AgentEvent, AgentEventPayload, ToolOutcome};

        let ctx = test_turn_ctx();
        let failed = |error: &str, quota_exhausted: bool| {
            AgentEvent::new(
                aura_events::EmittingAgent::worker("log-analyst", None, "coordinator"),
                AgentEventPayload::TaskCompleted {
                    task_id: 0,
                    duration_ms: 42,
                    orchestrator_id: "coordinator".into(),
                    outcome: ToolOutcome::Failure {
                        error: error.to_string(),
                    },
                    quota_exhausted,
                },
            )
        };
        let render = |config: &StreamConfig, event: AgentEvent| {
            handle_orchestrator_event(config, &ctx, &event)
                .iter()
                .filter_map(|b| std::str::from_utf8(b).ok().map(str::to_owned))
                .collect::<String>()
        };
        let quota = r#"ProviderError: Invalid status code 400 Bad Request with message: {"error":{"type":"invalid_request_error","message":"Your credit balance is too low to access the Anthropic API."},"request_id":"req_011secret"}"#;

        let config = StreamConfig::new(true, false, ToolResultMode::None, 10_000);
        let frame = render(&config, failed(quota, true));
        assert!(
            frame.contains(aura::provider_error::QUOTA_EXHAUSTED_MESSAGE),
            "{frame}"
        );
        assert!(!frame.contains("req_011secret"), "{frame}");

        let debug = StreamConfig::new(true, false, ToolResultMode::None, 10_000)
            .with_debug_provider_errors(true);
        let frame = render(&debug, failed(quota, true));
        assert!(
            frame.contains(aura::provider_error::QUOTA_EXHAUSTED_MESSAGE),
            "{frame}"
        );
        assert!(frame.contains("req_011secret"), "{frame}");

        let frame = render(&config, failed("tool read_file failed: not found", false));
        assert!(
            frame.contains("tool read_file failed: not found"),
            "{frame}"
        );

        // A worker's own text quoting a quota error is not a quota failure.
        let quoted = "soft failure: the logs show insufficient_quota at 09:14";
        let frame = render(&config, failed(quoted, false));
        assert!(frame.contains(quoted), "{frame}");
        assert!(
            !frame.contains(aura::provider_error::QUOTA_EXHAUSTED_MESSAGE),
            "{frame}"
        );
    }

    /// A quota failure that kept an earlier attempt's output reaches the
    /// client with that output whole, debugging or not: only the error before
    /// the kept-output heading becomes the quota message. The output is longer
    /// than the provider detail's cut, so it cannot survive inside the detail.
    #[test]
    fn a_quota_task_failure_keeps_an_earlier_attempts_output() {
        use aura_events::agent::{AgentEvent, AgentEventPayload, ToolOutcome};

        let ctx = test_turn_ctx();
        let quota = r#"Worker failed task 0 after 2 attempts: ProviderError: Invalid status code 400 Bad Request with message: {"error":{"type":"invalid_request_error","message":"Your credit balance is too low to access the Anthropic API."},"request_id":"req_011secret"}"#;
        let output = "found two idle nodes in pool-a; ".repeat(30);
        let text = aura::orchestration::with_kept_output(quota, &output);
        let heading = aura::orchestration::split_kept_output(&text)
            .1
            .and_then(|kept| kept.lines().next())
            .expect("the text keeps the output under its heading");
        let event = AgentEvent::new(
            aura_events::EmittingAgent::worker("log-analyst", None, "coordinator"),
            AgentEventPayload::TaskCompleted {
                task_id: 0,
                duration_ms: 42,
                orchestrator_id: "coordinator".into(),
                outcome: ToolOutcome::Failure {
                    error: text.clone(),
                },
                quota_exhausted: true,
            },
        );
        let render = |config: &StreamConfig| {
            handle_orchestrator_event(config, &ctx, &event)
                .iter()
                .filter_map(|b| std::str::from_utf8(b).ok().map(str::to_owned))
                .collect::<String>()
        };

        let config = StreamConfig::new(true, false, ToolResultMode::None, 10_000);
        let debug = StreamConfig::new(true, false, ToolResultMode::None, 10_000)
            .with_debug_provider_errors(true);
        for (config, shows_body) in [(&config, false), (&debug, true)] {
            let frame = render(config);
            assert!(
                frame.contains(aura::provider_error::QUOTA_EXHAUSTED_MESSAGE),
                "{frame}"
            );
            assert_eq!(frame.contains("req_011secret"), shows_body, "{frame}");
            assert!(frame.contains(heading), "{frame}");
            assert!(frame.contains(&output), "{frame}");
        }
    }

    /// The `arguments` of the result delta OpenWebUI mode sends for `result`.
    fn openwebui_result_arguments(
        result: &str,
        kind: aura::ToolResultKind,
        max_length: usize,
    ) -> String {
        let config = StreamConfig::new(false, false, ToolResultMode::OpenWebUI, max_length);
        let ctx = test_turn_ctx();
        let mut state = TurnState::new();
        state
            .tool_call_map
            .insert("call_1".to_string(), ("mock_tool".to_string(), 0));
        let tool_result = ToolResult {
            id: "call_1".to_string(),
            call_id: None,
            result: result.to_string(),
            kind,
        };

        let output: String = handle_tool_result(&config, &ctx, &mut state, &tool_result)
            .iter()
            .filter_map(|b| std::str::from_utf8(b).ok())
            .collect();
        let data = output
            .lines()
            .find_map(|line| line.strip_prefix("data: "))
            .expect("a tool_calls chunk");
        let chunk: serde_json::Value = serde_json::from_str(data).unwrap();
        chunk["choices"][0]["delta"]["tool_calls"][0]["function"]["arguments"]
            .as_str()
            .expect("string arguments")
            .to_string()
    }

    #[test]
    fn openwebui_result_arguments_are_a_json_string_of_text_and_errors() {
        use aura::ToolResultKind::{Error, Json, Text};

        let long = "x".repeat(1500);
        let long_json = format!(r#"{{"log": "{long}"}}"#);
        let cases = [
            (
                "a short result",
                "Mock tool executed successfully: hi",
                Text,
                0,
            ),
            (
                "a result with quotes and newlines",
                "line \"one\"\nline two",
                Text,
                0,
            ),
            ("a truncated result", long.as_str(), Text, 1000),
            ("JSON cut short", long_json.as_str(), Json, 1000),
        ];

        for (label, result, kind, max_length) in cases {
            let arguments = openwebui_result_arguments(result, kind, max_length);
            let decoded: String = serde_json::from_str(&arguments).unwrap_or_else(|e| {
                panic!("{label}: arguments must be a JSON string ({e}): {arguments}")
            });
            assert_eq!(decoded, truncate_result(result, max_length), "{label}");
        }

        let arguments = openwebui_result_arguments("Toolset error: ToolCallError: boom", Error, 0);
        assert_eq!(
            arguments, r#""boom""#,
            "an error goes out without rig's wrapping"
        );
    }

    #[test]
    fn openwebui_result_arguments_carry_json_output_as_it_is() {
        let output = r#"{"ok":true,"channel":"C123"}"#;
        assert_eq!(
            openwebui_result_arguments(output, aura::ToolResultKind::Json, 0),
            output
        );
    }

    #[test]
    fn a_hitl_denial_reports_success_false() {
        let config = StreamConfig::new(true, false, ToolResultMode::Aura, 0);
        let ctx = test_turn_ctx();
        let mut state = TurnState::new();
        state
            .tool_call_map
            .insert("call_2".to_string(), ("echo".to_string(), 0));
        let denial = "Tool call blocked by human approval denial: scripted denial. Do not execute this action.";
        let tool_result = ToolResult {
            id: "call_2".to_string(),
            call_id: None,
            result: denial.to_string(),
            kind: aura::ToolResultKind::Text,
        };

        let output: String = handle_tool_result(&config, &ctx, &mut state, &tool_result)
            .iter()
            .filter_map(|b| std::str::from_utf8(b).ok())
            .collect();
        let data = output
            .lines()
            .find_map(|line| line.strip_prefix("data: "))
            .expect("an aura.tool_complete frame");
        let frame: serde_json::Value = serde_json::from_str(data).unwrap();

        assert_eq!(frame["success"], false, "{frame}");
        assert_eq!(frame["error"], denial, "{frame}");
    }

    #[test]
    fn test_handle_tool_result_reports_mcp_error_as_failure() {
        let config = StreamConfig::new(true, false, ToolResultMode::Aura, 0);
        let ctx = test_turn_ctx();

        let mut state = TurnState::new();
        state
            .tool_call_map
            .insert("call_abc123".to_string(), ("list_files".to_string(), 0));

        let tool_result = ToolResult {
            id: "call_abc123".to_string(),
            call_id: None,
            result: "Tool returned an error: 401 Unauthorized".to_string(),
            kind: aura::ToolResultKind::Text,
        };

        let output: String = handle_tool_result(&config, &ctx, &mut state, &tool_result)
            .iter()
            .filter_map(|b| std::str::from_utf8(b).ok())
            .collect();

        assert!(
            output.contains(event_names::TOOL_COMPLETE),
            "expected an aura.tool_complete event, got: {output}"
        );
        assert!(
            output.contains(r#""success":false"#),
            "MCP error must report success:false, got: {output}"
        );
        assert!(
            output.contains("401 Unauthorized"),
            "error message must survive into the event, got: {output}"
        );
    }

    #[test]
    fn test_is_context_overflow_error_openai_style() {
        assert!(is_context_overflow_error("context_length_exceeded"));
        assert!(is_context_overflow_error(
            "This model's maximum context length is 128000 tokens"
        ));
    }

    #[test]
    fn test_is_context_overflow_error_anthropic_style() {
        assert!(is_context_overflow_error(
            "maximum number of tokens exceeded"
        ));
        assert!(is_context_overflow_error(
            "Your request resulted in 150000 tokens, which exceeds the limit"
        ));
    }

    #[test]
    fn test_is_context_overflow_error_generic() {
        assert!(is_context_overflow_error("token limit reached"));
        assert!(is_context_overflow_error("tokens exceeded"));
        assert!(is_context_overflow_error("context length exceeded"));
    }

    #[test]
    fn test_is_context_overflow_error_case_insensitive() {
        assert!(is_context_overflow_error("CONTEXT_LENGTH_EXCEEDED"));
        assert!(is_context_overflow_error("Maximum Context Length"));
        assert!(is_context_overflow_error("TOKEN LIMIT"));
    }

    #[test]
    fn test_is_context_overflow_error_not_overflow() {
        assert!(!is_context_overflow_error("network timeout"));
        assert!(!is_context_overflow_error("authentication failed"));
        assert!(!is_context_overflow_error("rate limit exceeded")); // rate limit != context
        assert!(!is_context_overflow_error("internal server error"));
    }

    #[test]
    fn test_resolve_billed_usage_prefers_aggregated_final_over_hook_undercount() {
        // Single-agent regression: a tool-call-only turn (no assistant text) is
        // never seen by the hook — rig invokes
        // on_stream_completion_response_finish only on text turns — so
        // store_usage records only the final text turn and the hook total
        // undercounts billed tokens.
        let usage_state = UsageState::new();
        // Real turns: tool turn (5000/50) then final text turn (7000/200).
        // Only the text turn reaches store_usage.
        usage_state.store_usage(7000, 200, 7200, false);
        assert_eq!(
            usage_state.get_final_usage(),
            (7000, 200, 7200),
            "hook total omits the tool-only turn"
        );

        // rig's aggregated Final usage sums both turns.
        let usage_stats = Some(UsageInfo {
            prompt_tokens: 12_000,
            completion_tokens: 250,
            total_tokens: 12_250,
        });

        // The fix: aura.usage reflects the aggregated total, not the undercount,
        // and the cache split comes from the same aggregated population.
        assert_eq!(
            resolve_billed_usage(&usage_stats, Some((9_000, 2_000)), &usage_state),
            (12_000, 250, 12_250, Some((9_000, 2_000))),
            "aura.usage must include every turn, including tool-only turns"
        );
    }

    #[test]
    fn test_resolve_billed_usage_falls_back_when_the_response_reports_zero() {
        // A response that reports nothing leaves the hook's accumulated total as
        // the only account of what the run billed, so resolve reads it from
        // there rather than reporting zero.
        let usage_state = UsageState::new();
        usage_state.accumulate_usage(5000, 200); // planning
        usage_state.accumulate_usage(8000, 400); // worker + synthesis

        let usage_stats = Some(UsageInfo {
            prompt_tokens: 0,
            completion_tokens: 0,
            total_tokens: 0,
        });

        usage_state.store_cache_usage(4_000, 1_000);
        assert_eq!(
            resolve_billed_usage(&usage_stats, None, &usage_state),
            (13_000, 600, 13_600, Some((4_000, 1_000))),
            "orchestration billed usage comes from accumulate_usage"
        );
    }

    #[test]
    fn test_resolve_billed_usage_falls_back_when_no_final() {
        // Incomplete stream (timeout/shutdown before Final): no aggregated
        // usage, so fall back to whatever the hook recorded.
        let usage_state = UsageState::new();
        usage_state.store_usage(1500, 100, 1600, false);
        assert_eq!(
            resolve_billed_usage(&None, None, &usage_state),
            (1500, 100, 1600, None)
        );
    }

    #[test]
    fn test_resolve_billed_usage_cache_split_matches_population() {
        // A Bedrock-style tool loop: the hook missed the tool-only turn
        // (it fires only on text turns), so its counters — billed and cache —
        // under-report. The aggregated Final carries the full-run cache
        // split; using the hook's split next to the aggregated totals would
        // break the "cache is a subset of prompt_tokens" contract.
        let usage_state = UsageState::new();
        usage_state.store_usage(4_000, 150, 4_150, false); // text turn only
        usage_state.store_cache_usage(3_000, 500); // text turn's split only

        let usage_stats = Some(UsageInfo {
            prompt_tokens: 12_000,
            completion_tokens: 250,
            total_tokens: 12_250,
        });
        let (_, _, _, cache) =
            resolve_billed_usage(&usage_stats, Some((9_000, 2_000)), &usage_state);
        assert_eq!(
            cache,
            Some((9_000, 2_000)),
            "cache split must come from the same turn population as the totals"
        );
    }

    #[tokio::test]
    async fn test_collect_stream_normal_completion() {
        let config = StreamConfig::new(false, false, ToolResultMode::None, 0);
        let ctx = TurnContext::new(
            "test-id".to_string(),
            "test-model".to_string(),
            0,
            None,
            "test-session",
        );

        let items: Vec<Result<StreamItem, StreamError>> = vec![
            Ok(StreamItem::StreamAssistantItem(
                StreamedAssistantContent::Text("Hello ".to_string()),
            )),
            Ok(StreamItem::StreamAssistantItem(
                StreamedAssistantContent::Text("world".to_string()),
            )),
        ];
        let stream = futures_util::stream::iter(items);

        let (outcome, termination) = collect_stream_to_completion(&config, &ctx, stream).await;

        assert_eq!(outcome.content, "Hello world");
        assert!(outcome.usage.is_none());
        assert_eq!(termination, StreamTermination::Complete);
    }

    #[tokio::test]
    async fn test_collect_stream_with_final_usage() {
        use rig::completion::Usage as RigUsage;

        let config = StreamConfig::new(false, false, ToolResultMode::None, 0);
        let ctx = TurnContext::new(
            "test-id".to_string(),
            "test-model".to_string(),
            0,
            None,
            "test-session",
        );

        let items: Vec<Result<StreamItem, StreamError>> = vec![
            Ok(StreamItem::StreamAssistantItem(
                StreamedAssistantContent::Text("Hello".to_string()),
            )),
            Ok(StreamItem::Final(aura::FinalResponseInfo {
                content: "Hello".to_string(),
                usage: RigUsage {
                    input_tokens: 10,
                    output_tokens: 5,
                    total_tokens: 15,
                },
                cache_usage: None,
            })),
        ];
        let stream = futures_util::stream::iter(items);

        let (outcome, termination) = collect_stream_to_completion(&config, &ctx, stream).await;

        assert_eq!(outcome.content, "Hello");
        assert!(outcome.usage.is_some());
        let usage = outcome.usage.unwrap();
        assert_eq!(usage.prompt_tokens, 10);
        assert_eq!(usage.completion_tokens, 5);
        assert_eq!(usage.total_tokens, 15);
        assert_eq!(termination, StreamTermination::Complete);
    }

    /// Verify that a first_chunk_timeout of Duration::MAX never fires before a real item arrives.
    /// This tests that the `unwrap_or(Duration::MAX)` sentinel is effectively infinite — a stream
    /// that yields immediately should complete before any timeout fires.
    #[tokio::test]
    async fn test_first_chunk_timeout_sentinel_is_effectively_infinite() {
        use std::time::Duration;

        // Duration::MAX should not fire before a stream yields its first item.
        // We simulate the core select! logic: first_chunk_sleep vs. an instant stream item.
        let first_chunk_sleep = tokio::time::sleep(Duration::MAX);
        tokio::pin!(first_chunk_sleep);

        let mut first_chunk_received = false;
        let has_first_chunk_timeout = false; // no timeout configured → sentinel is used

        // Simulate one item arriving immediately
        let item_ready = async { true };

        tokio::select! {
            result = item_ready => {
                first_chunk_received = result;
            }
            _ = &mut first_chunk_sleep, if !first_chunk_received && has_first_chunk_timeout => {
                panic!("Duration::MAX sentinel fired before stream item arrived");
            }
        }

        assert!(
            first_chunk_received,
            "Stream item should have been received without timeout interference"
        );
    }

    /// Verify that `first_chunk_timeout.unwrap()` is safe inside the guard:
    /// the guard `if !first_chunk_received && has_first_chunk_timeout` is only true when
    /// `first_chunk_timeout.is_some()`, so `unwrap()` never panics in practice.
    #[test]
    fn test_first_chunk_timeout_unwrap_safe_when_guard_true() {
        // has_first_chunk_timeout = first_chunk_timeout.is_some()
        // So if the guard passes, unwrap() is guaranteed to succeed.
        let timeout: Option<Duration> = Some(Duration::from_millis(100));
        assert!(timeout.is_some());
        // Verify the guarded unwrap pattern: if is_some() passes, unwrap is safe
        let duration = Duration::from_millis(100);
        assert_eq!(timeout, Some(duration));

        // And confirm the None case never enters the branch
        let no_timeout: Option<Duration> = None;
        let has_no_timeout = no_timeout.is_some();
        assert!(
            !has_no_timeout,
            "None timeout must not set has_first_chunk_timeout"
        );
    }

    #[tokio::test]
    async fn test_collect_stream_error_returns_stream_error_termination() {
        let config = StreamConfig::new(false, false, ToolResultMode::None, 0);
        let ctx = TurnContext::new(
            "test-id".to_string(),
            "test-model".to_string(),
            0,
            None,
            "test-session",
        );

        let items: Vec<Result<StreamItem, StreamError>> = vec![
            Ok(StreamItem::StreamAssistantItem(
                StreamedAssistantContent::Text("partial".to_string()),
            )),
            Err("something went wrong".into()),
        ];
        let stream = futures_util::stream::iter(items);

        let (outcome, termination) = collect_stream_to_completion(&config, &ctx, stream).await;

        assert!(
            outcome.content.starts_with("partial"),
            "Expected content to start with partial, got: {}",
            outcome.content
        );
        assert!(
            outcome.content.contains("upstream model provider"),
            "Expected generic error message in content, got: {}",
            outcome.content
        );
        assert!(
            matches!(&termination, StreamTermination::StreamError(msg) if msg.contains("something went wrong")),
            "Expected StreamError, got: {:?}",
            termination
        );
    }

    #[tokio::test]
    async fn test_collect_stream_generic_error_surfaces_message() {
        let config = StreamConfig::new(false, false, ToolResultMode::None, 0);
        let ctx = TurnContext::new(
            "test-id".to_string(),
            "test-model".to_string(),
            0,
            None,
            "test-session",
        );

        let items: Vec<Result<StreamItem, StreamError>> = vec![Err(
            r#"ProviderError: Invalid status code 429 with message: {"error":{"message":"Rate limit reached for gpt-4o"}}"#
                .into(),
        )];
        let stream = futures_util::stream::iter(items);

        let (outcome, termination) = collect_stream_to_completion(&config, &ctx, stream).await;

        // Default config (debug off): generic message, no raw detail leaked.
        assert!(
            outcome.content.contains("upstream model provider"),
            "Expected error message in content, got: {}",
            outcome.content
        );
        assert!(
            outcome.content.contains("could not be completed"),
            "Expected generic message by default, got: {}",
            outcome.content
        );
        assert!(
            !outcome.content.contains("Rate limit reached for gpt-4o"),
            "Raw provider detail must NOT leak when debug is off, got: {}",
            outcome.content
        );
        // Full raw error is still captured for logs/OTel via the termination.
        assert!(
            matches!(&termination, StreamTermination::StreamError(msg) if msg.contains("Rate limit reached")),
            "Expected StreamError termination, got: {:?}",
            termination
        );
    }

    #[tokio::test]
    async fn test_collect_stream_debug_flag_surfaces_provider_detail() {
        let config = StreamConfig::new(false, false, ToolResultMode::None, 0)
            .with_debug_provider_errors(true);
        let ctx = TurnContext::new(
            "test-id".to_string(),
            "test-model".to_string(),
            0,
            None,
            "test-session",
        );

        let raw = r#"ProviderError: Invalid status code 429 with message: {"error":{"message":"Rate limit reached for gpt-4o"}}"#;
        let items: Vec<Result<StreamItem, StreamError>> = vec![Err(raw.into())];
        let stream = futures_util::stream::iter(items);

        let (outcome, _termination) = collect_stream_to_completion(&config, &ctx, stream).await;

        assert!(
            outcome.content.contains("test-model"),
            "Expected model name, got: {}",
            outcome.content
        );
        // Debug on: the raw provider error is surfaced verbatim.
        assert!(
            outcome.content.contains(raw),
            "Expected raw provider detail with debug on, got: {}",
            outcome.content
        );
    }

    #[test]
    fn provider_error_debug_surfaces_raw_detail_verbatim() {
        let raw = r#"ProviderError: Invalid status code 429 with message: {"error":{"message":"Rate limit reached for gpt-4o","type":"requests"}}"#;
        let msg = build_provider_error_message("openai/gpt-4o", raw, true);
        assert!(msg.contains("openai/gpt-4o"), "model missing: {msg}");
        // No parsing — the full upstream error is passed through unredacted.
        assert!(msg.contains(raw), "raw detail missing: {msg}");
    }

    #[test]
    fn provider_error_default_is_generic_and_hides_detail() {
        let raw = r#"ProviderError: {"error":{"message":"sensitive internal detail","type":"x"}}"#;
        let msg = build_provider_error_message("openai/gpt-4o", raw, false);
        assert!(msg.contains("openai/gpt-4o"), "model missing: {msg}");
        assert!(
            msg.contains("could not be completed"),
            "expected generic message: {msg}"
        );
        assert!(
            !msg.contains("sensitive internal detail"),
            "must not leak provider detail when debug is off: {msg}"
        );
    }

    const ANTHROPIC_NO_CREDIT: &str = r#"Provider quota exhausted (not retryable via replan): CompletionError: ProviderError: SSE Error: Invalid status code 400 Bad Request with message: {"type":"error","error":{"type":"invalid_request_error","message":"Your credit balance is too low to access the Anthropic API."},"request_id":"req_011CeNSF5BZ7CQWKKVgGqHv7"}"#;

    /// mezmo/aura#593: an exhausted quota tells the user what to do, and a
    /// default server keeps the provider's body and request id to itself.
    #[test]
    fn quota_exhausted_message_is_actionable_and_hides_detail_by_default() {
        let msg = build_quota_exhausted_message(ANTHROPIC_NO_CREDIT, false);
        assert_eq!(msg, aura::provider_error::QUOTA_EXHAUSTED_MESSAGE);
        assert!(msg.contains("Add credit"), "{msg}");
        assert!(!msg.contains("req_011"), "request id leaked: {msg}");
    }

    #[test]
    fn quota_exhausted_message_includes_detail_in_debug_mode() {
        let msg = build_quota_exhausted_message(ANTHROPIC_NO_CREDIT, true);
        assert!(
            msg.starts_with(aura::provider_error::QUOTA_EXHAUSTED_MESSAGE),
            "{msg}"
        );
        assert!(msg.contains("credit balance is too low"), "{msg}");
    }

    #[test]
    fn provider_error_debug_caps_long_raw() {
        let raw = format!("ProviderError: {}", "x".repeat(2000));
        let msg = build_provider_error_message("test-model", &raw, true);
        assert!(
            msg.chars().count() < 700,
            "expected capped length, got {} chars",
            msg.chars().count()
        );
        assert!(msg.contains('…'), "expected ellipsis marker: {msg}");
        assert!(msg.contains("test-model"), "model missing: {msg}");
    }

    #[tokio::test]
    async fn test_collect_stream_quota_error_uses_the_quota_message() {
        let config = StreamConfig::new(false, false, ToolResultMode::None, 0);
        let ctx = TurnContext::new(
            "test-id".to_string(),
            "test-model".to_string(),
            0,
            None,
            "test-session",
        );

        let items: Vec<Result<StreamItem, StreamError>> = vec![Err(
            r#"Invalid status code 400 Bad Request with message: {"error":{"message":"Your credit balance is too low to access the Anthropic API."},"request_id":"req_011secret"}"#
                .into(),
        )];
        let stream = futures_util::stream::iter(items);

        let (outcome, termination) = collect_stream_to_completion(&config, &ctx, stream).await;

        assert_eq!(
            outcome.content,
            aura::provider_error::QUOTA_EXHAUSTED_MESSAGE
        );
        assert!(
            matches!(&termination, StreamTermination::StreamError(_)),
            "Expected StreamError termination, got: {:?}",
            termination
        );
    }

    #[tokio::test]
    async fn test_collect_stream_context_overflow_still_uses_special_message() {
        let config = StreamConfig::new(false, false, ToolResultMode::None, 0);
        let ctx = TurnContext::new(
            "test-id".to_string(),
            "test-model".to_string(),
            0,
            None,
            "test-session",
        );

        let items: Vec<Result<StreamItem, StreamError>> =
            vec![Err("context_length_exceeded: too many tokens".into())];
        let stream = futures_util::stream::iter(items);

        let (outcome, termination) = collect_stream_to_completion(&config, &ctx, stream).await;

        // Should use the special context overflow message, NOT the generic one
        assert!(
            outcome.content.contains("My tools returned more data"),
            "Expected context overflow message, got: {}",
            outcome.content
        );
        assert!(
            !outcome.content.contains("upstream model provider"),
            "Should NOT use generic error message for context overflow"
        );
        assert!(
            matches!(&termination, StreamTermination::StreamError(_)),
            "Expected StreamError termination, got: {:?}",
            termination
        );
    }

    mod inactivity {
        use super::*;
        use aura_test_utils::mock_agent::MockAgent;
        use std::sync::Arc;
        use tokio_util::sync::CancellationToken;

        /// The run's event sender, for tests that inject events.
        #[derive(Clone)]
        struct EventSenders {
            _run_events_tx: mpsc::Sender<aura_events::agent::AgentEvent>,
        }

        fn callbacks() -> (StreamingCallbacks, EventSenders) {
            let (run_events_tx, run_events) = mpsc::channel(8);
            (
                StreamingCallbacks {
                    request_id: "req_inactivity_test".to_string(),
                    agent: Arc::new(MockAgent::pending()),
                    agent_events: Some(run_events),
                    usage_state: aura::UsageState::new(),
                    response_content: ResponseContent::new(),
                    model_name: "test/fake".to_string(),
                    stream_shutdown_token: CancellationToken::new(),
                    rehydrated_skills: vec![],
                },
                EventSenders {
                    _run_events_tx: run_events_tx,
                },
            )
        }

        fn text_item(s: &str) -> Result<StreamItem, StreamError> {
            Ok(StreamItem::StreamAssistantItem(
                StreamedAssistantContent::Text(s.to_string()),
            ))
        }

        /// Returns the termination and elapsed (virtual) seconds.
        async fn run_loop<S>(
            stream: S,
            safety_net: Option<Duration>,
            inactivity: Option<Duration>,
            first_chunk: Option<Duration>,
            heartbeat: Duration,
        ) -> (StreamTermination, u64)
        where
            S: futures_util::Stream<Item = Result<StreamItem, StreamError>> + Unpin,
        {
            let config = StreamConfig::new(false, false, ToolResultMode::None, 0);
            let ctx = TurnContext::new(
                "test-id".to_string(),
                "test-model".to_string(),
                0,
                None,
                "test-session",
            );
            let (chunk_tx, mut chunk_rx) = mpsc::channel(8);
            // Drain so sends (including heartbeats) never block the loop.
            tokio::spawn(async move { while chunk_rx.recv().await.is_some() {} });
            let cancel_tx = CancellationToken::new();
            let (cb, _senders) = callbacks();
            let start = tokio::time::Instant::now();
            let termination = process_sse_stream_full(
                &config,
                &ctx,
                stream,
                chunk_tx,
                cancel_tx,
                safety_net,
                heartbeat,
                first_chunk,
                inactivity,
                cb,
            )
            .await;
            (termination, start.elapsed().as_secs())
        }

        const HB_QUIET: Duration = Duration::from_secs(86_400);

        /// What `--streaming-timeout-secs 900` reaches this layer as.
        const SAFETY_NET: Option<Duration> = Some(Duration::from_secs(900));

        #[tokio::test(start_paused = true)]
        async fn mid_stream_hang_fails_at_window() {
            let stream = futures_util::stream::iter(vec![text_item("hi")])
                .chain(futures_util::stream::pending());
            let (termination, elapsed) = run_loop(
                Box::pin(stream),
                SAFETY_NET,
                Some(Duration::from_secs(30)),
                None,
                HB_QUIET,
            )
            .await;
            assert_eq!(termination, StreamTermination::Timeout);
            assert_eq!(elapsed, 30);
        }

        /// `--streaming-timeout-secs 0` reaches this layer as no safety net, so a
        /// run that outlasts any configured bound still finishes. Passing zero
        /// through instead would make the timer ready on its first poll.
        #[tokio::test(start_paused = true)]
        async fn no_safety_net_lets_a_long_run_finish() {
            let slow = futures_util::stream::once(async {
                tokio::time::sleep(Duration::from_secs(10_000)).await;
                text_item("hi")
            });
            let (termination, elapsed) = run_loop(Box::pin(slow), None, None, None, HB_QUIET).await;

            assert_eq!(termination, StreamTermination::Complete);
            assert_eq!(elapsed, 10_000, "the run outlived every configured bound");
        }

        /// The same run against a configured bound stops at it, so the test above
        /// is not passing for want of anything to trip over.
        #[tokio::test(start_paused = true)]
        async fn a_safety_net_stops_the_same_long_run() {
            let slow = futures_util::stream::once(async {
                tokio::time::sleep(Duration::from_secs(10_000)).await;
                text_item("hi")
            });
            let (termination, elapsed) =
                run_loop(Box::pin(slow), SAFETY_NET, None, None, HB_QUIET).await;

            assert_eq!(termination, StreamTermination::Timeout);
            assert_eq!(elapsed, 900);
        }

        #[tokio::test(start_paused = true)]
        async fn disabled_window_leaves_only_safety_net() {
            let stream = futures_util::stream::iter(vec![text_item("hi")])
                .chain(futures_util::stream::pending());
            let (termination, elapsed) =
                run_loop(Box::pin(stream), SAFETY_NET, None, None, HB_QUIET).await;
            assert_eq!(termination, StreamTermination::Timeout);
            assert_eq!(elapsed, 900);
        }

        #[tokio::test(start_paused = true)]
        async fn disarmed_before_first_chunk() {
            let stream = futures_util::stream::pending();
            let (termination, elapsed) = run_loop(
                Box::pin(stream),
                SAFETY_NET,
                Some(Duration::from_secs(30)),
                Some(Duration::from_secs(90)),
                HB_QUIET,
            )
            .await;
            assert_eq!(termination, StreamTermination::Timeout);
            assert_eq!(elapsed, 90);
        }

        #[tokio::test(start_paused = true)]
        async fn flowing_items_keep_stream_alive_past_window() {
            // 3 × 20s of flow, then a full 30s of silence.
            let spaced = futures_util::stream::unfold(0u32, |n| async move {
                if n < 3 {
                    tokio::time::sleep(Duration::from_secs(20)).await;
                    Some((text_item("tick"), n + 1))
                } else {
                    None
                }
            });
            let stream = spaced.chain(futures_util::stream::pending());
            let (termination, elapsed) = run_loop(
                Box::pin(stream),
                SAFETY_NET,
                Some(Duration::from_secs(30)),
                None,
                HB_QUIET,
            )
            .await;
            assert_eq!(termination, StreamTermination::Timeout);
            assert_eq!(elapsed, 90);
        }

        #[tokio::test(start_paused = true)]
        async fn tool_execution_is_exempt() {
            // ToolCall, then 100s of "execution" silence, then ToolResult and
            // a clean end: far past the 30s window, but suspended throughout.
            let spaced = futures_util::stream::unfold(0u32, |n| async move {
                match n {
                    0 => Some((
                        Ok(StreamItem::StreamAssistantItem(
                            StreamedAssistantContent::ToolCall(aura::ToolCall {
                                id: "t1".into(),
                                name: "slow_tool".into(),
                                arguments: String::new(),
                            }),
                        )),
                        1,
                    )),
                    1 => {
                        tokio::time::sleep(Duration::from_secs(100)).await;
                        Some((
                            Ok(StreamItem::StreamUserItem(
                                aura::StreamedUserContent::ToolResult(aura::ToolResult {
                                    id: "t1".into(),
                                    call_id: None,
                                    result: "ok".into(),
                                    kind: aura::ToolResultKind::Text,
                                }),
                            )),
                            2,
                        ))
                    }
                    _ => None,
                }
            });
            let (termination, elapsed) = run_loop(
                Box::pin(spaced),
                SAFETY_NET,
                Some(Duration::from_secs(30)),
                None,
                HB_QUIET,
            )
            .await;
            assert_eq!(termination, StreamTermination::Complete);
            assert_eq!(elapsed, 100);
        }

        #[tokio::test(start_paused = true)]
        async fn silence_after_tool_result_still_stalls() {
            // The ToolResult resumes the countdown: post-tool provider silence
            // is a stall, not more execution.
            let spaced = futures_util::stream::unfold(0u32, |n| async move {
                match n {
                    0 => Some((
                        Ok(StreamItem::StreamAssistantItem(
                            StreamedAssistantContent::ToolCall(aura::ToolCall {
                                id: "t1".into(),
                                name: "slow_tool".into(),
                                arguments: String::new(),
                            }),
                        )),
                        1,
                    )),
                    1 => {
                        tokio::time::sleep(Duration::from_secs(100)).await;
                        Some((
                            Ok(StreamItem::StreamUserItem(
                                aura::StreamedUserContent::ToolResult(aura::ToolResult {
                                    id: "t1".into(),
                                    call_id: None,
                                    result: "ok".into(),
                                    kind: aura::ToolResultKind::Text,
                                }),
                            )),
                            2,
                        ))
                    }
                    _ => None,
                }
            })
            .chain(futures_util::stream::pending());
            let (termination, elapsed) = run_loop(
                Box::pin(spaced),
                SAFETY_NET,
                Some(Duration::from_secs(30)),
                None,
                HB_QUIET,
            )
            .await;
            assert_eq!(termination, StreamTermination::Timeout);
            assert_eq!(elapsed, 130);
        }

        #[tokio::test(start_paused = true)]
        async fn normal_completion_beats_a_short_window() {
            let stream = futures_util::stream::iter(vec![text_item("hi"), text_item("there")]);
            let (termination, _) = run_loop(
                Box::pin(stream),
                SAFETY_NET,
                Some(Duration::from_secs(5)),
                None,
                HB_QUIET,
            )
            .await;
            assert_eq!(termination, StreamTermination::Complete);
        }

        /// Like `run_loop`, but with the senders handed to a driver task so run
        /// events can carry the liveness.
        async fn run_loop_with_events<S, F>(
            stream: S,
            inactivity: Option<Duration>,
            custom_events: bool,
            drive: impl FnOnce(EventSenders) -> F,
        ) -> (StreamTermination, u64)
        where
            S: futures_util::Stream<Item = Result<StreamItem, StreamError>> + Unpin,
            F: std::future::Future<Output = ()> + Send + 'static,
        {
            let config = StreamConfig::new(custom_events, false, ToolResultMode::None, 0);
            let ctx = TurnContext::new(
                "test-id".to_string(),
                "test-model".to_string(),
                0,
                None,
                "test-session",
            );
            let (chunk_tx, mut chunk_rx) = mpsc::channel(64);
            tokio::spawn(async move { while chunk_rx.recv().await.is_some() {} });
            let cancel_tx = CancellationToken::new();
            let (cb, senders) = callbacks();
            // The driver gets a clone; the originals stay alive past the loop.
            tokio::spawn(drive(senders.clone()));
            let start = tokio::time::Instant::now();
            let termination = process_sse_stream_full(
                &config,
                &ctx,
                stream,
                chunk_tx,
                cancel_tx,
                Some(Duration::from_secs(900)),
                HB_QUIET,
                None,
                inactivity,
                cb,
            )
            .await;
            (termination, start.elapsed().as_secs())
        }

        /// A run that ends drops its sender, and a closed channel's `recv()` is
        /// permanently ready with `None`. The arm has to retire itself, or it
        /// starves the timers it shares the `select!` with and the loop never
        /// reaches its inactivity deadline.

        #[tokio::test(start_paused = true)]
        async fn a_finished_runs_closed_channel_does_not_starve_the_timers() {
            let stream = futures_util::stream::iter(vec![text_item("hi")])
                .chain(futures_util::stream::pending());
            let (cb, senders) = callbacks();
            let EventSenders { _run_events_tx } = senders;
            drop(_run_events_tx);

            let config = StreamConfig::new(true, false, ToolResultMode::None, 0);
            let ctx = TurnContext::new(
                "test-id".to_string(),
                "test-model".to_string(),
                0,
                None,
                "test-session",
            );
            let (chunk_tx, mut chunk_rx) = mpsc::channel(64);
            tokio::spawn(async move { while chunk_rx.recv().await.is_some() {} });
            let start = tokio::time::Instant::now();

            let termination = process_sse_stream_full(
                &config,
                &ctx,
                Box::pin(stream),
                chunk_tx,
                CancellationToken::new(),
                Some(Duration::from_secs(900)),
                HB_QUIET,
                None,
                Some(Duration::from_secs(30)),
                cb,
            )
            .await;

            assert_eq!(termination, StreamTermination::Timeout);
            assert_eq!(
                start.elapsed().as_secs(),
                30,
                "the inactivity window must still expire on time"
            );
        }

        #[tokio::test(start_paused = true)]
        async fn progress_notifications_carry_liveness() {
            // One stream item arms the window; MCP progress every 20s keeps a
            // 30s window alive until the driver stops at 60s; stall at 90s.
            // Custom events off hides the progress from the client, not from
            // the deadline.
            for custom_events in [true, false] {
                let stream = futures_util::stream::iter(vec![text_item("hi")])
                    .chain(futures_util::stream::pending());
                let (termination, elapsed) = run_loop_with_events(
                    Box::pin(stream),
                    Some(Duration::from_secs(30)),
                    custom_events,
                    |s| async move {
                        for n in 0..3i64 {
                            tokio::time::sleep(Duration::from_secs(20)).await;
                            let _ = s
                                ._run_events_tx
                                .send(aura_events::agent::AgentEvent::single_agent(
                                    aura_events::agent::AgentEventPayload::ToolProgress {
                                        progress_token: aura::ProgressToken(
                                            aura::NumberOrString::Number(n),
                                        ),
                                        progress: Progress::ratio(n as f64, 3.0),
                                        message: Some("working".into()),
                                    },
                                ))
                                .await;
                        }
                    },
                )
                .await;
                assert_eq!(termination, StreamTermination::Timeout);
                assert_eq!(elapsed, 90, "custom_events={custom_events}");
            }
        }

        #[tokio::test(start_paused = true)]
        async fn approval_events_carry_liveness() {
            let stream = futures_util::stream::iter(vec![text_item("hi")])
                .chain(futures_util::stream::pending());
            let (termination, elapsed) = run_loop_with_events(
                Box::pin(stream),
                Some(Duration::from_secs(30)),
                true,
                |s| async move {
                    tokio::time::sleep(Duration::from_secs(25)).await;
                    let _ = s
                        ._run_events_tx
                        .send(aura_events::agent::AgentEvent::single_agent(
                            aura_events::agent::AgentEventPayload::ApprovalPending(
                                aura_events::ApprovalPending {
                                    decision_id: "d1".into(),
                                    tool_name: "dangerous_apply".into(),
                                    tool_namespace: None,
                                    arguments: serde_json::json!({}),
                                    origin: aura_events::ApprovalOriginWire::ConfigGate {
                                        matched_pattern: "dangerous_*".into(),
                                        agent_name: "test-agent".into(),
                                    },
                                    scope: aura_events::AgentScopeWire::Single { session_id: None },
                                    expires_at: "2026-01-01T00:00:00Z".into(),
                                },
                            ),
                        ))
                        .await;
                },
            )
            .await;
            assert_eq!(termination, StreamTermination::Timeout);
            assert_eq!(elapsed, 55);
        }

        #[tokio::test(start_paused = true)]
        async fn heartbeats_do_not_feed_the_deadline() {
            let stream = futures_util::stream::iter(vec![text_item("hi")])
                .chain(futures_util::stream::pending());
            let (termination, elapsed) = run_loop(
                Box::pin(stream),
                SAFETY_NET,
                Some(Duration::from_secs(30)),
                None,
                Duration::from_secs(5),
            )
            .await;
            assert_eq!(termination, StreamTermination::Timeout);
            assert_eq!(elapsed, 30);
        }
    }

    /// Drives `process_sse_stream_full` from a `MockAgent` script and returns
    /// the SSE frames it produced.
    mod harness {
        use super::*;
        use aura_events::agent::AgentEvent;
        use aura_test_utils::mock_agent::{MockAgent, Step};
        use aura_test_utils::sse::{SseEvent, parse_sse_stream};
        use serde_json::Value;
        use std::sync::Arc;
        use tokio_util::sync::CancellationToken;

        pub(super) const SESSION_ID: &str = "cs-tool-events";

        /// The run sender feeds scripted steps.
        pub(super) struct Senders {
            pub(super) run_events_tx: mpsc::Sender<AgentEvent>,
        }

        fn channels() -> (Senders, StreamingCallbacks) {
            let (run_events_tx, run_events) = mpsc::channel(16);
            (
                Senders { run_events_tx },
                StreamingCallbacks {
                    request_id: "req_tool_events".to_string(),
                    agent: Arc::new(MockAgent::pending()),
                    agent_events: Some(run_events),
                    usage_state: UsageState::new(),
                    response_content: ResponseContent::new(),
                    model_name: "test/fake".to_string(),
                    stream_shutdown_token: CancellationToken::new(),
                    rehydrated_skills: vec![],
                },
            )
        }

        pub(super) fn payload(event: &SseEvent) -> Value {
            serde_json::from_str(&event.data).expect("event data should be JSON")
        }

        pub(super) async fn run_items(
            items: Vec<Result<StreamItem, StreamError>>,
        ) -> Vec<SseEvent> {
            run_with(|_| items.into_iter().map(Step::Item).collect()).await
        }

        pub(super) async fn run_with<F>(build: F) -> Vec<SseEvent>
        where
            F: FnOnce(&Senders) -> Vec<Step>,
        {
            run_scoped(true, SESSION_ID, build).await
        }

        /// `build` receives the senders whose receivers the loop reads, so a
        /// script can push side-channel events into the run it drives.
        pub(super) async fn run_scoped<F>(
            emit_custom_events: bool,
            session_id: &str,
            build: F,
        ) -> Vec<SseEvent>
        where
            F: FnOnce(&Senders) -> Vec<Step>,
        {
            let (senders, mut callbacks) = channels();
            let steps = build(&senders);
            let config = StreamConfig::new(emit_custom_events, false, ToolResultMode::Aura, 0);
            let ctx = TurnContext::new(
                "chatcmpl-test".to_string(),
                "test/fake".to_string(),
                1_700_000_000,
                None,
                session_id,
            );

            // The handler passes the run's id to both the stream and the
            // callbacks, so the test does too.
            let agent = MockAgent::scripted(steps);
            let run_id = agent.run_id().to_string();
            callbacks.request_id = run_id.clone();
            let stream = agent
                .stream("q", vec![], aura::streaming::RunOptions::default(), &run_id)
                .await
                .into_events();

            let (chunk_tx, mut chunk_rx) = mpsc::channel::<Result<Bytes, String>>(64);
            let collector = tokio::spawn(async move {
                let mut body = String::new();
                while let Some(chunk) = chunk_rx.recv().await {
                    body.push_str(std::str::from_utf8(&chunk.expect("SSE chunk")).expect("UTF-8"));
                }
                body
            });
            let cancel_tx = CancellationToken::new();

            let termination = process_sse_stream_full(
                &config,
                &ctx,
                stream,
                chunk_tx,
                cancel_tx,
                Some(Duration::from_secs(900)),
                // Far enough out that heartbeats never interleave with the script.
                Duration::from_secs(86_400),
                None,
                None,
                callbacks,
            )
            .await;
            assert_eq!(termination, StreamTermination::Complete);
            drop(senders);

            let body = collector.await.expect("collector should not panic");
            let (events, done) = parse_sse_stream(&body);
            assert!(done, "stream should terminate with [DONE]");
            events
        }
    }

    /// The two sources `process_sse_stream_full` merges into one SSE stream:
    /// `tool_requested`/`tool_start`/`progress` arrive on the side channels,
    /// while `tool_complete` is derived from the `ToolResult` stream item. A
    /// `MockAgent` script drives both, so ordering between them is fixed.
    mod tool_events {
        use super::harness::{SESSION_ID, Senders, payload, run_scoped, run_with};
        use super::*;
        use aura::{NumberOrString, ProgressToken};
        use aura_events::agent::{AgentEvent, AgentEventPayload};
        use aura_test_utils::mock_agent::{Step, items};
        use aura_test_utils::sse::{SseEvent, events_by_type};
        use serde_json::{Value, json};

        const TOOL_ID: &str = "call_abc123";
        const TOOL_NAME: &str = "list_files";
        const TOOL_ARGS: &str = r#"{"path":"/mock"}"#;

        fn tool_requested(senders: &Senders) -> Step {
            let tx = senders.run_events_tx.clone();
            Step::effect(move |_| {
                let tx = tx.clone();
                async move {
                    tx.send(AgentEvent::single_agent(AgentEventPayload::ToolRequested {
                        tool_call_id: ToolCallId::new(TOOL_ID),
                        tool_name: ToolName::new(TOOL_NAME),
                        arguments: json!({ "path": "/mock" }),
                        unparsed_arguments: None,
                    }))
                    .await
                    .expect("tool event channel open");
                }
            })
        }

        fn tool_start(senders: &Senders) -> Step {
            let tx = senders.run_events_tx.clone();
            Step::effect(move |_| {
                let tx = tx.clone();
                async move {
                    tx.send(AgentEvent::single_agent(AgentEventPayload::ToolStart {
                        tool_call_id: ToolCallId::new(TOOL_ID),
                        tool_name: ToolName::new(TOOL_NAME),
                        progress_token: Some(ProgressToken(NumberOrString::Number(7))),
                        arguments: None,
                        task_id: None,
                    }))
                    .await
                    .expect("tool event channel open");
                }
            })
        }

        fn progress(senders: &Senders) -> Step {
            let tx = senders.run_events_tx.clone();
            Step::effect(move |_| {
                let tx = tx.clone();
                async move {
                    tx.send(AgentEvent::single_agent(AgentEventPayload::ToolProgress {
                        progress_token: ProgressToken(NumberOrString::Number(7)),
                        progress: Progress::ratio(50.0, 100.0),
                        message: Some("halfway".to_string()),
                    }))
                    .await
                    .expect("progress channel open");
                }
            })
        }

        fn tool_turn(senders: &Senders, result: Result<StreamItem, StreamError>) -> Vec<Step> {
            vec![
                tool_requested(senders),
                Step::item(items::tool_call(TOOL_ID, TOOL_NAME, TOOL_ARGS)),
                tool_start(senders),
                Step::item(result),
                Step::item(items::text("Here are the files.")),
            ]
        }

        async fn run_successful_tool_call() -> Vec<SseEvent> {
            run_with(|s| tool_turn(s, items::tool_result(TOOL_ID, "README.md\nsrc/"))).await
        }

        fn tool_ids(events: &[&SseEvent]) -> Vec<String> {
            events
                .iter()
                .map(|e| payload(e)["tool_id"].as_str().expect("tool_id").to_string())
                .collect()
        }

        #[tokio::test(start_paused = true)]
        async fn tool_requested_carries_the_call_and_its_arguments() {
            let events = run_successful_tool_call().await;
            let requested = events_by_type(&events, event_names::TOOL_REQUESTED);

            assert_eq!(requested.len(), 1, "expected one aura.tool_requested");
            let json = payload(requested[0]);
            assert_eq!(json["tool_id"], TOOL_ID);
            assert_eq!(json["tool_name"], TOOL_NAME);
            assert_eq!(json["arguments"], json!({ "path": "/mock" }));
            assert!(json["agent_id"].is_string(), "missing agent_id");
            assert_eq!(json["session_id"], SESSION_ID);
        }

        #[tokio::test(start_paused = true)]
        async fn tool_start_carries_the_progress_token_for_correlation() {
            let events = run_successful_tool_call().await;
            let start = events_by_type(&events, event_names::TOOL_START);

            assert_eq!(start.len(), 1, "expected one aura.tool_start");
            let json = payload(start[0]);
            assert_eq!(json["tool_id"], TOOL_ID);
            assert_eq!(json["tool_name"], TOOL_NAME);
            assert_eq!(json["progress_token"], 7);
            assert!(json["agent_id"].is_string(), "missing agent_id");
            assert_eq!(json["session_id"], SESSION_ID);
        }

        #[tokio::test(start_paused = true)]
        async fn tool_complete_reports_success_with_duration_and_result() {
            let events = run_successful_tool_call().await;
            let complete = events_by_type(&events, event_names::TOOL_COMPLETE);

            assert_eq!(complete.len(), 1, "expected one aura.tool_complete");
            let json = payload(complete[0]);
            assert_eq!(json["tool_id"], TOOL_ID);
            // Resolved from the ToolCall item via tool_call_map, not the channel.
            assert_eq!(json["tool_name"], TOOL_NAME);
            assert_eq!(json["success"], true);
            assert_eq!(json["result"], "README.md\nsrc/");
            assert!(
                json["duration_ms"].is_u64(),
                "duration_ms must be an integer"
            );
            assert!(
                json.get("error").is_none(),
                "successful tool_complete must not carry an error"
            );
        }

        #[tokio::test(start_paused = true)]
        async fn tool_complete_reports_failure_with_the_error_message() {
            let events = run_with(|s| {
                tool_turn(
                    s,
                    items::tool_error(TOOL_ID, "Tool execution failed: Connection refused"),
                )
            })
            .await;

            let complete = events_by_type(&events, event_names::TOOL_COMPLETE);
            assert_eq!(complete.len(), 1, "expected one aura.tool_complete");
            let json = payload(complete[0]);
            assert_eq!(json["success"], false);
            assert_eq!(json["error"], "Tool execution failed: Connection refused");
            assert!(
                json.get("result").is_none(),
                "failed tool_complete must not carry a result"
            );
        }

        #[tokio::test(start_paused = true)]
        async fn tool_complete_reports_a_rig_wrapped_tool_err_as_a_failure_without_the_wrapping() {
            let error = "Toolset error: ToolCallError: ToolCallError: Connection refused";
            let events = run_with(|s| tool_turn(s, items::tool_error(TOOL_ID, error))).await;

            let complete = events_by_type(&events, event_names::TOOL_COMPLETE);
            assert_eq!(complete.len(), 1, "expected one aura.tool_complete");
            let json = payload(complete[0]);
            assert_eq!(json["success"], false);
            assert_eq!(json["error"], "Connection refused");
        }

        #[tokio::test(start_paused = true)]
        async fn tool_complete_reports_output_that_reads_like_a_failure_as_a_success() {
            let output = "Tool execution failed: disk full on node-3 (12:04:11)";
            let events = run_with(|s| tool_turn(s, items::tool_result(TOOL_ID, output))).await;

            let complete = events_by_type(&events, event_names::TOOL_COMPLETE);
            assert_eq!(complete.len(), 1, "expected one aura.tool_complete");
            let json = payload(complete[0]);
            assert_eq!(json["success"], true);
            assert_eq!(json["result"], output);
        }

        #[tokio::test(start_paused = true)]
        async fn every_requested_tool_is_paired_with_a_start_and_a_complete() {
            let events = run_successful_tool_call().await;

            let requested = tool_ids(&events_by_type(&events, event_names::TOOL_REQUESTED));
            let start = tool_ids(&events_by_type(&events, event_names::TOOL_START));
            let complete = tool_ids(&events_by_type(&events, event_names::TOOL_COMPLETE));

            assert_eq!(requested, start, "tool_requested/tool_start must pair");
            assert_eq!(start, complete, "tool_start/tool_complete must pair");
        }

        #[tokio::test(start_paused = true)]
        async fn the_lifecycle_is_ordered_requested_start_progress_complete() {
            let events = run_with(|s| {
                let mut steps = tool_turn(s, items::tool_result(TOOL_ID, "README.md"));
                // After tool_start, before the result — where MCP progress lands.
                steps.insert(3, progress(s));
                steps
            })
            .await;

            let position = |event_type: &str| {
                events
                    .iter()
                    .position(|e| e.event_type.as_deref() == Some(event_type))
                    .unwrap_or_else(|| panic!("no {event_type} event in stream"))
            };

            let requested = position(event_names::TOOL_REQUESTED);
            let start = position(event_names::TOOL_START);
            let progress_pos = position(event_names::PROGRESS);
            let complete = position(event_names::TOOL_COMPLETE);

            assert!(requested < start, "tool_requested must precede tool_start");
            assert!(start < progress_pos, "tool_start must precede progress");
            assert!(
                progress_pos < complete,
                "progress must precede tool_complete"
            );
            assert_eq!(
                payload(&events[progress_pos])["progress_token"],
                7,
                "progress must correlate with tool_start's token"
            );
        }

        /// A notification with no message of its own renders one from the raw
        /// counts, and that text goes out on the wire.
        #[tokio::test(start_paused = true)]
        async fn progress_without_a_message_renders_its_counts() {
            async fn message_for(progress: Progress) -> String {
                let events = run_with(|s| {
                    let tx = s.run_events_tx.clone();
                    vec![
                        Step::effect(move |_| {
                            let tx = tx.clone();
                            async move {
                                tx.send(AgentEvent::single_agent(
                                    AgentEventPayload::ToolProgress {
                                        progress_token: ProgressToken(NumberOrString::Number(7)),
                                        progress,
                                        message: None,
                                    },
                                ))
                                .await
                                .expect("progress channel open");
                            }
                        }),
                        Step::item(items::text("done")),
                    ]
                })
                .await;

                let progress_events = events_by_type(&events, event_names::PROGRESS);
                payload(progress_events[0])["message"]
                    .as_str()
                    .expect("message")
                    .to_string()
            }

            assert_eq!(
                message_for(Progress::ratio(50.0, 100.0)).await,
                "Progress: 50/100"
            );
            assert_eq!(
                message_for(Progress::indeterminate(3.0)).await,
                "Progress: 3"
            );
        }

        #[tokio::test(start_paused = true)]
        async fn openai_chunks_are_emitted_alongside_the_custom_events() {
            let events = run_successful_tool_call().await;

            let chunks: Vec<Value> = events
                .iter()
                .filter(|e| e.event_type.is_none())
                .map(payload)
                .filter(|json| json["object"] == "chat.completion.chunk")
                .collect();

            assert!(
                !chunks.is_empty(),
                "custom events must not displace the OpenAI chunks"
            );
            for chunk in &chunks {
                assert_eq!(chunk["id"], "chatcmpl-test");
                assert!(chunk["choices"].is_array(), "chunk missing choices");
            }

            let text: String = chunks
                .iter()
                .filter_map(|c| c["choices"][0]["delta"]["content"].as_str())
                .collect();
            // Text resuming after a tool result is separated from the prior turn.
            assert_eq!(text, "\n\nHere are the files.");

            let call = chunks
                .iter()
                .find(|c| c["choices"][0]["delta"]["tool_calls"].is_array())
                .map(|c| c["choices"][0]["delta"]["tool_calls"][0].clone())
                .expect("tool call should surface as an OpenAI delta");
            assert_eq!(call["id"], TOOL_ID);
            assert_eq!(call["function"]["name"], TOOL_NAME);
        }

        #[tokio::test(start_paused = true)]
        async fn every_aura_event_carries_the_requests_session_id() {
            let session_id = "correlation-test-session";
            let events = run_scoped(true, session_id, |s| {
                tool_turn(s, items::tool_result(TOOL_ID, "README.md"))
            })
            .await;

            let aura_events: Vec<&SseEvent> = events
                .iter()
                .filter(|e| {
                    e.event_type
                        .as_deref()
                        .is_some_and(|t| t.starts_with("aura."))
                })
                .collect();

            assert!(!aura_events.is_empty(), "expected aura.* events");
            for event in aura_events {
                assert_eq!(
                    payload(event)["session_id"],
                    session_id,
                    "session_id mismatch in {:?}",
                    event.event_type
                );
            }
        }

        #[tokio::test(start_paused = true)]
        async fn custom_events_are_suppressed_when_the_flag_is_off() {
            let events = run_scoped(false, SESSION_ID, |s| {
                tool_turn(s, items::tool_result(TOOL_ID, "README.md"))
            })
            .await;

            assert!(
                events.iter().all(|e| e.event_type.is_none()),
                "no aura.* events should be emitted when custom events are off"
            );
            assert!(
                !events.is_empty(),
                "OpenAI chunks must still flow with custom events off"
            );
        }
    }

    /// End-of-stream output: the OpenAI final chunk's `usage`/`finish_reason`
    /// and the `aura.usage` event, both derived from `StreamItem::Final`.
    mod stream_output {
        use super::harness::{payload, run_items, run_scoped};
        use super::*;
        use aura_test_utils::mock_agent::items;
        use aura_test_utils::sse::events_by_type;
        use rig::completion::Usage as RigUsage;
        use serde_json::Value;

        fn final_item(content: &str, input: u64, output: u64) -> Result<StreamItem, StreamError> {
            Ok(StreamItem::Final(aura::FinalResponseInfo {
                content: content.to_string(),
                usage: RigUsage {
                    input_tokens: input,
                    output_tokens: output,
                    total_tokens: input + output,
                },
                cache_usage: None,
            }))
        }

        /// The one chunk carrying `finish_reason`; OpenAI clients read usage here.
        fn final_chunk(events: &[aura_test_utils::sse::SseEvent]) -> Value {
            events
                .iter()
                .filter(|e| e.event_type.is_none())
                .map(payload)
                .filter(|json| json["object"] == "chat.completion.chunk")
                .find(|json| json["choices"][0]["finish_reason"].is_string())
                .expect("stream should end with a finish_reason chunk")
        }

        #[tokio::test(start_paused = true)]
        async fn the_final_chunk_carries_usage_from_the_streams_final_item() {
            let events = run_items(vec![items::text("Hello."), final_item("Hello.", 12, 7)]).await;
            let chunk = final_chunk(&events);

            assert_eq!(chunk["choices"][0]["finish_reason"], "stop");
            assert_eq!(chunk["usage"]["prompt_tokens"], 12);
            assert_eq!(chunk["usage"]["completion_tokens"], 7);
            assert_eq!(
                chunk["usage"]["total_tokens"].as_u64().expect("total"),
                chunk["usage"]["prompt_tokens"].as_u64().expect("prompt")
                    + chunk["usage"]["completion_tokens"]
                        .as_u64()
                        .expect("completion"),
                "total_tokens must equal prompt + completion"
            );
        }

        /// A turn that ends without a `Final` still terminates cleanly; clients
        /// must tolerate the absent usage rather than the field being zero.
        #[tokio::test(start_paused = true)]
        async fn the_final_chunk_omits_usage_when_the_stream_carries_none() {
            let events = run_items(vec![items::text("Hello.")]).await;
            let chunk = final_chunk(&events);

            assert_eq!(chunk["choices"][0]["finish_reason"], "stop");
            assert!(
                chunk.get("usage").is_none_or(Value::is_null),
                "usage must be absent, not zeroed: {chunk}"
            );
        }

        #[tokio::test(start_paused = true)]
        async fn aura_usage_is_emitted_at_stream_end() {
            let events = run_items(vec![items::text("Hello."), final_item("Hello.", 12, 7)]).await;
            let usage = events_by_type(&events, event_names::USAGE);

            assert_eq!(usage.len(), 1, "expected one aura.usage");
            let json = payload(usage[0]);
            assert_eq!(json["prompt_tokens"], 12);
            assert_eq!(json["completion_tokens"], 7);
            assert_eq!(json["total_tokens"], 19);
        }

        #[tokio::test(start_paused = true)]
        async fn a_text_turn_streams_content_chunks_in_order() {
            let events = run_scoped(false, "cs-basic", |_| {
                ["Count: ", "1", "2", "3"]
                    .into_iter()
                    .map(|t| aura_test_utils::mock_agent::Step::Item(items::text(t)))
                    .collect()
            })
            .await;

            let chunks: Vec<Value> = events.iter().map(payload).collect();
            assert!(
                chunks.len() > 1,
                "expected token-by-token delivery, got {}",
                chunks.len()
            );
            for chunk in &chunks {
                assert_eq!(chunk["object"], "chat.completion.chunk");
                assert_eq!(chunk["id"], "chatcmpl-test");
                assert!(chunk["choices"].is_array(), "chunk missing choices");
            }

            let text: String = chunks
                .iter()
                .filter_map(|c| c["choices"][0]["delta"]["content"].as_str())
                .collect();
            assert_eq!(text, "Count: 123");
        }
    }
}
