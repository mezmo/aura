//! The runtime owns every session this process holds, and the run each
//! session is executing.
//!
//! A caller describes a run with [`StartRun`] and gets its [`RunId`] back at
//! once. The runtime finds or creates the session, then prepares the agent
//! and streams the run on a task of its own. Everything the run emits goes to
//! the session's journal, between the run's `Accepted` event and its ending,
//! and the run's facts are the fold of those events.
//! A session runs one run at a time. A conversation, which is a chat id and
//! the agent answering it, has up to
//! [`LANES_PER_CONVERSATION`](crate::conversation::LANES_PER_CONVERSATION)
//! sessions called lanes, so it can run several at once.
//!
//! Callers get snapshots: a run's [`RunFacts`], a session's [`AgentState`],
//! or a listing read through the [`RunStore`]. The one live handle is the
//! [`Subscription`] that [`attach`](AgentRuntime::attach) returns, which reads
//! a session's events. The agent, the run's event channel, and its task are
//! never handed out.

mod lanes;
mod observe;
mod otel;
mod prepare;
mod projection;
mod record;
mod recorder;
mod start;
mod state;
mod task;

#[cfg(test)]
mod tests;

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock, PoisonError, RwLock};
use std::time::Duration;

use aura_config::Config;
use aura_events::run::{
    CancelCause, LifecycleEvent, Liveness, LivenessPolicy, Observer, ObserverId,
    SessionEventPayload,
};
use aura_events::{RunId, SessionId};
use tokio_util::sync::CancellationToken;

use crate::conversation::Conversation;
use crate::hitl::PendingApprovals;
use crate::journal::{Cursor, PendingAppend, SessionJournal};
use crate::session_store::{
    InMemoryJournalStore, InMemoryRunStore, InMemorySkillInvocationStore, JournalStore, RunDetails,
    RunFacts, RunFilter, RunStatus, RunStore, SessionStoreError, SkillInvocationStore,
};

use projection::RunProjection;

pub use crate::conversation::RunSession;
pub use observe::{Attach, AttachError, ObserverCounts, Subscription};
pub use otel::record_ending;
#[cfg(feature = "test-support")]
pub use prepare::AgentForRun;
pub use prepare::RigBuilderPreparer;
pub use record::RunActivity;
pub use start::{Admitted, BusyLane, Caller, RunTarget, StartError, StartRun};
pub use state::{AgentState, BlockReason};

use prepare::AgentPreparer;
use record::{Abandon, Acceptance, RunRecord, SessionRecord, SessionState, SessionWrite};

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

/// What the runtime and its run tasks share.
struct Shared {
    preparer: Arc<dyn AgentPreparer>,
    run_store: Arc<dyn RunStore>,
    journal_store: Arc<dyn JournalStore>,
    skill_store: Arc<dyn SkillInvocationStore>,
    pending_approvals: PendingApprovals,
    sessions: Mutex<HashMap<SessionId, Arc<SessionRecord>>>,
    runs: RwLock<HashMap<RunId, Arc<RunRecord>>>,
    /// How many sessions have a live run.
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
    /// named session with a live run is refused with that run's id; the
    /// agent may change from one run to the next. A start on a conversation
    /// takes one of its lanes, picked by `Shared::admit_lane`. Once
    /// [`drain`](Self::drain) has begun, every start is refused.
    pub async fn start(&self, start: StartRun) -> Result<RunId, StartError> {
        let launched = self.launch(start, |_, _| Ok(())).await?;
        Ok(launched.record.id)
    }

    /// Starts a run as [`start`](Self::start) does, attaches an observer as
    /// `how` says to the session the run is on, and returns the run's id,
    /// its session, and the observer's subscription.
    ///
    /// The observer is added in the same hold of `admission` that picks the
    /// session, so no other start or claim can get in between. A claim on a
    /// named session that already has a claimant is refused with that
    /// claimant's id. The observer's attach event has the run's id. On the
    /// session's stream it comes after the run's `Accepted` and before its
    /// `Started`.
    ///
    /// If the run is never accepted, the attach event cannot be written, or
    /// the caller stops waiting for it, the start fails and `Registered`'s
    /// `Drop` stops its run.
    pub async fn start_attached(
        &self,
        start: StartRun,
        how: Attach,
    ) -> Result<Admitted, StartError> {
        let observer = Observer {
            id: new_observer_id(),
            kind: how.kind,
            presence: how.presence,
        };
        let Launched {
            record,
            session,
            run_session,
            joined: write,
        } = self
            .launch(start, |state, session| {
                state
                    .observers
                    .attach(observer.clone())
                    .map_err(|by| StartError::AlreadyClaimed { by })?;
                Ok(session.begin_session_write())
            })
            .await?;
        let run = record.id;
        let registered = Registered {
            shared: Arc::clone(&self.shared),
            record: session,
            write,
            observer: observer.id.clone(),
            run: Some(AttachedRun::StartedWith(record)),
            attach_event: AttachEvent::NotAppended,
        };
        let subscription = registered.write_attach(observer, how.from).await?;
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
        join: impl FnOnce(&mut SessionState, &SessionRecord) -> Result<T, StartError>,
    ) -> Result<Launched<T>, StartError> {
        self.shared.start_recorder();
        let config = self.shared.preparer.config(start.agent.as_deref())?;
        if !honours(&config, start.liveness) {
            return Err(StartError::PolicyUnsupported {
                policy: start.liveness.policy,
                agent: config.agent_id().to_owned(),
            });
        }

        // `admission` is held from here until the run's task is spawned, so
        // two starts on one session cannot both find it idle. Nothing below
        // awaits before the spawn. So a caller that drops this future cannot
        // leave the session holding a run that no task will finish.
        let (_admitted, session, run_session) = match &start.target {
            RunTarget::Fresh => {
                let id = new_session_id();
                let (admitted, session) = self.shared.admit(&id).await?;
                (admitted, session, RunSession::Plain(id))
            }
            // The id is admitted as it is, even when it is a lane's session
            // id such as `c1:a:0`. The run then runs on that lane's session,
            // but its facts record a plain session, with no lane.
            RunTarget::Session(id) => {
                let (admitted, session) = self.shared.admit(id).await?;
                (admitted, session, RunSession::Plain(id.clone()))
            }
            RunTarget::Conversation { chat } => {
                let conversation = Conversation::new(chat.clone(), config.agent_id())?;
                let (admitted, session, lane) = self.shared.admit_lane(&conversation).await?;
                (admitted, session, RunSession::Lane(lane))
            }
        };
        let run_id = RunId::mint();
        let (record, joined) = {
            let mut state = session.lock();
            if let Some(live) = &state.live {
                return Err(StartError::RunInProgress(live.id));
            }
            let joined = join(&mut state, &session)?;
            let record = Arc::new(RunRecord::new(
                run_id,
                run_session.clone(),
                start.liveness,
                Arc::clone(session.session_writes()),
                Arc::downgrade(&self.shared),
            ));
            state.live = Some(Arc::clone(&record));
            self.shared.live_runs.send_modify(|live| *live += 1);
            (record, joined)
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
        let endings = futures::future::join(written, all_settled(&taken));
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
    /// or until the journal is fenced (two writers detected). See
    /// `task::finish_run`.
    pub async fn idle(&self) {
        let mut live = self.shared.live_runs.subscribe();
        tokio::select! {
            _ = live.wait_for(|live| *live == 0) => {}
            () = self.shared.shut_down.cancelled() => {}
        }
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
    /// every run that starts while the observer stays attached. The attach
    /// event waits for the live run's `Accepted` to be on the stream, and
    /// then has the run's id. A claim is refused with the holder's id while
    /// the session already has a claimant. Once [`drain`](Self::drain) has
    /// begun, every attach is refused.
    pub async fn attach(
        &self,
        session: &SessionId,
        how: Attach,
    ) -> Result<Subscription, AttachError> {
        let observer = Observer {
            id: new_observer_id(),
            kind: how.kind,
            presence: how.presence,
        };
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

    /// The run's facts as its journaled events give them. `None` for a run
    /// this process does not hold, such as one it let go a retention window
    /// after it ended, and for a run whose `Accepted` is not yet journaled.
    pub fn facts(&self, run: &RunId) -> Option<RunFacts> {
        self.shared.run(run).and_then(|record| record.facts())
    }

    /// Where the session stands, or `None` for a session this process does
    /// not hold. The first case that applies wins:
    ///
    /// - a live run with no facts yet, its `Accepted` not yet journaled, or
    ///   whose agent is being prepared: `Preparing`
    /// - a live run asked to stop: `Running`
    /// - a live run waiting on approvals: `Blocked`
    /// - a live run that is running: `Running`
    /// - a live run whose ending is journaled, before the ending frees the
    ///   session: `Parked` if it parked, `Done` otherwise
    /// - no live run, and the last run parked: `Parked`
    /// - otherwise: `Done`
    pub fn session_state(&self, session: &SessionId) -> Option<AgentState> {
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
            return Some(match status {
                RunStatus::Preparing => AgentState::Preparing,
                // A stopped run reads as running until it ends.
                RunStatus::Stopping => AgentState::Running,
                RunStatus::Running if !pending_approvals.is_empty() => AgentState::Blocked {
                    on: BlockReason::Approval {
                        decisions: pending_approvals.clone(),
                    },
                },
                RunStatus::Running => AgentState::Running,
                RunStatus::Parked => AgentState::Parked,
                RunStatus::Finished | RunStatus::Failed | RunStatus::Cancelled => AgentState::Done,
            });
        }
        Some(match state.last_run {
            Some((_, RunStatus::Parked)) => AgentState::Parked,
            _ => AgentState::Done,
        })
    }

    /// The runs `filter` selects, read through the run store.
    pub async fn list(&self, filter: &RunFilter) -> Result<Vec<RunFacts>, SessionStoreError> {
        self.shared.run_store.list(filter).await
    }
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

    /// Waits out the retention window, then lets the ended run go, and the
    /// session too if it is then idle.
    async fn retire(&self, session: &Arc<SessionRecord>, record: &RunRecord) {
        tokio::time::sleep(self.retention).await;
        let _admitted = self.lock_admission();
        self.runs
            .write()
            .unwrap_or_else(PoisonError::into_inner)
            .remove(&record.id);
        {
            let mut state = session.lock();
            state.retained = state.retained.saturating_sub(1);
        }
        self.let_go_if_idle_admitted(session);
    }

    /// Takes `admission`, then lets the session `id` go if the record this
    /// process holds for it is idle. The record is looked up here rather
    /// than passed in, because the session may have been reopened since the
    /// caller's write began, and then the replacement is what to let go.
    fn let_go_if_idle(&self, id: &SessionId) {
        let _admitted = self.lock_admission();
        // Bound first, so the sessions lock is released before
        // `let_go_if_idle_admitted` takes it again.
        let current = self.lock_sessions().get(id).cloned();
        if let Some(current) = current {
            self.let_go_if_idle_admitted(&current);
        }
    }

    /// Removes the session if it is idle (see `SessionRecord::is_idle`). Its
    /// journal goes with it, which ends its subscriptions. The store keeps
    /// the session's events and newest sequence number, so a later start
    /// continues the sequence. Only this exact record is removed: if the
    /// session was reopened since, the newer record stays. The caller holds
    /// `admission`.
    fn let_go_if_idle_admitted(&self, session: &Arc<SessionRecord>) {
        if !session.is_idle() {
            return;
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
    /// once a drain has begun.
    ///
    /// The session needs a new journal when this process does not hold it,
    /// or holds it idle with a journal another writer has fenced. Opening a
    /// journal reads the store, so the lock is released while it opens.
    /// Otherwise a slow store would hold up a drain, and every start on
    /// other sessions.
    ///
    /// After opening, the lock is taken again and both checks run again. A
    /// drain may have begun in the meantime. Another start may also have
    /// opened the session, and then its journal is used and this one is
    /// dropped.
    ///
    /// A reopened record takes over the fenced one's state (see
    /// `SessionRecord::reopening`), and cancelling the fenced record's
    /// `superseded` moves its subscriptions to the new journal. The records
    /// are swapped under the sessions lock, so a failed open changes nothing
    /// and a concurrent detach lands on exactly one record.
    async fn admit(
        self: &Arc<Self>,
        id: &SessionId,
    ) -> Result<(MutexGuard<'_, ()>, Arc<SessionRecord>), Refused> {
        let admitted = self.lock_admission();
        if self.draining.load(Ordering::Acquire) {
            return Err(Refused::ShuttingDown);
        }
        if let Some(session) = self.usable_session(id) {
            return Ok((admitted, session));
        }
        drop(admitted);

        let journal = SessionJournal::open(
            id.clone(),
            Arc::clone(&self.journal_store),
            Box::new(RunProjection::new(self)),
        )
        .await?;

        let admitted = self.lock_admission();
        if self.draining.load(Ordering::Acquire) {
            return Err(Refused::ShuttingDown);
        }
        if let Some(session) = self.usable_session(id) {
            return Ok((admitted, session));
        }
        let mut sessions = self.lock_sessions();
        let fenced = sessions.get(id).cloned();
        let session = Arc::new(match &fenced {
            Some(fenced) => {
                tracing::info!(session_id = %id, "another writer fenced the session's journal; reopening it");
                SessionRecord::reopening(fenced, journal)
            }
            None => SessionRecord::new(id.clone(), journal),
        });
        sessions.insert(id.clone(), Arc::clone(&session));
        drop(sessions);
        if let Some(fenced) = fenced {
            fenced.superseded.cancel();
        }
        Ok((admitted, session))
    }

    /// The session `id`, if this process holds it and can keep using its
    /// journal. An idle session whose journal another writer has fenced needs
    /// a new journal, so it is not returned. A fenced session that still has
    /// a live run is returned anyway, so the start is refused for that run
    /// instead of replacing the session.
    fn usable_session(&self, id: &SessionId) -> Option<Arc<SessionRecord>> {
        let session = self.lock_sessions().get(id).cloned()?;
        let usable = !session.journal.is_fenced() || session.lock().live.is_some();
        usable.then_some(session)
    }
}

/// Why admitting a session, or writing an observer's attach, failed.
enum Refused {
    ShuttingDown,
    Store(SessionStoreError),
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
        }
    }
}

impl From<Refused> for AttachError {
    fn from(refused: Refused) -> Self {
        match refused {
            Refused::ShuttingDown => Self::ShuttingDown,
            Refused::Store(error) => Self::Store(error),
        }
    }
}

/// A run [`AgentRuntime::launch`] admitted, with its task spawned.
struct Launched<T> {
    record: Arc<RunRecord>,
    session: Arc<SessionRecord>,
    run_session: RunSession,
    /// What the start's `join` returned.
    joined: T,
}

/// An observer whose attach is not yet on the session's stream.
struct Registered {
    shared: Arc<Shared>,
    record: Arc<SessionRecord>,
    write: SessionWrite,
    observer: ObserverId,
    /// The run that goes with the observer's attach.
    run: Option<AttachedRun>,
    /// Where the observer's attach event stands.
    attach_event: AttachEvent,
}

/// Where an observer's attach event stands on its session's stream.
enum AttachEvent {
    /// Not on the stream, and no append of it is under way.
    NotAppended,
    /// Its append is under way.
    Appending(PendingAppend),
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
    /// run is refused, and any other attach event is written with no run
    /// id. The refusal is the journal's refusal of the run's `Accepted` when
    /// there is one, and otherwise the one
    /// `Shared::refusal_for_a_run_never_accepted` gives.
    async fn write_attach(
        mut self,
        observer: Observer,
        from: Cursor,
    ) -> Result<Subscription, Refused> {
        let record = Arc::clone(&self.record);
        let shut_down = self.shared.shut_down.clone();
        let attached = LifecycleEvent::ObserverAttached {
            observer: observer.clone(),
        };
        let write = async {
            let run_id = match &self.run {
                Some(AttachedRun::StartedWith(run)) => match run.wait_for_acceptance().await {
                    Acceptance::Accepted => Some(run.id),
                    Acceptance::Never {
                        refusal: Some(refusal),
                    } => return Err(Refused::Store(refusal)),
                    Acceptance::Never { refusal: None } => {
                        return Err(self.shared.refusal_for_a_run_never_accepted());
                    }
                },
                Some(AttachedRun::Live(run)) => match run.wait_for_acceptance().await {
                    Acceptance::Accepted => Some(run.id),
                    Acceptance::Never { .. } => None,
                },
                None => None,
            };
            // A live cursor is pinned to the journal's newest number, so the
            // subscription can pick up from the same place on a reopened
            // journal. It is pinned once the run is accepted, so a
            // subscription that starts live begins after the run's
            // `Accepted`.
            let from = match from {
                Cursor::Live => record.journal.latest().map_or(Cursor::Start, Cursor::After),
                from => from,
            };
            let events = record.journal.subscribe(from);
            // Wait for every session write counted before this one, so a
            // claim given up just before this attach shows on the stream
            // first.
            self.write.turn().await;
            // Once the journal's lock is held, the append finishes even if
            // the caller goes away. So the pending append is kept here, for
            // `Drop` to hand to the recorder.
            self.attach_event = AttachEvent::Appending(
                record
                    .journal
                    .append_permit()
                    .await
                    .append(run_id, SessionEventPayload::Lifecycle(attached)),
            );
            if let AttachEvent::Appending(attach) = &mut self.attach_event
                && let Err(refusal) = attach.await
            {
                self.attach_event = AttachEvent::NotAppended;
                return Err(Refused::Store(refusal));
            }
            Ok((events, from))
        };
        // An attach still writing when a drain has let everything go gives
        // up, so it does not keep the session's journal alive past shutdown.
        let (events, from) = tokio::select! {
            written = write => written?,
            () = shut_down.cancelled() => return Err(Refused::ShuttingDown),
        };
        self.attach_event = AttachEvent::Journaled;
        let shared = Arc::downgrade(&self.shared);
        drop(self);
        Ok(Subscription::new(observer, events, from, &record, shared))
    }
}

impl Shared {
    /// Registers `observer` on the session `id`, opening the session when
    /// this process does not hold it, and returns the guard that takes the
    /// observer off again unless its attach reaches the stream. Holds
    /// `admission` only while it does this, so an attach and a start cannot
    /// both open the session, and a stalled append afterwards holds up only
    /// this session. Until the guard is dropped, the session is not let go.
    async fn register(
        self: &Arc<Self>,
        id: &SessionId,
        observer: &Observer,
    ) -> Result<Registered, AttachError> {
        let (_admitted, record) = self.admit(id).await?;
        let mut state = record.lock();
        state
            .observers
            .attach(observer.clone())
            .map_err(|by| AttachError::AlreadyClaimed { by })?;
        let write = record.begin_session_write();
        // A run whose stream has ended is past what the observer declares.
        let live = state
            .live
            .as_ref()
            .filter(|live| live.stoppable())
            .map(|live| {
                live.mirror(state.observers.attendance());
                Arc::clone(live)
            });
        drop(state);
        Ok(Registered {
            shared: Arc::clone(self),
            record,
            write,
            observer: observer.id.clone(),
            run: live.map(AttachedRun::Live),
            attach_event: AttachEvent::NotAppended,
        })
    }
}

impl Drop for Registered {
    /// Finishes the attach's session write. If the attach event is not on
    /// the stream, it also stops the run started together with the attach.
    /// What it does with the observer depends on the attach event:
    ///
    /// - Not appended: takes the observer off without writing a detach,
    ///   since no event on the stream mentions the observer. Then lets the
    ///   session go if it holds nothing.
    /// - Being appended: takes the observer off at once, with its detach
    ///   counted after the attach. The append finishes without its caller.
    ///   Acting on the lost claim and writing the detach wait until the
    ///   store has answered the append (see
    ///   `Shared::hand_off_dropped_attach`).
    fn drop(&mut self) {
        // Taken out, so an append under way can be handed on.
        let attach_event = std::mem::replace(&mut self.attach_event, AttachEvent::Journaled);
        if !matches!(attach_event, AttachEvent::Journaled) {
            // The run is stopped as `External` whatever its liveness policy,
            // since nobody would read it and the caller never got its id.
            // It is stopped before the write is finished, because the run's
            // task checks for a stop once that write is done. It is also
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
        match attach_event {
            AttachEvent::NotAppended => {
                drop(self.shared.unregister(&self.record.id, &self.observer));
            }
            AttachEvent::Appending(attach) => {
                self.shared
                    .hand_off_dropped_attach(&self.record.id, &self.observer, attach);
            }
            AttachEvent::Journaled => {}
        }
        // Finished before the hand-off, so the let-go finds no write of this
        // attach still pending.
        self.write.finish();
        if not_appended {
            self.shared
                .hand_off(recorder::Chore::LetGo(self.record.id.clone()));
        }
    }
}

impl Shared {
    /// Why an attach started together with a run is refused, when the run
    /// was never accepted and the journal refused nothing. If a drain has
    /// begun, it aborted the run's task, and the refusal is that the runtime
    /// is shutting down. Otherwise it is a journal store failure, since the
    /// journal store is the only thing the task uses before its `Accepted`
    /// is appended.
    fn refusal_for_a_run_never_accepted(&self) -> Refused {
        if self.draining.load(Ordering::Acquire) {
            return Refused::ShuttingDown;
        }
        Refused::Store(SessionStoreError::Request {
            reason: "the run ended before its `Accepted` event was journaled".to_owned(),
        })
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

/// A new id: `prefix`, an underscore, and a random UUID.
fn mint_id(prefix: &str) -> String {
    format!("{prefix}_{}", uuid::Uuid::new_v4().simple())
}

/// A new observer id.
fn new_observer_id() -> ObserverId {
    ObserverId::new(mint_id("ob")).expect("a minted id starts with its prefix, so it is not blank")
}

/// A new session id, in the form the server gives a chat session it mints.
fn new_session_id() -> SessionId {
    SessionId::new(mint_id("cs")).expect("a minted id starts with its prefix, so it is not blank")
}
