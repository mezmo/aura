//! The runtime owns every session this process holds, and the run each
//! session is executing.
//!
//! A caller describes a run with [`StartRun`] and gets its [`RunId`] back at
//! once. The runtime finds or creates the session, then prepares the agent
//! and streams the run on a task of its own. Everything the run emits goes to
//! the session's journal, between the run's `Accepted` event and its ending,
//! and the run's facts are the fold of those events.
//! A session runs one run at a time; a start that asks to queue waits
//! behind the session's runs, in the line its journal folds to (see
//! `queue`). A conversation, which is a chat id, has up to
//! [`LANES_PER_CONVERSATION`](crate::conversation::LANES_PER_CONVERSATION)
//! sessions called lanes, so it can run several at once, of any agent.
//!
//! Callers get snapshots: a run's [`RunFacts`], a session's [`AgentState`],
//! or a listing read through the [`RunStore`]. The one live handle is the
//! [`Subscription`] that [`attach`](AgentRuntime::attach) returns, which reads
//! a session's events. The agent, the run's event channel, and its task are
//! never handed out.

mod broadcasts;
mod claim_key;
mod follow;
mod history;
mod idempotency;
mod lanes;
mod mcp_servers;
mod observe;
mod opening;
mod operator;
mod otel;
mod prepare;
mod projection;
mod queue;
mod record;
mod recorder;
mod snapshot;
mod start;
mod state;
mod task;

#[cfg(test)]
mod tests;

use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock, PoisonError, RwLock};
use std::time::Duration;

use aura_config::Config;
use aura_events::claim::ClaimToken;
use aura_events::idempotency::IdempotencyKey;
use aura_events::run::{
    CancelCause, Liveness, LivenessPolicy, Observer, ObserverId, SessionEvent, SessionEventPayload,
    SessionEventRef,
};
use aura_events::{RunId, SequenceNumber, SessionId};
use futures::StreamExt;
use tokio_util::sync::CancellationToken;

use crate::conversation::Conversation;
use crate::hitl::PendingApprovals;
use crate::journal::{
    self, Cursor, EmittedEvent, JournalEventKind, JournalItem, JournalSubscription, OneShotRefused,
    PlaceLabel, RefusedWrite, ReservedPlace, SessionRefusals, WriteOutcome,
};
use crate::session_store::{
    InMemoryJournalStore, InMemoryRunStore, InMemorySkillInvocationStore, JournalEntry,
    JournalStore, RunDetails, RunFacts, RunFilter, RunStatus, RunStatuses, RunStore, SessionFilter,
    SessionRuns, SessionStoreError, SkillInvocationStore,
};

use broadcasts::Broadcasts;
use claim_key::ClaimKey;
use idempotency::{IdempotencyKeyReservation, IdempotencyKeyReservations};
use opening::SessionOpening;
use operator::OperatorBroadcast;

pub use crate::conversation::RunSession;
pub use broadcasts::{BroadcastEvents, BroadcastItem, LIFECYCLE_CAPACITY, RUN_EVENTS_CAPACITY};
pub use follow::{FollowedRun, FollowedRunItem};
pub use mcp_servers::{
    InvalidMcpServerRequest, McpServerHeaders, McpServerNotAllowed, RequestedMcpServer,
    RequestedMcpServers,
};
use observe::AttachingObserver;
pub use observe::{Attach, AttachError, ObserverCounts, Subscription};
pub use operator::{
    OPERATOR_EVENTS_CAPACITY, OperatorEvent, OperatorEventType, OperatorEvents, OperatorItem,
    StartIngress, StartRefusalReason, StartRefused,
};
pub use otel::record_ending;
#[cfg(feature = "test-support")]
pub use prepare::AgentForRun;
pub use prepare::RigBuilderPreparer;
pub use record::RunActivity;
pub use snapshot::{
    EventRange, PageLimit, RunPage, RunQuery, RunSnapshot, SessionPage, SessionQuery,
    SessionSnapshot, StopOutcome,
};
pub use start::{
    AcceptedStart, Admitted, BusyLane, Caller, EarlierMessage, FailureAfterAccepted, RunHistory,
    RunTarget, StartError, StartRun, WhenBusy,
};
pub use state::{AgentState, AgentStateKind, BlockReason};
use task::{AcceptedClaimCheck, TurnForAccepted};

use prepare::AgentPreparer;
use record::{Abandon, AcceptedOutcome, RunRecord, SessionRecord, SessionState};

/// How long [`AgentRuntime::new`] keeps a run after it ends.
pub const DEFAULT_RETENTION: Duration = Duration::from_secs(60);

/// The stores the runtime keeps its sessions and runs in.
pub struct RuntimeStores {
    pub runs: Arc<dyn RunStore>,
    pub journals: Arc<dyn JournalStore>,
    pub skills: Arc<dyn SkillInvocationStore>,
}

impl RuntimeStores {
    /// Stores that keep everything in this process.
    pub fn in_memory() -> Self {
        Self {
            runs: Arc::new(InMemoryRunStore::new()),
            journals: Arc::new(InMemoryJournalStore::new()),
            skills: Arc::new(InMemorySkillInvocationStore::new()),
        }
    }
}

/// Owns the sessions this process holds and the run each is executing.
pub struct AgentRuntime {
    shared: Arc<Shared>,
}

/// Why this process no longer owns a session.
enum ClosedSessionCause {
    /// The session's journal is fenced (two writers detected) by this
    /// conflict: another writer appended to it, and this process no longer owns the
    /// session.
    OwnershipLost(SessionStoreError),
    /// Applying an event the session's journal recorded to this process's
    /// view of the session panicked: its line of runs, its runs' facts and
    /// the broadcasts may not hold that event, so this process no longer
    /// owns the session.
    ProjectionPanicked,
}

impl ClosedSessionCause {
    /// The refusal that closed the session, as a start or attach on it is
    /// refused.
    fn refusal(&self) -> SessionStoreError {
        match self {
            Self::OwnershipLost(refusal) => refusal.clone(),
            Self::ProjectionPanicked => SessionStoreError::Request {
                reason: "this process's view of the session failed to apply one of its events"
                    .to_owned(),
            },
        }
    }
}

/// What the runtime and its run tasks share.
struct Shared {
    preparer: Arc<dyn AgentPreparer>,
    run_store: Arc<dyn RunStore>,
    journal_store: Arc<dyn JournalStore>,
    skill_store: Arc<dyn SkillInvocationStore>,
    pending_approvals: PendingApprovals,
    sessions: Mutex<HashMap<SessionId, Arc<SessionRecord>>>,
    runs: RwLock<HashMap<RunId, Arc<RunRecord>>>,
    /// How many runs are going: live, admitted to queue, or queued.
    live_runs: tokio::sync::watch::Sender<usize>,
    /// Guards finding or adding a session and claiming it for a run.
    admission: Mutex<()>,
    /// How long an ended run stays held.
    retention: Duration,
    draining: AtomicBool,
    /// The signal that the runtime has shut down.
    shut_down: CancellationToken,
    /// The task that does the async work a `Drop` cannot.
    recorder: OnceLock<recorder::Recorder>,
    /// The broadcasts of the events the runtime's journals record.
    broadcasts: Broadcasts,
    /// The broadcast of what the runtime tells an operator.
    operator_events: OperatorBroadcast,
    /// The key claim tokens are hashed under.
    claim_key: ClaimKey,
    /// The sessions closed for the rest of the process, each with why.
    closed_sessions: Mutex<HashMap<SessionId, ClosedSessionCause>>,
    /// The idempotency keys of starts not yet accepted or refused.
    idempotency_keys: IdempotencyKeyReservations,
    /// The sessions this process has opened.
    sessions_this_process_opened: Mutex<HashSet<SessionId>>,
    /// The sessions whose journal is being opened, each with the signal that
    /// its opening is over.
    sessions_being_opened: Mutex<HashMap<SessionId, CancellationToken>>,
    /// Where the next run completed panics while it is completed.
    #[cfg(test)]
    next_completion_panic: Mutex<Option<CompletionPanicPoint>>,
    /// The events that applying to their session's line of runs panics on.
    #[cfg(test)]
    run_queue_panics_on: Mutex<Option<EventCheck>>,
}

/// A test's check of an event.
#[cfg(test)]
type EventCheck = fn(&SessionEvent) -> bool;

/// Where a test asks a run's completion to panic.
#[cfg(test)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum CompletionPanicPoint {
    /// Before the run's session is freed.
    BeforeFree,
    /// Once the run's session is freed and handed on.
    AfterFree,
    /// While the session is handed to a queued run with no task.
    InHandoff,
}

impl AgentRuntime {
    /// A runtime preparing agents through `preparer`, keeping sessions and
    /// runs in `stores`, and holding each run for [`DEFAULT_RETENTION`] after
    /// it ends.
    pub fn new(preparer: RigBuilderPreparer, stores: RuntimeStores) -> Self {
        Self::with_retention(preparer, stores, DEFAULT_RETENTION)
    }

    /// [`new`](Self::new), holding each run for `retention` after it ends.
    pub fn with_retention(
        preparer: RigBuilderPreparer,
        stores: RuntimeStores,
        retention: Duration,
    ) -> Self {
        let pending_approvals = preparer.pending_approvals().clone();
        Self::with_preparer(Arc::new(preparer), stores, pending_approvals, retention)
    }

    pub(crate) fn with_preparer(
        preparer: Arc<dyn AgentPreparer>,
        stores: RuntimeStores,
        pending_approvals: PendingApprovals,
        retention: Duration,
    ) -> Self {
        Self {
            shared: Arc::new(Shared {
                preparer,
                run_store: stores.runs,
                journal_store: stores.journals,
                skill_store: stores.skills,
                pending_approvals,
                sessions: Mutex::new(HashMap::new()),
                runs: RwLock::new(HashMap::new()),
                live_runs: tokio::sync::watch::Sender::new(0),
                admission: Mutex::new(()),
                retention,
                draining: AtomicBool::new(false),
                shut_down: CancellationToken::new(),
                recorder: OnceLock::new(),
                broadcasts: Broadcasts::new(),
                operator_events: OperatorBroadcast::new(),
                claim_key: ClaimKey::new(),
                closed_sessions: Mutex::new(HashMap::new()),
                idempotency_keys: IdempotencyKeyReservations::default(),
                sessions_this_process_opened: Mutex::new(HashSet::new()),
                sessions_being_opened: Mutex::new(HashMap::new()),
                #[cfg(test)]
                next_completion_panic: Mutex::new(None),
                #[cfg(test)]
                run_queue_panics_on: Mutex::new(None),
            }),
        }
    }

    /// A runtime that gets each run's agent from `agents` instead of building
    /// it from `configs`. It is for tests that drive the runtime with a
    /// scripted agent.
    ///
    /// `agents` is given the resolved config and the run's id. It returns the
    /// agent for the run and the agent its events are attributed to, or the
    /// error that preparing the agent would have failed with. Agent names
    /// resolve as they do in [`RigBuilderPreparer`]. Approvals are kept in
    /// memory, and ended runs are held for [`DEFAULT_RETENTION`].
    #[cfg(feature = "test-support")]
    pub fn over_agents<F>(
        configs: Arc<Vec<Config>>,
        default_agent: Option<String>,
        stores: RuntimeStores,
        agents: F,
    ) -> Self
    where
        F: Fn(&Config, RunId) -> Result<AgentForRun, crate::error::BuilderError>
            + Send
            + Sync
            + 'static,
    {
        let preparer = prepare::AgentFactoryPreparer::new(configs, default_agent, Box::new(agents));
        Self::with_preparer(
            Arc::new(preparer),
            stores,
            PendingApprovals::new(),
            DEFAULT_RETENTION,
        )
    }

    /// Starts a run and returns its id as soon as the run is admitted. The
    /// run's task journals the run's `Accepted` first, which gives the run
    /// its facts, in [`RunStatus::Preparing`], and its row in the run store.
    /// It then prepares the agent and streams the run; `Started` follows on
    /// the session's journal once it is streaming.
    ///
    /// A start that names no agent runs the default agent. A fresh start
    /// gets a new session. A session runs one run at a time, so a start on a
    /// named session with a run going or waiting is refused with that run's
    /// id, unless it asks to queue ([`StartRun::when_busy`]). Then it is
    /// queued behind the session's runs once its `Accepted` lands, and its
    /// facts read [`RunStatus::Queued`] until its turn comes. A queued run
    /// starts with the history its start gave, then the prompt and answer of
    /// each run that ended while it waited (see `history::queued_run_input`).
    /// A run whose history comes from the session
    /// ([`RunHistory::FromSession`]) starts with the history the session's
    /// journal holds when it starts (see `history::history_from_session_events`).
    /// A start on a conversation's lane cannot queue
    /// ([`StartError::QueueOnLane`]). The agent may change from one run to
    /// the next.
    ///
    /// With [`StartRun::fail_on_agent_mismatch`] set, a start on a named
    /// session is refused with [`StartError::SessionAgentMismatch`] if the
    /// session's last accepted run used a different agent. This check comes
    /// before the busy check. If the live run hasn't been accepted yet, we
    /// don't know its agent, so the start is refused as busy instead. A
    /// session with no accepted run accepts any agent. The last accepted
    /// run is looked up only in the run store and in the session held in
    /// memory, so a run from before a restart, one the run store no longer
    /// holds, or one that ran and was let go while this start was being
    /// admitted, is not compared and the start is accepted.
    ///
    /// A start on a conversation takes one of its lanes, picked by
    /// `Shared::admit_lane`. Once [`drain`](Self::drain) has begun, every
    /// start is refused.
    pub async fn start(&self, start: StartRun) -> Result<RunId, StartError> {
        let launched = self
            .launch(start, AcceptedClaimCheck::Skipped, None, |_, _| Ok(()))
            .await?;
        Ok(launched.record.id)
    }

    /// Starts a run like [`start`](Self::start), but waits until the run's
    /// `Accepted` event is journaled and then returns its snapshot. Once
    /// this returns, the run can be read and its events followed.
    ///
    /// The start waits until it is decided how the run's `Accepted` came out
    /// (see `RunRecord::decide_accepted_outcome`). If the run is never
    /// accepted, the start fails with the refusal that outcome carries (see
    /// `Refused::of_run_never_accepted`). The wait also ends if a drain lets
    /// the run go.
    ///
    /// A session with a claim refuses the start unless the start presents
    /// the claim's token ([`StartRun::claim_token`]). This run has no
    /// observer, so on a claimed session it would otherwise run under
    /// someone else's claim. A token presented on a session with no claim
    /// changes nothing, and the start takes no claim. The claim is checked
    /// only at the run's `Accepted` (see `task::accept`), so a start
    /// admitted on a claimed session makes the session busy until its turn
    /// in the session's line comes.
    ///
    /// A start with an idempotency key ([`StartRun::idempotency_key`]) that
    /// the run store holds a run for answers with that run as it reads now,
    /// [`AcceptedStart::FoundByKey`], and starts nothing, whatever else the
    /// start asks for and however the run stands: preparing, queued,
    /// running or ended. Otherwise the run it starts records the key in its
    /// `Accepted`. The run store finds a run by its key for as long as it
    /// holds the run, so after a restart, or once the store has let an ended
    /// run go, the key starts a new run. See
    /// [`run_for_key_or_reservation`](Self::run_for_key_or_reservation) for
    /// two starts with one key at once.
    ///
    /// If the caller stops waiting, the run keeps going. Nothing is
    /// watching it, so there is nobody to stop it for.
    pub async fn start_accepted(&self, mut start: StartRun) -> Result<AcceptedStart, StartError> {
        let reservation = match start.idempotency_key.take() {
            None => None,
            Some(key) => match self.run_for_key_or_reservation(&key).await? {
                RunForKey::Found(snapshot) => return Ok(AcceptedStart::FoundByKey(*snapshot)),
                RunForKey::NoneYet(reservation) => Some(reservation),
            },
        };
        let presented = start
            .claim_token
            .as_ref()
            .map(|token| self.shared.claim_key.hash(token));
        let Launched { record, .. } = self
            .launch(
                start,
                AcceptedClaimCheck::AgainstToken(presented),
                reservation,
                |_, _| Ok(()),
            )
            .await?;
        // A drain can let the run go before its `Accepted` outcome is
        // decided, and then it never is. So stop waiting at shutdown too. A
        // queued run's `Queued` is appended in the same turn as its
        // `Accepted`, and the outcome is decided once both are appended, so
        // the snapshot then shows the run queued.
        let outcome = tokio::select! {
            biased;
            outcome = record.accepted_outcome_decided() => Some(outcome),
            () = self.shared.shut_down.cancelled() => record.accepted_outcome(),
        };
        let refused = match outcome.as_deref() {
            Some(AcceptedOutcome::Landed) => {
                return match self.snapshot_from_record(&record) {
                    Some(snapshot) => Ok(AcceptedStart::Started(snapshot)),
                    None => Err(StartError::FailedAfterAccepted {
                        run: record.id,
                        failure: FailureAfterAccepted::FactsUnread,
                    }),
                };
            }
            Some(outcome) => Refused::of_run_never_accepted(outcome, record.id),
            None => Refused::ShuttingDown,
        };
        Err(refused.into())
    }

    /// The run the run store holds for the given idempotency key, or, when
    /// it holds none, this start's reservation of the key.
    ///
    /// The key is reserved before the run store is asked, so two starts with
    /// one key never both find no run and both start one. A start that finds
    /// the key reserved waits until the start holding it lets it go: once
    /// that start's run is accepted, the run store holds the key and this
    /// start answers with that run; once that start is refused, nothing
    /// holds the key and this start goes on as a start of its own. The wait
    /// ends with [`StartError::ShuttingDown`] at shutdown.
    async fn run_for_key_or_reservation(
        &self,
        key: &IdempotencyKey,
    ) -> Result<RunForKey, StartError> {
        loop {
            let reservation = match self.shared.idempotency_keys.reserve(key) {
                Ok(reservation) => reservation,
                Err(another_start) => {
                    tokio::select! {
                        () = another_start.let_go() => continue,
                        () = self.shared.shut_down.cancelled() => {
                            return Err(StartError::ShuttingDown);
                        }
                    }
                }
            };
            let Some(facts) = self.shared.run_store.run_with_idempotency_key(key).await? else {
                return Ok(RunForKey::NoneYet(reservation));
            };
            // The store can let the run go between the two reads, and then
            // the key belongs to no run.
            return Ok(match self.run(&facts.run().run_id).await? {
                Some(snapshot) => RunForKey::Found(Box::new(snapshot)),
                None => RunForKey::NoneYet(reservation),
            });
        }
    }

    /// Starts a run as [`start`](Self::start) does, attaches an observer as
    /// `how` says to the session the run is on, and returns the run's id,
    /// its session, and the observer's subscription.
    ///
    /// The observer joins the session's observers when its attach event
    /// lands, as for [`attach`](Self::attach). The event has the run's id,
    /// and on the session's stream it comes after the run's `Accepted` and
    /// before its `Started`.
    ///
    /// A claiming observer's token is checked twice, each time at its
    /// write's turn: the run's `Accepted` is checked against it (see
    /// `task::accept`), and the attach event is checked as any attach is.
    /// A claim held with another token refuses the start with the id of
    /// that claim's oldest holder. A collecting observer's start is not
    /// checked against the claim. A refused start does not try another
    /// lane.
    ///
    /// If the run is never accepted, the start fails with the refusal its
    /// `Accepted` outcome carries (see `Refused::of_run_never_accepted`).
    /// If the attach event cannot be written, or the caller stops waiting
    /// for it, the start fails too, and `Registered`'s `Drop` stops its run.
    /// Once the run's `Accepted` has landed, that failure is
    /// [`StartError::FailedAfterAccepted`], since the run was admitted.
    pub async fn start_attached(
        &self,
        start: StartRun,
        how: Attach,
    ) -> Result<Admitted, StartError> {
        let observer = AttachingObserver::new(&how, &self.shared.claim_key);
        let claim_check = match observer.claim_token_hash {
            Some(hash) => AcceptedClaimCheck::AgainstToken(Some(hash)),
            None => AcceptedClaimCheck::Skipped,
        };
        let claiming = observer.claim_token_hash.is_some();
        let Launched {
            record,
            session,
            run_session,
            joined: place,
        } = self
            .launch(start, claim_check, None, |_, session| {
                Ok(session
                    .journal
                    .reserve_place_for(PlaceLabel::Attach { claiming }, true))
            })
            .await?;
        let run = record.id;
        record.set_attach_of_start(place.outcome());
        let accepted = Arc::clone(&record);
        let registered = Registered {
            shared: Arc::clone(&self.shared),
            record: session,
            place: Some(place),
            observer: observer.observer.clone(),
            run: Some(AttachedRun::StartedWith(record)),
            attach_event: AttachEvent::NotAppended,
        };
        let subscription = match registered.write_attach(observer, how.from).await {
            Ok(subscription) => subscription,
            // Once the run's `Accepted` has landed, the run was admitted,
            // whatever became of the attach after it.
            Err(refused) => {
                return Err(match accepted.accepted_outcome().as_deref() {
                    Some(AcceptedOutcome::Landed) => StartError::FailedAfterAccepted {
                        run,
                        failure: FailureAfterAccepted::AttachRefused(refused.into()),
                    },
                    _ => refused.into(),
                });
            }
        };
        Ok(Admitted {
            run,
            session: run_session,
            subscription,
        })
    }

    /// Admits `start` on the session its target resolves to, holds a record
    /// of the run as the session's live run, and spawns its task, all under
    /// one hold of `admission`.
    ///
    /// `join` runs with the session's state locked, after the check for a
    /// live run and before the run is recorded, so anything it adds to the
    /// session is there before the run. If `join` returns an error, the start
    /// is refused with it.
    ///
    /// The runtime's recorder is started first. So it is running before any
    /// run starts, and a run's stop always has a recorder to write it.
    async fn launch<T>(
        &self,
        start: StartRun,
        claim_check: AcceptedClaimCheck,
        idempotency_key: Option<IdempotencyKeyReservation>,
        join: impl FnOnce(&mut SessionState, &SessionRecord) -> Result<T, StartError>,
    ) -> Result<Launched<T>, StartError> {
        self.shared.start_recorder();
        if start.when_busy == WhenBusy::Queue
            && matches!(start.target, RunTarget::Conversation { .. })
        {
            return Err(StartError::QueueOnLane);
        }
        let config = self.shared.preparer.config(start.agent.as_deref())?;
        if !honours(&config, start.liveness) {
            return Err(StartError::PolicyUnsupported {
                policy: start.liveness.policy,
                agent: config.agent_id().to_owned(),
            });
        }
        // Before the session is admitted, so a start whose servers the agent
        // does not connect opens no session, creates no run and dials
        // nothing.
        start.mcp_servers.check_allowed_for(&config)?;

        // With `fail_on_agent_mismatch`, check the agent before admitting
        // the session, so a refused start opens no session and creates no
        // run.
        //
        // The session in memory is read after the run store and wins when
        // it knows the agent: the projection writes the store before it
        // publishes to memory, so memory is never older. The store answers
        // for a session the runtime doesn't hold, or holds with no accepted
        // run. A live run that isn't accepted yet is reported as busy, as
        // the locked check below reports it.
        //
        // Fresh sessions have no runs, and a start on a conversation takes
        // whichever of its lanes is free, whatever agent ran there before,
        // so neither is checked.
        let session_to_check = match &start.target {
            RunTarget::Session(id) if start.fail_on_agent_mismatch => Some(id),
            RunTarget::Session(_) | RunTarget::Fresh | RunTarget::Conversation { .. } => None,
        };
        if let Some(id) = session_to_check {
            let filter = SessionFilter {
                session: Some(id.clone()),
                limit: 1,
                ..SessionFilter::default()
            };
            let newest = self.shared.run_store.newest_per_session(&filter).await?;
            let held_session = self.shared.lock_sessions().get(id).cloned();
            let in_memory = held_session.map_or(SessionAgentInMemory::Unknown, |session| {
                SessionAgentInMemory::of(&session.lock())
            });
            let session_agent = match in_memory {
                SessionAgentInMemory::LiveRunNotAccepted(live) => {
                    return Err(StartError::RunInProgress(live));
                }
                SessionAgentInMemory::Agent(agent) => Some(agent),
                SessionAgentInMemory::Unknown => {
                    newest.first().map(|row| row.newest().run().agent.clone())
                }
            };
            match_session_agent(id, session_agent.as_deref(), config.agent_id())?;
        }

        // `admission` is held from here until the run's task is spawned, so
        // two starts on one session cannot both find it idle. Nothing below
        // awaits before the spawn. So a caller that drops this future cannot
        // leave the session holding a run that no task will finish.
        let (_admitted, session, run_session) = match &start.target {
            RunTarget::Fresh => {
                let id = SessionId::mint();
                let (admitted, session) = self.shared.admit(&id).await?;
                (admitted, session, RunSession::Plain(id))
            }
            // The id is admitted as it is, even when it is a lane's session
            // id. The run then runs on that lane's session, but its facts
            // record a plain session, with no lane.
            RunTarget::Session(id) => {
                let (admitted, session) = self.shared.admit(id).await?;
                (admitted, session, RunSession::Plain(id.clone()))
            }
            RunTarget::Conversation { chat } => {
                let conversation = Conversation::new(chat.clone());
                let (admitted, session, lane) = self.shared.admit_lane(&conversation).await?;
                (admitted, session, RunSession::Lane(lane))
            }
        };
        let run_id = RunId::mint();
        let (record, joined, turn_for_accepted) = {
            let mut state = session.lock();
            // Check again under the lock, in case a run was accepted after
            // the check above. This comes before the busy check, so a wrong
            // agent gets the same error whether or not the session is busy.
            // A live run that isn't accepted yet has no agent to compare.
            if let Some(id) = session_to_check {
                let session_agent = match SessionAgentInMemory::of(&state) {
                    SessionAgentInMemory::Agent(agent) => Some(agent),
                    SessionAgentInMemory::LiveRunNotAccepted(_) | SessionAgentInMemory::Unknown => {
                        None
                    }
                };
                match_session_agent(id, session_agent.as_deref(), config.agent_id())?;
            }
            // A busy session refuses the start, unless the start asked to
            // queue. A run admitted to queue is not the live run: its task
            // decides at its `Accepted` whether it waits (see
            // `task::accept`).
            let admitted_to_queue = match (state.run_making_it_busy(), start.when_busy) {
                (None, _) => false,
                (Some(busy_with), WhenBusy::Refuse) => {
                    return Err(StartError::RunInProgress(busy_with));
                }
                (Some(_), WhenBusy::Queue) => true,
            };
            // The run's place in the session's line comes before anything
            // `join` counts, so a claimed start's attach waits behind the
            // run's `Accepted` and not the other way round.
            let turn_for_accepted = TurnForAccepted {
                place: session
                    .journal
                    .reserve_place_for(PlaceLabel::Accepted, true),
                claim_check,
                idempotency_key,
            };
            let joined = join(&mut state, &session)?;
            let record = Arc::new(RunRecord::new(
                run_id,
                run_session.clone(),
                start.liveness,
                Arc::clone(&session.journal),
                turn_for_accepted.place.outcome(),
                Arc::downgrade(&self.shared),
            ));
            if admitted_to_queue {
                state.admitted_to_queue.push(Arc::clone(&record));
            } else {
                state.live = Some(Arc::clone(&record));
            }
            self.shared.live_runs.send_modify(|live| *live += 1);
            (record, joined, turn_for_accepted)
        };
        self.shared
            .runs
            .write()
            .unwrap_or_else(PoisonError::into_inner)
            .insert(run_id, Arc::clone(&record));

        // The task prepares the agent under the caller's span.
        let task = tokio::spawn(task::run(
            Arc::clone(&self.shared),
            Arc::clone(&session),
            Arc::clone(&record),
            config,
            start,
            turn_for_accepted,
            tracing::Span::current(),
        ));
        record.hold_task(task);
        Ok(Launched {
            record,
            session,
            run_session,
            joined,
        })
    }

    /// Stops the run and returns whether it was stopped, without waiting for
    /// the journal. Returns `false` for a run that has ended or that this
    /// process does not hold. The run's first stop is journaled as its
    /// `StopRequested`, after its `Accepted` and before its ending, and the
    /// run's task writes the `Cancelled` ending. Both carry the first stop's
    /// cause and reason.
    pub fn cancel(&self, run: &RunId, cause: CancelCause, reason: Option<String>) -> bool {
        self.shared
            .run(run)
            .is_some_and(|record| record.stop(cause, reason))
    }

    /// Follows the activity of `run`, or `None` for a run this process does
    /// not hold.
    pub fn activity(&self, run: &RunId) -> Option<RunActivity> {
        self.shared.run(run).map(|record| record.activity())
    }

    /// Follows the given run on the given subscription to the run's
    /// session: the session's recorded events, in order, then how the run
    /// ended. The stream holds the subscription until it ends or is dropped,
    /// and either detaches the subscription's observer.
    ///
    /// For a run this process holds, the stream also reads the run's record
    /// and the refused tries of the journal the run was admitted on, from
    /// this call (see `follow::follow_run_record`). For any other run, the
    /// stream reads only the subscription (see
    /// `follow::follow_run_without_record`).
    pub fn follow_run(&self, run: &RunId, subscription: Subscription) -> FollowedRun {
        FollowedRun::new(*run, subscription, self.shared.run(run))
    }

    /// Shuts the runtime down, in four steps:
    ///
    /// 1. Refuses every later start with [`StartError::ShuttingDown`].
    /// 2. Stops every live run for [`CancelCause::Shutdown`], and waits
    ///    up to `grace` for them to end.
    /// 3. Abandons any run still going: aborts its task and writes its
    ///    `Cancelled` ending for it. These endings, and the endings that runs
    ///    were already writing, get one more `grace` in total to be written,
    ///    however often the journal refuses them in that time. A warning
    ///    lists each run whose ending is not in the journal by then.
    /// 4. Lets go of every run and session, and the sessions' journals with
    ///    them. Nothing starts after a drain, so nothing needs them. Aborts
    ///    every run's task, which stops the retries of any ending still
    ///    being written, so those runs are let go without the rest of their
    ///    endings. An append that already holds a journal's lock still
    ///    finishes (see
    ///    [`AppendPermit::append`](crate::journal::AppendPermit::append)).
    ///    Also stops the recorder and cancels `shut_down`, so no attach,
    ///    detach or stop still being written keeps a journal alive past the
    ///    drain.
    pub async fn drain(&self, grace: Duration) {
        let live: Vec<Arc<RunRecord>> = {
            // With the admission lock held, every start has either finished
            // admitting its run, which is then stopped below, or will see
            // `draining` and be refused.
            let _admitted = self.shared.lock_admission();
            self.shared.draining.store(true, Ordering::Release);
            self.shared
                .runs
                .read()
                .unwrap_or_else(PoisonError::into_inner)
                .values()
                .filter(|record| !record.is_settled())
                .cloned()
                .collect()
        };
        for record in &live {
            record.stop(CancelCause::Shutdown, None);
        }
        if tokio::time::timeout(grace, all_settled(&live))
            .await
            .is_err()
        {
            tracing::warn!(
                ?grace,
                "runs were still going when the shutdown grace period ran out; abandoning them"
            );
        }

        let mut taken = Vec::new();
        let mut abandoned = Vec::new();
        for record in live.iter().filter(|record| !record.is_settled()) {
            match record.abandon() {
                Abandon::Taken => taken.push(Arc::clone(record)),
                Abandon::Abandoned(task) => abandoned.push((Arc::clone(record), task)),
            }
        }
        // One more grace period covers both the endings written here and the
        // ones runs are already writing, so a stalled store cannot hold up
        // shutdown for longer than that.
        let written =
            futures::future::join_all(abandoned.into_iter().map(|(record, task)| async move {
                if let Some(task) = task {
                    let _ = task.await;
                }
                let session_id = record.session().id();
                let session = self.shared.lock_sessions().get(&session_id).cloned();
                if let Some(session) = session {
                    task::end_abandoned(&self.shared, &session, &record).await;
                }
            }));
        // Every session's writer, those with no run among them, gets the
        // same grace to write what it owes.
        let sessions: Vec<Arc<SessionRecord>> =
            self.shared.lock_sessions().values().cloned().collect();
        let writers_emptied = futures::future::join_all(
            sessions
                .iter()
                .map(|session| session.journal.writes_emptied()),
        );
        let endings = futures::future::join3(written, all_settled(&taken), writers_emptied);
        if tokio::time::timeout(grace, endings).await.is_err() {
            // A run settles only once the work after its ending is done, so a
            // run that has not settled may have its ending in the journal
            // already. Its facts say whether: the journal's projection applies
            // the terminal event to them.
            let runs_without_endings = live
                .iter()
                .filter(|record| {
                    !record.is_settled()
                        && !record
                            .facts()
                            .is_some_and(|facts| facts.run().status.is_terminal())
                })
                .map(|record| record.id.to_string())
                .collect::<Vec<_>>()
                .join(", ");
            tracing::warn!(
                ?grace,
                %runs_without_endings,
                "runs were still ending when the shutdown grace period ran out; letting them go"
            );
        }

        seal_writers(&sessions, grace.min(SEAL_WAIT)).await;

        let runs = std::mem::take(
            &mut *self
                .shared
                .runs
                .write()
                .unwrap_or_else(PoisonError::into_inner),
        );
        for record in runs.values() {
            record.abort_task();
        }
        self.shared.stop_recorder();
        self.shared.shut_down.cancel();
        self.shared.lock_sessions().clear();
    }

    /// Resolves once no run is live on this runtime, meaning no session has
    /// a run preparing, streaming or writing its ending, or once a drain has
    /// let every run go. A run stops being live when its session is freed
    /// after its ending. That waits until the journal has taken the ending,
    /// or until the journal is fenced (two writers detected), which stops
    /// every run of the session (see `Shared::end_ownership`). See
    /// `task::complete_recorded_run`.
    pub async fn idle(&self) {
        let mut live = self.shared.live_runs.subscribe();
        tokio::select! {
            _ = live.wait_for(|live| *live == 0) => {}
            () = self.shared.shut_down.cancelled() => {}
        }
    }

    /// The lifecycle events of every session this runtime holds, from now
    /// on, in the order each session's journal recorded them. Events of two
    /// sessions come in the order they were recorded, which their numbers
    /// do not show, since each session numbers its own events.
    ///
    /// Reading registers no observer and writes nothing to any journal. A
    /// reader that falls behind by more than [`LIFECYCLE_CAPACITY`] events
    /// gets [`BroadcastItem::ReaderFellBehind`] in place of the ones it
    /// missed.
    pub fn lifecycle_events(&self) -> BroadcastEvents {
        self.shared.broadcasts.lifecycle_events()
    }

    /// The events of every run on every session this runtime holds, from
    /// now on: agent and lifecycle events alike, each once the run's facts
    /// hold it. An event with no run id, such as an attach between runs, is
    /// not among them. Events of two sessions come in the order they were
    /// recorded, as [`lifecycle_events`](Self::lifecycle_events) gives them.
    ///
    /// Reading registers no observer and writes nothing to any journal. A
    /// reader that falls behind by more than [`RUN_EVENTS_CAPACITY`] events
    /// gets [`BroadcastItem::ReaderFellBehind`] in place of the ones it
    /// missed.
    pub fn events_of_every_run(&self) -> BroadcastEvents {
        self.shared.broadcasts.events_of_every_run()
    }

    /// What the runtime tells an operator from now on: each refused try of
    /// an event a session's journal keeps refusing, from the event's fifth
    /// try on, and each start refused before its run is admitted, as
    /// [`report_start_refused`](Self::report_start_refused) is told of it.
    /// None of it is journaled, and nothing is read from a store to send it.
    ///
    /// Reading registers no observer and writes nothing to any journal. A
    /// reader that falls behind by more than [`OPERATOR_EVENTS_CAPACITY`]
    /// events gets [`OperatorItem::ReaderFellBehind`] in place of the ones
    /// it missed.
    pub fn operator_events(&self) -> OperatorEvents {
        self.shared.operator_events.events()
    }

    /// Tells the operator events of a start refused before its run was
    /// admitted, and counts it. The runtime reports none itself: only the
    /// boundary that answers a start knows how it answered, so each one
    /// reports its own refusals here.
    pub fn report_start_refused(&self, refused: StartRefused) {
        self.shared.report_start_refused(refused);
    }

    /// Attaches an observer to `session` and returns its `Subscription`: the
    /// session's event stream, read from the cursor the observer asked for.
    /// A session this process does not hold is opened first.
    ///
    /// The subscription joins the stream before the attach is appended to
    /// it, so a subscriber starting live finds its own `ObserverAttached`
    /// among its first events. Attaches and detaches counted before it, and
    /// events the live run appends while it waits its turn, arrive ahead of
    /// it.
    ///
    /// What the observer declares applies to the session's live run, and to
    /// every run that starts while the observer stays attached, from when
    /// its attach event lands: the observer joins the session's observers
    /// then, and not before. The attach event waits for the live run's
    /// `Accepted` to be on the stream, and then has the run's id. A claim
    /// takes the session's claim when it has none, and joins it when it
    /// presents the claim's token. With another token it is refused with the
    /// id of the claim's oldest holder, and nothing is written. The claim is
    /// checked against the landed attaches with the journal's append lock
    /// held, and the attach event is appended under that same hold, so two
    /// claims with different tokens cannot both land. A claim lasts while
    /// any of its holders stays attached. Once [`drain`](Self::drain) has
    /// begun, every attach is refused.
    pub async fn attach(
        &self,
        session: &SessionId,
        how: Attach,
    ) -> Result<Subscription, AttachError> {
        let observer = AttachingObserver::new(&how, &self.shared.claim_key);
        self.shared.start_recorder();
        let registered = self.shared.register(session, &observer).await?;
        Ok(registered.write_attach(observer, how.from).await?)
    }

    /// How many observers `session` has, or `None` for a session this
    /// process does not hold.
    pub fn observer_counts(&self, session: &SessionId) -> Option<ObserverCounts> {
        let session = self.shared.lock_sessions().get(session).cloned()?;
        let counts = session.lock().observers.counts();
        Some(counts)
    }

    /// The oldest observer that holds the given session's claim, or `None`
    /// when the session has no claim or this process does not hold it.
    pub fn claimant(&self, session: &SessionId) -> Option<ObserverId> {
        let session = self.shared.lock_sessions().get(session).cloned()?;
        session.lock().observers.claimant().cloned()
    }

    /// The oldest observer that holds the given session's claim, when the
    /// claim is held with a token other than the given one: the observer
    /// that would refuse a claiming attach presenting it. `None` when the
    /// session has no claim, the token is the claim's, or this process does
    /// not hold the session. With no token given, any claim refuses.
    pub fn claimant_refusing(
        &self,
        session: &SessionId,
        token: Option<&ClaimToken>,
    ) -> Option<ObserverId> {
        let session = self.shared.lock_sessions().get(session).cloned()?;
        let presented = token.map(|token| self.shared.claim_key.hash(token));
        session
            .lock()
            .observers
            .claimant_refusing(presented.as_ref())
            .cloned()
    }

    /// The run's facts as its journaled events give them. `None` for a run
    /// this process does not hold, such as one it let go a retention window
    /// after it ended, and for a run whose `Accepted` is not yet journaled.
    pub fn facts(&self, run: &RunId) -> Option<RunFacts> {
        self.shared.run(run).and_then(|record| record.facts())
    }

    /// The given session's state, or `None` for a session this process does
    /// not hold. A session with a live run has that run's state. A session
    /// without one has its last run's state. [`AgentState::from_run`] works
    /// out either one. A live run with no facts yet, because its `Accepted`
    /// is not yet journaled, is `Preparing`. A session that has had no run
    /// is `Done`.
    ///
    /// A session this process no longer owns (see `Shared::end_ownership`)
    /// is `None` too, even while its record is held: the run that holds it
    /// on its stream never ended there, so neither its last run's state nor
    /// `Done` would be true.
    pub fn session_state(&self, session: &SessionId) -> Option<AgentState> {
        if !self.shared.owns_session(session) {
            return None;
        }
        let session = self.shared.lock_sessions().get(session).cloned()?;
        let state = session.lock();
        if let Some(live) = &state.live {
            let Some(facts) = live.facts() else {
                return Some(AgentState::Preparing);
            };
            let RunDetails {
                status,
                pending_approvals,
                ..
            } = facts.run();
            return Some(AgentState::from_run(*status, pending_approvals.clone()));
        }
        Some(match state.last_run {
            Some((_, status)) => AgentState::from_run(status, Vec::new()),
            None => AgentState::Done,
        })
    }

    /// The runs `filter` selects, read through the run store.
    pub async fn list(&self, filter: &RunFilter) -> Result<Vec<RunFacts>, SessionStoreError> {
        self.shared.run_store.list(filter).await
    }

    /// One page of the sessions the given query selects, in session-id
    /// order, read from the run store. One read of the store returns each
    /// session's newest run and the newest ended run before it. The read
    /// selects sessions by their newest run's agent, chat and status. The
    /// rows are cut to the page size, and `session_snapshot` builds each
    /// session from its row. When the store returned more rows than fit on
    /// the page, the page's `next` is its last session, and the next page
    /// starts after it. A session appears in this listing from the same
    /// point that [`session`](Self::session) can read it.
    pub async fn sessions(&self, query: &SessionQuery) -> Result<SessionPage, SessionStoreError> {
        let (statuses, pending_approval) = match query.state {
            None => (None, None),
            Some(AgentStateKind::Preparing) => {
                (Some(RunStatuses::just(RunStatus::Preparing)), None)
            }
            Some(AgentStateKind::Running) => (
                Some(RunStatuses::just(RunStatus::Running).and(RunStatus::Queued)),
                Some(false),
            ),
            Some(AgentStateKind::Blocked) => {
                (Some(RunStatuses::just(RunStatus::Running)), Some(true))
            }
            Some(AgentStateKind::Stopping) => (Some(RunStatuses::just(RunStatus::Stopping)), None),
            Some(AgentStateKind::Parked) => (Some(RunStatuses::just(RunStatus::Parked)), None),
            Some(AgentStateKind::Done) => (
                Some(
                    RunStatuses::just(RunStatus::Finished)
                        .and(RunStatus::Failed)
                        .and(RunStatus::Cancelled),
                ),
                None,
            ),
        };
        let filter = SessionFilter {
            session: None,
            chat: query.chat.clone(),
            agent: query.agent.clone(),
            statuses,
            pending_approval,
            limit: query.limit.get() + 1,
            after: query.after.clone(),
        };
        let mut rows = self.shared.run_store.newest_per_session(&filter).await?;
        let next = cut_to_page(&mut rows, query.limit, |row| row.newest().session_id());
        let mut sessions = Vec::with_capacity(rows.len());
        for row in rows {
            sessions.push(self.session_snapshot(row).await?);
        }
        Ok(SessionPage::new(sessions, next))
    }

    /// The session with the given id, from one read of the run store. The
    /// read returns the session's newest run and the newest ended run before
    /// it, and `session_snapshot` builds the session from them. `None` when
    /// the run store has no run of the session.
    ///
    /// A session can be read, and is listed, once its first run's
    /// `Accepted` is journaled. That event gives the run its row in the run
    /// store.
    pub async fn session(
        &self,
        id: &SessionId,
    ) -> Result<Option<SessionSnapshot>, SessionStoreError> {
        let filter = SessionFilter {
            session: Some(id.clone()),
            limit: 1,
            ..SessionFilter::default()
        };
        let row = self
            .shared
            .run_store
            .newest_per_session(&filter)
            .await?
            .pop();
        match row {
            Some(row) => Ok(Some(self.session_snapshot(row).await?)),
            None => Ok(None),
        }
    }

    /// The newest event on the given session's stream. `None` for a session
    /// that neither this process nor the journal store knows, and for one
    /// whose newest event the journal store no longer holds or cannot
    /// decode. The newest event's number comes from the session's journal
    /// when the runtime holds the session, and from the journal store when
    /// it does not. The event is then read from the journal store at that
    /// number. The run store is not used.
    pub async fn latest_event(
        &self,
        id: &SessionId,
    ) -> Result<Option<SessionEventRef>, SessionStoreError> {
        let open_session = self.shared.lock_sessions().get(id).cloned();
        let newest = match open_session {
            Some(session) => session.journal.latest(),
            None => self.shared.journal_store.latest(id).await?,
        };
        let event = self.event_from_journal_store(id, newest).await?;
        Ok(event.map(|event| SessionEventRef::from(event.as_ref())))
    }

    /// The event with the given number on the given session's stream, read
    /// from the journal store. `None` when no number is given, or when the
    /// journal store no longer holds the event or cannot decode it.
    async fn event_from_journal_store(
        &self,
        id: &SessionId,
        number: Option<SequenceNumber>,
    ) -> Result<Option<Arc<SessionEvent>>, SessionStoreError> {
        let Some(number) = number else {
            return Ok(None);
        };
        let entries = self
            .shared
            .journal_store
            .read(id, number, number, 1)
            .await?;
        Ok(entries.into_iter().find_map(|entry| match entry {
            JournalEntry::Event(event) => Some(event),
            JournalEntry::Undecodable { .. } => None,
        }))
    }

    /// The given event on the given session's stream, as the journal store
    /// holds it. The store is read only at the event's number. The entry
    /// there is the given event when its id matches the event's id.
    ///
    /// `None` when the store has a different event at that number, or none
    /// it can decode. That happens when the store dropped the event or
    /// forgot the session, when the stream was numbered from 1 again since,
    /// or when the event is another session's.
    ///
    /// The journal store keeps a session's entries whether or not this
    /// process holds the session, and the run store is not used. So a
    /// session whose runs the run store has dropped still has its events.
    pub async fn event_in_journal_store(
        &self,
        id: &SessionId,
        event: SessionEventRef,
    ) -> Result<Option<Arc<SessionEvent>>, SessionStoreError> {
        let stored = self.event_from_journal_store(id, Some(event.seq)).await?;
        Ok(stored.filter(|stored| stored.id == event.id))
    }

    /// The entry at the given event's place on the given session's stream,
    /// as the journal store holds it, when its id is the given event's id.
    /// An entry this binary cannot decode is matched by the id its stored
    /// form names, so a reader that was sent one can open after it.
    ///
    /// `None` in the cases [`AgentRuntime::event_in_journal_store`] gives,
    /// apart from an entry this binary cannot decode that has the given id.
    pub async fn entry_in_journal_store(
        &self,
        id: &SessionId,
        event: SessionEventRef,
    ) -> Result<Option<JournalEntry>, SessionStoreError> {
        let entries = self
            .shared
            .journal_store
            .read(id, event.seq, event.seq, 1)
            .await?;
        Ok(entries
            .into_iter()
            .find(|entry| entry.seq() == event.seq && entry.event_id() == Some(event.id)))
    }

    /// The run's events that a reader has not seen. They are the given
    /// range of the stream of the run's session, as
    /// [`RunSnapshot::events_after`] works it out for the run, less the
    /// events with no run id in it. The read registers no observer and
    /// writes nothing to the session's journal.
    /// So the reader is not counted among the session's observers, and
    /// reading never pushes the run's events out of a bounded journal.
    ///
    /// A range with a last event belongs to a run that has ended or to one
    /// this process does not hold. It is read from the journal store alone,
    /// from its start through that last event, and the read ends there. The
    /// read goes by sequence number. If the store starts numbering the
    /// session from 1 again during the read, as [`InMemoryJournalStore`]
    /// does with a session it forgot, the read returns events of the new
    /// numbering.
    ///
    /// A range with no last event belongs to a live run this process
    /// holds. The read follows the session's journal from the range's
    /// start, through `until_run_ends`, which also ends it when the run
    /// settles with no ending in its facts. The read does not keep the session
    /// held. The run keeps it held while the run is live, and the retention
    /// window keeps it held after the run ends. A reader that falls behind
    /// still reaches the run's ending after the runtime has let the session
    /// go. If the runtime has let the session go since the snapshot was
    /// taken, there is no journal to follow and nothing is read. That takes
    /// a drain, or the run's ending followed by its retention window.
    pub fn run_events(&self, run: &RunSnapshot, range: EventRange) -> JournalSubscription {
        let session = run.facts().session_id();
        if let Some(last) = range.to {
            return skip_events_with_no_run_id(journal::read_range_from_store(
                Arc::clone(&self.shared.journal_store),
                session,
                range.from,
                last.seq,
            ));
        }
        let Some(open_session) = self.shared.lock_sessions().get(&session).cloned() else {
            return Box::pin(futures::stream::empty());
        };
        let run_id = run.facts().run().run_id;
        // The runtime has let the record go only if the run's retention
        // window ended since the snapshot. The read then has no facts to
        // check a gap against, and no settling to watch.
        let record = self.shared.run(&run_id);
        skip_events_with_no_run_id(until_run_ends(
            open_session.journal.subscribe(range.from),
            run_id,
            record,
        ))
    }

    /// The snapshot of the session the given row describes. The row has the
    /// session's newest run, with its facts as last written to the run
    /// store, and the newest ended run before it.
    ///
    /// When the runtime holds the session, the session's observers and the
    /// number of its newest event are both read under one lock of the
    /// session. A session the runtime does not hold shows no observers, and
    /// the number of its newest event comes from the journal store. The
    /// event itself is then read from the journal store at that number.
    async fn session_snapshot(
        &self,
        row: SessionRuns,
    ) -> Result<SessionSnapshot, SessionStoreError> {
        let (newest, previous_ended) = row.into_parts();
        let id = newest.session_id();
        let open_session = self.shared.lock_sessions().get(&id).cloned();
        let (observers, newest_event_number) = match open_session {
            Some(session) => {
                let state = session.lock();
                (state.observers.counts(), session.journal.latest())
            }
            None => (
                ObserverCounts::default(),
                self.shared.journal_store.latest(&id).await?,
            ),
        };
        let latest_event = self
            .event_from_journal_store(&id, newest_event_number)
            .await?
            .map(|event| SessionEventRef::from(event.as_ref()));
        Ok(SessionSnapshot::of(
            newest,
            previous_ended,
            latest_event,
            observers,
        ))
    }

    /// One page of the runs the given query selects, in run-id order. The
    /// runs come from one listing of the run store, cut to the page size.
    /// When the store returned more runs than fit on the page, the page's
    /// `next` is its last run, and the next page starts after it. Every run
    /// on the page is shown as the run store has it, even one the runtime
    /// holds.
    pub async fn runs(&self, query: &RunQuery) -> Result<RunPage, SessionStoreError> {
        let filter = RunFilter {
            session: query.session.clone(),
            chat: query.chat.clone(),
            status: query.status,
            pending_approval: query.pending_approval,
            metadata: query.metadata.clone(),
            limit: query.limit.get() + 1,
            after: query.after,
        };
        let mut rows = self.shared.run_store.list(&filter).await?;
        let next = cut_to_page(&mut rows, query.limit, |facts| facts.run().run_id);
        let runs = rows
            .into_iter()
            .map(|facts| self.snapshot_from_store(facts))
            .collect();
        Ok(RunPage::new(runs, next))
    }

    /// The given run, read from its record while the runtime holds it and
    /// from the run store after that. `None` when neither has the run.
    ///
    /// A held run's record has no facts until the run is accepted. So the
    /// read waits until it is decided how the run's `Accepted` came out
    /// (see `RunRecord::decide_accepted_outcome`). If a drain lets
    /// everything go while the read is still waiting, the read is answered
    /// from the run store, since a run the drain let go before it settled
    /// may never have that decided.
    pub async fn run(&self, run: &RunId) -> Result<Option<RunSnapshot>, SessionStoreError> {
        if let Some(record) = self.shared.run(run) {
            tokio::select! {
                biased;
                _ = record.accepted_outcome_decided() => {}
                () = self.shared.shut_down.cancelled() => {}
            }
            if let Some(snapshot) = self.snapshot_from_record(&record) {
                return Ok(Some(snapshot));
            }
        }
        let facts = self.shared.run_store.get(run).await?;
        Ok(facts.map(|facts| self.snapshot_from_store(facts)))
    }

    /// The snapshot of a run the runtime holds, with its session's observers,
    /// or `None` while the run has no facts.
    fn snapshot_from_record(&self, record: &RunRecord) -> Option<RunSnapshot> {
        let observers = self
            .observer_counts(&record.session().id())
            .unwrap_or_default();
        RunSnapshot::from_record(record, observers)
    }

    /// The snapshot of a run read from the run store, with its session's
    /// observers.
    fn snapshot_from_store(&self, facts: RunFacts) -> RunSnapshot {
        let observers = self
            .observer_counts(&facts.session_id())
            .unwrap_or_default();
        RunSnapshot::from_store(facts, observers)
    }

    /// Stops the given run at once, as [`cancel`](Self::cancel) does, and
    /// returns the outcome:
    ///
    /// - [`StopOutcome::Stopping`] when the run took the stop. The run ends
    ///   with the first cause given, by this call or an earlier one.
    /// - [`StopOutcome::AlreadyEnded`] when the run refused the stop because
    ///   its stream had ended, or when the runtime does not hold the run and
    ///   the run store has it as ended. The run keeps the ending it has.
    /// - [`StopOutcome::StopNotRecorded`] or
    ///   [`StopOutcome::EndingNotRecorded`] when the run took the stop, or
    ///   had ended before it, and the journal store refused an owed event of
    ///   the run's session for now, which the session's writer tries again
    ///   until the store takes it. Also when a drain lets the run go first.
    /// - The store's error when it refused such an event with a refusal no
    ///   later try of the client's can get through. The session's writer
    ///   still tries the event every 5s until the store takes it.
    /// - [`StopOutcome::StopGivenUp`] or [`StopOutcome::EndingGivenUp`] when
    ///   the journal is fenced (two writers detected), or when the run
    ///   settles with facts that show neither the stop nor an ending.
    /// - [`StopOutcome::NotHere`] when the runtime does not hold the run and
    ///   the run store has no ended run with the given id, or when a run that
    ///   took the stop was never accepted.
    ///
    /// The outcome is read from the run's facts, which only recorded events
    /// change. When the run took the stop, the call returns once the facts
    /// show `Stopping` or an ending. They show `Stopping` once the first
    /// stop's `StopRequested` is recorded. So the snapshot, and any read
    /// after it, show the run stopping or the ending the stop caused. When
    /// the run refused the stop, the call returns once the facts show an
    /// ending, and the snapshot shows that ending.
    ///
    /// The call follows the session's refusals before it stops the run, so
    /// it misses none between the stop and its wait. It answers from a
    /// refused owed event, since the run's `StopRequested` and its ending
    /// wait behind it (see `refusal_a_stop_waits_on`). A refused write that
    /// is tried only once, such as an `Accepted`, holds up nothing.
    pub async fn stop(
        &self,
        run: &RunId,
        cause: CancelCause,
        reason: Option<String>,
    ) -> Result<StopOutcome, SessionStoreError> {
        if let Some(record) = self.shared.run(run) {
            let mut refusals = self
                .shared
                .lock_sessions()
                .get(&record.session().id())
                .map(|session| session.journal.refusals());
            let stop_taken = record.stop(cause, reason);
            let shows_the_answer = |facts: &RunFacts| {
                let status = facts.run().status;
                status.is_terminal() || (stop_taken && status == RunStatus::Stopping)
            };
            let wait_end = tokio::select! {
                biased;
                () = record.wait_for_facts_or_settling(shows_the_answer) => StopWaitEnd::FactsOrSettled,
                Some(refused) = refusal_a_stop_waits_on(&mut refusals, *run) => {
                    StopWaitEnd::Refused(refused.error)
                }
                () = self.shared.shut_down.cancelled() => StopWaitEnd::ShutDown,
            };
            if let Some(snapshot) = self
                .snapshot_from_record(&record)
                .filter(|snapshot| shows_the_answer(snapshot.facts()))
            {
                return Ok(if stop_taken {
                    StopOutcome::Stopping(snapshot)
                } else {
                    StopOutcome::AlreadyEnded(snapshot)
                });
            }
            let accepted = record.facts().is_some();
            let outcome = match (wait_end, accepted) {
                // The session's writer tries an owed event until the store
                // takes it, unless the journal is fenced (two writers
                // detected), so only a conflict gives the stop up. A
                // refusal no later try of a client can get through is the
                // store's error, though the writer goes on trying.
                (StopWaitEnd::Refused(error), _) => {
                    let fenced = matches!(error, SessionStoreError::Conflict { .. });
                    if !fenced && !error.can_land_later() {
                        return Err(error);
                    }
                    Some(match (stop_taken, fenced) {
                        (true, false) => StopOutcome::StopNotRecorded {
                            refusal: Some(error),
                        },
                        (true, true) => StopOutcome::StopGivenUp {
                            refusal: Some(error),
                        },
                        (false, false) => StopOutcome::EndingNotRecorded {
                            refusal: Some(error),
                        },
                        (false, true) => StopOutcome::EndingGivenUp {
                            refusal: Some(error),
                        },
                    })
                }
                (StopWaitEnd::ShutDown, true) if stop_taken => {
                    Some(StopOutcome::StopNotRecorded { refusal: None })
                }
                (StopWaitEnd::ShutDown, true) => {
                    Some(StopOutcome::EndingNotRecorded { refusal: None })
                }
                (StopWaitEnd::FactsOrSettled, true) if stop_taken => {
                    Some(StopOutcome::StopGivenUp { refusal: None })
                }
                (StopWaitEnd::FactsOrSettled, true) => {
                    Some(StopOutcome::EndingGivenUp { refusal: None })
                }
                // A run never accepted has nothing on the record to stop.
                (StopWaitEnd::ShutDown | StopWaitEnd::FactsOrSettled, false) if stop_taken => {
                    Some(StopOutcome::NotHere)
                }
                (StopWaitEnd::ShutDown | StopWaitEnd::FactsOrSettled, false) => None,
            };
            if let Some(outcome) = outcome {
                return Ok(outcome);
            }
        }
        Ok(match self.shared.run_store.get(run).await? {
            Some(facts) if facts.run().status.is_terminal() => {
                StopOutcome::AlreadyEnded(self.snapshot_from_store(facts))
            }
            Some(_) | None => StopOutcome::NotHere,
        })
    }
}

/// What ended a stop's wait for its answer.
enum StopWaitEnd {
    /// The run's facts showed the answer, or the run settled.
    FactsOrSettled,
    /// The journal store refused a write of the run's session.
    Refused(SessionStoreError),
    /// A drain let every run go.
    ShutDown,
}

/// The next refusal among the given ones that the given run's stop waits
/// on: a refused owed event, since the run's `StopRequested` and its ending
/// wait behind every such event in the session's order of writes, or a
/// refused write of the run's own closing readings or ending. Returns `None` at once
/// when there are no refusals to follow, or once the journal is gone.
async fn refusal_a_stop_waits_on(
    refusals: &mut Option<SessionRefusals>,
    run: RunId,
) -> Option<RefusedWrite> {
    let refusals = refusals.as_mut()?;
    loop {
        let refused = refusals.next().await?;
        let ending_of_the_run = refused.run_id == Some(run)
            && matches!(
                refused.kind,
                JournalEventKind::ClosingReading | JournalEventKind::Ending
            );
        if refused.kind.is_written_until_recorded() || ending_of_the_run {
            return Some(refused);
        }
    }
}

/// The given items of a session's stream without the events that have no
/// run id. An observer that attaches or detaches after a run's stream has
/// ended, and before the run's ending is written, writes such an event
/// among the run's events. Gaps and entries this binary cannot decode are
/// kept, since they are places in the stream.
fn skip_events_with_no_run_id(items: JournalSubscription) -> JournalSubscription {
    Box::pin(items.filter(|item| {
        std::future::ready(!matches!(item, JournalItem::Recorded(event) if event.run_id.is_none()))
    }))
}

/// The given items of a session's stream through the given run's terminal
/// event, which ends the stream. A gap that resumes past the run's last
/// event, as the run's facts give it, ends the stream too, after the gap:
/// the reader lost the run's ending in it, and nothing after it is the
/// run's.
///
/// The stream also ends, with nothing more, when the given run's record
/// settles while its facts hold no ending: the ending was given up, and
/// nothing more will be written for the run. The record is also read
/// before each wait, and the stream ends there once the reader has been
/// given the run's newest recorded event (see
/// `ending_given_up_and_run_read`), so items that keep coming do not hold
/// it open. When the facts hold the ending, the stream goes on until it
/// reads it.
fn until_run_ends(
    mut items: JournalSubscription,
    run: RunId,
    record: Option<Arc<RunRecord>>,
) -> JournalSubscription {
    Box::pin(async_stream::stream! {
        let mut watching_settling = record.is_some();
        // The first number the reader has not been given, once it has been
        // given an entry or a gap.
        let mut first_unread: Option<SequenceNumber> = None;
        loop {
            if watching_settling
                && record
                    .as_deref()
                    .is_some_and(|record| ending_given_up_and_run_read(record, first_unread))
            {
                break;
            }
            let wake = tokio::select! {
                biased;
                item = items.next() => RunReadWake::Item(item),
                () = settled(record.as_deref()), if watching_settling => RunReadWake::Settled,
            };
            let item = match wake {
                RunReadWake::Settled => {
                    watching_settling = false;
                    let ending_on_record = record.as_ref().and_then(|record| record.facts())
                        .is_some_and(|facts| facts.run().status.is_terminal());
                    if ending_on_record {
                        continue;
                    }
                    break;
                }
                RunReadWake::Item(None) => break,
                RunReadWake::Item(Some(item)) => item,
            };
            let ends_run = match &item {
                JournalItem::Recorded(event) => event.run_id == Some(run) && event.ends_run(),
                // The projection applies each of the run's events to its
                // facts before a later event reaches any reader, so an
                // ending this gap passed is already in them.
                JournalItem::Gap { resumed_at } => record
                    .as_ref()
                    .and_then(|record| record.facts())
                    .is_some_and(|facts| {
                        facts.run().status.is_terminal()
                            && facts.run().latest_event.seq < *resumed_at
                    }),
                JournalItem::Unknown { .. } | JournalItem::StoreUnreadable { .. } => false,
            };
            first_unread = match &item {
                JournalItem::Recorded(event) => Some(event.seq.next()),
                JournalItem::Unknown { seq, .. } => Some(seq.next()),
                JournalItem::Gap { resumed_at } => Some(*resumed_at),
                JournalItem::StoreUnreadable { .. } => first_unread,
            };
            yield item;
            if ends_run {
                break;
            }
        }
    })
}

/// Whether the given run's record has settled with no ending in its facts,
/// and a reader whose first unread number is the given one has been given
/// the run's newest recorded event. Nothing more is written for a settled
/// run, so such a reader has every recorded event of the run. A reader
/// given nothing yet has not been given it. A record with no facts has no
/// recorded event to give.
fn ending_given_up_and_run_read(record: &RunRecord, first_unread: Option<SequenceNumber>) -> bool {
    record.is_settled()
        && record.facts().is_none_or(|facts| {
            !facts.run().status.is_terminal()
                && first_unread
                    .is_some_and(|first_unread| first_unread > facts.run().latest_event.seq)
        })
}

/// What woke a read of a run's events.
enum RunReadWake {
    /// The session's next item, or its end.
    Item(Option<JournalItem>),
    /// The run's record settled.
    Settled,
}

/// Resolves once the given run's record settles. Never resolves without a
/// record.
async fn settled(record: Option<&RunRecord>) {
    match record {
        Some(record) => record.settled().await,
        None => std::future::pending().await,
    }
}

/// Cuts the given rows down to the given limit. When there were more rows
/// than the limit, returns the key of the last row kept, which the next
/// page starts after. Otherwise returns `None`.
fn cut_to_page<T, K>(rows: &mut Vec<T>, limit: PageLimit, key: impl FnOnce(&T) -> K) -> Option<K> {
    if rows.len() <= limit.get() {
        return None;
    }
    rows.truncate(limit.get());
    rows.last().map(key)
}

impl Shared {
    fn lock_admission(&self) -> MutexGuard<'_, ()> {
        self.admission
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
    }

    fn lock_sessions(&self) -> MutexGuard<'_, HashMap<SessionId, Arc<SessionRecord>>> {
        self.sessions.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn run(&self, run: &RunId) -> Option<Arc<RunRecord>> {
        self.runs
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .get(run)
            .cloned()
    }

    /// Gives a queued run with no task its task (see `task::run_queued`),
    /// unless the runtime has shut down, which has let every run go.
    fn spawn_queued(self: &Arc<Self>, session: &Arc<SessionRecord>, queued: task::QueuedStart) {
        if self.shut_down.is_cancelled() {
            return;
        }
        let record = Arc::clone(&queued.record);
        let task = tokio::spawn(task::run_queued(
            Arc::clone(self),
            Arc::clone(session),
            queued,
        ));
        record.hold_task(task);
    }

    /// Gives a stopped queued run that waits with no task its task, which
    /// ends it without `Started`. A run that is not waiting so changes
    /// nothing: its own task sees the stop.
    fn end_queued_run(self: &Arc<Self>, record: &RunRecord) {
        let session_id = record.session().id();
        let session = self.lock_sessions().get(&session_id).cloned();
        let Some(session) = session else {
            return;
        };
        let queued = session.lock().queued_starts.remove(&record.id);
        if let Some(queued) = queued {
            self.spawn_queued(&session, queued);
        }
    }

    /// Lets the ended run go once the retention window is over, on a task
    /// of its own, and the session too if it is then idle. The run was
    /// counted among the session's retained runs when its session was
    /// freed. A runtime that shuts down first has let every run go already,
    /// and the task ends with nothing done.
    fn retire_after_retention(self: &Arc<Self>, session: &Arc<SessionRecord>, record: &RunRecord) {
        let shared = Arc::clone(self);
        let session = Arc::clone(session);
        let run = record.id;
        tokio::spawn(async move {
            tokio::select! {
                () = tokio::time::sleep(shared.retention) => {}
                () = shared.shut_down.cancelled() => return,
            }
            let _admitted = shared.lock_admission();
            shared
                .runs
                .write()
                .unwrap_or_else(PoisonError::into_inner)
                .remove(&run);
            {
                let mut state = session.lock();
                state.retained = state.retained.saturating_sub(1);
            }
            shared.let_go_if_idle_admitted(&session);
        });
    }

    /// Lets the ended run go at once, with no retention window, and the
    /// session too if it is then idle.
    fn let_go_of_ended_run(&self, session: &Arc<SessionRecord>, record: &RunRecord) {
        let _admitted = self.lock_admission();
        self.runs
            .write()
            .unwrap_or_else(PoisonError::into_inner)
            .remove(&record.id);
        self.let_go_if_idle_admitted(session);
    }

    /// Panics when a test asked the next run completed to panic at the
    /// given point.
    #[cfg(test)]
    pub(super) fn panic_if_asked_in_completion(&self, point: CompletionPanicPoint) {
        let mut asked = self
            .next_completion_panic
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        if *asked == Some(point) {
            *asked = None;
            drop(asked);
            panic!("completing the run panicked, as the test asked");
        }
    }

    /// Panics when a test asked applying the given event to its session's
    /// line of runs to panic.
    #[cfg(test)]
    fn panic_if_asked_folding(&self, event: &SessionEvent) {
        let panics_on = *self
            .run_queue_panics_on
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        assert!(
            !panics_on.is_some_and(|panics_on| panics_on(event)),
            "applying the event to its session's line of runs panicked, as the test asked"
        );
    }

    /// Takes `admission`, then lets the session `id` go if the record this
    /// process holds for it is idle.
    fn let_go_if_idle(&self, id: &SessionId) {
        let _admitted = self.lock_admission();
        // Bound first, so the sessions lock is released before
        // `let_go_if_idle_admitted` takes it again.
        let current = self.lock_sessions().get(id).cloned();
        if let Some(current) = current {
            self.let_go_if_idle_admitted(&current);
        }
    }

    /// Removes the session if it is idle: it holds nothing (see
    /// `SessionRecord::holds_nothing_but_owed_writes`) and its journal's
    /// ordered writer owes no write. A session that holds nothing but writes
    /// its writer still owes is let go once the writer's line empties: the
    /// writer then calls this again (see `open_journal`). Its journal goes
    /// with it, which ends its subscriptions. The store keeps the session's
    /// events and newest sequence number, so a later start continues the
    /// sequence. Only this exact record is removed: if the
    /// session was let go and opened again since, the newer record stays.
    /// The caller holds `admission`.
    fn let_go_if_idle_admitted(&self, session: &Arc<SessionRecord>) {
        if !session.holds_nothing_but_owed_writes() {
            return;
        }
        if session.journal.owes_writes() {
            // Armed before the line is read again, so a line that empties
            // in between either calls the hook or is found empty below.
            session.journal.arm_line_emptied_hook();
            if session.journal.owes_writes() {
                return;
            }
        }
        let mut sessions = self.lock_sessions();
        if sessions
            .get(&session.id)
            .is_some_and(|open_session| Arc::ptr_eq(open_session, session))
        {
            sessions.remove(&session.id);
        }
    }

    /// Locks `admission` and returns the guard with the session `id`. Fails
    /// once a drain has begun, and for a session this process no longer
    /// owns, with the refusal that ended its ownership (see
    /// `end_ownership`), so such a session is never opened again.
    ///
    /// The session needs a journal when this process does not hold it.
    /// Opening a journal reads the store, so the lock is released while it
    /// opens. Otherwise a slow store would hold up a drain, and every start
    /// on other sessions.
    ///
    /// One opening of a session's journal runs at a time, on a task of its
    /// own that adds the session's record (see `begin_opening`). The start
    /// or attach that begins it waits, without the lock, for its outcome:
    /// once it has added the record, the start or attach begins again and
    /// finds the session, and a refusal refuses it. Another that needs the
    /// session meanwhile waits until that opening is over, and then begins
    /// again: it finds the session that opening added, or opens it itself
    /// when that opening failed. The wait ends at shutdown. A start or
    /// attach that goes away while it waits leaves the opening to run to its
    /// end.
    ///
    /// The first time this process opens a session whose journal holds
    /// events, the opening journals an `ObserversReset` before anything else
    /// (see `journal_observers_reset_on_first_opening`). If the store refuses
    /// it, the start or attach that began the opening is refused with the
    /// store's refusal and the session is not added. The next opening tries
    /// it again, unless the refusal was a conflict, which closes the session
    /// (see `end_ownership`).
    async fn admit(
        self: &Arc<Self>,
        id: &SessionId,
    ) -> Result<(MutexGuard<'_, ()>, Arc<SessionRecord>), Refused> {
        loop {
            let admitted = self.lock_admission();
            if self.draining.load(Ordering::Acquire) {
                return Err(Refused::ShuttingDown);
            }
            if let Some(refusal) = self.refusal_of_closed_session(id) {
                return Err(Refused::Store(refusal));
            }
            let held = self.lock_sessions().get(id).cloned();
            if let Some(session) = held {
                return Ok((admitted, session));
            }
            let opening = self.begin_opening(id);
            drop(admitted);
            match opening {
                SessionOpening::Begun { outcome } => match outcome.await {
                    Ok(Ok(())) => {}
                    Ok(Err(refused)) => return Err(refused),
                    Err(error) if error.is_panic() => std::panic::resume_unwind(error.into_panic()),
                    Err(_) => return Err(Refused::ShuttingDown),
                },
                SessionOpening::AlreadyUnderWay { over } => tokio::select! {
                    () = over.cancelled() => {}
                    () = self.shut_down.cancelled() => return Err(Refused::ShuttingDown),
                },
            }
        }
    }

    fn lock_closed_sessions(&self) -> MutexGuard<'_, HashMap<SessionId, ClosedSessionCause>> {
        self.closed_sessions
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
    }

    /// The refusal that ended this process's ownership of the session `id`,
    /// or `None` while this process owns it.
    fn refusal_of_closed_session(&self, id: &SessionId) -> Option<SessionStoreError> {
        self.lock_closed_sessions()
            .get(id)
            .map(ClosedSessionCause::refusal)
    }

    /// Whether this process owns the session `id`: `false` once its
    /// ownership has ended (see `end_ownership`), and `true` otherwise,
    /// whether or not this process holds the session.
    fn owns_session(&self, id: &SessionId) -> bool {
        !self.lock_closed_sessions().contains_key(id)
    }

    /// Ends this process's ownership of the session `id` for the given
    /// cause, the only two that end it:
    ///
    /// - A conflict fenced (two writers detected) the session's journal.
    ///   Another writer has appended to the session, and a newer number on
    ///   its journal would not show that this process owns it again: the
    ///   other writer may still be writing, or this process's own append
    ///   may have landed with its answer lost.
    /// - Applying an event the journal recorded to this process's view of
    ///   the session panicked. Its line of runs, its runs' facts and the
    ///   broadcasts may not hold the event, so nothing this process does
    ///   next on the session can be decided from them.
    ///
    /// So the session stays closed for the rest of the process, and a
    /// restart opens it again:
    ///
    /// - The session is kept among the closed sessions with the first cause.
    ///   Every later start and attach on it is refused with the cause's
    ///   refusal, whether or not this process still holds its record.
    /// - Every run the session holds is stopped with no `StopRequested`
    ///   (see `RunRecord::stop_unjournaled`): the live run, the runs admitted
    ///   to queue and the queued runs with no task. Each ends on its own task
    ///   and is let go without handing the session to the next run in its
    ///   journaled line (see `task::free`), with its ending written while
    ///   the journal takes appends, and nothing written once it is fenced
    ///   (two writers detected). The line is left as the journal holds it.
    /// - Its subscriptions end with a `JournalItem::StoreUnreadable` once
    ///   they have given the events recorded before the cause (see
    ///   `SessionJournal::close`): once the live run settles when there is
    ///   one, so a reader following it hears how it ended from its record
    ///   first (see `follow::final_items`), and at once otherwise.
    ///
    /// The session's journal calls this at the conflict, or at each panic,
    /// under its append lock, and only the first call does anything. It
    /// takes `admission`, so a start admitted on the session is either
    /// among the runs stopped here or refused at admission.
    fn end_ownership(&self, id: &SessionId, cause: ClosedSessionCause) {
        let _admitted = self.lock_admission();
        {
            let mut closed = self.lock_closed_sessions();
            if closed.contains_key(id) {
                return;
            }
            match &cause {
                ClosedSessionCause::ProjectionPanicked => {
                    tracing::error!(session_id = %id, "applying a recorded event to this process's view of the session panicked; this process no longer owns the session, stops its runs and takes no more starts or attaches on it");
                }
                ClosedSessionCause::OwnershipLost(conflict) => {
                    tracing::error!(session_id = %id, %conflict, "another writer appended to the session's journal; this process no longer owns the session, stops its runs and takes no more starts or attaches on it");
                }
            }
            closed.insert(id.clone(), cause);
        }
        let Some(session) = self.lock_sessions().get(id).cloned() else {
            return;
        };
        let (live, runs) = {
            let state = session.lock();
            let runs: Vec<Arc<RunRecord>> = state
                .live
                .iter()
                .chain(&state.admitted_to_queue)
                .cloned()
                .chain(
                    state
                        .queued_starts
                        .values()
                        .map(|queued| Arc::clone(&queued.record)),
                )
                .collect();
            (state.live.clone(), runs)
        };
        for run in &runs {
            run.stop_unjournaled(
                CancelCause::External,
                Some("this process no longer owns the run's session".to_owned()),
            );
        }
        match live.filter(|live| !live.is_settled()) {
            Some(live) => {
                let journal = Arc::clone(&session.journal);
                tokio::spawn(async move {
                    live.settled().await;
                    journal.close();
                });
            }
            None => session.journal.close(),
        }
    }
}

/// Why admitting a session, or writing an observer's attach, failed.
enum Refused {
    ShuttingDown,
    Store(SessionStoreError),
    /// The journal store refused a write while the attach waited for its
    /// turn.
    BehindRefusedWrite(SessionStoreError),
    /// The run started together with the attach ended before its
    /// `Accepted` was journaled, with no refusal from the journal store.
    RunEndedBeforeAccepted(RunId),
    /// The session's claim is held with another token. The id is the
    /// claim's oldest holder.
    AlreadyClaimed(ObserverId),
}

impl From<SessionStoreError> for Refused {
    fn from(error: SessionStoreError) -> Self {
        Self::Store(error)
    }
}

impl From<Refused> for StartError {
    fn from(refused: Refused) -> Self {
        match refused {
            Refused::ShuttingDown => Self::ShuttingDown,
            Refused::Store(error) => Self::Store(error),
            Refused::BehindRefusedWrite(refusal) => Self::BehindRefusedWrite { refusal },
            Refused::RunEndedBeforeAccepted(run) => Self::RunEndedBeforeAccepted { run },
            Refused::AlreadyClaimed(by) => Self::AlreadyClaimed { by },
        }
    }
}

impl From<Refused> for AttachError {
    fn from(refused: Refused) -> Self {
        match refused {
            Refused::ShuttingDown => Self::ShuttingDown,
            Refused::Store(error) => Self::Store(error),
            Refused::BehindRefusedWrite(refusal) => Self::BehindRefusedWrite { refusal },
            Refused::RunEndedBeforeAccepted(run) => Self::RunEndedBeforeAccepted { run },
            Refused::AlreadyClaimed(by) => Self::AlreadyClaimed { by },
        }
    }
}

/// What the run store holds for a start's idempotency key.
enum RunForKey {
    /// The run an earlier start with the key started, as it reads now.
    Found(Box<RunSnapshot>),
    /// No run yet, and this start's reservation of the key.
    NoneYet(IdempotencyKeyReservation),
}

/// A run [`AgentRuntime::launch`] admitted, with its task spawned.
struct Launched<T> {
    record: Arc<RunRecord>,
    session: Arc<SessionRecord>,
    run_session: RunSession,
    /// What the start's `join` returned.
    joined: T,
}

/// An observer whose attach is not yet on the session's stream, and so not
/// yet among the session's observers.
struct Registered {
    shared: Arc<Shared>,
    record: Arc<SessionRecord>,
    /// The attach's place in the session's order of writes, until it is
    /// filled.
    place: Option<ReservedPlace>,
    observer: Observer,
    /// The run that goes with the observer's attach.
    run: Option<AttachedRun>,
    /// Where the observer's attach event stands.
    attach_event: AttachEvent,
}

/// Where an observer's attach event stands on its session's stream.
enum AttachEvent {
    /// Not on the stream, and its place is not filled.
    NotAppended,
    /// Its place is filled, with whether the event lands, once that is
    /// known.
    Appending(WriteOutcome),
    /// On the session's stream.
    Journaled,
}

/// The run that goes with an observer's attach.
enum AttachedRun {
    /// The session's live run.
    Live(Arc<RunRecord>),
    /// The run started together with the observer.
    StartedWith(Arc<RunRecord>),
}

impl Registered {
    /// Waits until the run that goes with the attach is accepted or never
    /// will be. Then subscribes to the stream from the given cursor, appends
    /// the observer's attach event when its turn comes, and returns the
    /// subscription.
    ///
    /// The attach event has the run's id only when the run was accepted.
    /// When the run is never accepted, an attach started together with the
    /// run is refused, with the refusal the run's `Accepted` outcome carries
    /// (see `Refused::of_run_never_accepted`), and any other attach event is
    /// written with no run id. A drain that ends the wait of an attach
    /// started together with a run whose outcome is decided and is not
    /// accepted gets that same refusal, so a claim that refused the run is
    /// still answered as the claim.
    ///
    /// The observer's place in the session's order of writes is reserved at
    /// its registration, so an owed event ahead of it that the journal store
    /// refuses refuses the attach at once.
    ///
    /// When its turn comes, the attach holds the session's order of writes.
    /// A session this process no longer owns refuses it with the refusal
    /// that ended its ownership (see `Shared::end_ownership`). Otherwise it
    /// checks the claim as the session's observers hold it, and appends its
    /// event in that same turn, or is refused with
    /// [`Refused::AlreadyClaimed`] and writes nothing. The journal applies
    /// the landed event to the session's observers before the turn ends
    /// (see `ObserverProjection`), so the next attach's check sees it.
    async fn write_attach(
        mut self,
        attaching: AttachingObserver,
        from: Cursor,
    ) -> Result<Subscription, Refused> {
        let record = Arc::clone(&self.record);
        let shut_down = self.shared.shut_down.clone();
        let attached = attaching.attached_event();
        let write = async {
            let run_id = match &self.run {
                Some(AttachedRun::StartedWith(run)) => {
                    match &*run.accepted_outcome_decided().await {
                        AcceptedOutcome::Landed => Some(run.id),
                        outcome => return Err(Refused::of_run_never_accepted(outcome, run.id)),
                    }
                }
                Some(AttachedRun::Live(run)) => run.is_accepted().await.then_some(run.id),
                None => None,
            };
            // A live cursor is pinned to the journal's newest number, so the
            // subscription can tell which numbers it has passed. It is
            // pinned once the run is accepted, so a
            // subscription that starts live begins after the run's
            // `Accepted`.
            let from = match from {
                Cursor::Live => record.journal.latest().map_or(Cursor::Start, Cursor::After),
                from => from,
            };
            let events = record.journal.subscribe(from);
            // Wait for every place reserved before this one, so a claim
            // given up just before this attach shows on the stream first.
            // Once the place is filled, the writer settles it even if the
            // caller goes away, so `Drop` hands its outcome to the recorder.
            let place = self
                .place
                .take()
                .expect("the attach's place is filled once");
            self.attach_event = AttachEvent::Appending(place.outcome());
            let turn = match place.fill_in_turn().await {
                Ok(turn) => turn,
                Err(refusal) => {
                    self.attach_event = AttachEvent::NotAppended;
                    return Err(match refusal {
                        OneShotRefused::BehindRefusedWrite(refused) => {
                            Refused::BehindRefusedWrite(refused.error)
                        }
                        OneShotRefused::Refused(refused) => Refused::Store(refused.error),
                        OneShotRefused::EarlierWriteDidNotLand | OneShotRefused::ShuttingDown => {
                            Refused::ShuttingDown
                        }
                    });
                }
            };
            if let Some(refusal) = self.shared.refusal_of_closed_session(&record.id) {
                return Err(Refused::Store(refusal));
            }
            let refusing_claimant = record
                .lock()
                .observers
                .claimant_refusing_attach(&attaching)
                .cloned();
            if let Some(by) = refusing_claimant {
                return Err(Refused::AlreadyClaimed(by));
            }
            if let Err(refused) = turn
                .append(run_id, SessionEventPayload::Lifecycle(attached))
                .await
            {
                self.attach_event = AttachEvent::NotAppended;
                return Err(Refused::Store(refused.error));
            }
            Ok((events, from))
        };
        // An attach still writing when a drain has let everything go gives
        // up, so it does not keep the session's journal alive past shutdown.
        let written = tokio::select! {
            written = write => Some(written),
            () = shut_down.cancelled() => None,
        };
        let Some(written) = written else {
            return Err(match &self.run {
                Some(AttachedRun::StartedWith(run)) => match run.accepted_outcome().as_deref() {
                    Some(AcceptedOutcome::Landed) | None => Refused::ShuttingDown,
                    Some(outcome) => Refused::of_run_never_accepted(outcome, run.id),
                },
                Some(AttachedRun::Live(_)) | None => Refused::ShuttingDown,
            });
        };
        let (events, from) = written?;
        self.attach_event = AttachEvent::Journaled;
        let shared = Arc::downgrade(&self.shared);
        drop(self);
        Ok(Subscription::new(
            attaching.observer,
            events,
            from,
            &record,
            shared,
        ))
    }
}

impl Shared {
    /// Registers `observer` on the session `id`, opening the session when
    /// this process does not hold it, reserves its attach a place in the
    /// session's order of writes, and returns the guard that writes the
    /// attach event. The
    /// observer joins the session's observers only once that event lands,
    /// and its claim is checked only at its turn (see `write_attach`), so a
    /// detach counted before it has taken effect by then. Holds
    /// `admission` only while it does this, so an attach and a start cannot
    /// both open the session, and a stalled append afterwards holds up only
    /// this session. Until the guard is dropped, the session is not let go.
    async fn register(
        self: &Arc<Self>,
        id: &SessionId,
        attaching: &AttachingObserver,
    ) -> Result<Registered, AttachError> {
        let (_admitted, record) = self.admit(id).await?;
        let state = record.lock();
        let claiming = attaching.claim_token_hash.is_some();
        let place = record
            .journal
            .reserve_place_for(PlaceLabel::Attach { claiming }, true);
        // A run whose stream has ended is past what the observer declares.
        let live = state
            .live
            .as_ref()
            .filter(|live| live.stoppable())
            .map(Arc::clone);
        drop(state);
        Ok(Registered {
            shared: Arc::clone(self),
            record,
            place: Some(place),
            observer: attaching.observer.clone(),
            run: live.map(AttachedRun::Live),
            attach_event: AttachEvent::NotAppended,
        })
    }
}

impl Drop for Registered {
    /// Lets the attach's place go if it was never filled. If the attach
    /// event is not on the stream, it also stops the run started together
    /// with the attach.
    /// What it does with the observer depends on the attach event:
    ///
    /// - Not appended: the observer never joined the session's observers,
    ///   so nothing is written and no claim or run is touched. Lets the
    ///   session go if it holds nothing.
    /// - Its place filled: reserves the observer's detach a place after the
    ///   attach and hands the attach's outcome to the recorder, which the
    ///   session's writer settles without the caller. If the attach lands, the observer joins at landing and is
    ///   then detached as a released observer is. If it does not land,
    ///   nothing happens (see `Shared::hand_off_dropped_attach`).
    fn drop(&mut self) {
        // Taken out, so an append under way can be handed on.
        let attach_event = std::mem::replace(&mut self.attach_event, AttachEvent::Journaled);
        if !matches!(attach_event, AttachEvent::Journaled) {
            // The run is stopped as `External` whatever its liveness policy,
            // since nobody would read it and the caller never got its id.
            // It is stopped before the place is let go, because the run's
            // task checks for a stop at its `Started`'s turn. It is also
            // stopped before the observer is released, so the lost claim
            // does not stop it first, with another cause.
            if let Some(AttachedRun::StartedWith(run)) = &self.run {
                run.stop(
                    CancelCause::External,
                    Some("the start failed before its observer was attached".to_owned()),
                );
            }
        }
        let not_appended = matches!(attach_event, AttachEvent::NotAppended);
        if let AttachEvent::Appending(attach) = attach_event {
            self.shared
                .hand_off_dropped_attach(&self.record.id, &self.observer, attach);
        }
        // Let go before the hand-off, so the let-go finds no place of this
        // attach still in line.
        drop(self.place.take());
        if not_appended {
            self.shared
                .hand_off(recorder::Chore::LetGo(self.record.id.clone()));
        }
    }
}

impl Refused {
    /// The refusal for the given run, which was never accepted, from how
    /// its `Accepted` came out. Both starts that wait for a run's `Accepted`
    /// answer with it, [`AgentRuntime::start_accepted`] and an attach
    /// started together with its run, shutdown included. A run whose
    /// `Accepted` landed is answered as having ended before it, since it is
    /// asked for only when the run has no facts to show.
    fn of_run_never_accepted(outcome: &AcceptedOutcome, run: RunId) -> Self {
        match outcome {
            AcceptedOutcome::RefusedByClaim(by) => Self::AlreadyClaimed(by.clone()),
            AcceptedOutcome::BehindRefusedWrite(refusal) => {
                Self::BehindRefusedWrite(refusal.clone())
            }
            AcceptedOutcome::Refused(refusal) => Self::Store(refusal.clone()),
            AcceptedOutcome::ShuttingDown => Self::ShuttingDown,
            AcceptedOutcome::Landed | AcceptedOutcome::RunEndedBeforeAccepted => {
                Self::RunEndedBeforeAccepted(run)
            }
        }
    }
}

/// The longest a drain waits for a store call under way when it seals a
/// session's writer.
const SEAL_WAIT: Duration = Duration::from_secs(5);

/// Seals the ordered writer of each given session, waiting at most the
/// given time for a store call under way, and logs, by session, the ids
/// of the events each handed back and of their runs: the event whose try
/// was still at the store, which the store may yet take, the event the
/// store refused at its last try, and the events never tried. Those events
/// are lost.
async fn seal_writers(sessions: &[Arc<SessionRecord>], wait: Duration) {
    let sealed = futures::future::join_all(
        sessions
            .iter()
            .map(|session| session.journal.seal_writes_within(wait)),
    )
    .await;
    for (session, sealed) in sessions.iter().zip(sealed) {
        if sealed.is_empty() {
            continue;
        }
        let ids = |events: &[Arc<EmittedEvent>]| -> Vec<String> {
            events
                .iter()
                .map(|event| match event.run_id {
                    Some(run) => format!("{} (run {run})", event.id),
                    None => event.id.to_string(),
                })
                .collect()
        };
        for (state, count) in [
            ("uncertain", sealed.uncertain.as_slice().len()),
            ("refused", sealed.refused.len()),
            ("not_tried", sealed.not_tried.len()),
        ] {
            if count > 0 {
                crate::metrics::record_events_lost_at_shutdown(
                    state,
                    u64::try_from(count).unwrap_or(u64::MAX),
                );
            }
        }
        let uncertain = ids(sealed.uncertain.as_slice());
        let refused = ids(&sealed.refused);
        let not_tried = ids(&sealed.not_tried);
        tracing::error!(
            session_id = %session.id,
            ?uncertain,
            ?refused,
            ?not_tried,
            "the session's journal still owed events when shutdown sealed its writer; they are lost, but for an uncertain one the store may have taken"
        );
    }
}

/// Resolves once the ending of every run in `records` is settled.
async fn all_settled(records: &[Arc<RunRecord>]) {
    futures::future::join_all(records.iter().map(|record| record.settled())).await;
}

/// Whether an agent configured as `config` can honour `liveness`. Any agent
/// can cancel or continue. Only an orchestrated agent with `[hitl.park]`
/// enabled can park. A policy this build does not know is never honoured.
fn honours(config: &Config, liveness: Liveness) -> bool {
    match liveness.policy {
        LivenessPolicy::Cancel | LivenessPolicy::Continue => true,
        LivenessPolicy::Park => {
            config.orchestration_enabled()
                && config.hitl.as_ref().is_some_and(|hitl| hitl.park.enabled)
        }
        _ => false,
    }
}

/// A session's agent, as the session held in memory knows it.
enum SessionAgentInMemory {
    /// A run the session holds, live or admitted to queue, which isn't
    /// accepted yet, so its agent isn't known.
    LiveRunNotAccepted(RunId),
    /// The agent (`Config::agent_id`) of the session's newest accepted run.
    Agent(String),
    Unknown,
}

impl SessionAgentInMemory {
    /// The agent of the session's newest accepted run, queued runs
    /// included, as the session's line of runs folds it from the landed
    /// `Accepted` events (see `RunQueue::apply`), whichever runs have ended
    /// since. A run the session holds whose `Accepted` has not landed may be
    /// newer, so then the agent isn't known.
    fn of(state: &SessionState) -> Self {
        let not_accepted = state
            .live
            .iter()
            .chain(&state.admitted_to_queue)
            .find(|run| run.facts().is_none());
        if let Some(run) = not_accepted {
            return Self::LiveRunNotAccepted(run.id);
        }
        state
            .queue
            .agent_of_newest_accepted_run()
            .map_or(Self::Unknown, |agent| Self::Agent(agent.to_owned()))
    }
}

/// Refuses the start if the session already has a different agent. A
/// session with no agent yet accepts any.
fn match_session_agent(
    session: &SessionId,
    session_agent: Option<&str>,
    requested_agent: &str,
) -> Result<(), StartError> {
    match session_agent {
        Some(session_agent) if session_agent != requested_agent => {
            Err(StartError::SessionAgentMismatch {
                session: session.clone(),
                session_agent: session_agent.to_owned(),
                requested_agent: requested_agent.to_owned(),
            })
        }
        Some(_) | None => Ok(()),
    }
}

/// A new id: `prefix`, an underscore, and a random UUID.
fn mint_id(prefix: &str) -> String {
    format!("{prefix}_{}", uuid::Uuid::new_v4().simple())
}

/// A new observer id.
fn new_observer_id() -> ObserverId {
    ObserverId::new(mint_id("ob")).expect("a minted id starts with its prefix, so it is not blank")
}
