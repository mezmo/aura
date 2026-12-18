//! The observers attached to a session, what each one declared, and the
//! subscription each holds while it is attached.
//!
//! An observer attaches to a session, not to a run. It declares whether it
//! collects or claims, and whether it has presence. Because the attach is
//! on the session, a client that claims a session and then starts a run is
//! the claimant from the run's first event. A session has at most one
//! claimant and any number of collecting observers.
//!
//! An observer leaves when its subscription is dropped or detached, recorded
//! as [`DetachCause::Released`].

use std::collections::HashMap;
use std::future::Future;
use std::pin::Pin;
use std::sync::{Arc, Weak};
use std::task::{Context, Poll};

use aura_events::run::{
    CancelCause, DetachCause, LifecycleEvent, LivenessPolicy, Observer, ObserverId, ObserverKind,
    SessionEventPayload,
};
use aura_events::{RunId, SequenceNumber, SessionId};
use futures::{FutureExt, Stream};
use serde::Serialize;
use tokio::sync::oneshot;
use tokio_util::sync::WaitForCancellationFutureOwned;

use crate::journal::{Cursor, JournalItem, JournalSubscription, PendingAppend};
use crate::run_context::Attendance;
use crate::session_store::SessionStoreError;

use super::Shared;
use super::record::{Acceptance, RunRecord, SessionRecord, SessionWrite};
use super::recorder::Chore;

/// How an observer attaches to a session.
#[derive(Debug, Clone, Copy)]
pub struct Attach {
    pub(super) kind: ObserverKind,
    /// Whether something that can answer a prompt is behind this observer.
    pub(super) presence: bool,
    /// Where in the session's stream the subscription starts.
    pub(super) from: Cursor,
}

impl Attach {
    /// A collecting observer, without presence, that reads only new events.
    pub fn collecting() -> Self {
        Self {
            kind: ObserverKind::Collecting,
            presence: false,
            from: Cursor::Live,
        }
    }

    /// A claiming observer, without presence, that reads only new events.
    pub fn claiming() -> Self {
        Self {
            kind: ObserverKind::Claiming,
            presence: false,
            from: Cursor::Live,
        }
    }

    #[must_use]
    pub fn present(mut self) -> Self {
        self.presence = true;
        self
    }

    #[must_use]
    pub fn from(mut self, cursor: Cursor) -> Self {
        self.from = cursor;
        self
    }
}

/// Why the runtime refused to attach an observer.
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum AttachError {
    /// The session already has a claimant.
    #[error("observer `{by}` holds the session's claim; a session has one claimant at a time")]
    AlreadyClaimed {
        /// The current claimant.
        by: ObserverId,
    },
    #[error("the runtime is shutting down and attaches no new observers")]
    ShuttingDown,
    #[error(transparent)]
    Store(#[from] SessionStoreError),
    /// A write to the session that the journal store refused while the
    /// attach waited for its turn.
    #[error("the session store refused a write to the session ahead of the attach: {refusal}")]
    BehindRefusedWrite {
        /// The store's refusal.
        refusal: SessionStoreError,
    },
    /// The run the attach went with ended before its `Accepted` was
    /// journaled, with no refusal from the journal store.
    #[error("run `{run}` ended before its `Accepted` was journaled")]
    RunEndedBeforeAccepted { run: RunId },
}

/// How many observers a session has, by what each declared.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize)]
pub struct ObserverCounts {
    pub collecting: usize,
    pub claiming: usize,
    /// Observers of either kind with presence.
    pub present: usize,
}

/// The observers attached to one session.
#[derive(Default)]
pub(super) struct ObserverSet {
    collecting: HashMap<ObserverId, Observer>,
    claimant: Option<Observer>,
}

impl ObserverSet {
    /// Adds `observer`. A claiming observer is refused with the current
    /// claimant's id if there is one. A collecting observer is always added.
    pub(super) fn attach(&mut self, observer: Observer) -> Result<(), ObserverId> {
        if observer.kind == ObserverKind::Claiming {
            if let Some(holder) = &self.claimant {
                return Err(holder.id.clone());
            }
            self.claimant = Some(observer);
        } else {
            self.collecting.insert(observer.id.clone(), observer);
        }
        Ok(())
    }

    /// Removes observer `id` and returns it, with whether it held the claim.
    pub(super) fn detach(&mut self, id: &ObserverId) -> Option<(Observer, bool)> {
        if self
            .claimant
            .as_ref()
            .is_some_and(|holder| holder.id == *id)
        {
            return self.claimant.take().map(|holder| (holder, true));
        }
        self.collecting.remove(id).map(|observer| (observer, false))
    }

    pub(super) fn claimant(&self) -> Option<&ObserverId> {
        self.claimant.as_ref().map(|holder| &holder.id)
    }

    pub(super) fn attendance(&self) -> Attendance {
        Attendance {
            present: self.all().any(|observer| observer.presence),
            claimed: self.claimant.is_some(),
        }
    }

    pub(super) fn is_empty(&self) -> bool {
        self.claimant.is_none() && self.collecting.is_empty()
    }

    pub(super) fn counts(&self) -> ObserverCounts {
        ObserverCounts {
            collecting: self.collecting.len(),
            claiming: usize::from(self.claimant.is_some()),
            present: self.all().filter(|observer| observer.presence).count(),
        }
    }

    fn all(&self) -> impl Iterator<Item = &Observer> {
        self.collecting.values().chain(self.claimant.iter())
    }
}

/// An observer's attachment to a session, and the session's events it reads.
#[must_use = "dropping the subscription detaches the observer"]
pub struct Subscription {
    observer: Observer,
    events: JournalSubscription,
    /// Where `events` would start again: after the last item it delivered.
    next: Cursor,
    /// The signal that the session record `events` reads from was replaced.
    superseded: Option<Pin<Box<WaitForCancellationFutureOwned>>>,
    attachment: Option<Attachment>,
}

impl Subscription {
    /// `events` reads `record`'s journal from `from`.
    pub(super) fn new(
        observer: Observer,
        events: JournalSubscription,
        from: Cursor,
        record: &SessionRecord,
        shared: Weak<Shared>,
    ) -> Self {
        let attachment = Attachment {
            shared,
            session: record.id.clone(),
            observer: observer.id.clone(),
        };
        Self {
            observer,
            events,
            next: from,
            superseded: Some(Box::pin(record.superseded.clone().cancelled_owned())),
            attachment: Some(attachment),
        }
    }

    /// Moves the stream to the journal of the record that replaced the one
    /// it was reading, starting after the last item it delivered. The store
    /// holds everything in between, including what the other writer
    /// appended. When this process no longer holds the session there is
    /// nothing to move to, and the old stream ends with its record.
    fn follow_reopen(&mut self) {
        let current = self.attachment.as_ref().and_then(|attachment| {
            let shared = attachment.shared.upgrade()?;
            shared.lock_sessions().get(&attachment.session).cloned()
        });
        self.superseded = current.map(|record| {
            self.events = record.journal.subscribe(self.next);
            Box::pin(record.superseded.clone().cancelled_owned())
        });
    }

    pub fn observer(&self) -> &Observer {
        &self.observer
    }

    /// Whether the subscription has delivered every item through the given
    /// number, or will never deliver the ones it has not: a gap it delivered
    /// resumes after them. `None` names no number, which every subscription
    /// has passed.
    pub(super) fn has_passed(&self, number: Option<SequenceNumber>) -> bool {
        let Some(number) = number else {
            return true;
        };
        match self.next {
            Cursor::After(delivered) => delivered >= number,
            Cursor::From(first_undelivered) => first_undelivered > number,
            // A live cursor is pinned to a number before the subscription
            // is made, so `next` is never live.
            Cursor::Start | Cursor::Live => false,
        }
    }

    /// Detaches the observer and waits until the session's stream records
    /// it. Dropping the subscription also detaches, but records it in the
    /// background.
    pub async fn detach(mut self) {
        if let Some(attachment) = self.attachment.take() {
            attachment.detach().await;
        }
    }
}

impl Stream for Subscription {
    type Item = JournalItem;

    /// Reads the next item of the session's stream. When the session's
    /// record has been replaced, the items the old journal already holds for
    /// this reader go out first, and only then does the stream move to the
    /// new journal. Every one of them is on the record, and handing them on
    /// spares the reader a gap when the store no longer holds them.
    fn poll_next(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        let this = self.get_mut();
        let item = loop {
            let superseded = this
                .superseded
                .as_mut()
                .is_some_and(|superseded| superseded.as_mut().poll(cx).is_ready());
            if !superseded {
                break std::task::ready!(this.events.as_mut().poll_next(cx));
            }
            match this.events.as_mut().poll_next(cx) {
                Poll::Ready(Some(item)) => break Some(item),
                Poll::Ready(None) | Poll::Pending => this.follow_reopen(),
            }
        };
        if let Some(item) = &item {
            match item {
                JournalItem::Recorded(event) => this.next = Cursor::After(event.seq),
                JournalItem::Gap { resumed_at } => this.next = Cursor::From(*resumed_at),
                JournalItem::Unknown { seq, .. } => this.next = Cursor::After(*seq),
                // A read that failed reached no place to start again from.
                JournalItem::StoreUnreadable { .. } => {}
            }
        }
        Poll::Ready(item)
    }
}

impl Drop for Subscription {
    fn drop(&mut self) {
        if let Some(attachment) = self.attachment.take() {
            drop(attachment.release());
        }
    }
}

impl std::fmt::Debug for Subscription {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Subscription")
            .field("observer", &self.observer)
            .finish_non_exhaustive()
    }
}

/// The half of a subscription that detaches its observer.
struct Attachment {
    shared: Weak<Shared>,
    session: SessionId,
    observer: ObserverId,
}

impl Attachment {
    /// Releases the observer (see `Shared::release_observer`).
    fn release(self) -> Option<oneshot::Receiver<()>> {
        self.shared
            .upgrade()?
            .release_observer(&self.session, &self.observer)
    }

    /// Like [`release`](Self::release), but waits for the detach to be
    /// written. A caller that stops waiting leaves the write to finish.
    async fn detach(self) {
        if let Some(written) = self.release() {
            let _ = written.await;
        }
    }
}

/// An attach whose caller went while its attach event was still being
/// appended.
pub(super) struct DroppedAttach {
    /// The append of the observer's attach event.
    attach: PendingAppend,
    /// The observer, with its detach counted.
    detached: Detached,
}

/// An observer removed from its session.
pub(super) struct Detached {
    session: Arc<SessionRecord>,
    write: SessionWrite,
    observer: Observer,
    /// The session's live run.
    live: Option<Arc<RunRecord>>,
    /// The session's waiting runs at detach.
    waiting_runs: Vec<Arc<RunRecord>>,
    /// Whether the observer held the session's claim.
    claimant: bool,
}

impl Detached {
    /// Losing the claim stops each live or waiting run under `cancel`.
    pub(super) fn react_unclaimed(&self) {
        if !self.claimant {
            return;
        }
        for run in self.live.iter().chain(&self.waiting_runs) {
            if run.liveness().policy == LivenessPolicy::Cancel {
                run.stop(CancelCause::Unclaimed, None);
            }
        }
    }
}

impl Shared {
    /// Right away, removes the given observer from the given session and
    /// acts on a lost claim (see `Detached::react_unclaimed`). Then hands the
    /// detach to the recorder to write as `Released`. The returned receiver
    /// resolves once the detach is written, or once the recorder drops it.
    /// Returns `None` if this process does not hold the session or the
    /// observer is not attached to it.
    ///
    /// Stopping the run does not wait for the journal. Instead, the run's
    /// ending waits for the detach, so the stream shows the lost claim
    /// before the run's ending.
    pub(super) fn release_observer(
        &self,
        session: &SessionId,
        observer: &ObserverId,
    ) -> Option<oneshot::Receiver<()>> {
        let detached = self.unregister(session, observer)?;
        detached.react_unclaimed();
        let (recorded, written) = oneshot::channel();
        self.hand_off(Chore::Detach { detached, recorded });
        Some(written)
    }

    /// Takes the given observer off its session at once, because the caller
    /// of its attach has gone away. The given append is still appending the
    /// observer's attach event. Hands the recorder the work of settling the
    /// observer once the store answers that append (see
    /// `settle_dropped_attach`).
    ///
    /// The observer is taken off the way `unregister` takes it off, so its
    /// detach is counted now and keeps the session held. The lost claim is
    /// not acted on yet. Nothing goes to the recorder when this process does
    /// not hold the session or the observer is not attached to it.
    pub(super) fn hand_off_dropped_attach(
        &self,
        session: &SessionId,
        observer: &ObserverId,
        attach: PendingAppend,
    ) {
        if let Some(detached) = self.unregister(session, observer) {
            self.hand_off(Chore::DroppedAttach(DroppedAttach { attach, detached }));
        }
    }

    /// Waits for the store's answer to a dropped attach's event, then acts
    /// on it. If the store took the attach event, the observer is handled
    /// like a released one (see `release_observer`): its lost claim is
    /// acted on, and its detach is written as `Released` in its turn among
    /// the session's writes. If the store refused the attach event, or its
    /// append panicked, the event is on no stream. Then no detach is
    /// written, the claim is not acted on, the detach's turn is given up,
    /// and the session is let go if it then holds nothing.
    pub(super) async fn settle_dropped_attach(&self, dropped: DroppedAttach) {
        let DroppedAttach { attach, detached } = dropped;
        let landed = matches!(
            std::panic::AssertUnwindSafe(attach).catch_unwind().await,
            Ok(Ok(_))
        );
        if landed {
            detached.react_unclaimed();
            self.record_detach(detached, DetachCause::Released).await;
        } else {
            let session = detached.session.id.clone();
            drop(detached);
            self.let_go_if_idle(&session);
        }
    }

    /// Removes the observer from its session and updates the live run's
    /// attendance. Returns `None` if this process does not hold the session
    /// or the observer is not attached to it. Holds the sessions lock
    /// throughout, so the observer comes off the current record and not one
    /// a reopen is replacing. The returned `Detached` holds the detach's
    /// place among the session's writes until it is dropped.
    pub(super) fn unregister(
        &self,
        session: &SessionId,
        observer: &ObserverId,
    ) -> Option<Detached> {
        let sessions = self.lock_sessions();
        let session = Arc::clone(sessions.get(session)?);
        let mut state = session.lock();
        let (observer, claimant) = state.observers.detach(observer)?;
        // Counted before the run is checked. The run's ending reads the count
        // without the session lock, so either it sees this write and waits
        // for it, or the run is past stopping below and is not named.
        let write = session.begin_session_write();
        // A run whose stream has ended already has its ending decided, so
        // the detach does not name it and losing the claim does not reach it.
        let live = state.live.clone().filter(|live| live.stoppable());
        if let Some(live) = &live {
            live.mirror(state.observers.attendance());
        }
        // Capture the runs before releasing the lock. A waiting run may
        // start before the detach is written, or another start may arrive.
        let waiting_runs = if claimant {
            state
                .admitted_to_queue
                .iter()
                .chain(state.queued_starts.values().map(|start| &start.record))
                .cloned()
                .collect()
        } else {
            Vec::new()
        };
        drop(state);
        drop(sessions);
        Some(Detached {
            session,
            write,
            observer,
            live,
            waiting_runs,
            claimant,
        })
    }

    /// Writes `ObserverDetached` to the session's stream, then
    /// `ClaimsExhausted` if the observer held the claim of a run that was
    /// still going, and lets the session go if it is then idle. Both are
    /// emitted at once, and each is written in its turn until the journal
    /// store takes it (see [`SessionJournal::append_until_recorded`]). The
    /// writes go to the session's current journal, which is a new one if the
    /// session was reopened after a fence (two writers detected).
    ///
    /// Both events have the run's id, so they wait until the run is
    /// accepted or never will be. For a run never accepted, the detach has
    /// no run id, and no `ClaimsExhausted` is written.
    ///
    /// [`SessionJournal::append_until_recorded`]: crate::journal::SessionJournal::append_until_recorded
    pub(super) async fn record_detach(&self, detached: Detached, because: DetachCause) {
        let live = match &detached.live {
            Some(live) => match live.wait_for_acceptance().await {
                Acceptance::Accepted => Some(live),
                Acceptance::Never => None,
            },
            None => None,
        };
        let current_journal = || {
            self.lock_sessions().get(&detached.session.id).map_or_else(
                || Arc::clone(&detached.session.journal),
                |open_session| Arc::clone(&open_session.journal),
            )
        };
        let journal = current_journal();
        let run_id = live.map(|live| live.id);
        let event = LifecycleEvent::ObserverDetached {
            observer: detached.observer.clone(),
            because,
        };
        let detach = journal.emit(run_id, SessionEventPayload::Lifecycle(event));
        let claims_exhausted = live.filter(|_| detached.claimant).map(|live| {
            journal.emit(
                Some(live.id),
                SessionEventPayload::Lifecycle(LifecycleEvent::ClaimsExhausted),
            )
        });
        detached.write.turn().await;
        let journal = current_journal();
        // A write given up is logged by the journal.
        let _ = journal.append_until_recorded(detach).await;
        if let Some(claims_exhausted) = claims_exhausted {
            let _ = journal.append_until_recorded(claims_exhausted).await;
        }
        let id = detached.session.id.clone();
        drop(detached);
        self.let_go_if_idle(&id);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn observer(id: &str, kind: ObserverKind, presence: bool) -> Observer {
        Observer {
            id: ObserverId::new(id).unwrap(),
            kind,
            presence,
        }
    }

    /// One claimant at a time, any number of collectors, and presence
    /// counted across both.
    #[test]
    fn the_set_holds_one_claimant_and_counts_presence_across_kinds() {
        let mut set = ObserverSet::default();
        assert!(set.is_empty());

        set.attach(observer("c1", ObserverKind::Collecting, false))
            .unwrap();
        set.attach(observer("c2", ObserverKind::Collecting, true))
            .unwrap();
        set.attach(observer("k1", ObserverKind::Claiming, false))
            .unwrap();
        assert_eq!(
            set.attach(observer("k2", ObserverKind::Claiming, true)),
            Err(ObserverId::new("k1").unwrap())
        );
        assert_eq!(
            set.counts(),
            ObserverCounts {
                collecting: 2,
                claiming: 1,
                present: 1,
            }
        );
        assert_eq!(
            set.attendance(),
            Attendance {
                present: true,
                claimed: true,
            }
        );

        let (gone, was_claimant) = set.detach(&ObserverId::new("k1").unwrap()).unwrap();
        assert_eq!(gone.id, ObserverId::new("k1").unwrap());
        assert!(was_claimant);
        assert!(!set.attendance().claimed);
        assert_eq!(set.detach(&ObserverId::new("k1").unwrap()), None);

        let (_, was_claimant) = set.detach(&ObserverId::new("c2").unwrap()).unwrap();
        assert!(!was_claimant);
        assert!(!set.attendance().present);
        assert!(!set.is_empty());
    }
}
