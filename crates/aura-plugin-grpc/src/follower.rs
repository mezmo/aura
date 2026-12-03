//! The runs the host delivered to an entry on this pod, which
//! `RunsService.Events` reads as their answer's text.

use std::collections::HashMap;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::SystemTime;

use aura_plugin::{RunHandle, RunId, RunOutcome};
use futures_util::StreamExt;
use tokio::sync::watch;
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;

use crate::projection::Projection;

#[derive(Default)]
pub(crate) struct Followers {
    runs: Mutex<HashMap<RunId, Arc<Follower>>>,
}

impl Followers {
    fn runs(&self) -> MutexGuard<'_, HashMap<RunId, Arc<Follower>>> {
        self.runs.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Follows the run, which `find` returns until the returned delivery
    /// drops.
    pub(crate) fn follow(self: &Arc<Self>, handle: RunHandle) -> Delivered {
        let follower = Follower::spawn(handle);
        self.runs().insert(follower.run_id, Arc::clone(&follower));
        Delivered {
            followers: Arc::clone(self),
            follower,
        }
    }

    pub(crate) fn find(&self, run_id: &RunId) -> Option<Arc<Follower>> {
        self.runs().get(run_id).cloned()
    }
}

/// A run in its `Deliver` call. Dropping it ends the run's delivery.
pub(crate) struct Delivered {
    followers: Arc<Followers>,
    follower: Arc<Follower>,
}

impl Delivered {
    pub(crate) fn follower(&self) -> &Arc<Follower> {
        &self.follower
    }
}

impl Drop for Delivered {
    fn drop(&mut self) {
        let mut runs = self.followers.runs();
        if runs
            .get(&self.follower.run_id)
            .is_some_and(|kept| Arc::ptr_eq(kept, &self.follower))
        {
            runs.remove(&self.follower.run_id);
        }
        drop(runs);
        self.follower.delivered.cancel();
    }
}

/// A run's answer as it streams, and its outcome, read by a task of its own so
/// the run outlives any call that reads it.
pub(crate) struct Follower {
    run_id: RunId,
    answer: Mutex<Answer>,
    progress: watch::Sender<()>,
    delivered: CancellationToken,
}

#[derive(Default)]
struct Answer {
    text: String,
    outcome: Option<(RunOutcome, SystemTime)>,
    ended: Option<Instant>,
}

pub(crate) enum Read {
    Text(String),
    Ended(RunOutcome, SystemTime),
    Pending,
}

impl Follower {
    fn spawn(mut handle: RunHandle) -> Arc<Self> {
        let follower = Arc::new(Self {
            run_id: handle.run_id(),
            answer: Mutex::default(),
            progress: watch::Sender::new(()),
            delivered: CancellationToken::new(),
        });
        let reader = Arc::clone(&follower);
        tokio::spawn(async move {
            let mut projection = Projection::default();
            {
                let mut events = handle.events();
                while let Some(event) = events.next().await {
                    if let Some(piece) = projection.project(&event)
                        && !piece.is_empty()
                    {
                        reader.answer().text.push_str(&piece);
                        reader.progress.send_replace(());
                    }
                }
            }
            let outcome = handle.outcome().await;
            {
                let mut answer = reader.answer();
                answer.outcome = Some((outcome, SystemTime::now()));
                answer.ended = Some(Instant::now());
            }
            reader.progress.send_replace(());
        });
        follower
    }

    fn answer(&self) -> MutexGuard<'_, Answer> {
        self.answer.lock().unwrap_or_else(PoisonError::into_inner)
    }

    pub(crate) fn run_id(&self) -> RunId {
        self.run_id
    }

    /// The text past byte `from`, up to `max` bytes cut on a character
    /// boundary, then the outcome once the text is read.
    pub(crate) fn read(&self, from: usize, max: usize) -> Read {
        let answer = self.answer();
        if answer.text.len() > from {
            let end = answer.text.floor_char_boundary(from.saturating_add(max));
            let end = if end > from {
                end
            } else {
                answer.text.ceil_char_boundary(from + 1)
            };
            return Read::Text(answer.text[from..end].to_owned());
        }
        match &answer.outcome {
            Some((outcome, ended_at)) => Read::Ended(outcome.clone(), *ended_at),
            None => Read::Pending,
        }
    }

    /// Waits until the run has text past byte `from`, or has ended.
    pub(crate) async fn changed(&self, from: usize) {
        let mut progress = self.progress.subscribe();
        let _ = progress
            .wait_for(|()| {
                let answer = self.answer();
                answer.text.len() > from || answer.outcome.is_some()
            })
            .await;
    }

    pub(crate) async fn ended(&self) {
        let mut progress = self.progress.subscribe();
        let _ = progress
            .wait_for(|()| self.answer().outcome.is_some())
            .await;
    }

    pub(crate) async fn ended_on(&self) -> Instant {
        self.ended().await;
        self.answer().ended.unwrap_or_else(Instant::now)
    }

    /// Cancelled once the run's `Deliver` call has returned.
    pub(crate) fn delivered(&self) -> &CancellationToken {
        &self.delivered
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use std::time::Duration;

    use aura_events::agent::{AgentEvent, AgentEventPayload};
    use aura_events::run::SessionEventPayload;
    use aura_events::{SequenceNumber, SessionId, Timestamp};
    use aura_plugin::SessionEvent;
    use tokio::sync::{mpsc, oneshot};

    use super::*;

    pub(crate) fn event(seq: u64, run_id: RunId, payload: AgentEventPayload) -> SessionEvent {
        SessionEvent {
            session_id: SessionId::new("acme.bot:k:c").unwrap(),
            run_id: Some(run_id),
            seq: SequenceNumber::try_from(seq).unwrap(),
            at: Timestamp::from_unix_millis(1_700_000_000_000),
            payload: SessionEventPayload::Agent(AgentEvent::single_agent(payload)),
        }
    }

    pub(crate) fn text(seq: u64, run_id: RunId, content: &str) -> SessionEvent {
        event(
            seq,
            run_id,
            AgentEventPayload::TextDelta {
                content: content.to_owned(),
            },
        )
    }

    pub(crate) fn turn(seq: u64, run_id: RunId, turn: usize) -> SessionEvent {
        event(seq, run_id, AgentEventPayload::TurnStarted { turn })
    }

    pub(crate) struct Scripted {
        pub(crate) events: mpsc::UnboundedSender<SessionEvent>,
        pub(crate) outcome: oneshot::Sender<RunOutcome>,
        pub(crate) run_id: RunId,
    }

    pub(crate) fn scripted() -> (Scripted, RunHandle) {
        let (events, events_rx) = mpsc::unbounded_channel();
        let (outcome, outcome_rx) = oneshot::channel();
        let run_id = RunId::mint();
        (
            Scripted {
                events,
                outcome,
                run_id,
            },
            RunHandle::new(run_id, events_rx, outcome_rx),
        )
    }

    fn read_all(follower: &Follower, max: usize) -> (Vec<String>, Option<RunOutcome>) {
        let mut pieces = Vec::new();
        let mut from = 0;
        loop {
            match follower.read(from, max) {
                Read::Text(piece) => {
                    from += piece.len();
                    pieces.push(piece);
                }
                Read::Ended(outcome, _) => return (pieces, Some(outcome)),
                Read::Pending => return (pieces, None),
            }
        }
    }

    #[tokio::test]
    async fn a_runs_text_reads_from_its_start_and_ends_with_its_outcome() {
        let followers = Arc::new(Followers::default());
        let (run, handle) = scripted();
        let delivered = followers.follow(handle);
        let follower = Arc::clone(delivered.follower());
        for event in [
            turn(1, run.run_id, 1),
            text(2, run.run_id, "Checking."),
            turn(3, run.run_id, 2),
            text(4, run.run_id, "Done."),
        ] {
            run.events.send(event).unwrap();
        }
        drop(run.events);
        run.outcome
            .send(RunOutcome::Completed {
                content: "Checking.\n\nDone.".to_owned(),
            })
            .unwrap();
        follower.ended().await;

        let (pieces, outcome) = read_all(&follower, usize::MAX);
        assert_eq!(pieces.concat(), "Checking.\n\nDone.");
        assert!(matches!(outcome, Some(RunOutcome::Completed { .. })));
        let (again, _) = read_all(&follower, usize::MAX);
        assert_eq!(again, pieces, "every read starts from the run's start");
    }

    #[tokio::test]
    async fn text_past_the_batch_size_reads_in_pieces_cut_on_character_boundaries() {
        let followers = Arc::new(Followers::default());
        let (run, handle) = scripted();
        let delivered = followers.follow(handle);
        let follower = Arc::clone(delivered.follower());
        run.events
            .send(text(1, run.run_id, &"é".repeat(5)))
            .unwrap();
        drop(run.events);
        drop(run.outcome);
        follower.ended().await;

        let (pieces, outcome) = read_all(&follower, 3);

        assert_eq!(pieces, ["é", "é", "é", "é", "é"]);
        assert!(matches!(outcome, Some(RunOutcome::Failed { .. })));
    }

    #[tokio::test]
    async fn a_wait_wakes_for_new_text_and_for_the_runs_end() {
        let followers = Arc::new(Followers::default());
        let (run, handle) = scripted();
        let delivered = followers.follow(handle);
        let follower = Arc::clone(delivered.follower());

        let waiter = Arc::clone(&follower);
        let woken = tokio::spawn(async move { waiter.changed(0).await });
        run.events.send(text(1, run.run_id, "hi")).unwrap();
        tokio::time::timeout(Duration::from_secs(5), woken)
            .await
            .unwrap()
            .unwrap();

        assert!(matches!(follower.read(2, usize::MAX), Read::Pending));
        drop(run.events);
        run.outcome
            .send(RunOutcome::Failed {
                message: "boom".to_owned(),
            })
            .unwrap();
        tokio::time::timeout(Duration::from_secs(5), follower.changed(2))
            .await
            .unwrap();
        assert!(matches!(
            follower.read(2, usize::MAX),
            Read::Ended(RunOutcome::Failed { .. }, _)
        ));
    }

    #[tokio::test]
    async fn a_run_is_found_only_while_its_delivery_lasts() {
        let followers = Arc::new(Followers::default());
        let (run, handle) = scripted();
        let delivered = followers.follow(handle);
        let follower = Arc::clone(delivered.follower());
        assert!(followers.find(&run.run_id).is_some());

        drop(delivered);

        assert!(followers.find(&run.run_id).is_none());
        assert!(follower.delivered().is_cancelled());
    }
}
