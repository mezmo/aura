//! The agent-produced event vocabulary.
//!
//! [`AgentEvent`] is what a running agent emits. Observers — an SSE producer, an
//! A2A status bridge, an OTel exporter — consume this stream and project it into
//! whatever shape they serve. Contrast [`crate::AuraStreamEvent`], which is the
//! HTTP *wire* form of one such projection.
//!
//! Two properties distinguish this schema from the wire schema:
//!
//! - **Internally tagged.** [`crate::AuraStreamEvent`] is `#[serde(untagged)]`,
//!   so its variant order is load-bearing during deserialization. This enum
//!   carries a `type` discriminator instead, making variant order irrelevant.
//! - **No correlation context.** The wire events flatten a
//!   [`CorrelationContext`](crate::CorrelationContext) (session id, trace id)
//!   into every payload. That is ambient request state, not something an agent
//!   knows, so it is applied by the observer rather than carried here.
//!
//! A `type` this version does not know reads as
//! [`AgentEventPayload::Unknown`], which cannot be written back; the session
//! envelope ([`crate::run`]) states the rule and why.

use serde::{Deserialize, Serialize};

use crate::orchestration::{IterationTimings, RoutingMode};
use crate::{
    ApprovalCompleted, ApprovalPending, ApprovalRequested, EmittingAgent, McpServerStatus,
    Progress, ProgressToken, TokenCount, TokenUsage, ToolCallId, ToolName, WorkerPhase,
};

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct AgentEvent {
    pub agent: EmittingAgent,
    pub payload: AgentEventPayload,
}

impl AgentEvent {
    pub fn new(agent: EmittingAgent, payload: AgentEventPayload) -> Self {
        Self { agent, payload }
    }

    /// Attributes the payload to `agent_id: "main"`.
    pub fn single_agent(payload: AgentEventPayload) -> Self {
        Self::new(EmittingAgent::single_agent(), payload)
    }
}

/// Marker string returned by passthrough tools.
///
/// The streaming layer checks tool results for this value to detect that a
/// client-side tool was called. Chosen to be unlikely to collide with real
/// tool output.
pub const PASSTHROUGH_MARKER: &str = "__AURA_CLIENT_TOOL_PENDING__";

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(tag = "outcome", rename_all = "snake_case")]
pub enum ToolOutcome {
    Success {
        result: String,
        #[serde(default, skip_serializing_if = "ResultFormat::is_text")]
        format: ResultFormat,
    },
    Failure {
        error: String,
    },
    /// A value this version of the crate does not know.
    #[serde(other, skip_serializing)]
    Unknown,
}

/// The format of a tool's result text.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ResultFormat {
    #[default]
    Text,
    Json,
    /// A value this version of the crate does not know.
    #[serde(other, skip_serializing)]
    Unknown,
}

impl ResultFormat {
    pub fn is_text(&self) -> bool {
        matches!(self, Self::Text)
    }
}

/// What an agent has to say about its own execution.
///
/// `#[non_exhaustive]` because the vocabulary grows as producers move onto this
/// schema.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
#[non_exhaustive]
pub enum AgentEventPayload {
    SessionInfo {
        model: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        model_context_limit: Option<TokenCount>,
    },

    McpStatus {
        servers: Vec<McpServerStatus>,
    },

    /// The skill invocations put back into the run's history, one label
    /// each.
    SkillsRehydrated {
        skills: Vec<String>,
    },

    TextDelta {
        content: String,
    },

    Reasoning {
        content: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        task_id: Option<usize>,
    },

    /// The model's decision to call a tool, ahead of any execution.
    ToolRequested {
        tool_call_id: ToolCallId,
        tool_name: ToolName,
        arguments: serde_json::Value,
        /// The provider's argument text that did not parse as JSON.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        unparsed_arguments: Option<String>,
    },

    ToolStart {
        tool_call_id: ToolCallId,
        tool_name: ToolName,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        progress_token: Option<ProgressToken>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        arguments: Option<serde_json::Value>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        task_id: Option<usize>,
    },

    ToolComplete {
        tool_call_id: ToolCallId,
        tool_name: ToolName,
        duration_ms: u64,
        #[serde(flatten)]
        outcome: ToolOutcome,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        task_id: Option<usize>,
    },

    ToolProgress {
        progress_token: ProgressToken,
        progress: Progress,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        message: Option<String>,
    },

    WorkerPhase {
        phase: WorkerPhase,
        /// Plan-relative: unique within its iteration, not across a run.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        task_id: Option<usize>,
    },

    /// One turn's tokens, attributed to the tool calls that turn covered.
    ToolUsage {
        tool_call_ids: Vec<ToolCallId>,
        #[serde(flatten)]
        usage: TokenUsage,
    },

    /// Cumulative across every turn.
    Usage {
        #[serde(flatten)]
        usage: TokenUsage,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        cache_read_input_tokens: Option<TokenCount>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        cache_creation_input_tokens: Option<TokenCount>,
    },

    /// Cumulative provider-billed tokens across the run's turns so far.
    UsageRecorded {
        #[serde(flatten)]
        usage: TokenUsage,
    },

    /// The run's answer, and what the provider billed for producing it.
    Completed {
        content: String,
        #[serde(flatten)]
        usage: TokenUsage,
    },

    /// Context-window occupancy, not billing.
    ContextUsage {
        context_tokens: TokenCount,
        response_tokens: TokenCount,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        context_window: Option<TokenCount>,
    },

    ScratchpadUsage {
        tokens_intercepted: TokenCount,
        tokens_extracted: TokenCount,
    },

    ApprovalRequested(ApprovalRequested),

    ApprovalPending(ApprovalPending),

    ApprovalCompleted(ApprovalCompleted),

    PlanCreated {
        goal: String,
        tasks: Vec<String>,
        routing_mode: RoutingMode,
        routing_rationale: String,
        planning_response: String,
    },

    DirectAnswer {
        response: String,
        routing_rationale: String,
    },

    ClarificationNeeded {
        question: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        options: Option<Vec<String>>,
        routing_rationale: String,
    },

    TaskStarted {
        task_id: usize,
        description: String,
        orchestrator_id: String,
    },

    TaskCompleted {
        task_id: usize,
        duration_ms: u64,
        orchestrator_id: String,
        #[serde(flatten)]
        outcome: ToolOutcome,
        /// The task failed on a provider account out of credit or quota.
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        quota_exhausted: bool,
    },

    /// A worker's gated call is waiting on an approval the run will not block
    /// for; one per parked call.
    TaskBlocked {
        task_id: usize,
        tool_call_id: ToolCallId,
        decision_id: String,
        tool_name: ToolName,
        orchestrator_id: String,
    },

    /// The run stopped to await its parked approvals. Terminal.
    RunParked {
        run_id: String,
        decision_ids: Vec<String>,
        expires_at: String,
        iteration: usize,
    },

    IterationComplete {
        iteration: usize,
        will_replan: bool,
        reasoning: String,
        gaps: Vec<String>,
        timings: IterationTimings,
    },

    ReplanStarted {
        iteration: usize,
        /// `"coordinator"` or `"failure"`.
        trigger: String,
    },

    Synthesizing {
        iteration: usize,
    },

    /// A value this version of the crate does not know.
    #[serde(other, skip_serializing)]
    Unknown,
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn task_completed_omits_a_false_quota_flag_and_reads_it_as_false_when_absent() {
        let payload = AgentEventPayload::TaskCompleted {
            task_id: 0,
            duration_ms: 1,
            orchestrator_id: "coordinator".into(),
            outcome: ToolOutcome::Failure {
                error: "boom".into(),
            },
            quota_exhausted: false,
        };
        let json = serde_json::to_string(&payload).unwrap();
        assert!(!json.contains("quota_exhausted"), "{json}");
        let read: AgentEventPayload = serde_json::from_str(&json).unwrap();
        assert!(matches!(
            read,
            AgentEventPayload::TaskCompleted {
                quota_exhausted: false,
                ..
            }
        ));
    }

    fn roundtrip(payload: AgentEventPayload) -> AgentEventPayload {
        let json = serde_json::to_string(&payload).expect("payload should serialize");
        serde_json::from_str(&json).expect("payload should deserialize")
    }

    #[test]
    fn the_tag_names_the_variant() {
        let json = serde_json::to_value(AgentEventPayload::TextDelta {
            content: "hi".to_string(),
        })
        .expect("should serialize");

        assert_eq!(json["type"], "text_delta");
        assert_eq!(json["content"], "hi");
    }

    /// The wire enum needs `ToolComplete` declared before `ToolStart` and
    /// `ToolUsage` before `Usage` to deserialize correctly. The tag makes the
    /// same shapes unambiguous here regardless of declaration order.
    #[test]
    fn variants_the_wire_enum_must_order_are_unambiguous_here() {
        let start = roundtrip(AgentEventPayload::ToolStart {
            tool_call_id: ToolCallId::new("call_1"),
            tool_name: ToolName::new("list_files"),
            progress_token: None,
            arguments: None,
            task_id: None,
        });
        assert!(matches!(start, AgentEventPayload::ToolStart { .. }));

        let usage = roundtrip(AgentEventPayload::Usage {
            usage: TokenUsage {
                prompt_tokens: TokenCount::new(1),
                completion_tokens: TokenCount::new(2),
                total_tokens: TokenCount::new(3),
            },
            cache_read_input_tokens: Some(TokenCount::new(80)),
            cache_creation_input_tokens: Some(TokenCount::new(4)),
        });
        assert!(matches!(
            usage,
            AgentEventPayload::Usage {
                cache_read_input_tokens: Some(_),
                cache_creation_input_tokens: Some(_),
                ..
            }
        ));

        let so_far = roundtrip(AgentEventPayload::UsageRecorded {
            usage: TokenUsage {
                prompt_tokens: TokenCount::new(1),
                completion_tokens: TokenCount::new(2),
                total_tokens: TokenCount::new(3),
            },
        });
        assert!(matches!(so_far, AgentEventPayload::UsageRecorded { .. }));
    }

    #[test]
    fn tool_outcome_flattens_onto_tool_complete() {
        let json = serde_json::to_value(AgentEventPayload::ToolComplete {
            task_id: None,
            tool_call_id: ToolCallId::new("call_1"),
            tool_name: ToolName::new("list_files"),
            duration_ms: 12,
            outcome: ToolOutcome::Failure {
                error: "boom".to_string(),
            },
        })
        .expect("should serialize");

        assert_eq!(json["type"], "tool_complete");
        assert_eq!(json["outcome"], "failure");
        assert_eq!(json["error"], "boom");
    }

    /// `ToolStart` is emitted by a lone agent and by an orchestration worker,
    /// so nothing about the payload says which frames it becomes — only the
    /// envelope does.
    #[test]
    fn a_shared_variant_is_told_apart_by_its_agent_not_its_payload() {
        let payload = || AgentEventPayload::ToolStart {
            tool_call_id: ToolCallId::new("call_1"),
            tool_name: ToolName::new("list_files"),
            progress_token: None,
            arguments: None,
            task_id: None,
        };

        let alone = AgentEvent::single_agent(payload());
        let worker = AgentEvent::new(
            EmittingAgent::worker("log_worker", None, "coordinator"),
            payload(),
        );

        assert!(alone.agent.is_single_agent());
        assert!(!worker.agent.is_single_agent());
    }

    /// An orchestration run names its coordinator-owned tool calls `"main"`,
    /// the same id a lone agent uses, so only the parent tells them apart.
    #[test]
    fn a_coordinator_owned_call_named_main_is_not_the_lone_agent() {
        let coordinator_owned = EmittingAgent::worker("main", None, "coordinator");

        assert!(!coordinator_owned.is_single_agent());
        assert!(EmittingAgent::single_agent().is_single_agent());
    }

    #[test]
    fn an_event_carries_its_emitting_agent() {
        let event = AgentEvent::new(
            EmittingAgent::worker("log_worker", None, "orchestrator"),
            AgentEventPayload::TextDelta {
                content: "scanning".to_string(),
            },
        );
        let json = serde_json::to_value(&event).expect("should serialize");

        assert_eq!(json["agent"]["agent_id"], "log_worker");
        assert_eq!(json["agent"]["parent_agent_id"], "orchestrator");
        assert_eq!(json["payload"]["type"], "text_delta");
    }

    /// `ToolUsage` is the one variant that mixes a flattened struct with a
    /// field of its own, so it exercises `flatten` under the `type` tag.
    #[test]
    fn a_flattened_usage_survives_a_roundtrip_beside_its_tool_ids() {
        let payload = roundtrip(AgentEventPayload::ToolUsage {
            tool_call_ids: vec![ToolCallId::new("call_1")],
            usage: TokenUsage {
                prompt_tokens: TokenCount::new(10),
                completion_tokens: TokenCount::new(5),
                total_tokens: TokenCount::new(15),
            },
        });

        let AgentEventPayload::ToolUsage {
            tool_call_ids,
            usage,
        } = payload
        else {
            panic!("expected ToolUsage");
        };
        assert_eq!(tool_call_ids, vec![ToolCallId::new("call_1")]);
        assert_eq!(usage.total_tokens.get(), 15);
    }

    #[test]
    fn rehydrated_skills_survive_a_roundtrip() {
        let json = serde_json::to_value(AgentEventPayload::SkillsRehydrated {
            skills: vec!["deploy".to_string(), "rollback".to_string()],
        })
        .expect("should serialize");
        assert_eq!(json["type"], "skills_rehydrated");
        assert_eq!(json["skills"], json!(["deploy", "rollback"]));

        let AgentEventPayload::SkillsRehydrated { skills } =
            serde_json::from_value(json).expect("round-trips")
        else {
            panic!("expected SkillsRehydrated");
        };
        assert_eq!(skills, vec!["deploy", "rollback"]);
    }

    #[test]
    fn arguments_survive_a_roundtrip() {
        let payload = roundtrip(AgentEventPayload::ToolRequested {
            tool_call_id: ToolCallId::new("call_1"),
            tool_name: ToolName::new("list_files"),
            arguments: json!({ "path": "/mock", "depth": 2 }),
            unparsed_arguments: None,
        });

        let AgentEventPayload::ToolRequested {
            arguments,
            unparsed_arguments,
            ..
        } = payload
        else {
            panic!("expected ToolRequested");
        };
        assert_eq!(arguments, json!({ "path": "/mock", "depth": 2 }));
        assert_eq!(unparsed_arguments, None);
    }

    /// Arguments that do not parse are written as an empty `arguments`
    /// object, with the provider's text kept in `unparsed_arguments`.
    #[test]
    fn unparsed_arguments_survive_a_roundtrip() {
        let json = serde_json::to_value(AgentEventPayload::ToolRequested {
            tool_call_id: ToolCallId::new("call_1"),
            tool_name: ToolName::new("list_files"),
            arguments: json!({}),
            unparsed_arguments: Some(r#"{"path":"/mo"#.to_string()),
        })
        .expect("should serialize");
        assert_eq!(json["arguments"], json!({}));
        assert_eq!(json["unparsed_arguments"], r#"{"path":"/mo"#);

        let AgentEventPayload::ToolRequested {
            unparsed_arguments, ..
        } = serde_json::from_value(json).expect("round-trips")
        else {
            panic!("expected ToolRequested");
        };
        assert_eq!(unparsed_arguments.as_deref(), Some(r#"{"path":"/mo"#));
    }

    /// Parsed arguments write no `unparsed_arguments` field, so an older
    /// reader that does not know the field can still read the event.
    #[test]
    fn parsed_arguments_write_no_unparsed_text() {
        let json = serde_json::to_value(AgentEventPayload::ToolRequested {
            tool_call_id: ToolCallId::new("call_1"),
            tool_name: ToolName::new("list_files"),
            arguments: json!({ "path": "/mock" }),
            unparsed_arguments: None,
        })
        .expect("should serialize");
        assert!(json.get("unparsed_arguments").is_none(), "{json}");
    }

    /// A JSON result is written with `format: json`. A text result writes no
    /// `format` field, so an older reader that does not know the field can
    /// still read it.
    #[test]
    fn a_result_format_survives_a_roundtrip() {
        let complete = |result: &str, format| AgentEventPayload::ToolComplete {
            task_id: None,
            tool_call_id: ToolCallId::new("call_1"),
            tool_name: ToolName::new("stat"),
            duration_ms: 3,
            outcome: ToolOutcome::Success {
                result: result.to_string(),
                format,
            },
        };

        let json = serde_json::to_value(complete(r#"{"files":11}"#, ResultFormat::Json))
            .expect("should serialize");
        assert_eq!(json["outcome"], "success");
        assert_eq!(json["format"], "json");
        let AgentEventPayload::ToolComplete {
            outcome: ToolOutcome::Success { result, format },
            ..
        } = serde_json::from_value(json).expect("round-trips")
        else {
            panic!("expected a successful ToolComplete");
        };
        assert_eq!(result, r#"{"files":11}"#);
        assert_eq!(format, ResultFormat::Json);

        let json =
            serde_json::to_value(complete("a.txt", ResultFormat::Text)).expect("should serialize");
        assert!(json.get("format").is_none(), "{json}");
        let AgentEventPayload::ToolComplete {
            outcome: ToolOutcome::Success { format, .. },
            ..
        } = serde_json::from_value(json).expect("round-trips")
        else {
            panic!("expected a successful ToolComplete");
        };
        assert_eq!(format, ResultFormat::Text);
    }

    #[test]
    fn a_completed_run_carries_its_answer_and_billing() {
        let json = serde_json::to_value(AgentEventPayload::Completed {
            content: "the answer".to_string(),
            usage: TokenUsage {
                prompt_tokens: TokenCount::new(10),
                completion_tokens: TokenCount::new(5),
                total_tokens: TokenCount::new(15),
            },
        })
        .expect("serializes");

        // Flattened like every other usage-carrying payload, so a consumer reads
        // one token shape across the schema.
        assert_eq!(json["prompt_tokens"], 10);
        assert_eq!(json["total_tokens"], 15);

        let AgentEventPayload::Completed { content, usage } =
            serde_json::from_value(json).expect("round-trips")
        else {
            panic!("expected Completed");
        };
        assert_eq!(content, "the answer");
        assert_eq!(usage.total_tokens.get(), 15);
    }

    /// A reader older than its producer reads a type it does not know as
    /// `Unknown` rather than failing the event, and cannot write it back.
    #[test]
    fn an_unknown_type_reads_as_unknown_and_cannot_be_serialized() {
        let event: AgentEvent = serde_json::from_value(json!({
            "agent": serde_json::to_value(EmittingAgent::single_agent()).unwrap(),
            "payload": { "type": "telemetry", "cpu": 0.5 }
        }))
        .unwrap();
        assert!(matches!(event.payload, AgentEventPayload::Unknown));
        assert!(serde_json::to_value(&event).is_err());
    }

    /// A worker phase added by a newer producer keeps the `WorkerPhase` event
    /// around it, so an older reader does not lose the event.
    #[test]
    fn an_unknown_worker_phase_reads_as_unknown_and_keeps_the_event() {
        let event: AgentEvent = serde_json::from_value(json!({
            "agent": serde_json::to_value(EmittingAgent::single_agent()).unwrap(),
            "payload": {"type": "worker_phase", "phase": "reflecting", "task_id": 2}
        }))
        .expect("an unknown phase should not fail the event");

        let AgentEventPayload::WorkerPhase { phase, task_id } = &event.payload else {
            panic!("expected WorkerPhase, got {:?}", event.payload);
        };
        assert!(matches!(phase, WorkerPhase::Unknown));
        assert_eq!(*task_id, Some(2));
        assert!(serde_json::to_value(&event).is_err());
    }

    /// A routing mode added by a newer producer keeps the `PlanCreated` event
    /// around it, so an older reader does not lose the event.
    #[test]
    fn an_unknown_routing_mode_reads_as_unknown_and_keeps_the_event() {
        let event: AgentEvent = serde_json::from_value(json!({
            "agent": serde_json::to_value(EmittingAgent::single_agent()).unwrap(),
            "payload": {
                "type": "plan_created",
                "goal": "g",
                "tasks": ["t"],
                "routing_mode": "speculative",
                "routing_rationale": "r",
                "planning_response": "p"
            }
        }))
        .expect("an unknown routing mode should not fail the event");

        let AgentEventPayload::PlanCreated {
            goal, routing_mode, ..
        } = &event.payload
        else {
            panic!("expected PlanCreated, got {:?}", event.payload);
        };
        assert_eq!(goal, "g");
        assert!(matches!(routing_mode, RoutingMode::Unknown));
        assert!(serde_json::to_value(&event).is_err());
    }

    /// An outcome kind added by a newer producer keeps the `ToolComplete`
    /// around it, so an older reader does not lose the event.
    #[test]
    fn an_unknown_tool_outcome_reads_as_unknown_and_keeps_the_event() {
        let event: AgentEvent = serde_json::from_value(json!({
            "agent": serde_json::to_value(EmittingAgent::single_agent()).unwrap(),
            "payload": {
                "type": "tool_complete",
                "tool_call_id": "call_1",
                "tool_name": "list_files",
                "duration_ms": 12,
                "outcome": "timed_out",
                "after_ms": 30000
            }
        }))
        .expect("an unknown outcome should not fail the event");

        let AgentEventPayload::ToolComplete {
            tool_call_id,
            outcome,
            ..
        } = &event.payload
        else {
            panic!("expected ToolComplete, got {:?}", event.payload);
        };
        assert_eq!(tool_call_id, &ToolCallId::new("call_1"));
        assert!(matches!(outcome, ToolOutcome::Unknown));
        assert!(serde_json::to_value(&event).is_err());
    }

    /// A result format added by a newer producer keeps the `ToolComplete`
    /// around it, so an older reader does not lose the event.
    #[test]
    fn an_unknown_result_format_reads_as_unknown_and_keeps_the_event() {
        let event: AgentEvent = serde_json::from_value(json!({
            "agent": serde_json::to_value(EmittingAgent::single_agent()).unwrap(),
            "payload": {
                "type": "tool_complete",
                "tool_call_id": "call_1",
                "tool_name": "list_files",
                "duration_ms": 12,
                "outcome": "success",
                "result": "a: 1",
                "format": "yaml"
            }
        }))
        .expect("an unknown format should not fail the event");

        let AgentEventPayload::ToolComplete { outcome, .. } = &event.payload else {
            panic!("expected ToolComplete, got {:?}", event.payload);
        };
        assert!(matches!(
            outcome,
            ToolOutcome::Success {
                result,
                format: ResultFormat::Unknown,
            } if result == "a: 1"
        ));
        assert!(serde_json::to_value(ResultFormat::Unknown).is_err());
    }

    /// An approval outcome added by a newer producer keeps the event around
    /// it, so an older reader does not lose it or the envelope's `seq`.
    #[test]
    fn an_unknown_approval_outcome_keeps_the_event() {
        let event: AgentEvent = serde_json::from_value(json!({
            "agent": serde_json::to_value(EmittingAgent::single_agent()).unwrap(),
            "payload": {
                "type": "approval_completed",
                "decision_id": "d-1",
                "outcome": {"kind": "deferred"},
                "duration_ms": 7,
                "scope": {"kind": "subagent"}
            }
        }))
        .expect("an unknown outcome should not fail the event");

        let AgentEventPayload::ApprovalCompleted(completed) = &event.payload else {
            panic!("expected ApprovalCompleted, got {:?}", event.payload);
        };
        assert_eq!(completed.decision_id, "d-1");
        assert!(matches!(
            completed.outcome,
            crate::ApprovalOutcomeWire::Unknown
        ));
    }
}
