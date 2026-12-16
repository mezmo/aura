//! Runs and sessions as the contract's `Run` and `Session` summaries.

use aura::RunSession;
use aura::runtime::{AgentState, BlockReason, ObserverCounts, RunSnapshot, SessionSnapshot};
use aura::session_store::{RunDetails, RunStatus};
use aura_events::run::SessionEventRef;
use aura_runtime_proto::aura::runtime::v1 as pb;
use buffa::MessageField;

use crate::contract_version::ContractVersion;
use aura_runtime_proto::contract_version::run_status_version;
use aura_runtime_proto::event_message::{count, liveness_policy, metadata_map, signed, usage};

/// The given run's summary as a client of the given contract version reads
/// it. A liveness policy this binary read as unknown is unspecified, and a
/// status newer than the client's version is [`status_for_client`]'s.
pub(crate) fn run(snapshot: &RunSnapshot, client: ContractVersion) -> pb::Run {
    // The pattern names every field and has no `..`, so a field added to
    // `RunDetails` fails the build here until the summary takes it or
    // ignores it with `_`.
    let RunDetails {
        run_id,
        agent,
        status,
        liveness,
        started_at,
        ended_at,
        usage: tokens,
        first_event,
        latest_event,
        pending_approvals,
        checkpoint,
        metadata,
        // The key is kept off every summary, as the HTTP routes keep it.
        idempotency_key: _,
    } = snapshot.facts().run();
    let session = snapshot.facts().session();
    pb::Run {
        run_id: run_id.to_string(),
        agent: agent.clone(),
        status: status_for_client(run_status(*status), client).into(),
        liveness: MessageField::some(pb::Liveness {
            policy: liveness_policy(liveness.policy)
                .unwrap_or(pb::LivenessPolicy::LIVENESS_POLICY_UNSPECIFIED)
                .into(),
            grace_ms: aura_events::duration_ms::whole_millis(liveness.grace),
            ..Default::default()
        }),
        started_at_unix_ms: signed(started_at.unix_millis()),
        ended_at_unix_ms: ended_at.map(|at| signed(at.unix_millis())),
        usage: usage(tokens),
        first_event: MessageField::some(event_ref(*first_event)),
        latest_event: MessageField::some(event_ref(*latest_event)),
        pending_approvals: pending_approvals.iter().map(ToString::to_string).collect(),
        session_id: session.id().to_string(),
        client_session_id: client_session_id(session),
        observers: MessageField::some(observers(snapshot.observers())),
        metadata: metadata_map(metadata),
        checkpoint: checkpoint.as_ref().map(ToString::to_string),
        ..Default::default()
    }
}

/// The given session's summary. A blocked session names the approvals it
/// waits on.
pub(crate) fn session(snapshot: &SessionSnapshot) -> pb::Session {
    let (state, blocked_on_decisions) = match snapshot.state() {
        AgentState::Preparing => (pb::SessionState::SESSION_STATE_PREPARING, Vec::new()),
        AgentState::Running => (pb::SessionState::SESSION_STATE_RUNNING, Vec::new()),
        AgentState::Blocked {
            on: BlockReason::Approval { decisions },
        } => (
            pb::SessionState::SESSION_STATE_BLOCKED,
            decisions.iter().map(ToString::to_string).collect(),
        ),
        AgentState::Stopping => (pb::SessionState::SESSION_STATE_STOPPING, Vec::new()),
        AgentState::Parked => (pb::SessionState::SESSION_STATE_PARKED, Vec::new()),
        AgentState::Done => (pb::SessionState::SESSION_STATE_DONE, Vec::new()),
    };
    pb::Session {
        session_id: snapshot.id().to_string(),
        client_session_id: client_session_id(snapshot.run_session()),
        agent: snapshot.agent().to_owned(),
        state: state.into(),
        current_run: snapshot.current_run().map(|run| run.to_string()),
        last_run: snapshot.last_ended_run().map(|run| run.to_string()),
        latest_event: snapshot.latest_event().map(event_ref).into(),
        observers: MessageField::some(observers(snapshot.observers())),
        blocked_on_decisions,
        ..Default::default()
    }
}

pub(crate) fn event_ref(event: SessionEventRef) -> pb::EventRef {
    pb::EventRef {
        id: event.id.to_string(),
        seq: event.seq.get(),
        ..Default::default()
    }
}

fn run_status(status: RunStatus) -> pb::RunStatus {
    match status {
        RunStatus::Preparing => pb::RunStatus::RUN_STATUS_PREPARING,
        RunStatus::Queued => pb::RunStatus::RUN_STATUS_QUEUED,
        RunStatus::Running => pb::RunStatus::RUN_STATUS_RUNNING,
        RunStatus::Stopping => pb::RunStatus::RUN_STATUS_STOPPING,
        RunStatus::Finished => pb::RunStatus::RUN_STATUS_FINISHED,
        RunStatus::Failed => pb::RunStatus::RUN_STATUS_FAILED,
        RunStatus::Cancelled => pb::RunStatus::RUN_STATUS_CANCELLED,
        RunStatus::Parked => pb::RunStatus::RUN_STATUS_PARKED,
    }
}

/// The given status, or for a client whose contract version predates it,
/// the nearest status that version has: a queued run is accepted and not
/// yet running, which a client of version 1 reads as preparing.
fn status_for_client(status: pb::RunStatus, client: ContractVersion) -> pb::RunStatus {
    if client.knows(run_status_version(status)) {
        return status;
    }
    match status {
        pb::RunStatus::RUN_STATUS_QUEUED => pb::RunStatus::RUN_STATUS_PREPARING,
        known_to_every_client => known_to_every_client,
    }
}

/// The id the client knows a session by: the chat id of the conversation
/// the session is a lane of, or `None` for a session that is not a
/// conversation's.
fn client_session_id(session: &RunSession) -> Option<String> {
    session
        .lane()
        .map(|lane| lane.conversation().chat().to_string())
}

fn observers(counts: ObserverCounts) -> pb::Observers {
    pb::Observers {
        collecting: count(counts.collecting),
        claiming: count(counts.claiming),
        present: count(counts.present),
        ..Default::default()
    }
}
