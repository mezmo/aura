//! The events of every session this runtime holds, as streams.
//!
//! Each session's journal has its own stream and its own numbers. A reader
//! that wants to know when any session's runs start, stop or gain an
//! observer, or what every run says, would otherwise have to follow every
//! session, or poll the listings. This module sends the events the
//! runtime's journals record to two broadcasts that any number of readers
//! can follow: one of every lifecycle event, and one of every event of a
//! run.

use std::pin::Pin;
use std::sync::{Arc, Weak};
use std::task::{Context, Poll};

use aura_events::SessionId;
use aura_events::run::{LifecycleEvent, SessionEvent, SessionEventPayload};
use futures::Stream;
use tokio::sync::broadcast;

use crate::journal::{EmittedEvent, JournalProjection};
use crate::session_store::SessionStoreError;

use super::{ClosedSessionCause, Shared};

use super::observe::ObserverProjection;
use super::projection::RunProjection;

/// Lifecycle events buffered for each reader of
/// [`AgentRuntime::lifecycle_events`](super::AgentRuntime::lifecycle_events).
pub const LIFECYCLE_CAPACITY: usize = 1024;

/// Events buffered for each reader of
/// [`AgentRuntime::events_of_every_run`](super::AgentRuntime::events_of_every_run).
pub const RUN_EVENTS_CAPACITY: usize = 4096;

/// What a reader of one of the runtime's broadcasts gets.
#[derive(Clone, Debug)]
pub enum BroadcastItem {
    /// An event, as its session's journal recorded it.
    Event(Arc<SessionEvent>),
    /// The reader fell behind the broadcast's buffer, and this many events
    /// went by unread.
    ReaderFellBehind { missed_events: u64 },
}

/// The events of one of the runtime's broadcasts.
#[must_use = "a stream does nothing unless polled"]
pub struct BroadcastEvents(Pin<Box<dyn Stream<Item = BroadcastItem> + Send>>);

impl BroadcastEvents {
    /// Reads the given receiver until its broadcast closes. A reader that
    /// falls behind is told how many events it missed, and goes on from the
    /// oldest event the broadcast still has.
    fn new(receiver: broadcast::Receiver<BroadcastItem>) -> Self {
        Self(Box::pin(futures::stream::unfold(
            receiver,
            |mut receiver| async move {
                let item = match receiver.recv().await {
                    Ok(item) => item,
                    Err(broadcast::error::RecvError::Lagged(missed_events)) => {
                        BroadcastItem::ReaderFellBehind { missed_events }
                    }
                    Err(broadcast::error::RecvError::Closed) => return None,
                };
                Some((item, receiver))
            },
        )))
    }
}

impl Stream for BroadcastEvents {
    type Item = BroadcastItem;

    fn poll_next(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        self.0.as_mut().poll_next(cx)
    }
}

/// The runtime's two broadcasts of the events its journals record.
#[derive(Clone)]
pub(super) struct Broadcasts {
    /// Every lifecycle event, with or without a run id.
    lifecycle: broadcast::Sender<BroadcastItem>,
    /// Every event that has a run id.
    run_events: broadcast::Sender<BroadcastItem>,
    /// How many agent events have been copied to be sent.
    #[cfg(test)]
    pub(super) agent_events_copied: Arc<std::sync::atomic::AtomicUsize>,
}

impl Broadcasts {
    pub(super) fn new() -> Self {
        Self {
            lifecycle: broadcast::Sender::new(LIFECYCLE_CAPACITY),
            run_events: broadcast::Sender::new(RUN_EVENTS_CAPACITY),
            #[cfg(test)]
            agent_events_copied: Arc::default(),
        }
    }

    /// The lifecycle events sent from now on.
    pub(super) fn lifecycle_events(&self) -> BroadcastEvents {
        BroadcastEvents::new(self.lifecycle.subscribe())
    }

    /// The events of every run sent from now on.
    pub(super) fn events_of_every_run(&self) -> BroadcastEvents {
        BroadcastEvents::new(self.run_events.subscribe())
    }

    /// Sends the given event to each broadcast it goes on: a lifecycle
    /// event to the lifecycle broadcast, and an event with a run id to the
    /// run events broadcast while that broadcast has a reader. With no
    /// reader of the run events, an agent event is neither copied nor sent,
    /// so a server nobody reads that way pays only the check. Having no
    /// reader is not an error.
    fn send(&self, event: &SessionEvent) {
        let is_lifecycle = matches!(event.payload, SessionEventPayload::Lifecycle(_));
        let to_run_readers = event.run_id.is_some() && self.run_events.receiver_count() > 0;
        if !is_lifecycle && !to_run_readers {
            return;
        }
        let event = Arc::new(event.clone());
        #[cfg(test)]
        if !is_lifecycle {
            self.agent_events_copied
                .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        }
        if to_run_readers {
            let _ = self
                .run_events
                .send(BroadcastItem::Event(Arc::clone(&event)));
        }
        if is_lifecycle {
            let _ = self.lifecycle.send(BroadcastItem::Event(event));
        }
    }

    /// Tells every reader of both broadcasts that it missed one event: one
    /// a session's journal recorded, and whose projection panicked before
    /// the event was sent. The reader then lists again. Having no reader is
    /// not an error.
    fn send_missed_event(&self) {
        let missed = BroadcastItem::ReaderFellBehind { missed_events: 1 };
        let _ = self.run_events.send(missed.clone());
        let _ = self.lifecycle.send(missed);
    }
}

/// The [`ObserverProjection`] and the [`RunProjection`], followed by the
/// runtime's broadcasts, and the runtime that closes a session whose
/// journal gives up an event.
pub(super) struct RuntimeProjection {
    observers: ObserverProjection,
    runs: RunProjection,
    broadcasts: Broadcasts,
    shared: Weak<Shared>,
}

impl RuntimeProjection {
    pub(super) fn new(
        shared: &Arc<Shared>,
        observers: ObserverProjection,
        runs: RunProjection,
        broadcasts: Broadcasts,
    ) -> Self {
        Self {
            observers,
            runs,
            broadcasts,
            shared: Arc::downgrade(shared),
        }
    }
}

#[async_trait::async_trait]
impl JournalProjection for RuntimeProjection {
    /// Applies the given event to the session's observers first, so an
    /// observer is in its session's set once its attach has landed, before
    /// the journal appends another event. Then applies it to the session's
    /// line of runs (see `RunQueue::apply`), so a run accepted next is
    /// queued or not as the journal's order decides. Then applies it to the
    /// run projection, so the run's
    /// facts, in its record and in the run store, already hold the event
    /// when a reader of a broadcast gets it. A reader that reads the run
    /// or its session after the event then sees the event or something
    /// newer. The event then goes to the broadcasts ([`Broadcasts::send`]).
    async fn apply(&self, event: &SessionEvent) {
        self.observers.apply(event);
        if let Some(shared) = self.shared.upgrade() {
            shared.apply_to_run_queue(event);
        }
        self.runs.apply(event).await;
        self.broadcasts.send(event);
    }

    /// Closes the event's session (see `Shared::close_session`).
    fn given_up(&self, event: &EmittedEvent, refusal: &SessionStoreError) {
        if let Some(shared) = self.shared.upgrade() {
            shared.close_session(event, refusal);
        }
    }

    /// Ends this process's ownership of the session (see
    /// `Shared::end_ownership`).
    fn fenced(&self, session: &SessionId, conflict: &SessionStoreError) {
        if let Some(shared) = self.shared.upgrade() {
            shared.end_ownership(session, ClosedSessionCause::OwnershipLost(conflict.clone()));
        }
    }

    /// Ends this process's ownership of the event's session (see
    /// `Shared::end_ownership`), since its line of runs, its runs' facts
    /// and the broadcasts may not hold the event, and then tells every
    /// reader of the broadcasts that it missed an event, so it lists again.
    ///
    /// A run's `Accepted` is first noted on the run's record as recorded
    /// (see `RunRecord::note_accepted_recorded`), since the run may then
    /// have no facts to show it. This runs inside the append, under the
    /// journal's lock, so whoever waits for the earlier appends, as a
    /// drain's ending of an aborted run does, finds it noted.
    fn panicked(&self, event: &SessionEvent) {
        if let Some(shared) = self.shared.upgrade() {
            if let Some(run_id) = event.run_id
                && matches!(
                    event.payload,
                    SessionEventPayload::Lifecycle(LifecycleEvent::Accepted { .. })
                )
                && let Some(record) = shared.run(&run_id)
            {
                record.note_accepted_recorded();
            }
            shared.end_ownership(&event.session_id, ClosedSessionCause::ProjectionPanicked);
        }
        self.broadcasts.send_missed_event();
    }
}

#[cfg(test)]
mod tests {
    use aura_events::run::LifecycleEvent;
    use aura_events::{SequenceNumber, SessionEventId, SessionId, Timestamp};
    use futures::StreamExt;

    use super::*;

    fn event(number: u64) -> Arc<SessionEvent> {
        Arc::new(SessionEvent {
            session_id: SessionId::new("s1").unwrap(),
            run_id: None,
            id: SessionEventId::mint(),
            seq: SequenceNumber::try_from(number).unwrap(),
            at: Timestamp::from_unix_millis(0),
            payload: SessionEventPayload::Lifecycle(LifecycleEvent::ClaimsExhausted),
        })
    }

    /// A reader that falls behind is told how many events it missed, then
    /// reads on from the oldest event the broadcast still has.
    #[tokio::test]
    async fn a_reader_that_falls_behind_is_told_how_many_events_it_missed() {
        let sender = broadcast::Sender::new(2);
        let mut events = BroadcastEvents::new(sender.subscribe());
        for number in 1..=5 {
            sender.send(BroadcastItem::Event(event(number))).unwrap();
        }

        match events.next().await {
            Some(BroadcastItem::ReaderFellBehind { missed_events }) => {
                assert_eq!(missed_events, 3);
            }
            other => panic!("not ReaderFellBehind: {other:?}"),
        }
        for number in [4, 5] {
            match events.next().await {
                Some(BroadcastItem::Event(event)) => assert_eq!(event.seq.get(), number),
                other => panic!("not an event: {other:?}"),
            }
        }
    }

    /// The stream ends once every sender is gone.
    #[tokio::test]
    async fn the_stream_ends_when_the_broadcast_closes() {
        let sender = broadcast::Sender::<BroadcastItem>::new(2);
        let mut events = BroadcastEvents::new(sender.subscribe());
        drop(sender);
        assert!(events.next().await.is_none());
    }
}
