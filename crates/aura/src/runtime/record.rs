//! What the runtime holds in memory for each session and each run. Nothing
//! here is serialized; what crosses to a caller is a snapshot of
//! [`RunFacts`] or an [`AgentState`](super::AgentState). A run's record holds
//! its facts as the runtime's journal projection last set them, and nothing
//! else writes them.

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock, PoisonError, Weak};

use aura_events::run::{CancelCause, LifecycleEvent, Liveness, ObserverId, SessionEventPayload};
use aura_events::{RunId, SequenceNumber, SessionId, TokenCount, TokenUsage};
use tokio::sync::watch;
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;

use crate::conversation::RunSession;
use crate::journal::{EmittedEvent, PlaceLabel, SessionJournal, SessionRefusals, WriteOutcome};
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
        }
    }

    pub(super) fn lock(&self) -> MutexGuard<'_, SessionState> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Whether the session holds nothing but writes its journal's ordered
    /// writer may still owe: no live run, no queued run, no retained run and
    /// no observers.
    pub(super) fn holds_nothing_but_owed_writes(&self) -> bool {
        let state = self.lock();
        state.live.is_none()
            && state.admitted_to_queue.is_empty()
            && state.queued_starts.is_empty()
            && state.retained == 0
            && state.observers.is_empty()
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
    /// The journal of the session the run was admitted on.
    journal: Arc<SessionJournal>,
    /// Whether the place of the run's `Accepted` in the session's order of
    /// writes lands, once that is known.
    accepted_place: WriteOutcome,
    /// How the run's `Accepted` came out, once that is decided.
    accepted_outcome: SingleAssignment<AcceptedOutcome>,
    /// Whether the attach of the start that started the run lands, once
    /// that is known, for a run started together with an observer.
    attach_of_start: OnceLock<WriteOutcome>,
    /// Whether the run's ending was handed to the session's ordered writer.
    ending_submitted: AtomicBool,
    /// Whether the run's terminal event landed, once that is known.
    ending_outcome: watch::Sender<Option<bool>>,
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
    /// The journal store's refusal that stopped the run.
    refusal_that_stopped_run: SingleAssignment<RefusalThatStoppedRun>,
    /// The journal store's refusal, which no later try can pass, of an event
    /// of the run's ending.
    refusal_of_ending: SingleAssignment<RefusalOfEnding>,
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

/// How a run's `Accepted` came out.
#[derive(Debug)]
pub(crate) enum AcceptedOutcome {
    /// The journal store took the run's `Accepted`.
    Landed,
    /// The journal store's refusal of the run's `Accepted`, or the refusal
    /// that ended this process's ownership of the session.
    Refused(SessionStoreError),
    /// The journal store's refusal of an owed event the run's `Accepted`
    /// waited behind.
    BehindRefusedWrite(SessionStoreError),
    /// The session's claim refused the run. The id is the claim's oldest
    /// holder.
    RefusedByClaim(ObserverId),
    /// The process is shutting down.
    ShuttingDown,
    /// The run ended before its `Accepted` was written, with no refusal
    /// from the journal store.
    RunEndedBeforeAccepted,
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
    /// The record of the given run, admitted on the given session, whose
    /// journal is the given one, with the given liveness policy. Its first
    /// stop is owed to that journal behind the run's `Accepted`, at a place
    /// written only if the given place of the `Accepted` lands. It holds no facts until the journal's
    /// projection applies the run's `Accepted`. It keeps the refusals of
    /// the session's journal from now, which it hands out on request (see
    /// [`journal_refusals_from_now`](Self::journal_refusals_from_now)).
    pub(super) fn new(
        id: RunId,
        session: RunSession,
        liveness: Liveness,
        journal: Arc<SessionJournal>,
        accepted_place: WriteOutcome,
        runtime: Weak<Shared>,
    ) -> Self {
        let journal_refusals = journal.refusals();
        Self {
            id,
            session,
            liveness,
            cancel: CancellationToken::new(),
            stops: Mutex::new(Stops::default()),
            journal,
            accepted_place,
            accepted_outcome: SingleAssignment::new(),
            attach_of_start: OnceLock::new(),
            ending_submitted: AtomicBool::new(false),
            ending_outcome: watch::Sender::new(None),
            runtime,
            counters: OnceLock::new(),
            usage_so_far: OnceLock::new(),
            facts: watch::Sender::new(None),
            accepted_recorded: watch::Sender::new(false),
            task: Mutex::new(None),
            ending: watch::Sender::new(Ending::Unclaimed),
            emitted_ending: SingleAssignment::new(),
            refusal_that_stopped_run: SingleAssignment::new(),
            refusal_of_ending: SingleAssignment::new(),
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

    /// Decides how the run's `Accepted` came out, and wakes whoever waits
    /// for it. The first decision stands.
    pub(super) fn decide_accepted_outcome(&self, outcome: AcceptedOutcome) {
        let _ = self.accepted_outcome.assign(outcome);
    }

    /// How the run's `Accepted` came out, or `None` while that is not
    /// decided.
    pub(super) fn accepted_outcome(&self) -> Option<Arc<AcceptedOutcome>> {
        self.accepted_outcome.get()
    }

    /// Waits until it is decided how the run's `Accepted` came out, and
    /// returns that. A run settles only once it is decided (see
    /// [`settle`](Self::settle)).
    pub(super) async fn accepted_outcome_decided(&self) -> Arc<AcceptedOutcome> {
        let mut decided = self.accepted_outcome.watch();
        // The record owns the sender, so the wait cannot fail while it runs.
        let _ = decided.wait_for(Option::is_some).await;
        self.accepted_outcome()
            .expect("the wait ends once the outcome is decided")
    }

    /// Waits until it is decided how the run's `Accepted` came out, and
    /// returns whether the journal store took it.
    pub(super) async fn is_accepted(&self) -> bool {
        matches!(
            *self.accepted_outcome_decided().await,
            AcceptedOutcome::Landed
        )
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
    /// first stop is journaled. The first stop's `StopRequested` is owed to
    /// the session's ordered writer while the run can still be stopped, at a
    /// place written only if the run's `Accepted` lands, so it goes on the
    /// stream after the `Accepted` and before the run's ending. A journal
    /// fenced (two writers detected) takes nothing more, so it is owed
    /// nothing. A queued run with no task is given the task that writes its
    /// ending (see `Shared::end_queued_run`). A later stop stops the run
    /// too, and changes nothing else.
    pub(super) fn stop(self: &Arc<Self>, cause: CancelCause, reason: Option<String>) -> bool {
        let first_stop = {
            let mut stops = self.stops();
            if stops.closed {
                return false;
            }
            let first_stop = stops.stopped_with.is_none();
            if first_stop {
                stops.stopped_with = Some((cause, reason.clone()));
                if !self.journal.is_fenced() {
                    let stop_requested = self.journal.emit(
                        Some(self.id),
                        SessionEventPayload::Lifecycle(LifecycleEvent::StopRequested {
                            cause,
                            reason,
                        }),
                    );
                    self.journal
                        .reserve_place_if_landed_for(
                            &self.accepted_place,
                            PlaceLabel::StopRequested,
                            false,
                        )
                        .fill_owed(vec![stop_requested]);
                }
            }
            self.cancel.cancel();
            first_stop
        };
        if first_stop && let Some(shared) = self.runtime.upgrade() {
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

    /// Marks the run's ending done: nothing more will be written for it. A
    /// run whose `Accepted` outcome was never decided ended before its
    /// `Accepted` was written, and that is decided here first.
    pub(super) fn settle(&self) {
        self.decide_accepted_outcome(AcceptedOutcome::RunEndedBeforeAccepted);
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

    /// Marks the run's ending as handed to the session's ordered writer,
    /// and returns whether this call did. Only the first call does.
    pub(super) fn mark_ending_submitted(&self) -> bool {
        !self.ending_submitted.swap(true, Ordering::AcqRel)
    }

    /// Whether the run's ending was handed to the session's ordered writer.
    pub(super) fn is_ending_submitted(&self) -> bool {
        self.ending_submitted.load(Ordering::Acquire)
    }

    /// Notes whether the run's terminal event landed, and wakes whoever
    /// waits for it. The first note stands.
    pub(super) fn note_ending_outcome(&self, landed: bool) {
        self.ending_outcome.send_if_modified(|outcome| {
            if outcome.is_some() {
                return false;
            }
            *outcome = Some(landed);
            true
        });
    }

    /// Waits until it is known whether the run's terminal event landed, and
    /// returns whether it did.
    pub(super) async fn ending_landed(&self) -> bool {
        let mut outcome = self.ending_outcome.subscribe();
        // The record owns the sender, so the wait cannot fail while it runs.
        let known = outcome.wait_for(Option::is_some).await;
        known.is_ok_and(|outcome| *outcome == Some(true))
    }

    /// Whether the place of the run's `Accepted` in the session's order of
    /// writes lands, once that is known.
    pub(super) fn accepted_place(&self) -> &WriteOutcome {
        &self.accepted_place
    }

    /// Keeps the given outcome of the attach of the start that started the
    /// run. Set once.
    pub(super) fn set_attach_of_start(&self, outcome: WriteOutcome) {
        let _ = self.attach_of_start.set(outcome);
    }

    /// Whether the attach of the start that started the run did not land.
    /// `false` for a run started with no observer, and while it is not
    /// known.
    pub(super) fn attach_of_start_failed(&self) -> bool {
        self.attach_of_start
            .get()
            .is_some_and(|outcome| outcome.is_settled() && !outcome.landed())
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
