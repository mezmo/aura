//! Sessions and runs as callers outside the runtime read them. A snapshot is
//! a copy taken when it is asked for. It is never stored, and it does not
//! change afterwards.

use aura_events::run::{RunMetadata, SessionEventRef};
use aura_events::{RunId, SequenceNumber, SessionId};
use serde::Deserialize;

use crate::conversation::RunSession;
use crate::journal::Cursor;
use crate::session_store::{RunFacts, RunStatus, SessionStoreError};

use super::observe::ObserverCounts;
use super::record::RunRecord;
use super::state::{AgentState, AgentStateKind};

/// How many rows one page of a listing holds.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize)]
#[serde(from = "u32")]
pub struct PageLimit(u16);

impl PageLimit {
    pub const DEFAULT: Self = Self(100);
    pub const MAX: Self = Self(1000);

    /// The number of rows.
    pub fn get(self) -> usize {
        usize::from(self.0)
    }
}

impl Default for PageLimit {
    fn default() -> Self {
        Self::DEFAULT
    }
}

impl From<u32> for PageLimit {
    /// The given number of rows, raised to 1 when it is 0 and lowered to
    /// [`PageLimit::MAX`] when it is above that.
    fn from(rows: u32) -> Self {
        let rows = rows.clamp(1, u32::from(Self::MAX.0));
        Self(u16::try_from(rows).unwrap_or(Self::MAX.0))
    }
}

/// One session as a caller sees it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SessionSnapshot {
    run_session: RunSession,
    agent: String,
    state: AgentState,
    /// The session's newest run.
    newest_run: RunId,
    /// The newest run that ended among the session's runs older than its
    /// newest.
    previous_ended: Option<RunId>,
    latest_event: Option<SessionEventRef>,
    observers: ObserverCounts,
}

impl SessionSnapshot {
    /// The snapshot of a session whose newest run is the given one. The run
    /// session and the agent come from that run, and the state is what
    /// [`AgentState::from_run`] works out from it.
    ///
    /// The given previous ended run is the newest run that ended among the
    /// session's runs older than the newest one. If it is the newest run
    /// itself, it is dropped.
    pub(super) fn of(
        newest: RunFacts,
        previous_ended: Option<RunId>,
        latest_event: Option<SessionEventRef>,
        observers: ObserverCounts,
    ) -> Self {
        let run = newest.run();
        let run_id = run.run_id;
        Self {
            run_session: newest.session().clone(),
            agent: run.agent.clone(),
            state: AgentState::from_run(run.status, run.pending_approvals.clone()),
            newest_run: run_id,
            previous_ended: previous_ended.filter(|previous| *previous != run_id),
            latest_event,
            observers,
        }
    }

    /// The session's id. For a lane, this is the lane's session id, not the
    /// chat id.
    pub fn id(&self) -> SessionId {
        self.run_session.id()
    }

    /// The `RunSession` of the session's newest run.
    pub fn run_session(&self) -> &RunSession {
        &self.run_session
    }

    /// The agent of the session's newest run, by its `Config::agent_id`.
    pub fn agent(&self) -> &str {
        &self.agent
    }

    pub fn state(&self) -> &AgentState {
        &self.state
    }

    /// The run that is live on the session: its newest run, while the state
    /// is one with a live run.
    pub fn current_run(&self) -> Option<RunId> {
        self.state.has_live_run().then_some(self.newest_run)
    }

    /// The session's most recent ended run. That is its newest run once that
    /// run has ended. While the newest run is live, it is the run that ended
    /// before it.
    pub fn last_ended_run(&self) -> Option<RunId> {
        if self.state.has_live_run() {
            self.previous_ended
        } else {
            Some(self.newest_run)
        }
    }

    /// The newest event in the session's stream.
    pub fn latest_event(&self) -> Option<SessionEventRef> {
        self.latest_event
    }

    /// The observers attached to the session in this process.
    pub fn observers(&self) -> ObserverCounts {
        self.observers
    }
}

/// Where a snapshot's run was read from.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Source {
    /// The runtime's record of the run.
    Record,
    /// The run store.
    Store,
}

/// One run as a caller sees it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RunSnapshot {
    facts: RunFacts,
    observers: ObserverCounts,
    source: Source,
}

impl RunSnapshot {
    /// The snapshot of a run the runtime holds, with the facts its record
    /// has now, or `None` while it has none.
    pub(super) fn from_record(record: &RunRecord, observers: ObserverCounts) -> Option<Self> {
        Some(Self {
            facts: record.facts()?,
            observers,
            source: Source::Record,
        })
    }

    /// The snapshot of a run read from the run store.
    pub(super) fn from_store(facts: RunFacts, observers: ObserverCounts) -> Self {
        Self {
            facts,
            observers,
            source: Source::Store,
        }
    }

    pub fn facts(&self) -> &RunFacts {
        &self.facts
    }

    /// The observers attached to the run's session in this process.
    pub fn observers(&self) -> ObserverCounts {
        self.observers
    }

    /// The last of the run's events a reader is given, which ends any range
    /// of them:
    ///
    /// - `None` for a run read from its record that has not ended, since
    ///   the run has no last event yet. A reader follows it to the run's
    ///   terminal event.
    /// - For any other run, the newest event the snapshot shows. That
    ///   covers a run that has ended, and a run read from the store that
    ///   has not ended, which the snapshot shows as of that read.
    pub fn last_event_to_read(&self) -> Option<SessionEventRef> {
        let run = self.facts.run();
        match self.source {
            Source::Record if !run.status.is_terminal() => None,
            Source::Record | Source::Store => Some(run.latest_event),
        }
    }

    /// The range of the session's stream that holds the run's events a
    /// reader has not seen. Returns `None` when the reader has nothing of
    /// the run left to read.
    ///
    /// The given number is that of the last event the reader saw, when the
    /// session's journal has that event at that number. It is `None` for a
    /// reader that has seen nothing the journal has. The number can be past
    /// the run's own newest event, when the reader last saw an observer's
    /// event that came after it, and it is used as given.
    ///
    /// The range never starts before the run's `Accepted`, where a run
    /// begins. So a reader whose last event came before the run reads the
    /// run from its beginning and nothing of the runs before it.
    ///
    /// The range ends at [`last_event_to_read`](Self::last_event_to_read).
    /// A reader that has seen that event has nothing left to read of the
    /// run.
    pub fn events_after(&self, last_seen: Option<SequenceNumber>) -> Option<EventRange> {
        let first = self.facts.run().first_event.seq;
        let to = self.last_event_to_read();
        if let (Some(seen), Some(to)) = (last_seen, to)
            && seen >= to.seq
        {
            return None;
        }
        let from = match last_seen {
            Some(seen) if seen >= first => Cursor::After(seen),
            _ => Cursor::From(first),
        };
        Some(EventRange { from, to })
    }
}

/// A range of a session's stream.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct EventRange {
    /// Where the range starts.
    pub from: Cursor,
    /// The range's last event, which is part of the range.
    pub to: Option<SessionEventRef>,
}

/// Which sessions a listing returns.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct SessionQuery {
    pub state: Option<AgentStateKind>,
    /// The agent of the session's newest run, by its `Config::agent_id`.
    pub agent: Option<String>,
    /// The chat id of the conversation the session is a lane of.
    pub chat: Option<SessionId>,
    pub limit: PageLimit,
    /// The last session id of the previous page.
    pub after: Option<SessionId>,
}

/// Which runs a listing returns.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct RunQuery {
    pub session: Option<SessionId>,
    /// The chat id of the conversation the run's session is a lane of.
    pub chat: Option<SessionId>,
    pub status: Option<RunStatus>,
    /// Whether the run is waiting on an approval.
    pub pending_approval: Option<bool>,
    /// Pairs the run's metadata holds every one of.
    pub metadata: RunMetadata,
    pub limit: PageLimit,
    /// The last run id of the previous page.
    pub after: Option<RunId>,
}

/// One page of a session listing.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SessionPage {
    sessions: Vec<SessionSnapshot>,
    next: Option<SessionId>,
}

impl SessionPage {
    pub(super) fn new(sessions: Vec<SessionSnapshot>, next: Option<SessionId>) -> Self {
        Self { sessions, next }
    }

    pub fn sessions(&self) -> &[SessionSnapshot] {
        &self.sessions
    }

    /// The session id the next page starts after.
    pub fn next(&self) -> Option<&SessionId> {
        self.next.as_ref()
    }
}

/// One page of a run listing.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RunPage {
    runs: Vec<RunSnapshot>,
    next: Option<RunId>,
}

impl RunPage {
    pub(super) fn new(runs: Vec<RunSnapshot>, next: Option<RunId>) -> Self {
        Self { runs, next }
    }

    pub fn runs(&self) -> &[RunSnapshot] {
        &self.runs
    }

    /// The run id the next page starts after.
    pub fn next(&self) -> Option<RunId> {
        self.next
    }
}

/// The outcome of a request to stop a run.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum StopOutcome {
    /// The run took the stop, with its snapshot.
    Stopping(RunSnapshot),
    /// The run had ended before the stop, with its snapshot.
    AlreadyEnded(RunSnapshot),
    /// No run with the id is here.
    NotHere,
    /// A stop the run took that the journal store does not hold yet.
    StopNotRecorded {
        /// The store's refusal.
        refusal: Option<SessionStoreError>,
    },
    /// A stop the run took that the journal store will not hold.
    StopGivenUp {
        /// The store's refusal.
        refusal: Option<SessionStoreError>,
    },
    /// A run's ending that the journal store does not hold yet.
    EndingNotRecorded {
        /// The store's refusal.
        refusal: Option<SessionStoreError>,
    },
    /// A run's ending that the journal store will not hold.
    EndingGivenUp {
        /// The store's refusal.
        refusal: Option<SessionStoreError>,
    },
}

#[cfg(test)]
mod tests {
    use aura_events::run::{Liveness, SessionEventRef};
    use aura_events::{SessionEventId, Timestamp, TokenUsage};

    use super::*;
    use crate::conversation::{Conversation, Lane, LaneNumber};
    use crate::hitl::DecisionId;
    use crate::runtime::state::BlockReason;
    use crate::session_store::RunDetails;

    fn seq(n: u64) -> SequenceNumber {
        SequenceNumber::try_from(n).unwrap()
    }

    /// The event with the given number, whose id is made from the number, so
    /// two refs to the same number are equal.
    fn event(n: u64) -> SessionEventRef {
        SessionEventRef {
            id: SessionEventId::try_from(uuid::Uuid::from_u128(u128::from(n)))
                .expect("a non-zero UUID is an event id"),
            seq: seq(n),
        }
    }

    fn run_id(n: u128) -> RunId {
        RunId::try_from(uuid::Uuid::from_u128(n)).expect("a non-zero UUID is a run id")
    }

    /// The details of a run with the given number and status, whose only
    /// event is its `Accepted` at sequence number 1.
    fn details(n: u128, status: RunStatus) -> RunDetails {
        RunDetails {
            run_id: run_id(n),
            agent: "a".to_owned(),
            status,
            liveness: Liveness::default(),
            started_at: Timestamp::from_unix_millis(1),
            ended_at: None,
            usage: TokenUsage::default(),
            first_event: event(1),
            latest_event: event(1),
            pending_approvals: Vec::new(),
            checkpoint: None,
            metadata: RunMetadata::default(),
            idempotency_key: None,
        }
    }

    fn s1() -> RunSession {
        RunSession::Plain(SessionId::new("s1").unwrap())
    }

    /// A run with the given number and status on the plain session `s1`,
    /// whose only event is its `Accepted` at sequence number 1.
    fn run(n: u128, status: RunStatus) -> RunFacts {
        RunFacts::from_parts(s1(), details(n, status))
    }

    /// Run 1 with the given status, whose `Accepted` and newest event are at
    /// the given sequence numbers.
    fn with_events(status: RunStatus, first: u64, latest: u64) -> RunFacts {
        let mut run = details(1, status);
        run.first_event = event(first);
        run.latest_event = event(latest);
        RunFacts::from_parts(s1(), run)
    }

    /// The snapshot of a run the runtime holds.
    fn snapshot_from_record(facts: RunFacts) -> RunSnapshot {
        RunSnapshot {
            facts,
            observers: ObserverCounts::default(),
            source: Source::Record,
        }
    }

    fn snapshot_from_store(facts: RunFacts) -> RunSnapshot {
        RunSnapshot {
            facts,
            observers: ObserverCounts::default(),
            source: Source::Store,
        }
    }

    fn from(from: Cursor, to: Option<u64>) -> Option<EventRange> {
        Some(EventRange {
            from,
            to: to.map(event),
        })
    }

    /// For each number in the given list, what a reader that has seen up to
    /// that number has left to read of the given snapshot.
    fn read(snapshot: &RunSnapshot, last_seen: &[Option<u64>]) -> Vec<Option<EventRange>> {
        last_seen
            .iter()
            .map(|last_seen| snapshot.events_after(last_seen.map(seq)))
            .collect()
    }

    /// A run the runtime holds, with its `Accepted` at 6 and its newest
    /// event at 9. It has not ended, so its range has no end. A reader
    /// whose last event is past the run's newest event, at an observer's
    /// event after it, reads on from that event.
    #[test]
    fn a_held_run_that_has_not_ended_is_read_until_its_ending() {
        let snapshot = snapshot_from_record(with_events(RunStatus::Running, 6, 9));

        assert_eq!(
            read(&snapshot, &[None, Some(2), Some(7), Some(9), Some(12)]),
            [
                from(Cursor::From(seq(6)), None),
                from(Cursor::From(seq(6)), None),
                from(Cursor::After(seq(7)), None),
                from(Cursor::After(seq(9)), None),
                from(Cursor::After(seq(12)), None),
            ]
        );
    }

    /// A run that has ended, whether the runtime holds it or it is read
    /// from the store, is read from its `Accepted` through its ending and no
    /// further.
    #[test]
    fn an_ended_run_is_read_through_its_ending_whether_held_or_stored() {
        let facts = with_events(RunStatus::Finished, 6, 9);
        for snapshot in [
            snapshot_from_record(facts.clone()),
            snapshot_from_store(facts),
        ] {
            assert_eq!(
                read(&snapshot, &[None, Some(2), Some(7), Some(9), Some(12)]),
                [
                    from(Cursor::From(seq(6)), Some(9)),
                    from(Cursor::From(seq(6)), Some(9)),
                    from(Cursor::After(seq(7)), Some(9)),
                    None,
                    None,
                ],
                "{:?}",
                snapshot.source
            );
        }
    }

    /// A run the store has as not ended, and that this process does not
    /// hold, gets no more events from this process. So it is read through
    /// its newest event.
    #[test]
    fn a_stored_run_that_has_not_ended_is_read_through_its_newest_event() {
        let snapshot = snapshot_from_store(with_events(RunStatus::Running, 6, 9));
        assert_eq!(
            read(&snapshot, &[None, Some(2), Some(7), Some(9), Some(12)]),
            [
                from(Cursor::From(seq(6)), Some(9)),
                from(Cursor::From(seq(6)), Some(9)),
                from(Cursor::After(seq(7)), Some(9)),
                None,
                None,
            ]
        );
    }

    /// The snapshot expected from `SessionSnapshot::of`. Its run session,
    /// agent and newest run come from the given newest run. Its state,
    /// previous ended run, newest event and observers are the given ones.
    fn expected(
        newest: &RunFacts,
        state: AgentState,
        previous_ended: Option<RunId>,
        latest_event: Option<SessionEventRef>,
        observers: ObserverCounts,
    ) -> SessionSnapshot {
        SessionSnapshot {
            run_session: newest.session().clone(),
            agent: newest.run().agent.clone(),
            state,
            newest_run: newest.run().run_id,
            previous_ended,
            latest_event,
            observers,
        }
    }

    fn waiting_on(decision: DecisionId) -> RunFacts {
        let mut run = details(2, RunStatus::Running);
        run.pending_approvals = vec![decision];
        RunFacts::from_parts(s1(), run)
    }

    #[test]
    fn a_live_run_reads_preparing_blocked_or_running() {
        let decision = DecisionId::generate();
        let observers = ObserverCounts {
            collecting: 2,
            claiming: 1,
            present: 1,
        };
        let on_lane = RunFacts::from_parts(
            RunSession::Lane(Lane::new(
                Conversation::new(SessionId::new("c1").unwrap()),
                LaneNumber::new(1).unwrap(),
            )),
            details(2, RunStatus::Running),
        );
        for (newest, state) in [
            (run(2, RunStatus::Preparing), AgentState::Preparing),
            (
                waiting_on(decision),
                AgentState::Blocked {
                    on: BlockReason::Approval {
                        decisions: vec![decision],
                    },
                },
            ),
            (run(2, RunStatus::Running), AgentState::Running),
            (on_lane, AgentState::Running),
        ] {
            let snapshot =
                SessionSnapshot::of(newest.clone(), Some(run_id(1)), Some(event(7)), observers);
            assert_eq!(
                snapshot,
                expected(&newest, state, Some(run_id(1)), Some(event(7)), observers)
            );
            assert_eq!(snapshot.current_run(), Some(run_id(2)));
            assert_eq!(snapshot.last_ended_run(), Some(run_id(1)));
        }
    }

    /// A stopping run reads `Stopping`, whether or not it waits on
    /// approvals.
    #[test]
    fn a_stopping_live_run_reads_stopping() {
        let mut waiting = details(2, RunStatus::Stopping);
        waiting.pending_approvals = vec![DecisionId::generate()];
        for newest in [
            run(2, RunStatus::Stopping),
            RunFacts::from_parts(s1(), waiting),
        ] {
            let snapshot = SessionSnapshot::of(
                newest.clone(),
                None,
                Some(event(7)),
                ObserverCounts::default(),
            );
            assert_eq!(
                snapshot,
                expected(
                    &newest,
                    AgentState::Stopping,
                    None,
                    Some(event(7)),
                    ObserverCounts::default()
                )
            );
            assert_eq!(snapshot.current_run(), Some(run_id(2)));
            assert_eq!(snapshot.last_ended_run(), None);
        }
    }

    #[test]
    fn an_ended_run_reads_parked_or_done() {
        for (status, state) in [
            (RunStatus::Parked, AgentState::Parked),
            (RunStatus::Finished, AgentState::Done),
            (RunStatus::Failed, AgentState::Done),
            (RunStatus::Cancelled, AgentState::Done),
        ] {
            let newest = run(2, status);
            let snapshot = SessionSnapshot::of(
                newest.clone(),
                Some(run_id(1)),
                Some(event(7)),
                ObserverCounts::default(),
            );
            assert_eq!(
                snapshot,
                expected(
                    &newest,
                    state,
                    Some(run_id(1)),
                    Some(event(7)),
                    ObserverCounts::default()
                ),
                "{status:?}"
            );
            assert_eq!(snapshot.current_run(), None);
            assert_eq!(snapshot.last_ended_run(), Some(run_id(2)));
        }
    }

    #[test]
    fn a_previous_ended_run_naming_the_newest_run_is_dropped() {
        for (newest, state, last_ended_run) in [
            (
                run(2, RunStatus::Finished),
                AgentState::Done,
                Some(run_id(2)),
            ),
            (run(2, RunStatus::Running), AgentState::Running, None),
        ] {
            let snapshot = SessionSnapshot::of(
                newest.clone(),
                Some(run_id(2)),
                None,
                ObserverCounts::default(),
            );
            assert_eq!(
                snapshot,
                expected(&newest, state, None, None, ObserverCounts::default())
            );
            assert_eq!(snapshot.last_ended_run(), last_ended_run);
        }
    }

    #[test]
    fn a_page_limit_is_raised_to_one_and_lowered_to_the_most() {
        assert_eq!(PageLimit::default(), PageLimit(100));
        assert_eq!(PageLimit::DEFAULT.get(), 100);
        assert_eq!(PageLimit::MAX.get(), 1000);
        for (rows, limit) in [
            (0, 1),
            (1, 1),
            (250, 250),
            (1000, 1000),
            (1001, 1000),
            (u32::MAX, 1000),
        ] {
            assert_eq!(PageLimit::from(rows), PageLimit(limit), "{rows}");
        }
    }

    #[test]
    fn a_page_limit_deserializes_as_it_converts() {
        for (json, limit) in [("0", 1), ("50", 50), ("5000", 1000)] {
            assert_eq!(
                serde_json::from_str::<PageLimit>(json).unwrap(),
                PageLimit(limit),
                "{json}"
            );
        }
        for json in ["-1", "\"50\"", "4294967296", "1.5"] {
            assert!(serde_json::from_str::<PageLimit>(json).is_err(), "{json}");
        }
    }
}
