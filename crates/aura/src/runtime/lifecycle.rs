//! The lifecycle events of every session this runtime holds, as one stream.
//!
//! Each session's journal has its own stream and its own numbers. A reader
//! that wants to know when any session's runs start, stop or gain an
//! observer would otherwise have to follow every session, or poll the
//! listings. This module sends every lifecycle event the runtime's journals
//! record to one broadcast that any number of readers can follow.

use std::pin::Pin;
use std::sync::{Arc, Weak};
use std::task::{Context, Poll};

use aura_events::run::{SessionEvent, SessionEventPayload};
use futures::Stream;
use tokio::sync::broadcast;

use crate::journal::{EmittedEvent, JournalProjection};
use crate::session_store::SessionStoreError;

use super::Shared;

use super::observe::ObserverProjection;
use super::projection::RunProjection;

/// Lifecycle events buffered for each reader of
/// [`AgentRuntime::lifecycle_events`](super::AgentRuntime::lifecycle_events).
pub const LIFECYCLE_CAPACITY: usize = 1024;

/// What a reader of the runtime's lifecycle events gets.
#[derive(Clone, Debug)]
pub enum LifecycleItem {
    /// A lifecycle event, as its session's journal recorded it.
    Event(Arc<SessionEvent>),
    /// The reader fell behind the broadcast's buffer, and this many events
    /// went by unread.
    ReaderFellBehind { missed_events: u64 },
}

/// The lifecycle events of every session the runtime holds.
#[must_use = "a stream does nothing unless polled"]
pub struct LifecycleEvents(Pin<Box<dyn Stream<Item = LifecycleItem> + Send>>);

impl LifecycleEvents {
    /// Reads the given receiver until its broadcast closes. A reader that
    /// falls behind is told how many events it missed, and goes on from the
    /// oldest event the broadcast still has.
    pub(super) fn new(receiver: broadcast::Receiver<Arc<SessionEvent>>) -> Self {
        Self(Box::pin(futures::stream::unfold(
            receiver,
            |mut receiver| async move {
                let item = match receiver.recv().await {
                    Ok(event) => LifecycleItem::Event(event),
                    Err(broadcast::error::RecvError::Lagged(missed_events)) => {
                        LifecycleItem::ReaderFellBehind { missed_events }
                    }
                    Err(broadcast::error::RecvError::Closed) => return None,
                };
                Some((item, receiver))
            },
        )))
    }
}

impl Stream for LifecycleEvents {
    type Item = LifecycleItem;

    fn poll_next(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        self.0.as_mut().poll_next(cx)
    }
}

/// The [`ObserverProjection`] and the [`RunProjection`], followed by the
/// runtime's lifecycle broadcast, and the runtime that closes a session
/// whose journal gives up an event.
pub(super) struct RuntimeProjection {
    observers: ObserverProjection,
    runs: RunProjection,
    lifecycle: broadcast::Sender<Arc<SessionEvent>>,
    shared: Weak<Shared>,
}

impl RuntimeProjection {
    pub(super) fn new(
        shared: &Arc<Shared>,
        observers: ObserverProjection,
        runs: RunProjection,
        lifecycle: broadcast::Sender<Arc<SessionEvent>>,
    ) -> Self {
        Self {
            observers,
            runs,
            lifecycle,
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
    /// when a reader of the broadcast gets it. A reader that reads the run
    /// or its session after the event then sees the event or something
    /// newer. A lifecycle event then goes to the broadcast, with or without
    /// a run id. Having no reader is not an error.
    async fn apply(&self, event: &SessionEvent) {
        self.observers.apply(event);
        if let Some(shared) = self.shared.upgrade() {
            shared.apply_to_run_queue(event);
        }
        self.runs.apply(event).await;
        if matches!(event.payload, SessionEventPayload::Lifecycle(_)) {
            let _ = self.lifecycle.send(Arc::new(event.clone()));
        }
    }

    /// Closes the event's session (see `Shared::close_session`).
    fn given_up(&self, event: &EmittedEvent, refusal: &SessionStoreError) {
        if let Some(shared) = self.shared.upgrade() {
            shared.close_session(event, refusal);
        }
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
        let mut events = LifecycleEvents::new(sender.subscribe());
        for number in 1..=5 {
            sender.send(event(number)).unwrap();
        }

        match events.next().await {
            Some(LifecycleItem::ReaderFellBehind { missed_events }) => {
                assert_eq!(missed_events, 3);
            }
            other => panic!("not ReaderFellBehind: {other:?}"),
        }
        for number in [4, 5] {
            match events.next().await {
                Some(LifecycleItem::Event(event)) => assert_eq!(event.seq.get(), number),
                other => panic!("not an event: {other:?}"),
            }
        }
    }

    /// The stream ends once every sender is gone.
    #[tokio::test]
    async fn the_stream_ends_when_the_broadcast_closes() {
        let sender = broadcast::Sender::<Arc<SessionEvent>>::new(2);
        let mut events = LifecycleEvents::new(sender.subscribe());
        drop(sender);
        assert!(events.next().await.is_none());
    }
}
