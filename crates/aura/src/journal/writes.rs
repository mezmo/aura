//! The ordered writer of a session's journal: the one writer that owns the
//! events the session owes its journal and writes them in the order they
//! happened.
//!
//! A producer reserves a place in the session's order when its event
//! happens, and fills the place later with what to write there. The
//! writer's one draining task writes the place at the head of the line,
//! and only then the next, so no write passes an earlier one.
//!
//! A place is filled with one of four kinds of work:
//!
//! - a one-shot write, tried once at its turn and answered: a run's agent
//!   output, an `ObserversReset`;
//! - a turn handed to the producer, which decides at its turn what to
//!   write, writes it once and hands the turn back: `Accepted` and its
//!   `Queued`, `Started`, an attach;
//! - owed events, which have happened and are tried until the store takes
//!   them, in order;
//! - a run's ending: its closing readings, owed at the place, then its
//!   terminal event, owed after every write reserved by the time the last
//!   reading lands.
//!
//! An owed event is tried until the store takes it, and nothing behind it
//! is written first. How long the writer waits between tries, and when a
//! refused try is reported as a stalled journal, is set out at
//! `OrderedWriter::drain`. Only a conflict, which fences the journal (two
//! writers detected), or sealing the writer for shutdown stops the tries.
//! Sealing hands back the owed events that did not land.
//!
//! The owed events live in the writer's memory only. Nothing else keeps
//! them, so a process that stops loses the ones that have not landed.

use std::collections::{HashMap, VecDeque};
use std::panic::AssertUnwindSafe;
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock, PoisonError};
use std::task::{Context, Poll};
use std::time::Duration;

use aura_events::event_types::EventType;
use aura_events::run::{ObserverId, SessionEvent, SessionEventPayload};
use aura_events::{RunId, SessionEventId, SessionId, Timestamp};
use futures::FutureExt;
use tokio::sync::{Notify, oneshot, watch};
use tokio_util::sync::CancellationToken;
use tracing::Instrument;

use super::{
    EmittedEvent, EmittedWrite, EventToWrite, JournalEventKind, JournalWriter, RETRY_FIRST_WAIT,
    RETRY_LONGEST_WAIT, RefusedWrite, WeakBroadcasts,
};
use crate::session_store::SessionStoreError;

#[cfg(test)]
mod tests;

/// The wait between two tries of an owed event that the store refused in a
/// way not known to pass.
pub(crate) const LASTING_REFUSAL_WAIT: Duration = Duration::from_secs(5);

/// The first attempt of an owed event whose refusal is reported as a
/// stalled journal.
pub(crate) const FIRST_STALLED_ATTEMPT: u32 = 5;

/// Where a session's ordered writer reports a stalled journal.
pub(crate) type StalledJournalHook = Arc<dyn Fn(&SessionJournalStalled) + Send + Sync>;

/// What a session's ordered writer calls once its line is empty and no
/// draining task runs.
pub(crate) type LineEmptiedHook = Arc<dyn Fn() + Send + Sync>;

/// What follows a run's terminal event once it has landed, given the event
/// as stored.
pub(crate) type AfterEndingLands = Box<dyn FnOnce(&Arc<SessionEvent>) + Send>;

/// What a run's ending tells its producer while the writer holds it.
pub(crate) trait RunEndingHook: Send {
    /// The run's terminal event landed, as the given stored event.
    fn landed(self: Box<Self>, stored: &Arc<SessionEvent>);

    /// The store refused the owed event at the head of the line, which the
    /// ending waits behind or is part of, in a way not known to pass.
    fn held_up(&self, _refused: &RefusedWrite) {}
}

/// The hook of an ending filled with a closure, which runs once the
/// terminal event lands.
struct AfterLanding(AfterEndingLands);

impl RunEndingHook for AfterLanding {
    fn landed(self: Box<Self>, stored: &Arc<SessionEvent>) {
        (self.0)(stored);
    }
}

/// A refused try of an owed event that the store has refused at least
/// [`FIRST_STALLED_ATTEMPT`] times.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SessionJournalStalled {
    pub session_id: SessionId,
    pub run_id: Option<RunId>,
    pub event_id: SessionEventId,
    /// The event's `type` on the wire.
    pub event_type: Option<String>,
    /// The try's number among the event's tries, from 1.
    pub attempt: u32,
    pub refusal_class: RefusalClass,
}

/// The kind of a journal store's refusal, without its text.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RefusalClass {
    BackendUnavailable,
    InvalidUrl,
    Connect,
    ConnectTimeout,
    Request,
    Recoverable,
    Decode,
    Conflict,
}

impl RefusalClass {
    /// The class's name on the wire and in metric labels.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::BackendUnavailable => "backend_unavailable",
            Self::InvalidUrl => "invalid_url",
            Self::Connect => "connect",
            Self::ConnectTimeout => "connect_timeout",
            Self::Request => "request",
            Self::Recoverable => "recoverable",
            Self::Decode => "decode",
            Self::Conflict => "conflict",
        }
    }

    /// The class of the given refusal.
    pub(crate) fn of(refusal: &SessionStoreError) -> Self {
        match refusal {
            SessionStoreError::BackendUnavailable { .. } => Self::BackendUnavailable,
            SessionStoreError::InvalidUrl { .. } => Self::InvalidUrl,
            SessionStoreError::Connect { .. } => Self::Connect,
            SessionStoreError::ConnectTimeout { .. } => Self::ConnectTimeout,
            SessionStoreError::Request { .. } => Self::Request,
            SessionStoreError::Recoverable(_) => Self::Recoverable,
            SessionStoreError::Decode { .. } => Self::Decode,
            SessionStoreError::Conflict { .. } => Self::Conflict,
        }
    }
}

/// Why a one-shot write did not land.
#[derive(Debug, Clone)]
pub(crate) enum OneShotRefused {
    /// The journal store refused the write's one try.
    Refused(RefusedWrite),
    /// The store refused an owed event ahead of the write, which was then
    /// not tried.
    BehindRefusedWrite(RefusedWrite),
    /// The earlier write the place depended on did not land.
    EarlierWriteDidNotLand,
    /// The writer was sealed before the write's turn.
    ShuttingDown,
}

/// What a place in a session's order is for, so a reader of the line can
/// tell the writes that change who is attached from the rest.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum PlaceLabel {
    /// Any write the line's readers do not ask about.
    Unlabelled,
    /// A run's `Accepted`.
    Accepted,
    /// An observer's attach, and whether the observer claims.
    Attach { claiming: bool },
    /// The given observer's detach.
    Departure(ObserverId),
    /// A run's `StopRequested`.
    StopRequested,
}

/// Whether a write in a session's order landed, once that is known.
#[derive(Clone)]
pub(crate) struct WriteOutcome(Arc<watch::Sender<Option<bool>>>);

impl Default for WriteOutcome {
    fn default() -> Self {
        Self(Arc::new(watch::Sender::new(None)))
    }
}

impl WriteOutcome {
    fn settle(&self, landed: bool) {
        self.0.send_if_modified(|outcome| {
            if outcome.is_some() {
                return false;
            }
            *outcome = Some(landed);
            true
        });
    }

    /// Whether the write landed. A write whose outcome is not known yet
    /// counts as not landed: a place is written only once every place ahead
    /// of it is settled, so a place's condition on an earlier write of the
    /// same session is always known by its turn.
    pub(crate) fn landed(&self) -> bool {
        *self.0.borrow() == Some(true)
    }

    /// Whether it is known yet whether the write landed.
    pub(crate) fn is_settled(&self) -> bool {
        self.0.borrow().is_some()
    }

    /// Waits until it is known whether the write landed, and returns
    /// whether it did.
    pub(crate) async fn settled(&self) -> bool {
        let mut outcome = self.0.subscribe();
        // The outcome owns its sender, so the wait cannot fail while it runs.
        let settled = outcome.wait_for(Option::is_some).await;
        settled.is_ok_and(|outcome| *outcome == Some(true))
    }
}

/// What a sealed writer hands back.
#[derive(Debug, Default)]
pub(crate) struct SealedWrites {
    /// The owed event whose try was still at the store when the wait for it
    /// ran out: the store may have taken it.
    pub(crate) uncertain: Option<Arc<EmittedEvent>>,
    /// The owed events the store refused at their last try.
    pub(crate) refused: Vec<Arc<EmittedEvent>>,
    /// The owed events never tried.
    pub(crate) not_tried: Vec<Arc<EmittedEvent>>,
}

impl SealedWrites {
    /// Every owed event that did not land, in order, the uncertain one
    /// first.
    pub(crate) fn all(&self) -> Vec<Arc<EmittedEvent>> {
        self.uncertain
            .iter()
            .chain(&self.refused)
            .chain(&self.not_tried)
            .cloned()
            .collect()
    }

    /// Whether nothing was handed back.
    pub(crate) fn is_empty(&self) -> bool {
        self.uncertain.is_none() && self.refused.is_empty() && self.not_tried.is_empty()
    }
}

/// The one writer of a session's journal that writes the events the
/// session owes it, in the order they happened.
pub(crate) struct OrderedWriter {
    journal_writer: Arc<JournalWriter>,
    broadcasts: WeakBroadcasts,
    line: Mutex<WriteLine>,
    stalled_hook: StalledJournalHook,
    line_emptied_hook: OnceLock<LineEmptiedHook>,
    /// Whether the line emptied hook is called the next time the line
    /// empties.
    line_emptied_hook_armed: AtomicBool,
    /// The signal that the writer was sealed.
    sealed: CancellationToken,
    /// Signals that the draining task stopped.
    drain_stopped: Notify,
    /// The async runtime the draining task runs on.
    runtime: tokio::runtime::Handle,
}

/// The places of a session's order of writes, oldest first.
struct WriteLine {
    /// The number the next place is given.
    next_number: u64,
    places: VecDeque<Place>,
    /// The refusals that took one-shot places out of the line before they
    /// were filled, by the place's number.
    refused_before_filled: HashMap<u64, OneShotRefused>,
    /// Whether a draining task is running.
    draining: bool,
    /// The owed event whose try is at the store.
    in_flight: Option<Arc<EmittedEvent>>,
    /// The owed event the store refused at its last try.
    last_refused: Option<SessionEventId>,
    /// Why the writer stopped writing.
    stopped: Option<WriterStop>,
}

/// Why a session's ordered writer stopped writing.
enum WriterStop {
    /// The process is shutting down.
    Sealed,
    /// The journal is fenced (two writers detected): the refused try that
    /// showed the other writer.
    Fenced(RefusedWrite),
}

/// One place in a session's order of writes.
struct Place {
    number: u64,
    /// The earlier write that has to land for this place to be written.
    condition: Option<WriteOutcome>,
    outcome: WriteOutcome,
    #[cfg_attr(
        not(test),
        expect(dead_code, reason = "only tests read the line's places")
    )]
    label: PlaceLabel,
    /// Whether the write at the place is tried once, so a refused owed
    /// event ahead of it refuses it.
    one_shot: bool,
    /// What to write at the place, `None` for a place not filled yet.
    work: Option<Work>,
}

/// The answer a one-shot write's producer waits on.
type OneShotAnswer = oneshot::Sender<Result<Arc<SessionEvent>, OneShotRefused>>;

/// Where a producer waiting for its turn gets it.
type TurnAnswer = oneshot::Sender<Result<HeldTurn, OneShotRefused>>;

/// What a place in a session's order holds to write.
enum Work {
    OneShot {
        event: Box<EventToWrite>,
        answer: OneShotAnswer,
    },
    /// A producer that writes at its turn itself.
    InTurn {
        turn: TurnAnswer,
    },
    Owed {
        events: VecDeque<EmittedWrite>,
    },
    /// A run's closing readings, at least one, and its terminal event.
    Ending {
        readings: VecDeque<EmittedWrite>,
        terminal: EmittedWrite,
        hook: Box<dyn RunEndingHook>,
    },
    /// A run's terminal event.
    Terminal {
        terminal: EmittedWrite,
        hook: Box<dyn RunEndingHook>,
    },
}

/// The write at the head of the line that the draining task tries next.
enum HeadWrite {
    /// A one-shot write, out of the line.
    OneShot {
        event: Box<EventToWrite>,
        outcome: WriteOutcome,
        answer: OneShotAnswer,
    },
    /// A producer's turn, its place still at the head of the line.
    InTurn { number: u64, turn: TurnAnswer },
    /// An owed event, still in its place at the head of the line.
    Owed {
        event: Arc<EmittedEvent>,
        kind: JournalEventKind,
    },
}

/// The tries of the owed event at the head of the line.
struct HeadTries {
    event_id: Option<SessionEventId>,
    /// The number of the try under way, from 1.
    attempt: u32,
    /// The wait after the next recoverable refusal.
    recoverable_wait: Duration,
}

/// The draining task of a session's ordered writer, while it runs.
struct DrainingTask<'writer> {
    writer: &'writer Arc<OrderedWriter>,
    /// Whether the task cleared the writer's draining mark itself.
    stopped_cleanly: bool,
}

/// A place in a session's order of writes that its producer holds and has
/// not filled.
#[must_use = "a reserved place holds up the writes behind it until it is filled or dropped"]
pub(crate) struct ReservedPlace {
    writer: Arc<OrderedWriter>,
    number: u64,
    outcome: WriteOutcome,
    filled: bool,
}

/// The answer to a one-shot write.
pub(crate) struct PendingOneShot(oneshot::Receiver<Result<Arc<SessionEvent>, OneShotRefused>>);

/// A producer's wait for its turn.
pub(crate) struct PendingTurn(oneshot::Receiver<Result<HeldTurn, OneShotRefused>>);

/// The turn of a place at the head of a session's line, held by its
/// producer: nothing behind the place is written until the turn ends. The
/// turn ends when it is dropped, or once the write it makes is answered.
#[must_use = "dropping the turn ends it with nothing written"]
pub(crate) struct HeldTurn {
    writer: Arc<OrderedWriter>,
    /// Hands the turn back.
    done: Option<oneshot::Sender<TurnEnd>>,
}

/// What the appends a producer made in its turn wrote.
pub(crate) struct AppendedInTurn {
    /// The events the store took, in order.
    pub(crate) stored: Vec<Arc<SessionEvent>>,
    /// The refused try that stopped the appends.
    pub(crate) refused: Option<RefusedWrite>,
}

/// How a producer hands its turn back.
enum TurnEnd {
    /// With whether the write it made landed.
    Written { landed: bool },
    /// With the given events owed at the turn's place.
    Owed(Vec<EmittedWrite>),
}

impl OrderedWriter {
    /// The ordered writer of the journal the given writer appends for. Its
    /// draining task runs on the async runtime this is called on.
    pub(super) fn new(
        journal_writer: Arc<JournalWriter>,
        broadcasts: WeakBroadcasts,
        stalled_hook: StalledJournalHook,
    ) -> Self {
        Self {
            journal_writer,
            broadcasts,
            line: Mutex::new(WriteLine {
                next_number: 0,
                places: VecDeque::new(),
                refused_before_filled: HashMap::new(),
                draining: false,
                in_flight: None,
                last_refused: None,
                stopped: None,
            }),
            stalled_hook,
            line_emptied_hook: OnceLock::new(),
            line_emptied_hook_armed: AtomicBool::new(false),
            sealed: CancellationToken::new(),
            drain_stopped: Notify::new(),
            runtime: tokio::runtime::Handle::current(),
        }
    }

    fn line(&self) -> MutexGuard<'_, WriteLine> {
        self.line.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Sets what the writer calls once its line is empty and no draining
    /// task runs, the next time that happens after the hook is armed (see
    /// [`arm_line_emptied_hook`](Self::arm_line_emptied_hook)). It is called
    /// on a task of its own, with no lock held, so it may take any. Set
    /// once; a later hook is not kept.
    pub(super) fn set_line_emptied_hook(&self, hook: LineEmptiedHook) {
        let _ = self.line_emptied_hook.set(hook);
    }

    /// Has the line emptied hook called the next time the line empties. A
    /// line that is empty already when this is called does not call it, so
    /// the caller checks the line again after arming it.
    pub(super) fn arm_line_emptied_hook(&self) {
        self.line_emptied_hook_armed.store(true, Ordering::Release);
    }

    /// Whether the writer has places in its line, or a draining task under
    /// way, and has not stopped. A stopped writer writes nothing more, so it
    /// owes nothing.
    pub(super) fn owes_writes(&self) -> bool {
        let line = self.line();
        line.stopped.is_none() && (!line.places.is_empty() || line.draining)
    }

    /// What each place in the writer's line is for, oldest first.
    #[cfg(test)]
    pub(super) fn places(&self) -> Vec<PlaceLabel> {
        self.line()
            .places
            .iter()
            .map(|place| place.label.clone())
            .collect()
    }

    /// Waits until the writer's line is empty and no draining task runs, or
    /// the writer has stopped.
    pub(super) async fn emptied(&self) {
        loop {
            let drain_stopped = self.drain_stopped.notified();
            tokio::pin!(drain_stopped);
            drain_stopped.as_mut().enable();
            {
                let line = self.line();
                if line.stopped.is_some() || (line.places.is_empty() && !line.draining) {
                    return;
                }
            }
            drain_stopped.await;
        }
    }

    /// Reserves the next place in the session's order, written only if the
    /// given earlier write of the same session lands. A one-shot place is
    /// refused when the store refuses an owed event ahead of it. A writer
    /// that has stopped gives a place that is not in its line, so filling
    /// it answers at once.
    pub(super) fn reserve(
        self: &Arc<Self>,
        condition: Option<WriteOutcome>,
        label: PlaceLabel,
        one_shot: bool,
    ) -> ReservedPlace {
        let outcome = WriteOutcome::default();
        let mut line = self.line();
        let number = line.next_number;
        line.next_number += 1;
        if line.stopped.is_some() {
            outcome.settle(false);
        } else {
            line.places.push_back(Place {
                number,
                condition,
                outcome: outcome.clone(),
                label,
                one_shot,
                work: None,
            });
            self.start_draining_if_ready(&mut line);
        }
        drop(line);
        ReservedPlace {
            writer: Arc::clone(self),
            number,
            outcome,
            filled: false,
        }
    }

    /// Fills the given place with the given work. A place no longer in the
    /// line was let go, because the earlier write it depended on did not
    /// land, because a refused owed event ahead of it took it out, or
    /// because the writer stopped, and its work is answered or dropped
    /// here: a one-shot write is refused, and owed events are logged when
    /// the writer stopped.
    fn fill(self: &Arc<Self>, number: u64, work: Work) {
        let mut line = self.line();
        if let Some(place) = line.places.iter_mut().find(|place| place.number == number) {
            place.work = Some(work);
            self.start_draining_if_ready(&mut line);
            return;
        }
        let refused_before_filled = line.refused_before_filled.remove(&number);
        let refusal = match (&line.stopped, refused_before_filled) {
            (_, Some(refusal)) => refusal,
            (None, None) => OneShotRefused::EarlierWriteDidNotLand,
            (Some(WriterStop::Sealed), None) => OneShotRefused::ShuttingDown,
            (Some(WriterStop::Fenced(conflict)), None) => OneShotRefused::Refused(conflict.clone()),
        };
        let stopped = line
            .stopped
            .as_ref()
            .map(|stop| matches!(stop, WriterStop::Sealed));
        drop(line);
        let unwritten = work.refuse(refusal);
        match stopped {
            Some(true) => self.log_lost(&unwritten),
            Some(false) => self.log_fenced(&unwritten),
            None => {}
        }
    }

    /// Lets the given unfilled place go.
    fn let_go(self: &Arc<Self>, number: u64) {
        let mut line = self.line();
        line.places.retain(|place| place.number != number);
        line.refused_before_filled.remove(&number);
        self.start_draining_if_ready(&mut line);
        let emptied = line.places.is_empty() && !line.draining && line.stopped.is_none();
        drop(line);
        if emptied {
            self.call_line_emptied_hook();
        }
    }

    /// Calls the line emptied hook on a task of its own, when it is armed.
    fn call_line_emptied_hook(&self) {
        if !self.line_emptied_hook_armed.swap(false, Ordering::AcqRel) {
            return;
        }
        if let Some(hook) = self.line_emptied_hook.get() {
            let hook = Arc::clone(hook);
            self.runtime.spawn(async move { hook() });
        }
    }

    /// Starts the draining task when the head of the line can be written,
    /// or let go, and no draining task is running.
    fn start_draining_if_ready(self: &Arc<Self>, line: &mut WriteLine) {
        let head_is_ready = line.places.front().is_some_and(|head| {
            head.work.is_some()
                || head
                    .condition
                    .as_ref()
                    .is_some_and(|earlier| earlier.is_settled() && !earlier.landed())
        });
        if line.draining || line.stopped.is_some() || !head_is_ready {
            return;
        }
        line.draining = true;
        self.runtime
            .spawn(Arc::clone(self).drain().in_current_span());
    }

    /// Writes the head of the line, and then the next, until the line is
    /// empty, its head is a place not filled yet, or the writer stops.
    ///
    /// A one-shot write is tried once and answered. A turn is handed to its
    /// producer, and nothing more is written until the producer hands it
    /// back. An owed event is tried until the store takes it: after a
    /// recoverable refusal again after a wait from [`RETRY_FIRST_WAIT`]
    /// doubling to [`RETRY_LONGEST_WAIT`], and after any other refusal but
    /// a conflict again every [`LASTING_REFUSAL_WAIT`]. Each refused try
    /// goes to the session's refusals, and answers every one-shot write
    /// reserved behind it with that refusal. A refusal not known to pass
    /// also goes to every run ending in the line. From the event's
    /// [`FIRST_STALLED_ATTEMPT`] on, each refused try is also reported to
    /// the stalled hook. A conflict stops the writer.
    async fn drain(self: Arc<Self>) {
        let mut draining = DrainingTask {
            writer: &self,
            stopped_cleanly: false,
        };
        let mut head_tries = HeadTries::new();
        loop {
            let (head, let_go) = {
                let mut line = self.line();
                if line.stopped.is_some() {
                    (None, Vec::new())
                } else {
                    line.next_head_write()
                }
            };
            for work in let_go {
                drop(work.refuse(OneShotRefused::EarlierWriteDidNotLand));
            }
            let Some(head) = head else {
                let emptied = {
                    let mut line = self.line();
                    // A place filled since the head was read is written by
                    // this task, as is a place let go meanwhile.
                    let head_is_ready = line.stopped.is_none()
                        && line.places.front().is_some_and(|head| {
                            head.work.is_some()
                                || head.condition.as_ref().is_some_and(|earlier| {
                                    earlier.is_settled() && !earlier.landed()
                                })
                        });
                    if head_is_ready {
                        continue;
                    }
                    line.draining = false;
                    draining.stopped_cleanly = true;
                    line.places.is_empty() && line.stopped.is_none()
                };
                if emptied {
                    self.call_line_emptied_hook();
                }
                return;
            };
            match head {
                HeadWrite::OneShot {
                    event,
                    outcome,
                    answer,
                } => self.write_one_shot(event, outcome, answer).await,
                HeadWrite::InTurn { number, turn } => self.hand_over_turn(number, turn).await,
                HeadWrite::Owed { event, kind } => {
                    let attempt = head_tries.begin(event.id);
                    self.line().in_flight = Some(Arc::clone(&event));
                    let tried = self.try_owed(&event, kind).await;
                    self.line().in_flight = None;
                    match tried {
                        Ok(stored) => {
                            head_tries.note_landed(&self.journal_writer.session_id, &event, kind);
                            self.note_owed_landed(event.id, &stored);
                        }
                        Err(refused) => {
                            let Some(wait) =
                                self.note_owed_refused(&event, attempt, refused, &mut head_tries)
                            else {
                                continue;
                            };
                            tokio::select! {
                                () = tokio::time::sleep(wait) => {}
                                () = self.sealed.cancelled() => {}
                            }
                        }
                    }
                }
            }
        }
    }

    /// Hands the turn of the place with the given number to its producer,
    /// waits until the producer hands it back, and then takes the place off
    /// the head of the line with whether its write landed. A producer that
    /// went away ends its turn with nothing written.
    async fn hand_over_turn(self: &Arc<Self>, number: u64, turn: TurnAnswer) {
        let (done, handed_back) = oneshot::channel();
        let held = HeldTurn {
            writer: Arc::clone(self),
            done: Some(done),
        };
        let end = match turn.send(Ok(held)) {
            Ok(()) => handed_back
                .await
                .unwrap_or(TurnEnd::Written { landed: false }),
            Err(_) => TurnEnd::Written { landed: false },
        };
        let mut line = self.line();
        let Some(head) = line.places.front_mut() else {
            return;
        };
        if head.number != number {
            return;
        }
        match end {
            TurnEnd::Owed(events) if !events.is_empty() => {
                // The place keeps its turn, now owing the given events.
                head.work = Some(Work::Owed {
                    events: events.into(),
                });
                head.one_shot = false;
            }
            TurnEnd::Owed(_) => {
                let place = line.places.pop_front().expect("the head was just read");
                place.outcome.settle(true);
            }
            TurnEnd::Written { landed } => {
                let place = line.places.pop_front().expect("the head was just read");
                place.outcome.settle(landed);
            }
        }
    }

    /// Tries the given one-shot write once, answers it, and settles its
    /// outcome. A conflict stops the writer. A write whose producer stopped
    /// waiting for its answer before its turn is not tried.
    async fn write_one_shot(
        &self,
        event: Box<EventToWrite>,
        outcome: WriteOutcome,
        answer: OneShotAnswer,
    ) {
        if answer.is_closed() {
            outcome.settle(false);
            return;
        }
        let written = self.append_in_turn(*event).await;
        outcome.settle(written.is_ok());
        let written = written.map_err(|refused| {
            if matches!(refused.error, SessionStoreError::Conflict { .. }) {
                self.stop_at_conflict(&refused);
            }
            OneShotRefused::Refused(refused)
        });
        // A producer that stopped waiting needs no answer.
        let _ = answer.send(written);
    }

    /// One try of the given owed event, with the id and time it was
    /// emitted with.
    async fn try_owed(
        &self,
        event: &EmittedEvent,
        kind: JournalEventKind,
    ) -> Result<Arc<SessionEvent>, RefusedWrite> {
        self.append_in_turn(EventToWrite {
            id: event.id,
            at: event.at,
            run_id: event.run_id,
            payload: event.payload.clone(),
            kind,
        })
        .await
    }

    /// Appends the given event under the journal's lock. A store that
    /// panics is answered as a refusal not known to pass, and sent to the
    /// session's refusals as any refusal is, so an owed event stays owed
    /// and the draining task goes on.
    async fn append_in_turn(&self, event: EventToWrite) -> Result<Arc<SessionEvent>, RefusedWrite> {
        let _lock = self.journal_writer.append_lock.lock().await;
        self.append_under_lock(event).await
    }

    /// Appends the given event while the caller holds the journal's lock,
    /// as [`append_in_turn`](Self::append_in_turn) describes.
    async fn append_under_lock(
        &self,
        event: EventToWrite,
    ) -> Result<Arc<SessionEvent>, RefusedWrite> {
        let run_id = event.run_id;
        let kind = event.kind;
        let appended = AssertUnwindSafe(
            self.journal_writer
                .append_under_lock(event, &self.broadcasts),
        )
        .catch_unwind()
        .await;
        appended.unwrap_or_else(|_| {
            let session_id = &self.journal_writer.session_id;
            tracing::error!(%session_id, ?run_id, ?kind, "the session journal's store panicked while appending an event");
            let refused = RefusedWrite {
                run_id,
                kind,
                error: SessionStoreError::Request {
                    reason: "the journal store panicked while appending".to_owned(),
                },
                newest_recorded_number: self.journal_writer.latest(),
            };
            if let Some(refusals) = self.broadcasts.refusals.upgrade() {
                let _ = refusals.send(refused.clone());
            }
            Err(refused)
        })
    }

    /// Takes the landed event with the given id off the head of the line,
    /// and runs what follows a run's terminal event once it has landed. An
    /// event no longer at the head, because the writer was sealed while its
    /// try was at the store, changes nothing.
    fn note_owed_landed(&self, event_id: SessionEventId, stored: &Arc<SessionEvent>) {
        let hook = {
            let mut line = self.line();
            if line.last_refused == Some(event_id) {
                line.last_refused = None;
            }
            line.take_landed_head_event(event_id)
        };
        let Some(hook) = hook else {
            return;
        };
        let ran = std::panic::catch_unwind(AssertUnwindSafe(|| hook.landed(stored)));
        if ran.is_err() {
            let session_id = &self.journal_writer.session_id;
            tracing::error!(%session_id, seq = %stored.seq, "what follows a run's landed terminal event panicked");
        }
    }

    /// Acts on a refused try of the owed event at the head of the line, and
    /// returns the wait before its next try, or `None` once the writer has
    /// stopped at a conflict.
    fn note_owed_refused(
        &self,
        event: &EmittedEvent,
        attempt: u32,
        refused: RefusedWrite,
        head_tries: &mut HeadTries,
    ) -> Option<Duration> {
        if matches!(refused.error, SessionStoreError::Conflict { .. }) {
            self.stop_at_conflict(&refused);
            return None;
        }
        let lasting = !refused.error.can_land_later();
        let one_shots_behind = {
            let mut line = self.line();
            line.last_refused = Some(event.id);
            if lasting {
                line.tell_endings_held_up(&refused);
            }
            line.take_one_shots_behind_head(&refused)
        };
        for work in one_shots_behind {
            drop(work.refuse(OneShotRefused::BehindRefusedWrite(refused.clone())));
        }
        let session_id = &self.journal_writer.session_id;
        let (run_id, event_id, kind, error) =
            (event.run_id, event.id, refused.kind, &refused.error);
        if attempt == 1 {
            tracing::warn!(%session_id, ?run_id, %event_id, ?kind, %error, "the session journal refused an event that has happened; writing it again until the store takes it");
        }
        if attempt >= FIRST_STALLED_ATTEMPT {
            if attempt == FIRST_STALLED_ATTEMPT {
                tracing::warn!(%session_id, ?run_id, %event_id, ?kind, attempt, %error, "the session journal is stalled on an event the store keeps refusing");
            }
            let stalled = SessionJournalStalled {
                session_id: session_id.clone(),
                run_id,
                event_id,
                event_type: EventType::name_of_payload(&event.payload),
                attempt,
                refusal_class: RefusalClass::of(error),
            };
            // The hook is the caller's code: a panic in it is logged, and the
            // event is still tried again, as after any refused try.
            let ran = std::panic::catch_unwind(AssertUnwindSafe(|| (self.stalled_hook)(&stalled)));
            if ran.is_err() {
                tracing::error!(%session_id, ?run_id, %event_id, attempt, "the session journal's stalled hook panicked");
            }
        }
        Some(head_tries.wait_after(error))
    }

    /// Stops the writer at the given conflict, with the journal fenced (two
    /// writers detected): every one-shot write and turn in the line is
    /// answered with it, and the owed events are dropped unwritten and
    /// logged.
    fn stop_at_conflict(&self, conflict: &RefusedWrite) {
        let places = {
            let mut line = self.line();
            line.stopped = Some(WriterStop::Fenced(conflict.clone()));
            line.refused_before_filled.clear();
            std::mem::take(&mut line.places)
        };
        let unwritten = refuse_places(places, || {
            OneShotRefused::BehindRefusedWrite(conflict.clone())
        });
        self.log_fenced(&unwritten);
    }

    /// Seals the writer: no try starts after this, a retry's wait is cut
    /// short, and a try under way finishes. Once the draining task has
    /// stopped, or the given wait for it has run out, every one-shot write
    /// and turn still in the line is answered as shutting down, and the
    /// owed events that did not land are handed back, in order, for the
    /// caller to log. They are lost. An owed event whose try was still at the store when
    /// the wait ran out is handed back as uncertain, since the store may
    /// yet take it. A place filled after the seal is answered the same way,
    /// and its owed events logged.
    pub(super) async fn seal(&self, wait: Duration) -> SealedWrites {
        {
            let mut line = self.line();
            if line.stopped.is_none() {
                line.stopped = Some(WriterStop::Sealed);
            }
        }
        self.sealed.cancel();
        let stopped = tokio::time::timeout(wait, async {
            loop {
                let drain_stopped = self.drain_stopped.notified();
                tokio::pin!(drain_stopped);
                drain_stopped.as_mut().enable();
                if !self.line().draining {
                    break;
                }
                drain_stopped.await;
            }
        })
        .await;
        let (places, in_flight, last_refused) = {
            let mut line = self.line();
            line.refused_before_filled.clear();
            (
                std::mem::take(&mut line.places),
                line.in_flight.clone(),
                line.last_refused,
            )
        };
        let uncertain = stopped.is_err().then_some(in_flight).flatten();
        let unwritten = refuse_places(places, || OneShotRefused::ShuttingDown);
        let mut sealed = SealedWrites::default();
        for event in unwritten {
            if uncertain
                .as_ref()
                .is_some_and(|uncertain| uncertain.id == event.id)
            {
                sealed.uncertain = Some(event);
            } else if last_refused == Some(event.id) {
                sealed.refused.push(event);
            } else {
                sealed.not_tried.push(event);
            }
        }
        sealed
    }

    /// Logs owed events the writer will not write, since it was sealed.
    fn log_lost(&self, events: &[Arc<EmittedEvent>]) {
        if events.is_empty() {
            return;
        }
        let session_id = &self.journal_writer.session_id;
        let event_ids = ids_of(events);
        tracing::error!(%session_id, ?event_ids, "the session journal was sealed with events still owed; they are lost");
    }

    /// Logs owed events the writer will not write, since the journal is
    /// fenced (two writers detected).
    fn log_fenced(&self, events: &[Arc<EmittedEvent>]) {
        if events.is_empty() {
            return;
        }
        let session_id = &self.journal_writer.session_id;
        let event_ids = ids_of(events);
        tracing::warn!(%session_id, ?event_ids, "the session journal is fenced (two writers detected); the events it owed stay unwritten");
    }
}

impl WriteLine {
    /// The write the draining task tries next, and the work of each place
    /// at the head that is let go first because its earlier write did not
    /// land. An owed place with no events left is settled as landed.
    /// `None` when the line is empty or its head is not filled yet.
    fn next_head_write(&mut self) -> (Option<HeadWrite>, Vec<Work>) {
        let mut let_go = Vec::new();
        loop {
            let Some(head) = self.places.front_mut() else {
                return (None, let_go);
            };
            if head
                .condition
                .as_ref()
                .is_some_and(|earlier| earlier.is_settled() && !earlier.landed())
            {
                let place = self.places.pop_front().expect("the head was just read");
                place.outcome.settle(false);
                let_go.extend(place.work);
                continue;
            }
            let Some(work) = head.work.as_mut() else {
                return (None, let_go);
            };
            let owed_head = match work {
                Work::OneShot { .. } => None,
                Work::InTurn { .. } => {
                    let number = head.number;
                    // The place stays at the head while its producer holds
                    // the turn; its work is taken out to answer.
                    let Some(Work::InTurn { turn }) = head.work.take() else {
                        unreachable!("the head's work was just read");
                    };
                    return (Some(HeadWrite::InTurn { number, turn }), let_go);
                }
                Work::Owed { events } => events.front().map(owed_head_write),
                Work::Ending { readings, .. } => readings.front().map(owed_head_write),
                Work::Terminal { terminal, .. } => Some(owed_head_write(terminal)),
            };
            if owed_head.is_some() {
                return (owed_head, let_go);
            }
            let place = self.places.pop_front().expect("the head was just read");
            if let Some(Work::OneShot { event, answer }) = place.work {
                return (
                    Some(HeadWrite::OneShot {
                        event,
                        outcome: place.outcome,
                        answer,
                    }),
                    let_go,
                );
            }
            place.outcome.settle(true);
        }
    }

    /// Takes the event with the given id, which landed, off the head of the
    /// line, and the place once nothing is left of it. The last of a run's
    /// closing readings puts its terminal event at the back of the line.
    /// Returns the hook of a landed terminal event. An event that is not at
    /// the head, because the line was emptied while it was at the store,
    /// changes nothing.
    fn take_landed_head_event(
        &mut self,
        event_id: SessionEventId,
    ) -> Option<Box<dyn RunEndingHook>> {
        let head = self.places.front_mut()?;
        let at_head = match head.work.as_ref() {
            Some(Work::Owed { events }) => events.front().map(|write| write.event.id),
            Some(Work::Ending { readings, .. }) => readings.front().map(|write| write.event.id),
            Some(Work::Terminal { terminal, .. }) => Some(terminal.event.id),
            Some(Work::OneShot { .. } | Work::InTurn { .. }) | None => None,
        };
        if at_head != Some(event_id) {
            return None;
        }
        let left = match head.work.as_mut() {
            Some(Work::Owed { events }) => {
                events.pop_front();
                events.len()
            }
            Some(Work::Ending { readings, .. }) => {
                readings.pop_front();
                readings.len()
            }
            Some(Work::Terminal { .. }) => 0,
            Some(Work::OneShot { .. } | Work::InTurn { .. }) | None => {
                unreachable!("an owed event's place holds it")
            }
        };
        if left > 0 {
            return None;
        }
        let place = self.places.pop_front().expect("the head was just read");
        place.outcome.settle(true);
        match place.work {
            Some(Work::Ending { terminal, hook, .. }) => {
                let number = self.next_number;
                self.next_number += 1;
                self.places.push_back(Place {
                    number,
                    condition: None,
                    outcome: WriteOutcome::default(),
                    label: PlaceLabel::Unlabelled,
                    one_shot: false,
                    work: Some(Work::Terminal { terminal, hook }),
                });
                None
            }
            Some(Work::Terminal { hook, .. }) => Some(hook),
            Some(Work::Owed { .. } | Work::OneShot { .. } | Work::InTurn { .. }) | None => None,
        }
    }

    /// Takes every one-shot place behind the head of the line out of it,
    /// settled as not landed. Returns the work of those filled; an unfilled
    /// one keeps the given refusal for when it is filled.
    fn take_one_shots_behind_head(&mut self, refused: &RefusedWrite) -> Vec<Work> {
        let mut taken = Vec::new();
        let mut index = 1;
        while index < self.places.len() {
            let place = &self.places[index];
            let refused_by_owed_head =
                place.one_shot || matches!(place.work, Some(Work::OneShot { .. }));
            if !refused_by_owed_head {
                index += 1;
                continue;
            }
            let place = self.places.remove(index).expect("the index is in the line");
            place.outcome.settle(false);
            match place.work {
                Some(work) => taken.push(work),
                None => {
                    self.refused_before_filled.insert(
                        place.number,
                        OneShotRefused::BehindRefusedWrite(refused.clone()),
                    );
                }
            }
        }
        taken
    }

    /// Tells every run ending in the line that the given refusal, not
    /// known to pass, holds it up.
    fn tell_endings_held_up(&self, refused: &RefusedWrite) {
        for place in &self.places {
            match &place.work {
                Some(Work::Ending { hook, .. } | Work::Terminal { hook, .. }) => {
                    hook.held_up(refused);
                }
                Some(Work::OneShot { .. } | Work::InTurn { .. } | Work::Owed { .. }) | None => {}
            }
        }
    }
}

impl Work {
    /// Answers a one-shot write or a turn with the given refusal, and
    /// returns the owed events that will not be written, in order. The hook
    /// of a run's ending is dropped unrun.
    fn refuse(self, refusal: OneShotRefused) -> Vec<Arc<EmittedEvent>> {
        let event_of = |write: EmittedWrite| write.event;
        match self {
            Self::OneShot { answer, .. } => {
                // A producer that stopped waiting needs no answer.
                let _ = answer.send(Err(refusal));
                Vec::new()
            }
            Self::InTurn { turn } => {
                let _ = turn.send(Err(refusal));
                Vec::new()
            }
            Self::Owed { events } => events.into_iter().map(event_of).collect(),
            Self::Ending {
                readings, terminal, ..
            } => readings
                .into_iter()
                .chain([terminal])
                .map(event_of)
                .collect(),
            Self::Terminal { terminal, .. } => vec![terminal.event],
        }
    }
}

impl HeadTries {
    fn new() -> Self {
        Self {
            event_id: None,
            attempt: 0,
            recoverable_wait: RETRY_FIRST_WAIT,
        }
    }

    /// Counts a try of the given event and returns its number. A try of an
    /// event other than the last one tried counts from 1.
    fn begin(&mut self, event_id: SessionEventId) -> u32 {
        if self.event_id != Some(event_id) {
            *self = Self::new();
            self.event_id = Some(event_id);
        }
        self.attempt = self.attempt.saturating_add(1);
        self.attempt
    }

    /// Logs an event that landed after a refusal.
    fn note_landed(&self, session_id: &SessionId, event: &EmittedEvent, kind: JournalEventKind) {
        if self.attempt > 1 {
            let (run_id, event_id, attempts) = (event.run_id, event.id, self.attempt);
            tracing::info!(%session_id, ?run_id, %event_id, ?kind, attempts, "the session journal recorded an event after refusing it");
        }
    }

    /// The wait before the next try after the given refusal.
    fn wait_after(&mut self, refusal: &SessionStoreError) -> Duration {
        if !refusal.can_land_later() {
            return LASTING_REFUSAL_WAIT;
        }
        let wait = self.recoverable_wait;
        self.recoverable_wait = wait.saturating_mul(2).min(RETRY_LONGEST_WAIT);
        wait
    }
}

impl Drop for DrainingTask<'_> {
    /// Clears the draining mark of a task that ended without clearing it,
    /// as when it panicked or its async runtime stopped, so a later fill
    /// starts another; then wakes a seal waiting for the task.
    fn drop(&mut self) {
        if !self.stopped_cleanly {
            self.writer.line().draining = false;
        }
        self.writer.drain_stopped.notify_waiters();
    }
}

impl ReservedPlace {
    /// Whether the write at this place lands, once that is known, for a
    /// later place to depend on.
    pub(crate) fn outcome(&self) -> WriteOutcome {
        self.outcome.clone()
    }

    /// Fills the place with a write tried once at its turn, with an id the
    /// journal mints now and the time now. The returned answer resolves
    /// once the write is tried, refused unwritten, or let go.
    pub(crate) fn fill_once(
        mut self,
        run_id: Option<RunId>,
        payload: SessionEventPayload,
    ) -> PendingOneShot {
        let kind = JournalEventKind::of(&payload, JournalEventKind::AgentOutput);
        let (answer, answered) = oneshot::channel();
        self.fill(Work::OneShot {
            event: Box::new(EventToWrite {
                id: SessionEventId::mint(),
                at: Timestamp::now(),
                run_id,
                payload,
                kind,
            }),
            answer,
        });
        PendingOneShot(answered)
    }

    /// Fills the place with a turn for its producer, who decides at its
    /// turn what to write there. The returned wait resolves with the turn
    /// once every place ahead is settled, or with why the place was let go
    /// first.
    pub(crate) fn fill_in_turn(mut self) -> PendingTurn {
        let (turn, waiting) = oneshot::channel();
        self.fill(Work::InTurn { turn });
        PendingTurn(waiting)
    }

    /// Fills the place with the given emitted events, owed in order.
    pub(crate) fn fill_owed(mut self, events: Vec<EmittedWrite>) {
        self.fill(Work::Owed {
            events: events.into(),
        });
    }

    /// Fills the place with a run's ending: the given closing readings,
    /// owed at this place, then the given terminal event, and what follows
    /// once the terminal event has landed. With no readings, the terminal
    /// event is owed at this place.
    pub(crate) fn fill_ending(
        self,
        readings: Vec<EmittedWrite>,
        terminal: EmittedWrite,
        after_landing: AfterEndingLands,
    ) {
        self.fill_ending_with(readings, terminal, Box::new(AfterLanding(after_landing)));
    }

    /// Fills the place with a run's ending as
    /// [`fill_ending`](Self::fill_ending) does, with the given hook told of
    /// its landing and of each refusal not known to pass that holds it up.
    /// A hook whose ending will not be written is dropped unrun.
    pub(crate) fn fill_ending_with(
        mut self,
        readings: Vec<EmittedWrite>,
        terminal: EmittedWrite,
        hook: Box<dyn RunEndingHook>,
    ) {
        self.fill(if readings.is_empty() {
            Work::Terminal { terminal, hook }
        } else {
            Work::Ending {
                readings: readings.into(),
                terminal,
                hook,
            }
        });
    }

    fn fill(&mut self, work: Work) {
        self.filled = true;
        self.writer.fill(self.number, work);
    }
}

impl Drop for ReservedPlace {
    /// Lets an unfilled place go, as a write that did not land.
    fn drop(&mut self) {
        if !self.filled {
            self.outcome.settle(false);
            self.writer.let_go(self.number);
        }
    }
}

impl Future for PendingOneShot {
    type Output = Result<Arc<SessionEvent>, OneShotRefused>;

    /// The write's answer. An answer dropped unsent, because the draining
    /// task stopped with its async runtime, reads as shutting down.
    fn poll(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        Pin::new(&mut self.0)
            .poll(cx)
            .map(|answer| answer.unwrap_or(Err(OneShotRefused::ShuttingDown)))
    }
}

impl Future for PendingTurn {
    type Output = Result<HeldTurn, OneShotRefused>;

    /// The turn, or why the place was let go. A turn dropped unsent, because
    /// the draining task stopped with its async runtime, reads as shutting
    /// down.
    fn poll(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        Pin::new(&mut self.0)
            .poll(cx)
            .map(|answer| answer.unwrap_or(Err(OneShotRefused::ShuttingDown)))
    }
}

impl HeldTurn {
    /// Appends the given event of the given run once, with an id the
    /// journal mints now and the time now, and ends the turn with whether
    /// it landed.
    pub(crate) async fn append(
        self,
        run_id: Option<RunId>,
        payload: SessionEventPayload,
    ) -> Result<Arc<SessionEvent>, RefusedWrite> {
        let AppendedInTurn {
            mut stored,
            refused,
        } = self.append_all_then(run_id, vec![payload], |_| {}).await;
        match refused {
            Some(refused) => Err(refused),
            None => Ok(stored.pop().expect("one event was appended")),
        }
    }

    /// Appends the given events of the given run once each, in order,
    /// under one hold of the journal's lock, with ids the journal mints now
    /// and the time now, and returns the events the store took and the
    /// refused try that stopped the rest. A conflict stops the writer.
    ///
    /// The given function is handed the answer before the turn ends, so
    /// what it records is in place before any place behind this one is
    /// written. The turn ends with the place landed when the first event
    /// landed.
    ///
    /// The appends run on a task of their own that holds the turn, so they
    /// finish, and the turn ends, even if the caller goes away. A store
    /// that panics is answered as a refusal not known to pass.
    pub(crate) async fn append_all_then(
        self,
        run_id: Option<RunId>,
        payloads: Vec<SessionEventPayload>,
        before_turn_ends: impl FnOnce(&AppendedInTurn) + Send + 'static,
    ) -> AppendedInTurn {
        let first_kind = payloads
            .first()
            .map_or(JournalEventKind::AgentOutput, |payload| {
                JournalEventKind::of(payload, JournalEventKind::AgentOutput)
            });
        let newest_recorded_number = self.writer.journal_writer.latest();
        let task = tokio::spawn(
            async move {
                let mut turn = self;
                let appended = turn.append_all_under_lock(run_id, payloads).await;
                before_turn_ends(&appended);
                turn.end(!appended.stored.is_empty());
                appended
            }
            .in_current_span(),
        );
        match task.await {
            Ok(appended) => appended,
            Err(error) if error.is_panic() => std::panic::resume_unwind(error.into_panic()),
            Err(_) => AppendedInTurn {
                stored: Vec::new(),
                refused: Some(RefusedWrite {
                    run_id,
                    kind: first_kind,
                    error: SessionStoreError::Request {
                        reason:
                            "the append's task was cancelled; the async runtime is shutting down"
                                .to_owned(),
                    },
                    newest_recorded_number,
                }),
            },
        }
    }

    /// The appends of [`append_all_then`](Self::append_all_then), made on
    /// the task that holds the turn.
    async fn append_all_under_lock(
        &self,
        run_id: Option<RunId>,
        payloads: Vec<SessionEventPayload>,
    ) -> AppendedInTurn {
        let writer = &self.writer;
        let _lock = writer.journal_writer.append_lock.lock().await;
        let mut stored = Vec::with_capacity(payloads.len());
        for payload in payloads {
            let kind = JournalEventKind::of(&payload, JournalEventKind::AgentOutput);
            let stopped = writer.line().stopped.as_ref().map(|stop| match stop {
                WriterStop::Fenced(conflict) => conflict.error.clone(),
                WriterStop::Sealed => SessionStoreError::Request {
                    reason: "the session journal's writer is shutting down".to_owned(),
                },
            });
            if let Some(error) = stopped {
                let refused = RefusedWrite {
                    run_id,
                    kind,
                    error,
                    newest_recorded_number: writer.journal_writer.latest(),
                };
                return AppendedInTurn {
                    stored,
                    refused: Some(refused),
                };
            }
            let appended = writer
                .append_under_lock(EventToWrite {
                    id: SessionEventId::mint(),
                    at: Timestamp::now(),
                    run_id,
                    payload,
                    kind,
                })
                .await;
            match appended {
                Ok(event) => stored.push(event),
                Err(refused) => {
                    if matches!(refused.error, SessionStoreError::Conflict { .. }) {
                        writer.stop_at_conflict(&refused);
                    }
                    return AppendedInTurn {
                        stored,
                        refused: Some(refused),
                    };
                }
            }
        }
        AppendedInTurn {
            stored,
            refused: None,
        }
    }

    /// Ends the turn with the given events owed at its place: they are
    /// tried, in order, until the store takes them, before anything behind
    /// the place is written. With no events, the place counts as landed.
    pub(crate) fn owe(mut self, events: Vec<EmittedWrite>) {
        if let Some(done) = self.done.take() {
            let _ = done.send(TurnEnd::Owed(events));
        }
    }

    /// Ends the turn with whether its write landed.
    fn end(&mut self, landed: bool) {
        if let Some(done) = self.done.take() {
            let _ = done.send(TurnEnd::Written { landed });
        }
    }
}

impl Drop for HeldTurn {
    /// Ends a turn its producer let go of with nothing written.
    fn drop(&mut self) {
        self.end(false);
    }
}

/// The given emitted write as the head of the line.
fn owed_head_write(write: &EmittedWrite) -> HeadWrite {
    HeadWrite::Owed {
        event: Arc::clone(&write.event),
        kind: write.kind,
    }
}

/// Settles the given places as not landed, answers their one-shot writes
/// and turns with the refusal the given function makes, and returns their
/// owed events, in order.
fn refuse_places(
    places: VecDeque<Place>,
    refusal: impl Fn() -> OneShotRefused,
) -> Vec<Arc<EmittedEvent>> {
    let mut unwritten = Vec::new();
    for place in places {
        place.outcome.settle(false);
        if let Some(work) = place.work {
            unwritten.extend(work.refuse(refusal()));
        }
    }
    unwritten
}

fn ids_of(events: &[Arc<EmittedEvent>]) -> Vec<String> {
    events.iter().map(|event| event.id.to_string()).collect()
}
