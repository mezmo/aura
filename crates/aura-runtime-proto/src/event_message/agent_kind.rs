//! Agent events as the contract's `AgentEvent` kinds.

use crate::aura::runtime::v1 as pb;
use aura_events::agent::{AgentEventPayload, ResultFormat, ToolOutcome};
use aura_events::orchestration::{IterationTimings, RoutingMode};
use aura_events::{
    AgentScopeWire, ApprovalOriginWire, ApprovalOutcomeWire, CancelReasonWire, McpServerStatus,
    ProgressToken, WorkerPhase,
};
use buffa::MessageField;
use pb::__buffa::oneof::{
    agent_event, approval_origin, approval_outcome, approval_scope, progress_token,
};

use super::{KindNotWritten, count, json_object, usage};

/// The wire type name and the contract's message of an agent event.
pub(super) fn agent_kind(
    payload: &AgentEventPayload,
) -> Result<(&'static str, agent_event::Kind), KindNotWritten> {
    use agent_event::Kind;
    let written = match payload {
        AgentEventPayload::SessionInfo {
            model,
            model_context_limit,
        } => (
            "session_info",
            Kind::from(pb::SessionInfo {
                model: model.clone(),
                model_context_limit: model_context_limit.map(u64::from),
                ..Default::default()
            }),
        ),
        AgentEventPayload::McpStatus { servers } => (
            "mcp_status",
            Kind::from(pb::McpStatus {
                servers: servers.iter().map(mcp_server_status).collect(),
                ..Default::default()
            }),
        ),
        AgentEventPayload::SkillsRehydrated { skills } => (
            "skills_rehydrated",
            Kind::from(pb::SkillsRehydrated {
                skills: skills.clone(),
                ..Default::default()
            }),
        ),
        AgentEventPayload::TextDelta { content } => (
            "text_delta",
            Kind::from(pb::TextDelta {
                content: content.clone(),
                ..Default::default()
            }),
        ),
        AgentEventPayload::Reasoning { content, task_id } => (
            "reasoning",
            Kind::from(pb::Reasoning {
                content: content.clone(),
                task_id: task_id.map(count),
                ..Default::default()
            }),
        ),
        AgentEventPayload::ToolRequested {
            tool_call_id,
            tool_name,
            arguments,
            unparsed_arguments,
        } => (
            "tool_requested",
            Kind::from(pb::ToolRequested {
                tool_call_id: tool_call_id.to_string(),
                tool_name: tool_name.to_string(),
                arguments: MessageField::some(json_object(arguments)?),
                unparsed_arguments: unparsed_arguments.clone(),
                ..Default::default()
            }),
        ),
        AgentEventPayload::ToolStart {
            tool_call_id,
            tool_name,
            progress_token,
            arguments,
            task_id,
        } => (
            "tool_start",
            Kind::from(pb::ToolStart {
                tool_call_id: tool_call_id.to_string(),
                tool_name: tool_name.to_string(),
                progress_token: progress_token
                    .as_ref()
                    .map(progress_token_message)
                    .transpose()?
                    .into(),
                arguments: arguments.as_ref().map(json_object).transpose()?.into(),
                task_id: task_id.map(count),
                ..Default::default()
            }),
        ),
        AgentEventPayload::ToolComplete {
            tool_call_id,
            tool_name,
            duration_ms,
            outcome,
            task_id,
        } => {
            let outcome = OutcomeFields::from_outcome(outcome)?;
            (
                "tool_complete",
                Kind::from(pb::ToolComplete {
                    tool_call_id: tool_call_id.to_string(),
                    tool_name: tool_name.to_string(),
                    duration_ms: *duration_ms,
                    outcome: outcome.word.to_owned(),
                    result: outcome.result,
                    format: outcome.format,
                    task_id: task_id.map(count),
                    error: outcome.error,
                    ..Default::default()
                }),
            )
        }
        AgentEventPayload::ToolProgress {
            progress_token,
            progress,
            message,
        } => (
            "tool_progress",
            Kind::from(pb::ToolProgress {
                progress_token: MessageField::some(progress_token_message(progress_token)?),
                current: progress.current,
                total: progress.total,
                message: message.clone(),
                ..Default::default()
            }),
        ),
        AgentEventPayload::WorkerPhase { phase, task_id } => (
            "worker_phase",
            Kind::from(pb::WorkerPhase {
                phase: worker_phase(phase)?.into(),
                task_id: task_id.map(count),
                ..Default::default()
            }),
        ),
        AgentEventPayload::ToolUsage {
            tool_call_ids,
            usage: tokens,
        } => (
            "tool_usage",
            Kind::from(pb::ToolUsage {
                tool_call_ids: tool_call_ids.iter().map(ToString::to_string).collect(),
                usage: usage(tokens),
                ..Default::default()
            }),
        ),
        AgentEventPayload::Usage {
            usage: tokens,
            cache_read_input_tokens,
            cache_creation_input_tokens,
        } => (
            "usage",
            Kind::from(pb::UsageReading {
                usage: usage(tokens),
                cache_read_input_tokens: cache_read_input_tokens.map(u64::from),
                cache_creation_input_tokens: cache_creation_input_tokens.map(u64::from),
                ..Default::default()
            }),
        ),
        AgentEventPayload::UsageRecorded { usage: tokens } => (
            "usage_recorded",
            Kind::from(pb::UsageRecorded {
                usage: usage(tokens),
                ..Default::default()
            }),
        ),
        AgentEventPayload::Completed {
            content,
            usage: tokens,
        } => (
            "completed",
            Kind::from(pb::Completed {
                content: content.clone(),
                usage: usage(tokens),
                ..Default::default()
            }),
        ),
        AgentEventPayload::ContextUsage {
            context_tokens,
            response_tokens,
            context_window,
        } => (
            "context_usage",
            Kind::from(pb::ContextUsage {
                context_tokens: context_tokens.get(),
                response_tokens: response_tokens.get(),
                context_window: context_window.map(u64::from),
                ..Default::default()
            }),
        ),
        AgentEventPayload::ScratchpadUsage {
            tokens_intercepted,
            tokens_extracted,
        } => (
            "scratchpad_usage",
            Kind::from(pb::ScratchpadUsage {
                tokens_intercepted: tokens_intercepted.get(),
                tokens_extracted: tokens_extracted.get(),
                ..Default::default()
            }),
        ),
        AgentEventPayload::ApprovalRequested(requested) => (
            "approval_requested",
            Kind::from(pb::ApprovalRequested {
                decision_id: requested.decision_id.clone(),
                tool_name: requested.tool_name.clone(),
                tool_namespace: requested.tool_namespace.clone(),
                origin: MessageField::some(approval_origin(&requested.origin)?),
                scope: MessageField::some(approval_scope(&requested.scope)?),
                ..Default::default()
            }),
        ),
        AgentEventPayload::ApprovalPending(pending) => (
            "approval_pending",
            Kind::from(pb::ApprovalPending {
                decision_id: pending.decision_id.clone(),
                tool_name: pending.tool_name.clone(),
                tool_namespace: pending.tool_namespace.clone(),
                arguments: MessageField::some(json_object(&pending.arguments)?),
                origin: MessageField::some(approval_origin(&pending.origin)?),
                scope: MessageField::some(approval_scope(&pending.scope)?),
                expires_at: pending.expires_at.clone(),
                ..Default::default()
            }),
        ),
        AgentEventPayload::ApprovalCompleted(completed) => (
            "approval_completed",
            Kind::from(pb::ApprovalCompleted {
                decision_id: completed.decision_id.clone(),
                outcome: MessageField::some(approval_outcome(&completed.outcome)?),
                duration_ms: completed.duration_ms,
                scope: MessageField::some(approval_scope(&completed.scope)?),
                ..Default::default()
            }),
        ),
        AgentEventPayload::PlanCreated {
            goal,
            tasks,
            routing_mode,
            routing_rationale,
            planning_response,
        } => (
            "plan_created",
            Kind::from(pb::PlanCreated {
                goal: goal.clone(),
                tasks: tasks.clone(),
                routing_mode: routing_mode_word(routing_mode)?.to_owned(),
                routing_rationale: routing_rationale.clone(),
                planning_response: planning_response.clone(),
                ..Default::default()
            }),
        ),
        AgentEventPayload::DirectAnswer {
            response,
            routing_rationale,
        } => (
            "direct_answer",
            Kind::from(pb::DirectAnswer {
                response: response.clone(),
                routing_rationale: routing_rationale.clone(),
                ..Default::default()
            }),
        ),
        AgentEventPayload::ClarificationNeeded {
            question,
            options,
            routing_rationale,
        } => (
            "clarification_needed",
            Kind::from(pb::ClarificationNeeded {
                question: question.clone(),
                options: options
                    .as_ref()
                    .map(|options| pb::ClarificationOptions {
                        options: options.clone(),
                        ..Default::default()
                    })
                    .into(),
                routing_rationale: routing_rationale.clone(),
                ..Default::default()
            }),
        ),
        AgentEventPayload::TaskStarted {
            task_id,
            description,
            orchestrator_id,
        } => (
            "task_started",
            Kind::from(pb::TaskStarted {
                task_id: count(*task_id),
                description: description.clone(),
                orchestrator_id: orchestrator_id.clone(),
                ..Default::default()
            }),
        ),
        AgentEventPayload::TaskCompleted {
            task_id,
            duration_ms,
            orchestrator_id,
            outcome,
        } => {
            let outcome = OutcomeFields::from_outcome(outcome)?;
            (
                "task_completed",
                Kind::from(pb::TaskCompleted {
                    task_id: count(*task_id),
                    duration_ms: *duration_ms,
                    orchestrator_id: orchestrator_id.clone(),
                    outcome: outcome.word.to_owned(),
                    result: outcome.result,
                    error: outcome.error,
                    format: outcome.format,
                    ..Default::default()
                }),
            )
        }
        AgentEventPayload::TaskBlocked {
            task_id,
            tool_call_id,
            decision_id,
            tool_name,
            orchestrator_id,
        } => (
            "task_blocked",
            Kind::from(pb::TaskBlocked {
                task_id: count(*task_id),
                tool_call_id: tool_call_id.to_string(),
                decision_id: decision_id.clone(),
                tool_name: tool_name.to_string(),
                orchestrator_id: orchestrator_id.clone(),
                ..Default::default()
            }),
        ),
        AgentEventPayload::RunParked {
            run_id,
            decision_ids,
            expires_at,
            iteration,
        } => (
            "run_parked",
            Kind::from(pb::RunParked {
                run_id: run_id.clone(),
                decision_ids: decision_ids.clone(),
                expires_at: expires_at.clone(),
                iteration: count(*iteration),
                ..Default::default()
            }),
        ),
        AgentEventPayload::IterationComplete {
            iteration,
            will_replan,
            reasoning,
            gaps,
            timings,
        } => (
            "iteration_complete",
            Kind::from(pb::IterationComplete {
                iteration: count(*iteration),
                will_replan: *will_replan,
                reasoning: reasoning.clone(),
                gaps: gaps.clone(),
                timings: MessageField::some(iteration_timings(timings)),
                ..Default::default()
            }),
        ),
        AgentEventPayload::ReplanStarted { iteration, trigger } => (
            "replan_started",
            Kind::from(pb::ReplanStarted {
                iteration: count(*iteration),
                trigger: trigger.clone(),
                ..Default::default()
            }),
        ),
        AgentEventPayload::Synthesizing { iteration } => (
            "synthesizing",
            Kind::from(pb::Synthesizing {
                iteration: count(*iteration),
                ..Default::default()
            }),
        ),
        AgentEventPayload::Unknown => return Err(KindNotWritten::Unreadable),
        // `AgentEventPayload` is non-exhaustive: a kind added later is
        // unknown here.
        _ => return Err(KindNotWritten::Unreadable),
    };
    Ok(written)
}

/// The fields a tool's or a task's outcome fills.
struct OutcomeFields {
    word: &'static str,
    result: Option<String>,
    format: Option<String>,
    error: Option<String>,
}

impl OutcomeFields {
    /// A success gives its result, and its format only when it is not text,
    /// as the HTTP stream leaves text out. A failure gives its error.
    fn from_outcome(outcome: &ToolOutcome) -> Result<Self, KindNotWritten> {
        match outcome {
            ToolOutcome::Success { result, format } => Ok(Self {
                word: "success",
                result: Some(result.clone()),
                format: match format {
                    ResultFormat::Text => None,
                    ResultFormat::Json => Some("json".to_owned()),
                    ResultFormat::Unknown => return Err(KindNotWritten::Unreadable),
                },
                error: None,
            }),
            ToolOutcome::Failure { error } => Ok(Self {
                word: "failure",
                result: None,
                format: None,
                error: Some(error.clone()),
            }),
            ToolOutcome::Unknown => Err(KindNotWritten::Unreadable),
        }
    }
}

fn mcp_server_status(server: &McpServerStatus) -> pb::McpServerStatus {
    pb::McpServerStatus {
        server_name: server.server_name.clone(),
        transport: server.transport.clone(),
        status: server.status.clone(),
        tools_count: count(server.tools_count),
        reason: server.reason.clone(),
        ..Default::default()
    }
}

/// An MCP progress token, a number or text, as its JSON shows it.
fn progress_token_message(token: &ProgressToken) -> Result<pb::ProgressToken, KindNotWritten> {
    let value = match serde_json::to_value(token) {
        Ok(serde_json::Value::Number(number)) => {
            progress_token::Value::Number(number.as_i64().ok_or(KindNotWritten::NotRepresentable)?)
        }
        Ok(serde_json::Value::String(text)) => progress_token::Value::Text(text),
        Ok(_) | Err(_) => return Err(KindNotWritten::NotRepresentable),
    };
    Ok(pb::ProgressToken {
        value: Some(value),
        ..Default::default()
    })
}

fn worker_phase(phase: &WorkerPhase) -> Result<pb::worker_phase::Phase, KindNotWritten> {
    match phase {
        WorkerPhase::Planning => Ok(pb::worker_phase::Phase::PHASE_PLANNING),
        WorkerPhase::Executing => Ok(pb::worker_phase::Phase::PHASE_EXECUTING),
        WorkerPhase::Analyzing => Ok(pb::worker_phase::Phase::PHASE_ANALYZING),
        WorkerPhase::Unknown => Err(KindNotWritten::Unreadable),
    }
}

fn routing_mode_word(mode: &RoutingMode) -> Result<&'static str, KindNotWritten> {
    match mode {
        RoutingMode::DirectAnswer => Ok("direct_answer"),
        RoutingMode::Routed => Ok("routed"),
        RoutingMode::Orchestrated => Ok("orchestrated"),
        RoutingMode::Unknown => Err(KindNotWritten::Unreadable),
    }
}

fn iteration_timings(timings: &IterationTimings) -> pb::IterationTimings {
    pb::IterationTimings {
        planning_ms: timings.planning_ms,
        execution_ms: timings.execution_ms,
        task_compute_ms: timings.task_compute_ms,
        tool_ms: timings.tool_ms,
        ..Default::default()
    }
}

fn approval_origin(origin: &ApprovalOriginWire) -> Result<pb::ApprovalOrigin, KindNotWritten> {
    let kind = match origin {
        ApprovalOriginWire::ConfigGate {
            matched_pattern,
            agent_name,
        } => approval_origin::Kind::from(pb::ConfigGateOrigin {
            matched_pattern: matched_pattern.clone(),
            agent_name: agent_name.clone(),
            ..Default::default()
        }),
        ApprovalOriginWire::AgentRequested { reason, agent_name } => {
            approval_origin::Kind::from(pb::AgentRequestOrigin {
                reason: reason.clone(),
                agent_name: agent_name.clone(),
                ..Default::default()
            })
        }
        ApprovalOriginWire::Unknown => return Err(KindNotWritten::Unreadable),
    };
    Ok(pb::ApprovalOrigin {
        kind: Some(kind),
        ..Default::default()
    })
}

fn approval_scope(scope: &AgentScopeWire) -> Result<pb::ApprovalScope, KindNotWritten> {
    let kind = match scope {
        AgentScopeWire::Single { session_id } => approval_scope::Kind::from(pb::SingleAgentScope {
            session_id: session_id.clone(),
            ..Default::default()
        }),
        AgentScopeWire::Worker {
            run_id,
            task_id,
            worker,
            session_id,
        } => approval_scope::Kind::from(pb::WorkerScope {
            run_id: run_id.clone(),
            task_id: count(*task_id),
            worker: worker.clone(),
            session_id: session_id.clone(),
            ..Default::default()
        }),
        AgentScopeWire::Coordinator { run_id } => {
            approval_scope::Kind::from(pb::CoordinatorScope {
                run_id: run_id.clone(),
                ..Default::default()
            })
        }
        AgentScopeWire::Unknown => return Err(KindNotWritten::Unreadable),
    };
    Ok(pb::ApprovalScope {
        kind: Some(kind),
        ..Default::default()
    })
}

fn approval_outcome(outcome: &ApprovalOutcomeWire) -> Result<pb::ApprovalOutcome, KindNotWritten> {
    let kind = match outcome {
        ApprovalOutcomeWire::Approved => {
            approval_outcome::Kind::from(pb::ApprovalApproved::default())
        }
        ApprovalOutcomeWire::Denied { reason } => {
            approval_outcome::Kind::from(pb::ApprovalDenied {
                reason: reason.clone(),
                ..Default::default()
            })
        }
        ApprovalOutcomeWire::TimedOut { waited_ms } => {
            approval_outcome::Kind::from(pb::ApprovalTimedOut {
                waited_ms: *waited_ms,
                ..Default::default()
            })
        }
        ApprovalOutcomeWire::Cancelled { reason } => {
            let reason = match reason {
                CancelReasonWire::ClientDisconnected => {
                    pb::approval_cancelled::Reason::REASON_CLIENT_DISCONNECTED
                }
                CancelReasonWire::Shutdown => pb::approval_cancelled::Reason::REASON_SHUTDOWN,
                CancelReasonWire::SenderDropped => {
                    pb::approval_cancelled::Reason::REASON_SENDER_DROPPED
                }
                CancelReasonWire::Unknown => return Err(KindNotWritten::Unreadable),
            };
            approval_outcome::Kind::from(pb::ApprovalCancelled {
                reason: reason.into(),
                ..Default::default()
            })
        }
        ApprovalOutcomeWire::Errored { message } => {
            approval_outcome::Kind::from(pb::ApprovalErrored {
                message: message.clone(),
                ..Default::default()
            })
        }
        ApprovalOutcomeWire::Unknown => return Err(KindNotWritten::Unreadable),
    };
    Ok(pb::ApprovalOutcome {
        kind: Some(kind),
        ..Default::default()
    })
}
