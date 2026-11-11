//! Lightweight factory for orchestration streaming.
//!
//! `OrchestratorFactory` implements `StreamingAgent` without constructing a full
//! `Orchestrator` up front. The real orchestrator is created lazily inside `stream()`
//! when a request arrives, ensuring MCP progress notifications route correctly
//! and avoiding duplicate resource allocation.

use std::time::Duration;

use async_trait::async_trait;
use futures::stream::{self, BoxStream};
use tokio_util::sync::CancellationToken;

use crate::config::{AgentBuildContext, RunId};
use crate::provider_agent::{StreamError, StreamItem};
use crate::streaming::StreamingAgent;

use super::emitter::Emitter;
use super::orchestrator::{
    Orchestrator, STREAM_CHUNK_SIZE, spawn_timeout_watcher, spawn_tool_event_forwarder,
};

/// Zero-state wrapper that implements `StreamingAgent` for orchestration mode.
///
/// Defers `Orchestrator` construction to `stream()` to avoid duplicate resource
/// allocation and ensure MCP progress notifications route correctly.
pub struct OrchestratorFactory {
    agent_build_context: AgentBuildContext,
    run_tools: crate::builder::RunToolFactory,
    /// The one run this factory streams.
    run_id: RunId,
    stream_claim: crate::streaming::StreamClaim,
}

/// A run's cancellation, and the signal that its task ended.
struct RunTokens {
    cancel: CancellationToken,
    finished: CancellationToken,
}

/// The response an orchestrated run finishes with.
///
/// Orchestration accumulates usage across every worker and coordinator turn, so
/// the totals come from the run rather than from one response. The cache counts
/// come with them, because a reader that finds usage on the response takes the
/// split from there too, and a split from a different turn population would not
/// be a subset of the prompt tokens it sits beside.
fn final_response(
    content: String,
    usage_state: &crate::UsageState,
) -> crate::provider_agent::FinalResponseInfo {
    let (input_tokens, output_tokens, total_tokens) = usage_state.get_final_usage();

    crate::provider_agent::FinalResponseInfo {
        content,
        usage: rig::completion::Usage {
            input_tokens,
            output_tokens,
            total_tokens,
        },
        cache_usage: usage_state.get_cache_usage().map(
            |(cache_read_input_tokens, cache_creation_input_tokens)| rig::completion::CacheUsage {
                cache_read_input_tokens,
                cache_creation_input_tokens,
            },
        ),
    }
}

/// Appends `run_prompt` to every prompt the run's coordinator and workers are
/// built from: the system prompt and any override of it, each worker's
/// preamble and the generic worker's system prompt.
fn add_run_prompt(context: &mut AgentBuildContext, run_prompt: &str) {
    let addition = format!("\n\n{run_prompt}");
    context.agent.system_prompt.push_str(&addition);
    if let Some(preamble) = context.preamble_override.as_mut() {
        preamble.push_str(&addition);
    }
    if let Some(orchestration) = context.orchestration.as_mut() {
        for worker in orchestration.workers.values_mut() {
            worker.preamble.push_str(&addition);
        }
        orchestration
            .worker_system_prompt
            .get_or_insert_with(String::new)
            .push_str(&addition);
    }
}

impl OrchestratorFactory {
    /// A factory for the run `agent_build_context.run_id`, or for a fresh run when
    /// the build context names none. The orchestration it spawns sees the same id.
    pub fn new(mut agent_build_context: AgentBuildContext) -> Self {
        let run_id = *agent_build_context.run_id.get_or_insert_with(RunId::mint);
        Self {
            agent_build_context,
            run_tools: crate::builder::no_run_tools(),
            run_id,
            stream_claim: crate::streaming::StreamClaim::default(),
        }
    }

    /// Give every worker of every run the tools `run_tools` builds, one
    /// instance per worker.
    pub fn with_run_tools(mut self, run_tools: crate::builder::RunToolFactory) -> Self {
        self.run_tools = run_tools;
        self
    }

    /// Spawn the background orchestration task and return its event stream.
    ///
    /// The `usage_state` handle is assigned to the inner `Orchestrator` so
    /// planning, worker, synthesis, and evaluation turns can accumulate into it.
    /// [`stream`](Self::stream) keeps a clone on the run it returns, so the
    /// streaming handler can read the totals for the final `aura.usage` event.
    #[allow(clippy::too_many_arguments)]
    fn spawn_orchestration_stream(
        &self,
        query: String,
        run_prompt: Option<String>,
        chat_history: Vec<rig::completion::Message>,
        tokens: RunTokens,
        run: std::sync::Arc<crate::run_context::RunContext>,
        usage_state: crate::UsageState,
        outer_budget: Option<Duration>,
    ) -> BoxStream<'static, Result<StreamItem, StreamError>> {
        let mut agent_build_context = self.agent_build_context.clone();
        if let Some(run_prompt) = &run_prompt {
            add_run_prompt(&mut agent_build_context, run_prompt);
        }
        let run_tools = std::sync::Arc::clone(&self.run_tools);

        // Create channel for orchestrator events
        let (event_tx, event_rx) =
            tokio::sync::mpsc::channel::<Result<StreamItem, StreamError>>(100);

        let run_id = run.id().to_string();
        let RunTokens { cancel, finished } = tokens;
        let cancel_token_clone = cancel.clone();
        // Marks the run finished on every exit path, which is what lets the
        // timeout watcher stop rather than sleeping out its full duration, and
        // what the run's reader waits on before recording the run. It is not
        // the run's cancel token: a run that finished was not cancelled.
        let done_guard = finished.drop_guard();
        // Capture parent span so child spans nest correctly in tracing.
        let parent_span = tracing::Span::current();
        tokio::spawn(tracing::Instrument::instrument(
            crate::run_context::with_run(std::sync::Arc::clone(&run), async move {
                // Declared first so it drops last: the task's streams, and
                // what their meters record on the way out, go before the
                // run is marked finished.
                let _done_guard = done_guard;
                let mut orchestrator = match Orchestrator::new(agent_build_context).await {
                    Ok(o) => o,
                    Err(e) => {
                        let _ = event_tx.send(Err(e)).await;
                        return;
                    }
                };
                // Share the caller's usage handle so accumulate_usage() writes
                // are visible to the streaming handler (UsageState is Arc-backed).
                orchestrator.usage_state = usage_state.clone();
                orchestrator.outer_budget = outer_budget;
                orchestrator.run_tools = run_tools;
                let emitter = Emitter::new(event_tx.clone(), std::sync::Arc::clone(&run));

                // Surface per-server connection status so degraded/unavailable
                // MCP servers are visible in orchestration mode too (workers
                // share this one manager).
                if let Some(ref mcp_manager) = orchestrator.mcp_manager {
                    // Workers share this manager, and their tool calls run on
                    // rig's server task where the run's scope does not reach.
                    mcp_manager
                        .bind_call(
                            std::sync::Arc::clone(&run),
                            aura_events::EmittingAgent::coordinator(),
                        )
                        .await;
                    let snapshot = mcp_manager.server_status_snapshot();
                    if !snapshot.is_empty() {
                        emitter.emit_item(StreamItem::McpStatus(snapshot)).await;
                    }
                }

                // Forward tool call events from workers to SSE stream
                spawn_tool_event_forwarder(
                    &orchestrator.tool_call_observer,
                    emitter.clone(),
                    cancel_token_clone.clone(),
                );

                tokio::select! {
                    result = orchestrator.run_orchestration(&query, chat_history, &emitter) => {
                        match result {
                            Ok(final_result) => {
                                for chunk in final_result.chars().collect::<Vec<_>>().chunks(STREAM_CHUNK_SIZE) {
                                    let text: String = chunk.iter().collect();
                                    emitter
                                        .emit_item(StreamItem::StreamAssistantItem(
                                            crate::provider_agent::StreamedAssistantContent::Text(text),
                                        ))
                                        .await;
                                }

                                emitter
                                    .emit_item(StreamItem::Final(final_response(
                                        final_result,
                                        &usage_state,
                                    )))
                                    .await;
                            }
                            Err(e) => {
                                let _ = event_tx.send(Err(e)).await;
                            }
                        }
                    }
                    _ = cancel_token_clone.cancelled() => {
                        tracing::info!("Orchestration cancelled");
                        if let Some(ref mcp_manager) = orchestrator.mcp_manager {
                            let cancelled = mcp_manager
                                .cancel_and_close_all(&run_id, "Client disconnected or timeout")
                                .await;
                            if cancelled > 0 {
                                tracing::info!("Cancelled {} MCP request(s) during orchestration shutdown", cancelled);
                            }
                        }
                    }
                }
            }),
            parent_span,
        ));

        // Convert receiver to stream
        let stream = stream::unfold(event_rx, |mut rx| async move {
            rx.recv().await.map(|item| (item, rx))
        });

        Box::pin(stream)
    }
}

#[async_trait]
impl StreamingAgent for OrchestratorFactory {
    fn get_provider_info(&self) -> (&str, &str) {
        self.agent_build_context.llm.model_info()
    }

    fn run_id(&self) -> RunId {
        self.run_id
    }

    /// The coordinator's window: it holds the persistent conversation, so it
    /// is the context a client measures the session against.
    fn context_window(&self) -> Option<u64> {
        self.agent_build_context.llm.context_window()
    }

    fn skills(&self) -> &[aura_config::SkillConfig] {
        &self.agent_build_context.agent.skills
    }

    async fn stream(
        &self,
        query: &str,
        chat_history: Vec<rig::completion::Message>,
        options: crate::streaming::RunOptions,
        request_id: &str,
    ) -> crate::streaming::AgentRun {
        let run_id = self.run_id;
        if let Err(refused) = self.stream_claim.claim(run_id, request_id) {
            return crate::streaming::AgentRun::refused(refused);
        }
        let attendance = options.attendance();
        let run_prompt = options.run_prompt().map(str::to_owned);
        let (timeout, cancel) = options.into_parts();
        let cancel_token = cancel.unwrap_or_default();

        let finished = CancellationToken::new();
        if let Some(timeout) = timeout {
            // Fire-and-forget: self-terminates when the run ends or the timeout fires.
            let _watcher_handle = spawn_timeout_watcher(
                timeout,
                cancel_token.clone(),
                finished.clone(),
                run_id.to_string(),
            );
        }

        // Share one UsageState between the inner orchestrator (writer) and the
        // streaming handler (reader) so aura.usage reflects the aggregate of
        // all orchestration LLM turns.
        let usage_state = crate::UsageState::new();
        let (run, run_events) =
            crate::run_context::RunContext::channel_on(run_id, cancel_token.clone());
        // Set before the orchestration is spawned, since each worker's tools
        // read attendance through a child of this context.
        run.attend(attendance);
        let context = std::sync::Arc::clone(&run);
        let stream = self.spawn_orchestration_stream(
            query.to_string(),
            run_prompt,
            chat_history,
            RunTokens {
                cancel: cancel_token.clone(),
                finished: finished.clone(),
            },
            run,
            usage_state.clone(),
            timeout,
        );

        crate::streaming::AgentRun::new(stream, cancel_token, usage_state)
            .observed_by(run_events)
            .within(context)
            .ending_with(finished)
    }

    async fn cancel_and_close_mcp(&self, _request_id: &str, _reason: &str) -> usize {
        // No-op: cancellation is handled inside the spawned task via cancel_token.
        0
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use futures::StreamExt;

    /// A factory's run id is fixed when it is built, and the orchestration it
    /// spawns carries the same one.
    #[test]
    fn a_factory_streams_the_run_it_was_built_for() {
        let named = crate::run_context::named_run_id("req_a");
        let build_context = AgentBuildContext {
            run_id: Some(named),
            ..AgentBuildContext::default()
        };
        let factory = OrchestratorFactory::new(build_context);
        assert_eq!(factory.run_id(), named);
        assert_eq!(factory.agent_build_context.run_id, Some(named));

        let unnamed = OrchestratorFactory::new(AgentBuildContext::default());
        let other = OrchestratorFactory::new(AgentBuildContext::default());
        assert_eq!(unnamed.agent_build_context.run_id, Some(unnamed.run_id()));
        assert_ne!(
            unnamed.run_id(),
            other.run_id(),
            "each factory mints its own"
        );
    }

    #[tokio::test]
    async fn a_factory_refuses_a_stream_naming_another_run() {
        let factory = OrchestratorFactory::new(AgentBuildContext::default());
        let items: Vec<_> = factory
            .stream(
                "q",
                Vec::new(),
                crate::streaming::RunOptions::default(),
                "req_123",
            )
            .await
            .into_events()
            .collect()
            .await;

        let [Err(error)] = items.as_slice() else {
            panic!("expected one refusal, got {items:?}");
        };
        assert!(matches!(
            error.downcast_ref::<crate::streaming::StreamRefused>(),
            Some(crate::streaming::StreamRefused::OtherId { run, .. }) if *run == factory.run_id()
        ));
    }

    /// A reader that finds usage on the response takes the cache split from
    /// there too, so the response carries the run's split with its totals.
    #[test]
    fn an_orchestrated_response_reports_what_the_run_billed() {
        let usage = crate::UsageState::new();
        usage.accumulate_usage(5_000, 200);
        usage.accumulate_usage(8_000, 400);
        usage.store_cache_usage(4_000, 1_000);

        let response = final_response("the answer".to_string(), &usage);

        assert_eq!(response.content, "the answer");
        assert_eq!(response.usage.input_tokens, 13_000);
        assert_eq!(response.usage.output_tokens, 600);
        assert_eq!(response.usage.total_tokens, 13_600);

        let cache = response
            .cache_usage
            .expect("a run that used the cache says so");
        assert_eq!(cache.cache_read_input_tokens, 4_000);
        assert_eq!(cache.cache_creation_input_tokens, 1_000);
    }

    /// A run that never touched the cache reports none, rather than zeros that
    /// would read as a cache miss.
    #[test]
    fn a_response_from_a_run_without_cache_reports_none() {
        let usage = crate::UsageState::new();
        usage.accumulate_usage(10, 5);

        assert!(
            final_response("hi".to_string(), &usage)
                .cache_usage
                .is_none()
        );
    }

    /// A run prompt joins the system prompt the coordinator is built from,
    /// every worker's preamble, and the generic worker's system prompt.
    #[test]
    fn a_run_prompt_reaches_the_coordinator_and_every_worker() {
        let mut context = AgentBuildContext::default();
        context.agent.system_prompt = "Coordinate.".to_owned();
        let mut orchestration = crate::orchestration::OrchestrationConfig::default();
        let worker: crate::orchestration::WorkerConfig =
            serde_json::from_value(serde_json::json!({
                "description": "searches",
                "preamble": "You search.",
            }))
            .unwrap();
        orchestration.workers.insert("finder".to_owned(), worker);
        context.orchestration = Some(orchestration);

        add_run_prompt(&mut context, "Sent by <@U1>.");

        assert_eq!(context.agent.system_prompt, "Coordinate.\n\nSent by <@U1>.");
        let orchestration = context.orchestration.unwrap();
        assert_eq!(
            orchestration.workers["finder"].preamble,
            "You search.\n\nSent by <@U1>."
        );
        assert_eq!(
            orchestration.worker_system_prompt.as_deref(),
            Some("\n\nSent by <@U1>.")
        );
    }

    /// A coordinator built from a preamble override reads the run prompt there.
    #[test]
    fn a_run_prompt_reaches_a_coordinator_whose_preamble_is_overridden() {
        let mut context = AgentBuildContext {
            preamble_override: Some("Coordinate instead.".to_owned()),
            ..AgentBuildContext::default()
        };

        add_run_prompt(&mut context, "Sent by <@U1>.");

        assert_eq!(
            context.effective_preamble(),
            "Coordinate instead.\n\nSent by <@U1>."
        );
    }

    /// The factory writes the run's starting attendance onto the run's
    /// context and hands that context over with the run, before any of the
    /// orchestration runs.
    #[tokio::test]
    async fn a_factory_hands_over_its_runs_context_with_its_attendance() {
        let factory = OrchestratorFactory::new(AgentBuildContext::default());
        let attended = crate::run_context::Attendance {
            present: true,
            claimed: true,
        };
        let run = factory
            .stream(
                "q",
                Vec::new(),
                crate::streaming::RunOptions::default().attended(attended),
                &factory.run_id().to_string(),
            )
            .await;
        let context = run
            .run_context()
            .expect("the factory hands over its run's context");
        assert_eq!(context.attendance(), attended);
    }
}
