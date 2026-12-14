//! The observers attached to a session, what each one declared, and the
//! subscription each holds while it is attached.
//!
//! An observer attaches to a session, not to a run. It declares whether it
//! collects or claims, and whether it has presence. Because the attach is
//! on the session, a client that claims a session and then starts a run is
//! the claimant from the run's first event. A session has at most one claim
//! and any number of collecting observers. A claim is held with a token, and
//! every observer that attached with the claim's token holds it together.
//!
//! The set of a session's observers is the fold of its journaled attach
//! events and of the detaches that have happened: an observer joins it when
//! its `ObserverAttached` lands (see [`ObserverProjection`]), and leaves it
//! when its subscription is dropped or detached, before its
//! `ObserverDetached`, recorded as [`DetachCause::Released`], is written. An
//! `ObserversReset` empties it, so a reader of the journal folds the
//! observers from the last one.

use std::collections::HashMap;
use std::future::Future;
use std::pin::Pin;
use std::sync::{Arc, Weak};
use std::task::{Context, Poll};

use aura_events::claim::{ClaimToken, ClaimTokenHash};
use aura_events::run::{
    CancelCause, DetachCause, LifecycleEvent, LivenessPolicy, Observer, ObserverId, ObserverKind,
    SessionEvent, SessionEventPayload,
};
use aura_events::{RunId, SequenceNumber, SessionId};
use futures::{FutureExt, Stream};
use serde::Serialize;
use tokio::sync::oneshot;
use tokio_util::sync::WaitForCancellationFutureOwned;

use crate::journal::{Cursor, JournalItem, JournalSubscription, PendingAppend};
use crate::run_context::Attendance;
use crate::session_store::SessionStoreError;

use super::claim_key::ClaimKey;
use super::record::{Acceptance, RunRecord, SessionRecord, SessionState, SessionWrite};
use super::recorder::Chore;
use super::{Shared, new_observer_id};

/// How an observer attaches to a session.
#[derive(Debug, Clone)]
pub struct Attach {
    pub(super) role: ObserverRole,
    /// Whether something that can answer a prompt is behind this observer.
    pub(super) presence: bool,
    /// Where in the session's stream the subscription starts.
    pub(super) from: Cursor,
}

/// Whether an observer collects, or claims and with what token.
#[derive(Debug, Clone)]
pub(super) enum ObserverRole {
    Collecting,
    Claiming(ClaimToken),
}

impl Attach {
    /// A collecting observer, without presence, that reads only new events.
    pub fn collecting() -> Self {
        Self {
            role: ObserverRole::Collecting,
            presence: false,
            from: Cursor::Live,
        }
    }

    /// A claiming observer that presents the given token, without presence,
    /// that reads only new events.
    pub fn claiming(token: ClaimToken) -> Self {
        Self {
            role: ObserverRole::Claiming(token),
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
    /// The session's claim is held with another token.
    #[error("observer `{by}` holds the session's claim with another token")]
    AlreadyClaimed {
        /// The oldest observer holding the claim.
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

/// An observer on its way to a session, with the hash of the token it
/// claims with.
#[derive(Debug, Clone)]
pub(super) struct AttachingObserver {
    pub(super) observer: Observer,
    pub(super) claim_token_hash: Option<ClaimTokenHash>,
}

impl AttachingObserver {
    /// A new observer as the given attach declares it. A claiming observer's
    /// kind is `Claiming` and its token is hashed under the given key. A
    /// collecting observer has no hash.
    pub(super) fn new(how: &Attach, claim_key: &ClaimKey) -> Self {
        let (kind, claim_token_hash) = match &how.role {
            ObserverRole::Collecting => (ObserverKind::Collecting, None),
            ObserverRole::Claiming(token) => (ObserverKind::Claiming, Some(claim_key.hash(token))),
        };
        Self {
            observer: Observer {
                id: new_observer_id(),
                kind,
                presence: how.presence,
            },
            claim_token_hash,
        }
    }

    /// The observer's attach event.
    pub(super) fn attached_event(&self) -> LifecycleEvent {
        LifecycleEvent::ObserverAttached {
            observer: self.observer.clone(),
            claim_token_hash: self.claim_token_hash,
        }
    }

    /// The observer an attach event records. `None` for a claiming observer
    /// recorded without a hash, which no claim can hold.
    fn from_attached_event(
        observer: &Observer,
        claim_token_hash: Option<ClaimTokenHash>,
    ) -> Option<Self> {
        let claim_token_hash = if observer.kind == ObserverKind::Claiming {
            Some(claim_token_hash?)
        } else {
            None
        };
        Some(Self {
            observer: observer.clone(),
            claim_token_hash,
        })
    }
}

/// The observers attached to one session: the fold of its landed attach
/// events, less the observers that have detached.
#[derive(Default)]
pub(super) struct ObserverSet {
    collecting: HashMap<ObserverId, Observer>,
    claim: Option<Claim>,
}

/// A session's claim.
pub(super) struct Claim {
    /// The hash of the token the claim is held with.
    pub(super) token_hash: ClaimTokenHash,
    /// The observers that hold it, oldest first.
    pub(super) holders: Vec<Observer>,
}

impl Claim {
    fn oldest_holder(&self) -> &ObserverId {
        &self
            .holders
            .first()
            .expect("a claim ends with its last holder")
            .id
    }
}

/// What an observer's detach did to its session's claim.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum ClaimAfterDetach {
    /// The observer did not hold the claim.
    Untouched,
    /// Another observer still holds the claim.
    StillHeld,
    /// The observer was the claim's last holder, and the claim is gone.
    Ended,
}

impl ObserverSet {
    /// Adds the given observer, whose attach event has landed. A collecting
    /// observer is always added. A claiming observer takes the claim when
    /// the session has none, and joins it when it presented the claim's
    /// token. With another token it is refused with the id of the claim's
    /// oldest holder, as [`claimant_refusing_attach`](Self::claimant_refusing_attach)
    /// says before the event is appended.
    pub(super) fn attach(&mut self, attaching: &AttachingObserver) -> Result<(), ObserverId> {
        if let Some(by) = self.claimant_refusing_attach(attaching) {
            return Err(by.clone());
        }
        let observer = attaching.observer.clone();
        let Some(token_hash) = attaching.claim_token_hash else {
            self.collecting.insert(observer.id.clone(), observer);
            return Ok(());
        };
        match &mut self.claim {
            Some(claim) => claim.holders.push(observer),
            None => {
                self.claim = Some(Claim {
                    token_hash,
                    holders: vec![observer],
                });
            }
        }
        Ok(())
    }

    /// The oldest holder of the session's claim, when the claim refuses the
    /// given observer: a claiming observer whose token hash is not the
    /// claim's. `None` for a collecting observer.
    pub(super) fn claimant_refusing_attach(
        &self,
        attaching: &AttachingObserver,
    ) -> Option<&ObserverId> {
        let presented = attaching.claim_token_hash.as_ref()?;
        self.claimant_refusing(Some(presented))
    }

    /// Removes observer `id` and returns it, with what that did to the
    /// claim.
    pub(super) fn detach(&mut self, id: &ObserverId) -> Option<(Observer, ClaimAfterDetach)> {
        if let Some(claim) = &mut self.claim
            && let Some(at) = claim.holders.iter().position(|holder| holder.id == *id)
        {
            let holder = claim.holders.remove(at);
            if claim.holders.is_empty() {
                self.claim = None;
                return Some((holder, ClaimAfterDetach::Ended));
            }
            return Some((holder, ClaimAfterDetach::StillHeld));
        }
        self.collecting
            .remove(id)
            .map(|observer| (observer, ClaimAfterDetach::Untouched))
    }

    /// The oldest observer that holds the session's claim.
    pub(super) fn claimant(&self) -> Option<&ObserverId> {
        self.claim.as_ref().map(Claim::oldest_holder)
    }

    /// The oldest holder of the session's claim, when the given token hash
    /// is not the claim's: the observer that refuses a claiming attach, or
    /// a start, that presents it. `None` when the session has no claim or
    /// the hash is the claim's.
    pub(super) fn claimant_refusing(
        &self,
        presented: Option<&ClaimTokenHash>,
    ) -> Option<&ObserverId> {
        self.claim
            .as_ref()
            .filter(|claim| presented != Some(&claim.token_hash))
            .map(Claim::oldest_holder)
    }

    #[cfg(test)]
    pub(super) fn claim(&self) -> Option<&Claim> {
        self.claim.as_ref()
    }

    pub(super) fn attendance(&self) -> Attendance {
        Attendance {
            present: self.all().any(|observer| observer.presence),
            claimed: self.claim.is_some(),
        }
    }

    pub(super) fn is_empty(&self) -> bool {
        self.claim.is_none() && self.collecting.is_empty()
    }

    pub(super) fn counts(&self) -> ObserverCounts {
        ObserverCounts {
            collecting: self.collecting.len(),
            claiming: self.claim.as_ref().map_or(0, |claim| claim.holders.len()),
            present: self.all().filter(|observer| observer.presence).count(),
        }
    }

    fn all(&self) -> impl Iterator<Item = &Observer> {
        let holders = self.claim.iter().flat_map(|claim| claim.holders.iter());
        self.collecting.values().chain(holders)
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
            observer: observer.clone(),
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
    observer: Observer,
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
    /// The observer's detach, written if the attach lands.
    detach: PendingDetach,
}

/// An observer's detach, counted among its session's writes and not yet
/// written.
pub(super) struct PendingDetach {
    session: SessionId,
    observer: Observer,
    write: SessionWrite,
    /// The run that was live when the detach was counted.
    live: Option<Arc<RunRecord>>,
}

impl PendingDetach {
    /// Counts the given observer's detach among the given session's writes,
    /// with the given state of the session, which the caller holds locked.
    fn count(session: &SessionRecord, state: &SessionState, observer: Observer) -> Self {
        // Counted before the run is checked. The run's ending reads the count
        // without the session lock, so either it sees this write and waits
        // for it, or the run is past stopping below and is not named.
        let write = session.begin_session_write();
        // A run whose stream has ended already has its ending decided, so
        // the detach does not name it and losing the claim does not reach it.
        let live = state.live.clone().filter(|live| live.stoppable());
        Self {
            session: session.id.clone(),
            observer,
            write,
            live,
        }
    }
}

/// Stops the given run as `Unclaimed` if the detach ended the session's
/// claim and the run's liveness policy is Cancel. Under other policies the
/// run goes on. A run nobody claimed, one a collecting observer left, and
/// one whose claim another holder still holds, are not touched.
fn stop_if_unclaimed(live: Option<&Arc<RunRecord>>, claim: ClaimAfterDetach) {
    if claim != ClaimAfterDetach::Ended {
        return;
    }
    if let Some(live) = live
        && live.liveness().policy == LivenessPolicy::Cancel
    {
        live.stop(CancelCause::Unclaimed, None);
    }
}

/// The runtime's view of its sessions' journals that keeps each session's
/// observer set.
pub(super) struct ObserverProjection {
    shared: Weak<Shared>,
}

impl ObserverProjection {
    /// The view over the given runtime's sessions. It holds the runtime
    /// weakly, since the runtime holds the journals and each journal holds
    /// this view.
    pub(super) fn new(shared: &Arc<Shared>) -> Self {
        Self {
            shared: Arc::downgrade(shared),
        }
    }

    /// Adds the observer of an `ObserverAttached` to its session's set, and
    /// writes the set's attendance onto the session's live run. It runs
    /// inside the journal's serialization of appends, so the attach that
    /// checked the claim under the journal's lock (see `write_attach`) is in
    /// the set before any other attach checks it. An `ObserversReset` empties
    /// the set, and writes the empty set's attendance onto the live run. Any
    /// other event changes nothing here: a detach takes its observer off the
    /// set under the same lock, just before its event is written (see
    /// `Shared::record_detach`). A claiming attach with no hash, or one the
    /// set refuses, is logged and left out.
    pub(super) fn apply(&self, event: &SessionEvent) {
        let (observer, claim_token_hash) = match &event.payload {
            SessionEventPayload::Lifecycle(LifecycleEvent::ObserverAttached {
                observer,
                claim_token_hash,
            }) => (observer, claim_token_hash),
            SessionEventPayload::Lifecycle(LifecycleEvent::ObserversReset) => {
                self.reset_observers(&event.session_id);
                return;
            }
            _ => return,
        };
        let Some(shared) = self.shared.upgrade() else {
            return;
        };
        let Some(attaching) = AttachingObserver::from_attached_event(observer, *claim_token_hash)
        else {
            tracing::warn!(session_id = %event.session_id, seq = %event.seq, "a claiming attach has no claim token hash; leaving it out of the session's observers");
            return;
        };
        // The sessions lock is held until the record's own is taken, as a
        // reopen takes them, so the observer joins the set the session has.
        let sessions = shared.lock_sessions();
        let Some(session) = sessions.get(&event.session_id).cloned() else {
            return;
        };
        let mut state = session.lock();
        drop(sessions);
        if let Err(by) = state.observers.attach(&attaching) {
            tracing::warn!(session_id = %event.session_id, seq = %event.seq, claimant = %by, "an attach landed against another token's claim; leaving it out of the session's observers");
            return;
        }
        // A run whose stream has ended is past what the observer declares.
        if let Some(live) = state.live.as_ref().filter(|live| live.stoppable()) {
            live.mirror(state.observers.attendance());
        }
    }

    /// Empties the observer set of the given session, when this process
    /// holds it, and writes the empty set's attendance onto its live run.
    fn reset_observers(&self, session: &SessionId) {
        let Some(shared) = self.shared.upgrade() else {
            return;
        };
        // Taken as `apply` takes them, so the set emptied is the one the
        // session has.
        let sessions = shared.lock_sessions();
        let Some(record) = sessions.get(session).cloned() else {
            return;
        };
        let mut state = record.lock();
        drop(sessions);
        state.observers = ObserverSet::default();
        if let Some(live) = state.live.as_ref().filter(|live| live.stoppable()) {
            live.mirror(state.observers.attendance());
        }
    }
}

impl Shared {
    /// Counts the given observer's detach among the given session's writes
    /// at once, which fixes its place in the session's line, and hands it to
    /// the recorder to write as `Released` (see `record_detach`). The
    /// returned receiver resolves once the detach is written, or once the
    /// recorder drops it. Returns `None` if this process does not hold the
    /// session.
    ///
    /// The observer stays in the session's set until the detach's turn, so
    /// an attach counted before it is in the set when the detach decides
    /// what it did to the claim.
    pub(super) fn release_observer(
        &self,
        session: &SessionId,
        observer: &Observer,
    ) -> Option<oneshot::Receiver<()>> {
        let pending = self.count_detach(session, observer)?;
        let (recorded, written) = oneshot::channel();
        self.hand_off(Chore::Detach { pending, recorded });
        Some(written)
    }

    /// Counts the given observer's detach among the session's writes, and
    /// notes the run that is live now. `None` if this process does not hold
    /// the session. The returned detach holds its place among the session's
    /// writes until it is written or dropped.
    pub(super) fn count_detach(
        &self,
        session: &SessionId,
        observer: &Observer,
    ) -> Option<PendingDetach> {
        let record = self.lock_sessions().get(session).cloned()?;
        let state = record.lock();
        Some(PendingDetach::count(&record, &state, observer.clone()))
    }

    /// Hands the recorder an attach whose caller has gone away while the
    /// given append is still appending its event. The observer's detach is
    /// counted now among the session's writes, after the attach's own, and
    /// keeps the session held until the recorder settles it (see
    /// `settle_dropped_attach`). The detach names the run that is live now,
    /// since that run's ending waits for it. Nothing goes to the recorder
    /// when this process does not hold the session.
    pub(super) fn hand_off_dropped_attach(
        &self,
        session: &SessionId,
        observer: &Observer,
        attach: PendingAppend,
    ) {
        if let Some(detach) = self.count_detach(session, observer) {
            self.hand_off(Chore::DroppedAttach(DroppedAttach { attach, detach }));
        }
    }

    /// Waits for the store's answer to a dropped attach's event, then acts
    /// on it. If the store took the attach event, the observer joined the
    /// session's set when it landed, and it is now detached like a released
    /// one (see `record_detach`). If the store refused the attach event, or
    /// its append panicked, the observer never joined the set. Then nothing
    /// is written, no claim or run is touched, the detach's turn is given
    /// up, and the session is let go if it then holds nothing.
    pub(super) async fn settle_dropped_attach(&self, dropped: DroppedAttach) {
        let DroppedAttach { attach, detach } = dropped;
        let landed = matches!(
            std::panic::AssertUnwindSafe(attach).catch_unwind().await,
            Ok(Ok(_))
        );
        if landed {
            self.record_detach(detach, DetachCause::Released).await;
        } else {
            let session = detach.session.clone();
            drop(detach);
            self.let_go_if_idle(&session);
        }
    }

    /// Writes the given observer's detach in its turn among the session's
    /// writes, and lets the session go if it is then idle.
    ///
    /// The `ObserverDetached` is emitted first, with its id and time. It
    /// names the run that was live when the detach was counted, so it waits
    /// until that run is accepted or never will be, and for a run never
    /// accepted it has no run id.
    ///
    /// When the detach's turn comes, it takes the append lock of the
    /// session's current journal (a new one if the session was reopened
    /// after a fence, two writers detected) and, with the lock held, once:
    ///
    /// 1. takes the observer out of the session's set;
    /// 2. decides what that did to the claim, against the set as the landed
    ///    events have made it;
    /// 3. writes the set's attendance onto the live run;
    /// 4. under `cancel`, stops the run as `Unclaimed` when the claim ended,
    ///    and so the run holding the session and each run queued behind it,
    ///    as the session's line reads at this turn;
    /// 5. makes the first try of `ObserverDetached`.
    ///
    /// A detach records something that has happened, so nothing refuses it:
    /// a refused `ObserverDetached` is tried again until the store takes it,
    /// or given up when no later try can land it, and each later try takes
    /// the lock again. Once it lands, `ClaimsExhausted` follows the same way
    /// when the claim ended on an accepted run. The decision is never made
    /// again on a later try.
    ///
    /// The lock is held only for a try, so the run's own output goes on
    /// landing while the store refuses the detach. Nothing that changes the
    /// claim can land between the decision and the events that record it:
    /// the detach's write stays counted until its events are written, and
    /// every later attach, detach, stop or run's `Accepted` waits its turn
    /// behind it (an attach or a start behind a refused write fails with
    /// `BehindRefusedWrite`). A drain aborts the recorder, which ends the
    /// tries.
    ///
    /// An observer that is not in the set, because this process lost track
    /// of it, is not detached again, and nothing is written.
    pub(super) async fn record_detach(&self, pending: PendingDetach, because: DetachCause) {
        let PendingDetach {
            session,
            observer,
            write,
            live,
        } = pending;
        let live = match live {
            Some(live) => match live.wait_for_acceptance().await {
                Acceptance::Accepted => Some(live),
                Acceptance::Never => None,
            },
            None => None,
        };
        let Some(record) = self.lock_sessions().get(&session).cloned() else {
            return;
        };
        let detach = record.journal.emit(
            live.as_ref().map(|live| live.id),
            SessionEventPayload::Lifecycle(LifecycleEvent::ObserverDetached {
                observer: observer.clone(),
                because,
            }),
        );
        write.turn().await;

        // A reopen may replace the record while the detach waits for its
        // journal's lock, so the detach is tried on the record that is
        // current once the lock is held, and again on a newer one.
        let (record, permit, claim) = loop {
            let Some(record) = self.lock_sessions().get(&session).cloned() else {
                return;
            };
            let permit = record.journal.append_permit().await;
            match self.detach_from_current_record(&record, &observer.id) {
                DetachFromRecord::RecordReplaced => {}
                DetachFromRecord::ObserverNotInSet => {
                    drop(permit);
                    drop(write);
                    self.let_go_if_idle(&session);
                    return;
                }
                DetachFromRecord::Detached(claim) => break (record, permit, claim),
            }
        };
        stop_if_unclaimed(live.as_ref(), claim);
        // The session's line is read under the journal's lock, so the run
        // holding the session and the runs queued behind it are the ones the
        // landed events give at the detach's turn, a run that took the
        // session while the detach waited included.
        let runs_in_line: Vec<RunId> = {
            let state = record.lock();
            state
                .queue
                .holder()
                .map(|holder| holder.run_id)
                .into_iter()
                .chain(state.queue.queued().map(|queued| queued.run.run_id))
                .collect()
        };
        for run in runs_in_line {
            stop_if_unclaimed(self.run(&run).as_ref(), claim);
        }
        let claims_exhausted = live
            .as_ref()
            .filter(|_| claim == ClaimAfterDetach::Ended)
            .map(|live| {
                record.journal.emit(
                    Some(live.id),
                    SessionEventPayload::Lifecycle(LifecycleEvent::ClaimsExhausted),
                )
            });
        // A write given up is logged by the journal.
        let detached = permit.write_until_recorded(detach).await;
        if detached.is_ok()
            && let Some(claims_exhausted) = claims_exhausted
        {
            drop(record.journal.append_until_recorded(claims_exhausted).await);
        }
        drop(write);
        self.let_go_if_idle(&session);
    }

    /// Takes the given observer out of the set of the given record, and
    /// writes the set's attendance onto the record's live run, when the
    /// record is still its session's current one. The check and the change
    /// are made under one hold of the sessions lock, taken before the
    /// record's own lock, as a reopen takes them (see `admit` and
    /// `SessionRecord::reopening`). So a reopen moves the set to the new
    /// record either with the observer in it, and the detach is tried on
    /// the new record, or without it.
    fn detach_from_current_record(
        &self,
        record: &Arc<SessionRecord>,
        observer: &ObserverId,
    ) -> DetachFromRecord {
        let sessions = self.lock_sessions();
        let is_current = sessions
            .get(&record.id)
            .is_some_and(|current| Arc::ptr_eq(current, record));
        if !is_current {
            return DetachFromRecord::RecordReplaced;
        }
        let mut state = record.lock();
        drop(sessions);
        let Some((_, claim)) = state.observers.detach(observer) else {
            return DetachFromRecord::ObserverNotInSet;
        };
        if let Some(live) = state.live.as_ref().filter(|live| live.stoppable()) {
            live.mirror(state.observers.attendance());
        }
        DetachFromRecord::Detached(claim)
    }
}

/// What trying a detach on one record of its session came to.
enum DetachFromRecord {
    /// A reopen replaced the record.
    RecordReplaced,
    /// The observer is not in the record's set.
    ObserverNotInSet,
    /// The observer left the set, with what that did to the claim.
    Detached(ClaimAfterDetach),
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

    fn collecting(id: &str, presence: bool) -> AttachingObserver {
        AttachingObserver {
            observer: observer(id, ObserverKind::Collecting, presence),
            claim_token_hash: None,
        }
    }

    fn claiming(id: &str, token: u8, presence: bool) -> AttachingObserver {
        AttachingObserver {
            observer: observer(id, ObserverKind::Claiming, presence),
            claim_token_hash: Some(ClaimTokenHash::from_bytes([token; 32])),
        }
    }

    fn id(id: &str) -> ObserverId {
        ObserverId::new(id).unwrap()
    }

    /// One claim at a time, held by every observer with its token, any
    /// number of collectors, and presence counted across both.
    #[test]
    fn the_set_holds_one_claim_and_counts_presence_across_kinds() {
        let mut set = ObserverSet::default();
        assert!(set.is_empty());

        set.attach(&collecting("c1", false)).unwrap();
        set.attach(&collecting("c2", true)).unwrap();
        set.attach(&claiming("k1", 1, false)).unwrap();
        assert_eq!(set.attach(&claiming("k2", 2, true)), Err(id("k1")));
        set.attach(&claiming("k3", 1, false)).unwrap();
        assert_eq!(
            set.counts(),
            ObserverCounts {
                collecting: 2,
                claiming: 2,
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

        let (gone, claim) = set.detach(&id("k1")).unwrap();
        assert_eq!(gone.id, id("k1"));
        assert_eq!(claim, ClaimAfterDetach::StillHeld);
        assert!(set.attendance().claimed);
        assert_eq!(set.claimant(), Some(&id("k3")));
        assert_eq!(set.attach(&claiming("k2", 2, true)), Err(id("k3")));

        let (_, claim) = set.detach(&id("k3")).unwrap();
        assert_eq!(claim, ClaimAfterDetach::Ended);
        assert!(!set.attendance().claimed);
        assert_eq!(set.detach(&id("k3")), None);

        let (_, claim) = set.detach(&id("c2")).unwrap();
        assert_eq!(claim, ClaimAfterDetach::Untouched);
        assert!(!set.attendance().present);
        assert!(!set.is_empty());

        set.attach(&claiming("k2", 2, true)).unwrap();
        assert_eq!(set.claimant(), Some(&id("k2")));
    }

    /// A claim refuses every token but its own, and no claim refuses none.
    #[test]
    fn a_claim_refuses_only_another_token() {
        let mut set = ObserverSet::default();
        let own = ClaimTokenHash::from_bytes([1; 32]);
        let other = ClaimTokenHash::from_bytes([2; 32]);
        assert_eq!(set.claimant_refusing(Some(&other)), None);
        assert_eq!(set.claimant_refusing(None), None);

        set.attach(&claiming("k1", 1, false)).unwrap();
        assert_eq!(set.claimant_refusing(Some(&own)), None);
        assert_eq!(set.claimant_refusing(Some(&other)), Some(&id("k1")));
        assert_eq!(set.claimant_refusing(None), Some(&id("k1")));
    }
}
