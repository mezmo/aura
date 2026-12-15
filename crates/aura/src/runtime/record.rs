//! What the runtime holds in memory for each session and each run. Nothing
//! here is serialized; what crosses to a caller is a snapshot of
//! [`RunFacts`] or an [`AgentState`](super::AgentState). A run's record holds
//! its facts as the runtime's journal projection last set them, and nothing
//! else writes them.

use std::collections::{BTreeSet, HashMap};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock, PoisonError, Weak};

use aura_events::run::{CancelCause, LifecycleEvent, Liveness, ObserverId, SessionEventPayload};
use aura_events::{RunId, SequenceNumber, SessionId, TokenCount, TokenUsage};
use tokio::sync::{Notify, watch};
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;

use crate::conversation::RunSession;
use crate::journal::{EmittedEvent, JournalEventKind, SessionJournal, SessionRefusals};
use crate::run_context::{Attendance, RunContext};
use crate::session_store::{RunFacts, RunStatus, SessionStoreError};
use crate::streaming_request_hook::UsageState;

use super::Shared;
use super::observe::ObserverSet;
use super::queue::RunQueue;
use super::recorder::Chore;
use super::task::QueuedStart;

/// One session the runtime holds.
pub(crate) struct SessionRecord {
    pub(super) id: SessionId,
    pub(super) journal: Arc<SessionJournal>,
    state: Mutex<SessionState>,
    /// The session's observer attaches and detaches, and its runs' stops,
    /// still being written to its stream.
    session_writes: Arc<SessionWrites>,
}

/// Runs' `Accepted` events, observer attaches and detaches, and runs'
/// `StopRequested` events, under way on a session, not yet on its stream.
#[derive(Default)]
pub(super) struct SessionWrites {
    queue: Mutex<WriteQueue>,
    /// Signals that one of them is no longer being written.
    ended: Notify,
}

/// The numbers given to a session's writes, and the ones still
/// unfinished.
#[derive(Default)]
struct WriteQueue {
    /// The number the next write is given.
    next: u64,
    unfinished: BTreeSet<u64>,
}

impl SessionWrites {
    fn queue(&self) -> MutexGuard<'_, WriteQueue> {
        self.queue.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Counts one more write as under way, and returns it numbered after
    /// every write counted before it.
    fn begin(self: &Arc<Self>) -> SessionWrite {
        let mut queue = self.queue();
        let number = queue.next;
        queue.next += 1;
        queue.unfinished.insert(number);
        drop(queue);
        SessionWrite {
            writes: Arc::clone(self),
            number,
            finished: false,
        }
    }

    /// How many writes are counted and not yet finished.
    #[cfg(test)]
    pub(super) fn under_way(&self) -> usize {
        self.queue().unfinished.len()
    }
}

/// One run's `Accepted`, attach, detach or stop counted among a session's
/// writes.
pub(super) struct SessionWrite {
    writes: Arc<SessionWrites>,
    /// The write's place in the session's order.
    number: u64,
    finished: bool,
}

impl SessionWrite {
    /// Waits until every write counted before this one is finished, so the
    /// session's `Accepted` events, attaches, detaches and stops reach its
    /// stream in the order they were counted.
    pub(super) async fn turn(&self) {
        loop {
            let notified = self.writes.ended.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            if self.writes.queue().unfinished.first() == Some(&self.number) {
                return;
            }
            notified.await;
        }
    }

    /// Ends this write, written or not. It leaves the queue at once, so a
    /// write that gave up keeps nothing for later writes to wait on.
    pub(super) fn finish(&mut self) {
        if !self.finished {
            self.finished = true;
            self.writes.queue().unfinished.remove(&self.number);
            self.writes.ended.notify_waiters();
        }
    }
}

impl Drop for SessionWrite {
    fn drop(&mut self) {
        self.finish();
    }
}

/// A session's mutable state, behind one lock.
pub(crate) struct SessionState {
    /// The run executing on the session.
    pub(super) live: Option<Arc<RunRecord>>,
    /// The id and final status of the session's most recent ended run.
    pub(super) last_run: Option<(RunId, RunStatus)>,
    /// Ended runs of the session still within the retention window.
    pub(super) retained: usize,
    /// The observers attached to the session.
    pub(super) observers: ObserverSet,
    /// The session's line of runs, as its journal folds to it.
    pub(crate) queue: RunQueue,
    /// Runs admitted to queue on the session that have not yet taken their
    /// place in its line.
    pub(super) admitted_to_queue: Vec<Arc<RunRecord>>,
    /// Queued runs with no task, by id.
    pub(super) queued_starts: HashMap<RunId, QueuedStart>,
}

impl SessionState {
    /// A run the session holds that a start refused on a busy session
    /// names: the live run, or else the oldest run admitted to queue, or
    /// else the run holding the session in its journaled line, or else the
    /// oldest queued run.
    pub(super) fn run_making_it_busy(&self) -> Option<RunId> {
        self.live
            .as_ref()
            .map(|live| live.id)
            .or_else(|| self.admitted_to_queue.first().map(|run| run.id))
            .or_else(|| self.queue.holder().map(|holder| holder.run_id))
            .or_else(|| self.queue.queued().next().map(|queued| queued.run.run_id))
    }
}

impl SessionRecord {
    pub(super) fn new(id: SessionId, journal: SessionJournal) -> Self {
        Self {
            id,
            journal: Arc::new(journal),
            state: Mutex::new(SessionState {
                live: None,
                last_run: None,
                retained: 0,
                observers: ObserverSet::default(),
                queue: RunQueue::default(),
                admitted_to_queue: Vec::new(),
                queued_starts: HashMap::new(),
            }),
            session_writes: Arc::default(),
        }
    }

    pub(super) fn lock(&self) -> MutexGuard<'_, SessionState> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Whether the session holds nothing: no live run, no queued run, no
    /// retained run, no observers, and no attach, detach or stop still being
    /// written.
    pub(super) fn is_idle(&self) -> bool {
        let state = self.lock();
        state.live.is_none()
            && state.admitted_to_queue.is_empty()
            && state.queued_starts.is_empty()
            && state.retained == 0
            && state.observers.is_empty()
            && self.session_writes.queue().unfinished.is_empty()
    }

    /// Counts one more write as under way, and returns it numbered after
    /// every write counted before it. Called with the session's state
    /// locked, alongside the change it records.
    pub(super) fn begin_session_write(&self) -> SessionWrite {
        self.session_writes.begin()
    }

    /// The session's count of writes under way, which a run on the session
    /// adds its stop to.
    pub(super) fn session_writes(&self) -> &Arc<SessionWrites> {
        &self.session_writes
    }

    /// Waits until every attach, detach and stop counted before the wait
    /// began is finished. Writes counted later are not waited for. An attach
    /// or detach counts its write before it checks whether a run is still
    /// going, and a stop counts its write while the run can still be
    /// stopped. So a write counted later never has the id of a run that is
    /// already past stopping.
    pub(super) async fn session_writes_done(&self) {
        let until = self.session_writes.queue().next;
        loop {
            let notified = self.session_writes.ended.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            let done = self
                .session_writes
                .queue()
                .unfinished
                .range(..until)
                .next()
                .is_none();
            if done {
                return;
            }
            notified.await;
        }
    }
}

/// One run the runtime holds.
pub(crate) struct RunRecord {
    pub(super) id: RunId,
    /// The session the run was admitted on.
    session: RunSession,
    /// The liveness policy the run was started with.
    liveness: Liveness,
    /// The token that stops the run.
    pub(super) cancel: CancellationToken,
    stops: Mutex<Stops>,
    /// The count of writes under way on the run's session.
    session_writes: Arc<SessionWrites>,
    /// The runtime that holds the run.
    runtime: Weak<Shared>,
    /// The run's usage counters, as its agent keeps them.
    counters: OnceLock<UsageState>,
    /// The run's usage so far, summed over every model turn.
    usage_so_far: OnceLock<UsageState>,
    facts: watch::Sender<Option<RunFacts>>,
    /// Whether the journal store took the run's `Accepted`.
    accepted_recorded: watch::Sender<bool>,
    task: Mutex<Option<JoinHandle<()>>>,
    ending: watch::Sender<Ending>,
    /// The run's ending as the run decided it.
    emitted_ending: SingleAssignment<EmittedEnding>,
    /// How many events of the run's emitted ending the journal has taken or
    /// given up, from the first.
    ending_events_written: AtomicUsize,
    /// The journal store's refusal that stopped the run.
    refusal_that_stopped_run: SingleAssignment<RefusalThatStoppedRun>,
    /// The journal store's refusal, which no later try can pass, of an event
    /// of the run's ending.
    refusal_of_ending: SingleAssignment<RefusalOfEnding>,
    /// The oldest holder of the session's claim that refused the run's
    /// `Accepted`.
    claimant_that_refused_run: OnceLock<ObserverId>,
    /// The refused tries of the journal the run was admitted on.
    journal_refusals: SessionRefusals,
    /// The run's context.
    context: Mutex<Option<Arc<RunContext>>>,
    /// How many of the run's stream items have shown activity.
    activity: watch::Sender<u64>,
    /// Whether the run has left its session's runs.
    released: AtomicBool,
    /// Whether the run's completion has begun.
    completed: AtomicBool,
}

/// A value assigned at most once, which watchers see once it is.
pub(crate) struct SingleAssignment<T>(watch::Sender<Option<Arc<T>>>);

impl<T> SingleAssignment<T> {
    fn new() -> Self {
        Self(watch::Sender::new(None))
    }

    /// Assigns the given value and wakes whoever watches, unless a value
    /// was assigned before. The first value stands, and a later one is
    /// handed back refused.
    pub(crate) fn assign(&self, value: T) -> Result<(), T> {
        let mut refused = None;
        let mut value = Some(value);
        self.0.send_if_modified(|assigned| {
            if assigned.is_some() {
                refused = value.take();
                return false;
            }
            *assigned = value.take().map(Arc::new);
            true
        });
        refused.map_or(Ok(()), Err)
    }

    /// The assigned value, or `None` before one is.
    pub(crate) fn get(&self) -> Option<Arc<T>> {
        self.0.borrow().as_ref().map(Arc::clone)
    }

    /// A receiver that sees the assignment.
    pub(crate) fn watch(&self) -> watch::Receiver<Option<Arc<T>>> {
        self.0.subscribe()
    }
}

/// A run's ending as the run decided it.
pub(crate) struct EmittedEnding {
    /// The closing readings, then the terminal event.
    pub(crate) events: Vec<Arc<EmittedEvent>>,
    /// The newest number the session's journal had given.
    pub(crate) newest_recorded_number: Option<SequenceNumber>,
}

/// The journal store's refusal that stopped a run.
pub(crate) struct RefusalThatStoppedRun {
    pub(crate) refusal: SessionStoreError,
    /// The newest number the session's journal had given.
    pub(crate) newest_recorded_number: Option<SequenceNumber>,
    /// What the refused write was.
    pub(crate) kind: JournalEventKind,
}

/// The journal store's refusal, which no later try can pass, of an event of
/// a run's ending.
pub(crate) struct RefusalOfEnding {
    pub(crate) refusal: SessionStoreError,
    /// The newest number the session's journal had given.
    pub(crate) newest_recorded_number: Option<SequenceNumber>,
}

/// Follows one run's activity.
pub struct RunActivity(watch::Receiver<u64>);

impl RunActivity {
    /// Resolves once the run has shown activity since the last wait, or, on
    /// the first wait, since the run began. Activity that comes while nothing
    /// waits is reported once, by the next wait. Never resolves once the
    /// runtime has let go of the run.
    pub async fn next(&mut self) {
        if self.0.changed().await.is_err() {
            std::future::pending::<()>().await;
        }
    }
}

/// Whether a run was accepted on its session.
#[derive(Debug)]
pub(super) enum Acceptance {
    /// The run was accepted.
    Accepted,
    /// The run was never accepted.
    Never,
}

/// The `StopRequested` of a run's first stop, counted among its session's
/// writes and not yet on its stream.
pub(super) struct StopRequestedWrite {
    record: Arc<RunRecord>,
    write: SessionWrite,
    cause: CancelCause,
    reason: Option<String>,
}

impl StopRequestedWrite {
    /// Emits the run's `StopRequested` once the run is accepted, and writes
    /// it to the session's journal, once every write counted before this
    /// one is finished, until the journal store takes it (see
    /// [`SessionJournal::append_until_recorded`]). A run never accepted gets
    /// no `StopRequested`: its counted write is finished, and the session is
    /// let go if it then holds nothing, since a run never accepted can be
    /// let go before this stop is done.
    pub(super) async fn journal(self, shared: &Shared) {
        let Acceptance::Accepted = self.record.wait_for_acceptance().await else {
            let session_id = self.record.session().id();
            drop(self);
            shared.let_go_if_idle(&session_id);
            return;
        };
        // The run's ending waits for this write, so its session is still
        // held while the run is live.
        let session_id = self.record.session().id();
        let journal = shared
            .lock_sessions()
            .get(&session_id)
            .map(|session| Arc::clone(&session.journal));
        let Some(journal) = journal else {
            return;
        };
        let stop_requested = LifecycleEvent::StopRequested {
            cause: self.cause,
            reason: self.reason.clone(),
        };
        let emitted = journal.emit(
            Some(self.record.id),
            SessionEventPayload::Lifecycle(stop_requested),
        );
        self.write.turn().await;
        // A journal fenced (two writers detected) takes nothing more, since
        // this process no longer owns the session, so nothing is tried.
        if journal.is_fenced() {
            return;
        }
        // A write given up is logged by the journal.
        let _ = journal.append_until_recorded(emitted).await;
    }
}

/// Whether and why a run was stopped.
#[derive(Default)]
struct Stops {
    /// The cause and reason the run was stopped with.
    stopped_with: Option<(CancelCause, Option<String>)>,
    /// Whether the run can no longer be stopped.
    closed: bool,
}

/// The result of [`RunRecord::abandon`].
pub(crate) enum Abandon {
    /// The run's ending is already someone else's to write, or written.
    Taken,
    /// The caller writes the run's ending. Holds the run's task, already
    /// aborted.
    Abandoned(Option<JoinHandle<()>>),
}

/// Who writes a run's ending, and whether it is done.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Ending {
    /// No one has claimed it.
    Unclaimed,
    /// The run's task writes it.
    Task,
    /// A drain aborted the run's task and writes it.
    Drain,
    /// Nothing more will be written.
    Settled,
}

impl RunRecord {
    /// The record of the given run, admitted on the given session with the
    /// given liveness policy. Its stop is counted among the given writes
    /// under way on the session, and written by the given runtime's
    /// recorder. It holds no facts until the journal's projection applies
    /// the run's `Accepted`. It keeps the given refusals of the session's
    /// journal, which it hands out from now on request (see
    /// [`journal_refusals_from_now`](Self::journal_refusals_from_now)).
    pub(super) fn new(
        id: RunId,
        session: RunSession,
        liveness: Liveness,
        session_writes: Arc<SessionWrites>,
        runtime: Weak<Shared>,
        journal_refusals: SessionRefusals,
    ) -> Self {
        Self {
            id,
            session,
            liveness,
            cancel: CancellationToken::new(),
            stops: Mutex::new(Stops::default()),
            session_writes,
            runtime,
            counters: OnceLock::new(),
            usage_so_far: OnceLock::new(),
            facts: watch::Sender::new(None),
            accepted_recorded: watch::Sender::new(false),
            task: Mutex::new(None),
            ending: watch::Sender::new(Ending::Unclaimed),
            emitted_ending: SingleAssignment::new(),
            ending_events_written: AtomicUsize::new(0),
            refusal_that_stopped_run: SingleAssignment::new(),
            refusal_of_ending: SingleAssignment::new(),
            claimant_that_refused_run: OnceLock::new(),
            journal_refusals,
            context: Mutex::new(None),
            activity: watch::Sender::new(0),
            released: AtomicBool::new(false),
            completed: AtomicBool::new(false),
        }
    }

    /// Marks the run's completion as begun, and returns whether this call
    /// did. Only the first call does.
    pub(super) fn mark_completed(&self) -> bool {
        !self.completed.swap(true, Ordering::AcqRel)
    }

    /// Marks the run as having left its session's runs, and returns whether
    /// this call did. Only the first call does.
    pub(super) fn mark_released(&self) -> bool {
        !self.released.swap(true, Ordering::AcqRel)
    }

    /// Whether the run has left its session's runs.
    pub(super) fn is_released(&self) -> bool {
        self.released.load(Ordering::Acquire)
    }

    /// A follower of the refused tries of the journal the run was admitted
    /// on, from now. It ends with that journal.
    pub(super) fn journal_refusals_from_now(&self) -> SessionRefusals {
        self.journal_refusals.follower_from_now()
    }

    /// Records that the run showed activity.
    pub(super) fn note_activity(&self) {
        self.activity
            .send_modify(|count| *count = count.wrapping_add(1));
    }

    pub(super) fn activity(&self) -> RunActivity {
        let mut activity = self.activity.subscribe();
        if *activity.borrow() > 0 {
            activity.mark_changed();
        }
        RunActivity(activity)
    }

    fn context_slot(&self) -> MutexGuard<'_, Option<Arc<RunContext>>> {
        self.context.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Stores the run's context, writing `attendance` onto it first.
    pub(super) fn bind_context(&self, context: Arc<RunContext>, attendance: Attendance) {
        context.attend(attendance);
        *self.context_slot() = Some(context);
    }

    pub(super) fn unbind_context(&self) {
        *self.context_slot() = None;
    }

    /// The run's context, while the run streams.
    #[cfg(test)]
    pub(super) fn context(&self) -> Option<Arc<RunContext>> {
        self.context_slot().clone()
    }

    /// Writes `attendance` onto the run's context, when one is bound.
    pub(super) fn mirror(&self, attendance: Attendance) {
        if let Some(context) = &*self.context_slot() {
            context.attend(attendance);
        }
    }

    /// The session the run was admitted on.
    pub(super) fn session(&self) -> &RunSession {
        &self.session
    }

    pub(super) fn liveness(&self) -> Liveness {
        self.liveness
    }

    /// The run's facts, or `None` before its `Accepted` is applied.
    pub(super) fn facts(&self) -> Option<RunFacts> {
        self.facts.borrow().clone()
    }

    /// Sets the run's facts to the given ones and wakes whoever watches
    /// them. Only the journal's projection calls this, with the fold of the
    /// run's events. Facts come only from a journaled `Accepted`, so the
    /// run's `Accepted` is noted as recorded too (see
    /// [`note_accepted_recorded`](Self::note_accepted_recorded)).
    pub(super) fn publish_facts(&self, facts: RunFacts) {
        self.facts.send_replace(Some(facts));
        self.note_accepted_recorded();
    }

    /// Notes that the journal store took the run's `Accepted`, and wakes
    /// whoever waits for the run's acceptance. The journal's own path calls
    /// it, inside the `Accepted`'s append and under the journal's lock, so
    /// no run task is needed: [`publish_facts`](Self::publish_facts) when
    /// the projection gives the run facts, `RunProjection` when it cannot
    /// build facts from the event, and `RuntimeProjection::panicked` when
    /// the projection panicked.
    pub(super) fn note_accepted_recorded(&self) {
        self.accepted_recorded.send_if_modified(|recorded| {
            let newly = !*recorded;
            *recorded = true;
            newly
        });
    }

    /// Whether the journal store took the run's `Accepted`.
    pub(super) fn is_accepted_recorded(&self) -> bool {
        *self.accepted_recorded.borrow()
    }

    /// Waits until the run has facts that pass the given test, or the run
    /// settles, whichever comes first.
    pub(super) async fn wait_for_facts_or_settling(&self, test: impl Fn(&RunFacts) -> bool) {
        let mut facts = self.facts.subscribe();
        tokio::select! {
            // The record owns the sender, so the wait cannot fail while it
            // runs.
            _ = facts.wait_for(|facts| facts.as_ref().is_some_and(&test)) => {}
            () = self.settled() => {}
        }
    }

    /// A receiver that sees every change to the run's facts.
    #[cfg(test)]
    pub(super) fn watch(&self) -> watch::Receiver<Option<RunFacts>> {
        self.facts.subscribe()
    }

    /// Waits until the run is accepted or never will be, and returns which.
    ///
    /// A run is accepted once the journal store has taken its `Accepted`
    /// (see [`note_accepted_recorded`](Self::note_accepted_recorded)),
    /// whether or not the journal's projection then gave it facts. A run
    /// that settles without that was never accepted, and a run accepted by
    /// the time it settles counts as accepted.
    pub(super) async fn wait_for_acceptance(&self) -> Acceptance {
        let mut accepted_recorded = self.accepted_recorded.subscribe();
        tokio::select! {
            // The record owns the sender, so the wait cannot fail while it
            // runs.
            _ = accepted_recorded.wait_for(|recorded| *recorded) => {}
            () = self.settled() => {}
        }
        if self.is_accepted_recorded() {
            Acceptance::Accepted
        } else {
            Acceptance::Never
        }
    }

    /// Keeps the run's two sets of usage counters: the ones its agent writes
    /// as it goes, and the ones the run's usage so far is added up in.
    pub(super) fn track_usage(&self, counters: UsageState, usage_so_far: UsageState) {
        let _ = self.counters.set(counters);
        let _ = self.usage_so_far.set(usage_so_far);
    }

    /// The run's usage counters, as its agent keeps them. `None` until the
    /// agent starts streaming the run.
    pub(super) fn counters(&self) -> Option<&UsageState> {
        self.counters.get()
    }

    /// The counters the run's usage so far is added up in. `None` until the
    /// agent starts streaming the run.
    pub(super) fn usage_so_far(&self) -> Option<&UsageState> {
        self.usage_so_far.get()
    }

    /// Adds one model turn's usage, and its prompt-cache split, to the run's
    /// usage so far, and returns the run's usage so far.
    pub(super) fn add_turn_usage(
        &self,
        turn: &rig::completion::Usage,
        cache: Option<rig::completion::CacheUsage>,
    ) -> TokenUsage {
        let usage_so_far = self.usage_so_far.get_or_init(UsageState::new);
        usage_so_far.accumulate_usage(turn.input_tokens, turn.output_tokens);
        if let Some(cache) = cache {
            usage_so_far.store_cache_usage(
                cache.cache_read_input_tokens,
                cache.cache_creation_input_tokens,
            );
        }
        token_usage(usage_so_far)
    }

    fn stops(&self) -> MutexGuard<'_, Stops> {
        self.stops.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Stops the run for the given cause and reason, and returns whether it
    /// did. Returns `false` once the run's stream has ended, because by then
    /// the run's ending is already decided.
    ///
    /// The run ends with the first stop's cause and reason, and only the
    /// first stop is journaled. The first stop is counted among the
    /// session's writes while the run can still be stopped, so the run's
    /// ending waits for it. The runtime's recorder writes it as the run's
    /// `StopRequested`, and gives a queued run with no task the task that
    /// writes its ending (see `Shared::end_queued_run`). A later stop stops
    /// the run too, and changes nothing else.
    pub(super) fn stop(self: &Arc<Self>, cause: CancelCause, reason: Option<String>) -> bool {
        let first_stop = {
            let mut stops = self.stops();
            if stops.closed {
                return false;
            }
            let first_stop = stops.stopped_with.is_none().then(|| {
                stops.stopped_with = Some((cause, reason.clone()));
                StopRequestedWrite {
                    record: Arc::clone(self),
                    write: self.session_writes.begin(),
                    cause,
                    reason,
                }
            });
            self.cancel.cancel();
            first_stop
        };
        // A stop the recorder will not write, because the runtime or its
        // recorder is gone, is dropped. Dropping it finishes its counted
        // write.
        if let Some(first_stop) = first_stop
            && let Some(shared) = self.runtime.upgrade()
        {
            shared.hand_off(Chore::StopRequested(first_stop));
            shared.hand_off(Chore::EndQueuedRun(Arc::clone(self)));
        }
        true
    }

    /// Stops the run for the given cause and reason, as a first
    /// [`stop`](Self::stop) does, unless the run was stopped already or its
    /// stream has ended, and journals no `StopRequested` for it: this
    /// process no longer owns the run's session, whose journal takes
    /// nothing more (see `Shared::end_ownership`). A queued run with no task
    /// is given the task that ends it, as for any stop.
    pub(super) fn stop_unjournaled(self: &Arc<Self>, cause: CancelCause, reason: Option<String>) {
        {
            let mut stops = self.stops();
            if stops.closed {
                return;
            }
            stops.stopped_with.get_or_insert((cause, reason));
            self.cancel.cancel();
        }
        if let Some(shared) = self.runtime.upgrade() {
            shared.hand_off(Chore::EndQueuedRun(Arc::clone(self)));
        }
    }

    /// Whether a stop would still be taken.
    pub(super) fn stoppable(&self) -> bool {
        !self.stops().closed
    }

    /// Refuses every later stop. A run not stopped by then never journals a
    /// `StopRequested`.
    pub(super) fn close_to_stops(&self) {
        self.stops().closed = true;
    }

    /// The cause and reason the run was stopped with, if it was stopped.
    pub(super) fn stopped(&self) -> Option<(CancelCause, Option<String>)> {
        self.stops().stopped_with.clone()
    }

    fn task(&self) -> MutexGuard<'_, Option<JoinHandle<()>>> {
        self.task.lock().unwrap_or_else(PoisonError::into_inner)
    }

    pub(super) fn hold_task(&self, handle: JoinHandle<()>) {
        *self.task() = Some(handle);
    }

    /// Moves the ending from `Unclaimed` to `claimant`, and returns whether
    /// it did. The move happens under the channel's lock, so two claimants
    /// cannot both succeed.
    #[must_use]
    fn claim_ending(&self, claimant: Ending) -> bool {
        self.ending.send_if_modified(|ending| {
            let claimed = *ending == Ending::Unclaimed;
            if claimed {
                *ending = claimant;
            }
            claimed
        })
    }

    /// Claims the right to write the run's ending for its task. Returns
    /// `false` if a drain abandoned the run first, in which case the drain
    /// writes the ending.
    #[must_use]
    pub(super) fn begin_ending(&self) -> bool {
        self.claim_ending(Ending::Task)
    }

    /// Aborts the run's task and claims the right to write its ending, unless
    /// the task has already begun writing it, an earlier call abandoned the
    /// run, or the ending is done.
    #[must_use]
    pub(super) fn abandon(&self) -> Abandon {
        if !self.claim_ending(Ending::Drain) {
            return Abandon::Taken;
        }
        let handle = self.task().take();
        if let Some(handle) = &handle {
            handle.abort();
        }
        Abandon::Abandoned(handle)
    }

    /// Marks the run's ending done: nothing more will be written for it.
    pub(super) fn settle(&self) {
        self.ending.send_replace(Ending::Settled);
    }

    pub(super) fn is_settled(&self) -> bool {
        *self.ending.borrow() == Ending::Settled
    }

    /// Resolves once the run's ending is settled.
    pub(super) async fn settled(&self) {
        let mut ending = self.ending.subscribe();
        let _ = ending.wait_for(|ending| *ending == Ending::Settled).await;
    }

    /// Sets the run's emitted ending to the given one and wakes whoever
    /// watches it. A run decides its ending once: a second ending is handed
    /// back refused, and the first stands.
    pub(super) fn set_emitted_ending(&self, ending: EmittedEnding) -> Result<(), EmittedEnding> {
        self.emitted_ending.assign(ending)
    }

    /// The run's ending as the run decided it, or `None` before it decides.
    pub(super) fn emitted_ending(&self) -> Option<Arc<EmittedEnding>> {
        self.emitted_ending.get()
    }

    /// A receiver that sees the run's emitted ending once it is decided.
    pub(super) fn watch_emitted_ending(&self) -> watch::Receiver<Option<Arc<EmittedEnding>>> {
        self.emitted_ending.watch()
    }

    /// How many events of the run's emitted ending the journal has taken or
    /// given up, from the first.
    pub(super) fn ending_events_written(&self) -> usize {
        self.ending_events_written.load(Ordering::Acquire)
    }

    /// Counts one more event of the run's emitted ending as taken or given
    /// up by the journal.
    pub(super) fn note_ending_event_written(&self) {
        self.ending_events_written.fetch_add(1, Ordering::AcqRel);
    }

    /// Sets the refusal that stopped the run to the given one and wakes
    /// whoever watches it. A run is stopped by one refusal: a later one is
    /// handed back refused, and the first stands.
    pub(super) fn set_refusal_that_stopped_run(
        &self,
        refusal: RefusalThatStoppedRun,
    ) -> Result<(), RefusalThatStoppedRun> {
        self.refusal_that_stopped_run.assign(refusal)
    }

    /// The journal store's refusal that stopped the run, or `None` while
    /// none has.
    pub(super) fn refusal_that_stopped_run(&self) -> Option<Arc<RefusalThatStoppedRun>> {
        self.refusal_that_stopped_run.get()
    }

    /// Sets the refusal of an event of the run's ending to the given one and
    /// wakes whoever watches it. The first such refusal is the one kept, and
    /// a later one is handed back refused.
    pub(super) fn set_refusal_of_ending(
        &self,
        refusal: RefusalOfEnding,
    ) -> Result<(), RefusalOfEnding> {
        self.refusal_of_ending.assign(refusal)
    }

    /// The journal store's refusal, which no later try can pass, of an
    /// event of the run's ending, or `None` while there is none.
    pub(super) fn refusal_of_ending(&self) -> Option<Arc<RefusalOfEnding>> {
        self.refusal_of_ending.get()
    }

    /// A receiver that sees the refusal of an event of the run's ending once
    /// there is one.
    pub(super) fn watch_refusal_of_ending(&self) -> watch::Receiver<Option<Arc<RefusalOfEnding>>> {
        self.refusal_of_ending.watch()
    }

    /// Keeps the given observer as the oldest holder of the session's claim
    /// that refused the run's `Accepted`. Set once, before the run settles.
    pub(super) fn set_claimant_that_refused_run(&self, claimant: ObserverId) {
        let _ = self.claimant_that_refused_run.set(claimant);
    }

    /// The oldest holder of the session's claim that refused the run's
    /// `Accepted`, or `None` when no claim refused it.
    pub(super) fn claimant_that_refused_run(&self) -> Option<&ObserverId> {
        self.claimant_that_refused_run.get()
    }

    /// A receiver that sees the refusal that stopped the run once there is
    /// one.
    pub(super) fn watch_refusal_that_stopped_run(
        &self,
    ) -> watch::Receiver<Option<Arc<RefusalThatStoppedRun>>> {
        self.refusal_that_stopped_run.watch()
    }

    /// Aborts the run's task, whatever it is doing.
    pub(super) fn abort_task(&self) {
        if let Some(handle) = &*self.task() {
            handle.abort();
        }
    }

    /// The run's usage so far.
    pub(super) fn usage(&self) -> TokenUsage {
        self.usage_so_far.get().map(token_usage).unwrap_or_default()
    }
}

/// The cumulative token totals summed on the given usage counters.
fn token_usage(usage: &UsageState) -> TokenUsage {
    let (prompt, completion, total) = usage.get_final_usage();
    TokenUsage {
        prompt_tokens: TokenCount::new(prompt),
        completion_tokens: TokenCount::new(completion),
        total_tokens: TokenCount::new(total),
    }
}
