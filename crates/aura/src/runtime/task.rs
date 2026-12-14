//! The task that executes one run. It journals the run's `Accepted`, and
//! its `Queued` when it waits behind the session's runs, prepares the agent,
//! streams the run, appends everything the run emits to the session's
//! journal, and hands how the run ended to the session's ordered writer,
//! which owes it to the journal until the store takes it. The journal's
//! projection builds the run's facts from those events. The run lets go of
//! its agent, context and approvals once it has handed its ending over. Its
//! session is freed once the ending lands (see `complete_recorded_run`),
//! except when the journal is fenced (two writers detected) or a drain
//! seals the session's writer: then the session is let go without an
//! ending (see `release_without_recorded_ending`). A queued run has no task
//! while it waits; it gets one when its turn comes or it is stopped.

use std::panic::AssertUnwindSafe;
use std::sync::{Arc, Weak};
use std::time::Duration;

use aura_config::Config;
use aura_events::agent::{AgentEvent, AgentEventPayload};
use aura_events::claim::ClaimTokenHash;
use aura_events::run::{
    CancelCause, CheckpointRef, LifecycleEvent, SessionEvent, SessionEventPayload, SessionEventRef,
};
use aura_events::{EmittingAgent, RunId, TokenCount};
use futures::stream::BoxStream;
use futures::{FutureExt, StreamExt};
use tokio::sync::mpsc;
use tokio::time::Instant;
use tracing::Instrument;

use crate::hitl::DecisionId;
use crate::journal::{
    AppendedInTurn, EmittedWrite, JournalEventKind, OneShotRefused, PlaceLabel, RefusedWrite,
    ReservedPlace, RunEndingHook, SessionJournal,
};
use crate::passthrough_tool::PASSTHROUGH_MARKER;
use crate::provider_agent::{FinalResponseInfo, StreamError, StreamItem, StreamedUserContent};
use crate::session_store::{SessionStoreError, SkillLogKey, decision_id_from_event_text};
use crate::skill_tool::SkillInvocationRecorder;
use crate::streaming::{RunOptions, StreamingAgent, tee_run_events};
use crate::streaming_request_hook::{BilledUsage, UsageState, resolve_billed_usage};

use super::history::{
    QueuedInputPlace, QueuedRunInput, history_from_message, history_from_session_journal,
    message_for_model, queued_run_input, text_for_model,
};
use super::idempotency::IdempotencyKeyReservation;
use super::mcp_servers::{HeadersByMcpServer, RequestedMcpServers, config_with_mcp_servers};
use super::otel::{RunMode, RunSpan};
use super::prepare::{PrepareRequest, PreparedForRun, config_with_instructions};
use super::record::{
    AcceptedOutcome, EmittedEnding, RefusalOfEnding, RefusalThatStoppedRun, RunRecord,
    SessionRecord,
};
use super::{Caller, RunHistory, Shared, StartRun, WhenBusy};

/// How long a stopped run's stream is given to end on its own.
pub(super) const STOP_GRACE: Duration = Duration::from_secs(5);

/// How long a stopped run waits for its MCP calls to be cancelled and its
/// connections closed.
pub(super) const MCP_CLOSE_TIMEOUT: Duration = Duration::from_secs(5);

/// How a run's execution came out, before its terminal event is written.
#[derive(Default)]
struct Outcome {
    /// The agent that ran.
    agent: Option<Arc<dyn StreamingAgent>>,
    /// The agent the run's events are attributed to.
    started: Option<EmittingAgent>,
    /// The error the run's stream failed with.
    error: Option<String>,
    /// The journal append that failed.
    journal_error: Option<SessionStoreError>,
    /// The approvals a parked run is waiting on.
    parked: Option<Vec<DecisionId>>,
    /// Whether the run yielded to a tool its client executes.
    yielded: bool,
    /// The run's final response.
    response: Option<FinalResponseInfo>,
}

impl Outcome {
    fn failed(error: String) -> Self {
        Self {
            error: Some(error),
            ..Self::default()
        }
    }
}

/// Executes the run `record` on `session` and records how it ended.
///
/// [`accept`] journals the run's `Accepted`, and its `Queued` when the run
/// waits behind the session's runs ahead of it. Then the run takes its place
/// ([`take_place`]):
///
/// - A run that holds the session goes on here: [`execute_accepted`]
///   prepares the agent and streams the run.
/// - A queued run's turn may have come already, and then it goes on here
///   from what the journal holds, as [`run_queued`] goes on.
/// - Otherwise a queued run waits with no task. The run ahead of it that
///   ends hands the session on, and the runtime then gives it a task (see
///   [`free`]).
///
/// When the agent was prepared, the ending is written inside the run's span,
/// `start.span`, and recorded on it. Otherwise nothing is recorded there.
/// After the run's span closes, the tracer is flushed.
///
/// A run the session's claim refused at its `Accepted` has nothing to end
/// and nothing to keep: [`drop_run_refused_by_claim`] lets it go at once,
/// and the task ends there.
///
/// If executing the run panics, [`end`] ends it as it ends any other failed
/// run, and frees the session. If ending the run panics before the session
/// is freed, [`fail_after_ending_panicked`] writes the ending the run
/// decided, or a `Failed` one when it decided none, and frees the session,
/// and the run is retired like any other ended run. If it panics after, it
/// only lets go of what the run's execution holds.
pub(super) async fn run(
    shared: Arc<Shared>,
    session: Arc<SessionRecord>,
    record: Arc<RunRecord>,
    config: Config,
    start: StartRun,
    turn_for_accepted: TurnForAccepted,
    preparing: tracing::Span,
) {
    let accepting = accept(
        &shared,
        &session,
        &record,
        &config,
        &start,
        turn_for_accepted,
    )
    .instrument(preparing.clone());
    let accepted = match AssertUnwindSafe(accepting).catch_unwind().await {
        Ok(accepted) => accepted,
        Err(panic) => Err(panicked(&record, &*panic)),
    };
    match accepted {
        Ok(Accepted::Holding) => {
            take_place_holding(&session, &record);
            execute_to_end(shared, session, record, config, start, preparing).await;
        }
        Ok(Accepted::Queued(place)) => {
            let mcp_server_headers = start.mcp_servers.headers();
            let queued = QueuedStart {
                record: Arc::clone(&record),
                config,
                start: StartRun {
                    prompt: String::new(),
                    prompt_author: None,
                    history: RunHistory::default(),
                    instructions: None,
                    mcp_servers: RequestedMcpServers::default(),
                    client_tools: None,
                    webhooks: Vec::new(),
                    ..start
                },
                mcp_server_headers,
                preparing,
                place,
            };
            match take_place(&session, queued) {
                Place::Waiting => {}
                Place::TurnCame(queued) => run_queued(shared, session, *queued).await,
            }
        }
        Err(outcome) => {
            if matches!(
                record.accepted_outcome().as_deref(),
                Some(AcceptedOutcome::RefusedByClaim(_))
            ) {
                drop_run_refused_by_claim(&shared, &session, &record);
                return;
            }
            end_and_flush_tracer(&shared, &session, &record, outcome, None, start.span).await;
        }
    }
}

/// Runs a queued run whose turn has come, on the task the runtime gave it:
/// reads its prompt, history, instructions, MCP servers and client tools
/// from the session's journal (see [`queued_run_input`]), the servers'
/// headers from the queued start, then prepares the agent and streams the
/// run as [`execute_accepted`] does, and records how it ended as [`run`]
/// does. A run stopped while it waited ends here without reading anything,
/// and so without `Started`. A run whose input cannot be read fails without
/// preparing its agent.
pub(super) async fn run_queued(
    shared: Arc<Shared>,
    session: Arc<SessionRecord>,
    queued: QueuedStart,
) {
    let QueuedStart {
        record,
        config,
        mut start,
        mcp_server_headers,
        preparing,
        place,
    } = queued;
    if record.cancel.is_cancelled() {
        end_and_flush_tracer(
            &shared,
            &session,
            &record,
            Outcome::default(),
            None,
            start.span,
        )
        .await;
        return;
    }
    match queued_run_input(&shared.journal_store, &session.id, record.id, place).await {
        Ok(QueuedRunInput {
            prompt,
            prompt_author,
            history,
            instructions,
            mcp_servers,
            client_tools,
        }) => match RequestedMcpServers::from_accepted(mcp_servers, mcp_server_headers) {
            Ok(mcp_servers) => {
                start.prompt = prompt;
                start.prompt_author = prompt_author;
                start.history = history;
                start.instructions = instructions;
                start.mcp_servers = mcp_servers;
                start.client_tools = (!client_tools.is_empty()).then_some(client_tools);
                execute_to_end(shared, session, record, config, start, preparing).await;
            }
            Err(error) => {
                tracing::warn!(run_id = %record.id, %error, "the queued run's MCP servers could not be read back; the run fails without starting");
                let outcome = Outcome::failed(format!(
                    "the queued run's MCP servers could not be read back: {error}"
                ));
                end_and_flush_tracer(&shared, &session, &record, outcome, None, start.span).await;
            }
        },
        Err(error) => {
            tracing::warn!(run_id = %record.id, %error, "the queued run's input could not be read; the run fails without starting");
            let outcome =
                Outcome::failed(format!("the queued run's input could not be read: {error}"));
            end_and_flush_tracer(&shared, &session, &record, outcome, None, start.span).await;
        }
    }
}

/// Executes an accepted run (see [`execute_accepted`]), then records how it
/// ended (see [`end_and_flush_tracer`]).
async fn execute_to_end(
    shared: Arc<Shared>,
    session: Arc<SessionRecord>,
    record: Arc<RunRecord>,
    config: Config,
    start: StartRun,
    preparing: tracing::Span,
) {
    let span = start.span.clone();
    let mut traced = None;
    let execution = execute_accepted(
        &shared,
        &session,
        &record,
        &config,
        start,
        preparing,
        &mut traced,
    );
    let outcome = match AssertUnwindSafe(execution).catch_unwind().await {
        Ok(outcome) => outcome,
        Err(panic) => panicked(&record, &*panic),
    };
    end_and_flush_tracer(&shared, &session, &record, outcome, traced, span).await;
}

/// The outcome of a run whose task panicked with the given payload, logged.
fn panicked(record: &RunRecord, panic: &(dyn std::any::Any + Send)) -> Outcome {
    let error = format!("the run's task panicked: {}", panic_message(panic));
    tracing::error!(run_id = %record.id, "{error}");
    Outcome::failed(error)
}

/// Writes the run's ending (see [`end`]) inside the run's span when the
/// agent was prepared, then closes the span and flushes the tracer.
/// `traced` is the attributes the span records, set once the agent was
/// prepared. The run is held for the retention window from when its
/// session is freed (see [`complete_recorded_run`]).
async fn end_and_flush_tracer(
    shared: &Arc<Shared>,
    session: &Arc<SessionRecord>,
    record: &Arc<RunRecord>,
    outcome: Outcome,
    traced: Option<RunSpan>,
    span: tracing::Span,
) {
    let traced = traced.as_ref().map(|attributes| (attributes, &span));
    let ending = AssertUnwindSafe(end(shared, session, record, outcome, traced)).catch_unwind();
    let ended = match traced {
        Some(_) => ending.instrument(span.clone()).await,
        None => ending.await,
    };
    // Close the span here, so the flush below exports it.
    drop(span);
    crate::logging::flush_tracer().await;
    if let Err(panic) = ended {
        let error = format!("ending the run panicked: {}", panic_message(&*panic));
        tracing::error!(run_id = %record.id, "{error}");
        fail_after_ending_panicked(shared, session, record, error).await;
        record.settle();
    }
}

/// The panic's message, or "no message" when its payload is not a string.
pub(super) fn panic_message(panic: &(dyn std::any::Any + Send)) -> &str {
    panic
        .downcast_ref::<&str>()
        .copied()
        .or_else(|| panic.downcast_ref::<String>().map(String::as_str))
        .unwrap_or("no message")
}

/// Ends a run whose ending panicked. A run whose ending the session's
/// ordered writer holds already keeps it. A run that had decided its ending
/// keeps it too, and hands it to the writer (see [`submit_decided_ending`]).
/// A run that had decided none gets a `Failed` ending with the given error
/// and its usage so far (see [`journal_ending`]). The panic may have come
/// from the journal store, so a panic here is only logged. Then it lets go
/// of what the run's execution holds and waits until the ending lands or
/// the writer lets it go (see [`release_execution_then_wait_for_ending`]).
///
/// A run that has left its session's runs already has the ending it reached,
/// landed or let go by the writer, and was already counted. Its panic, as
/// when dropping its agent panics after the ending landed, writes no
/// ending. It only lets go of what the run's execution holds (see
/// [`release_execution`]), and waits for nothing.
pub(super) async fn fail_after_ending_panicked(
    shared: &Arc<Shared>,
    session: &Arc<SessionRecord>,
    record: &Arc<RunRecord>,
    error: String,
) {
    if record.is_released() {
        release_execution(shared, record).await;
        return;
    }
    if !record.is_ending_submitted() {
        let submitted = std::panic::catch_unwind(AssertUnwindSafe(|| {
            if record.emitted_ending().is_some() && record.is_accepted_recorded() {
                submit_decided_ending(shared, session, record);
            } else {
                let failed = LifecycleEvent::Failed {
                    error,
                    usage: record.usage(),
                };
                journal_ending(shared, session, record, Vec::new(), failed);
            }
        }));
        if let Err(panic) = submitted {
            tracing::error!(run_id = %record.id, "writing the run's ending after a panic panicked again: {}", panic_message(&*panic));
            release_without_recorded_ending(shared, session, record);
            record.note_ending_outcome(false);
        }
    }
    release_execution_then_wait_for_ending(shared, record).await;
}

/// Lets go of a run the session's claim refused at its `Accepted`. The run
/// wrote nothing and was never prepared, so there is no ending to write, no
/// approval to cancel and nothing to read back. The runtime lets go of its
/// record and frees the session's live slot before the run settles, so a
/// caller woken by the settling finds no run held and no run live. The run
/// is not held for a retention window, and the session is let go if that
/// leaves it holding nothing.
///
/// A drain that abandoned the run first writes its ending itself, and then
/// nothing is done here.
fn drop_run_refused_by_claim(
    shared: &Arc<Shared>,
    session: &Arc<SessionRecord>,
    record: &RunRecord,
) {
    if !record.begin_ending() {
        return;
    }
    record.close_to_stops();
    let turn_came = {
        let _admitted = shared.lock_admission();
        shared
            .runs
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .remove(&record.id);
        free(shared, &mut session.lock(), record).turn_came
    };
    if let Some(queued) = turn_came {
        shared.spawn_queued(session, queued);
    }
    record.settle();
    shared.let_go_if_idle(&session.id);
}

/// What [`free`] did.
pub(super) struct Freed {
    /// Whether this call took the run out of its session's runs.
    pub(super) released: bool,
    /// A queued run whose turn has come, with no task yet.
    pub(super) turn_came: Option<QueuedStart>,
}

/// Lets go of `record` locally ([`release_run`]), then hands the session to
/// the run that holds it in its journaled line ([`hand_session_to_holder`]).
/// A session this process no longer owns (see `Shared::end_ownership`) is
/// not handed on: its journaled line is left as it is, since the run
/// holding it there never ended on the stream.
pub(super) fn free(
    shared: &Shared,
    state: &mut super::record::SessionState,
    record: &RunRecord,
) -> Freed {
    let released = release_run(shared, state, record);
    let turn_came = if shared.owns_session(&record.session().id()) {
        hand_session_to_holder(shared, state)
    } else {
        None
    };
    Freed {
        released,
        turn_came,
    }
}

/// Takes `record` out of its session's runs, the first time it is called
/// for the run: out of the live slot, the runs admitted to queue and the
/// queued starts, and off the runtime's count of runs going. Returns whether
/// this call did. Nothing is read from the session's journal, so this lets
/// go of the run's execution whether or not its ending is on the stream.
pub(super) fn release_run(
    shared: &Shared,
    state: &mut super::record::SessionState,
    record: &RunRecord,
) -> bool {
    let released = record.mark_released();
    if released {
        if state.live.as_ref().is_some_and(|live| live.id == record.id) {
            state.live = None;
        }
        state.admitted_to_queue.retain(|run| run.id != record.id);
        state.queued_starts.remove(&record.id);
        shared
            .live_runs
            .send_modify(|live| *live = live.saturating_sub(1));
    }
    released
}

/// Makes the run that holds the session in its journaled line the live run,
/// when no other run is live. A run admitted to queue that holds the session
/// has a task already, and goes on with it. A queued run with no task is
/// made the live run, then taken out of the queued starts and returned, for
/// its caller to give it one with `Shared::spawn_queued` once the session's
/// lock is let go. It stays among the queued starts until the last step, so
/// a panic before then leaves it there, and the next call hands it on.
pub(super) fn hand_session_to_holder(
    #[cfg_attr(
        not(test),
        expect(unused_variables, reason = "only a test asks the handoff to panic")
    )]
    shared: &Shared,
    state: &mut super::record::SessionState,
) -> Option<QueuedStart> {
    let holder = state.queue.holder()?.run_id;
    if state.live.as_ref().is_some_and(|live| live.id != holder) {
        return None;
    }
    if let Some(queued) = state.queued_starts.get(&holder) {
        state.live = Some(Arc::clone(&queued.record));
        #[cfg(test)]
        shared.panic_if_asked_in_completion(super::CompletionPanicPoint::InHandoff);
        return state.queued_starts.remove(&holder);
    }
    if state.live.is_some() {
        return None;
    }
    let admitted = state
        .admitted_to_queue
        .iter()
        .position(|run| run.id == holder)?;
    state.live = Some(state.admitted_to_queue.remove(admitted));
    None
}

/// A queued run with no task, and what its start gave that its journaled
/// events do not hold.
pub(crate) struct QueuedStart {
    pub(super) record: Arc<RunRecord>,
    pub(super) config: Config,
    /// The start, without its prompt, the prompt's author, its history,
    /// instructions and MCP servers, which the run's `Accepted` holds.
    pub(super) start: StartRun,
    /// The headers of the start's MCP servers, which the run's `Accepted`
    /// leaves out.
    pub(super) mcp_server_headers: HeadersByMcpServer,
    /// The span the run's agent is prepared under.
    pub(super) preparing: tracing::Span,
    pub(super) place: QueuedInputPlace,
}

/// Where a queued run is once its `Queued` has landed.
enum Place {
    /// It waits with no task.
    Waiting,
    /// Its turn has come, or it was stopped, so it goes on with this task.
    TurnCame(Box<QueuedStart>),
}

/// Puts a run whose `Queued` has landed in its place. Under the session's
/// lock:
///
/// - When the run holds the session in its journaled line and no other run
///   is live, its turn has come: it becomes the live run.
/// - When it was stopped, it goes on to its ending.
/// - Otherwise it waits among the session's queued starts with no task. The
///   run ahead of it that ends hands the session on (see [`free`]).
fn take_place(session: &SessionRecord, queued: QueuedStart) -> Place {
    let mut state = session.lock();
    let id = queued.record.id;
    state.admitted_to_queue.retain(|run| run.id != id);
    let holds = state
        .queue
        .holder()
        .is_some_and(|holder| holder.run_id == id);
    let live_is_other = state.live.as_ref().is_some_and(|live| live.id != id);
    if holds && !live_is_other {
        state.live = Some(Arc::clone(&queued.record));
        return Place::TurnCame(Box::new(queued));
    }
    if queued.record.cancel.is_cancelled() {
        return Place::TurnCame(Box::new(queued));
    }
    state.queued_starts.insert(id, queued);
    Place::Waiting
}

/// Puts a run that holds the session in its journaled line in the live
/// slot, unless another run is still live there. A run admitted to queue
/// that took the session as it was being freed stays among the runs
/// admitted to queue, and [`free`] makes it live once that run is freed.
fn take_place_holding(session: &SessionRecord, record: &Arc<RunRecord>) {
    let mut state = session.lock();
    if state.live.is_none()
        && let Some(admitted) = state
            .admitted_to_queue
            .iter()
            .position(|run| run.id == record.id)
    {
        state.live = Some(state.admitted_to_queue.remove(admitted));
    }
}

/// What a run's `Accepted` is checked against before it is appended.
pub(super) enum AcceptedClaimCheck {
    /// Nothing: the run is accepted whatever the session's claim.
    Skipped,
    /// The session's claim, against the hash of the token the start
    /// presented, or no token.
    AgainstToken(Option<ClaimTokenHash>),
}

/// When the run's timeout expires, and the timeout itself.
#[derive(Clone, Copy)]
struct Deadline {
    at: Instant,
    after: Duration,
}

/// How a run was accepted.
enum Accepted {
    /// The run holds the session.
    Holding,
    /// The run is queued behind the session's runs ahead of it.
    Queued(QueuedInputPlace),
}

/// Journals the run's `Accepted`, and its `Queued` when it waits behind a
/// run that holds the session, and returns how the run was accepted, or the
/// outcome of a run that was not.
///
/// The `Accepted` is the run's first event. It holds the run's prompt, and
/// the prompt's author, history, instructions and MCP servers its start
/// gave, each author apart from its message's text and the servers without
/// their headers, and where the run's history comes from. A run whose
/// history comes from its session journals no history: its history is read
/// from the session's journal when it is prepared. It waits its turn in
/// the session's line of writes, behind every attach, detach and stop
/// counted before the run was admitted. An attach, detach or stop counted
/// after that names the run and waits for its `Accepted`, so it is behind
/// the run in the line and never holds the `Accepted` up. A refused write
/// that holds up the line while the run waits ends the run with no
/// `Accepted`, as does a refused `Accepted` or an event that cannot be built
/// because the lane's conversation runs another agent. In each case the run
/// fails without preparing its agent. A run stopped while it waits is
/// accepted at its turn and then ends as its stop says; a drain that gives
/// up on it aborts its task.
///
/// At its turn the run holds the session's order of writes, and the checks
/// below and the appends are made in that one turn:
///
/// - A session this process no longer owns (see `Shared::end_ownership`)
///   refuses the run with the refusal that ended its ownership, which goes
///   on the run's record as the refusal that stopped the run.
/// - With [`AcceptedClaimCheck::AgainstToken`], the session's claim is
///   checked. The claim is the one the session's landed attach and detach
///   events give, so the check is made in the journal's order. A claim held
///   with another token refuses the run: nothing is written, and the claim's
///   oldest holder goes in the run's `Accepted` outcome. `run` then lets
///   the run go.
/// - A start that asked to queue ([`WhenBusy::Queue`]) is queued when a run
///   holds the session in its journaled line (see `RunQueue`), unless it
///   was stopped already: its `Queued` follows its `Accepted` with no other
///   event between them. A queued run's place notes the `Accepted` of the
///   run holding the session, where the history it gains begins.
///
/// How the `Accepted` came out goes on the run's record as soon as it is
/// known, with the whole answer a waiting start gives (see
/// `RunRecord::decide_accepted_outcome`): from the refusal the session's
/// writer hands back, from the claim or a closed session in the run's
/// turn, or from the `Accepted`'s own append before the turn ends. So a
/// `Queued` the store refuses leaves the run accepted: the stop owed behind
/// its `Accepted` is written, and the run then fails.
async fn accept(
    shared: &Shared,
    session: &SessionRecord,
    record: &Arc<RunRecord>,
    config: &Config,
    start: &StartRun,
    turn_for_accepted: TurnForAccepted,
) -> Result<Accepted, Outcome> {
    let history = match &start.history {
        RunHistory::Supplied(history) => history
            .iter()
            .map(history_from_message)
            .collect::<Result<Vec<_>, _>>()
            .map_err(|error| {
                Outcome::failed(format!("the run's history cannot be journaled: {error}"))
            })?,
        RunHistory::FromSession => Vec::new(),
    };
    let idempotency_key = turn_for_accepted
        .idempotency_key
        .as_ref()
        .map(|reservation| reservation.key().clone());
    let accepted = record.session().accepted_event(
        config.agent_id(),
        start.liveness,
        start.metadata.clone(),
        start.prompt.clone(),
        start.prompt_author.clone(),
        history,
        start.history.source(),
        idempotency_key,
        start.instructions.clone(),
        start.mcp_servers.of_run(),
        start.client_tools.clone().unwrap_or_default(),
        start.webhooks.clone(),
    );
    // The reservation is let go when this returns: by then the run store's
    // projection holds the key, or the run was not accepted.
    let TurnForAccepted {
        place,
        claim_check,
        idempotency_key: _reservation,
    } = turn_for_accepted;
    let turn = match place.fill_in_turn().await {
        Ok(turn) => turn,
        Err(refusal) => {
            let outcome = match &refusal {
                OneShotRefused::ShuttingDown => AcceptedOutcome::ShuttingDown,
                OneShotRefused::BehindRefusedWrite(refused)
                    if refused.kind.is_written_until_recorded() =>
                {
                    AcceptedOutcome::BehindRefusedWrite(refused.error.clone())
                }
                OneShotRefused::Refused(refused) | OneShotRefused::BehindRefusedWrite(refused) => {
                    AcceptedOutcome::Refused(refused.error.clone())
                }
                OneShotRefused::EarlierWriteDidNotLand => AcceptedOutcome::RunEndedBeforeAccepted,
            };
            let refused = session.journal.refused_write_of(
                refusal,
                Some(record.id),
                JournalEventKind::Accepted,
            );
            tracing::warn!(run_id = %record.id, journal_error = %refused.error, "the session journal refused a write ahead of the run's Accepted; the run is not accepted");
            let journal_error = keep_refusal_that_stopped_run(record, refused);
            record.decide_accepted_outcome(outcome);
            return Err(Outcome {
                journal_error: Some(journal_error),
                ..Outcome::default()
            });
        }
    };
    if let Some(refusal) = shared.refusal_of_closed_session(&session.id) {
        tracing::warn!(run_id = %record.id, journal_error = %refusal, "this process no longer owns the session; the run is not accepted");
        // A run is stopped by its first refusal, so a later one is not kept.
        let _ = record.set_refusal_that_stopped_run(RefusalThatStoppedRun {
            refusal: refusal.clone(),
            newest_recorded_number: session.journal.latest(),
        });
        record.decide_accepted_outcome(AcceptedOutcome::Refused(refusal.clone()));
        drop(turn);
        return Err(Outcome {
            journal_error: Some(refusal),
            ..Outcome::default()
        });
    }
    if let AcceptedClaimCheck::AgainstToken(presented) = claim_check {
        let refusing_claimant = session
            .lock()
            .observers
            .claimant_refusing(presented.as_ref())
            .cloned();
        if let Some(claimant) = refusing_claimant {
            let refusal =
                format!("the session's claim, held by observer `{claimant}`, refuses the run");
            record.decide_accepted_outcome(AcceptedOutcome::RefusedByClaim(claimant));
            drop(turn);
            return Err(Outcome::failed(refusal));
        }
    }
    let holder = (start.when_busy == WhenBusy::Queue && !record.cancel.is_cancelled())
        .then(|| session.lock().queue.holder())
        .flatten();
    let mut payloads = vec![SessionEventPayload::Lifecycle(accepted)];
    if holder.is_some() {
        payloads.push(SessionEventPayload::Lifecycle(LifecycleEvent::Queued));
    }
    // The outcome is decided from the `Accepted`'s append alone, before the
    // turn ends, so a `Queued` refused after it still leaves the run
    // accepted, and the run's stop, owed behind the `Accepted`, is written.
    let deciding = Arc::clone(record);
    let AppendedInTurn { stored, refused } = turn
        .append_all_then(Some(record.id), payloads, move |appended| {
            if let Some(refused) = &appended.refused {
                let _ = keep_refusal_that_stopped_run(&deciding, refused.clone());
            }
            deciding.decide_accepted_outcome(match (&appended.stored[..], &appended.refused) {
                ([_, ..], _) => AcceptedOutcome::Landed,
                ([], Some(refused)) => AcceptedOutcome::Refused(refused.error.clone()),
                ([], None) => AcceptedOutcome::RunEndedBeforeAccepted,
            });
        })
        .await;
    if let Some(refused) = refused {
        tracing::warn!(run_id = %record.id, journal_error = %refused.error, kind = ?refused.kind, "the session journal refused the run's Accepted or Queued event");
        return Err(Outcome {
            journal_error: Some(refused.error),
            ..Outcome::default()
        });
    }
    Ok(match (holder, stored.as_slice()) {
        (Some(holder), [accepted, queued]) => Accepted::Queued(QueuedInputPlace {
            accepted: SessionEventRef::from(accepted.as_ref()),
            queued_seq: queued.seq,
            holder_accepted_seq: holder.accepted_seq,
        }),
        _ => Accepted::Holding,
    })
}

/// Prepares the agent of an accepted run and streams the run. Appends
/// `Started`, then the agent's session info, the skills rehydrated into its
/// history and its MCP status, then every event the run emits. For a single
/// agent, the item stream also passes through `tee_run_events`, which copies
/// the agent's content and tool results onto the run's event channel.
/// Returns how the run came out. [`end`] writes the ending.
///
/// A run whose history comes from its session first reads it from the
/// session's journal ([`history_from_session_journal`]), so it holds every
/// run that ended before this one starts. A read that fails fails the run
/// without preparing its agent, and so without `Started`.
///
/// Preparing the agent runs inside the `preparing` span, so what it logs
/// belongs to the caller's trace. Once the agent is prepared, the run's span
/// records the run's id and its input, and is entered for the rest of the
/// run. The caller has to declare the `run.id` field when it creates the
/// span, because a span records only the fields it declares. `traced` is
/// set to the attributes the span records.
#[allow(clippy::too_many_arguments)]
async fn execute_accepted(
    shared: &Shared,
    session: &SessionRecord,
    record: &Arc<RunRecord>,
    config: &Config,
    start: StartRun,
    preparing: tracing::Span,
    traced: &mut Option<RunSpan>,
) -> Outcome {
    let StartRun {
        req_headers,
        client_tools,
        run_tools,
        prompt,
        prompt_author,
        history,
        instructions,
        mcp_servers,
        timeout,
        liveness,
        caller,
        span,
        ..
    } = start;
    let with_instructions = config_with_instructions(config, instructions.as_ref());
    let with_mcp_servers = config_with_mcp_servers(with_instructions.as_ref(), &mcp_servers);
    let config = with_mcp_servers.as_ref();
    // The model reads each author at the start of their message's text. The
    // run's `Started` and its span keep the prompt as the start gave it.
    let prompt_for_model = text_for_model(prompt_author.as_ref(), prompt.clone());
    let history = match history {
        RunHistory::Supplied(history) => history,
        RunHistory::FromSession => {
            let read = history_from_session_journal(&shared.journal_store, &session.id, record.id)
                .instrument(preparing.clone())
                .await;
            match read {
                Ok(history) => history,
                Err(error) => {
                    tracing::warn!(run_id = %record.id, %error, "the run's history could not be read from its session's journal; the run fails without starting");
                    return Outcome::failed(format!(
                        "the run's history could not be read from its session's journal: {error}"
                    ));
                }
            }
        }
    };
    let mut history: Vec<_> = history.into_iter().map(message_for_model).collect();
    let agent_id = config.agent_id().to_owned();
    // The agent, the skill log and the span see the chat id, not the lane's
    // session id, so all lanes of a conversation share them. The journal,
    // the run store and the claim stay on the lane's session.
    let run_session = record.session().clone();
    let chat = run_session.lane().map_or_else(
        || session.id.clone(),
        |lane| lane.conversation().chat().clone(),
    );

    // The span shows the caller's metadata, and the run's `Accepted` the
    // run's own. Empty metadata is left off the span, as the request-bound
    // path leaves it off.
    let Caller {
        user,
        metadata: caller_metadata,
    } = caller.unwrap_or_default();
    let metadata_json = (!caller_metadata.is_empty())
        .then(|| serde_json::to_string(&caller_metadata).ok())
        .flatten();

    let ready: Result<_, Outcome> = async {
        // A later run of the same agent rehydrates the skill invocations
        // logged here. Each one is anchored at this turn's position: after
        // the history and the prompt.
        let skill_log = SkillLogKey::new(chat.clone(), agent_id.clone());
        let skill_recorder = (!config.agent.skills.local.is_empty()).then(|| {
            Arc::new(SkillInvocationRecorder::new(
                Arc::clone(&shared.skill_store),
                skill_log.clone(),
                u32::try_from(history.len()).unwrap_or(u32::MAX).saturating_add(1),
            ))
        });

        // A run stopped while its agent is being prepared ends without a
        // `Started` event.
        let prepared = tokio::select! {
            biased;
            () = record.cancel.cancelled() => return Err(Outcome::default()),
            prepared = shared.preparer.prepare(
                config,
                PrepareRequest {
                    session: &chat,
                    run_id: record.id,
                    req_headers: req_headers.as_ref(),
                    client_tools,
                    run_tools,
                    skill_recorder: skill_recorder.clone(),
                    mcp_servers_for_run: mcp_servers.for_run(),
                },
            ) => prepared,
        };

        // Only a prepared single agent has MCP tool schemas for the span.
        let (agent, attribution, tools_json): (Arc<dyn StreamingAgent>, EmittingAgent, _) =
            match prepared {
                Err(error) => {
                    return Err(Outcome::failed(format!(
                        "preparing agent `{agent_id}` failed: {error}"
                    )));
                }
                Ok(PreparedForRun::Prepared(prepared)) => {
                    match prepared.begin_run(
                        record.id,
                        req_headers.as_ref(),
                        skill_recorder.clone(),
                    ) {
                        Ok(agent) => (
                            Arc::new(agent),
                            EmittingAgent::single_agent(),
                            prepared.otel_llm_tools(),
                        ),
                        Err(error) => {
                            return Err(Outcome::failed(format!(
                                "beginning the run failed: {error}"
                            )));
                        }
                    }
                }
                Ok(PreparedForRun::Built { agent, attribution }) => {
                    (agent, attribution, Vec::new())
                }
            };

        // If the skill store cannot be read, the run goes ahead without the
        // earlier skill invocations.
        let mut rehydrated = Vec::new();
        if skill_recorder.is_some() && !history.is_empty() {
            match shared.skill_store.list(&skill_log).await {
                Ok(records) => {
                    rehydrated = crate::skill_rehydration::rehydrate_chat_history(
                        &mut history,
                        records,
                        agent.skills(),
                    )
                    .await;
                    if !rehydrated.is_empty() {
                        tracing::debug!(run_id = %record.id, skills = ?rehydrated, "rehydrated skill invocations");
                    }
                }
                Err(error) => {
                    tracing::warn!(run_id = %record.id, %error, "skipping skill rehydration: the skill store could not be read");
                }
            }
        }
        Ok((agent, attribution, tools_json, rehydrated))
    }
    .instrument(preparing)
    .await;
    let (agent, attribution, tools_json, rehydrated) = match ready {
        Ok(ready) => ready,
        Err(outcome) => return outcome,
    };
    // The span's mode comes from the config, as it does on the
    // request-bound path.
    let (provider, model) = agent.get_provider_info();
    let attributes = RunSpan {
        provider: provider.to_owned(),
        model: model.to_owned(),
        run: record.id,
        session: chat,
        lane: run_session.lane().map(|lane| lane.number()),
        prompt: prompt.clone(),
        user: user.filter(|user| !user.is_empty()),
        metadata_json,
        invocation_parameters: crate::logging::llm_invocation_parameters(&config.agent.llm),
        history_len: history.len(),
        system_prompt: agent.system_prompt().map(str::to_owned),
        mode: if config.orchestration_enabled() {
            RunMode::Orchestration
        } else {
            RunMode::SingleAgent { tools_json }
        },
    };
    span.record("run.id", tracing::field::display(record.id));
    attributes.record_input(&span);
    *traced = Some(attributes);

    async {
        // Wait for any observer attach or detach, or the run's
        // `StopRequested`, that is already counted, so it goes on the stream
        // before `Started`. A run stopped after its agent was prepared, or
        // while it waited, ends here without a `Started` event and without
        // opening its stream. `Registered`'s `Drop` relies on this when a
        // claimed start's attach fails. The run follows the session's
        // refusals first, so a refusal while it waits is not missed.
        let writes_done = session.journal.wait_for_earlier_places().await;
        wait_for_stop_after_failed_attach(record).await;
        if let Some(outcome) = outcome_before_started(record, &agent, writes_done) {
            return outcome;
        }

        // The timeout starts now, so preparing the agent does not count
        // against it. The agent is given the timeout too, because an
        // orchestrator plans within it. Its token is a child of the
        // record's, so stopping the record stops the run.
        let deadline = timeout.map(|after| Deadline {
            at: Instant::now() + after,
            after,
        });
        // The run starts with the session's current attendance. Once the
        // agent hands over its context, attaches and detaches keep it
        // current (see `RunRecord::mirror`).
        let attendance = session.lock().observers.attendance();
        let mut run = agent
            .stream(
                &prompt_for_model,
                history,
                RunOptions::bounded(timeout)
                    .cancelled_by(&record.cancel)
                    .attended(attendance),
                &record.id.to_string(),
            )
            .await;
        // A single agent's usage counters miss the turns that only called
        // tools, so `drive` sums its usage so far from every turn's usage. An
        // orchestrated run's orchestrator adds every turn to its counters.
        let counters = run.usage().clone();
        let usage_so_far = if attribution.is_single_agent() {
            UsageState::new()
        } else {
            counters.clone()
        };
        record.track_usage(counters, usage_so_far);
        let context = run.run_context().cloned();
        if let Some(context) = &context {
            // Under the session lock, so no attach or detach lands between
            // reading the attendance and binding the context.
            let state = session.lock();
            record.bind_context(Arc::clone(context), state.observers.attendance());
        }
        let events = run.take_agent_events();
        let items = run.into_events();
        // A single agent's content, tool results and closing scratchpad
        // reading only reach the run's event channel if they are copied from
        // its items. An orchestrated run's emitter sends all of that to the
        // channel itself, so copying its items as well would journal its
        // content twice.
        let items = match context {
            Some(context) if attribution.is_single_agent() => {
                tee_run_events(context, attribution.clone(), items)
            }
            _ => items,
        };

        // Opening the stream can yield, and an observer may attach or leave
        // meanwhile. Its event goes on the stream before `Started` as well,
        // and a run stopped meanwhile ends without one, as does a run whose
        // session's journal store refused an owed event ahead of `Started`.
        let journal = &session.journal;
        let turn = journal
            .reserve_place_for(PlaceLabel::Unlabelled, true)
            .fill_in_turn()
            .await
            .map_err(|refusal| {
                journal.refused_write_of(refusal, Some(record.id), JournalEventKind::Started)
            });
        let turn = match turn {
            Ok(turn) => turn,
            Err(refused) => {
                return outcome_before_started(record, &agent, Err(refused))
                    .expect("a refused wait ends the run before Started");
            }
        };
        // The stop is checked again once the run holds its turn, so a run
        // stopped while its `Started` waited ends without it.
        wait_for_stop_after_failed_attach(record).await;
        if let Some(outcome) = outcome_before_started(record, &agent, Ok(())) {
            drop(turn);
            return outcome;
        }
        let started = LifecycleEvent::Started {
            agent: agent_id,
            prompt,
            timeout,
            liveness,
        };
        if let Err(refused) = turn
            .append(Some(record.id), SessionEventPayload::Lifecycle(started))
            .await
        {
            tracing::warn!(run_id = %record.id, journal_error = %refused.error, "the session journal refused the run's Started event; the run does not start");
            return Outcome {
                agent: Some(agent),
                journal_error: Some(keep_refusal_that_stopped_run(record, refused)),
                ..Outcome::default()
            };
        }

        // These go in the order the request-bound path's stream opens with.
        let (provider, model) = agent.get_provider_info();
        let mut opening = vec![AgentEventPayload::SessionInfo {
            model: format!("{provider}/{model}"),
            model_context_limit: agent.context_window().map(TokenCount::new),
        }];
        if !rehydrated.is_empty() {
            opening.push(AgentEventPayload::SkillsRehydrated { skills: rehydrated });
        }
        let servers = agent.mcp_server_status();
        if !servers.is_empty() {
            opening.push(AgentEventPayload::McpStatus { servers });
        }
        for payload in opening {
            let event = AgentEvent::new(attribution.clone(), payload);
            if let Err(refused) = append_agent_event(journal, record, event).await {
                return Outcome {
                    agent: Some(agent),
                    started: Some(attribution),
                    journal_error: Some(keep_refusal_that_stopped_run(record, refused)),
                    ..Outcome::default()
                };
            }
        }

        let mut outcome = drive(
            journal,
            record,
            agent.as_ref(),
            &attribution,
            events,
            items,
            deadline,
        )
        .await;
        outcome.agent = Some(agent);
        outcome.started = Some(attribution);
        outcome
    }
    .instrument(span)
    .await
}

/// What a run's `Accepted` waits for and is checked against: the run's
/// place in its session's order of writes, reserved when the run is
/// admitted, and the claim check. It also holds the start's reservation of
/// its idempotency key, the key the `Accepted` records.
pub(super) struct TurnForAccepted {
    pub(super) place: ReservedPlace,
    pub(super) claim_check: AcceptedClaimCheck,
    pub(super) idempotency_key: Option<IdempotencyKeyReservation>,
}

/// How the given run ends before its `Started`, after a wait for the earlier
/// places in its session's order of writes, or `None` when it goes on to
/// start. A stopped run ends
/// as its stop says. Otherwise a refusal during the wait keeps the run from
/// starting, and it ends failed with that refusal.
fn outcome_before_started(
    record: &RunRecord,
    agent: &Arc<dyn StreamingAgent>,
    writes_done: Result<(), RefusedWrite>,
) -> Option<Outcome> {
    if record.cancel.is_cancelled() {
        return Some(Outcome {
            agent: Some(Arc::clone(agent)),
            ..Outcome::default()
        });
    }
    let Err(refused) = writes_done else {
        return None;
    };
    tracing::warn!(run_id = %record.id, journal_error = %refused.error, "the session journal refused a write while the run waited to start; the run does not start");
    Some(Outcome {
        agent: Some(Arc::clone(agent)),
        journal_error: Some(keep_refusal_that_stopped_run(record, refused)),
        ..Outcome::default()
    })
}

/// Waits until the run is stopped, when the attach of the start that
/// started it did not land. The start then fails, and stops the run as it
/// goes (see `Registered`'s `Drop`). The attach's place is ahead of every
/// place the run waits on before it starts, so by then it is known whether
/// the attach landed.
async fn wait_for_stop_after_failed_attach(record: &RunRecord) {
    if record.attach_of_start_failed() {
        record.cancel.cancelled().await;
    }
}

/// Keeps the given refused try's refusal on the run's record as the refusal
/// that stopped the run, with the newest number the session's journal had
/// given at that refusal, and returns the refusal for the run's outcome.
/// Every refusal that stops the run goes through here where it happens, so
/// the record holds it before the run decides its ending.
fn keep_refusal_that_stopped_run(record: &RunRecord, refused: RefusedWrite) -> SessionStoreError {
    let RefusedWrite {
        error,
        newest_recorded_number,
        ..
    } = refused;
    // A run is stopped by its first refusal, so a later one is not kept.
    let _ = record.set_refusal_that_stopped_run(RefusalThatStoppedRun {
        refusal: error.clone(),
        newest_recorded_number,
    });
    error
}

/// Polls the run's item stream to its end, and appends every event the run
/// emits to the journal, in the order emitted. Polling the stream is what
/// makes the agent do its work.
///
/// Content reaches the event channel as it streams, so items are checked
/// for only five things:
///
/// - An error. The first one is kept as what the run failed with.
/// - A tool result holding the passthrough tool's marker. That means the run
///   called a tool its client executes. The agent's hook then ends the
///   stream with an error so the client can run the tool, and the run counts
///   as a yield, not a failure.
/// - A `RunParked` event. A park can arrive as an item rather than on the
///   run's channel, and it decides how the run ends. It is observed, not
///   appended: the run's `Parked` ending lists the decisions it waits on.
/// - The final response. The run's span records its content as the run's
///   answer. Its usage, if it reports any, is what the run billed.
/// - A single agent's `TurnUsage`, which ends each of its model turns,
///   including a turn that only called tools. Its usage is added to the
///   run's usage so far, and the new total is appended as `UsageRecorded`,
///   attributed to the given agent. This loop appends it directly rather
///   than sending it on the run's channel, since this loop is that
///   channel's only reader.
///
/// The event channel never closes on its own, because the prepared agent
/// keeps a sender. So when the item stream ends, the receiver is closed and
/// whatever it still buffers is appended before this returns. At that point
/// the run's ending is decided, so later stops are refused.
///
/// At `deadline` the run is stopped for [`CancelCause::Deadline`]. A
/// single agent also checks the timeout itself between turns, and ends its
/// stream with an error. An error that ends the stream at or after the
/// deadline counts as the deadline, so both kinds of agent end the same way.
///
/// Once the run is stopped, its MCP calls in flight are cancelled on their
/// servers. A single agent waits on a tool call it is making, so without
/// this a run stopped mid-call would never end. A single agent also notices
/// a stop only when its provider sends something. So if the stream has not
/// ended [`STOP_GRACE`] after the stop, the stream is dropped, and the
/// provider request with it.
async fn drive(
    journal: &SessionJournal,
    record: &Arc<RunRecord>,
    agent: &dyn StreamingAgent,
    attribution: &EmittingAgent,
    mut events: Option<mpsc::Receiver<AgentEvent>>,
    items: BoxStream<'static, Result<StreamItem, StreamError>>,
    deadline: Option<Deadline>,
) -> Outcome {
    let mut outcome = Outcome::default();
    let mut items = Some(items);
    let mut deadline_armed = deadline.is_some();
    let mut stop_seen = false;
    let expiry = async move {
        match deadline {
            Some(deadline) => tokio::time::sleep_until(deadline.at).await,
            None => std::future::pending().await,
        }
    };
    tokio::pin!(expiry);
    // Reset to expire `STOP_GRACE` after the run is stopped.
    let stop_grace = tokio::time::sleep(Duration::MAX);
    tokio::pin!(stop_grace);

    loop {
        tokio::select! {
            biased;
            event = next_event(&mut events), if events.is_some() => {
                let Some(event) = event else {
                    events = None;
                    continue;
                };
                if outcome.journal_error.is_some() {
                    continue;
                }
                if let Some(decisions) = parked_decisions(record.id, &event.payload) {
                    outcome.parked = Some(decisions);
                }
                if let Err(refused) = append_agent_event(journal, record, event).await {
                    stop_for_refused_event(&mut outcome, record, &mut events, refused);
                }
            }
            // The run was stopped: cancel its MCP calls and start the grace.
            // An MCP server that never answers the cancel would otherwise
            // keep the run live, and its session busy, for as long as it
            // hangs, so the close gets `MCP_CLOSE_TIMEOUT`. The grace starts
            // only once the close is done, so the stream is dropped at most
            // `MCP_CLOSE_TIMEOUT` plus `STOP_GRACE` after the stop.
            () = record.cancel.cancelled(), if !stop_seen && items.is_some() => {
                stop_seen = true;
                let label = record
                    .stopped()
                    .map_or("run cancelled", |(cause, _)| stop_label(&cause));
                let request_id = record.id.to_string();
                let close = agent.cancel_and_close_mcp(&request_id, label);
                if tokio::time::timeout(MCP_CLOSE_TIMEOUT, close).await.is_err() {
                    tracing::warn!(run_id = %record.id, timeout = ?MCP_CLOSE_TIMEOUT, "closing the stopped run's MCP calls timed out");
                }
                stop_grace.as_mut().reset(Instant::now() + STOP_GRACE);
            }
            () = &mut stop_grace, if stop_seen && items.is_some() => {
                tracing::warn!(run_id = %record.id, grace = ?STOP_GRACE, "the stopped run's stream did not end within the grace; dropping it");
                items = None;
                close(&mut events);
            }
            () = &mut expiry, if deadline_armed && items.is_some() => {
                deadline_armed = false;
                if let Some(deadline) = deadline {
                    record.stop(CancelCause::Deadline { after: deadline.after }, None);
                }
            }
            item = next_item(&mut items), if items.is_some() => {
                if item.as_ref().is_some_and(shows_activity) {
                    record.note_activity();
                }
                match item {
                    None => {
                        items = None;
                        close(&mut events);
                        // A single agent that reaches the timeout ends its own
                        // stream with an error. Count that as the deadline.
                        if let Some(deadline) = deadline
                            && outcome.error.is_some()
                            && Instant::now() >= deadline.at
                        {
                            record.stop(CancelCause::Deadline { after: deadline.after }, None);
                        }
                        record.close_to_stops();
                    }
                    // Keep the first error. Later ones follow from it.
                    Some(Err(error)) => {
                        outcome.error.get_or_insert_with(|| error.to_string());
                        // The error after a client tool's marker is the yield.
                        // Rig runs the next model turn if the stream is read
                        // again, so drop it here.
                        if outcome.yielded {
                            items = None;
                            close(&mut events);
                            record.close_to_stops();
                        }
                    }
                    Some(Ok(StreamItem::StreamUserItem(StreamedUserContent::ToolResult(result))))
                        if result.result.contains(PASSTHROUGH_MARKER) =>
                    {
                        outcome.yielded = true;
                    }
                    Some(Ok(StreamItem::AgentEvent(event)))
                        if matches!(event.payload, AgentEventPayload::RunParked { .. }) =>
                    {
                        outcome.parked = parked_decisions(record.id, &event.payload);
                    }
                    Some(Ok(StreamItem::Final(response))) => {
                        outcome.response = Some(response);
                    }
                    Some(Ok(StreamItem::TurnUsage(turn, cache))) if attribution.is_single_agent() => {
                        let usage_so_far = record.add_turn_usage(&turn, cache);
                        if outcome.journal_error.is_none() {
                            let usage_recorded = AgentEvent::new(
                                attribution.clone(),
                                AgentEventPayload::UsageRecorded {
                                    usage: usage_so_far,
                                },
                            );
                            if let Err(refused) =
                                append_agent_event(journal, record, usage_recorded).await
                            {
                                stop_for_refused_event(&mut outcome, record, &mut events, refused);
                            }
                        }
                    }
                    Some(Ok(_)) => {}
                }
            }
            else => break,
        }
    }

    outcome
}

/// Whether `item` shows the run is still going, for whoever follows its
/// [`RunActivity`](super::RunActivity). Every item does, including those that
/// never become an event, such as a tool call's argument deltas, except an MCP
/// status reading. An orchestrated run puts that reading on its stream before
/// its provider has answered.
fn shows_activity(item: &Result<StreamItem, StreamError>) -> bool {
    !matches!(item, Ok(StreamItem::McpStatus(_)))
}

/// The next event on the run's channel, for a `select!` branch that is
/// disabled once the channel is gone.
async fn next_event(events: &mut Option<mpsc::Receiver<AgentEvent>>) -> Option<AgentEvent> {
    match events {
        Some(events) => events.recv().await,
        None => std::future::pending().await,
    }
}

/// The next item on the run's stream, for a `select!` branch that is
/// disabled once the stream is gone.
async fn next_item(
    items: &mut Option<BoxStream<'static, Result<StreamItem, StreamError>>>,
) -> Option<Result<StreamItem, StreamError>> {
    match items {
        Some(items) => items.next().await,
        None => std::future::pending().await,
    }
}

/// Closes the event receiver. `recv` then returns what is still buffered,
/// and `None` after that.
fn close(events: &mut Option<mpsc::Receiver<AgentEvent>>) {
    if let Some(events) = events {
        events.close();
    }
}

/// Stops the run because the journal refused one of its events, so its
/// events can no longer be kept. Keeps the refusal for `end` to fail the
/// run with, puts it on the run's record (see [`keep_refusal_that_stopped_run`]),
/// and closes the run's event receiver.
fn stop_for_refused_event(
    outcome: &mut Outcome,
    record: &RunRecord,
    events: &mut Option<mpsc::Receiver<AgentEvent>>,
    refused: RefusedWrite,
) {
    tracing::warn!(run_id = %record.id, journal_error = %refused.error, "the session journal refused the run's event; stopping the run");
    outcome.journal_error = Some(keep_refusal_that_stopped_run(record, refused));
    record.cancel.cancel();
    close(events);
}

/// Appends one agent event of the run, and returns a refusal as the
/// refused try.
async fn append_agent_event(
    journal: &SessionJournal,
    record: &RunRecord,
    event: AgentEvent,
) -> Result<Arc<SessionEvent>, RefusedWrite> {
    journal
        .append_in_order(Some(record.id), SessionEventPayload::Agent(event))
        .await
}

/// The decisions the given run's `RunParked` event waits on, or `None` for
/// any other event. Each is read by [`decision_id_from_event_text`].
fn parked_decisions(run: RunId, payload: &AgentEventPayload) -> Option<Vec<DecisionId>> {
    match payload {
        AgentEventPayload::RunParked { decision_ids, .. } => Some(
            decision_ids
                .iter()
                .filter_map(|id| decision_id_from_event_text(run, id))
                .collect(),
        ),
        _ => None,
    }
}

/// Writes the run's ending, in three steps:
///
/// - Hands the run's closing readings, then its terminal event, which the
///   journal's projection applies to the run's facts, to the session's
///   ordered writer, which tries each until the store takes it (see
///   [`journal_ending`]).
/// - Lets go of what the run's execution holds, without waiting for the
///   store: the agent, and with a single agent its prepared agent and MCP
///   connections, then the run's context and its leftover approvals (see
///   [`release_execution_then_wait_for_ending`]).
/// - Waits until the writer completes the run once its terminal event
///   lands, which frees the session for its next run, or lets the run go
///   if it stops first (see [`EndingCompletion`]). Then it marks the run's
///   ending settled.
///
/// Returns `true` when the task ended the run. Returns `false` and does
/// nothing if a drain abandoned the run first, because in that case the
/// drain writes the ending.
///
/// What the run billed is worked out once, from its final response and its
/// usage so far. The `Usage` reading and the terminal event both carry that
/// result, and the facts take it from the terminal event.
///
/// The ending is decided before any of its events is appended. So if the
/// journal refuses a closing reading or the terminal event for a while, the
/// ending does not change. The first of these that applies decides it:
///
/// 1. The journal refused one of the run's events while the run worked,
///    which stopped the run: `Failed`.
/// 2. The run was stopped: `Cancelled`, with the stop's cause.
/// 3. The run yielded to a client tool: `Finished`.
/// 4. The run's stream returned an error: `Failed`.
/// 5. The run parked: `Parked`, listing the decisions it waits on.
/// 6. Otherwise: `Finished`.
///
/// A stopped run's stream ends with an error, and so does a yield's. That is
/// why both come before the stream error.
///
/// `traced` holds the run's span and the attributes it records. Once the
/// ending is decided, the ending and the run's answer are recorded on the
/// span.
async fn end(
    shared: &Arc<Shared>,
    session: &Arc<SessionRecord>,
    record: &Arc<RunRecord>,
    outcome: Outcome,
    traced: Option<(&RunSpan, &tracing::Span)>,
) -> bool {
    if !record.begin_ending() {
        return false;
    }
    record.close_to_stops();
    let Outcome {
        agent,
        started,
        error,
        journal_error,
        parked,
        yielded,
        response,
    } = outcome;
    let no_counters = UsageState::new();
    let billed = resolve_billed_usage(
        response.as_ref(),
        record.usage_so_far().unwrap_or(&no_counters),
    );
    // A run that never started has no stream, so it gets no closing
    // readings.
    let closing_readings = started.as_ref().map_or_else(Vec::new, |attribution| {
        closing_readings(record, attribution, agent.as_deref(), &billed)
    });
    let usage = billed.usage;
    let run_key = record.id.to_string();

    // The store's refusal is logged where it happened. The ending says only
    // that the journal refused, since a start that fails before `Started`
    // sends a run's error to its client.
    let terminal = if journal_error.is_some() {
        LifecycleEvent::Failed {
            error: "the session journal refused the run's events".to_owned(),
            usage,
        }
    } else if let Some((cause, reason)) = record.stopped() {
        LifecycleEvent::Cancelled {
            cause,
            reason,
            usage,
        }
    } else if yielded {
        LifecycleEvent::Finished { usage }
    } else if let Some(error) = error {
        LifecycleEvent::Failed { error, usage }
    } else if let Some(decisions) = parked {
        let checkpoint = CheckpointRef::new(crate::orchestration::run_owner_id(&run_key))
            .expect("a run's owner id starts with \"run:\", so it is not empty");
        LifecycleEvent::Parked {
            checkpoint,
            decision_ids: decisions.iter().map(ToString::to_string).collect(),
            usage,
        }
    } else {
        LifecycleEvent::Finished { usage }
    };
    if let Some((attributes, span)) = traced
        && let Some(ending) = terminal.ending()
    {
        let answer = response.as_ref().map(|response| response.content.as_str());
        attributes.record_output(span, &ending, answer);
    }
    journal_ending(shared, session, record, closing_readings, terminal);
    // For a single agent this also drops the prepared agent and closes its
    // MCP connections.
    drop(agent);
    release_execution_then_wait_for_ending(shared, record).await;
    record.settle();
    true
}

/// The readings that close a started run, just before its ending. They go
/// in the order the request-bound path sends them after its stream has
/// ended:
///
/// - What the run billed, as a `Usage` event attributed like the run's other
///   events.
/// - For a single agent, how full its context window was on its last turn,
///   as a `ContextUsage` event. It is left out if the provider reported no
///   context tokens. An orchestrated run's agents report their own context
///   usage as they go.
fn closing_readings(
    record: &RunRecord,
    attribution: &EmittingAgent,
    agent: Option<&dyn StreamingAgent>,
    billed: &BilledUsage,
) -> Vec<AgentEvent> {
    let billed = AgentEventPayload::Usage {
        usage: billed.usage,
        cache_read_input_tokens: billed.cache.map(|cache| cache.read),
        cache_creation_input_tokens: billed.cache.map(|cache| cache.creation),
    };
    let mut readings = vec![AgentEvent::new(attribution.clone(), billed)];

    let (context_tokens, response_tokens) = record
        .counters()
        .map_or((0, 0), UsageState::get_context_usage);
    if attribution.is_single_agent() && context_tokens > 0 {
        let occupancy = AgentEventPayload::ContextUsage {
            context_tokens: TokenCount::new(context_tokens),
            response_tokens: TokenCount::new(response_tokens),
            context_window: agent
                .and_then(|agent| agent.context_window())
                .map(TokenCount::new),
        };
        readings.push(AgentEvent::new(EmittingAgent::single_agent(), occupancy));
    }
    readings
}

/// Writes the ending for a run after a drain aborted its task. The ending is
/// `Cancelled` with the cause the run was first stopped for, which is what
/// the run would have written itself if it had stopped in time. If that stop
/// came without a reason, the reason says the run did not stop within the
/// grace period. The run has no final response to report what it billed, so
/// the ending carries its usage so far. An ending the task had already
/// handed to the session's ordered writer is not decided again.
///
/// Appends the aborted task had begun, its `Accepted` among them, finish
/// even without the task. So the ending first waits for the place of the
/// run's `Accepted` to be written or let go. By then the run's record shows
/// whether the run was accepted, since that is noted inside the
/// `Accepted`'s append (see `RunRecord::note_accepted_recorded`), and a run
/// whose `Accepted` outcome is still not decided was stopped by the
/// shutdown before its turn.
///
/// Then it lets go of what the run's execution holds, waits until the
/// ending lands or the writer lets it go (see
/// [`release_execution_then_wait_for_ending`]), and settles the run, which
/// the aborted task would have done.
pub(super) async fn end_abandoned(
    shared: &Arc<Shared>,
    session: &Arc<SessionRecord>,
    record: &Arc<RunRecord>,
) {
    record.accepted_place().settled().await;
    record.decide_accepted_outcome(AcceptedOutcome::ShuttingDown);
    record.close_to_stops();
    if !record.is_ending_submitted() {
        let (cause, reason) = record.stopped().unwrap_or((CancelCause::Shutdown, None));
        let reason = reason
            .unwrap_or_else(|| "the run did not stop within the shutdown grace period".to_owned());
        let terminal = LifecycleEvent::Cancelled {
            cause,
            reason: Some(reason),
            usage: record.usage(),
        };
        journal_ending(shared, session, record, Vec::new(), terminal);
    }
    release_execution_then_wait_for_ending(shared, record).await;
    record.settle();
}

/// Decides the run's ending and hands it to the session's ordered writer:
/// the given closing readings, then the given terminal event, which the
/// journal's projection applies to the run's facts as part of the append.
/// All of them are emitted at once, so a reader that falls back to them
/// while the journal store refuses has the whole ending. They go on the
/// run's record then too, as its emitted ending, with the newest number the
/// journal has given. A run decides its ending once: when its record holds
/// one already, that one is written and the given events are dropped (see
/// [`submit_decided_ending`]).
///
/// A run whose `Accepted` the journal store never took gets no ending, and
/// is let go at once (see [`release_without_recorded_ending`]): the stream
/// mentions a run only from its `Accepted` on. Whether the store took it is
/// noted on the run's record inside that append (see
/// `RunRecord::note_accepted_recorded`), not read from the run's facts,
/// which the journal's projection may have failed to give it.
fn journal_ending(
    shared: &Arc<Shared>,
    session: &Arc<SessionRecord>,
    record: &Arc<RunRecord>,
    closing_readings: Vec<AgentEvent>,
    terminal: LifecycleEvent,
) {
    if !record.is_accepted_recorded() {
        release_without_recorded_ending(shared, session, record);
        record.note_ending_outcome(false);
        return;
    }
    let journal = &session.journal;
    let events = closing_readings
        .into_iter()
        .map(SessionEventPayload::Agent)
        .chain([SessionEventPayload::Lifecycle(terminal)])
        .map(|payload| Arc::clone(journal.emit(Some(record.id), payload).event()))
        .collect();
    let decided = EmittedEnding {
        events,
        newest_recorded_number: journal.latest(),
    };
    if record.set_emitted_ending(decided).is_err() {
        tracing::warn!(run_id = %record.id, "the run had decided its ending already; writing that ending");
    }
    submit_decided_ending(shared, session, record);
}

/// Hands the ending the run decided to the session's ordered writer, once:
/// its closing readings at a place reserved now, behind every write
/// reserved before, then its terminal event, behind every write reserved by
/// the time the last reading lands. The writer tries each until the store
/// takes it. What follows is the writer's (see [`EndingCompletion`]): the
/// run is completed once its terminal event lands, and let go if the writer
/// stops first. A journal fenced (two writers detected) takes nothing
/// more, so the run is let go at once.
fn submit_decided_ending(
    shared: &Arc<Shared>,
    session: &Arc<SessionRecord>,
    record: &Arc<RunRecord>,
) {
    let Some(ending) = record.emitted_ending() else {
        return;
    };
    let Some((terminal, readings)) = ending.events.split_last() else {
        return;
    };
    if !record.mark_ending_submitted() {
        return;
    }
    let completion = Box::new(EndingCompletion {
        shared: Arc::downgrade(shared),
        session: Arc::clone(session),
        record: Arc::clone(record),
        landed: false,
    });
    let journal = &session.journal;
    if journal.is_fenced() {
        drop(completion);
        return;
    }
    let readings = readings
        .iter()
        .map(|reading| EmittedWrite::from(Arc::clone(reading)))
        .collect();
    journal
        .reserve_place_for(PlaceLabel::Unlabelled, false)
        .fill_ending_with(
            readings,
            EmittedWrite::from(Arc::clone(terminal)),
            completion,
        );
}

/// What a run's ending tells the run while the session's ordered writer
/// holds it.
struct EndingCompletion {
    shared: Weak<Shared>,
    session: Arc<SessionRecord>,
    record: Arc<RunRecord>,
    /// Whether the terminal event landed.
    landed: bool,
}

impl RunEndingHook for EndingCompletion {
    /// Completes the run (see [`complete_recorded_run`]) from the writer, so
    /// the run's task need not be running.
    fn landed(mut self: Box<Self>, stored: &Arc<SessionEvent>) {
        self.landed = true;
        if let Some(shared) = self.shared.upgrade() {
            complete_recorded_run(&shared, &self.session, &self.record, stored);
        }
        self.record.note_ending_outcome(true);
    }

    /// Keeps the given refusal, not known to pass, of a write the run's
    /// ending waits behind or is part of, on the run's record, with the
    /// newest number the session's journal has given, so a reader that
    /// follows the run ends its response there (see `follow::final_items`).
    /// The first refusal kept stands. The ending is still tried.
    fn held_up(&self, refused: &RefusedWrite) {
        let _ = self.record.set_refusal_of_ending(RefusalOfEnding {
            refusal: refused.error.clone(),
            newest_recorded_number: self.session.journal.latest(),
        });
    }
}

impl Drop for EndingCompletion {
    /// Lets go of a run whose ending the writer will not write, because the
    /// journal is fenced (two writers detected) or the writer was sealed
    /// (see [`release_without_recorded_ending`]).
    fn drop(&mut self) {
        if self.landed {
            return;
        }
        if let Some(shared) = self.shared.upgrade() {
            release_without_recorded_ending(&shared, &self.session, &self.record);
        }
        self.record.note_ending_outcome(false);
    }
}

/// Completes a run whose terminal event the journal has recorded, given as
/// the stored event. The journal's projection has applied it by then, so
/// the run's facts and its session's line of runs both hold the ending. If
/// applying it panicked, this process no longer owns the session (see
/// `Shared::end_ownership`), so the session is not handed on.
/// Under the session's lock, this:
///
/// - Frees the session ([`free`]): the run leaves the live slot, and the
///   run its journaled line hands the session to becomes live.
/// - Records the run as the session's last run ([`set_last_run`]).
/// - Counts the run as held for the retention window, and has the runtime
///   let it go once that window is over (see `Shared::retire_after_retention`).
///
/// A queued run whose turn came gets its task once the lock is let go.
///
/// Only the first call for a run does anything, so a second call leaves the
/// session's next run and its counts as they are. Nothing here waits or
/// reads the run's task, so it does not need that task to be running.
///
/// A panic here is logged, and the run is let go at once, with no
/// retention window, so its session is never left held. A panic before the
/// session is freed frees it again. The run the session was handed to is
/// kept apart from what follows, so a panic after the session is freed
/// still gives that run its task, once.
pub(super) fn complete_recorded_run(
    shared: &Arc<Shared>,
    session: &Arc<SessionRecord>,
    record: &Arc<RunRecord>,
    terminal: &SessionEvent,
) {
    debug_assert!(
        terminal.run_id == Some(record.id) && terminal.ends_run(),
        "a run is completed with its own recorded terminal event"
    );
    if !record.mark_completed() {
        return;
    }
    // The guard is held outside each `catch_unwind`, so a panic inside one
    // does not poison the session's lock.
    let mut state = session.lock();
    let freeing = std::panic::catch_unwind(AssertUnwindSafe(|| {
        #[cfg(test)]
        shared.panic_if_asked_in_completion(super::CompletionPanicPoint::BeforeFree);
        free(shared, &mut state, record)
    }));
    let (turn_came, retained) = match freeing {
        Ok(freed) => {
            let retaining = std::panic::catch_unwind(AssertUnwindSafe(|| {
                #[cfg(test)]
                shared.panic_if_asked_in_completion(super::CompletionPanicPoint::AfterFree);
                set_last_run(&mut state, record);
                state.retained += 1;
            }));
            if let Err(panic) = &retaining {
                tracing::error!(run_id = %record.id, "completing the run panicked after its session was freed: {}; letting the run go", panic_message(&**panic));
            }
            (freed.turn_came, retaining.is_ok())
        }
        Err(panic) => {
            tracing::error!(run_id = %record.id, "completing the run panicked: {}; letting the run go", panic_message(&*panic));
            (free(shared, &mut state, record).turn_came, false)
        }
    };
    drop(state);
    if retained {
        shared.retire_after_retention(session, record);
    } else {
        shared.let_go_of_ended_run(session, record);
    }
    if let Some(queued) = turn_came {
        shared.spawn_queued(session, queued);
    }
}

/// Lets go of a run whose terminal event the journal does not hold: one
/// never accepted, one whose journal is fenced (two writers detected), or
/// one whose ending a sealed writer handed back. Frees the session ([`free`]), records the
/// run as the session's last run when its facts hold an ending
/// ([`set_last_run`]), and, the first time the run is let go, counts it as
/// held for the retention window, as a completed run is. A queued run whose
/// turn came gets its task once the lock is let go.
///
/// Until this or [`complete_recorded_run`] is called, the run keeps its
/// session. So a start there is refused as
/// [`StartError::RunInProgress`](super::StartError::RunInProgress), the
/// next run's `Accepted` cannot be appended before the ending, and `idle()`
/// waits for the run. A run whose journal was fenced (two writers detected)
/// before its ending was written keeps the facts its journaled events gave
/// it, so its row in the run store still shows it as live, and its session
/// is not handed on (see [`free`]).
fn release_without_recorded_ending(
    shared: &Arc<Shared>,
    session: &Arc<SessionRecord>,
    record: &Arc<RunRecord>,
) {
    let freed = {
        let mut state = session.lock();
        let freed = free(shared, &mut state, record);
        set_last_run(&mut state, record);
        if freed.released {
            state.retained += 1;
        }
        freed
    };
    if freed.released {
        shared.retire_after_retention(session, record);
    }
    if let Some(queued) = freed.turn_came {
        shared.spawn_queued(session, queued);
    }
}

/// Lets go of what the run's execution leaves once its ending is handed to
/// the session's writer, then waits until the ending lands or the writer
/// lets it go (see [`release_execution`]). The approvals are cancelled
/// while the ending is waited for. The writer frees the session once the
/// ending lands, whether or not the approvals are cancelled by then, so a
/// client that starts its next turn as soon as it reads the ending is not
/// refused while they are.
async fn release_execution_then_wait_for_ending(shared: &Shared, record: &RunRecord) {
    let ((), _) = tokio::join!(release_execution(shared, record), record.ending_landed());
}

/// Lets go of what the run's execution leaves once its ending is handed to
/// the session's writer. The run's context is let go when this is called,
/// before anything waits, and the future it returns cancels any approvals
/// still waiting under the run's id, as the server does when a request
/// ends. Neither waits for the store to take the ending, so a store that
/// keeps refusing it holds none of them. A second call finds nothing left
/// to let go.
fn release_execution<'a>(shared: &'a Shared, record: &RunRecord) -> impl Future<Output = ()> + 'a {
    record.unbind_context();
    let request_id = record.id.to_string();
    async move {
        shared.pending_approvals.cancel_request(&request_id).await;
    }
}

/// Makes the given run the session's last run, with the status its facts
/// ended with. If the run's facts have no ending, because its `Accepted` or
/// its ending was never journaled, the last run stays as it was. The
/// session's state then comes from the run before it, if there was one.
fn set_last_run(state: &mut super::record::SessionState, record: &RunRecord) {
    let ending_status = record
        .facts()
        .map(|facts| facts.run().status)
        .filter(|status| status.is_terminal());
    if let Some(status) = ending_status {
        state.last_run = Some((record.id, status));
    }
}

/// The reason sent to MCP servers when a stopped run's calls are cancelled.
fn stop_label(cause: &CancelCause) -> &'static str {
    match cause {
        CancelCause::Deadline { .. } => "run timed out",
        CancelCause::Shutdown => "server shutting down",
        CancelCause::Unclaimed => "run unclaimed",
        _ => "run cancelled",
    }
}
