//! The ordered writer of a session's journal: the one writer that owns the
//! events the session owes its journal and writes them in the order they
//! happened.
//!
//! A producer reserves a place in the session's order when its event
//! happens, and fills the place later with what to write there. The
//! writer's one draining task writes the place at the head of the line,
//! and only then the next, so no write passes an earlier one.
//!
//! A place is filled with one of three kinds of work:
//!
//! - a one-shot write, tried once at its turn and answered: `Accepted`,
//!   `Started`, an attach;
//! - owed events, which have happened and are tried until the store takes
//!   them, in order;
//! - a run's ending: its closing readings, owed at the place, then its
//!   terminal event, owed after every write reserved by the time the last
//!   reading lands.
//!
//! The owed events live in the writer's memory only. Nothing else keeps
//! them, so a process that stops loses the ones that have not landed.

use std::collections::VecDeque;
use std::panic::AssertUnwindSafe;
use std::pin::Pin;
use std::sync::{Arc, Mutex, MutexGuard, OnceLock, PoisonError};
use std::task::{Context, Poll};
use std::time::Duration;

use aura_events::event_types::EventType;
use aura_events::run::{SessionEvent, SessionEventPayload};
use aura_events::{RunId, SessionEventId, SessionId, Timestamp};
use futures::FutureExt;
use tokio::sync::{Notify, oneshot};
use tokio_util::sync::CancellationToken;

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

/// What follows a run's terminal event once it has landed, given the event
/// as stored.
pub(crate) type AfterEndingLands = Box<dyn FnOnce(&Arc<SessionEvent>) + Send>;

/// A refused try of an owed event that the store has refused at least
/// [`FIRST_STALLED_ATTEMPT`] times.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct SessionJournalStalled {
    pub(crate) session_id: SessionId,
    pub(crate) run_id: Option<RunId>,
    pub(crate) event_id: SessionEventId,
    /// The event's `type` on the wire.
    pub(crate) event_type: Option<String>,
    /// The try's number among the event's tries, from 1.
    pub(crate) attempt: u32,
    pub(crate) refusal_class: RefusalClass,
}

/// The kind of a journal store's refusal, without its text.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum RefusalClass {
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
#[derive(Debug)]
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

/// Whether a write in a session's order landed, once that is known.
#[derive(Clone, Default)]
pub(crate) struct WriteOutcome(Arc<OnceLock<bool>>);

impl WriteOutcome {
    fn settle(&self, landed: bool) {
        let _ = self.0.set(landed);
    }

    /// Whether the write landed. A write whose outcome is not known yet
    /// counts as not landed: a place is written only once every place ahead
    /// of it is settled, so a place's condition on an earlier write of the
    /// same session is always known by its turn.
    fn landed(&self) -> bool {
        self.0.get() == Some(&true)
    }
}

/// The one writer of a session's journal that writes the events the
/// session owes it, in the order they happened.
pub(crate) struct OrderedWriter {
    journal_writer: Arc<JournalWriter>,
    broadcasts: WeakBroadcasts,
    line: Mutex<WriteLine>,
    stalled_hook: StalledJournalHook,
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
    /// Whether a draining task is running.
    draining: bool,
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
    /// What to write at the place, `None` for a place not filled yet.
    work: Option<Work>,
}

/// The answer a one-shot write's producer waits on.
type OneShotAnswer = oneshot::Sender<Result<Arc<SessionEvent>, OneShotRefused>>;

/// What a place in a session's order holds to write.
enum Work {
    OneShot {
        event: Box<EventToWrite>,
        answer: OneShotAnswer,
    },
    Owed {
        events: VecDeque<EmittedWrite>,
    },
    /// A run's closing readings, at least one, and its terminal event.
    Ending {
        readings: VecDeque<EmittedWrite>,
        terminal: EmittedWrite,
        after_landing: AfterEndingLands,
    },
    /// A run's terminal event.
    Terminal {
        terminal: EmittedWrite,
        after_landing: AfterEndingLands,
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
    writer: &'writer OrderedWriter,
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
                draining: false,
                stopped: None,
            }),
            stalled_hook,
            sealed: CancellationToken::new(),
            drain_stopped: Notify::new(),
            runtime: tokio::runtime::Handle::current(),
        }
    }

    fn line(&self) -> MutexGuard<'_, WriteLine> {
        self.line.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Reserves the next place in the session's order, written only if the
    /// given earlier write of the same session lands. A writer that has
    /// stopped gives a place that is not in its line, so filling it
    /// answers at once.
    pub(super) fn reserve(self: &Arc<Self>, condition: Option<WriteOutcome>) -> ReservedPlace {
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
    /// land or because the writer stopped, and its work is answered or
    /// dropped here: a one-shot write is refused, and owed events are
    /// logged when the writer stopped.
    fn fill(self: &Arc<Self>, number: u64, work: Work) {
        let mut line = self.line();
        if let Some(place) = line.places.iter_mut().find(|place| place.number == number) {
            place.work = Some(work);
            self.start_draining_if_ready(&mut line);
            return;
        }
        let refusal = match &line.stopped {
            None => OneShotRefused::EarlierWriteDidNotLand,
            Some(WriterStop::Sealed) => OneShotRefused::ShuttingDown,
            Some(WriterStop::Fenced(conflict)) => OneShotRefused::Refused(conflict.clone()),
        };
        drop(line);
        let sealed = matches!(refusal, OneShotRefused::ShuttingDown);
        let fenced = matches!(refusal, OneShotRefused::Refused(_));
        let unwritten = work.refuse(refusal);
        if sealed {
            self.log_lost(&unwritten);
        } else if fenced {
            self.log_fenced(&unwritten);
        }
    }

    /// Lets the given unfilled place go.
    fn let_go(self: &Arc<Self>, number: u64) {
        let mut line = self.line();
        line.places.retain(|place| place.number != number);
        self.start_draining_if_ready(&mut line);
    }

    /// Starts the draining task when the head of the line can be written,
    /// or let go, and no draining task is running.
    fn start_draining_if_ready(self: &Arc<Self>, line: &mut WriteLine) {
        let head_is_ready = line.places.front().is_some_and(|head| {
            head.work.is_some()
                || head
                    .condition
                    .as_ref()
                    .is_some_and(|earlier| !earlier.landed())
        });
        if line.draining || line.stopped.is_some() || !head_is_ready {
            return;
        }
        line.draining = true;
        self.runtime.spawn(Arc::clone(self).drain());
    }

    /// Writes the head of the line, and then the next, until the line is
    /// empty, its head is a place not filled yet, or the writer stops.
    ///
    /// A one-shot write is tried once and answered. An owed event is tried
    /// until the store takes it: after a recoverable refusal again after a
    /// wait from [`RETRY_FIRST_WAIT`] doubling to [`RETRY_LONGEST_WAIT`],
    /// and after any other refusal but a conflict again every
    /// [`LASTING_REFUSAL_WAIT`]. Each refused try goes to the session's
    /// refusals, and answers every one-shot write filled behind it with that
    /// refusal. From the event's [`FIRST_STALLED_ATTEMPT`] on, each refused
    /// try is also reported to the stalled hook. A conflict stops the
    /// writer.
    async fn drain(self: Arc<Self>) {
        let mut draining = DrainingTask {
            writer: &self,
            stopped_cleanly: false,
        };
        let mut head_tries = HeadTries::new();
        loop {
            let head = {
                let mut line = self.line();
                let head = if line.stopped.is_some() {
                    None
                } else {
                    line.next_head_write()
                };
                let Some(head) = head else {
                    line.draining = false;
                    draining.stopped_cleanly = true;
                    return;
                };
                head
            };
            match head {
                HeadWrite::OneShot {
                    event,
                    outcome,
                    answer,
                } => self.write_one_shot(event, outcome, answer).await,
                HeadWrite::Owed { event, kind } => {
                    let attempt = head_tries.begin(event.id);
                    match self.try_owed(&event, kind).await {
                        Ok(stored) => {
                            head_tries.note_landed(&self.journal_writer.session_id, &event, kind);
                            self.note_owed_landed(&stored);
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

    /// Tries the given one-shot write once, answers it, and settles its
    /// outcome. A conflict stops the writer.
    async fn write_one_shot(
        &self,
        event: Box<EventToWrite>,
        outcome: WriteOutcome,
        answer: OneShotAnswer,
    ) {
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
        let run_id = event.run_id;
        let kind = event.kind;
        let _lock = self.journal_writer.append_lock.lock().await;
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

    /// Takes the landed event off the head of the line, and runs what
    /// follows a run's terminal event once it has landed.
    fn note_owed_landed(&self, stored: &Arc<SessionEvent>) {
        let after_landing = self.line().take_landed_head_event();
        let Some(after_landing) = after_landing else {
            return;
        };
        let ran = std::panic::catch_unwind(AssertUnwindSafe(|| after_landing(stored)));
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
        let one_shots_behind = self.line().take_one_shots_behind_head();
        for (answer, outcome) in one_shots_behind {
            outcome.settle(false);
            let _ = answer.send(Err(OneShotRefused::BehindRefusedWrite(refused.clone())));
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
    /// writers detected): every one-shot write in the line is answered with
    /// it, and the owed events are dropped unwritten and logged.
    fn stop_at_conflict(&self, conflict: &RefusedWrite) {
        let places = {
            let mut line = self.line();
            line.stopped = Some(WriterStop::Fenced(conflict.clone()));
            std::mem::take(&mut line.places)
        };
        let unwritten = refuse_places(places, || {
            OneShotRefused::BehindRefusedWrite(conflict.clone())
        });
        self.log_fenced(&unwritten);
    }

    /// Seals the writer: no try starts after this, a retry's wait is cut
    /// short, and a try under way finishes. Once the draining task has
    /// stopped, every one-shot write still in the line is answered as
    /// shutting down, and the owed events that did not land are logged and
    /// returned, in order. They are lost. A place filled after the seal is
    /// answered the same way, and its owed events logged.
    pub(super) async fn seal(&self) -> Vec<Arc<EmittedEvent>> {
        {
            let mut line = self.line();
            if line.stopped.is_none() {
                line.stopped = Some(WriterStop::Sealed);
            }
        }
        self.sealed.cancel();
        loop {
            let drain_stopped = self.drain_stopped.notified();
            tokio::pin!(drain_stopped);
            drain_stopped.as_mut().enable();
            if !self.line().draining {
                break;
            }
            drain_stopped.await;
        }
        let places = std::mem::take(&mut self.line().places);
        let unwritten = refuse_places(places, || OneShotRefused::ShuttingDown);
        self.log_lost(&unwritten);
        unwritten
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
    /// The write the draining task tries next. Every place at the head
    /// whose earlier write did not land is let go first, and an owed place
    /// with no events left is settled as landed. `None` when the line is
    /// empty or its head is not filled yet.
    fn next_head_write(&mut self) -> Option<HeadWrite> {
        loop {
            let head = self.places.front_mut()?;
            if head
                .condition
                .as_ref()
                .is_some_and(|earlier| !earlier.landed())
            {
                let place = self.places.pop_front().expect("the head was just read");
                place.outcome.settle(false);
                if let Some(work) = place.work {
                    work.refuse(OneShotRefused::EarlierWriteDidNotLand);
                }
                continue;
            }
            let owed_head = match head.work.as_ref()? {
                Work::OneShot { .. } => None,
                Work::Owed { events } => events.front().map(owed_head_write),
                Work::Ending { readings, .. } => readings.front().map(owed_head_write),
                Work::Terminal { terminal, .. } => Some(owed_head_write(terminal)),
            };
            if owed_head.is_some() {
                return owed_head;
            }
            let place = self.places.pop_front().expect("the head was just read");
            if let Some(Work::OneShot { event, answer }) = place.work {
                return Some(HeadWrite::OneShot {
                    event,
                    outcome: place.outcome,
                    answer,
                });
            }
            place.outcome.settle(true);
        }
    }

    /// Takes the event that landed off the head of the line, and the place
    /// once nothing is left of it. The last of a run's closing readings puts
    /// its terminal event at the back of the line. Returns what follows a
    /// landed terminal event.
    fn take_landed_head_event(&mut self) -> Option<AfterEndingLands> {
        let head = self
            .places
            .front_mut()
            .expect("the landed event's place is at the head");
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
            Some(Work::OneShot { .. }) | None => unreachable!("an owed event's place holds it"),
        };
        if left > 0 {
            return None;
        }
        let place = self.places.pop_front().expect("the head was just read");
        place.outcome.settle(true);
        match place.work {
            Some(Work::Ending {
                terminal,
                after_landing,
                ..
            }) => {
                let number = self.next_number;
                self.next_number += 1;
                self.places.push_back(Place {
                    number,
                    condition: None,
                    outcome: WriteOutcome::default(),
                    work: Some(Work::Terminal {
                        terminal,
                        after_landing,
                    }),
                });
                None
            }
            Some(Work::Terminal { after_landing, .. }) => Some(after_landing),
            Some(Work::Owed { .. } | Work::OneShot { .. }) | None => None,
        }
    }

    /// Takes every one-shot write filled behind the head of the line out
    /// of it, with its answer and outcome.
    fn take_one_shots_behind_head(&mut self) -> Vec<(OneShotAnswer, WriteOutcome)> {
        let mut taken = Vec::new();
        let mut index = 1;
        while index < self.places.len() {
            if !matches!(self.places[index].work, Some(Work::OneShot { .. })) {
                index += 1;
                continue;
            }
            let place = self.places.remove(index).expect("the index is in the line");
            if let Some(Work::OneShot { answer, .. }) = place.work {
                taken.push((answer, place.outcome));
            }
        }
        taken
    }
}

impl Work {
    /// Answers a one-shot write with the given refusal, and returns the
    /// owed events that will not be written, in order.
    fn refuse(self, refusal: OneShotRefused) -> Vec<Arc<EmittedEvent>> {
        let event_of = |write: EmittedWrite| write.event;
        match self {
            Self::OneShot { answer, .. } => {
                // A producer that stopped waiting needs no answer.
                let _ = answer.send(Err(refusal));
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
        mut self,
        readings: Vec<EmittedWrite>,
        terminal: EmittedWrite,
        after_landing: AfterEndingLands,
    ) {
        self.fill(if readings.is_empty() {
            Work::Terminal {
                terminal,
                after_landing,
            }
        } else {
            Work::Ending {
                readings: readings.into(),
                terminal,
                after_landing,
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

/// The given emitted write as the head of the line.
fn owed_head_write(write: &EmittedWrite) -> HeadWrite {
    HeadWrite::Owed {
        event: Arc::clone(&write.event),
        kind: write.kind,
    }
}

/// Settles the given places as not landed, answers their one-shot writes
/// with the refusal the given function makes, and returns their owed
/// events, in order.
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
