//! A run's facts as the run store keeps them: which run it is, where it
//! stands, and what it has cost.
//!
//! Observers read a run's events from the session's journal. The facts answer
//! questions about a run without replaying those events, and are built from
//! those events alone, by the fold in `fold.rs`: the journal's append applies
//! each event of the run to them, and nothing else writes them.

mod fold;

use aura_events::run::{CheckpointRef, Liveness, SessionEventRef};
use aura_events::{RunId, SessionId, Timestamp, TokenUsage};
use serde::{Deserialize, Serialize};

use crate::conversation::{Conversation, Lane, RunSession};
use crate::hitl::DecisionId;

pub(crate) use fold::decision_id_from_event_text;

/// The most runs a default [`RunFilter`] lists.
pub const DEFAULT_RUN_LIST_LIMIT: usize = 100;

/// What is known about one run, built from the session events that name it:
/// the session it is on, and the run.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct RunFacts {
    session: RunSession,
    run: RunDetails,
}

/// A run apart from the session it is on, as its events give it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct RunDetails {
    pub run_id: RunId,
    /// The agent that runs, by its `Config::agent_id`.
    pub agent: String,
    pub status: RunStatus,
    pub liveness: Liveness,
    /// The time of the run's `Accepted` event.
    pub started_at: Timestamp,
    /// The time of the run's terminal event.
    pub ended_at: Option<Timestamp>,
    /// Cumulative provider-billed tokens across every turn of the run.
    pub usage: TokenUsage,
    /// The run's `Accepted` event.
    pub first_event: SessionEventRef,
    /// The run's newest event.
    pub latest_event: SessionEventRef,
    /// Approvals the run is waiting on.
    pub pending_approvals: Vec<DecisionId>,
    /// Where a parked run's checkpoint is.
    pub checkpoint: Option<CheckpointRef>,
    /// The run this one continues.
    pub continues: Option<RunId>,
}

impl RunFacts {
    /// The session the run is on.
    pub fn session(&self) -> &RunSession {
        &self.session
    }

    /// The run, apart from the session it is on.
    pub fn run(&self) -> &RunDetails {
        &self.run
    }

    /// The id of the session the run is on. For a run on a lane, this is
    /// the lane's session id, not the chat id.
    pub fn session_id(&self) -> SessionId {
        self.session.id()
    }

    /// The conversation's lane the run is on, if it is on one.
    pub fn lane(&self) -> Option<&Lane> {
        self.session.lane()
    }

    /// Facts made from the given session and run, for a test that needs
    /// facts no journal gave.
    #[cfg(test)]
    pub(crate) fn from_parts(session: RunSession, run: RunDetails) -> Self {
        Self { session, run }
    }
}

/// Where a run stands.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RunStatus {
    /// Accepted; its agent is being prepared.
    Preparing,
    Running,
    /// Asked to stop, and not yet ended.
    Stopping,
    Finished,
    Failed,
    Cancelled,
    /// Stopped, and can be resumed from its checkpoint.
    Parked,
}

impl RunStatus {
    /// Whether the run has ended: finished, failed, cancelled, or parked.
    pub fn is_terminal(self) -> bool {
        match self {
            Self::Preparing | Self::Running | Self::Stopping => false,
            Self::Finished | Self::Failed | Self::Cancelled | Self::Parked => true,
        }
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
        let waiting = !facts.run().pending_approvals.is_empty();
        self.session
            .as_ref()
            .is_none_or(|session| match facts.session() {
                RunSession::Plain(id) => id == session,
                RunSession::Lane(lane) => lane.session_id() == *session,
            })
            && self.conversation.as_ref().is_none_or(|conversation| {
                facts
                    .lane()
                    .is_some_and(|lane| lane.conversation() == conversation)
            })
            && self
                .status
                .is_none_or(|status| status == facts.run().status)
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
    fn only_preparing_running_and_stopping_are_live() {
        use RunStatus::*;
        for status in [Preparing, Running, Stopping] {
            assert!(!status.is_terminal(), "{status:?}");
        }
        for status in [Finished, Failed, Cancelled, Parked] {
            assert!(status.is_terminal(), "{status:?}");
        }
    }

    /// Facts serialize with their session and their run. Nothing reads them
    /// back, since only the fold builds facts.
    #[test]
    fn facts_serialize_to_json() {
        let details = |status| RunDetails {
            run_id: RunId::mint(),
            agent: "math".to_owned(),
            status,
            liveness: Liveness::default(),
            started_at: Timestamp::from_unix_millis(10),
            ended_at: Some(Timestamp::from_unix_millis(20)),
            usage: TokenUsage::default(),
            first_event: SessionEventRef {
                id: SessionEventId::mint(),
                seq: SequenceNumber::FIRST,
            },
            latest_event: SessionEventRef {
                id: SessionEventId::mint(),
                seq: SequenceNumber::FIRST.next(),
            },
            pending_approvals: vec![DecisionId::generate()],
            checkpoint: Some(CheckpointRef::new("run:abc").unwrap()),
            continues: Some(RunId::mint()),
        };
        let on_lane = RunFacts::from_parts(
            RunSession::Lane(Lane::new(
                Conversation::new(SessionId::new("chat-1").unwrap(), "math"),
                LaneNumber::new(2).unwrap(),
            )),
            details(RunStatus::Parked),
        );
        let json = serde_json::to_string(&on_lane).unwrap();
        assert!(json.contains(r#""status":"parked""#), "{json}");
        assert!(json.contains(r#""session":{"lane":"#), "{json}");

        let on_session = RunFacts::from_parts(
            RunSession::Plain(SessionId::new("sess-1").unwrap()),
            details(RunStatus::Stopping),
        );
        let json = serde_json::to_string(&on_session).unwrap();
        assert!(json.contains(r#""session":{"plain":"sess-1"}"#), "{json}");
        assert!(json.contains(r#""status":"stopping""#), "{json}");
    }
}
