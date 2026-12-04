//! A run's facts as the run store keeps them: which run it is, where it
//! stands, and what it has cost.
//!
//! Observers read a run's events from the session's journal. The facts answer
//! questions about a run without replaying those events. The runtime writes
//! them as the run progresses, and they are never rebuilt from the journal.

use aura_events::run::{CheckpointRef, Liveness, SessionEventRef};
use aura_events::{RunId, SessionId, Timestamp, TokenUsage};
use serde::{Deserialize, Serialize};

use crate::conversation::{Conversation, Lane, RunSession};
use crate::hitl::DecisionId;

/// The most runs a default [`RunFilter`] lists.
pub const DEFAULT_RUN_LIST_LIMIT: usize = 100;

/// What is known about one run: the session it is on, and the run.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct RunFacts {
    /// The session the run is on.
    pub session: RunSession,
    pub run: RunDetails,
}

/// A run, apart from the session it is on.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct RunDetails {
    pub run_id: RunId,
    /// The agent that runs, by its `Config::agent_id`.
    pub agent: String,
    pub status: RunStatus,
    pub liveness: Liveness,
    /// When the runtime accepted the run.
    pub started_at: Timestamp,
    pub ended_at: Option<Timestamp>,
    /// Cumulative provider-billed tokens across every turn of the run.
    pub usage: TokenUsage,
    /// The run's `Started` event.
    pub first_event: Option<SessionEventRef>,
    /// The run's newest event.
    pub latest_event: Option<SessionEventRef>,
    /// Approvals the run is waiting on.
    pub pending_approvals: Vec<DecisionId>,
    /// Where a parked run's checkpoint is.
    pub checkpoint: Option<CheckpointRef>,
    /// The run this one continues.
    pub continues: Option<RunId>,
}

impl RunFacts {
    /// The id of the session the run is on. For a run on a lane, this is
    /// the lane's session id, not the chat id.
    pub fn session_id(&self) -> SessionId {
        self.session.id()
    }

    /// The conversation's lane the run is on, if it is on one.
    pub fn lane(&self) -> Option<&Lane> {
        self.session.lane()
    }
}

/// Where a run stands.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RunStatus {
    /// Accepted; its agent is being prepared.
    Preparing,
    Running,
    Finished,
    Failed,
    Cancelled,
    /// Stopped, and can be resumed from its checkpoint.
    Parked,
}

impl RunStatus {
    /// Whether the run has ended: finished, failed, cancelled, or parked.
    pub fn is_terminal(self) -> bool {
        !matches!(self, Self::Preparing | Self::Running)
    }
}

/// Which runs a listing returns.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RunFilter {
    pub session: Option<SessionId>,
    /// The conversation whose lanes the run was on.
    pub conversation: Option<Conversation>,
    pub status: Option<RunStatus>,
    /// Whether the run is waiting on an approval.
    pub pending_approval: Option<bool>,
    /// The most runs to return.
    pub limit: usize,
    /// The last run id of the previous page.
    pub after: Option<RunId>,
}

impl Default for RunFilter {
    fn default() -> Self {
        Self {
            session: None,
            conversation: None,
            status: None,
            pending_approval: None,
            limit: DEFAULT_RUN_LIST_LIMIT,
            after: None,
        }
    }
}

impl RunFilter {
    /// Whether `facts` is a run this filter selects, ignoring `limit` and
    /// `after`, which select a page rather than a run.
    pub fn matches(&self, facts: &RunFacts) -> bool {
        let waiting = !facts.run.pending_approvals.is_empty();
        self.session
            .as_ref()
            .is_none_or(|session| match &facts.session {
                RunSession::Plain(id) => id == session,
                RunSession::Lane(lane) => lane.session_id() == *session,
            })
            && self.conversation.as_ref().is_none_or(|conversation| {
                facts
                    .lane()
                    .is_some_and(|lane| lane.conversation() == conversation)
            })
            && self.status.is_none_or(|status| status == facts.run.status)
            && self
                .pending_approval
                .is_none_or(|pending| pending == waiting)
    }
}

#[cfg(test)]
mod tests {
    use aura_events::{SequenceNumber, SessionEventId};

    use super::*;
    use crate::conversation::LaneNumber;

    #[test]
    fn only_preparing_and_running_are_live() {
        use RunStatus::*;
        for status in [Preparing, Running] {
            assert!(!status.is_terminal(), "{status:?}");
        }
        for status in [Finished, Failed, Cancelled, Parked] {
            assert!(status.is_terminal(), "{status:?}");
        }
    }

    #[test]
    fn facts_round_trip_through_json() {
        let facts = RunFacts {
            session: RunSession::Lane(Lane::new(
                Conversation::new(SessionId::new("chat-1").unwrap(), "math").unwrap(),
                LaneNumber::new(2).unwrap(),
            )),
            run: RunDetails {
                run_id: RunId::mint(),
                agent: "math".to_owned(),
                status: RunStatus::Parked,
                liveness: Liveness::default(),
                started_at: Timestamp::from_unix_millis(10),
                ended_at: Some(Timestamp::from_unix_millis(20)),
                usage: TokenUsage::default(),
                first_event: Some(SessionEventRef {
                    id: SessionEventId::mint(),
                    seq: SequenceNumber::FIRST,
                }),
                latest_event: Some(SessionEventRef {
                    id: SessionEventId::mint(),
                    seq: SequenceNumber::FIRST.next(),
                }),
                pending_approvals: vec![DecisionId::generate()],
                checkpoint: Some(CheckpointRef::new("run:abc").unwrap()),
                continues: Some(RunId::mint()),
            },
        };

        let json = serde_json::to_string(&facts).unwrap();
        assert_eq!(serde_json::from_str::<RunFacts>(&json).unwrap(), facts);
        assert!(json.contains(r#""status":"parked""#), "{json}");

        let on_session = RunFacts {
            session: RunSession::Plain(SessionId::new("sess-1").unwrap()),
            ..facts
        };
        let json = serde_json::to_string(&on_session).unwrap();
        assert_eq!(serde_json::from_str::<RunFacts>(&json).unwrap(), on_session);
        assert!(json.contains(r#""session":{"plain":"sess-1"}"#), "{json}");
    }
}
