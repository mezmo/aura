//! The fold over whole runs: each test folds a session's events and compares
//! the whole of the resulting facts with facts built field by field.

use std::time::Duration;

use super::InvalidAcceptedEvent;
use crate::conversation::{
    Conversation, LANES_PER_CONVERSATION, Lane, LaneNumber, LaneOutOfRange, RunSession,
};
use crate::hitl::DecisionId;
use crate::session_store::{RunDetails, RunFacts, RunStatus};
use aura_events::agent::{AgentEvent, AgentEventPayload};
use aura_events::run::{
    CancelCause, ChatLane, CheckpointRef, DetachCause, LifecycleEvent, Liveness, LivenessPolicy,
    Observer, ObserverId, ObserverKind, RunMetadata, SessionEvent, SessionEventPayload,
    SessionEventRef,
};
use aura_events::{
    AgentScopeWire, ApprovalCompleted, ApprovalOriginWire, ApprovalOutcomeWire, ApprovalRequested,
    RunId, SequenceNumber, SessionEventId, SessionId, Timestamp, TokenCount, TokenUsage,
};

/// The agent every run here is accepted for, unless a test names another.
const AGENT: &str = "math";

/// Text in a decision id's place that is not a UUID.
const NOT_A_UUID: &str = "decision-1";

/// One session's events in journal order.
struct SessionEvents {
    session_id: SessionId,
    next_number: SequenceNumber,
}

impl SessionEvents {
    fn on(session_id: SessionId) -> Self {
        Self {
            session_id,
            next_number: SequenceNumber::FIRST,
        }
    }

    /// The session's next event, with a fresh id, the next number, and a
    /// time one second after the one before.
    fn event(&mut self, run_id: Option<RunId>, payload: SessionEventPayload) -> SessionEvent {
        let number = self.next_number;
        self.next_number = number.next();
        SessionEvent {
            session_id: self.session_id.clone(),
            run_id,
            id: SessionEventId::mint(),
            seq: number,
            at: Timestamp::from_unix_millis(number.get() * 1_000),
            payload,
        }
    }

    fn lifecycle(&mut self, run_id: RunId, event: LifecycleEvent) -> SessionEvent {
        self.event(Some(run_id), SessionEventPayload::Lifecycle(event))
    }

    fn agent(&mut self, run_id: RunId, payload: AgentEventPayload) -> SessionEvent {
        self.event(
            Some(run_id),
            SessionEventPayload::Agent(AgentEvent::single_agent(payload)),
        )
    }
}

fn plain_session() -> RunSession {
    RunSession::Plain(SessionId::new("sess-1").unwrap())
}

fn accepted_event() -> LifecycleEvent {
    LifecycleEvent::Accepted {
        agent: AGENT.to_owned(),
        liveness: Liveness::default(),
        lane: None,
        metadata: RunMetadata::default(),
        idempotency_key: None,
        prompt: String::new(),
        prompt_author: None,
        history: Vec::new(),
        history_source: aura_events::run::HistorySource::Supplied,
        instructions: None,
        mcp_servers: Vec::new(),
        client_tools: Vec::new(),
        webhooks: Vec::new(),
    }
}

/// Metadata naming the thread a run answers.
fn thread_metadata() -> RunMetadata {
    RunMetadata::from_iter([("thread".to_owned(), "C1:1700000000.0001".to_owned())])
}

fn started_event() -> LifecycleEvent {
    LifecycleEvent::Started {
        agent: AGENT.to_owned(),
        prompt: "what is 2 + 2".to_owned(),
        timeout: None,
        liveness: Liveness::default(),
    }
}

fn stop_requested(cause: CancelCause) -> LifecycleEvent {
    LifecycleEvent::StopRequested {
        cause,
        reason: None,
    }
}

fn cancelled(cause: CancelCause, usage: TokenUsage) -> LifecycleEvent {
    LifecycleEvent::Cancelled {
        cause,
        reason: None,
        usage,
    }
}

fn usage(prompt: u64, completion: u64, total: u64) -> TokenUsage {
    TokenUsage {
        prompt_tokens: TokenCount::new(prompt),
        completion_tokens: TokenCount::new(completion),
        total_tokens: TokenCount::new(total),
    }
}

fn usage_recorded(usage: TokenUsage) -> AgentEventPayload {
    AgentEventPayload::UsageRecorded { usage }
}

fn text(content: &str) -> AgentEventPayload {
    AgentEventPayload::TextDelta {
        content: content.to_owned(),
    }
}

/// An approval request whose decision id is the given text.
fn requested(decision_id: &str) -> AgentEventPayload {
    AgentEventPayload::ApprovalRequested(ApprovalRequested {
        decision_id: decision_id.to_owned(),
        tool_name: "deploy".to_owned(),
        tool_namespace: None,
        origin: ApprovalOriginWire::ConfigGate {
            matched_pattern: "deploy".to_owned(),
            agent_name: AGENT.to_owned(),
        },
        scope: AgentScopeWire::Single { session_id: None },
    })
}

/// An approval's completion whose decision id is the given text.
fn completed(decision_id: &str) -> AgentEventPayload {
    AgentEventPayload::ApprovalCompleted(ApprovalCompleted {
        decision_id: decision_id.to_owned(),
        outcome: ApprovalOutcomeWire::Approved,
        duration_ms: 1,
        scope: AgentScopeWire::Single { session_id: None },
    })
}

fn observer() -> Observer {
    Observer {
        id: ObserverId::new("obs-1").unwrap(),
        kind: ObserverKind::Claiming,
        presence: true,
    }
}

/// A run's details built from the given `Accepted` alone, for a run of
/// [`AGENT`] with the default liveness.
fn details_at_acceptance(run_id: RunId, accepted: &SessionEvent) -> RunDetails {
    RunDetails {
        run_id,
        agent: AGENT.to_owned(),
        status: RunStatus::Preparing,
        liveness: Liveness::default(),
        started_at: accepted.at,
        ended_at: None,
        usage: TokenUsage::default(),
        first_event: SessionEventRef::from(accepted),
        latest_event: SessionEventRef::from(accepted),
        pending_approvals: Vec::new(),
        checkpoint: None,
        metadata: RunMetadata::default(),
        idempotency_key: None,
    }
}

/// Applies the given event to the given facts, and checks that `apply`
/// returns `true` exactly when the facts changed.
fn apply_checking_the_answer(facts: &mut RunFacts, event: &SessionEvent) -> bool {
    let before = facts.clone();
    let changed = facts.apply(event);
    assert_eq!(
        changed,
        *facts != before,
        "`apply` misreports whether this event changed the facts: {event:?}"
    );
    changed
}

/// The facts the given events fold to: the first starts them, and each
/// later one is applied in turn.
fn facts_from_events(events: &[SessionEvent]) -> RunFacts {
    let (accepted, later_events) = events
        .split_first()
        .expect("a run's events start with its `Accepted`");
    let mut facts = RunFacts::from_accepted_event(accepted).unwrap();
    for event in later_events {
        apply_checking_the_answer(&mut facts, event);
    }
    facts
}

// ---------------------------------------------------------------------------
// Each kind of run
// ---------------------------------------------------------------------------

#[test]
fn a_finished_run_ends_finished_with_the_usage_its_ending_bills() {
    let run_id = RunId::mint();
    let mut events = SessionEvents::on(plain_session().id());
    let accepted = events.lifecycle(run_id, accepted_event());
    let started = events.lifecycle(run_id, started_event());
    let answer = events.agent(run_id, text("4"));
    let finished = events.lifecycle(
        run_id,
        LifecycleEvent::Finished {
            usage: usage(12, 3, 15),
        },
    );

    assert_eq!(
        facts_from_events(&[accepted.clone(), started, answer, finished.clone()]),
        RunFacts::from_parts(
            plain_session(),
            RunDetails {
                status: RunStatus::Finished,
                ended_at: Some(finished.at),
                usage: usage(12, 3, 15),
                latest_event: SessionEventRef::from(&finished),
                ..details_at_acceptance(run_id, &accepted)
            }
        )
    );
}

#[test]
fn a_failed_run_ends_failed_with_the_usage_its_ending_bills() {
    let run_id = RunId::mint();
    let mut events = SessionEvents::on(plain_session().id());
    let accepted = events.lifecycle(run_id, accepted_event());
    let started = events.lifecycle(run_id, started_event());
    let answer = events.agent(run_id, text("4"));
    let failed = events.lifecycle(
        run_id,
        LifecycleEvent::Failed {
            error: "provider returned 500".to_owned(),
            usage: usage(7, 1, 8),
        },
    );

    assert_eq!(
        facts_from_events(&[accepted.clone(), started, answer, failed.clone()]),
        RunFacts::from_parts(
            plain_session(),
            RunDetails {
                status: RunStatus::Failed,
                ended_at: Some(failed.at),
                usage: usage(7, 1, 8),
                latest_event: SessionEventRef::from(&failed),
                ..details_at_acceptance(run_id, &accepted)
            }
        )
    );
}

#[test]
fn a_cancelled_run_ends_cancelled_with_the_usage_its_ending_bills() {
    let run_id = RunId::mint();
    let mut events = SessionEvents::on(plain_session().id());
    let accepted = events.lifecycle(run_id, accepted_event());
    let started = events.lifecycle(run_id, started_event());
    let claims_exhausted = events.lifecycle(run_id, LifecycleEvent::ClaimsExhausted);
    let cancelled = events.lifecycle(run_id, cancelled(CancelCause::Unclaimed, usage(9, 2, 11)));

    assert_eq!(
        facts_from_events(&[
            accepted.clone(),
            started,
            claims_exhausted,
            cancelled.clone()
        ]),
        RunFacts::from_parts(
            plain_session(),
            RunDetails {
                status: RunStatus::Cancelled,
                ended_at: Some(cancelled.at),
                usage: usage(9, 2, 11),
                latest_event: SessionEventRef::from(&cancelled),
                ..details_at_acceptance(run_id, &accepted)
            }
        )
    );
}

/// The agent's `RunParked` changes only the run's newest event. The pending
/// approvals come from the `Parked` ending, which skips an id that is not a
/// UUID. They replace the approvals pending before the ending, so a decision
/// requested earlier that the ending does not list is not waited on.
#[test]
fn a_parked_run_waits_on_the_decisions_its_parked_ending_names() {
    let run_id = RunId::mint();
    let requested_decision = DecisionId::generate();
    let decision_the_ending_drops = DecisionId::generate();
    let unrequested_decision = DecisionId::generate();
    let decision_run_parked_names = DecisionId::generate();
    let checkpoint = CheckpointRef::new(format!("run:{run_id}")).unwrap();
    let mut events = SessionEvents::on(plain_session().id());
    let accepted = events.lifecycle(run_id, accepted_event());
    let started = events.lifecycle(run_id, started_event());
    let request = events.agent(run_id, requested(&requested_decision.to_string()));
    let request_the_ending_drops =
        events.agent(run_id, requested(&decision_the_ending_drops.to_string()));
    let run_parked = events.agent(
        run_id,
        AgentEventPayload::RunParked {
            run_id: run_id.to_string(),
            decision_ids: vec![decision_run_parked_names.to_string()],
            expires_at: "2026-12-04T00:00:00Z".to_owned(),
            iteration: 1,
        },
    );
    let parked = events.lifecycle(
        run_id,
        LifecycleEvent::Parked {
            checkpoint: checkpoint.clone(),
            decision_ids: vec![
                requested_decision.to_string(),
                NOT_A_UUID.to_owned(),
                unrequested_decision.to_string(),
            ],
            usage: usage(20, 4, 24),
        },
    );

    let mut facts =
        facts_from_events(&[accepted.clone(), started, request, request_the_ending_drops]);
    assert!(apply_checking_the_answer(&mut facts, &run_parked));
    assert_eq!(
        facts,
        RunFacts::from_parts(
            plain_session(),
            RunDetails {
                status: RunStatus::Running,
                latest_event: SessionEventRef::from(&run_parked),
                pending_approvals: vec![requested_decision, decision_the_ending_drops],
                ..details_at_acceptance(run_id, &accepted)
            }
        ),
        "the agent's `RunParked` sets no pending approvals"
    );

    assert!(apply_checking_the_answer(&mut facts, &parked));
    assert_eq!(
        facts,
        RunFacts::from_parts(
            plain_session(),
            RunDetails {
                status: RunStatus::Parked,
                ended_at: Some(parked.at),
                usage: usage(20, 4, 24),
                latest_event: SessionEventRef::from(&parked),
                pending_approvals: vec![requested_decision, unrequested_decision],
                checkpoint: Some(checkpoint),
                ..details_at_acceptance(run_id, &accepted)
            }
        )
    );
}

#[test]
fn a_run_stopped_while_preparing_stays_stopping_once_it_starts() {
    let run_id = RunId::mint();
    let mut events = SessionEvents::on(plain_session().id());
    let accepted = events.lifecycle(run_id, accepted_event());
    let stop = events.lifecycle(run_id, stop_requested(CancelCause::External));
    let started = events.lifecycle(run_id, started_event());
    let cancelled = events.lifecycle(run_id, cancelled(CancelCause::External, usage(0, 0, 0)));
    let stopping = |latest: &SessionEvent| {
        RunFacts::from_parts(
            plain_session(),
            RunDetails {
                status: RunStatus::Stopping,
                latest_event: SessionEventRef::from(latest),
                ..details_at_acceptance(run_id, &accepted)
            },
        )
    };

    let mut facts = RunFacts::from_accepted_event(&accepted).unwrap();
    assert!(apply_checking_the_answer(&mut facts, &stop));
    assert_eq!(facts, stopping(&stop));

    assert!(apply_checking_the_answer(&mut facts, &started));
    assert_eq!(
        facts,
        stopping(&started),
        "`Started` after a stop keeps it stopping"
    );

    assert!(apply_checking_the_answer(&mut facts, &cancelled));
    assert_eq!(
        facts,
        RunFacts::from_parts(
            plain_session(),
            RunDetails {
                status: RunStatus::Cancelled,
                ended_at: Some(cancelled.at),
                latest_event: SessionEventRef::from(&cancelled),
                ..details_at_acceptance(run_id, &accepted)
            }
        )
    );
}

#[test]
fn a_run_stopped_while_running_is_stopping_until_it_ends() {
    let run_id = RunId::mint();
    let deadline = CancelCause::Deadline {
        after: Duration::from_secs(300),
    };
    let mut events = SessionEvents::on(plain_session().id());
    let accepted = events.lifecycle(run_id, accepted_event());
    let started = events.lifecycle(run_id, started_event());
    let stop = events.lifecycle(run_id, stop_requested(deadline));
    let cancelled = events.lifecycle(run_id, cancelled(deadline, usage(5, 1, 6)));

    let mut facts = facts_from_events(&[accepted.clone(), started.clone()]);
    assert_eq!(
        facts,
        RunFacts::from_parts(
            plain_session(),
            RunDetails {
                status: RunStatus::Running,
                latest_event: SessionEventRef::from(&started),
                ..details_at_acceptance(run_id, &accepted)
            }
        )
    );

    assert!(apply_checking_the_answer(&mut facts, &stop));
    assert_eq!(
        facts,
        RunFacts::from_parts(
            plain_session(),
            RunDetails {
                status: RunStatus::Stopping,
                latest_event: SessionEventRef::from(&stop),
                ..details_at_acceptance(run_id, &accepted)
            }
        )
    );

    assert!(apply_checking_the_answer(&mut facts, &cancelled));
    assert_eq!(
        facts,
        RunFacts::from_parts(
            plain_session(),
            RunDetails {
                status: RunStatus::Cancelled,
                ended_at: Some(cancelled.at),
                usage: usage(5, 1, 6),
                latest_event: SessionEventRef::from(&cancelled),
                ..details_at_acceptance(run_id, &accepted)
            }
        )
    );
}

/// A request adds its decision once, a completion removes it, and an id that
/// is not a UUID changes no approval.
#[test]
fn a_run_lists_the_approvals_requested_and_not_yet_completed() {
    let run_id = RunId::mint();
    let first_decision = DecisionId::generate();
    let second_decision = DecisionId::generate();
    let unrequested_decision = DecisionId::generate();
    let mut events = SessionEvents::on(plain_session().id());
    let accepted = events.lifecycle(run_id, accepted_event());
    let started = events.lifecycle(run_id, started_event());
    let first_request = events.agent(run_id, requested(&first_decision.to_string()));
    let second_request = events.agent(run_id, requested(&second_decision.to_string()));
    let repeated_request = events.agent(run_id, requested(&first_decision.to_string()));
    let request_without_a_uuid = events.agent(run_id, requested(NOT_A_UUID));

    let mut facts = facts_from_events(&[
        accepted.clone(),
        started,
        first_request,
        second_request,
        repeated_request,
        request_without_a_uuid.clone(),
    ]);
    assert_eq!(
        facts,
        RunFacts::from_parts(
            plain_session(),
            RunDetails {
                status: RunStatus::Running,
                latest_event: SessionEventRef::from(&request_without_a_uuid),
                pending_approvals: vec![first_decision, second_decision],
                ..details_at_acceptance(run_id, &accepted)
            }
        )
    );

    let completions = [
        events.agent(run_id, completed(&first_decision.to_string())),
        events.agent(run_id, completed(&unrequested_decision.to_string())),
        events.agent(run_id, completed(NOT_A_UUID)),
    ];
    for completion in &completions {
        assert!(apply_checking_the_answer(&mut facts, completion));
    }
    assert_eq!(
        facts,
        RunFacts::from_parts(
            plain_session(),
            RunDetails {
                status: RunStatus::Running,
                latest_event: SessionEventRef::from(&completions[2]),
                pending_approvals: vec![second_decision],
                ..details_at_acceptance(run_id, &accepted)
            }
        )
    );
}

/// Each running figure is the highest recorded so far, and the ending's
/// billed figure replaces it, even where it is lower.
#[test]
fn running_usage_keeps_each_highest_figure_and_the_ending_sets_the_final_one() {
    let run_id = RunId::mint();
    let mut events = SessionEvents::on(plain_session().id());
    let accepted = events.lifecycle(run_id, accepted_event());
    let started = events.lifecycle(run_id, started_event());
    let first_turn = events.agent(run_id, usage_recorded(usage(10, 5, 15)));
    let second_turn = events.agent(run_id, usage_recorded(usage(30, 8, 38)));
    let stale_tally = events.agent(run_id, usage_recorded(usage(20, 12, 32)));
    let finished = events.lifecycle(
        run_id,
        LifecycleEvent::Finished {
            usage: usage(25, 10, 35),
        },
    );

    let mut facts = facts_from_events(&[accepted.clone(), started, first_turn.clone()]);
    assert_eq!(
        facts,
        RunFacts::from_parts(
            plain_session(),
            RunDetails {
                status: RunStatus::Running,
                usage: usage(10, 5, 15),
                latest_event: SessionEventRef::from(&first_turn),
                ..details_at_acceptance(run_id, &accepted)
            }
        )
    );

    assert!(apply_checking_the_answer(&mut facts, &second_turn));
    assert!(apply_checking_the_answer(&mut facts, &stale_tally));
    assert_eq!(
        facts,
        RunFacts::from_parts(
            plain_session(),
            RunDetails {
                status: RunStatus::Running,
                usage: usage(30, 12, 38),
                latest_event: SessionEventRef::from(&stale_tally),
                ..details_at_acceptance(run_id, &accepted)
            }
        ),
        "a lower figure raises nothing, and a higher one beside it still counts"
    );

    assert!(apply_checking_the_answer(&mut facts, &finished));
    assert_eq!(
        facts,
        RunFacts::from_parts(
            plain_session(),
            RunDetails {
                status: RunStatus::Finished,
                ended_at: Some(finished.at),
                usage: usage(25, 10, 35),
                latest_event: SessionEventRef::from(&finished),
                ..details_at_acceptance(run_id, &accepted)
            }
        ),
        "the ending's billed usage is final, even below the running figure"
    );
}

#[test]
fn an_ending_other_than_parked_clears_the_pending_approvals() {
    let endings = [
        (
            LifecycleEvent::Finished {
                usage: usage(3, 1, 4),
            },
            RunStatus::Finished,
        ),
        (
            LifecycleEvent::Failed {
                error: "boom".to_owned(),
                usage: usage(3, 1, 4),
            },
            RunStatus::Failed,
        ),
        (
            cancelled(CancelCause::Shutdown, usage(3, 1, 4)),
            RunStatus::Cancelled,
        ),
    ];
    for (ending, status) in endings {
        let run_id = RunId::mint();
        let mut events = SessionEvents::on(plain_session().id());
        let accepted = events.lifecycle(run_id, accepted_event());
        let started = events.lifecycle(run_id, started_event());
        let request = events.agent(run_id, requested(&DecisionId::generate().to_string()));
        let ending = events.lifecycle(run_id, ending);

        assert_eq!(
            facts_from_events(&[accepted.clone(), started, request, ending.clone()]),
            RunFacts::from_parts(
                plain_session(),
                RunDetails {
                    status,
                    ended_at: Some(ending.at),
                    usage: usage(3, 1, 4),
                    latest_event: SessionEventRef::from(&ending),
                    ..details_at_acceptance(run_id, &accepted)
                }
            ),
            "{status:?}"
        );
    }
}

// ---------------------------------------------------------------------------
// The start
// ---------------------------------------------------------------------------

#[test]
fn an_accepted_event_on_a_plain_session_starts_the_run_preparing() {
    let run_id = RunId::mint();
    let liveness = Liveness {
        policy: LivenessPolicy::Continue,
        grace: Duration::from_secs(30),
    };
    let mut events = SessionEvents::on(plain_session().id());
    let accepted = events.lifecycle(
        run_id,
        LifecycleEvent::Accepted {
            agent: "sre".to_owned(),
            liveness,
            lane: None,
            metadata: thread_metadata(),
            idempotency_key: Some("retry-1".parse().unwrap()),
            prompt: String::new(),
            prompt_author: None,
            history: Vec::new(),
            history_source: aura_events::run::HistorySource::Supplied,
            instructions: None,
            mcp_servers: Vec::new(),
            client_tools: Vec::new(),
            webhooks: Vec::new(),
        },
    );

    assert_eq!(
        RunFacts::from_accepted_event(&accepted).unwrap(),
        RunFacts::from_parts(
            plain_session(),
            RunDetails {
                run_id,
                agent: "sre".to_owned(),
                status: RunStatus::Preparing,
                liveness,
                started_at: accepted.at,
                ended_at: None,
                usage: TokenUsage::default(),
                first_event: SessionEventRef::from(&accepted),
                latest_event: SessionEventRef::from(&accepted),
                pending_approvals: Vec::new(),
                checkpoint: None,
                metadata: thread_metadata(),
                idempotency_key: Some("retry-1".parse().unwrap()),
            }
        )
    );
}

#[test]
fn an_accepted_event_on_a_lane_starts_the_run_on_that_lane() {
    let run_id = RunId::mint();
    let liveness = Liveness {
        policy: LivenessPolicy::Park,
        grace: Duration::from_secs(5),
    };
    let lane_session = RunSession::Lane(Lane::new(
        Conversation::new(SessionId::new("chat-1").unwrap()),
        LaneNumber::new(2).unwrap(),
    ));
    let mut events = SessionEvents::on(lane_session.id());
    let accepted = events.lifecycle(
        run_id,
        lane_session.accepted_event(
            "a:b",
            liveness,
            RunMetadata::default(),
            String::new(),
            None,
            Vec::new(),
            aura_events::run::HistorySource::Supplied,
            None,
            None,
            Vec::new(),
            Vec::new(),
            Vec::new(),
        ),
    );

    assert_eq!(
        RunFacts::from_accepted_event(&accepted).unwrap(),
        RunFacts::from_parts(
            lane_session,
            RunDetails {
                agent: "a:b".to_owned(),
                liveness,
                ..details_at_acceptance(run_id, &accepted)
            }
        )
    );
}

#[test]
fn an_event_other_than_accepted_starts_no_facts() {
    let run_id = RunId::mint();
    let mut events = SessionEvents::on(plain_session().id());
    for event in [
        events.lifecycle(run_id, started_event()),
        events.agent(run_id, text("4")),
        events.lifecycle(
            run_id,
            LifecycleEvent::Finished {
                usage: usage(1, 1, 2),
            },
        ),
    ] {
        assert_eq!(
            RunFacts::from_accepted_event(&event),
            Err(InvalidAcceptedEvent::NotAccepted),
            "{event:?}"
        );
    }
}

#[test]
fn an_accepted_event_that_names_no_run_starts_no_facts() {
    let mut events = SessionEvents::on(plain_session().id());
    let accepted = events.event(None, SessionEventPayload::Lifecycle(accepted_event()));

    assert_eq!(
        RunFacts::from_accepted_event(&accepted),
        Err(InvalidAcceptedEvent::NoRun)
    );
}

#[test]
fn an_accepted_event_naming_a_lane_past_the_cap_starts_no_facts() {
    let cap = u8::try_from(LANES_PER_CONVERSATION).unwrap();
    let mut events = SessionEvents::on(SessionId::new(format!("chat-1:{cap}")).unwrap());
    let accepted = events.lifecycle(
        RunId::mint(),
        LifecycleEvent::Accepted {
            agent: AGENT.to_owned(),
            liveness: Liveness::default(),
            lane: Some(ChatLane {
                chat: SessionId::new("chat-1").unwrap(),
                number: cap,
            }),
            metadata: RunMetadata::default(),
            idempotency_key: None,
            prompt: String::new(),
            prompt_author: None,
            history: Vec::new(),
            history_source: aura_events::run::HistorySource::Supplied,
            instructions: None,
            mcp_servers: Vec::new(),
            client_tools: Vec::new(),
            webhooks: Vec::new(),
        },
    );

    assert_eq!(
        RunFacts::from_accepted_event(&accepted),
        Err(InvalidAcceptedEvent::LaneOutOfRange(LaneOutOfRange(cap)))
    );
}

/// The lane is rebuilt from the event's chat id and lane number, and its
/// session id must be the envelope's.
#[test]
fn an_accepted_event_naming_a_lane_of_another_session_starts_no_facts() {
    let lane_two = ChatLane {
        chat: SessionId::new("chat-1").unwrap(),
        number: 2,
    };
    let lane_of = |chat: &str, number: u8| {
        Lane::new(
            Conversation::new(SessionId::new(chat).unwrap()),
            LaneNumber::new(number).unwrap(),
        )
        .session_id()
    };
    let cases = [
        SessionId::new("sess-1").unwrap(),
        lane_of("chat-1", 1),
        lane_of("chat-2", 2),
    ];
    for envelope_session in cases {
        let mut events = SessionEvents::on(envelope_session.clone());
        let accepted = events.lifecycle(
            RunId::mint(),
            LifecycleEvent::Accepted {
                agent: AGENT.to_owned(),
                liveness: Liveness::default(),
                lane: Some(lane_two.clone()),
                metadata: RunMetadata::default(),
                idempotency_key: None,
                prompt: String::new(),
                prompt_author: None,
                history: Vec::new(),
                history_source: aura_events::run::HistorySource::Supplied,
                instructions: None,
                mcp_servers: Vec::new(),
                client_tools: Vec::new(),
                webhooks: Vec::new(),
            },
        );

        assert_eq!(
            RunFacts::from_accepted_event(&accepted),
            Err(InvalidAcceptedEvent::LaneSessionMismatch {
                lane_session: lane_of("chat-1", 2),
                event_session: envelope_session.clone(),
            }),
            "an `Accepted` on {envelope_session}"
        );
    }
}

// ---------------------------------------------------------------------------
// Events that change nothing
// ---------------------------------------------------------------------------

#[test]
fn an_event_of_another_session_naming_the_run_changes_nothing() {
    let run_id = RunId::mint();
    let mut events = SessionEvents::on(plain_session().id());
    let accepted = events.lifecycle(run_id, accepted_event());
    let mut other_session_events = SessionEvents::on(SessionId::new("sess-2").unwrap());
    let at_acceptance =
        RunFacts::from_parts(plain_session(), details_at_acceptance(run_id, &accepted));

    let mut facts = RunFacts::from_accepted_event(&accepted).unwrap();
    for event in [
        other_session_events.lifecycle(run_id, started_event()),
        other_session_events.lifecycle(run_id, stop_requested(CancelCause::External)),
        other_session_events.agent(run_id, usage_recorded(usage(9, 9, 18))),
        other_session_events.lifecycle(
            run_id,
            LifecycleEvent::Finished {
                usage: usage(9, 9, 18),
            },
        ),
    ] {
        assert!(!apply_checking_the_answer(&mut facts, &event), "{event:?}");
    }
    assert_eq!(facts, at_acceptance);
}

#[test]
fn an_event_naming_another_run_or_no_run_changes_nothing() {
    let run_id = RunId::mint();
    let other_run = RunId::mint();
    let mut events = SessionEvents::on(plain_session().id());
    let accepted = events.lifecycle(run_id, accepted_event());
    let at_acceptance =
        RunFacts::from_parts(plain_session(), details_at_acceptance(run_id, &accepted));

    let mut facts = RunFacts::from_accepted_event(&accepted).unwrap();
    for event in [
        events.lifecycle(other_run, started_event()),
        events.agent(other_run, requested(&DecisionId::generate().to_string())),
        events.lifecycle(
            other_run,
            LifecycleEvent::Failed {
                error: "boom".to_owned(),
                usage: usage(1, 1, 2),
            },
        ),
        events.event(
            None,
            SessionEventPayload::Lifecycle(LifecycleEvent::ObserverAttached {
                observer: observer(),
                claim_token_hash: None,
            }),
        ),
    ] {
        assert!(!apply_checking_the_answer(&mut facts, &event), "{event:?}");
    }
    assert_eq!(facts, at_acceptance);
}

#[test]
fn a_later_accepted_event_changes_nothing() {
    let run_id = RunId::mint();
    let mut events = SessionEvents::on(plain_session().id());
    let accepted = events.lifecycle(run_id, accepted_event());
    let started = events.lifecycle(run_id, started_event());
    let later_accepted = events.lifecycle(
        run_id,
        LifecycleEvent::Accepted {
            agent: "sre".to_owned(),
            liveness: Liveness {
                policy: LivenessPolicy::Continue,
                grace: Duration::from_secs(30),
            },
            lane: None,
            metadata: thread_metadata(),
            idempotency_key: None,
            prompt: String::new(),
            prompt_author: None,
            history: Vec::new(),
            history_source: aura_events::run::HistorySource::Supplied,
            instructions: None,
            mcp_servers: Vec::new(),
            client_tools: Vec::new(),
            webhooks: Vec::new(),
        },
    );

    let mut facts = facts_from_events(&[accepted.clone(), started.clone()]);
    assert!(!apply_checking_the_answer(&mut facts, &later_accepted));
    assert_eq!(
        facts,
        RunFacts::from_parts(
            plain_session(),
            RunDetails {
                status: RunStatus::Running,
                latest_event: SessionEventRef::from(&started),
                ..details_at_acceptance(run_id, &accepted)
            }
        )
    );
}

#[test]
fn a_started_event_keeps_the_agent_and_liveness_of_the_accepted() {
    let run_id = RunId::mint();
    let mut events = SessionEvents::on(plain_session().id());
    let accepted = events.lifecycle(run_id, accepted_event());
    let started = events.lifecycle(
        run_id,
        LifecycleEvent::Started {
            agent: "sre".to_owned(),
            prompt: "q".to_owned(),
            timeout: Some(Duration::from_secs(60)),
            liveness: Liveness {
                policy: LivenessPolicy::Park,
                grace: Duration::from_secs(10),
            },
        },
    );

    assert_eq!(
        facts_from_events(&[accepted.clone(), started.clone()]),
        RunFacts::from_parts(
            plain_session(),
            RunDetails {
                status: RunStatus::Running,
                latest_event: SessionEventRef::from(&started),
                ..details_at_acceptance(run_id, &accepted)
            }
        )
    );
}

#[test]
fn no_event_after_the_ending_changes_the_facts() {
    let run_id = RunId::mint();
    let mut events = SessionEvents::on(plain_session().id());
    let accepted = events.lifecycle(run_id, accepted_event());
    let started = events.lifecycle(run_id, started_event());
    let finished = events.lifecycle(
        run_id,
        LifecycleEvent::Finished {
            usage: usage(4, 2, 6),
        },
    );
    let finished_facts = RunFacts::from_parts(
        plain_session(),
        RunDetails {
            status: RunStatus::Finished,
            ended_at: Some(finished.at),
            usage: usage(4, 2, 6),
            latest_event: SessionEventRef::from(&finished),
            ..details_at_acceptance(run_id, &accepted)
        },
    );

    let mut facts = facts_from_events(&[accepted.clone(), started, finished]);
    assert_eq!(facts, finished_facts);
    for event in [
        events.lifecycle(run_id, started_event()),
        events.lifecycle(run_id, stop_requested(CancelCause::External)),
        events.agent(run_id, usage_recorded(usage(40, 20, 60))),
        events.agent(run_id, requested(&DecisionId::generate().to_string())),
        events.lifecycle(
            run_id,
            LifecycleEvent::ObserverAttached {
                observer: observer(),
                claim_token_hash: None,
            },
        ),
        events.agent(run_id, text("late")),
        events.lifecycle(
            run_id,
            LifecycleEvent::Failed {
                error: "boom".to_owned(),
                usage: usage(40, 20, 60),
            },
        ),
        events.lifecycle(
            run_id,
            LifecycleEvent::Parked {
                checkpoint: CheckpointRef::new("run:late").unwrap(),
                decision_ids: vec![DecisionId::generate().to_string()],
                usage: usage(40, 20, 60),
            },
        ),
    ] {
        assert!(!apply_checking_the_answer(&mut facts, &event), "{event:?}");
    }
    assert_eq!(facts, finished_facts);
}

// ---------------------------------------------------------------------------
// The newest event, and what `apply` answers
// ---------------------------------------------------------------------------

/// Every event of the run becomes its newest event, including observer
/// events, `ClaimsExhausted`, the agent's `RunParked` and events this build
/// does not know. The first event and the start time stay the `Accepted`'s.
#[test]
fn every_event_of_the_run_becomes_its_newest_event() {
    let run_id = RunId::mint();
    let mut events = SessionEvents::on(plain_session().id());
    let accepted = events.lifecycle(run_id, accepted_event());
    let started = events.lifecycle(run_id, started_event());
    let later_events = [
        events.lifecycle(
            run_id,
            LifecycleEvent::ObserverAttached {
                observer: observer(),
                claim_token_hash: None,
            },
        ),
        events.lifecycle(
            run_id,
            LifecycleEvent::ObserverDetached {
                observer: observer(),
                because: DetachCause::Released,
            },
        ),
        events.lifecycle(run_id, LifecycleEvent::ClaimsExhausted),
        events.lifecycle(
            run_id,
            LifecycleEvent::LivenessDecided {
                policy: LivenessPolicy::Continue,
            },
        ),
        events.lifecycle(run_id, LifecycleEvent::Unknown),
        events.agent(run_id, text("4")),
        events.agent(
            run_id,
            AgentEventPayload::RunParked {
                run_id: run_id.to_string(),
                decision_ids: vec![DecisionId::generate().to_string()],
                expires_at: "2026-12-04T00:00:00Z".to_owned(),
                iteration: 1,
            },
        ),
        events.agent(run_id, AgentEventPayload::Unknown),
    ];

    let mut facts = facts_from_events(&[accepted.clone(), started]);
    for event in &later_events {
        assert!(apply_checking_the_answer(&mut facts, event), "{event:?}");
        assert_eq!(
            facts,
            RunFacts::from_parts(
                plain_session(),
                RunDetails {
                    status: RunStatus::Running,
                    latest_event: SessionEventRef::from(event),
                    ..details_at_acceptance(run_id, &accepted)
                }
            ),
            "{event:?}"
        );
    }
}

/// An event applied a second time changes nothing the first did not, so
/// `apply` answers `false` for it.
#[test]
fn apply_answers_whether_the_facts_changed() {
    let run_id = RunId::mint();
    let mut events = SessionEvents::on(plain_session().id());
    let accepted = events.lifecycle(run_id, accepted_event());
    let started = events.lifecycle(run_id, started_event());
    let request = events.agent(run_id, requested(&DecisionId::generate().to_string()));
    let other_run_event = events.lifecycle(RunId::mint(), started_event());

    let mut facts = RunFacts::from_accepted_event(&accepted).unwrap();
    assert!(facts.apply(&started), "`Started` changes the status");
    assert!(!facts.apply(&started), "the same `Started` again");
    assert!(facts.apply(&request), "a request adds an approval");
    assert!(!facts.apply(&request), "the same request again");
    assert!(!facts.apply(&other_run_event), "another run's event");
    assert!(!facts.apply(&accepted), "the run's own `Accepted` again");
}

/// An event numbered at or below the run's newest changes nothing: a request
/// arriving after its own completion does not make the approval pending
/// again, and an older observer event does not move the newest event back.
#[test]
fn an_event_older_than_the_runs_newest_changes_nothing() {
    let run_id = RunId::mint();
    let decision = DecisionId::generate();
    let mut events = SessionEvents::on(plain_session().id());
    let accepted = events.lifecycle(run_id, accepted_event());
    let attach = events.lifecycle(
        run_id,
        LifecycleEvent::ObserverAttached {
            observer: observer(),
            claim_token_hash: None,
        },
    );
    let request = events.agent(run_id, requested(&decision.to_string()));
    let completion = events.agent(run_id, completed(&decision.to_string()));

    let mut facts = facts_from_events(&[
        accepted.clone(),
        attach.clone(),
        request.clone(),
        completion.clone(),
    ]);
    let after_completion = facts.clone();
    assert!(
        !apply_checking_the_answer(&mut facts, &request),
        "the request again, after its completion"
    );
    assert!(
        !apply_checking_the_answer(&mut facts, &attach),
        "an older observer event"
    );
    assert_eq!(facts, after_completion);
    assert_eq!(facts.run().latest_event, SessionEventRef::from(&completion));
    assert!(facts.run().pending_approvals.is_empty());
}

/// A run's ending applies whenever the facts carry none, whatever its
/// number: a recovered ending at number 1, on a journal numbered from 1
/// again, ends a run whose newest event was number 3.
#[test]
fn an_ending_from_a_journal_numbered_again_ends_the_run() {
    let run_id = RunId::mint();
    let mut events = SessionEvents::on(plain_session().id());
    let accepted = events.lifecycle(run_id, accepted_event());
    let started = events.lifecycle(run_id, started_event());
    let text = events.agent(run_id, text("partial"));
    let mut renumbered_events = SessionEvents::on(plain_session().id());
    let recovered_ending = renumbered_events.lifecycle(
        run_id,
        LifecycleEvent::Failed {
            error: "the session's journal refused the run's events".to_owned(),
            usage: usage(0, 0, 0),
        },
    );
    assert!(recovered_ending.seq < text.seq);

    let mut facts = facts_from_events(&[accepted.clone(), started, text]);
    assert!(apply_checking_the_answer(&mut facts, &recovered_ending));
    assert_eq!(
        facts,
        RunFacts::from_parts(
            plain_session(),
            RunDetails {
                status: RunStatus::Failed,
                ended_at: Some(recovered_ending.at),
                latest_event: SessionEventRef::from(&recovered_ending),
                ..details_at_acceptance(run_id, &accepted)
            }
        )
    );
}

/// The fold judges which event is newer by its number, not its id. Ids sort
/// by when one process minted them, so ids from writers in different
/// processes need not sort in journal order. A request whose id is later
/// than its completion's, but whose number is lower, does not make the
/// approval pending again when it arrives late.
#[test]
fn a_late_event_with_a_later_id_but_a_lower_number_changes_nothing() {
    let run_id = RunId::mint();
    let decision = DecisionId::generate();
    let mut events = SessionEvents::on(plain_session().id());
    let accepted = events.lifecycle(run_id, accepted_event());
    let mut request = events.agent(run_id, requested(&decision.to_string()));
    let mut completion = events.agent(run_id, completed(&decision.to_string()));
    std::mem::swap(&mut request.id, &mut completion.id);
    assert!(request.seq < completion.seq);
    assert!(request.id > completion.id);

    let mut facts = facts_from_events(&[accepted, request.clone(), completion.clone()]);
    let after_completion = facts.clone();
    assert!(!apply_checking_the_answer(&mut facts, &request));
    assert_eq!(facts, after_completion);
    assert_eq!(facts.run().latest_event, SessionEventRef::from(&completion));
    assert!(facts.run().pending_approvals.is_empty());
}
