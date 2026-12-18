//! A session's state as callers see it. It is worked out from a run's facts
//! when asked for, and is never stored or emitted.

use serde::{Deserialize, Serialize};

use crate::hitl::DecisionId;
use crate::session_store::RunStatus;

/// Where a session stands.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum AgentState {
    /// The session's agent is being prepared for a run.
    Preparing,
    /// A run is executing.
    Running,
    /// A run is waiting on something outside the model.
    Blocked { on: BlockReason },
    /// A run is ending after a stop.
    Stopping,
    /// The last run parked, and can be resumed.
    Parked,
    /// No run is executing.
    Done,
}

impl AgentState {
    /// A session's state, worked out from its newest run's status and
    /// pending approvals. The first case that applies wins:
    ///
    /// - the run parked: `Parked`
    /// - the run ended any other way: `Done`
    /// - the run is stopping: `Stopping`
    /// - the run's agent is being prepared: `Preparing`
    /// - the run is queued: `Running`, since a run ahead of it on the
    ///   session has not ended
    /// - the run waits on approvals: `Blocked`
    /// - otherwise: `Running`
    pub fn from_run(status: RunStatus, pending_approvals: Vec<DecisionId>) -> Self {
        match status {
            RunStatus::Parked => Self::Parked,
            RunStatus::Finished | RunStatus::Failed | RunStatus::Cancelled => Self::Done,
            RunStatus::Stopping => Self::Stopping,
            RunStatus::Preparing => Self::Preparing,
            RunStatus::Queued => Self::Running,
            RunStatus::Running if !pending_approvals.is_empty() => Self::Blocked {
                on: BlockReason::Approval {
                    decisions: pending_approvals,
                },
            },
            RunStatus::Running => Self::Running,
        }
    }

    /// Whether a run is live in this state.
    pub fn has_live_run(&self) -> bool {
        match self {
            Self::Preparing | Self::Running | Self::Blocked { .. } | Self::Stopping => true,
            Self::Parked | Self::Done => false,
        }
    }

    pub fn kind(&self) -> AgentStateKind {
        match self {
            Self::Preparing => AgentStateKind::Preparing,
            Self::Running => AgentStateKind::Running,
            Self::Blocked { .. } => AgentStateKind::Blocked,
            Self::Stopping => AgentStateKind::Stopping,
            Self::Parked => AgentStateKind::Parked,
            Self::Done => AgentStateKind::Done,
        }
    }
}

/// An [`AgentState`] without its details.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AgentStateKind {
    Preparing,
    Running,
    Blocked,
    Stopping,
    Parked,
    Done,
}

/// What a blocked run is waiting on.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum BlockReason {
    /// Human decisions on gated tool calls.
    Approval { decisions: Vec<DecisionId> },
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Each row is a run status, then the state a run with that status has
    /// without pending approvals and with them.
    #[test]
    fn every_run_status_reads_its_state_with_and_without_approvals() {
        let decision = DecisionId::generate();
        let blocked = AgentState::Blocked {
            on: BlockReason::Approval {
                decisions: vec![decision],
            },
        };
        let table = [
            (
                RunStatus::Preparing,
                [AgentState::Preparing, AgentState::Preparing],
            ),
            (
                RunStatus::Queued,
                [AgentState::Running, AgentState::Running],
            ),
            (RunStatus::Running, [AgentState::Running, blocked]),
            (
                RunStatus::Stopping,
                [AgentState::Stopping, AgentState::Stopping],
            ),
            (RunStatus::Parked, [AgentState::Parked, AgentState::Parked]),
            (RunStatus::Finished, [AgentState::Done, AgentState::Done]),
            (RunStatus::Failed, [AgentState::Done, AgentState::Done]),
            (RunStatus::Cancelled, [AgentState::Done, AgentState::Done]),
        ];
        for (status, [state_without_approvals, state_with_approvals]) in table {
            for (pending_approvals, state) in [
                (Vec::new(), state_without_approvals),
                (vec![decision], state_with_approvals),
            ] {
                assert_eq!(
                    AgentState::from_run(status, pending_approvals.clone()),
                    state,
                    "{status:?}, approvals: {pending_approvals:?}"
                );
            }
        }
    }

    #[test]
    fn states_serialize_with_their_tags() {
        let id = DecisionId::generate();
        let blocked = AgentState::Blocked {
            on: BlockReason::Approval {
                decisions: vec![id],
            },
        };

        assert_eq!(
            serde_json::to_value(&blocked).unwrap(),
            serde_json::json!({
                "state": "blocked",
                "on": { "kind": "approval", "decisions": [id.to_string()] },
            })
        );
        assert_eq!(
            serde_json::to_value(AgentState::Done).unwrap(),
            serde_json::json!({ "state": "done" })
        );
    }

    #[test]
    fn stopping_serializes_as_its_tag_alone() {
        assert_eq!(
            serde_json::to_value(AgentState::Stopping).unwrap(),
            serde_json::json!({ "state": "stopping" })
        );
    }

    #[test]
    fn each_kind_parses_from_its_name() {
        for (name, kind) in [
            ("preparing", AgentStateKind::Preparing),
            ("running", AgentStateKind::Running),
            ("blocked", AgentStateKind::Blocked),
            ("stopping", AgentStateKind::Stopping),
            ("parked", AgentStateKind::Parked),
            ("done", AgentStateKind::Done),
        ] {
            assert_eq!(
                serde_json::from_value::<AgentStateKind>(serde_json::json!(name)).unwrap(),
                kind,
                "{name}"
            );
        }
    }

    #[test]
    fn a_name_that_is_no_kind_is_refused() {
        for name in ["runing", "Running", "STOPPING", ""] {
            assert!(
                serde_json::from_value::<AgentStateKind>(serde_json::json!(name)).is_err(),
                "{name:?}"
            );
        }
    }

    /// A state's tag on the wire is the name its kind parses from, so a
    /// client can filter by the `state` it reads.
    #[test]
    fn each_states_tag_parses_as_its_kind() {
        let states = [
            AgentState::Preparing,
            AgentState::Running,
            AgentState::Blocked {
                on: BlockReason::Approval {
                    decisions: vec![DecisionId::generate()],
                },
            },
            AgentState::Stopping,
            AgentState::Parked,
            AgentState::Done,
        ];
        for state in states {
            let tag = serde_json::to_value(&state).unwrap()["state"].clone();
            assert_eq!(
                serde_json::from_value::<AgentStateKind>(tag).unwrap(),
                state.kind(),
                "{state:?}"
            );
        }
    }
}
