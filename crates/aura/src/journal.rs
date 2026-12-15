//! A session's journal: the ordered record of everything its runs did and
//! everything that happened to them, and the source every observer reads.
//!
//! A run has one event channel, and whoever holds its receiver is the run's
//! only observer: present from the first byte, and if it stops polling, the
//! bounded channel fills and the run waits on it. That is the shape of a
//! request-bound agent, and it is why attaching to a run already underway was
//! impossible — a channel holds nothing. [`SessionJournal::drain`] makes the
//! journal the one reader of that receiver; the run's owner appends its
//! [`LifecycleEvent`]s through the same [`SessionJournal::append`], so a
//! session has one sequence; and anyone else reads it from a cursor through
//! [`SessionJournal::subscribe`], replay and live as one stream.
//!
//! The journal is also the record of each run's facts. Each event it stores
//! goes to the [`JournalProjection`] it was opened with before any live
//! follower gets it, and the runtime's projection builds every run's facts
//! from those events alone.
//!
//! A subscriber reads only what the store can give again: its events, gaps,
//! entries this binary cannot decode, and reads of the store that failed.
//! Each try of a write that the store refuses is signalled apart from the
//! stream, to the followers of the session's refusals inside the runtime.
//!
//! [`LifecycleEvent`]: aura_events::run::LifecycleEvent

use std::panic::AssertUnwindSafe;
use std::pin::Pin;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, OnceLock};
use std::task::{Context, Poll};
use std::time::Duration;

use aura_events::agent::AgentEvent;
use aura_events::run::{LifecycleEvent, SessionEvent, SessionEventPayload};
use aura_events::{RunId, SequenceNumber, SessionEventId, SessionId, Timestamp};
use bytes::Bytes;
use futures::{FutureExt, Stream, StreamExt};
use tokio::sync::{Mutex, OwnedMutexGuard, broadcast, mpsc};
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;
use tracing::Instrument;

use crate::session_store::{JournalEntry, JournalStore, SessionStoreError};

#[cfg_attr(
    not(test),
    expect(
        dead_code,
        reason = "no producer writes through the ordered writer yet"
    )
)]
pub(crate) mod writes;

use writes::{OrderedWriter, ReservedPlace, StalledJournalHook, WriteOutcome};

/// Live events buffered for a subscriber before it falls back to the store.
pub const LIVE_CAPACITY: usize = 1024;

/// The refused tries buffered for each follower of a session's refusals.
const REFUSALS_CAPACITY: usize = 64;

/// Entries a replay reads from the store at a time.
const REPLAY_PAGE: usize = 512;

/// How long [`SessionJournal::append_until_recorded`] waits before its
/// first retry.
pub(crate) const RETRY_FIRST_WAIT: Duration = Duration::from_millis(50);

/// The longest [`SessionJournal::append_until_recorded`] waits between two
/// tries.
pub(crate) const RETRY_LONGEST_WAIT: Duration = Duration::from_secs(5);

/// Where in a session's stream a subscriber starts reading.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Cursor {
    /// Everything the store still holds, then live.
    Start,
    /// This sequence number and everything after it, then live.
    From(SequenceNumber),
    /// Everything after this sequence number, then live.
    After(SequenceNumber),
    /// Only what is appended from now on.
    Live,
}

impl Cursor {
    /// The first number a reader starting here has not seen, on a stream
    /// whose newest number is the one given.
    fn first_unseen(self, newest: Option<SequenceNumber>) -> SequenceNumber {
        match self {
            Self::Start => SequenceNumber::FIRST,
            Self::From(seq) => seq,
            Self::After(seq) => seq.next(),
            Self::Live => newest.map_or(SequenceNumber::FIRST, SequenceNumber::next),
        }
    }
}

/// What a subscriber reads.
#[derive(Debug, Clone)]
pub enum JournalItem {
    /// An event the journal store holds, with its id and number.
    Recorded(Arc<SessionEvent>),
    /// The subscriber missed events; `resumed_at` is the first one it sees
    /// again.
    Gap { resumed_at: SequenceNumber },
    /// A stored entry this binary cannot decode — a newer variant after a
    /// rollback. `raw` is kept for a reader that can.
    Unknown { seq: SequenceNumber, raw: Bytes },
    /// The journal store could not be read from this number on.
    StoreUnreadable { from: SequenceNumber },
}

impl JournalItem {
    /// The position this item speaks for: an event's or unknown entry's own,
    /// or the one a gap resumes at. A read of the store that failed reached
    /// no position.
    pub fn seq(&self) -> Option<SequenceNumber> {
        match self {
            Self::Recorded(event) => Some(event.seq),
            Self::Gap { resumed_at } => Some(*resumed_at),
            Self::Unknown { seq, .. } => Some(*seq),
            Self::StoreUnreadable { .. } => None,
        }
    }
}

/// An event of a session that the runtime emitted: every field of a
/// [`SessionEvent`] but the sequence number.
#[derive(Debug, Clone)]
pub struct EmittedEvent {
    pub session_id: SessionId,
    pub run_id: Option<RunId>,
    /// The event's id.
    pub id: SessionEventId,
    /// When the runtime emitted the event.
    pub at: Timestamp,
    pub payload: SessionEventPayload,
}

/// A try of a write to a session's journal that the journal store refused.
#[derive(Debug, Clone)]
pub(crate) struct RefusedWrite {
    /// The run the refused event belongs to.
    pub(crate) run_id: Option<RunId>,
    /// What the refused event was.
    pub(crate) kind: JournalEventKind,
    /// The journal store's refusal.
    pub(crate) error: SessionStoreError,
    /// The newest number the session's journal had given at the refusal.
    pub(crate) newest_recorded_number: Option<SequenceNumber>,
}

/// What an event written to a session's journal is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum JournalEventKind {
    /// A run's `Accepted`.
    Accepted,
    /// A run's `Queued`.
    Queued,
    /// A run's `Started`.
    Started,
    /// An event a run's agent emitted.
    AgentOutput,
    /// One of the readings that close a run, just before its ending.
    ClosingReading,
    /// A run's terminal event.
    Ending,
    StopRequested,
    ObserverAttached,
    ObserverDetached,
    ClaimsExhausted,
    ObserversReset,
    LivenessDecided,
    /// A lifecycle event this binary has no kind for.
    UnlistedLifecycleEvent,
}

impl JournalEventKind {
    /// Whether an event of this kind is written until the journal store
    /// takes it, so that a refused write of it holds up the session's writes
    /// that wait in line behind it. An event of any other kind is tried once.
    pub(crate) fn is_written_until_recorded(self) -> bool {
        match self {
            Self::ClosingReading
            | Self::Ending
            | Self::StopRequested
            | Self::ObserverDetached
            | Self::ClaimsExhausted => true,
            Self::Accepted
            | Self::Queued
            | Self::Started
            | Self::AgentOutput
            | Self::ObserverAttached
            | Self::ObserversReset
            | Self::LivenessDecided
            | Self::UnlistedLifecycleEvent => false,
        }
    }

    /// Whether an event of this kind waits its turn in the session's line of
    /// writes and is then written until the journal store takes it, so that
    /// a refused write of it holds up the writes in line behind it. A run's
    /// closing readings and ending are written until the store takes them
    /// too, but nothing waits in line behind them.
    pub(crate) fn waits_in_session_line(self) -> bool {
        match self {
            Self::StopRequested | Self::ObserverDetached | Self::ClaimsExhausted => true,
            Self::ClosingReading
            | Self::Ending
            | Self::Accepted
            | Self::Queued
            | Self::Started
            | Self::AgentOutput
            | Self::ObserverAttached
            | Self::ObserversReset
            | Self::LivenessDecided
            | Self::UnlistedLifecycleEvent => false,
        }
    }

    /// The kind of the given event. An agent event counts as the given kind,
    /// since a usage reading is the agent's output while its run works and a
    /// closing reading at the run's end.
    fn of(payload: &SessionEventPayload, agent_event_kind: Self) -> Self {
        let SessionEventPayload::Lifecycle(lifecycle) = payload else {
            return agent_event_kind;
        };
        if lifecycle.ends_run() {
            return Self::Ending;
        }
        match lifecycle {
            LifecycleEvent::Accepted { .. } => Self::Accepted,
            LifecycleEvent::Queued => Self::Queued,
            LifecycleEvent::Started { .. } => Self::Started,
            LifecycleEvent::ObserverAttached { .. } => Self::ObserverAttached,
            LifecycleEvent::ObserverDetached { .. } => Self::ObserverDetached,
            LifecycleEvent::ClaimsExhausted => Self::ClaimsExhausted,
            LifecycleEvent::ObserversReset => Self::ObserversReset,
            LifecycleEvent::LivenessDecided { .. } => Self::LivenessDecided,
            LifecycleEvent::StopRequested { .. } => Self::StopRequested,
            // `LifecycleEvent` is `#[non_exhaustive]`; its endings are
            // matched above.
            _ => Self::UnlistedLifecycleEvent,
        }
    }
}

/// An event of a session that its journal minted and has not written yet.
#[must_use = "an emitted event is recorded only by append_until_recorded"]
#[derive(Debug)]
pub(crate) struct EmittedWrite {
    event: Arc<EmittedEvent>,
    kind: JournalEventKind,
}

impl EmittedWrite {
    /// The emitted event.
    pub(crate) fn event(&self) -> &Arc<EmittedEvent> {
        &self.event
    }
}

impl From<Arc<EmittedEvent>> for EmittedWrite {
    /// The write of an event the journal emitted earlier, with the id and
    /// time it was emitted with, so writing it again records the same
    /// event.
    fn from(event: Arc<EmittedEvent>) -> Self {
        let kind = JournalEventKind::of(&event.payload, JournalEventKind::ClosingReading);
        Self { event, kind }
    }
}

/// Weak handles on a session journal's broadcast of recorded events and its
/// broadcast of refused tries.
#[derive(Clone)]
struct WeakBroadcasts {
    live: broadcast::WeakSender<Arc<SessionEvent>>,
    refusals: broadcast::WeakSender<RefusedWrite>,
}

/// The tries of writes a session's journal store refuses.
pub(crate) struct SessionRefusals(broadcast::Receiver<RefusedWrite>);

impl SessionRefusals {
    /// Waits for the next refused try. Returns `None` once the journal is
    /// gone. A follower that fell behind skips to the oldest refused try
    /// still buffered, so it does not see the ones dropped before it.
    pub(crate) async fn next(&mut self) -> Option<RefusedWrite> {
        loop {
            match self.0.recv().await {
                Ok(refused) => return Some(refused),
                Err(broadcast::error::RecvError::Lagged(_)) => {}
                Err(broadcast::error::RecvError::Closed) => return None,
            }
        }
    }

    /// Waits for the next refused write that holds up the writes waiting in
    /// the session's line behind it (see
    /// [`JournalEventKind::waits_in_session_line`]). Returns `None` once the
    /// journal is gone.
    pub(crate) async fn next_holding_up_the_line(&mut self) -> Option<RefusedWrite> {
        loop {
            let refused = self.next().await?;
            if refused.kind.waits_in_session_line() {
                return Some(refused);
            }
        }
    }

    /// The oldest refused try already sent and not yet taken, without
    /// waiting. Returns `None` when there is none, or once the journal is
    /// gone. A follower that fell behind skips to the oldest refused try
    /// still buffered.
    pub(crate) fn take_sent(&mut self) -> Option<RefusedWrite> {
        loop {
            match self.0.try_recv() {
                Ok(refused) => return Some(refused),
                Err(broadcast::error::TryRecvError::Lagged(_)) => {}
                Err(
                    broadcast::error::TryRecvError::Empty | broadcast::error::TryRecvError::Closed,
                ) => return None,
            }
        }
    }

    /// Drops every refused try already sent, so the next one waited for is
    /// one sent after this call.
    pub(crate) fn restart_from_now(&mut self) {
        self.0 = self.0.resubscribe();
    }

    /// A follower of the same journal's refused tries that gets those sent
    /// after this call.
    pub(crate) fn follower_from_now(&self) -> Self {
        Self(self.0.resubscribe())
    }

    /// The refusals of a journal that is gone: the follower ends at once.
    #[cfg(test)]
    pub(crate) fn of_no_journal() -> Self {
        let (_, refusals) = broadcast::channel(1);
        Self(refusals)
    }
}

/// One event for a session's journal to write: what the store keeps of it,
/// and what a refusal of it says it was.
struct EventToWrite {
    id: SessionEventId,
    at: Timestamp,
    run_id: Option<RunId>,
    payload: SessionEventPayload,
    kind: JournalEventKind,
}

/// The stream [`SessionJournal::subscribe`] returns.
pub type JournalSubscription = Pin<Box<dyn Stream<Item = JournalItem> + Send>>;

/// A view that a session's journal keeps up to date, one event at a time.
#[async_trait::async_trait]
pub trait JournalProjection: Send + Sync {
    /// Applies the given event, which the journal has already stored, to
    /// the view. The event stays stored whatever happens here, so a view
    /// that cannot apply the event has to report that itself.
    async fn apply(&self, event: &SessionEvent);

    /// Hears of an event that has happened and that the journal gave up
    /// writing with the given refusal, which no later try can get past. The
    /// session's stream will never hold the event.
    fn given_up(&self, _event: &EmittedEvent, _refusal: &SessionStoreError) {}

    /// Hears that the journal of the given session is fenced (two writers
    /// detected) by the given conflict: another writer appended to the
    /// session, and the journal appends nothing more.
    fn fenced(&self, _session: &SessionId, _conflict: &SessionStoreError) {}

    /// Hears that applying the given event, which the journal store took,
    /// to the view panicked, so the view may not hold it.
    fn panicked(&self, _event: &SessionEvent) {}
}

/// One session's journal: the sequencer and fan-out in front of its
/// [`JournalStore`] entries.
pub struct SessionJournal {
    writer: Arc<JournalWriter>,
    /// The session's recorded events.
    live: broadcast::Sender<Arc<SessionEvent>>,
    /// The tries of writes the store refused.
    refusals: broadcast::Sender<RefusedWrite>,
    /// The writer of the events the session owes its journal, in the order
    /// they happened.
    ordered_writer: Arc<OrderedWriter>,
}

/// The lock of a session's journal, held for one append.
#[must_use = "dropping the permit unused appends nothing"]
pub struct AppendPermit {
    lock_guard: OwnedMutexGuard<()>,
    writer: Arc<JournalWriter>,
    broadcasts: WeakBroadcasts,
}

/// The part of a session's journal that appends to its store.
struct JournalWriter {
    session_id: SessionId,
    store: Arc<dyn JournalStore>,
    /// Serializes store → project → publish.
    append_lock: Arc<Mutex<()>>,
    /// The newest sequence number the store has given, zero for none.
    latest: AtomicU64,
    /// The conflict that showed another writer on the session.
    fenced: OnceLock<SessionStoreError>,
    /// The view kept from the session's events.
    projection: Box<dyn JournalProjection>,
    /// The newest number the stream had when the journal was closed to its
    /// subscribers, `None` for an empty stream.
    closed_at: OnceLock<Option<SequenceNumber>>,
    /// The signal that the journal was closed to its subscribers.
    closed: CancellationToken,
}

impl SessionJournal {
    /// Opens the session's journal over `store`, reading the newest number the
    /// store has given the session as where the stream stands. The store
    /// numbers, so a journal opened after another, here or on another
    /// instance, continues the same sequence. A session the store remembers
    /// nothing of starts at the first number, and a cursor taken from an
    /// earlier stream of the same id names positions in this one. Every event
    /// the journal appends goes to the given projection.
    pub async fn open(
        session_id: SessionId,
        store: Arc<dyn JournalStore>,
        projection: Box<dyn JournalProjection>,
    ) -> Result<Self, SessionStoreError> {
        Self::open_reporting_stalls(session_id, store, projection, Arc::new(|_| {})).await
    }

    /// Opens the session's journal as [`open`](Self::open) does, with an
    /// ordered writer that reports each refused try of an owed event, from
    /// its [`FIRST_STALLED_ATTEMPT`](writes::FIRST_STALLED_ATTEMPT) on, to
    /// the given hook.
    pub(crate) async fn open_reporting_stalls(
        session_id: SessionId,
        store: Arc<dyn JournalStore>,
        projection: Box<dyn JournalProjection>,
        stalled_hook: StalledJournalHook,
    ) -> Result<Self, SessionStoreError> {
        let latest = store.latest(&session_id).await?;
        let (live, _) = broadcast::channel(LIVE_CAPACITY);
        let (refusals, _) = broadcast::channel(REFUSALS_CAPACITY);
        let writer = Arc::new(JournalWriter {
            session_id,
            store,
            append_lock: Arc::new(Mutex::new(())),
            latest: AtomicU64::new(latest.map_or(0, SequenceNumber::get)),
            fenced: OnceLock::new(),
            projection,
            closed_at: OnceLock::new(),
            closed: CancellationToken::new(),
        });
        let ordered_writer = Arc::new(OrderedWriter::new(
            Arc::clone(&writer),
            WeakBroadcasts {
                live: live.downgrade(),
                refusals: refusals.downgrade(),
            },
            stalled_hook,
        ));
        Ok(Self {
            writer,
            live,
            refusals,
            ordered_writer,
        })
    }

    pub fn session_id(&self) -> &SessionId {
        &self.writer.session_id
    }

    /// The newest sequence number in the session's stream.
    pub fn latest(&self) -> Option<SequenceNumber> {
        self.writer.latest()
    }

    /// Whether a conflicting append has fenced the journal. A fenced journal
    /// refuses every append.
    pub fn is_fenced(&self) -> bool {
        self.writer.fenced.get().is_some()
    }

    /// Ends every subscription to the journal, those made later included,
    /// once it has given the events the stream holds now: each then gives a
    /// [`JournalItem::StoreUnreadable`] from the first number it has not
    /// given, and ends. Appends go on as before. Closing a closed journal
    /// changes nothing.
    pub(crate) fn close(&self) {
        if self.writer.closed_at.set(self.latest()).is_ok() {
            self.writer.closed.cancel();
        }
    }

    /// Appends the given event once, for something that has not happened
    /// yet or for a run's agent output. The journal mints the event's id,
    /// and the store gives it the session's next number. `run_id` is the run
    /// the event belongs to, or `None` for an event of the session itself.
    /// It is [`append_permit`](Self::append_permit), then
    /// [`AppendPermit::append`]. A refusal is returned to the caller, and
    /// signalled to the followers of the session's refusals.
    ///
    /// The journal's lock is held across the store's append, so a second
    /// appender waits rather than interleaving and events reach subscribers
    /// in the order their numbers were given. Every event is stored, none
    /// elided or coalesced.
    ///
    /// Once the store has the event and the journal's newest number has
    /// moved to it, the event goes to the journal's projection, still under
    /// the lock. So the projection sees the session's events one at a time
    /// and in order, and a live follower that reads the event finds the
    /// projection already up to date with it. If the projection panics, the
    /// panic is logged, the projection hears of it (see
    /// [`JournalProjection::panicked`]), and the append still succeeds,
    /// since the store has the event.
    ///
    /// Each append tells the store the newest number this journal has seen,
    /// so a store that holds another refuses it: some other writer appended
    /// to the session since, here or on another instance. That conflict
    /// fences the journal (two writers detected), and every later append
    /// returns it without reaching the store. Its events have already
    /// happened and cannot be decided again against what the other writer
    /// did, so retrying would only interleave the two.
    pub async fn append(
        &self,
        run_id: Option<RunId>,
        payload: SessionEventPayload,
    ) -> Result<Arc<SessionEvent>, SessionStoreError> {
        self.append_permit().await.append(run_id, payload).await
    }

    /// Appends the given event once, as [`append`](Self::append) does, and
    /// returns a refusal as the refused try, which holds the newest number
    /// the journal had given at the refusal.
    pub(crate) async fn append_returning_refused_write(
        &self,
        run_id: Option<RunId>,
        payload: SessionEventPayload,
    ) -> Result<Arc<SessionEvent>, RefusedWrite> {
        self.append_permit()
            .await
            .append_returning_refused_write(run_id, payload)
            .await
    }

    /// Mints the given event of something that has happened and cannot be
    /// taken back: a run's closing readings and its ending, a
    /// `StopRequested`, an observer's detach, a `ClaimsExhausted`. The event
    /// gets its id and its time now, and the returned write records it with
    /// [`append_until_recorded`](Self::append_until_recorded), where it keeps
    /// both and the store gives it its sequence number.
    pub(crate) fn emit(&self, run_id: Option<RunId>, payload: SessionEventPayload) -> EmittedWrite {
        let event = Arc::new(EmittedEvent {
            session_id: self.writer.session_id.clone(),
            run_id,
            id: SessionEventId::mint(),
            at: Timestamp::now(),
            payload,
        });
        EmittedWrite::from(event)
    }

    /// Appends the given emitted event, and appends it again after each
    /// refusal until the store takes it, with the id and time it was emitted
    /// with. The first wait is [`RETRY_FIRST_WAIT`], and each later one
    /// doubles, up to [`RETRY_LONGEST_WAIT`]. Each refused try is signalled
    /// to the followers of the session's refusals, as every refusal is. A
    /// warning is logged at the first refusal and an info line once the
    /// event lands after one, so a long outage logs two lines for the event
    /// rather than one per try.
    ///
    /// A refusal no later try can get past (see
    /// [`SessionStoreError::can_land_later`]) gives the event up: it is
    /// logged at `error!`, since the event is lost, handed to the journal's
    /// projection ([`JournalProjection::given_up`]), and returned, and not
    /// tried again. Every event written until the store takes it is given up
    /// here and nowhere else.
    ///
    /// The waits are timers inside the caller's future, so aborting or
    /// dropping it stops the tries.
    pub(crate) async fn append_until_recorded(
        &self,
        write: EmittedWrite,
    ) -> Result<Arc<SessionEvent>, SessionStoreError> {
        self.append_permit().await.write_until_recorded(write).await
    }

    /// Waits for the journal's lock and returns the permit that holds it for
    /// one append. A caller dropped while it waits, or a permit dropped
    /// unused, appends nothing.
    pub async fn append_permit(&self) -> AppendPermit {
        AppendPermit::waiting_for_lock(
            Arc::clone(&self.writer),
            WeakBroadcasts {
                live: self.live.downgrade(),
                refusals: self.refusals.downgrade(),
            },
        )
        .await
    }

    /// Waits until every append that held or was waiting for the journal's
    /// lock at the time of this call has finished.
    pub async fn wait_for_earlier_appends(&self) {
        drop(self.writer.append_lock.lock().await);
    }

    /// The tries of writes the store refuses from now on.
    pub(crate) fn refusals(&self) -> SessionRefusals {
        SessionRefusals(self.refusals.subscribe())
    }

    /// Appends every event `run` emits until its channel closes, as the one
    /// reader of the receiver `begin_run` hands out. With the journal reading,
    /// the run never waits on an observer; it waits only on its store, which is
    /// the back-pressure it should feel.
    ///
    /// A store failure ends the drain with that error and drops the receiver,
    /// so what the run emits after that is refused at once rather than
    /// waiting: `RunContext::emit` returns `false`. Stopping the run is for
    /// whoever drove the drain.
    pub async fn drain(
        &self,
        run: RunId,
        mut events: mpsc::Receiver<AgentEvent>,
    ) -> Result<(), SessionStoreError> {
        while let Some(event) = events.recv().await {
            self.append(Some(run), SessionEventPayload::Agent(event))
                .await?;
        }
        Ok(())
    }

    /// Reads the session's stream from `cursor`: replay from the store, then
    /// live, with no seam visible to the consumer, until the journal is
    /// dropped. Attaching to a run is `Cursor::From` its `Started`.
    ///
    /// Joins the live broadcast first, so everything published from then on is
    /// in the subscriber's own buffer, and goes to the store only for what that
    /// buffer cannot hold: what was published before the join, and a stretch
    /// the broadcast drops when the subscriber falls behind it, which ends
    /// where the oldest event the buffer still holds begins. A live event the
    /// replay covered is dropped by sequence number. No lock is held across a
    /// store read, so a store that awaits a round trip runs the same way, and
    /// a subscriber that falls behind holds up neither the run nor any other
    /// subscriber. Whenever the next event to deliver is later than the one
    /// expected because neither the buffer nor the store holds the ones
    /// between, a [`JournalItem::Gap`] precedes it. When a store read fails,
    /// a [`JournalItem::StoreUnreadable`] does, and the subscriber goes on
    /// live past what it could not read.
    ///
    /// Every item it gives is one the store can give again.
    ///
    /// Once the journal is closed (see [`close`](Self::close)), the
    /// subscriber is given the events numbered up to the newest at the
    /// close, from the store when the broadcast has gone past them, then a
    /// [`JournalItem::StoreUnreadable`] from the first number it has not
    /// been given, and the stream ends.
    pub fn subscribe(&self, cursor: Cursor) -> JournalSubscription {
        let mut live = self.live.subscribe();
        // Read after joining the broadcast: an event published before the join
        // is counted here, one published after arrives live, and the number
        // moves before the publish, so nothing falls between.
        let joined_at = self.latest();

        // The first sequence number this subscriber has not yet seen.
        let mut expected = cursor.first_unseen(joined_at);
        let store = Arc::clone(&self.writer.store);
        let session_id = self.writer.session_id.clone();
        let writer = Arc::clone(&self.writer);

        Box::pin(async_stream::stream! {
            // The last number to read from the store before going back to the
            // broadcast: first what came before the join.
            let mut fill_to = joined_at;
            // A live event that arrived past a stretch the broadcast dropped,
            // delivered once the stretch has been read from the store.
            let mut early_event: Option<Arc<SessionEvent>> = None;
            // Whether the journal was closed, so the stream ends once it has
            // given what the store holds up to the close.
            let mut closing = false;

            loop {
                if !closing && writer.closed.is_cancelled() {
                    closing = true;
                    let closed_at = writer.closed_at();
                    fill_to = fill_to.min(closed_at).or(closed_at);
                    if early_event.as_ref().is_some_and(|event| Some(event.seq) > closed_at) {
                        early_event = None;
                    }
                }
                if closing {
                    fill_to = fill_to.filter(|to| expected <= *to);
                }
                if let Some(to) = fill_to.take() {
                    let mut stored = read_range_from_store(
                        Arc::clone(&store),
                        session_id.clone(),
                        Cursor::From(expected),
                        to,
                    );
                    while let Some(item) = stored.next().await {
                        match &item {
                            JournalItem::Gap { resumed_at } => expected = *resumed_at,
                            JournalItem::Recorded(event) => expected = event.seq.next(),
                            JournalItem::Unknown { seq, .. } => expected = seq.next(),
                            // The subscriber is told the store could not be
                            // read, and goes on live past what it missed.
                            JournalItem::StoreUnreadable { .. } => expected = to.next(),
                        }
                        yield item;
                    }
                }
                if let Some(event) = early_event.take() {
                    if let Some(gap) = advance(&mut expected, event.seq) {
                        yield gap;
                    }
                    yield JournalItem::Recorded(event);
                }
                if closing {
                    yield JournalItem::StoreUnreadable { from: expected };
                    break;
                }

                let received = tokio::select! {
                    biased;
                    received = live.recv() => received,
                    () = writer.closed.cancelled() => continue,
                };
                match received {
                    // Appended after the close, so left to the top of the
                    // loop, which ends the stream.
                    Ok(event) if writer.closed.is_cancelled() && Some(event.seq) > writer.closed_at() => {}
                    // Already replayed from the store.
                    Ok(event) if event.seq < expected => {}
                    // The broadcast dropped the events between; read them from
                    // the store before this one.
                    Ok(event) if event.seq > expected => {
                        fill_to = Some(
                            SequenceNumber::try_from(event.seq.get() - 1)
                                .expect("a number past the expected one is past the first"),
                        );
                        early_event = Some(event);
                    }
                    Ok(event) => {
                        expected = event.seq.next();
                        yield JournalItem::Recorded(event);
                    }
                    // The next event received shows where the drop ends; a
                    // receiver that lagged still holds a full buffer after it.
                    Err(broadcast::error::RecvError::Lagged(_)) => {}
                    // Only once everything buffered has been received.
                    Err(broadcast::error::RecvError::Closed) => break,
                }
            }
        })
    }
}

#[cfg_attr(
    not(test),
    expect(
        dead_code,
        reason = "no producer writes through the ordered writer yet"
    )
)]
impl SessionJournal {
    /// Reserves the next place in the session's order of writes, for an
    /// event that has happened now. Nothing reserved after it is written
    /// before it is filled and written, or let go.
    pub(crate) fn reserve_place(&self) -> ReservedPlace {
        self.ordered_writer.reserve(None)
    }

    /// Reserves the next place in the session's order of writes, as
    /// [`reserve_place`](Self::reserve_place) does, to be written only if
    /// the given earlier write of this session lands. Otherwise the place
    /// is let go at its turn, filled or not.
    pub(crate) fn reserve_place_if_landed(&self, earlier: &WriteOutcome) -> ReservedPlace {
        self.ordered_writer.reserve(Some(earlier.clone()))
    }

    /// Seals the session's ordered writer for shutdown, and returns the owed
    /// events it did not write, in order (see `OrderedWriter::seal`).
    pub(crate) async fn seal_writes(&self) -> Vec<Arc<EmittedEvent>> {
        self.ordered_writer.seal().await
    }
}

impl AppendPermit {
    /// Waits for the given writer's lock and returns the permit that holds
    /// it.
    async fn waiting_for_lock(writer: Arc<JournalWriter>, broadcasts: WeakBroadcasts) -> Self {
        Self {
            lock_guard: Arc::clone(&writer.append_lock).lock_owned().await,
            writer,
            broadcasts,
        }
    }

    /// Appends the given event once under the permit's lock (see
    /// [`SessionJournal::append`]), with an id the journal mints now and the
    /// time now. Returns a [`PendingAppend`] that resolves to the event as
    /// stored, or to the store's refusal.
    ///
    /// The append starts at once, on a task of its own that keeps the lock
    /// until the store write, the projection and the live send are done. So
    /// it finishes even if the [`PendingAppend`] is dropped or its caller is
    /// aborted, and no event is stored without reaching the projection. The
    /// [`PendingAppend`] can be handed to whatever code acts on the store's
    /// answer. If the store panics, the panic is raised again in the task
    /// that awaits the [`PendingAppend`], as if the append had run there.
    ///
    /// The append's task does not keep the journal open. Once the journal is
    /// dropped, its subscriptions and its refusals' followers end, and an
    /// append still under way skips the send to either.
    pub fn append(self, run_id: Option<RunId>, payload: SessionEventPayload) -> PendingAppend {
        PendingAppend(self.append_returning_refused_write(run_id, payload))
    }

    /// Appends the given event once under the permit's lock, as
    /// [`append`](Self::append) does. The returned [`PendingWrite`]
    /// resolves to a refusal as the refused try.
    pub(crate) fn append_returning_refused_write(
        self,
        run_id: Option<RunId>,
        payload: SessionEventPayload,
    ) -> PendingWrite {
        let kind = JournalEventKind::of(&payload, JournalEventKind::AgentOutput);
        self.write(EventToWrite {
            id: SessionEventId::mint(),
            at: Timestamp::now(),
            run_id,
            payload,
            kind,
        })
    }

    /// Appends the given events of the given run once each, in order,
    /// under the permit's one hold of the lock, each as
    /// [`append`](Self::append) appends one. No other append lands between
    /// them. The first refusal stops the appends, and is returned as the
    /// refused try, so the events after it are not appended. Returns the
    /// events as stored.
    pub(crate) async fn append_all_returning_refused_write(
        self,
        run_id: Option<RunId>,
        payloads: Vec<SessionEventPayload>,
    ) -> Result<Vec<Arc<SessionEvent>>, RefusedWrite> {
        let Self {
            lock_guard,
            writer,
            broadcasts,
        } = self;
        let newest_recorded_number = writer.latest();
        let kind = payloads
            .first()
            .map_or(JournalEventKind::AgentOutput, |payload| {
                JournalEventKind::of(payload, JournalEventKind::AgentOutput)
            });
        let task = tokio::spawn(
            async move {
                let mut stored = Vec::with_capacity(payloads.len());
                for payload in payloads {
                    let kind = JournalEventKind::of(&payload, JournalEventKind::AgentOutput);
                    let event_to_write = EventToWrite {
                        id: SessionEventId::mint(),
                        at: Timestamp::now(),
                        run_id,
                        payload,
                        kind,
                    };
                    stored.push(
                        writer
                            .append_under_lock(event_to_write, &broadcasts)
                            .await?,
                    );
                }
                drop(lock_guard);
                Ok(stored)
            }
            .in_current_span(),
        );
        match task.await {
            Ok(written) => written,
            Err(error) if error.is_panic() => std::panic::resume_unwind(error.into_panic()),
            Err(_) => Err(RefusedWrite {
                run_id,
                kind,
                error: SessionStoreError::Request {
                    reason: "the append's task was cancelled; the async runtime is shutting down"
                        .to_owned(),
                },
                newest_recorded_number,
            }),
        }
    }

    /// Writes the given event under the permit's lock, as
    /// [`append`](Self::append) describes. The journal's newest number is
    /// read here, while the permit holds the lock, for a task cancelled
    /// before it answers.
    fn write(self, event_to_write: EventToWrite) -> PendingWrite {
        let Self {
            lock_guard,
            writer,
            broadcasts,
        } = self;
        let run_id = event_to_write.run_id;
        let kind = event_to_write.kind;
        let newest_recorded_number = writer.latest();
        PendingWrite {
            task: tokio::spawn(
                async move {
                    let written = writer.append_under_lock(event_to_write, &broadcasts).await;
                    drop(lock_guard);
                    written
                }
                .in_current_span(),
            ),
            run_id,
            kind,
            newest_recorded_number,
        }
    }
}

impl AppendPermit {
    /// Records the given emitted event as
    /// [`SessionJournal::append_until_recorded`] describes, making the first
    /// try under this permit's lock. Each try lets the lock go once its
    /// store write, projection and live send are done, and each later try
    /// waits for the lock again. So the caller's first try comes before any
    /// append that waits for the lock behind it, and other appends land
    /// between tries while the store refuses this one.
    pub(crate) async fn write_until_recorded(
        self,
        write: EmittedWrite,
    ) -> Result<Arc<SessionEvent>, SessionStoreError> {
        let EmittedWrite { event, kind } = write;
        let EmittedEvent {
            run_id,
            id,
            at,
            ref payload,
            ..
        } = *event;
        let session_id = self.writer.session_id.clone();
        let writer = Arc::clone(&self.writer);
        let broadcasts = self.broadcasts.clone();
        let mut permit = self;
        let mut attempts: u32 = 1;
        let mut wait = RETRY_FIRST_WAIT;
        loop {
            let written = permit
                .write(EventToWrite {
                    id,
                    at,
                    run_id,
                    payload: payload.clone(),
                    kind,
                })
                .await;
            match EmittedTry::judge(&session_id, run_id, kind, attempts, written) {
                EmittedTry::Recorded(event) => return Ok(event),
                EmittedTry::GivenUp(error) => {
                    writer.projection.given_up(&event, &error);
                    return Err(error);
                }
                EmittedTry::Refused => {
                    attempts = attempts.saturating_add(1);
                    tokio::time::sleep(wait).await;
                    wait = wait.saturating_mul(2).min(RETRY_LONGEST_WAIT);
                    permit =
                        AppendPermit::waiting_for_lock(Arc::clone(&writer), broadcasts.clone())
                            .await;
                }
            }
        }
    }
}

/// What one try of an emitted event's write came to.
enum EmittedTry {
    Recorded(Arc<SessionEvent>),
    /// Refused in a way no later try can get past.
    GivenUp(SessionStoreError),
    /// Refused in a way a later try may get past.
    Refused,
}

impl EmittedTry {
    /// Judges the given try of an emitted event's write, the given count
    /// of tries so far, and logs it: an info line when the event lands
    /// after a refusal, a warning at the first refusal a later try may get
    /// past, and an error when the event is given up.
    fn judge(
        session_id: &SessionId,
        run_id: Option<RunId>,
        kind: JournalEventKind,
        attempts: u32,
        written: Result<Arc<SessionEvent>, RefusedWrite>,
    ) -> Self {
        match written.map_err(|refused| refused.error) {
            Ok(event) => {
                if attempts > 1 {
                    tracing::info!(%session_id, ?run_id, ?kind, attempts, "the session journal recorded an event after refusing it");
                }
                Self::Recorded(event)
            }
            Err(error) if !error.can_land_later() => {
                tracing::error!(%session_id, ?run_id, ?kind, %error, "the session journal refused an event that has happened, and no later try can land it; giving it up");
                Self::GivenUp(error)
            }
            Err(error) => {
                if attempts == 1 {
                    tracing::warn!(%session_id, ?run_id, ?kind, %error, "the session journal refused an event that has happened; appending it again until the store takes it");
                }
                Self::Refused
            }
        }
    }
}

/// An append to a session's journal that is under way.
pub struct PendingAppend(PendingWrite);

impl Future for PendingAppend {
    type Output = Result<Arc<SessionEvent>, SessionStoreError>;

    fn poll(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        Pin::new(&mut self.0)
            .poll(cx)
            .map(|written| written.map_err(|refused| refused.error))
    }
}

impl std::fmt::Debug for PendingAppend {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PendingAppend")
            .field("finished", &self.0.task.is_finished())
            .finish()
    }
}

/// An append to a session's journal that is under way, whose refusal is the
/// refused try.
pub(crate) struct PendingWrite {
    task: JoinHandle<Result<Arc<SessionEvent>, RefusedWrite>>,
    /// The run the event belongs to.
    run_id: Option<RunId>,
    /// What the event is.
    kind: JournalEventKind,
    /// The newest number the session's journal had given when the write
    /// took the journal's lock.
    newest_recorded_number: Option<SequenceNumber>,
}

impl Future for PendingWrite {
    type Output = Result<Arc<SessionEvent>, RefusedWrite>;

    /// The write's answer. A store that panicked panics here again. A task
    /// cancelled because the async runtime is shutting down answers as a
    /// refused try with the journal's newest number read when the write
    /// took the lock.
    fn poll(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        Poll::Ready(match std::task::ready!(Pin::new(&mut self.task).poll(cx)) {
            Ok(written) => written,
            Err(error) if error.is_panic() => std::panic::resume_unwind(error.into_panic()),
            Err(_) => Err(RefusedWrite {
                run_id: self.run_id,
                kind: self.kind,
                error: SessionStoreError::Request {
                    reason: "the append's task was cancelled; the async runtime is shutting down"
                        .to_owned(),
                },
                newest_recorded_number: self.newest_recorded_number,
            }),
        })
    }
}

impl std::fmt::Debug for AppendPermit {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AppendPermit")
            .field("session_id", &self.writer.session_id)
            .finish_non_exhaustive()
    }
}

impl JournalWriter {
    /// The newest sequence number in the session's stream.
    fn latest(&self) -> Option<SequenceNumber> {
        SequenceNumber::try_from(self.latest.load(Ordering::Acquire)).ok()
    }

    /// The newest number the stream had when the journal was closed, or
    /// `None` for a journal that is open or was closed with an empty stream.
    fn closed_at(&self) -> Option<SequenceNumber> {
        self.closed_at.get().copied().flatten()
    }

    /// The body of [`SessionJournal::append`], run while the caller holds
    /// the journal's lock: the store write, the projection, and the
    /// send of the stored event to the given live broadcast while the
    /// journal still has it. A refusal is returned as the refused try, with
    /// the journal's newest number at the refusal, read under the lock so
    /// no later append can move it first. The refused try is also sent to
    /// the given broadcast of refusals, once.
    async fn append_under_lock(
        &self,
        event_to_write: EventToWrite,
        broadcasts: &WeakBroadcasts,
    ) -> Result<Arc<SessionEvent>, RefusedWrite> {
        let EventToWrite {
            id,
            at,
            run_id,
            payload,
            kind,
        } = event_to_write;
        let newest_recorded_number = self.latest();
        let stored = match self.fenced.get() {
            Some(conflict) => Err(conflict.clone()),
            None => {
                self.store
                    .append(
                        &self.session_id,
                        newest_recorded_number,
                        id,
                        run_id,
                        at,
                        payload,
                    )
                    .await
            }
        };
        let event = match stored {
            Ok(event) => event,
            Err(error) => {
                let newly_fenced = matches!(error, SessionStoreError::Conflict { .. })
                    && self.fenced.set(error.clone()).is_ok();
                if newly_fenced {
                    tracing::warn!(
                        session_id = %self.session_id, conflict = %error,
                        "another writer appended to this session; the journal stops appending"
                    );
                }
                let refused = RefusedWrite {
                    run_id,
                    kind,
                    error,
                    newest_recorded_number,
                };
                // Nobody following is not an error, and neither is a journal
                // that is gone.
                if let Some(refusals) = broadcasts.refusals.upgrade() {
                    let _ = refusals.send(refused.clone());
                }
                // After the refused try is sent, so whoever waits on the
                // session's refusals hears of it before the projection acts
                // on the fence.
                if newly_fenced {
                    self.projection.fenced(&self.session_id, &refused.error);
                }
                return Err(refused);
            }
        };

        // Published after `latest` moves, so a subscriber that joined before
        // this send and then read `latest` either sees this number there and
        // replays the event, or receives it live. Neither path misses it.
        self.latest.store(event.seq.get(), Ordering::Release);
        // The call goes inside the caught future too, so a projection that
        // panics while building its future is caught as well.
        let projection_panicked =
            match AssertUnwindSafe(async { self.projection.apply(&event).await })
                .catch_unwind()
                .await
            {
                Ok(()) => false,
                Err(panic) => {
                    let message = panic
                        .downcast_ref::<&str>()
                        .copied()
                        .or_else(|| panic.downcast_ref::<String>().map(String::as_str))
                        .unwrap_or("no message");
                    tracing::error!(
                        session_id = %self.session_id, seq = %event.seq,
                        "applying a journaled event to the journal's projection panicked: {message}"
                    );
                    true
                }
            };
        // Nobody subscribed is not an error, and neither is a journal that
        // is gone; the store has the event.
        if let Some(live) = broadcasts.live.upgrade() {
            let _ = live.send(Arc::clone(&event));
        }
        // After the live send, so a follower gets the event before the
        // projection acts on the panic.
        if projection_panicked {
            self.projection.panicked(&event);
        }
        Ok(event)
    }
}

/// Reads the given session's stream from the store alone, from the given
/// cursor through the given last number, a page at a time, and then ends.
/// It needs no journal, so it can read a session whether or not this
/// process holds it.
///
/// When an entry's number is later than the one expected, a
/// [`JournalItem::Gap`] comes before that entry. When the store is missing
/// the end of the range, the stream ends with a gap that resumes at the
/// number after the last one. When a read fails, the stream ends with a
/// [`JournalItem::StoreUnreadable`] from the first number it could not read:
/// the events there may only be unreadable for now.
pub(crate) fn read_range_from_store(
    store: Arc<dyn JournalStore>,
    session_id: SessionId,
    from: Cursor,
    last: SequenceNumber,
) -> JournalSubscription {
    let mut expected = from.first_unseen(Some(last));
    Box::pin(async_stream::stream! {
        let mut first = expected;
        while first <= last {
            let page = match store.read(&session_id, first, last, REPLAY_PAGE).await {
                Ok(page) => page,
                Err(error) => {
                    tracing::warn!(
                        session_id = %session_id, from = %first, to = %last, %error,
                        "journal replay could not read the store"
                    );
                    yield JournalItem::StoreUnreadable { from: first };
                    return;
                }
            };
            // A short page is the last one in range.
            let last_page = page.len() < REPLAY_PAGE;
            for entry in page {
                let (seq, item) = match entry {
                    JournalEntry::Event(event) => (event.seq, JournalItem::Recorded(event)),
                    JournalEntry::Undecodable { seq, raw } => (seq, JournalItem::Unknown { seq, raw }),
                };
                if let Some(gap) = advance(&mut expected, seq) {
                    yield gap;
                }
                yield item;
            }
            if last_page {
                break;
            }
            first = expected;
        }
        // The store did not return every entry through the last number, so
        // the reader missed some. Say so now rather than at the next event,
        // which may never come.
        if expected <= last {
            yield JournalItem::Gap { resumed_at: last.next() };
        }
    })
}

/// Moves `expected` past an item at `seq` that is about to be delivered, and
/// the gap to yield first when `seq` is later than what was expected.
fn advance(expected: &mut SequenceNumber, seq: SequenceNumber) -> Option<JournalItem> {
    let gap = (seq > *expected).then_some(JournalItem::Gap { resumed_at: seq });
    *expected = seq.next();
    gap
}

impl std::fmt::Debug for SessionJournal {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SessionJournal")
            .field("session_id", self.session_id())
            .field("latest", &self.latest())
            .field("subscribers", &self.live.receiver_count())
            .finish()
    }
}

#[cfg(test)]
mod tests {
    use std::collections::HashSet;
    use std::sync::atomic::AtomicBool;
    use std::time::Duration;

    use aura_events::agent::AgentEventPayload;
    use aura_events::run::{LifecycleEvent, Liveness};
    use aura_events::{TokenCount, TokenUsage};
    use futures::StreamExt;

    use super::*;
    use crate::session_store::InMemoryJournalStore;

    fn seq(n: u64) -> SequenceNumber {
        SequenceNumber::try_from(n).expect("test sequence numbers start at 1")
    }

    fn said(text: &str) -> SessionEventPayload {
        SessionEventPayload::Agent(AgentEvent::single_agent(AgentEventPayload::TextDelta {
            content: text.to_string(),
        }))
    }

    fn started() -> SessionEventPayload {
        SessionEventPayload::Lifecycle(LifecycleEvent::Started {
            agent: "sre".to_string(),
            prompt: "hi".to_string(),
            timeout: None,
            liveness: Liveness::default(),
        })
    }

    fn finished() -> SessionEventPayload {
        SessionEventPayload::Lifecycle(LifecycleEvent::Finished {
            usage: TokenUsage {
                prompt_tokens: TokenCount::new(10),
                completion_tokens: TokenCount::new(5),
                total_tokens: TokenCount::new(15),
            },
        })
    }

    async fn open(name: &str, store: Arc<dyn JournalStore>) -> SessionJournal {
        open_with(name, store, Box::new(NoProjection)).await
    }

    async fn open_with(
        name: &str,
        store: Arc<dyn JournalStore>,
        projection: Box<dyn JournalProjection>,
    ) -> SessionJournal {
        SessionJournal::open(SessionId::new(name).unwrap(), store, projection)
            .await
            .expect("the in-memory store opens")
    }

    struct NoProjection;

    #[async_trait::async_trait]
    impl JournalProjection for NoProjection {
        async fn apply(&self, _: &SessionEvent) {}
    }

    #[derive(Clone, Default)]
    struct SlowProjection {
        /// The numbers of the events applied, in order.
        applied: Arc<std::sync::Mutex<Vec<SequenceNumber>>>,
    }

    impl SlowProjection {
        fn applied(&self) -> Vec<SequenceNumber> {
            self.applied.lock().unwrap().clone()
        }
    }

    #[async_trait::async_trait]
    impl JournalProjection for SlowProjection {
        /// Takes 10ms over the event, then notes its number.
        async fn apply(&self, event: &SessionEvent) {
            tokio::time::sleep(Duration::from_millis(10)).await;
            self.applied.lock().unwrap().push(event.seq);
        }
    }

    #[derive(Clone, Default)]
    struct GatedProjection {
        /// The signal that an event is at the gate.
        reached: Arc<tokio::sync::Notify>,
        /// The gate events wait at.
        gate: Arc<tokio::sync::Notify>,
        /// The numbers of the events applied, in order.
        applied: Arc<std::sync::Mutex<Vec<SequenceNumber>>>,
    }

    impl GatedProjection {
        fn applied(&self) -> Vec<SequenceNumber> {
            self.applied.lock().unwrap().clone()
        }
    }

    #[async_trait::async_trait]
    impl JournalProjection for GatedProjection {
        /// Signals `reached`, waits at `gate` until the test lets the event
        /// through, then notes its number.
        async fn apply(&self, event: &SessionEvent) {
            self.reached.notify_one();
            self.gate.notified().await;
            self.applied.lock().unwrap().push(event.seq);
        }
    }

    #[derive(Default)]
    struct PanickingProjection {
        /// The numbers of the events it heard it panicked on, in order.
        panicked_on: Arc<std::sync::Mutex<Vec<SequenceNumber>>>,
    }

    #[async_trait::async_trait]
    impl JournalProjection for PanickingProjection {
        async fn apply(&self, _: &SessionEvent) {
            panic!("the projection panicked");
        }

        fn panicked(&self, event: &SessionEvent) {
            self.panicked_on.lock().unwrap().push(event.seq);
        }
    }

    /// A projection written without `async_trait`.
    struct PanickingBeforeItsFuture;

    impl JournalProjection for PanickingBeforeItsFuture {
        /// Panics while building the future, before there is a future to
        /// poll.
        fn apply<'projection, 'event, 'future>(
            &'projection self,
            _: &'event SessionEvent,
        ) -> Pin<Box<dyn std::future::Future<Output = ()> + Send + 'future>>
        where
            'projection: 'future,
            'event: 'future,
            Self: 'future,
        {
            panic!("the projection panicked before returning its future");
        }
    }

    async fn journal() -> SessionJournal {
        open("sess_1", Arc::new(InMemoryJournalStore::new())).await
    }

    async fn say_times(journal: &SessionJournal, run: RunId, n: u64) {
        for i in 0..n {
            journal
                .append(Some(run), said(&format!("w{i}")))
                .await
                .expect("append succeeds");
        }
    }

    async fn next(sub: &mut JournalSubscription) -> JournalItem {
        tokio::time::timeout(Duration::from_secs(5), sub.next())
            .await
            .expect("an item within 5s")
            .expect("the stream is open")
    }

    /// Whether nothing more is pending on the subscription right now.
    async fn quiet(sub: &mut JournalSubscription) -> bool {
        tokio::time::timeout(Duration::from_millis(50), sub.next())
            .await
            .is_err()
    }

    /// `event 3`, `gap→4`, `unknown 2`: the shape assertions compare.
    fn describe(item: &JournalItem) -> String {
        match item {
            JournalItem::Recorded(event) => format!("event {}", event.seq),
            JournalItem::Gap { resumed_at } => format!("gap→{resumed_at}"),
            JournalItem::Unknown { seq, .. } => format!("unknown {seq}"),
            JournalItem::StoreUnreadable { from } => format!("unreadable from {from}"),
        }
    }

    async fn take(sub: &mut JournalSubscription, n: usize) -> Vec<String> {
        let mut items = Vec::with_capacity(n);
        for _ in 0..n {
            items.push(describe(&next(sub).await));
        }
        items
    }

    fn events(range: std::ops::RangeInclusive<u64>) -> Vec<String> {
        range.map(|n| format!("event {n}")).collect()
    }

    /// An in-memory store with faults a test switches on: appends that fail
    /// with a refusal a later try can get through, reads that fail, and
    /// entries it hands back undecoded.
    #[derive(Default)]
    struct FaultyStore {
        inner: InMemoryJournalStore,
        fail_appends: AtomicBool,
        /// How many appends it has refused.
        refused_appends: std::sync::atomic::AtomicUsize,
        fail_reads: AtomicBool,
        undecodable: std::sync::Mutex<HashSet<u64>>,
    }

    impl FaultyStore {
        fn set(flag: &AtomicBool, on: bool) {
            flag.store(on, Ordering::SeqCst);
        }
    }

    #[async_trait::async_trait]
    impl JournalStore for FaultyStore {
        async fn append(
            &self,
            session: &SessionId,
            expected: Option<SequenceNumber>,
            id: SessionEventId,
            run_id: Option<RunId>,
            at: Timestamp,
            payload: SessionEventPayload,
        ) -> Result<Arc<SessionEvent>, SessionStoreError> {
            if self.fail_appends.load(Ordering::SeqCst) {
                self.refused_appends.fetch_add(1, Ordering::SeqCst);
                return Err(SessionStoreError::Recoverable(
                    crate::session_store::StoreFault::new(std::io::Error::other("append refused")),
                ));
            }
            self.inner
                .append(session, expected, id, run_id, at, payload)
                .await
        }

        async fn read(
            &self,
            session: &SessionId,
            from: SequenceNumber,
            to: SequenceNumber,
            limit: usize,
        ) -> Result<Vec<JournalEntry>, SessionStoreError> {
            if self.fail_reads.load(Ordering::SeqCst) {
                return Err(SessionStoreError::Request {
                    reason: "read refused".to_string(),
                });
            }
            let undecodable = self.undecodable.lock().unwrap().clone();
            Ok(self
                .inner
                .read(session, from, to, limit)
                .await?
                .into_iter()
                .map(|entry| match entry {
                    JournalEntry::Event(event) if undecodable.contains(&event.seq.get()) => {
                        JournalEntry::Undecodable {
                            seq: event.seq,
                            raw: Bytes::from_static(b"{\"from\":\"the future\"}"),
                        }
                    }
                    other => other,
                })
                .collect())
        }

        async fn latest(
            &self,
            session: &SessionId,
        ) -> Result<Option<SequenceNumber>, SessionStoreError> {
            self.inner.latest(session).await
        }
    }

    #[tokio::test]
    async fn appends_mint_dense_numbers_from_the_first() {
        let store = Arc::new(InMemoryJournalStore::new());
        let journal = open("sess_1", store.clone()).await;
        let run = RunId::mint();
        assert_eq!(journal.latest(), None);

        let first = journal.append(Some(run), said("a")).await.unwrap();
        let second = journal.append(Some(run), said("b")).await.unwrap();
        let third = journal.append(None, started()).await.unwrap();

        assert_eq!(first.seq, SequenceNumber::FIRST);
        assert!(second.seq.follows(first.seq));
        assert!(third.seq.follows(second.seq));
        assert_eq!(journal.latest(), Some(third.seq));
        assert_eq!(
            store.latest(journal.session_id()).await.unwrap(),
            Some(third.seq),
            "the store confirmed every number the journal minted"
        );

        assert_eq!(first.session_id, "sess_1");
        assert_eq!(first.run_id, Some(run));
        assert_eq!(third.run_id, None, "an event of the session names no run");
        assert!(first.at.unix_millis() > 0);
    }

    /// The projection is given each event the journal appends, in order, and
    /// has applied it before a live follower receives it.
    #[tokio::test(start_paused = true)]
    async fn each_appended_event_reaches_the_projection_before_live_followers() {
        let projection = SlowProjection::default();
        let journal = Arc::new(
            open_with(
                "sess_1",
                Arc::new(InMemoryJournalStore::new()),
                Box::new(projection.clone()),
            )
            .await,
        );
        let mut follower = journal.subscribe(Cursor::Live);
        let appender = tokio::spawn({
            let journal = Arc::clone(&journal);
            async move { say_times(&journal, RunId::mint(), 3).await }
        });

        for expected in 1..=3 {
            let JournalItem::Recorded(event) = next(&mut follower).await else {
                panic!("expected an event");
            };
            assert_eq!(event.seq, seq(expected));
            assert!(
                projection.applied().contains(&event.seq),
                "the projection applied event {expected} before the follower got it"
            );
        }
        appender.await.unwrap();
        assert_eq!(projection.applied(), [seq(1), seq(2), seq(3)]);
    }

    /// An append whose caller is dropped while the projection applies its
    /// event still finishes: the store keeps the event, the projection
    /// applies it, and a live follower receives it.
    #[tokio::test(start_paused = true)]
    async fn an_append_whose_caller_is_dropped_during_its_projection_still_finishes() {
        let projection = GatedProjection::default();
        let store = Arc::new(InMemoryJournalStore::new());
        let journal =
            Arc::new(open_with("sess_1", store.clone(), Box::new(projection.clone())).await);
        let mut follower = journal.subscribe(Cursor::Live);
        let caller = tokio::spawn({
            let journal = Arc::clone(&journal);
            async move { journal.append(Some(RunId::mint()), said("a")).await }
        });
        projection.reached.notified().await;

        caller.abort();
        assert!(caller.await.unwrap_err().is_cancelled());
        projection.gate.notify_one();

        assert_eq!(take(&mut follower, 1).await, events(1..=1));
        assert_eq!(projection.applied(), [seq(1)]);
        assert_eq!(
            store.latest(journal.session_id()).await.unwrap(),
            Some(seq(1))
        );
    }

    /// An append whose caller is dropped while it waits for the journal's
    /// lock, which another append holds, writes nothing.
    #[tokio::test(start_paused = true)]
    async fn an_append_whose_caller_is_dropped_while_it_waits_for_the_lock_writes_nothing() {
        let projection = GatedProjection::default();
        let store = Arc::new(InMemoryJournalStore::new());
        let journal =
            Arc::new(open_with("sess_1", store.clone(), Box::new(projection.clone())).await);
        let append = |text: &'static str| {
            let journal = Arc::clone(&journal);
            tokio::spawn(async move { journal.append(Some(RunId::mint()), said(text)).await })
        };
        let first = append("first");
        projection.reached.notified().await;
        let waiting = append("waiting");
        tokio::time::sleep(Duration::from_millis(10)).await;

        waiting.abort();
        assert!(waiting.await.unwrap_err().is_cancelled());
        projection.gate.notify_one();
        assert_eq!(first.await.unwrap().unwrap().seq, seq(1));
        tokio::time::sleep(Duration::from_millis(10)).await;

        assert_eq!(projection.applied(), [seq(1)]);
        assert_eq!(
            store.latest(journal.session_id()).await.unwrap(),
            Some(seq(1)),
            "the dropped append reached no store"
        );
    }

    /// A projection that panics does not fail the append: the event is
    /// stored, live followers get it, the projection hears of each panic,
    /// and the next append goes on.
    #[tokio::test]
    async fn a_panicking_projection_leaves_the_append_stored() {
        let store = Arc::new(InMemoryJournalStore::new());
        let projection = PanickingProjection::default();
        let panicked_on = Arc::clone(&projection.panicked_on);
        let journal = open_with("sess_1", store.clone(), Box::new(projection)).await;
        let mut follower = journal.subscribe(Cursor::Live);
        let run = RunId::mint();

        let first = journal.append(Some(run), said("a")).await.unwrap();
        let second = journal.append(Some(run), said("b")).await.unwrap();

        assert_eq!((first.seq, second.seq), (seq(1), seq(2)));
        assert_eq!(take(&mut follower, 2).await, events(1..=2));
        assert_eq!(
            store.latest(journal.session_id()).await.unwrap(),
            Some(seq(2))
        );
        assert_eq!(*panicked_on.lock().unwrap(), vec![seq(1), seq(2)]);
    }

    /// A projection that panics before it returns its future does not fail
    /// the append either.
    #[tokio::test]
    async fn a_projection_that_panics_before_its_future_leaves_the_append_stored() {
        let store = Arc::new(InMemoryJournalStore::new());
        let journal = open_with("sess_1", store.clone(), Box::new(PanickingBeforeItsFuture)).await;
        let mut follower = journal.subscribe(Cursor::Live);
        let run = RunId::mint();

        let first = journal.append(Some(run), said("a")).await.unwrap();
        let second = journal.append(Some(run), said("b")).await.unwrap();

        assert_eq!((first.seq, second.seq), (seq(1), seq(2)));
        assert_eq!(take(&mut follower, 2).await, events(1..=2));
        assert_eq!(
            store.latest(journal.session_id()).await.unwrap(),
            Some(seq(2))
        );
    }

    /// A session that outlives a process keeps counting from where the store
    /// left it, so a consumer holding an old cursor still has a position.
    #[tokio::test]
    async fn opening_a_journal_continues_the_sequence_the_store_holds() {
        let store: Arc<dyn JournalStore> = Arc::new(InMemoryJournalStore::new());
        let earlier = open("sess_1", store.clone()).await;
        say_times(&earlier, RunId::mint(), 3).await;
        drop(earlier);

        let reopened = open("sess_1", store).await;
        assert_eq!(reopened.latest(), Some(seq(3)));

        let event = reopened
            .append(Some(RunId::mint()), said("d"))
            .await
            .unwrap();
        assert_eq!(event.seq, seq(4));
    }

    /// A session whose entries the store let go still goes on numbering past
    /// what it handed out, so a reader holding an old number is never handed a
    /// different event under it, and one reading from the start is told what
    /// is gone.
    #[tokio::test]
    async fn a_reopened_session_whose_entries_were_evicted_keeps_numbering() {
        let store: Arc<dyn JournalStore> = Arc::new(InMemoryJournalStore::with_bounds(8, 1));
        let earlier = open("sess_a", store.clone()).await;
        say_times(&earlier, RunId::mint(), 3).await;
        drop(earlier);
        let other = open("sess_b", store.clone()).await;
        say_times(&other, RunId::mint(), 1).await;

        let reopened = open("sess_a", store).await;
        assert_eq!(reopened.latest(), Some(seq(3)));
        let next = reopened
            .append(Some(RunId::mint()), said("again"))
            .await
            .unwrap();
        assert_eq!(next.seq, seq(4));

        let mut sub = reopened.subscribe(Cursor::Start);
        assert_eq!(take(&mut sub, 2).await, ["gap→4", "event 4"]);
        let mut resumed = reopened.subscribe(Cursor::After(seq(3)));
        assert_eq!(take(&mut resumed, 1).await, events(4..=4));
    }

    /// Two journals open on one session are two writers. The first to append
    /// wins; the second is refused instead of interleaving its events, and it
    /// stays refused, its drain included, while the first goes on.
    #[tokio::test]
    async fn a_second_writer_on_a_session_is_refused_and_stays_refused() {
        let store: Arc<dyn JournalStore> = Arc::new(InMemoryJournalStore::new());
        let first = open("sess_1", store.clone()).await;
        let second = open("sess_1", store.clone()).await;
        let run = RunId::mint();

        first.append(Some(run), said("one")).await.unwrap();
        let conflict = second.append(Some(run), said("two")).await.unwrap_err();
        assert_eq!(
            conflict,
            SessionStoreError::Conflict {
                expected: None,
                actual: Some(seq(1)),
            }
        );

        // Fenced: refused without reaching the store, even once it would
        // have matched.
        let (context, events) = crate::run_context::RunContext::channel(run);
        assert!(
            context
                .emit(AgentEvent::single_agent(AgentEventPayload::TextDelta {
                    content: "late".to_string(),
                }))
                .await
        );
        drop(context);
        assert_eq!(second.drain(run, events).await.unwrap_err(), conflict);
        assert_eq!(
            second.append(Some(run), said("three")).await.unwrap_err(),
            conflict
        );

        let next = first.append(Some(run), said("four")).await.unwrap();
        assert_eq!(next.seq, seq(2));
        assert_eq!(
            store.latest(first.session_id()).await.unwrap(),
            Some(seq(2))
        );
    }

    /// A store failure that is not a conflict leaves the journal able to
    /// append: the next attempt reaches the store.
    #[tokio::test]
    async fn a_store_failure_does_not_fence_the_journal() {
        let store = Arc::new(FaultyStore::default());
        let journal = open("sess_1", store.clone()).await;
        FaultyStore::set(&store.fail_appends, true);
        journal.append(None, said("lost")).await.unwrap_err();
        FaultyStore::set(&store.fail_appends, false);
        assert_eq!(
            journal.append(None, said("kept")).await.unwrap().seq,
            seq(1)
        );
    }

    /// The next refused try a follower of the session's refusals gets, or
    /// `None` when none comes within 50ms.
    async fn next_refusal(refusals: &mut SessionRefusals) -> Option<RefusedWrite> {
        tokio::time::timeout(Duration::from_millis(50), refusals.next())
            .await
            .ok()
            .flatten()
    }

    /// An event written until the store takes it is tried again after each
    /// refusal, with the id and time it was minted with, until a try lands.
    /// Each refused try is signalled to a follower of the session's
    /// refusals as a refusal of its kind that a later try can pass, and the
    /// event lands with the id and time it was minted with.
    #[tokio::test(start_paused = true)]
    async fn an_event_written_until_recorded_is_tried_again_until_it_lands_with_its_id_and_time() {
        let store = Arc::new(FaultyStore::default());
        let journal = Arc::new(open("sess_1", store.clone()).await);
        let mut refusals = journal.refusals();
        let run = RunId::mint();
        FaultyStore::set(&store.fail_appends, true);

        let emitted = journal.emit(Some(run), finished());
        let (id, at) = (emitted.event().id, emitted.event().at);
        let writing = tokio::spawn({
            let journal = Arc::clone(&journal);
            async move { journal.append_until_recorded(emitted).await }
        });

        for _ in 0..3 {
            let refused = tokio::time::timeout(Duration::from_secs(10), refusals.next())
                .await
                .expect("a refused try within 10s")
                .expect("the journal is open");
            assert_eq!(refused.run_id, Some(run));
            assert_eq!(refused.kind, JournalEventKind::Ending);
            assert!(refused.error.can_land_later(), "{}", refused.error);
        }
        assert!(!writing.is_finished(), "the write goes on after refusals");

        FaultyStore::set(&store.fail_appends, false);
        let recorded = writing.await.unwrap().expect("the write lands");
        assert_eq!((recorded.id, recorded.at, recorded.seq), (id, at, seq(1)));
    }

    /// While a write is refused and tried again, a subscriber gets only
    /// recorded events, in order: the events before it, the write once it
    /// lands, and the events after it.
    #[tokio::test(start_paused = true)]
    async fn a_subscriber_gets_only_recorded_events_while_a_write_is_tried_again() {
        let store = Arc::new(FaultyStore::default());
        let journal = Arc::new(open("sess_1", store.clone()).await);
        let mut live = journal.subscribe(Cursor::Live);
        let run = RunId::mint();
        say_times(&journal, run, 2).await;
        FaultyStore::set(&store.fail_appends, true);

        let writing = tokio::spawn({
            let journal = Arc::clone(&journal);
            let emitted = journal.emit(Some(run), finished());
            async move { journal.append_until_recorded(emitted).await }
        });
        assert_eq!(take(&mut live, 2).await, events(1..=2));
        tokio::time::sleep(Duration::from_secs(1)).await;
        assert!(
            store.refused_appends.load(Ordering::SeqCst) >= 2,
            "the write was refused and tried again"
        );
        assert!(
            quiet(&mut live).await,
            "a refused try puts nothing on the stream"
        );

        FaultyStore::set(&store.fail_appends, false);
        writing.await.unwrap().expect("the write lands");
        say_times(&journal, run, 1).await;

        assert_eq!(take(&mut live, 2).await, events(3..=4));
        assert!(quiet(&mut live).await);
    }

    /// Each refused try of a write tried again is signalled to a follower of
    /// the session's refusals exactly once.
    #[tokio::test(start_paused = true)]
    async fn each_refused_try_is_signalled_once() {
        let store = Arc::new(FaultyStore::default());
        let journal = Arc::new(open("sess_1", store.clone()).await);
        let mut refusals = journal.refusals();
        FaultyStore::set(&store.fail_appends, true);

        let writing = tokio::spawn({
            let journal = Arc::clone(&journal);
            let emitted = journal.emit(Some(RunId::mint()), finished());
            async move { journal.append_until_recorded(emitted).await }
        });
        tokio::time::sleep(Duration::from_secs(1)).await;
        FaultyStore::set(&store.fail_appends, false);
        writing.await.unwrap().expect("the write lands");

        let refused_tries = store.refused_appends.load(Ordering::SeqCst);
        assert!(refused_tries >= 2, "{refused_tries}");
        let mut signalled = 0;
        while next_refusal(&mut refusals).await.is_some() {
            signalled += 1;
        }
        assert_eq!(signalled, refused_tries);
    }

    /// A follower of the session's refusals that restarts from now does not
    /// get a refused try sent before, and does get the next one.
    #[tokio::test(start_paused = true)]
    async fn a_refusals_follower_that_restarts_from_now_skips_earlier_refusals() {
        let store = Arc::new(FaultyStore::default());
        let journal = open("sess_1", store.clone()).await;
        let mut refusals = journal.refusals();
        let run = RunId::mint();
        FaultyStore::set(&store.fail_appends, true);
        journal.append(Some(run), started()).await.unwrap_err();

        refusals.restart_from_now();
        assert!(next_refusal(&mut refusals).await.is_none());

        journal.append(Some(run), said("lost")).await.unwrap_err();
        let refused = next_refusal(&mut refusals)
            .await
            .expect("the refusal after the restart");
        assert_eq!(refused.kind, JournalEventKind::AgentOutput);
    }

    /// A refused try holds the journal's newest number at the refusal, both
    /// as its writer gets it back and as a follower of the session's
    /// refusals gets it, whatever lands after it. A follower takes the
    /// refused tries already sent without waiting, and none once it has
    /// taken them.
    #[tokio::test(start_paused = true)]
    async fn a_refused_try_holds_the_newest_number_at_the_refusal() {
        let store = Arc::new(FaultyStore::default());
        let journal = open("sess_1", store.clone()).await;
        let run = RunId::mint();
        say_times(&journal, run, 2).await;
        let mut refusals = journal.refusals();

        FaultyStore::set(&store.fail_appends, true);
        let refused = journal
            .append_returning_refused_write(Some(run), said("refused"))
            .await
            .unwrap_err();
        FaultyStore::set(&store.fail_appends, false);
        journal.append(Some(run), said("after")).await.unwrap();

        assert_eq!(refused.newest_recorded_number, Some(seq(2)));
        let signalled = refusals.take_sent().expect("the refused try was sent");
        assert_eq!(signalled.newest_recorded_number, Some(seq(2)));
        assert!(refusals.take_sent().is_none());
        assert_eq!(journal.latest(), Some(seq(3)));
    }

    /// Only a refused write that waits in the session's line holds up the
    /// writes behind it. A refused ending of a run is skipped by a waiter in
    /// that line, which hears of a refused `ClaimsExhausted` after it.
    #[tokio::test(start_paused = true)]
    async fn a_refused_ending_does_not_hold_up_the_session_line() {
        let store = Arc::new(FaultyStore::default());
        let journal = open("sess_1", store.clone()).await;
        let mut refusals = journal.refusals();
        let run = RunId::mint();
        FaultyStore::set(&store.fail_appends, true);

        journal.append(Some(run), finished()).await.unwrap_err();
        journal
            .append(
                Some(run),
                SessionEventPayload::Lifecycle(LifecycleEvent::ClaimsExhausted),
            )
            .await
            .unwrap_err();

        let holding_up =
            tokio::time::timeout(Duration::from_secs(1), refusals.next_holding_up_the_line())
                .await
                .expect("a refusal in the line arrives")
                .expect("the journal is open");
        assert_eq!(holding_up.kind, JournalEventKind::ClaimsExhausted);
    }

    /// The kinds that wait in the session's line are the line's own writes,
    /// not a run's closing readings or ending.
    #[test]
    fn only_the_lines_own_writes_wait_in_the_session_line() {
        for kind in [
            JournalEventKind::StopRequested,
            JournalEventKind::ObserverDetached,
            JournalEventKind::ClaimsExhausted,
        ] {
            assert!(kind.waits_in_session_line(), "{kind:?}");
        }
        for kind in [
            JournalEventKind::Ending,
            JournalEventKind::ClosingReading,
            JournalEventKind::ObserverAttached,
            JournalEventKind::Started,
        ] {
            assert!(!kind.waits_in_session_line(), "{kind:?}");
        }
    }

    /// An event appended once that the store refuses is signalled once to a
    /// follower of the session's refusals as a refused try of its kind, and
    /// the refusal goes back to the caller, with no second try.
    #[tokio::test(start_paused = true)]
    async fn an_append_refused_is_signalled_once_and_not_tried_again() {
        let store = Arc::new(FaultyStore::default());
        let journal = open("sess_1", store.clone()).await;
        let mut refusals = journal.refusals();
        let run = RunId::mint();
        FaultyStore::set(&store.fail_appends, true);

        journal.append(Some(run), started()).await.unwrap_err();
        journal.append(Some(run), said("lost")).await.unwrap_err();

        let mut kinds = Vec::new();
        while let Some(refused) = next_refusal(&mut refusals).await {
            kinds.push((refused.run_id, refused.kind));
        }
        assert_eq!(
            kinds,
            [
                (Some(run), JournalEventKind::Started),
                (Some(run), JournalEventKind::AgentOutput),
            ]
        );
        assert_eq!(
            store.refused_appends.load(Ordering::SeqCst),
            2,
            "neither append is tried again"
        );
    }

    /// An event written until the store takes it is given up at once on a
    /// journal fenced (two writers detected): its one refused try is
    /// signalled as a refusal no later try can land, no second try follows,
    /// and nothing goes on the stream.
    #[tokio::test(start_paused = true)]
    async fn an_event_written_until_recorded_is_given_up_at_once_on_a_fenced_journal() {
        let store: Arc<dyn JournalStore> = Arc::new(InMemoryJournalStore::new());
        let first = open("sess_1", store.clone()).await;
        let second = open("sess_1", store.clone()).await;
        let run = RunId::mint();
        first.append(Some(run), said("one")).await.unwrap();
        second.append(Some(run), said("two")).await.unwrap_err();
        let mut live = second.subscribe(Cursor::Live);
        let mut refusals = second.refusals();

        let started_at = tokio::time::Instant::now();
        let given_up = second
            .append_until_recorded(second.emit(Some(run), finished()))
            .await
            .unwrap_err();

        assert!(!given_up.can_land_later(), "{given_up}");
        assert_eq!(started_at.elapsed(), Duration::ZERO, "no retry waited");
        let refused = next_refusal(&mut refusals)
            .await
            .expect("the refused try is signalled");
        assert_eq!(refused.error, given_up);
        assert!(next_refusal(&mut refusals).await.is_none());
        assert!(quiet(&mut live).await);
    }

    /// A store that forgets a session a journal still has open, entries and
    /// newest number both, does not restart the journal's numbering: the
    /// journal's expected number is where the session stands.
    #[tokio::test]
    async fn an_open_journal_keeps_numbering_when_the_store_forgets_its_session() {
        let store = Arc::new(InMemoryJournalStore::with_bounds(8, 1));
        let journal = open("sess_kept", store.clone()).await;
        say_times(&journal, RunId::mint(), 3).await;
        // Enough other sessions to push this one's entries and its number out.
        for i in 0..100 {
            let other = open(&format!("sess_{i}"), store.clone()).await;
            say_times(&other, RunId::mint(), 1).await;
        }
        assert_eq!(store.latest(journal.session_id()).await.unwrap(), None);

        let next = journal.append(None, said("on")).await.unwrap();
        assert_eq!(next.seq, seq(4));
    }

    /// The store mints a number only for an event it keeps: after a failed
    /// append the next one gets the number the failed one would have.
    #[tokio::test]
    async fn a_store_failure_mints_nothing() {
        let store = Arc::new(FaultyStore::default());
        let journal = open("sess_1", store.clone()).await;
        let run = RunId::mint();

        FaultyStore::set(&store.fail_appends, true);
        let err = journal.append(Some(run), said("lost")).await.unwrap_err();
        assert!(err.to_string().contains("append refused"), "{err}");
        assert_eq!(journal.latest(), None);

        FaultyStore::set(&store.fail_appends, false);
        let event = journal.append(Some(run), said("kept")).await.unwrap();
        assert_eq!(event.seq, SequenceNumber::FIRST);
    }

    /// The run's task appends the lifecycle around what it drains, and what
    /// comes out is one sequence with no second numbering for either half.
    #[tokio::test]
    async fn lifecycle_and_agent_events_share_one_sequence() {
        let journal = journal().await;
        let run = RunId::mint();
        let (context, events) = crate::run_context::RunContext::channel(run);

        journal.append(Some(run), started()).await.unwrap();
        for text in ["one", "two"] {
            assert!(
                context
                    .emit(AgentEvent::single_agent(AgentEventPayload::TextDelta {
                        content: text.to_string(),
                    }))
                    .await
            );
        }
        drop(context);
        journal.drain(run, events).await.unwrap();
        journal.append(Some(run), finished()).await.unwrap();

        let mut sub = journal.subscribe(Cursor::Start);
        let mut kinds = Vec::new();
        for _ in 0..4 {
            let JournalItem::Recorded(event) = next(&mut sub).await else {
                panic!("every item is an event");
            };
            assert_eq!(event.run_id, Some(run));
            kinds.push(match &event.payload {
                SessionEventPayload::Lifecycle(LifecycleEvent::Started { .. }) => "started",
                SessionEventPayload::Lifecycle(LifecycleEvent::Finished { .. }) => "finished",
                SessionEventPayload::Agent(_) => "agent",
                other => panic!("unexpected payload {other:?}"),
            });
        }
        assert_eq!(kinds, ["started", "agent", "agent", "finished"]);
        assert_eq!(journal.latest(), Some(seq(4)));
    }

    /// The drain stops at a store failure and lets go of the run's channel, so
    /// the run's next emit is refused at once rather than left waiting on a
    /// reader that is gone.
    #[tokio::test]
    async fn a_failed_drain_refuses_what_the_run_emits_next() {
        let store = Arc::new(FaultyStore::default());
        let journal = open("sess_1", store.clone()).await;
        let run = RunId::mint();
        let (context, events) = crate::run_context::RunContext::channel(run);
        FaultyStore::set(&store.fail_appends, true);

        let say = |text: &str| {
            AgentEvent::single_agent(AgentEventPayload::TextDelta {
                content: text.to_string(),
            })
        };
        assert!(context.emit(say("first")).await);
        let err = journal.drain(run, events).await.unwrap_err();
        assert!(err.to_string().contains("append refused"), "{err}");

        let next = tokio::time::timeout(Duration::from_secs(5), context.emit(say("next")))
            .await
            .expect("the emit returns rather than waiting");
        assert!(!next, "nothing reads the run's channel any more");
    }

    /// `tee_run_events` copies what the agent says onto the run's channel.
    /// The drain reads that channel into the journal, so a late observer
    /// reads the agent's words and not only its tool calls.
    #[tokio::test]
    async fn the_drain_records_what_the_copy_puts_on_the_channel() {
        use crate::provider_agent::{FinalResponseInfo, StreamItem, StreamedAssistantContent};

        let journal = journal().await;
        let run = RunId::mint();
        let (context, events) = crate::run_context::RunContext::channel(run);

        let items: Vec<Result<StreamItem, crate::provider_agent::StreamError>> = vec![
            Ok(StreamItem::StreamAssistantItem(
                StreamedAssistantContent::Text("Hel".to_string()),
            )),
            Ok(StreamItem::StreamAssistantItem(
                StreamedAssistantContent::Text("lo".to_string()),
            )),
            Ok(StreamItem::Final(FinalResponseInfo {
                content: "Hello".to_string(),
                usage: rig::completion::Usage {
                    input_tokens: 10,
                    output_tokens: 5,
                    total_tokens: 15,
                },
                cache_usage: None,
            })),
        ];
        // Consuming the teed stream drops the run with it, which closes the
        // channel the drain reads.
        let passed = crate::streaming::tee_run_events(
            context,
            aura_events::EmittingAgent::single_agent(),
            futures::stream::iter(items),
        )
        .collect::<Vec<_>>()
        .await
        .len();
        assert_eq!(passed, 3, "the content path still reaches its own consumer");

        journal.drain(run, events).await.unwrap();

        let mut sub = journal.subscribe(Cursor::Start);
        let mut words = Vec::new();
        for _ in 0..3 {
            let JournalItem::Recorded(event) = next(&mut sub).await else {
                panic!("every item is an event");
            };
            let SessionEventPayload::Agent(agent) = &event.payload else {
                panic!("every event is the agent's");
            };
            words.push(match &agent.payload {
                AgentEventPayload::TextDelta { content } => format!("delta:{content}"),
                AgentEventPayload::Completed { content, usage } => {
                    format!("completed:{content}:{}", usage.total_tokens.get())
                }
                other => panic!("unexpected payload {other:?}"),
            });
        }
        assert_eq!(words, ["delta:Hel", "delta:lo", "completed:Hello:15"]);
        assert!(quiet(&mut sub).await);
    }

    #[tokio::test]
    async fn a_subscriber_from_the_start_reads_replay_and_live_as_one_stream() {
        let journal = journal().await;
        let run = RunId::mint();
        say_times(&journal, run, 3).await;

        let mut sub = journal.subscribe(Cursor::Start);
        say_times(&journal, run, 2).await;

        assert_eq!(take(&mut sub, 5).await, events(1..=5));
        assert!(quiet(&mut sub).await, "nothing is delivered twice");
    }

    /// Attaching to a run is a cursor at its `Started`, inclusive, so the first
    /// thing the observer reads is the run beginning — and a consumer resuming
    /// from the last number it saw asks for what follows it.
    #[tokio::test]
    async fn from_and_after_cursors_place_a_subscriber_in_the_stream() {
        let journal = journal().await;
        let earlier = RunId::mint();
        say_times(&journal, earlier, 2).await;
        let run = RunId::mint();
        let started = journal.append(Some(run), started()).await.unwrap();
        say_times(&journal, run, 2).await;

        let mut attached = journal.subscribe(Cursor::From(started.seq));
        assert_eq!(take(&mut attached, 3).await, events(3..=5));
        assert!(quiet(&mut attached).await);

        let mut resumed = journal.subscribe(Cursor::After(seq(4)));
        assert_eq!(take(&mut resumed, 1).await, events(5..=5));
        assert!(quiet(&mut resumed).await);

        let mut from_first = journal.subscribe(Cursor::From(SequenceNumber::FIRST));
        assert_eq!(take(&mut from_first, 5).await, events(1..=5));
    }

    #[tokio::test]
    async fn a_live_subscriber_sees_only_what_follows_its_joining() {
        let journal = journal().await;
        let run = RunId::mint();
        say_times(&journal, run, 3).await;

        let mut sub = journal.subscribe(Cursor::Live);
        assert!(quiet(&mut sub).await, "nothing is replayed");

        say_times(&journal, run, 2).await;
        assert_eq!(take(&mut sub, 2).await, events(4..=5));
    }

    /// A cursor past the end of the stream is a live subscription that also
    /// skips whatever is appended up to it.
    #[tokio::test]
    async fn a_cursor_beyond_the_newest_event_waits_for_it() {
        let journal = journal().await;
        let run = RunId::mint();
        say_times(&journal, run, 2).await;

        let mut sub = journal.subscribe(Cursor::After(seq(4)));
        say_times(&journal, run, 3).await;

        assert_eq!(take(&mut sub, 1).await, events(5..=5));
        assert!(quiet(&mut sub).await);
    }

    /// The appender never waits on a reader: every append completes while the
    /// subscriber polls nothing. What the broadcast moved past is still in the
    /// store, so when the subscriber finally reads, it reads everything.
    #[tokio::test]
    async fn a_subscriber_slower_than_the_broadcast_catches_up_from_the_store() {
        let total = LIVE_CAPACITY as u64 + 8;
        let journal = open(
            "sess_1",
            Arc::new(InMemoryJournalStore::with_bounds(
                usize::try_from(total).unwrap(),
                8,
            )),
        )
        .await;
        let run = RunId::mint();

        let mut sub = journal.subscribe(Cursor::Live);
        assert!(
            quiet(&mut sub).await,
            "the subscriber is waiting on the broadcast"
        );
        tokio::time::timeout(Duration::from_secs(5), say_times(&journal, run, total))
            .await
            .expect("appends complete without the subscriber reading");

        let mut expected = SequenceNumber::FIRST;
        for _ in 0..total {
            let item = next(&mut sub).await;
            let JournalItem::Recorded(event) = &item else {
                panic!("expected event {expected}, got {}", describe(&item));
            };
            assert_eq!(event.seq, expected);
            expected = expected.next();
        }
        assert!(quiet(&mut sub).await);
    }

    /// A subscriber that falls further behind than either the broadcast or the
    /// store keeps is told what neither holds, once, and handed the rest in
    /// order: what its buffer still holds as well as what the store does.
    #[tokio::test]
    async fn a_subscriber_slower_than_the_store_keeps_is_told_only_what_it_lost() {
        let total = LIVE_CAPACITY as u64 + 8;
        let journal = open("sess_1", Arc::new(InMemoryJournalStore::with_bounds(8, 8))).await;
        let run = RunId::mint();

        let mut sub = journal.subscribe(Cursor::Live);
        assert!(quiet(&mut sub).await);
        say_times(&journal, run, total).await;

        // The buffer kept the newest `LIVE_CAPACITY`; the store, a subset of them.
        let resumed_at = total - LIVE_CAPACITY as u64 + 1;
        let mut expected = vec![format!("gap→{resumed_at}")];
        expected.extend(events(resumed_at..=total));
        assert_eq!(take(&mut sub, expected.len()).await, expected);
        assert!(quiet(&mut sub).await);
    }

    /// Events published after a subscriber joined are in its own buffer, so a
    /// store that keeps fewer of them than the buffer does loses none of them.
    #[tokio::test]
    async fn a_store_keeping_fewer_than_the_buffer_loses_no_buffered_event() {
        let journal = open("sess_1", Arc::new(InMemoryJournalStore::with_bounds(1, 8))).await;
        let run = RunId::mint();

        let mut live = journal.subscribe(Cursor::Live);
        let mut from_start = journal.subscribe(Cursor::Start);
        say_times(&journal, run, 3).await;

        assert_eq!(take(&mut live, 3).await, events(1..=3));
        assert!(quiet(&mut live).await);
        assert_eq!(take(&mut from_start, 3).await, events(1..=3));
        assert!(quiet(&mut from_start).await);
    }

    /// A subscriber that lagged and is only read after the journal has gone
    /// still gets every event before its stream ends.
    #[tokio::test]
    async fn a_lagged_subscriber_reads_everything_after_the_journal_closes() {
        let total = LIVE_CAPACITY as u64 + 8;
        let journal = open(
            "sess_1",
            Arc::new(InMemoryJournalStore::with_bounds(
                usize::try_from(total).unwrap(),
                8,
            )),
        )
        .await;
        let mut sub = journal.subscribe(Cursor::Live);
        assert!(quiet(&mut sub).await);
        say_times(&journal, RunId::mint(), total).await;
        drop(journal);

        let mut seen = Vec::new();
        while let Some(item) = tokio::time::timeout(Duration::from_secs(5), sub.next())
            .await
            .expect("the stream ends within 5s")
        {
            seen.push(describe(&item));
        }
        assert_eq!(seen, events(1..=total));
    }

    /// The store keeps a suffix of the session. A cursor older than that gets
    /// the suffix, told first what it will not get.
    #[tokio::test]
    async fn a_cursor_older_than_the_store_holds_replays_from_the_bound_and_says_so() {
        let journal = open("sess_1", Arc::new(InMemoryJournalStore::with_bounds(5, 8))).await;
        say_times(&journal, RunId::mint(), 8).await;

        let mut sub = journal.subscribe(Cursor::Start);
        let mut expected = vec!["gap→4".to_string()];
        expected.extend(events(4..=8));
        assert_eq!(take(&mut sub, 6).await, expected);
        assert!(quiet(&mut sub).await);

        let mut inside = journal.subscribe(Cursor::From(seq(6)));
        assert_eq!(take(&mut inside, 3).await, events(6..=8));
    }

    /// A store that evicted the whole session cannot say what it held, and the
    /// journal does not need it to: the sequence it minted says what is gone.
    #[tokio::test]
    async fn a_session_the_store_evicted_gaps_to_the_next_event_at_once() {
        let store = Arc::new(InMemoryJournalStore::with_bounds(100, 1));
        let evicted = open("sess_a", store.clone()).await;
        let run = RunId::mint();
        say_times(&evicted, run, 3).await;
        let other = open("sess_b", store).await;
        say_times(&other, RunId::mint(), 1).await;

        let mut sub = evicted.subscribe(Cursor::Start);
        assert_eq!(
            take(&mut sub, 1).await,
            ["gap→4"],
            "the gap is reported now, not held until something live arrives"
        );
        assert!(quiet(&mut sub).await);

        say_times(&evicted, run, 1).await;
        assert_eq!(take(&mut sub, 1).await, events(4..=4));
    }

    /// A range read from the store alone needs no journal, and ends once
    /// it reaches its last number. Here the store keeps events 4 to 8 of 8.
    /// A range that starts before 4 opens with a gap. A range whose last
    /// number is past 8 ends with a gap that resumes after that last number,
    /// since the store does not have its end.
    #[tokio::test]
    async fn a_range_read_from_the_store_ends_after_its_last_number() {
        let store: Arc<dyn JournalStore> = Arc::new(InMemoryJournalStore::with_bounds(5, 8));
        let journal = open("sess_1", Arc::clone(&store)).await;
        say_times(&journal, RunId::mint(), 8).await;
        drop(journal);
        let read = |from: Cursor, last: u64| {
            let items = read_range_from_store(
                Arc::clone(&store),
                SessionId::new("sess_1").unwrap(),
                from,
                seq(last),
            );
            tokio::time::timeout(
                Duration::from_secs(5),
                items.map(|item| describe(&item)).collect::<Vec<_>>(),
            )
        };

        assert_eq!(read(Cursor::After(seq(5)), 7).await.unwrap(), events(6..=7));
        assert_eq!(
            read(Cursor::Start, 5).await.unwrap(),
            ["gap→4", "event 4", "event 5"]
        );
        assert_eq!(
            read(Cursor::From(seq(7)), 10).await.unwrap(),
            ["event 7", "event 8", "gap→11"]
        );
        assert_eq!(
            read(Cursor::After(seq(8)), 8).await.unwrap(),
            Vec::<String>::new()
        );
        assert_eq!(
            read(Cursor::Live, 8).await.unwrap(),
            Vec::<String>::new(),
            "a live cursor reads only what comes after the range"
        );
    }

    /// An entry a newer binary wrote is a position in the stream, not a hole:
    /// replay carries it as unknown and continues.
    #[tokio::test]
    async fn an_undecodable_entry_is_replayed_in_its_place() {
        let store = Arc::new(FaultyStore::default());
        let journal = open("sess_1", store.clone()).await;
        say_times(&journal, RunId::mint(), 3).await;
        store.undecodable.lock().unwrap().insert(2);

        let mut sub = journal.subscribe(Cursor::Start);
        let first = next(&mut sub).await;
        let second = next(&mut sub).await;
        let third = next(&mut sub).await;
        assert_eq!(describe(&first), "event 1");
        assert_eq!(describe(&third), "event 3");
        let JournalItem::Unknown { seq: at, raw } = second else {
            panic!("the undecodable entry is carried as unknown, got {second:?}");
        };
        assert_eq!(at, seq(2));
        assert_eq!(raw, Bytes::from_static(b"{\"from\":\"the future\"}"));
        assert!(quiet(&mut sub).await);
    }

    /// A store that cannot be read is said so, from the first number the
    /// read failed at, rather than as a gap, which would say the events are
    /// gone. Silence would read as a quiet session. The subscriber then goes
    /// on live.
    #[tokio::test]
    async fn a_failed_read_is_reported_as_unreadable_not_as_a_gap() {
        let store = Arc::new(FaultyStore::default());
        let journal = open("sess_1", store.clone()).await;
        let run = RunId::mint();
        say_times(&journal, run, 3).await;
        FaultyStore::set(&store.fail_reads, true);

        let mut sub = journal.subscribe(Cursor::Start);
        assert_eq!(take(&mut sub, 1).await, ["unreadable from 1"]);
        assert!(quiet(&mut sub).await);

        say_times(&journal, run, 1).await;
        assert_eq!(take(&mut sub, 1).await, events(4..=4));
    }

    /// A range read whose store read fails ends with the store unreadable
    /// from where it failed, and with no gap after it.
    #[tokio::test]
    async fn a_range_read_that_fails_ends_unreadable_without_a_gap() {
        let store = Arc::new(FaultyStore::default());
        let journal = open("sess_1", store.clone()).await;
        say_times(&journal, RunId::mint(), 3).await;
        FaultyStore::set(&store.fail_reads, true);

        let items: Vec<String> = read_range_from_store(
            store.clone(),
            journal.session_id().clone(),
            Cursor::Start,
            seq(3),
        )
        .map(|item| describe(&item))
        .collect()
        .await;

        assert_eq!(items, ["unreadable from 1"]);
    }

    /// A store whose first read holds until released, standing in for one
    /// that awaits a round trip while the run keeps going.
    struct SlowStore {
        inner: InMemoryJournalStore,
        hold_first_read: AtomicBool,
        release: tokio::sync::Notify,
    }

    #[async_trait::async_trait]
    impl JournalStore for SlowStore {
        async fn append(
            &self,
            session: &SessionId,
            expected: Option<SequenceNumber>,
            id: SessionEventId,
            run_id: Option<RunId>,
            at: Timestamp,
            payload: SessionEventPayload,
        ) -> Result<Arc<SessionEvent>, SessionStoreError> {
            self.inner
                .append(session, expected, id, run_id, at, payload)
                .await
        }

        async fn read(
            &self,
            session: &SessionId,
            from: SequenceNumber,
            to: SequenceNumber,
            limit: usize,
        ) -> Result<Vec<JournalEntry>, SessionStoreError> {
            if self.hold_first_read.swap(false, Ordering::SeqCst) {
                self.release.notified().await;
            }
            self.inner.read(session, from, to, limit).await
        }

        async fn latest(
            &self,
            session: &SessionId,
        ) -> Result<Option<SequenceNumber>, SessionStoreError> {
            self.inner.latest(session).await
        }
    }

    /// The broadcast wraps behind a replay that takes long enough. What it
    /// dropped is still in the store, so the subscriber reads it from there
    /// and never learns the broadcast moved on without it.
    #[tokio::test]
    async fn a_replay_the_broadcast_wraps_behind_catches_up_from_the_store() {
        let total = LIVE_CAPACITY as u64 + 50;
        let store = Arc::new(SlowStore {
            inner: InMemoryJournalStore::with_bounds(usize::try_from(total).unwrap(), 8),
            hold_first_read: AtomicBool::new(true),
            release: tokio::sync::Notify::new(),
        });
        let journal = open("sess_1", store.clone()).await;
        let run = RunId::mint();
        say_times(&journal, run, 3).await;

        let mut sub = journal.subscribe(Cursor::Start);
        // Poll once so the replay is parked inside the held read, then let the
        // run outpace the broadcast's buffer while it waits.
        assert!(quiet(&mut sub).await, "the first read is held");
        say_times(&journal, run, total - 3).await;
        store.release.notify_one();

        let mut expected = SequenceNumber::FIRST;
        for _ in 0..total {
            let item = next(&mut sub).await;
            let JournalItem::Recorded(event) = &item else {
                panic!("expected event {expected}, got {}", describe(&item));
            };
            assert_eq!(event.seq, expected);
            expected = expected.next();
        }
        assert!(quiet(&mut sub).await);
    }

    /// Replay crosses page boundaries without a seam: no gap, no repeat.
    #[tokio::test]
    async fn a_long_replay_is_dense_across_its_pages() {
        let total = REPLAY_PAGE as u64 * 2 + 37;
        let journal = open(
            "sess_1",
            Arc::new(InMemoryJournalStore::with_bounds(
                usize::try_from(total).unwrap(),
                8,
            )),
        )
        .await;
        say_times(&journal, RunId::mint(), total).await;

        let mut sub = journal.subscribe(Cursor::Start);
        let mut expected = SequenceNumber::FIRST;
        for _ in 0..total {
            let JournalItem::Recorded(event) = next(&mut sub).await else {
                panic!("replay is events only");
            };
            assert_eq!(event.seq, expected);
            expected = expected.next();
        }
        assert!(quiet(&mut sub).await);
    }

    #[tokio::test]
    async fn the_stream_ends_when_the_journal_is_dropped() {
        let journal = journal().await;
        say_times(&journal, RunId::mint(), 1).await;
        let mut sub = journal.subscribe(Cursor::Start);
        assert_eq!(take(&mut sub, 1).await, events(1..=1));

        drop(journal);
        let end = tokio::time::timeout(Duration::from_secs(5), sub.next())
            .await
            .expect("the stream ends within 5s");
        assert!(end.is_none());
    }

    /// Subscribers join while the writer is mid-stream, on other threads, and
    /// each still reads every event exactly once: the replay-then-live join is
    /// exact by sequence number, whatever the timing.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn every_subscriber_sees_each_event_exactly_once_however_it_joins() {
        const TOTAL: u64 = 400;
        const SUBSCRIBERS: u64 = 12;

        let journal = Arc::new(
            open(
                "sess_1",
                Arc::new(InMemoryJournalStore::with_bounds(
                    usize::try_from(TOTAL).unwrap(),
                    8,
                )),
            )
            .await,
        );
        let run = RunId::mint();

        let writer = {
            let journal = Arc::clone(&journal);
            tokio::spawn(async move {
                for i in 0..TOTAL {
                    journal
                        .append(Some(run), said(&i.to_string()))
                        .await
                        .unwrap();
                    if i % 7 == 0 {
                        tokio::task::yield_now().await;
                    }
                }
            })
        };

        let mut readers = Vec::new();
        for i in 0..SUBSCRIBERS {
            let journal = Arc::clone(&journal);
            readers.push(tokio::spawn(async move {
                // Stagger the joins across the writer's progress.
                tokio::time::sleep(Duration::from_micros(i * 150)).await;
                let mut sub = journal.subscribe(Cursor::Start);
                let mut seen = Vec::new();
                loop {
                    match next(&mut sub).await {
                        JournalItem::Recorded(event) => {
                            seen.push(event.seq.get());
                            if event.seq.get() == TOTAL {
                                break seen;
                            }
                        }
                        other => panic!("subscriber {i} saw {}", describe(&other)),
                    }
                }
            }));
        }

        writer.await.unwrap();
        let complete: Vec<u64> = (1..=TOTAL).collect();
        for (i, reader) in readers.into_iter().enumerate() {
            let seen = reader.await.unwrap();
            assert_eq!(
                seen, complete,
                "subscriber {i} read every event once, in order"
            );
        }
    }

    /// A store that counts its reads.
    #[derive(Default)]
    struct CountingStore {
        inner: InMemoryJournalStore,
        reads: std::sync::atomic::AtomicUsize,
    }

    #[async_trait::async_trait]
    impl JournalStore for CountingStore {
        async fn append(
            &self,
            session: &SessionId,
            expected: Option<SequenceNumber>,
            id: SessionEventId,
            run_id: Option<RunId>,
            at: Timestamp,
            payload: SessionEventPayload,
        ) -> Result<Arc<SessionEvent>, SessionStoreError> {
            self.inner
                .append(session, expected, id, run_id, at, payload)
                .await
        }
        async fn read(
            &self,
            session: &SessionId,
            from: SequenceNumber,
            to: SequenceNumber,
            limit: usize,
        ) -> Result<Vec<JournalEntry>, SessionStoreError> {
            self.reads.fetch_add(1, Ordering::SeqCst);
            self.inner.read(session, from, to, limit).await
        }
        async fn latest(
            &self,
            session: &SessionId,
        ) -> Result<Option<SequenceNumber>, SessionStoreError> {
            self.inner.latest(session).await
        }
    }

    /// Replaying the short suffix a store retains of a long stream costs reads
    /// in proportion to what is retained, not to every number ever minted.
    #[tokio::test]
    async fn a_replay_reads_only_what_the_store_retains() {
        let store = Arc::new(CountingStore {
            inner: InMemoryJournalStore::with_bounds(8, 8),
            reads: Default::default(),
        });
        let journal = open("sess_1", store.clone()).await;
        say_times(&journal, RunId::mint(), 100_000).await;

        let mut sub = journal.subscribe(Cursor::Start);
        let mut items = take(&mut sub, 9).await;
        assert_eq!(items.remove(0), "gap→99993");
        assert_eq!(items, events(99_993..=100_000));
        let reads = store.reads.load(Ordering::SeqCst);
        assert!(
            reads <= 2,
            "replaying 8 retained events took {reads} store reads"
        );
    }
}
