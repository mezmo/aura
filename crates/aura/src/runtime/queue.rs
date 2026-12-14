//! A session's line of runs, folded from the session's journal: the run that
//! holds the session, and the runs queued behind it, oldest first.

use std::collections::VecDeque;

use aura_events::run::{LifecycleEvent, SessionEvent, SessionEventPayload};
use aura_events::{RunId, SequenceNumber};

/// The runs in a session's line, as the session's journaled events give
/// them.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct RunQueue {
    /// The run that holds the session.
    holder: Option<RunInLine>,
    /// The runs queued behind the holder, oldest first.
    queued: VecDeque<QueuedRunInLine>,
    /// The newest accepted run that neither holds the session nor is queued.
    accepted_behind_holder: Option<RunInLine>,
    /// The agent (`Config::agent_id`) of the newest run accepted on the
    /// session.
    agent_of_newest_accepted_run: Option<String>,
}

/// A run in a session's line.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct RunInLine {
    pub(crate) run_id: RunId,
    /// The number of the run's `Accepted`.
    pub(crate) accepted_seq: SequenceNumber,
}

/// A run queued in a session's line.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct QueuedRunInLine {
    pub(crate) run: RunInLine,
    /// The number of the `Accepted` of the run that held the session when
    /// this run was queued.
    pub(crate) holder_accepted_seq: SequenceNumber,
}

impl RunQueue {
    /// The line the given events fold to, from an empty one.
    #[cfg(test)]
    pub(crate) fn fold<'a>(events: impl IntoIterator<Item = &'a SessionEvent>) -> Self {
        let mut queue = Self::default();
        for event in events {
            queue.apply(event);
        }
        queue
    }

    /// Applies one event of the session's stream:
    ///
    /// - An `Accepted` takes the session when no run holds it. Otherwise the
    ///   run waits for its `Queued`. Either way its agent is the agent of
    ///   the session's newest accepted run, whichever runs end later.
    /// - A `Queued` puts that run at the back of the queue, noting which run
    ///   held the session then.
    /// - The ending of the run that holds the session hands the session to
    ///   the oldest queued run, if there is one. The ending of a queued run
    ///   takes it out of the queue.
    ///
    /// Any other event, and an event with no run id, changes nothing.
    pub(crate) fn apply(&mut self, event: &SessionEvent) {
        let Some(run_id) = event.run_id else {
            return;
        };
        let SessionEventPayload::Lifecycle(lifecycle) = &event.payload else {
            return;
        };
        let run = RunInLine {
            run_id,
            accepted_seq: event.seq,
        };
        if let LifecycleEvent::Accepted { agent, .. } = lifecycle {
            self.agent_of_newest_accepted_run = Some(agent.clone());
        }
        match lifecycle {
            LifecycleEvent::Accepted { .. } if self.holder.is_none() => self.holder = Some(run),
            LifecycleEvent::Accepted { .. } => self.accepted_behind_holder = Some(run),
            LifecycleEvent::Queued => {
                let (Some(holder), Some(accepted)) = (self.holder, self.accepted_behind_holder)
                else {
                    return;
                };
                if accepted.run_id != run_id {
                    return;
                }
                self.accepted_behind_holder = None;
                self.queued.push_back(QueuedRunInLine {
                    run: accepted,
                    holder_accepted_seq: holder.accepted_seq,
                });
            }
            lifecycle if lifecycle.ends_run() => {
                if self.holder.is_some_and(|holder| holder.run_id == run_id) {
                    self.holder = self.queued.pop_front().map(|queued| queued.run);
                } else {
                    self.queued.retain(|queued| queued.run.run_id != run_id);
                }
                if self
                    .accepted_behind_holder
                    .is_some_and(|accepted| accepted.run_id == run_id)
                {
                    self.accepted_behind_holder = None;
                }
            }
            _ => {}
        }
    }

    /// The agent of the session's newest accepted run.
    pub(crate) fn agent_of_newest_accepted_run(&self) -> Option<&str> {
        self.agent_of_newest_accepted_run.as_deref()
    }

    /// An empty line that keeps this line's agent of the newest accepted
    /// run, for a session reopened on a new journal after a fence (two
    /// writers detected), whose runs are not carried over.
    pub(crate) fn keeping_only_the_agent_of_newest_accepted_run(&self) -> Self {
        Self {
            agent_of_newest_accepted_run: self.agent_of_newest_accepted_run.clone(),
            ..Self::default()
        }
    }

    /// The run that holds the session.
    pub(crate) fn holder(&self) -> Option<RunInLine> {
        self.holder
    }

    /// The runs queued behind the holder, oldest first.
    pub(crate) fn queued(&self) -> impl DoubleEndedIterator<Item = &QueuedRunInLine> {
        self.queued.iter()
    }

    /// The newest accepted run that neither holds the session nor is
    /// queued.
    #[cfg(test)]
    pub(crate) fn accepted_behind_holder(&self) -> Option<RunId> {
        self.accepted_behind_holder.map(|accepted| accepted.run_id)
    }

    /// The given run's place in the queue, if it is queued.
    #[cfg(test)]
    pub(crate) fn queued_run(&self, run_id: RunId) -> Option<QueuedRunInLine> {
        self.queued
            .iter()
            .find(|queued| queued.run.run_id == run_id)
            .copied()
    }
}

impl super::Shared {
    /// Applies the given event to its session's line of runs. It runs
    /// inside the journal's serialization of appends, so a run's `Accepted`
    /// sees the line as the events before it leave it.
    pub(super) fn apply_to_run_queue(&self, event: &SessionEvent) {
        if event.run_id.is_none() || !matches!(event.payload, SessionEventPayload::Lifecycle(_)) {
            return;
        }
        // The sessions lock is held until the record's own is taken, as a
        // reopen takes them, so the event goes to the line the session has.
        let sessions = self.lock_sessions();
        let Some(session) = sessions.get(&event.session_id).cloned() else {
            return;
        };
        let mut state = session.lock();
        drop(sessions);
        state.queue.apply(event);
    }
}

#[cfg(test)]
mod tests {
    use aura_events::run::{CancelCause, Liveness, RunMetadata};
    use aura_events::{SessionEventId, SessionId, Timestamp, TokenUsage};

    use super::*;

    struct Journal(Vec<SessionEvent>);

    impl Journal {
        fn push(&mut self, run_id: RunId, event: LifecycleEvent) -> SequenceNumber {
            let seq = SequenceNumber::try_from(self.0.len() as u64 + 1).unwrap();
            self.0.push(SessionEvent {
                session_id: SessionId::new("s1").unwrap(),
                run_id: Some(run_id),
                id: SessionEventId::mint(),
                seq,
                at: Timestamp::from_unix_millis(0),
                payload: SessionEventPayload::Lifecycle(event),
            });
            seq
        }

        fn accepted(&mut self, run_id: RunId) -> SequenceNumber {
            self.push(
                run_id,
                LifecycleEvent::Accepted {
                    agent: "a".to_owned(),
                    liveness: Liveness::default(),
                    lane: None,
                    metadata: RunMetadata::default(),
                    idempotency_key: None,
                    prompt: "q".to_owned(),
                    history: Vec::new(),
                },
            )
        }

        fn ended(&mut self, run_id: RunId) {
            self.push(
                run_id,
                LifecycleEvent::Cancelled {
                    cause: CancelCause::External,
                    reason: None,
                    usage: TokenUsage::default(),
                },
            );
        }

        fn queue(&self) -> RunQueue {
            RunQueue::fold(&self.0)
        }
    }

    fn line(queue: &RunQueue) -> (Option<RunId>, Vec<RunId>) {
        (
            queue.holder().map(|holder| holder.run_id),
            queue.queued().map(|queued| queued.run.run_id).collect(),
        )
    }

    /// The first run accepted holds the session, the ones queued behind it
    /// wait oldest first, and each ending hands the session on.
    #[test]
    fn each_ending_hands_the_session_to_the_oldest_queued_run() {
        let (first, second, third) = (RunId::mint(), RunId::mint(), RunId::mint());
        let mut journal = Journal(Vec::new());
        let first_accepted = journal.accepted(first);
        journal.accepted(second);
        journal.push(second, LifecycleEvent::Queued);
        journal.accepted(third);
        journal.push(third, LifecycleEvent::Queued);
        assert_eq!(line(&journal.queue()), (Some(first), vec![second, third]));
        assert_eq!(
            journal
                .queue()
                .queued_run(third)
                .map(|queued| queued.holder_accepted_seq),
            Some(first_accepted)
        );

        journal.ended(first);
        assert_eq!(line(&journal.queue()), (Some(second), vec![third]));
        journal.ended(second);
        assert_eq!(line(&journal.queue()), (Some(third), vec![]));
        journal.ended(third);
        assert_eq!(line(&journal.queue()), (None, vec![]));
    }

    /// A queued run that ends before its turn leaves the queue, and the
    /// session goes on to the run after it.
    #[test]
    fn a_queued_run_that_ends_leaves_the_queue() {
        let (first, second, third) = (RunId::mint(), RunId::mint(), RunId::mint());
        let mut journal = Journal(Vec::new());
        journal.accepted(first);
        journal.accepted(second);
        journal.push(second, LifecycleEvent::Queued);
        journal.accepted(third);
        journal.push(third, LifecycleEvent::Queued);
        journal.ended(second);
        assert_eq!(line(&journal.queue()), (Some(first), vec![third]));
        journal.ended(first);
        assert_eq!(line(&journal.queue()), (Some(third), vec![]));
    }

    /// A run accepted behind the holder whose `Queued` never landed is
    /// neither the holder nor queued, and its ending changes nothing else.
    #[test]
    fn a_run_accepted_behind_the_holder_without_its_queued_is_not_in_line() {
        let (first, second) = (RunId::mint(), RunId::mint());
        let mut journal = Journal(Vec::new());
        journal.accepted(first);
        journal.accepted(second);
        assert_eq!(line(&journal.queue()), (Some(first), vec![]));
        journal.ended(second);
        assert_eq!(line(&journal.queue()), (Some(first), vec![]));
    }
}
