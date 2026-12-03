//! Pins the JSON of [`SessionEvent`] as schema 1, so an event that was
//! written once stays readable.
//! `testdata/session_events_schema_1.json` holds one example of every kind
//! and nested value, and the [`Mark`] functions record the schema
//! revision that added each.

use std::time::Duration;

use serde_json::{json, Map, Value};

use super::*;
use crate::agent::{AgentEventPayload, ResultFormat, ToolOutcome};
use crate::orchestration::{IterationTimings, RoutingMode};
use crate::{
    AgentScopeWire, ApprovalCompleted, ApprovalOriginWire, ApprovalOutcomeWire, ApprovalPending,
    ApprovalRequested, CancelReasonWire, EmittingAgent, McpServerStatus, NumberOrString, Progress,
    ProgressToken, TokenCount, ToolCallId, ToolName, WorkerPhase,
};

const FIXTURE: &str = concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/testdata/session_events_schema_1.json"
);

const BLESS: &str = "AURA_BLESS_SESSION_EVENTS";

const RULE: &str = "Schema 1, the JSON of `SessionEvent`, may only gain kinds and optional \
                    fields. A rename, removal or type change takes the next schema number, \
                    beside a frozen encoder of schema 1.";

/// An addition fails until `AURA_BLESS_SESSION_EVENTS=1` records it, and the
/// bless refuses any other change.
#[test]
fn session_events_change_only_additively() {
    let current = examples();
    let recorded = recorded();
    let mut broken = Vec::new();
    let mut added = Vec::new();

    for (name, old) in &recorded {
        match reread(old) {
            Ok(read) => diff(name, old, &read, &mut broken, &mut Vec::new()),
            Err(why) => broken.push(format!("{name} {why}")),
        }
        match current.get(name) {
            Some(new) => diff(name, old, new, &mut broken, &mut added),
            None => broken.push(format!("{name} is gone")),
        }
    }
    added.extend(
        current
            .keys()
            .filter(|name| !recorded.contains_key(*name))
            .map(|name| format!("{name} is new")),
    );

    assert!(broken.is_empty(), "{RULE}\n\n{}", broken.join("\n"));
    if std::env::var_os(BLESS).is_some() {
        let mut text = serde_json::to_string_pretty(&current).expect("examples serialize");
        text.push('\n');
        std::fs::write(FIXTURE, text).expect("the fixture is writable");
    } else {
        assert!(
            added.is_empty(),
            "{RULE} These additions keep to it. Record them with \
             `{BLESS}=1 cargo test -p aura-events`.\n\n{}",
            added.join("\n")
        );
    }
}

fn recorded() -> Map<String, Value> {
    match std::fs::read_to_string(FIXTURE) {
        Ok(text) => serde_json::from_str(&text).expect("the fixture is a JSON object"),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Map::new(),
        Err(error) => panic!("reading {FIXTURE}: {error}"),
    }
}

/// The recorded JSON as today's types read and write it back.
fn reread(old: &Value) -> Result<Value, String> {
    let event: SessionEvent = serde_json::from_value(old.clone())
        .map_err(|error| format!("no longer parses: {error}"))?;
    serde_json::to_value(event).map_err(|error| format!("reads as an unknown kind: {error}"))
}

fn diff(path: &str, old: &Value, new: &Value, broken: &mut Vec<String>, added: &mut Vec<String>) {
    match (old, new) {
        (Value::Object(old), Value::Object(new)) => {
            for (key, value) in old {
                let path = format!("{path}.{key}");
                match new.get(key) {
                    Some(now) => diff(&path, value, now, broken, added),
                    None => broken.push(format!("{path} is gone")),
                }
            }
            for key in new.keys().filter(|key| !old.contains_key(*key)) {
                added.push(format!("{path}.{key} is new"));
            }
        }
        (Value::Array(old), Value::Array(new)) if old.len() == new.len() => {
            for (i, (value, now)) in old.iter().zip(new).enumerate() {
                diff(&format!("{path}[{i}]"), value, now, broken, added);
            }
        }
        _ if old == new => {}
        _ => broken.push(format!("{path} was {old}, is {new}")),
    }
}

/// A kind or nested value by its JSON name, with the schema revision that
/// added it.
#[derive(Clone, Copy, Debug)]
struct Mark {
    tag: &'static str,
    since: u32,
}

/// A mark of revision 1.
const fn first(tag: &'static str) -> Mark {
    Mark { tag, since: 1 }
}

// Every function below is exhaustive, so a new kind or value does not
// compile until it has an arm here, with the revision that added it, which
// is the prompt to give it an example in `examples`, which the arms name.

fn lifecycle_kind(event: &LifecycleEvent) -> Mark {
    match event {
        LifecycleEvent::Started { .. } => first("started"),
        LifecycleEvent::ObserverAttached { .. } => first("observer_attached"),
        LifecycleEvent::ObserverDetached { .. } => first("observer_detached"),
        LifecycleEvent::ClaimsExhausted => first("claims_exhausted"),
        LifecycleEvent::LivenessDecided { .. } => first("liveness_decided"),
        LifecycleEvent::Parked { .. } => first("parked"),
        LifecycleEvent::Finished { .. } => first("finished"),
        LifecycleEvent::Cancelled { .. } => first("cancelled"),
        LifecycleEvent::Failed { .. } => first("failed"),
        LifecycleEvent::Unknown => unreachable!("every example is a known kind"),
    }
}

fn agent_kind(payload: &AgentEventPayload) -> Mark {
    match payload {
        AgentEventPayload::SessionInfo { .. } => first("session_info"),
        AgentEventPayload::McpStatus { .. } => first("mcp_status"),
        AgentEventPayload::SkillsRehydrated { .. } => first("skills_rehydrated"),
        AgentEventPayload::TurnStarted { .. } => first("turn_started"),
        AgentEventPayload::TextDelta { .. } => first("text_delta"),
        AgentEventPayload::Reasoning { .. } => first("reasoning"),
        AgentEventPayload::ToolRequested { .. } => first("tool_requested"),
        AgentEventPayload::ToolStart { .. } => first("tool_start"),
        AgentEventPayload::ToolComplete { .. } => first("tool_complete"),
        AgentEventPayload::ToolProgress { .. } => first("tool_progress"),
        AgentEventPayload::WorkerPhase { .. } => first("worker_phase"),
        AgentEventPayload::ToolUsage { .. } => first("tool_usage"),
        AgentEventPayload::Usage { .. } => first("usage"),
        AgentEventPayload::Completed { .. } => first("completed"),
        AgentEventPayload::ContextUsage { .. } => first("context_usage"),
        AgentEventPayload::ScratchpadUsage { .. } => first("scratchpad_usage"),
        AgentEventPayload::ApprovalRequested(_) => first("approval_requested"),
        AgentEventPayload::ApprovalPending(_) => first("approval_pending"),
        AgentEventPayload::ApprovalCompleted(_) => first("approval_completed"),
        AgentEventPayload::PlanCreated { .. } => first("plan_created"),
        AgentEventPayload::DirectAnswer { .. } => first("direct_answer"),
        AgentEventPayload::ClarificationNeeded { .. } => first("clarification_needed"),
        AgentEventPayload::TaskStarted { .. } => first("task_started"),
        AgentEventPayload::TaskCompleted { .. } => first("task_completed"),
        AgentEventPayload::TaskBlocked { .. } => first("task_blocked"),
        AgentEventPayload::RunParked { .. } => first("run_parked"),
        AgentEventPayload::IterationComplete { .. } => first("iteration_complete"),
        AgentEventPayload::ReplanStarted { .. } => first("replan_started"),
        AgentEventPayload::Synthesizing { .. } => first("synthesizing"),
        AgentEventPayload::Unknown => unreachable!("every example is a known kind"),
    }
}

fn worker_phase(phase: &WorkerPhase) -> Mark {
    match phase {
        WorkerPhase::Planning => first("planning"),
        WorkerPhase::Executing => first("executing"),
        WorkerPhase::Analyzing => first("analyzing"),
        WorkerPhase::Unknown => unreachable!("every example is a known value"),
    }
}

fn tool_outcome(outcome: &ToolOutcome) -> Mark {
    match outcome {
        ToolOutcome::Success { .. } => first("success"),
        ToolOutcome::Failure { .. } => first("failure"),
        ToolOutcome::Unknown => unreachable!("every example is a known value"),
    }
}

fn result_format(format: ResultFormat) -> Mark {
    match format {
        ResultFormat::Text => first("text"),
        ResultFormat::Json => first("json"),
        ResultFormat::Unknown => unreachable!("every example is a known value"),
    }
}

fn cancel_cause(cause: &CancelCause) -> Mark {
    match cause {
        CancelCause::Deadline { .. } => first("deadline"),
        CancelCause::External => first("external"),
        CancelCause::Unclaimed => first("unclaimed"),
        CancelCause::Shutdown => first("shutdown"),
        CancelCause::Unknown => unreachable!("every example is a known value"),
    }
}

fn approval_outcome(outcome: &ApprovalOutcomeWire) -> Mark {
    match outcome {
        ApprovalOutcomeWire::Approved => first("approved"),
        ApprovalOutcomeWire::Denied { .. } => first("denied"),
        ApprovalOutcomeWire::TimedOut { .. } => first("timed_out"),
        ApprovalOutcomeWire::Cancelled { .. } => first("cancelled"),
        ApprovalOutcomeWire::Errored { .. } => first("errored"),
        ApprovalOutcomeWire::Unknown => unreachable!("every example is a known value"),
    }
}

fn cancel_reason(reason: &CancelReasonWire) -> Mark {
    match reason {
        CancelReasonWire::ClientDisconnected => first("client_disconnected"),
        CancelReasonWire::Shutdown => first("shutdown"),
        CancelReasonWire::SenderDropped => first("sender_dropped"),
        CancelReasonWire::Unknown => unreachable!("every example is a known value"),
    }
}

fn approval_origin(origin: &ApprovalOriginWire) -> Mark {
    match origin {
        ApprovalOriginWire::ConfigGate { .. } => first("config_gate"),
        ApprovalOriginWire::AgentRequested { .. } => first("agent_requested"),
        ApprovalOriginWire::Unknown => unreachable!("every example is a known value"),
    }
}

fn agent_scope(scope: &AgentScopeWire) -> Mark {
    match scope {
        AgentScopeWire::Single { .. } => first("single"),
        AgentScopeWire::Worker { .. } => first("worker"),
        AgentScopeWire::Coordinator { .. } => first("coordinator"),
        AgentScopeWire::Unknown => unreachable!("every example is a known value"),
    }
}

fn routing_mode(mode: &RoutingMode) -> Mark {
    match mode {
        RoutingMode::DirectAnswer => first("direct_answer"),
        RoutingMode::Routed => first("routed"),
        RoutingMode::Orchestrated => first("orchestrated"),
        RoutingMode::Unknown => unreachable!("every example is a known value"),
    }
}

fn liveness_policy(policy: LivenessPolicy) -> Mark {
    match policy {
        LivenessPolicy::Cancel => first("cancel"),
        LivenessPolicy::Continue => first("continue"),
        LivenessPolicy::Park => first("park"),
        LivenessPolicy::Unknown => unreachable!("every example is a known value"),
    }
}

fn detach_cause(cause: DetachCause) -> Mark {
    match cause {
        DetachCause::Released => first("released"),
        DetachCause::Expired => first("expired"),
        DetachCause::Displaced => first("displaced"),
        DetachCause::Unknown => unreachable!("every example is a known value"),
    }
}

fn observer_kind(kind: ObserverKind) -> Mark {
    match kind {
        ObserverKind::Collecting => first("collecting"),
        ObserverKind::Claiming => first("claiming"),
        ObserverKind::Unknown => unreachable!("every example is a known value"),
    }
}

/// The marks of the tags and enums an event's JSON writes, which leaves out
/// a text result's format.
fn nested_marks(payload: &SessionEventPayload) -> Vec<Mark> {
    let mut marks = Vec::new();
    match payload {
        SessionEventPayload::Lifecycle(event) => match event {
            LifecycleEvent::Started { liveness, .. } => {
                marks.push(liveness_policy(liveness.policy));
            }
            LifecycleEvent::ObserverAttached { observer } => {
                marks.push(observer_kind(observer.kind));
            }
            LifecycleEvent::ObserverDetached { observer, because } => {
                marks.push(observer_kind(observer.kind));
                marks.push(detach_cause(*because));
            }
            LifecycleEvent::LivenessDecided { policy } => {
                marks.push(liveness_policy(*policy));
            }
            LifecycleEvent::Cancelled { cause, .. } => marks.push(cancel_cause(cause)),
            _ => {}
        },
        SessionEventPayload::Agent(event) => match &event.payload {
            AgentEventPayload::ToolComplete { outcome, .. }
            | AgentEventPayload::TaskCompleted { outcome, .. } => {
                marks.push(tool_outcome(outcome));
                if let ToolOutcome::Success { format, .. } = outcome {
                    if !format.is_text() {
                        marks.push(result_format(*format));
                    }
                }
            }
            AgentEventPayload::WorkerPhase { phase, .. } => {
                marks.push(worker_phase(phase));
            }
            AgentEventPayload::ApprovalRequested(requested) => {
                marks.push(approval_origin(&requested.origin));
                marks.push(agent_scope(&requested.scope));
            }
            AgentEventPayload::ApprovalPending(pending) => {
                marks.push(approval_origin(&pending.origin));
                marks.push(agent_scope(&pending.scope));
            }
            AgentEventPayload::ApprovalCompleted(completed) => {
                marks.push(approval_outcome(&completed.outcome));
                marks.push(agent_scope(&completed.scope));
                if let ApprovalOutcomeWire::Cancelled { reason } = &completed.outcome {
                    marks.push(cancel_reason(reason));
                }
            }
            AgentEventPayload::PlanCreated {
                routing_mode: mode, ..
            } => {
                marks.push(routing_mode(mode));
            }
            _ => {}
        },
    }
    marks
}

/// Every kind and nested value the examples hold carries a revision, and
/// each one's JSON writes the name its mark gives it.
#[test]
fn every_kind_and_value_records_the_revision_that_added_it() {
    for (name, example) in examples() {
        let event: SessionEvent = serde_json::from_value(example.clone()).unwrap();
        let kind = match &event.payload {
            SessionEventPayload::Lifecycle(event) => lifecycle_kind(event),
            SessionEventPayload::Agent(event) => agent_kind(&event.payload),
        };
        assert!(kind.since >= 1, "{name}");
        assert!(name.split('/').nth(1) == Some(kind.tag), "{name}");
        let text = example.to_string();
        for mark in nested_marks(&event.payload) {
            assert!(mark.since >= 1, "{name}: {}", mark.tag);
            assert!(
                text.contains(&format!(r#""{}""#, mark.tag)),
                "{name} writes {}",
                mark.tag
            );
        }
    }
}

/// Each example sets every optional field it has, so the fixture pins those
/// fields too, and each `bare` example leaves out every optional field its
/// kind has, the envelope's `run_id` included, so the fixture pins that they
/// stay optional.
fn examples() -> Map<String, Value> {
    let mut examples = Map::new();
    let mut add = |name: String, event: SessionEvent| {
        let event = serde_json::to_value(event).expect("an example serializes");
        assert!(
            examples.insert(name.clone(), event).is_none(),
            "two examples are named {name}"
        );
    };
    let bare = |payload| SessionEvent {
        run_id: None,
        ..envelope(payload)
    };
    for (suffix, event) in lifecycle_examples() {
        let name = named("lifecycle", lifecycle_kind(&event).tag, suffix);
        add(name, envelope(SessionEventPayload::Lifecycle(event)));
    }
    for event in bare_lifecycle_examples() {
        let name = named(
            "lifecycle",
            lifecycle_kind(&event).tag,
            Some("bare".to_owned()),
        );
        add(name, bare(SessionEventPayload::Lifecycle(event)));
    }
    for (suffix, event) in agent_examples() {
        let name = named("agent", agent_kind(&event.payload).tag, suffix);
        add(name, envelope(SessionEventPayload::Agent(event)));
    }
    for event in bare_agent_examples() {
        let name = named(
            "agent",
            agent_kind(&event.payload).tag,
            Some("bare".to_owned()),
        );
        add(name, bare(SessionEventPayload::Agent(event)));
    }
    examples
}

fn named(half: &str, kind: &str, suffix: Option<String>) -> String {
    match suffix {
        Some(suffix) => format!("{half}/{kind}/{suffix}"),
        None => format!("{half}/{kind}"),
    }
}

/// An example's suffix, the tags of the values it holds joined by `_`.
fn suffix(marks: &[Mark]) -> Option<String> {
    Some(
        marks
            .iter()
            .map(|mark| mark.tag)
            .collect::<Vec<_>>()
            .join("_"),
    )
}

fn envelope(payload: SessionEventPayload) -> SessionEvent {
    SessionEvent {
        session_id: SessionId::new("sess_1").unwrap(),
        run_id: Some(run_id()),
        seq: SequenceNumber::try_from(7).unwrap(),
        at: Timestamp::from_unix_millis(1_700_000_000_000),
        payload,
    }
}

fn run_id() -> RunId {
    "0191e8c0-1111-7000-8000-000000000001".parse().unwrap()
}

fn usage() -> TokenUsage {
    TokenUsage {
        prompt_tokens: TokenCount::new(10),
        completion_tokens: TokenCount::new(5),
        total_tokens: TokenCount::new(15),
    }
}

fn observer(kind: ObserverKind, presence: bool) -> Observer {
    Observer {
        id: ObserverId::new("obs_1").unwrap(),
        kind,
        presence,
    }
}

fn lifecycle_examples() -> Vec<(Option<String>, LifecycleEvent)> {
    let detached = |because, kind, presence| LifecycleEvent::ObserverDetached {
        observer: observer(kind, presence),
        because,
    };
    let decided = |policy| LifecycleEvent::LivenessDecided { policy };
    let cancelled = |cause, reason: Option<&str>| LifecycleEvent::Cancelled {
        cause,
        reason: reason.map(str::to_owned),
        usage: usage(),
    };
    vec![
        (
            None,
            LifecycleEvent::Started {
                agent: "sre".to_owned(),
                prompt: "why is checkout slow".to_owned(),
                timeout: Some(Duration::from_secs(300)),
                liveness: Liveness {
                    policy: LivenessPolicy::Continue,
                    grace: Duration::from_secs(30),
                },
                continues: Some(run_id()),
            },
        ),
        (
            None,
            LifecycleEvent::ObserverAttached {
                observer: observer(ObserverKind::Claiming, true),
            },
        ),
        (
            suffix(&[detach_cause(DetachCause::Released)]),
            detached(DetachCause::Released, ObserverKind::Collecting, false),
        ),
        (
            suffix(&[detach_cause(DetachCause::Expired)]),
            detached(DetachCause::Expired, ObserverKind::Claiming, false),
        ),
        (
            suffix(&[detach_cause(DetachCause::Displaced)]),
            detached(DetachCause::Displaced, ObserverKind::Claiming, true),
        ),
        (None, LifecycleEvent::ClaimsExhausted),
        (
            suffix(&[liveness_policy(LivenessPolicy::Cancel)]),
            decided(LivenessPolicy::Cancel),
        ),
        (
            suffix(&[liveness_policy(LivenessPolicy::Continue)]),
            decided(LivenessPolicy::Continue),
        ),
        (
            suffix(&[liveness_policy(LivenessPolicy::Park)]),
            decided(LivenessPolicy::Park),
        ),
        (
            None,
            LifecycleEvent::Parked {
                checkpoint: CheckpointRef::new("memory/sess_1/parked/run_1.json").unwrap(),
                usage: usage(),
            },
        ),
        (None, LifecycleEvent::Finished { usage: usage() }),
        (
            suffix(&[cancel_cause(&CancelCause::Deadline {
                after: Duration::ZERO,
            })]),
            cancelled(
                CancelCause::Deadline {
                    after: Duration::from_millis(1500),
                },
                Some("request timeout"),
            ),
        ),
        (
            suffix(&[cancel_cause(&CancelCause::External)]),
            cancelled(CancelCause::External, Some("operator stopped it")),
        ),
        (
            suffix(&[cancel_cause(&CancelCause::Unclaimed)]),
            cancelled(CancelCause::Unclaimed, None),
        ),
        (
            suffix(&[cancel_cause(&CancelCause::Shutdown)]),
            cancelled(CancelCause::Shutdown, None),
        ),
        (
            None,
            LifecycleEvent::Failed {
                error: "provider returned 500".to_owned(),
                usage: usage(),
            },
        ),
    ]
}

fn agent_examples() -> Vec<(Option<String>, AgentEvent)> {
    let single = AgentEvent::single_agent;
    let worker = |payload| {
        AgentEvent::new(
            EmittingAgent::worker("log_worker", Some("Log Worker".to_owned()), "coordinator"),
            payload,
        )
    };
    let coordinator = |payload| AgentEvent::new(EmittingAgent::coordinator(), payload);
    let call = || ToolCallId::new("call_1");
    let tool = || ToolName::new("list_files");
    let complete = |outcome| AgentEventPayload::ToolComplete {
        tool_call_id: call(),
        tool_name: tool(),
        duration_ms: 12,
        outcome,
        task_id: Some(1),
    };
    let phase = |phase| AgentEventPayload::WorkerPhase {
        phase,
        task_id: Some(1),
    };
    let requested = |origin, scope| {
        AgentEventPayload::ApprovalRequested(ApprovalRequested {
            decision_id: "d-1".to_owned(),
            tool_name: "kubectl_apply".to_owned(),
            tool_namespace: Some("k8s".to_owned()),
            origin,
            scope,
        })
    };
    let approval_completed = |outcome| {
        AgentEventPayload::ApprovalCompleted(ApprovalCompleted {
            decision_id: "d-1".to_owned(),
            outcome,
            duration_ms: 7,
            scope: AgentScopeWire::Single { session_id: None },
        })
    };
    let plan = |routing_mode| AgentEventPayload::PlanCreated {
        goal: "find the slow query".to_owned(),
        tasks: vec!["read the logs".to_owned()],
        routing_mode,
        routing_rationale: "one worker reads logs".to_owned(),
        planning_response: "plan".to_owned(),
    };
    let success = || ToolOutcome::Success {
        result: String::new(),
        format: ResultFormat::Text,
    };
    let failure = || ToolOutcome::Failure {
        error: String::new(),
    };
    let config_gate = || ApprovalOriginWire::ConfigGate {
        matched_pattern: String::new(),
        agent_name: String::new(),
    };
    let agent_requested = || ApprovalOriginWire::AgentRequested {
        reason: String::new(),
        agent_name: String::new(),
    };
    let cancelled_suffix = |reason| {
        let marks = [
            approval_outcome(&ApprovalOutcomeWire::Cancelled {
                reason: CancelReasonWire::Unknown,
            }),
            cancel_reason(&reason),
        ];
        suffix(&marks)
    };
    let task_completed = |outcome| AgentEventPayload::TaskCompleted {
        task_id: 1,
        duration_ms: 40,
        orchestrator_id: "coordinator".to_owned(),
        outcome,
    };
    vec![
        (
            None,
            single(AgentEventPayload::SessionInfo {
                model: "gpt-5".to_owned(),
                model_context_limit: Some(TokenCount::new(400_000)),
            }),
        ),
        (
            None,
            single(AgentEventPayload::McpStatus {
                servers: vec![
                    McpServerStatus {
                        server_name: "mezmo".to_owned(),
                        transport: "http_streamable".to_owned(),
                        status: "connected".to_owned(),
                        tools_count: 4,
                        reason: None,
                    },
                    McpServerStatus {
                        server_name: "pagerduty".to_owned(),
                        transport: "sse".to_owned(),
                        status: "failed".to_owned(),
                        tools_count: 0,
                        reason: Some("server returned HTTP 404 Not Found".to_owned()),
                    },
                ],
            }),
        ),
        (
            None,
            single(AgentEventPayload::SkillsRehydrated {
                skills: vec!["deploy".to_owned()],
            }),
        ),
        (None, single(AgentEventPayload::TurnStarted { turn: 2 })),
        (
            None,
            single(AgentEventPayload::TextDelta {
                content: "hi".to_owned(),
            }),
        ),
        (
            None,
            worker(AgentEventPayload::Reasoning {
                content: "the logs first".to_owned(),
                task_id: Some(1),
            }),
        ),
        (
            None,
            single(AgentEventPayload::ToolRequested {
                tool_call_id: call(),
                tool_name: tool(),
                arguments: json!({}),
                unparsed_arguments: Some(r#"{"path":"/mo"#.to_owned()),
            }),
        ),
        (
            None,
            worker(AgentEventPayload::ToolStart {
                tool_call_id: call(),
                tool_name: tool(),
                progress_token: Some(ProgressToken(NumberOrString::String("tok_1".into()))),
                arguments: Some(json!({ "path": "/mock" })),
                task_id: Some(1),
            }),
        ),
        (
            suffix(&[tool_outcome(&success())]),
            single(complete(ToolOutcome::Success {
                result: "a.txt".to_owned(),
                format: ResultFormat::Text,
            })),
        ),
        (
            suffix(&[tool_outcome(&success()), result_format(ResultFormat::Json)]),
            single(complete(ToolOutcome::Success {
                result: r#"{"files":11}"#.to_owned(),
                format: ResultFormat::Json,
            })),
        ),
        (
            suffix(&[tool_outcome(&failure())]),
            single(complete(ToolOutcome::Failure {
                error: "boom".to_owned(),
            })),
        ),
        (
            None,
            single(AgentEventPayload::ToolProgress {
                progress_token: ProgressToken(NumberOrString::Number(7)),
                progress: Progress::ratio(3.0, 10.0),
                message: Some("reading".to_owned()),
            }),
        ),
        (
            suffix(&[worker_phase(&WorkerPhase::Planning)]),
            worker(phase(WorkerPhase::Planning)),
        ),
        (
            suffix(&[worker_phase(&WorkerPhase::Executing)]),
            worker(phase(WorkerPhase::Executing)),
        ),
        (
            suffix(&[worker_phase(&WorkerPhase::Analyzing)]),
            worker(phase(WorkerPhase::Analyzing)),
        ),
        (
            None,
            single(AgentEventPayload::ToolUsage {
                tool_call_ids: vec![call()],
                usage: usage(),
            }),
        ),
        (
            None,
            single(AgentEventPayload::Usage {
                usage: usage(),
                cache_read_input_tokens: Some(TokenCount::new(80)),
                cache_creation_input_tokens: Some(TokenCount::new(4)),
            }),
        ),
        (
            None,
            single(AgentEventPayload::Completed {
                content: "the answer".to_owned(),
                usage: usage(),
            }),
        ),
        (
            None,
            single(AgentEventPayload::ContextUsage {
                context_tokens: TokenCount::new(1200),
                response_tokens: TokenCount::new(300),
                context_window: Some(TokenCount::new(400_000)),
            }),
        ),
        (
            None,
            single(AgentEventPayload::ScratchpadUsage {
                tokens_intercepted: TokenCount::new(9000),
                tokens_extracted: TokenCount::new(500),
            }),
        ),
        (
            suffix(&[approval_origin(&config_gate())]),
            single(requested(
                ApprovalOriginWire::ConfigGate {
                    matched_pattern: "k8s:kubectl_*".to_owned(),
                    agent_name: "sre".to_owned(),
                },
                AgentScopeWire::Single {
                    session_id: Some("sess_1".to_owned()),
                },
            )),
        ),
        (
            suffix(&[approval_origin(&agent_requested())]),
            worker(requested(
                ApprovalOriginWire::AgentRequested {
                    reason: "it deletes pods".to_owned(),
                    agent_name: "log_worker".to_owned(),
                },
                AgentScopeWire::Worker {
                    run_id: "run_1".to_owned(),
                    task_id: 1,
                    worker: Some("log_worker".to_owned()),
                    session_id: Some("sess_1".to_owned()),
                },
            )),
        ),
        (
            None,
            coordinator(AgentEventPayload::ApprovalPending(ApprovalPending {
                decision_id: "d-1".to_owned(),
                tool_name: "kubectl_apply".to_owned(),
                tool_namespace: Some("k8s".to_owned()),
                arguments: json!({ "namespace": "prod" }),
                origin: ApprovalOriginWire::ConfigGate {
                    matched_pattern: "k8s:kubectl_*".to_owned(),
                    agent_name: "sre".to_owned(),
                },
                scope: AgentScopeWire::Coordinator {
                    run_id: "run_1".to_owned(),
                },
                expires_at: "2026-09-24T14:00:00Z".to_owned(),
            })),
        ),
        (
            suffix(&[approval_outcome(&ApprovalOutcomeWire::Approved)]),
            single(approval_completed(ApprovalOutcomeWire::Approved)),
        ),
        (
            suffix(&[approval_outcome(&ApprovalOutcomeWire::Denied {
                reason: None,
            })]),
            single(approval_completed(ApprovalOutcomeWire::Denied {
                reason: Some("not in prod".to_owned()),
            })),
        ),
        (
            suffix(&[approval_outcome(&ApprovalOutcomeWire::TimedOut {
                waited_ms: 0,
            })]),
            single(approval_completed(ApprovalOutcomeWire::TimedOut {
                waited_ms: 60_000,
            })),
        ),
        (
            cancelled_suffix(CancelReasonWire::ClientDisconnected),
            single(approval_completed(ApprovalOutcomeWire::Cancelled {
                reason: CancelReasonWire::ClientDisconnected,
            })),
        ),
        (
            cancelled_suffix(CancelReasonWire::Shutdown),
            single(approval_completed(ApprovalOutcomeWire::Cancelled {
                reason: CancelReasonWire::Shutdown,
            })),
        ),
        (
            cancelled_suffix(CancelReasonWire::SenderDropped),
            single(approval_completed(ApprovalOutcomeWire::Cancelled {
                reason: CancelReasonWire::SenderDropped,
            })),
        ),
        (
            suffix(&[approval_outcome(&ApprovalOutcomeWire::Errored {
                message: String::new(),
            })]),
            single(approval_completed(ApprovalOutcomeWire::Errored {
                message: "the store is down".to_owned(),
            })),
        ),
        (
            suffix(&[routing_mode(&RoutingMode::DirectAnswer)]),
            coordinator(plan(RoutingMode::DirectAnswer)),
        ),
        (
            suffix(&[routing_mode(&RoutingMode::Routed)]),
            coordinator(plan(RoutingMode::Routed)),
        ),
        (
            suffix(&[routing_mode(&RoutingMode::Orchestrated)]),
            coordinator(plan(RoutingMode::Orchestrated)),
        ),
        (
            None,
            coordinator(AgentEventPayload::DirectAnswer {
                response: "42".to_owned(),
                routing_rationale: "no tools needed".to_owned(),
            }),
        ),
        (
            None,
            coordinator(AgentEventPayload::ClarificationNeeded {
                question: "which cluster?".to_owned(),
                options: Some(vec!["prod".to_owned(), "staging".to_owned()]),
                routing_rationale: "two clusters match".to_owned(),
            }),
        ),
        (
            None,
            coordinator(AgentEventPayload::TaskStarted {
                task_id: 1,
                description: "read the logs".to_owned(),
                orchestrator_id: "coordinator".to_owned(),
            }),
        ),
        (
            suffix(&[tool_outcome(&success())]),
            coordinator(task_completed(ToolOutcome::Success {
                result: "found it".to_owned(),
                format: ResultFormat::Text,
            })),
        ),
        (
            suffix(&[tool_outcome(&failure())]),
            coordinator(task_completed(ToolOutcome::Failure {
                error: "no logs".to_owned(),
            })),
        ),
        (
            None,
            worker(AgentEventPayload::TaskBlocked {
                task_id: 1,
                tool_call_id: call(),
                decision_id: "d-1".to_owned(),
                tool_name: ToolName::new("kubectl_apply"),
                orchestrator_id: "coordinator".to_owned(),
            }),
        ),
        (
            None,
            coordinator(AgentEventPayload::RunParked {
                run_id: "run_1".to_owned(),
                decision_ids: vec!["d-1".to_owned()],
                expires_at: "2026-09-24T14:00:00Z".to_owned(),
                iteration: 2,
            }),
        ),
        (
            None,
            coordinator(AgentEventPayload::IterationComplete {
                iteration: 1,
                will_replan: true,
                reasoning: "the logs were empty".to_owned(),
                gaps: vec!["metrics".to_owned()],
                timings: IterationTimings {
                    planning_ms: 1500,
                    execution_ms: 4000,
                    task_compute_ms: 3800,
                    tool_ms: 2100,
                },
            }),
        ),
        (
            None,
            coordinator(AgentEventPayload::ReplanStarted {
                iteration: 2,
                trigger: "coordinator".to_owned(),
            }),
        ),
        (
            None,
            coordinator(AgentEventPayload::Synthesizing { iteration: 2 }),
        ),
    ]
}

fn bare_lifecycle_examples() -> Vec<LifecycleEvent> {
    vec![
        LifecycleEvent::Started {
            agent: "sre".to_owned(),
            prompt: "why is checkout slow".to_owned(),
            timeout: None,
            liveness: Liveness {
                policy: LivenessPolicy::Cancel,
                grace: Duration::ZERO,
            },
            continues: None,
        },
        LifecycleEvent::Cancelled {
            cause: CancelCause::External,
            reason: None,
            usage: usage(),
        },
    ]
}

fn bare_agent_examples() -> Vec<AgentEvent> {
    let single = AgentEvent::single_agent;
    let call = || ToolCallId::new("call_1");
    let tool = || ToolName::new("list_files");
    let config_gate = || ApprovalOriginWire::ConfigGate {
        matched_pattern: "k8s:kubectl_*".to_owned(),
        agent_name: "sre".to_owned(),
    };
    vec![
        single(AgentEventPayload::SessionInfo {
            model: "gpt-5".to_owned(),
            model_context_limit: None,
        }),
        single(AgentEventPayload::McpStatus {
            servers: vec![McpServerStatus {
                server_name: "mezmo".to_owned(),
                transport: "http_streamable".to_owned(),
                status: "connected".to_owned(),
                tools_count: 4,
                reason: None,
            }],
        }),
        single(AgentEventPayload::Reasoning {
            content: "the logs first".to_owned(),
            task_id: None,
        }),
        single(AgentEventPayload::ToolRequested {
            tool_call_id: call(),
            tool_name: tool(),
            arguments: json!({}),
            unparsed_arguments: None,
        }),
        single(AgentEventPayload::ToolStart {
            tool_call_id: call(),
            tool_name: tool(),
            progress_token: None,
            arguments: None,
            task_id: None,
        }),
        single(AgentEventPayload::ToolComplete {
            tool_call_id: call(),
            tool_name: tool(),
            duration_ms: 12,
            outcome: ToolOutcome::Failure {
                error: "boom".to_owned(),
            },
            task_id: None,
        }),
        single(AgentEventPayload::ToolProgress {
            progress_token: ProgressToken(NumberOrString::Number(7)),
            progress: Progress {
                current: 3.0,
                total: None,
            },
            message: None,
        }),
        AgentEvent::new(
            EmittingAgent::orchestrated("log_worker"),
            AgentEventPayload::WorkerPhase {
                phase: WorkerPhase::Executing,
                task_id: None,
            },
        ),
        single(AgentEventPayload::Usage {
            usage: usage(),
            cache_read_input_tokens: None,
            cache_creation_input_tokens: None,
        }),
        single(AgentEventPayload::ContextUsage {
            context_tokens: TokenCount::new(1200),
            response_tokens: TokenCount::new(300),
            context_window: None,
        }),
        AgentEvent::new(
            EmittingAgent::orchestrated("log_worker"),
            AgentEventPayload::ApprovalRequested(ApprovalRequested {
                decision_id: "d-1".to_owned(),
                tool_name: "kubectl_apply".to_owned(),
                tool_namespace: None,
                origin: config_gate(),
                scope: AgentScopeWire::Worker {
                    run_id: "run_1".to_owned(),
                    task_id: 1,
                    worker: None,
                    session_id: None,
                },
            }),
        ),
        single(AgentEventPayload::ApprovalPending(ApprovalPending {
            decision_id: "d-1".to_owned(),
            tool_name: "kubectl_apply".to_owned(),
            tool_namespace: None,
            arguments: json!({}),
            origin: config_gate(),
            scope: AgentScopeWire::Single { session_id: None },
            expires_at: "2026-09-24T14:00:00Z".to_owned(),
        })),
        single(AgentEventPayload::ApprovalCompleted(ApprovalCompleted {
            decision_id: "d-1".to_owned(),
            outcome: ApprovalOutcomeWire::Denied { reason: None },
            duration_ms: 7,
            scope: AgentScopeWire::Single { session_id: None },
        })),
        AgentEvent::new(
            EmittingAgent::coordinator(),
            AgentEventPayload::ClarificationNeeded {
                question: "which cluster?".to_owned(),
                options: None,
                routing_rationale: "two clusters match".to_owned(),
            },
        ),
    ]
}
