//! One run's reply, built from the run's `SessionEvent`s on the runtime
//! API's session stream.
//!
//! Each agent event reaches the [`StreamHandler`] through the same `aura.*`
//! callbacks the chat completions stream drives. The events are built with
//! the same `aura-events` constructors the server uses. So the REPL renders
//! a run read from the runtime the same way it renders a chat completion.
//!
//! Lifecycle events go to [`StreamHandler::on_lifecycle_event`]. The chat
//! stream never carries them.

use std::borrow::Cow;
use std::collections::HashMap;

use aura_events::agent::{AgentEvent, AgentEventPayload, PASSTHROUGH_MARKER, ToolOutcome};
use aura_events::orchestration::{EventContext, OrchestrationStreamEvent};
use aura_events::run::{CancelCause, RunEnding, SessionEvent, SessionEventPayload};
use aura_events::{AuraStreamEvent, CorrelationContext, EmittingAgent, RunId, TokenCount};
use serde::Serialize;

use crate::api::stream::{AuraEventDispatch, StreamHandler, StreamResult};
use crate::api::types::AccumulatedToolCall;

/// The answer a cancelled run gives the conversation's history: what it
/// answered before it stopped, marked as cancelled, so the model knows the
/// answer was cut short.
pub fn cancelled_answer(partial: &str) -> String {
    let partial = partial.trim();
    if partial.is_empty() {
        "[Cancelled before any answer]".to_owned()
    } else {
        format!("{partial}\n\n[Cancelled before the answer was finished]")
    }
}

/// The answer a failed run gives the conversation's history: what it
/// answered before it failed, then its error.
pub fn failed_answer(partial: &str, error: &str) -> String {
    let partial = partial.trim();
    if partial.is_empty() {
        format!("[Error: {error}]")
    } else {
        format!("{partial}\n\n[Error: {error}]")
    }
}

/// The answer a turn whose read stopped before the run's ending gives the
/// conversation's history: what was read of it, marked as possibly
/// incomplete, then why.
pub fn incomplete_answer(partial: &str, reason: &str) -> String {
    let partial = partial.trim();
    if partial.is_empty() {
        format!("[No answer was read: {reason}]")
    } else {
        format!("{partial}\n\n[This answer may be incomplete: {reason}]")
    }
}

/// The error of a turn that ended without its run's whole answer.
#[derive(Debug, thiserror::Error)]
#[error("{cause}")]
pub struct TurnFailure {
    pub cause: TurnFailureCause,
    /// What the turn read of the run's answer.
    pub partial_answer: String,
}

/// Why a turn ended without its run's whole answer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TurnFailureCause {
    /// The run ended `Failed`, with its error in the server's words.
    RunFailed { error: String },
    /// The run ended `Cancelled`, with its cause and the canceller's reason.
    RunCancelled {
        cause: CancelCause,
        reason: Option<String>,
    },
    /// The session's stream ended before the run's ending was read.
    StreamEndedBeforeRun,
    /// The session's stream could not be reopened, for the given error.
    StreamFailed { error: String },
    /// A gap in the session's stream took the run's ending.
    RunEndingLost,
    /// A gap in the session's stream took some of the run's events.
    RunEventsLost,
}

impl TurnFailureCause {
    /// The cause as the turn's error shows it under the answer: a failed
    /// run's error in the server's words, or what stopped the read.
    pub fn error_message(&self) -> Cow<'_, str> {
        match self {
            Self::RunFailed { error } => Cow::Borrowed(error),
            Self::RunCancelled {
                cause,
                reason: None,
            } => Cow::Owned(format!("the run was cancelled ({cause})")),
            Self::RunCancelled {
                cause,
                reason: Some(reason),
            } => Cow::Owned(format!("the run was cancelled ({cause}): {reason}")),
            Self::StreamEndedBeforeRun => {
                Cow::Borrowed("the session's stream ended before the run did")
            }
            Self::StreamFailed { error } => Cow::Borrowed(error),
            Self::RunEndingLost => Cow::Borrowed("the session's stream lost the run's ending"),
            Self::RunEventsLost => {
                Cow::Borrowed("the session's stream lost some of the run's events")
            }
        }
    }
}

impl std::fmt::Display for TurnFailureCause {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::RunFailed { error } => write!(f, "the run failed: {error}"),
            Self::RunCancelled { .. }
            | Self::StreamEndedBeforeRun
            | Self::StreamFailed { .. }
            | Self::RunEndingLost
            | Self::RunEventsLost => f.write_str(&self.error_message()),
        }
    }
}

impl TurnFailure {
    /// The answer the turn gives the conversation's history: what it read
    /// of the run's answer, then the run's error, or a note that the answer
    /// may be incomplete when the read stopped before the run's ending.
    pub fn answer_for_history(&self) -> String {
        match &self.cause {
            TurnFailureCause::RunFailed { error } => failed_answer(&self.partial_answer, error),
            TurnFailureCause::RunCancelled { .. } => cancelled_answer(&self.partial_answer),
            TurnFailureCause::StreamEndedBeforeRun
            | TurnFailureCause::StreamFailed { .. }
            | TurnFailureCause::RunEndingLost
            | TurnFailureCause::RunEventsLost => {
                incomplete_answer(&self.partial_answer, &self.cause.error_message())
            }
        }
    }
}

/// One run's reply, built as its events come in.
///
/// It holds the text, the tool calls, and the readings kept for the end of
/// the reply.
pub struct RunReply {
    run_id: RunId,
    correlation: CorrelationContext,
    aura_events: AuraEventDispatch,
    text: String,
    has_streamed_text: bool,
    /// Whether the next text follows a tool's result, and so starts a new
    /// paragraph.
    needs_separator: bool,
    completed_text: Option<String>,
    tool_calls: Vec<AccumulatedToolCall>,
    /// The names of the tools the run asked for, by call id.
    requested_tool_names: HashMap<String, String>,
    has_client_tool_calls: bool,
    /// The run's billed usage and a single agent's context reading.
    closing_readings: Vec<(&'static str, String)>,
    ending: Option<RunEnding>,
    /// Whether a gap in the session's stream took some of the run's events.
    has_lost_events: bool,
}

impl RunReply {
    pub fn new(run_id: RunId) -> Self {
        Self {
            run_id,
            correlation: CorrelationContext::default(),
            aura_events: AuraEventDispatch::default(),
            text: String::new(),
            has_streamed_text: false,
            needs_separator: false,
            completed_text: None,
            tool_calls: Vec::new(),
            requested_tool_names: HashMap::new(),
            has_client_tool_calls: false,
            closing_readings: Vec::new(),
            ending: None,
            has_lost_events: false,
        }
    }

    /// How the run ended, once its ending has been read.
    pub fn ending(&self) -> Option<&RunEnding> {
        self.ending.as_ref()
    }

    /// The answer the run gives the conversation's history: its text, with
    /// a note when the run did not finish it.
    pub fn answer_for_history(&self) -> String {
        let text = self.text.trim();
        match &self.ending {
            Some(RunEnding::Cancelled { .. }) => cancelled_answer(text),
            Some(RunEnding::Failed { error }) => failed_answer(text, error),
            Some(RunEnding::Finished | RunEnding::Parked) if self.has_lost_events => {
                incomplete_answer(text, &TurnFailureCause::RunEventsLost.error_message())
            }
            Some(RunEnding::Finished | RunEnding::Parked) => text.to_owned(),
            None if text.is_empty() => "[The end of this run is missing on the server]".to_owned(),
            None => format!("{text}\n\n[The end of this answer is missing on the server]"),
        }
    }

    /// Records that a gap in the session's stream took some of the run's
    /// events, so the reply's text may be missing some of its answer.
    pub fn note_lost_events(&mut self) {
        self.has_lost_events = true;
    }

    /// The text the reply holds so far.
    pub fn text(&self) -> &str {
        &self.text
    }

    /// Applies one of the run's events. An event of another run, or one
    /// read after the run's ending, changes nothing.
    pub fn apply(&mut self, event: &SessionEvent, handler: &mut impl StreamHandler) {
        if event.run_id != Some(self.run_id) || self.ending.is_some() {
            return;
        }
        if self.correlation.session_id.is_empty() {
            self.correlation = CorrelationContext::new(event.session_id.as_str(), None);
        }
        match &event.payload {
            SessionEventPayload::Agent(agent_event) => self.apply_agent_event(agent_event, handler),
            SessionEventPayload::Lifecycle(lifecycle) => {
                handler.on_lifecycle_event(event);
                if let Some(ending) = lifecycle.ending() {
                    self.finish(ending, handler);
                }
            }
            _ => {}
        }
    }

    /// Turns the reply into the turn's result.
    ///
    /// A run that ended `Failed` or `Cancelled` is the turn's error, so
    /// what it read is not taken for the whole answer, and so is one a gap
    /// took some of the events of. Otherwise the result
    /// is the tool calls if the run asked the client to run a tool, and the
    /// text if not.
    pub fn into_turn_result(self) -> Result<StreamResult, TurnFailure> {
        let cause = match self.ending {
            Some(RunEnding::Failed { error }) => Some(TurnFailureCause::RunFailed { error }),
            Some(RunEnding::Cancelled { cause, reason }) => {
                Some(TurnFailureCause::RunCancelled { cause, reason })
            }
            _ if self.has_lost_events => Some(TurnFailureCause::RunEventsLost),
            _ => None,
        };
        if let Some(cause) = cause {
            return Err(TurnFailure {
                cause,
                partial_answer: self.text,
            });
        }
        Ok(
            if self.has_client_tool_calls && !self.tool_calls.is_empty() {
                StreamResult::ToolCalls {
                    text: self.text,
                    tool_calls: self.tool_calls,
                    server_results: self.aura_events.server_results,
                }
            } else {
                StreamResult::TextResponse(self.text)
            },
        )
    }

    /// Turns the reply into the turn's error, with what it read of the
    /// run's answer.
    pub fn into_turn_failure(self, cause: TurnFailureCause) -> TurnFailure {
        TurnFailure {
            cause,
            partial_answer: self.text,
        }
    }

    fn apply_agent_event(&mut self, event: &AgentEvent, handler: &mut impl StreamHandler) {
        use AgentEventPayload as Payload;

        let agent = &event.agent;
        let is_single_agent = agent.is_single_agent();
        match &event.payload {
            Payload::SessionInfo {
                model,
                model_context_limit,
            } => self.send(
                AuraStreamEvent::session_info(
                    model.as_str(),
                    model_context_limit.map(TokenCount::get),
                    self.correlation.clone(),
                ),
                handler,
            ),
            Payload::McpStatus { servers } => self.send(
                AuraStreamEvent::mcp_status(servers.clone(), self.correlation.clone()),
                handler,
            ),
            Payload::SkillsRehydrated { skills } => self.send(
                AuraStreamEvent::skills_rehydrated(skills.clone(), self.correlation.clone()),
                handler,
            ),
            Payload::TextDelta { content } => self.push_text(content, handler),
            Payload::Completed { content, .. } => self.completed_text = Some(content.clone()),
            Payload::Reasoning {
                content,
                task_id: None,
            } => self.send(
                AuraStreamEvent::reasoning(
                    content.as_str(),
                    EmittingAgent::single_agent(),
                    self.correlation.clone(),
                ),
                handler,
            ),
            Payload::Reasoning {
                content,
                task_id: Some(task_id),
            } if !is_single_agent => {
                self.send_orchestration(
                    OrchestrationStreamEvent::worker_reasoning(
                        *task_id,
                        agent.agent_id.as_str(),
                        content.as_str(),
                        self.event_context(),
                    ),
                    handler,
                );
                self.send(
                    AuraStreamEvent::reasoning(
                        content.as_str(),
                        agent.clone(),
                        self.correlation.clone(),
                    ),
                    handler,
                );
            }
            Payload::ToolRequested {
                tool_call_id,
                tool_name,
                arguments,
                unparsed_arguments,
            } => {
                self.requested_tool_names
                    .insert(tool_call_id.to_string(), tool_name.to_string());
                self.tool_calls.push(AccumulatedToolCall {
                    id: tool_call_id.to_string(),
                    name: tool_name.to_string(),
                    arguments: unparsed_arguments
                        .clone()
                        .unwrap_or_else(|| arguments.to_string()),
                });
                self.send(
                    AuraStreamEvent::tool_requested(
                        tool_call_id.as_str(),
                        tool_name.as_str(),
                        arguments.clone(),
                        agent.clone(),
                        self.correlation.clone(),
                    ),
                    handler,
                );
            }
            Payload::ToolStart {
                tool_call_id,
                tool_name,
                progress_token,
                arguments,
                task_id,
            } => {
                if !is_single_agent {
                    self.send_orchestration(
                        OrchestrationStreamEvent::tool_call_started(
                            *task_id,
                            tool_call_id.as_str(),
                            tool_name.as_str(),
                            agent.agent_id.as_str(),
                            arguments.clone(),
                            self.event_context(),
                        ),
                        handler,
                    );
                } else if task_id.is_none() && self.was_requested(tool_call_id.as_str()) {
                    self.send(
                        AuraStreamEvent::tool_start(
                            tool_call_id.as_str(),
                            tool_name.as_str(),
                            progress_token.clone(),
                            agent.clone(),
                            self.correlation.clone(),
                        ),
                        handler,
                    );
                }
            }
            Payload::ToolComplete {
                tool_call_id,
                tool_name,
                duration_ms,
                outcome,
                task_id,
            } => {
                if !is_single_agent {
                    let (success, result) = outcome_text(outcome);
                    self.send_orchestration(
                        OrchestrationStreamEvent::tool_call_completed(
                            *task_id,
                            tool_call_id.as_str(),
                            agent.agent_id.as_str(),
                            success,
                            *duration_ms,
                            non_empty(result),
                            self.event_context(),
                        ),
                        handler,
                    );
                } else if task_id.is_none() {
                    self.apply_tool_result(
                        tool_call_id.as_str(),
                        tool_name.as_str(),
                        *duration_ms,
                        outcome,
                        handler,
                    );
                }
            }
            Payload::ToolProgress {
                progress_token,
                progress,
                message,
            } => self.send(
                AuraStreamEvent::progress(
                    message
                        .clone()
                        .unwrap_or_else(|| format!("Progress: {progress}")),
                    "mcp_progress",
                    progress.percent(),
                    Some(progress_token.clone()),
                    agent.clone(),
                    self.correlation.clone(),
                ),
                handler,
            ),
            Payload::WorkerPhase { phase, task_id } => self.send(
                AuraStreamEvent::WorkerPhase {
                    phase: phase.clone(),
                    task_id: task_id.map(|task_id| task_id.to_string()),
                    agent: agent.clone(),
                    correlation: self.correlation.clone(),
                },
                handler,
            ),
            Payload::ToolUsage {
                tool_call_ids,
                usage,
            } => self.send(
                AuraStreamEvent::tool_usage(
                    tool_call_ids.iter().map(ToString::to_string).collect(),
                    usage.prompt_tokens.get(),
                    usage.completion_tokens.get(),
                    usage.total_tokens.get(),
                    agent.clone(),
                    self.correlation.clone(),
                ),
                handler,
            ),
            Payload::Usage {
                usage,
                cache_read_input_tokens,
                cache_creation_input_tokens,
            } if usage.prompt_tokens.get() > 0 => {
                let cache = cache_read_input_tokens
                    .zip(*cache_creation_input_tokens)
                    .map(|(read, creation)| (read.get(), creation.get()));
                self.hold_for_closing(AuraStreamEvent::usage(
                    usage.prompt_tokens.get(),
                    usage.completion_tokens.get(),
                    usage.total_tokens.get(),
                    cache,
                    self.correlation.clone(),
                ));
            }
            Payload::Usage { .. } => {}
            Payload::ContextUsage {
                context_tokens,
                response_tokens,
                context_window,
            } => {
                let reading = AuraStreamEvent::context_usage(
                    context_tokens.get(),
                    response_tokens.get(),
                    context_window.map(TokenCount::get),
                    agent_by_id(agent),
                    self.correlation.clone(),
                );
                if is_single_agent {
                    self.hold_for_closing(reading);
                } else {
                    self.send(reading, handler);
                }
            }
            Payload::ScratchpadUsage {
                tokens_intercepted,
                tokens_extracted,
            } => self.send(
                AuraStreamEvent::scratchpad_usage(
                    usize::try_from(tokens_intercepted.get()).unwrap_or(usize::MAX),
                    usize::try_from(tokens_extracted.get()).unwrap_or(usize::MAX),
                    agent_by_id(agent),
                    self.correlation.clone(),
                ),
                handler,
            ),
            Payload::ApprovalRequested(requested) => {
                self.send(
                    AuraStreamEvent::ApprovalRequested(requested.clone()),
                    handler,
                );
            }
            Payload::ApprovalPending(pending) => {
                self.send(AuraStreamEvent::ApprovalPending(pending.clone()), handler);
            }
            Payload::ApprovalCompleted(completed) => {
                self.send(
                    AuraStreamEvent::ApprovalCompleted(completed.clone()),
                    handler,
                );
            }
            payload if !is_single_agent => {
                if let Some(orchestration) = self.orchestration_event(payload, agent) {
                    self.send_orchestration(orchestration, handler);
                }
            }
            _ => {}
        }
    }

    /// Builds the `aura.orchestrator.*` event for an orchestrated run's
    /// planning or task event, the same way the server does.
    fn orchestration_event(
        &self,
        payload: &AgentEventPayload,
        agent: &EmittingAgent,
    ) -> Option<OrchestrationStreamEvent> {
        use AgentEventPayload as Payload;

        let context = self.event_context();
        let worker_id = agent.agent_id.as_str();
        let event = match payload {
            Payload::PlanCreated {
                goal,
                tasks,
                routing_mode,
                routing_rationale,
                planning_response,
            } => OrchestrationStreamEvent::plan_created(
                goal.as_str(),
                tasks.clone(),
                routing_mode.clone(),
                routing_rationale.as_str(),
                non_empty(planning_response),
                context,
            ),
            Payload::DirectAnswer {
                response,
                routing_rationale,
            } => OrchestrationStreamEvent::direct_answer(
                response.as_str(),
                routing_rationale.as_str(),
                context,
            ),
            Payload::ClarificationNeeded {
                question,
                options,
                routing_rationale,
            } => OrchestrationStreamEvent::clarification_needed(
                question.as_str(),
                options.clone(),
                routing_rationale.as_str(),
                context,
            ),
            Payload::TaskStarted {
                task_id,
                description,
                orchestrator_id,
            } => OrchestrationStreamEvent::task_started(
                *task_id,
                description.as_str(),
                orchestrator_id.as_str(),
                worker_id,
                context,
            ),
            Payload::TaskCompleted {
                task_id,
                duration_ms,
                orchestrator_id,
                outcome,
                quota_exhausted: _,
            } => {
                let (success, result) = outcome_text(outcome);
                OrchestrationStreamEvent::task_completed(
                    *task_id,
                    success,
                    *duration_ms,
                    orchestrator_id.as_str(),
                    worker_id,
                    non_empty(result),
                    context,
                )
            }
            Payload::TaskBlocked {
                task_id,
                tool_call_id,
                decision_id,
                tool_name,
                orchestrator_id,
            } => OrchestrationStreamEvent::task_blocked(
                *task_id,
                tool_call_id.as_str(),
                decision_id.as_str(),
                tool_name.as_str(),
                orchestrator_id.as_str(),
                worker_id,
                context,
            ),
            Payload::RunParked {
                run_id,
                decision_ids,
                expires_at,
                iteration,
            } => OrchestrationStreamEvent::run_parked(
                run_id.as_str(),
                decision_ids.clone(),
                expires_at.as_str(),
                *iteration,
                context,
            ),
            Payload::IterationComplete {
                iteration,
                will_replan,
                reasoning,
                gaps,
                timings,
            } => OrchestrationStreamEvent::iteration_complete(
                *iteration,
                *will_replan,
                non_empty(reasoning),
                gaps.clone(),
                *timings,
                context,
            ),
            Payload::ReplanStarted { iteration, trigger } => {
                OrchestrationStreamEvent::replan_started(*iteration, trigger.as_str(), context)
            }
            Payload::Synthesizing { iteration } => {
                OrchestrationStreamEvent::synthesizing(*iteration, context)
            }
            _ => return None,
        };
        Some(event)
    }

    /// Applies a single agent's tool result.
    ///
    /// A client tool's result is the passthrough marker, which asks the
    /// client to run the tool. It is not shown.
    ///
    /// A call the run never asked for is a scratchpad call. The chat stream
    /// does not show it, so it is skipped here too.
    fn apply_tool_result(
        &mut self,
        tool_call_id: &str,
        tool_name: &str,
        duration_ms: u64,
        outcome: &ToolOutcome,
        handler: &mut impl StreamHandler,
    ) {
        if let ToolOutcome::Success { result, .. } = outcome
            && result.contains(PASSTHROUGH_MARKER)
        {
            self.has_client_tool_calls = true;
            return;
        }
        if !self.was_requested(tool_call_id) {
            return;
        }
        self.needs_separator = true;
        let tool_name = self
            .requested_tool_names
            .get(tool_call_id)
            .map_or(tool_name, String::as_str)
            .to_owned();
        let event = match outcome {
            ToolOutcome::Success { result, .. } => AuraStreamEvent::tool_complete_success(
                tool_call_id,
                tool_name,
                duration_ms,
                result.as_str(),
                EmittingAgent::single_agent(),
                self.correlation.clone(),
            ),
            ToolOutcome::Failure { error } => AuraStreamEvent::tool_complete_failure(
                tool_call_id,
                tool_name,
                duration_ms,
                error.as_str(),
                EmittingAgent::single_agent(),
                self.correlation.clone(),
            ),
            _ => AuraStreamEvent::tool_complete_failure(
                tool_call_id,
                tool_name,
                duration_ms,
                "",
                EmittingAgent::single_agent(),
                self.correlation.clone(),
            ),
        };
        self.send(event, handler);
    }

    /// Ends the reply with the run's ending.
    ///
    /// It adds, in order:
    ///
    /// - the final answer, if no text streamed,
    /// - the usage and context readings, which the chat stream also sends
    ///   last.
    ///
    /// A failed run's error stays out of the text. Whoever reads the run
    /// shows it from the ending.
    fn finish(&mut self, ending: RunEnding, handler: &mut impl StreamHandler) {
        if !self.has_streamed_text
            && let Some(completed) = self.completed_text.take()
            && !completed.is_empty()
        {
            self.push_text(&completed, handler);
        }
        for (event_name, data) in std::mem::take(&mut self.closing_readings) {
            handler.on_raw_event(event_name, &data);
            self.aura_events.dispatch(event_name, &data, handler);
        }
        self.ending = Some(ending);
    }

    fn push_text(&mut self, content: &str, handler: &mut impl StreamHandler) {
        let content = if std::mem::take(&mut self.needs_separator) {
            format!("\n\n{content}")
        } else {
            content.to_owned()
        };
        handler.on_token(&content);
        self.text.push_str(&content);
        self.has_streamed_text = true;
    }

    fn was_requested(&self, tool_call_id: &str) -> bool {
        self.requested_tool_names.contains_key(tool_call_id)
    }

    fn event_context(&self) -> EventContext {
        EventContext::new(EmittingAgent::single_agent(), self.correlation.clone())
    }

    fn send(&mut self, event: AuraStreamEvent, handler: &mut impl StreamHandler) {
        if let Some((event_name, data)) = named_data(event.event_name(), &event) {
            handler.on_raw_event(event_name, &data);
            self.aura_events.dispatch(event_name, &data, handler);
        }
    }

    fn send_orchestration(
        &mut self,
        event: OrchestrationStreamEvent,
        handler: &mut impl StreamHandler,
    ) {
        if let Some((event_name, data)) = named_data(event.event_name(), &event) {
            handler.on_raw_event(event_name, &data);
            self.aura_events.dispatch(event_name, &data, handler);
        }
    }

    fn hold_for_closing(&mut self, event: AuraStreamEvent) {
        if let Some(reading) = named_data(event.event_name(), &event) {
            self.closing_readings.push(reading);
        }
    }
}

fn named_data(event_name: &'static str, event: &impl Serialize) -> Option<(&'static str, String)> {
    match serde_json::to_string(event) {
        Ok(data) => Some((event_name, data)),
        Err(error) => {
            tracing::debug!(%error, event_name, "an aura event could not be written as JSON");
            None
        }
    }
}

/// Whether a tool or task succeeded, and its result or its error.
fn outcome_text(outcome: &ToolOutcome) -> (bool, &str) {
    match outcome {
        ToolOutcome::Success { result, .. } => (true, result),
        ToolOutcome::Failure { error } => (false, error),
        _ => (false, ""),
    }
}

fn non_empty(text: &str) -> Option<String> {
    (!text.is_empty()).then(|| text.to_owned())
}

/// The agent with only its id set, as the server names a reading's agent.
fn agent_by_id(agent: &EmittingAgent) -> EmittingAgent {
    EmittingAgent {
        agent_id: agent.agent_id.clone(),
        agent_name: None,
        parent_agent_id: None,
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;
    use std::time::Duration;

    use aura_events::agent::ResultFormat;
    use aura_events::run::{CancelCause, LifecycleEvent};
    use aura_events::{
        SequenceNumber, SessionEventId, SessionId, Timestamp, TokenUsage, ToolCallId, ToolName,
    };

    use super::*;

    const RUN: &str = "0191e8c0-1111-7000-8000-000000000001";
    const OTHER_RUN: &str = "0191e8c0-1111-7000-8000-000000000002";

    /// What the handler was called with, in order.
    #[derive(Default)]
    struct Calls {
        tokens: Vec<String>,
        tools_requested: Vec<(String, String)>,
        tools_completed: Vec<(String, String, Option<String>)>,
        usages: Vec<(u64, u64)>,
        context_usages: Vec<u64>,
        orchestrator_events: Vec<(String, serde_json::Value)>,
        raw_event_names: Vec<String>,
        lifecycle_types: Vec<String>,
    }

    impl StreamHandler for Calls {
        fn on_token(&mut self, token: &str) {
            self.tokens.push(token.to_owned());
        }
        fn on_tool_requested(
            &mut self,
            tool_id: &str,
            tool_name: &str,
            _arguments: &BTreeMap<String, serde_json::Value>,
        ) {
            self.tools_requested
                .push((tool_id.to_owned(), tool_name.to_owned()));
        }
        fn on_tool_complete(
            &mut self,
            tool_id: &str,
            tool_name: &str,
            _duration: Duration,
            result: Option<&str>,
        ) {
            self.tools_completed.push((
                tool_id.to_owned(),
                tool_name.to_owned(),
                result.map(str::to_owned),
            ));
        }
        fn on_usage(&mut self, prompt_tokens: u64, completion_tokens: u64, _: Option<(u64, u64)>) {
            self.usages.push((prompt_tokens, completion_tokens));
        }
        fn on_context_usage(&mut self, context_tokens: u64, _: u64, _: Option<u64>, _: &str) {
            self.context_usages.push(context_tokens);
        }
        fn on_raw_event(&mut self, event_name: &str, _data: &str) {
            self.raw_event_names.push(event_name.to_owned());
        }
        fn on_orchestrator_event(&mut self, event_name: &str, value: &serde_json::Value) {
            self.orchestrator_events
                .push((event_name.to_owned(), value.clone()));
        }
        fn on_lifecycle_event(&mut self, event: &SessionEvent) {
            let SessionEventPayload::Lifecycle(lifecycle) = &event.payload else {
                panic!("a lifecycle event");
            };
            let value = serde_json::to_value(lifecycle).expect("a lifecycle event serializes");
            self.lifecycle_types
                .push(value["type"].as_str().unwrap_or_default().to_owned());
        }
    }

    fn run_id(text: &str) -> RunId {
        text.parse().expect("a run id")
    }

    fn envelope(run: &str, seq: u64, payload: SessionEventPayload) -> SessionEvent {
        SessionEvent {
            session_id: SessionId::new("cs_1:solo:0").expect("a session id"),
            run_id: Some(run_id(run)),
            id: "0191e8c0-2222-7000-8000-000000000001"
                .parse::<SessionEventId>()
                .expect("an event id"),
            seq: SequenceNumber::try_from(seq).expect("a sequence number"),
            at: Timestamp::from_unix_millis(1_765_195_200_000),
            payload,
        }
    }

    fn agent(agent: EmittingAgent, payload: AgentEventPayload) -> SessionEventPayload {
        SessionEventPayload::Agent(AgentEvent::new(agent, payload))
    }

    fn single(payload: AgentEventPayload) -> SessionEventPayload {
        agent(EmittingAgent::single_agent(), payload)
    }

    fn usage(prompt: u64, completion: u64) -> TokenUsage {
        TokenUsage {
            prompt_tokens: TokenCount::new(prompt),
            completion_tokens: TokenCount::new(completion),
            total_tokens: TokenCount::new(prompt + completion),
        }
    }

    fn text(content: &str) -> SessionEventPayload {
        single(AgentEventPayload::TextDelta {
            content: content.to_owned(),
        })
    }

    fn tool_requested(id: &str, name: &str) -> SessionEventPayload {
        single(AgentEventPayload::ToolRequested {
            tool_call_id: ToolCallId::new(id),
            tool_name: ToolName::new(name),
            arguments: serde_json::json!({ "path": "a.txt" }),
            unparsed_arguments: None,
        })
    }

    fn tool_complete(id: &str, name: &str, result: &str) -> SessionEventPayload {
        single(AgentEventPayload::ToolComplete {
            tool_call_id: ToolCallId::new(id),
            tool_name: ToolName::new(name),
            duration_ms: 12,
            outcome: ToolOutcome::Success {
                result: result.to_owned(),
                format: ResultFormat::Text,
            },
            task_id: None,
        })
    }

    fn finished() -> SessionEventPayload {
        SessionEventPayload::Lifecycle(LifecycleEvent::Finished { usage: usage(0, 0) })
    }

    /// Applies the payloads, numbered from 1, as events of the run.
    fn reply_from(payloads: Vec<SessionEventPayload>) -> (RunReply, Calls) {
        let mut reply = RunReply::new(run_id(RUN));
        let mut calls = Calls::default();
        for (seq, payload) in (1..).zip(payloads) {
            reply.apply(&envelope(RUN, seq, payload), &mut calls);
        }
        (reply, calls)
    }

    #[test]
    fn text_after_a_tool_result_starts_a_new_paragraph() {
        let (reply, calls) = reply_from(vec![
            text("Looking."),
            tool_requested("call_1", "read"),
            tool_complete("call_1", "read", "contents"),
            text("Done."),
            finished(),
        ]);

        assert_eq!(calls.tokens, ["Looking.", "\n\nDone."]);
        assert_eq!(
            calls.tools_requested,
            [("call_1".to_owned(), "read".to_owned())]
        );
        assert_eq!(
            calls.tools_completed,
            [(
                "call_1".to_owned(),
                "read".to_owned(),
                Some("contents".to_owned())
            )]
        );
        assert_eq!(calls.lifecycle_types, ["finished"]);
        assert!(reply.ending().is_some());
        let StreamResult::TextResponse(text) = reply.into_turn_result().expect("a finished run")
        else {
            panic!("a text response");
        };
        assert_eq!(text, "Looking.\n\nDone.");
    }

    #[test]
    fn a_client_tool_call_comes_back_for_the_client_to_run() {
        let marker = format!("{PASSTHROUGH_MARKER} client tool");
        let (reply, calls) = reply_from(vec![
            tool_requested("call_1", "Shell"),
            tool_complete("call_1", "Shell", &marker),
            finished(),
        ]);

        assert!(calls.tools_completed.is_empty());
        let StreamResult::ToolCalls { tool_calls, .. } =
            reply.into_turn_result().expect("a finished run")
        else {
            panic!("tool calls");
        };
        assert_eq!(tool_calls.len(), 1);
        assert_eq!(tool_calls[0].name, "Shell");
        assert_eq!(tool_calls[0].arguments, r#"{"path":"a.txt"}"#);
    }

    #[test]
    fn a_call_the_run_never_asked_for_is_not_shown() {
        let (_, calls) = reply_from(vec![
            tool_complete("scratch_1", "read_artifact", "notes"),
            finished(),
        ]);
        assert!(calls.tools_completed.is_empty());
    }

    #[test]
    fn a_run_that_streamed_no_text_answers_with_its_completed_text() {
        let (reply, calls) = reply_from(vec![
            single(AgentEventPayload::Completed {
                content: "The answer".to_owned(),
                usage: usage(10, 2),
            }),
            finished(),
        ]);
        assert_eq!(calls.tokens, ["The answer"]);
        let StreamResult::TextResponse(text) = reply.into_turn_result().expect("a finished run")
        else {
            panic!("a text response");
        };
        assert_eq!(text, "The answer");
    }

    fn failed(error: &str) -> SessionEventPayload {
        SessionEventPayload::Lifecycle(LifecycleEvent::Failed {
            error: error.to_owned(),
            usage: usage(0, 0),
        })
    }

    #[test]
    fn a_failed_run_keeps_its_error_out_of_the_text_and_fails_the_turn() {
        let (reply, calls) = reply_from(vec![text("Partial"), failed("provider timed out")]);

        assert_eq!(calls.tokens, ["Partial"]);
        assert_eq!(reply.text(), "Partial");
        assert!(matches!(
            reply.ending(),
            Some(RunEnding::Failed { error }) if error == "provider timed out"
        ));
        let failure = reply
            .into_turn_result()
            .expect_err("a failed run is the turn's error");
        assert_eq!(
            failure.cause,
            TurnFailureCause::RunFailed {
                error: "provider timed out".to_owned()
            }
        );
        assert_eq!(failure.partial_answer, "Partial");
        assert_eq!(
            failure.answer_for_history(),
            "Partial\n\n[Error: provider timed out]"
        );
    }

    #[test]
    fn a_run_the_server_cancelled_fails_the_turn_with_its_cause() {
        let (reply, _) = reply_from(vec![
            text("Partial"),
            SessionEventPayload::Lifecycle(LifecycleEvent::Cancelled {
                cause: CancelCause::Shutdown,
                reason: Some("draining".to_owned()),
                usage: usage(0, 0),
            }),
        ]);
        let failure = reply
            .into_turn_result()
            .expect_err("a cancelled run is the turn's error");
        assert_eq!(
            failure.cause,
            TurnFailureCause::RunCancelled {
                cause: CancelCause::Shutdown,
                reason: Some("draining".to_owned())
            }
        );
        assert_eq!(
            failure.cause.error_message(),
            "the run was cancelled (shutdown): draining"
        );
        assert_eq!(failure.partial_answer, "Partial");
        assert_eq!(
            failure.answer_for_history(),
            "Partial\n\n[Cancelled before the answer was finished]"
        );
    }

    #[test]
    fn the_history_marks_an_answer_whose_ending_was_not_read() {
        let answer = |partial: &str, cause| {
            TurnFailure {
                cause,
                partial_answer: partial.to_owned(),
            }
            .answer_for_history()
        };
        assert_eq!(
            answer("Partial", TurnFailureCause::StreamEndedBeforeRun),
            "Partial\n\n[This answer may be incomplete: the session's stream ended before the run did]"
        );
        assert_eq!(
            answer("  ", TurnFailureCause::RunEndingLost),
            "[No answer was read: the session's stream lost the run's ending]"
        );
    }

    #[test]
    fn the_history_marks_an_answer_the_run_did_not_finish() {
        let cancelled = |events: Vec<SessionEventPayload>| {
            let mut events = events;
            events.push(SessionEventPayload::Lifecycle(LifecycleEvent::Cancelled {
                cause: CancelCause::External,
                reason: None,
                usage: usage(0, 0),
            }));
            reply_from(events).0.answer_for_history()
        };
        assert_eq!(
            cancelled(vec![text("Partial")]),
            "Partial\n\n[Cancelled before the answer was finished]"
        );
        assert_eq!(cancelled(vec![]), "[Cancelled before any answer]");

        let (failed_partway, _) = reply_from(vec![text("Partial"), failed("provider timed out")]);
        assert_eq!(
            failed_partway.answer_for_history(),
            "Partial\n\n[Error: provider timed out]"
        );
        let (failed_at_once, _) = reply_from(vec![failed("no such agent")]);
        assert_eq!(
            failed_at_once.answer_for_history(),
            "[Error: no such agent]"
        );

        let (finished_run, _) = reply_from(vec![text("Done"), finished()]);
        assert_eq!(finished_run.answer_for_history(), "Done");

        let (ending_missing, _) = reply_from(vec![text("Partial")]);
        assert_eq!(
            ending_missing.answer_for_history(),
            "Partial\n\n[The end of this answer is missing on the server]"
        );
    }

    #[test]
    fn the_billed_usage_and_context_reading_come_last() {
        let (_, calls) = reply_from(vec![
            single(AgentEventPayload::Usage {
                usage: usage(100, 20),
                cache_read_input_tokens: None,
                cache_creation_input_tokens: None,
            }),
            single(AgentEventPayload::ContextUsage {
                context_tokens: TokenCount::new(90),
                response_tokens: TokenCount::new(20),
                context_window: None,
            }),
            text("Hi"),
            SessionEventPayload::Lifecycle(LifecycleEvent::Cancelled {
                cause: CancelCause::External,
                reason: Some("enough".to_owned()),
                usage: usage(100, 20),
            }),
        ]);
        assert_eq!(calls.usages, [(100, 20)]);
        assert_eq!(calls.context_usages, [90]);
        assert_eq!(
            calls.raw_event_names,
            [
                aura_events::event_names::USAGE,
                aura_events::event_names::CONTEXT_USAGE
            ]
        );
    }

    #[test]
    fn an_orchestrated_task_reaches_the_orchestrator_callback() {
        let worker = EmittingAgent::orchestrated("log_worker");
        let (_, calls) = reply_from(vec![agent(
            worker,
            AgentEventPayload::TaskStarted {
                task_id: 0,
                description: "Search the logs".to_owned(),
                orchestrator_id: "coordinator".to_owned(),
            },
        )]);
        let [(event_name, value)] = calls.orchestrator_events.as_slice() else {
            panic!("one orchestrator event: {:?}", calls.orchestrator_events);
        };
        assert_eq!(event_name, "aura.orchestrator.task_started");
        assert_eq!(value["worker_id"], "log_worker");
        assert_eq!(value["description"], "Search the logs");
    }

    #[test]
    fn another_runs_events_change_nothing() {
        let mut reply = RunReply::new(run_id(RUN));
        let mut calls = Calls::default();
        reply.apply(&envelope(OTHER_RUN, 1, text("not mine")), &mut calls);
        reply.apply(&envelope(OTHER_RUN, 2, finished()), &mut calls);
        assert!(calls.tokens.is_empty());
        assert!(reply.ending().is_none());
    }
}
