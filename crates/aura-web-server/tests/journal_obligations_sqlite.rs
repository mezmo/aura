//! The session journal's ordered writer against the SQLite journal store.
//!
//! Every test here runs the runtime over an `EpochSqliteJournalStore` on a
//! file in its own temp dir, and reads the journal back from the file. The
//! faults are real where SQLite can time them: a second connection holds the
//! database's write lock, so the store's write waits out its lock timeout and
//! is refused as recoverable. Two tests refuse chosen events through a
//! wrapper instead, where they need a refusal no later try can pass, which
//! an open SQLite connection does not give: a database file made read-only,
//! moved, or left in a directory without write permission after the
//! connection opened it goes on taking writes, since SQLite writes through
//! the files it already holds open. The tests that compare the runtime with
//! the journal after each committed event let the store's appends through
//! one at a time; that wrapper refuses nothing.
#![cfg(feature = "session-store-sqlite")]

use std::collections::{HashSet, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use async_trait::async_trait;
use aura::runtime::{
    AgentForRun, AgentRuntime, AgentState, Attach, OperatorEvent, OperatorItem, RunTarget,
    RuntimeStores, StartRun, StopOutcome, WhenBusy,
};
use aura::session_store::{
    JournalEntry, JournalStore, RunStatus, SessionStoreError, journal_entry_from_stored_json,
};
use aura::stream_events::EmittingAgent;
use aura_config::SessionStoreConfig;
use aura_config::session_store::SqliteSessionStoreConfig;
use aura_events::agent::AgentEventPayload;
use aura_events::claim::ClaimToken;
use aura_events::event_types::EventType;
use aura_events::run::{
    CancelCause, LifecycleEvent, Observer, ObserverId, ObserverKind, SessionEvent,
    SessionEventPayload, SessionEventRef,
};
use aura_events::{RunId, SequenceNumber, SessionEventId, SessionId, Timestamp, TokenUsage};
use aura_test_utils::mock_agent::{MockAgent, Step, items};
use aura_web_server::session_store::{SessionStore, build_session_store};
use futures::StreamExt;
use tokio::sync::{Semaphore, watch};

/// How long a test waits for something the runtime does at once. It is
/// longer than a check of a committed prefix may take, since the gate holds
/// the test up while that check goes on.
const PATIENCE: Duration = Duration::from_secs(30);

/// How long a check of a committed prefix waits for the runtime to agree
/// with the journal. A runtime that agrees does so at once; the time is for
/// a loaded machine.
const AGREEMENT_PATIENCE: Duration = Duration::from_secs(15);

/// How long a check waits for `run()` to answer while nothing at the gate
/// holds it up.
const RUN_READ_PATIENCE: Duration = Duration::from_secs(15);

/// How long a wait for a store write may take while the write lock is held:
/// every try waits out the store's 5s lock timeout first.
const PATIENCE_UNDER_LOCK: Duration = Duration::from_secs(45);

// ---------------------------------------------------------------------------
// The process under test
// ---------------------------------------------------------------------------

/// What a run's agent does.
#[derive(Clone, Copy, Debug)]
enum Script {
    /// Answers with the given text and ends.
    Answer(&'static str),
    /// Waits until the run is stopped, then ends.
    UntilStopped,
}

impl Script {
    fn agent(self, run: RunId) -> MockAgent {
        let steps = match self {
            Self::Answer(text) => vec![Step::item(items::text(text))],
            Self::UntilStopped => vec![Step::effect(|_| async {
                if let Some(run) = aura::run_context::current_run() {
                    run.cancel_token().cancelled().await;
                }
            })],
        };
        MockAgent::scripted(steps).for_run(run).with_run_context()
    }
}

/// The scripts the next runs get, in the order they are prepared.
#[derive(Clone, Default)]
struct Scripts(Arc<Mutex<VecDeque<Script>>>);

impl Scripts {
    fn of(scripts: impl IntoIterator<Item = Script>) -> Self {
        Self(Arc::new(Mutex::new(scripts.into_iter().collect())))
    }

    fn next(&self) -> Script {
        self.0
            .lock()
            .unwrap()
            .pop_front()
            .expect("a run was prepared with no script left for it")
    }
}

/// The database file of the test's journal.
fn database(dir: &tempfile::TempDir) -> PathBuf {
    dir.path().join("journal.db")
}

fn agent_config() -> aura_config::Config {
    aura_config::load_config_from_str(
        "[agent]\nname = \"a\"\nsystem_prompt = \"p\"\n\n\
         [agent.llm]\nprovider = \"openai\"\napi_key = \"test-key\"\nmodel = \"gpt-4o\"\n",
    )
    .expect("the test agent's config parses")
}

/// One server process over the database file: the session store it opens
/// over the file, the journal store its runtime writes through, and the
/// runtime, with a run store of its own in memory.
struct Process {
    store: Arc<dyn SessionStore>,
    runtime: Arc<AgentRuntime>,
}

impl Process {
    /// A process over the given file whose runtime writes straight to the
    /// SQLite journal store.
    async fn over(path: &Path, scripts: Scripts) -> Self {
        Self::over_journal(path, scripts, |sqlite| sqlite).await
    }

    /// A process over the given file whose runtime writes to the journal
    /// store the given function makes from the SQLite one.
    async fn over_journal(
        path: &Path,
        scripts: Scripts,
        journal: impl FnOnce(Arc<dyn JournalStore>) -> Arc<dyn JournalStore>,
    ) -> Self {
        let store = build_session_store(&SessionStoreConfig::Sqlite(SqliteSessionStoreConfig {
            path: path.to_path_buf(),
        }))
        .await
        .expect("the sqlite store opens over the database file");
        let stores = RuntimeStores {
            runs: store.runs(),
            journals: journal(store.journals()),
            skills: store.skills(),
        };
        let runtime = AgentRuntime::over_agents(
            Arc::new(vec![agent_config()]),
            None,
            stores,
            move |_, run| {
                Ok(AgentForRun {
                    agent: Arc::new(scripts.next().agent(run)),
                    attribution: EmittingAgent::single_agent(),
                })
            },
        );
        Self {
            store,
            runtime: Arc::new(runtime),
        }
    }

    async fn start_on(&self, session: &SessionId, start: StartRun) -> RunId {
        self.runtime
            .start(StartRun {
                target: RunTarget::Session(session.clone()),
                ..start
            })
            .await
            .expect("the start is admitted")
    }

    /// Waits until the given run's facts read the given status.
    async fn until_status(&self, run: &RunId, status: RunStatus) {
        eventually(&format!("run {run} reads {status:?}"), PATIENCE, || {
            self.runtime
                .facts(run)
                .is_some_and(|facts| facts.run().status == status)
        })
        .await;
    }

    /// Waits until the given run's facts read an ending, and returns it.
    async fn ended(&self, run: &RunId, patience: Duration) -> RunStatus {
        eventually(&format!("run {run} ends"), patience, || {
            self.runtime
                .facts(run)
                .is_some_and(|facts| facts.run().status.is_terminal())
        })
        .await;
        self.runtime.facts(run).unwrap().run().status
    }
}

fn session(name: &str) -> SessionId {
    SessionId::new(name).expect("a fixed non-blank session id")
}

/// Polls the given condition every 10ms until it holds, and panics naming
/// what it waited for once the given time has gone by.
async fn eventually(what: &str, patience: Duration, mut holds: impl FnMut() -> bool) {
    let deadline = Instant::now() + patience;
    while !holds() {
        assert!(Instant::now() < deadline, "gave up waiting: {what}");
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

// ---------------------------------------------------------------------------
// Faults
// ---------------------------------------------------------------------------

/// A second connection to the database file holding its write lock, so
/// every write of the store waits out its lock timeout and is refused.
struct HeldWriteLock(rusqlite::Connection);

impl HeldWriteLock {
    fn take(path: &Path) -> Self {
        let connection = rusqlite::Connection::open(path).expect("a second connection opens");
        connection
            .execute_batch("BEGIN IMMEDIATE")
            .expect("the second connection takes the write lock");
        Self(connection)
    }

    fn release(self) {
        self.0
            .execute_batch("ROLLBACK")
            .expect("the second connection lets go of the write lock");
    }
}

/// A journal store over the SQLite one that refuses, with a refusal no later
/// try can pass, every append of an event the given test picks while armed.
struct RefusingFor {
    sqlite: Arc<dyn JournalStore>,
    refuses: fn(&SessionEventPayload) -> bool,
    armed: watch::Sender<bool>,
    /// When each append of a picked event came to this store, armed or
    /// not, oldest first.
    tries_of_picked_events: Mutex<Vec<Instant>>,
}

impl RefusingFor {
    fn new(sqlite: Arc<dyn JournalStore>, refuses: fn(&SessionEventPayload) -> bool) -> Self {
        Self {
            sqlite,
            refuses,
            armed: watch::Sender::new(false),
            tries_of_picked_events: Mutex::new(Vec::new()),
        }
    }

    fn tries_of_picked_events(&self) -> Vec<Instant> {
        self.tries_of_picked_events.lock().unwrap().clone()
    }
}

#[async_trait]
impl JournalStore for RefusingFor {
    async fn append(
        &self,
        session: &SessionId,
        expected: Option<SequenceNumber>,
        id: SessionEventId,
        run_id: Option<RunId>,
        at: Timestamp,
        payload: SessionEventPayload,
    ) -> Result<Arc<SessionEvent>, SessionStoreError> {
        if (self.refuses)(&payload) {
            self.tries_of_picked_events
                .lock()
                .unwrap()
                .push(Instant::now());
            if *self.armed.borrow() {
                return Err(SessionStoreError::Request {
                    reason: "refused by the test".to_owned(),
                });
            }
        }
        self.sqlite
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
        self.sqlite.read(session, from, to, limit).await
    }

    async fn latest(
        &self,
        session: &SessionId,
    ) -> Result<Option<SequenceNumber>, SessionStoreError> {
        self.sqlite.latest(session).await
    }
}

/// A journal store over the SQLite one that lets one append through at a
/// time, when the test says so, so the test can look at the runtime after
/// each event the store commits and before the next.
struct OneAppendAtATime {
    sqlite: Arc<dyn JournalStore>,
    /// How many appends have come to the gate.
    arrived: watch::Sender<u64>,
    /// How many appends have gone through the gate.
    let_through: watch::Sender<u64>,
    /// The appends waiting at the gate.
    waiting: Mutex<Vec<AppendAtTheGate>>,
    go: Semaphore,
}

/// An append waiting at the gate.
#[derive(Clone, Copy, Debug)]
struct AppendAtTheGate {
    event_id: SessionEventId,
    run_id: Option<RunId>,
    /// Whether the event is a run's `Accepted` or `Queued`.
    accepted_or_queued: bool,
}

impl OneAppendAtATime {
    fn new(sqlite: Arc<dyn JournalStore>) -> Self {
        Self {
            sqlite,
            arrived: watch::Sender::new(0),
            let_through: watch::Sender::new(0),
            waiting: Mutex::new(Vec::new()),
            go: Semaphore::new(0),
        }
    }

    /// Whether the given run's `Accepted` or `Queued` waits at the gate. The
    /// run's turn to write them is not over until they land, and `run()`
    /// waits for that turn.
    fn holds_accepted_turn_of(&self, run: RunId) -> bool {
        self.waiting
            .lock()
            .unwrap()
            .iter()
            .any(|append| append.run_id == Some(run) && append.accepted_or_queued)
    }
}

#[async_trait]
impl JournalStore for OneAppendAtATime {
    async fn append(
        &self,
        session: &SessionId,
        expected: Option<SequenceNumber>,
        id: SessionEventId,
        run_id: Option<RunId>,
        at: Timestamp,
        payload: SessionEventPayload,
    ) -> Result<Arc<SessionEvent>, SessionStoreError> {
        self.waiting.lock().unwrap().push(AppendAtTheGate {
            event_id: id,
            run_id,
            accepted_or_queued: matches!(
                payload,
                SessionEventPayload::Lifecycle(
                    LifecycleEvent::Accepted { .. } | LifecycleEvent::Queued
                )
            ),
        });
        self.arrived.send_modify(|arrived| *arrived += 1);
        let permit = self.go.acquire().await.expect("the gate is never closed");
        permit.forget();
        self.waiting
            .lock()
            .unwrap()
            .retain(|append| append.event_id != id);
        self.let_through
            .send_modify(|let_through| *let_through += 1);
        self.sqlite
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
        self.sqlite.read(session, from, to, limit).await
    }

    async fn latest(
        &self,
        session: &SessionId,
    ) -> Result<Option<SequenceNumber>, SessionStoreError> {
        self.sqlite.latest(session).await
    }
}

// ---------------------------------------------------------------------------
// Reading the journal back
// ---------------------------------------------------------------------------

/// The given session's journal as a read-only connection of its own reads
/// it from the database file, oldest first. It reads beside a held write
/// lock, as the WAL lets a reader do.
fn journal_in_the_file(path: &Path, session: &SessionId) -> Vec<Arc<SessionEvent>> {
    let connection =
        rusqlite::Connection::open_with_flags(path, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY)
            .expect("a read-only connection opens");
    let mut rows = connection
        .prepare(
            "SELECT sequence, event_data FROM stream_events \
             WHERE category = 'aura-journal' AND stream_key = ?1 ORDER BY sequence",
        )
        .expect("the journal query prepares");
    rows.query_map([session.to_string()], |row| {
        Ok((row.get::<_, i64>(0)?, row.get::<_, String>(1)?))
    })
    .expect("the journal query runs")
    .map(|row| {
        let (position, json) = row.expect("a journal row reads");
        let seq = SequenceNumber::try_from(u64::try_from(position).unwrap()).unwrap();
        let stored: serde_json::Value = serde_json::from_str(&json).expect("a row holds JSON");
        match journal_entry_from_stored_json(&stored, seq) {
            JournalEntry::Event(event) => event,
            JournalEntry::Undecodable { seq, .. } => panic!("an undecodable row sat at {seq}"),
        }
    })
    .collect()
}

/// The `type` of the given event on the wire.
fn kind(event: &SessionEvent) -> String {
    EventType::name_of_event(event).unwrap_or_else(|| "unknown".to_owned())
}

fn kinds(events: &[Arc<SessionEvent>]) -> Vec<String> {
    events.iter().map(|event| kind(event)).collect()
}

/// The kinds of the given events of the given run, in order.
fn kinds_of_run(events: &[Arc<SessionEvent>], run: RunId) -> Vec<String> {
    events
        .iter()
        .filter(|event| event.run_id == Some(run))
        .map(|event| kind(event))
        .collect()
}

/// Checks that the journal numbers its events from 1 with no gap, and holds
/// no event id twice.
fn assert_dense_and_each_event_once(events: &[Arc<SessionEvent>]) {
    for (place, event) in events.iter().enumerate() {
        assert_eq!(
            event.seq.get(),
            u64::try_from(place).unwrap() + 1,
            "the journal skips or repeats a number: {:?}",
            kinds(events)
        );
    }
    let mut ids: Vec<SessionEventId> = events.iter().map(|event| event.id).collect();
    ids.sort_by_key(ToString::to_string);
    ids.dedup();
    assert_eq!(ids.len(), events.len(), "an event was written twice");
}

// ---------------------------------------------------------------------------
// Folding the journal, independently of the runtime
// ---------------------------------------------------------------------------

/// A run as the stored events alone give it.
#[derive(Debug, Clone, PartialEq, Eq)]
struct FoldedRun {
    status: RunStatus,
    started_at: Timestamp,
    ended_at: Option<Timestamp>,
    usage: TokenUsage,
    first_event: SessionEventRef,
    latest_event: SessionEventRef,
}

/// A session as the stored events alone give it.
#[derive(Debug, Default)]
struct FoldedSession {
    /// The session's runs, in the order they were accepted.
    runs: Vec<(RunId, FoldedRun)>,
    /// The attached observers, in the order they attached.
    observers: Vec<Observer>,
    latest_event: Option<SessionEventRef>,
}

impl FoldedSession {
    fn of(events: &[Arc<SessionEvent>]) -> Self {
        let mut folded = Self::default();
        for event in events {
            folded.apply(event);
        }
        folded
    }

    fn apply(&mut self, event: &SessionEvent) {
        let at_event = SessionEventRef::from(event);
        self.latest_event = Some(at_event);
        if let SessionEventPayload::Lifecycle(lifecycle) = &event.payload {
            match lifecycle {
                LifecycleEvent::ObserverAttached { observer, .. } => {
                    self.observers.push(observer.clone());
                }
                LifecycleEvent::ObserverDetached { observer, .. } => {
                    self.observers.retain(|attached| attached.id != observer.id);
                }
                LifecycleEvent::ObserversReset => self.observers.clear(),
                LifecycleEvent::Accepted { .. } => {
                    let run = event.run_id.expect("an Accepted names its run");
                    self.runs.push((
                        run,
                        FoldedRun {
                            status: RunStatus::Preparing,
                            started_at: event.at,
                            ended_at: None,
                            usage: TokenUsage::default(),
                            first_event: at_event,
                            latest_event: at_event,
                        },
                    ));
                    return;
                }
                _ => {}
            }
        }
        let Some(run_id) = event.run_id else { return };
        let Some((_, run)) = self.runs.iter_mut().find(|(id, _)| *id == run_id) else {
            return;
        };
        if run.status.is_terminal() {
            return;
        }
        run.latest_event = at_event;
        match &event.payload {
            SessionEventPayload::Lifecycle(lifecycle) => match lifecycle {
                LifecycleEvent::Queued if run.status == RunStatus::Preparing => {
                    run.status = RunStatus::Queued;
                }
                LifecycleEvent::Started { .. } if run.status != RunStatus::Stopping => {
                    run.status = RunStatus::Running;
                }
                LifecycleEvent::StopRequested { .. } => run.status = RunStatus::Stopping,
                LifecycleEvent::Finished { usage } => {
                    run.end(RunStatus::Finished, event.at, *usage)
                }
                LifecycleEvent::Cancelled { usage, .. } => {
                    run.end(RunStatus::Cancelled, event.at, *usage);
                }
                LifecycleEvent::Failed { usage, .. } => {
                    run.end(RunStatus::Failed, event.at, *usage)
                }
                _ => {}
            },
            SessionEventPayload::Agent(agent) => {
                if let AgentEventPayload::UsageRecorded { usage } = &agent.payload {
                    run.usage = TokenUsage {
                        prompt_tokens: run.usage.prompt_tokens.max(usage.prompt_tokens),
                        completion_tokens: run.usage.completion_tokens.max(usage.completion_tokens),
                        total_tokens: run.usage.total_tokens.max(usage.total_tokens),
                    };
                }
            }
            _ => {}
        }
    }

    /// The runs accepted and not yet ended, in the order they were
    /// accepted: the run holding the session first, then those queued
    /// behind it.
    fn line_of_runs(&self) -> Vec<RunId> {
        self.runs
            .iter()
            .filter(|(_, run)| !run.status.is_terminal())
            .map(|(id, _)| *id)
            .collect()
    }

    fn observer_counts(&self) -> aura::runtime::ObserverCounts {
        aura::runtime::ObserverCounts {
            collecting: self
                .observers
                .iter()
                .filter(|observer| observer.kind == ObserverKind::Collecting)
                .count(),
            claiming: self
                .observers
                .iter()
                .filter(|observer| observer.kind == ObserverKind::Claiming)
                .count(),
            present: self
                .observers
                .iter()
                .filter(|observer| observer.presence)
                .count(),
        }
    }

    fn claimant(&self) -> Option<ObserverId> {
        self.observers
            .iter()
            .find(|observer| observer.kind == ObserverKind::Claiming)
            .map(|observer| observer.id.clone())
    }
}

impl FoldedRun {
    fn end(&mut self, status: RunStatus, at: Timestamp, usage: TokenUsage) {
        self.status = status;
        self.ended_at = Some(at);
        self.usage = usage;
    }

    fn of_facts(facts: &aura::session_store::RunFacts) -> Self {
        let run = facts.run();
        Self {
            status: run.status,
            started_at: run.started_at,
            ended_at: run.ended_at,
            usage: run.usage,
            first_event: run.first_event,
            latest_event: run.latest_event,
        }
    }
}

/// Where the runtime's view of the given session differs from the fold of
/// the given events, or `None` when it agrees: each run as `facts()`,
/// `run()` and the run store give it, the observers and the claim, and the
/// session as `session()` gives it.
///
/// `run()` is skipped for a run only while the gate holds that run's
/// `Accepted` or `Queued`, and each skip is added to the given set as the
/// number of events compared and the run. Any other `run()` that does not
/// answer in time fails the test.
async fn disagreement(
    process: &Process,
    gate: &OneAppendAtATime,
    session: &SessionId,
    events: &[Arc<SessionEvent>],
    run_reads_deferred: &mut HashSet<(usize, RunId)>,
) -> Option<String> {
    let folded = FoldedSession::of(events);
    for (id, run) in &folded.runs {
        let shown = match process.runtime.facts(id) {
            Some(facts) => FoldedRun::of_facts(&facts),
            None => return Some(format!("the runtime has no facts of {id}")),
        };
        if shown != *run {
            return Some(format!("the facts of {id}: {shown:?}, the fold: {run:?}"));
        }
        if gate.holds_accepted_turn_of(*id) {
            run_reads_deferred.insert((events.len(), *id));
        } else {
            let read = tokio::time::timeout(RUN_READ_PATIENCE, process.runtime.run(id))
                .await
                .unwrap_or_else(|_| {
                    panic!(
                        "run() of {id} gave no answer in {RUN_READ_PATIENCE:?}, \
                         though the gate holds no `Accepted` or `Queued` of it"
                    )
                });
            let read = match read {
                Ok(Some(snapshot)) => FoldedRun::of_facts(snapshot.facts()),
                other => return Some(format!("run() of {id} gave {other:?}")),
            };
            if read != *run {
                return Some(format!("run() of {id}: {read:?}, the fold: {run:?}"));
            }
        }
        let row = match process.store.runs().get(id).await {
            Ok(Some(facts)) => FoldedRun::of_facts(&facts),
            other => return Some(format!("the run store's row of {id} is {other:?}")),
        };
        if row != *run {
            return Some(format!(
                "the run store's row of {id}: {row:?}, the fold: {run:?}"
            ));
        }
    }

    let counts = process.runtime.observer_counts(session).unwrap_or_default();
    if counts != folded.observer_counts() {
        return Some(format!(
            "observers: {counts:?}, the fold: {:?}",
            folded.observer_counts()
        ));
    }
    let claimant = process.runtime.claimant(session);
    if claimant != folded.claimant() {
        return Some(format!(
            "claimant: {claimant:?}, the fold: {:?}",
            folded.claimant()
        ));
    }

    let (_, newest) = folded.runs.last()?;
    let shown = match process.runtime.session(session).await {
        Ok(Some(shown)) => shown,
        other => return Some(format!("session() gave {other:?}")),
    };
    let state = AgentState::from_run(newest.status, Vec::new());
    if *shown.state() != state {
        return Some(format!(
            "session state: {:?}, the fold: {state:?}",
            shown.state()
        ));
    }
    if shown.latest_event() != folded.latest_event {
        return Some(format!(
            "session's latest event: {:?}, the fold: {:?}",
            shown.latest_event(),
            folded.latest_event
        ));
    }
    if shown.observers() != folded.observer_counts() {
        return Some(format!(
            "session's observers: {:?}, the fold: {:?}",
            shown.observers(),
            folded.observer_counts()
        ));
    }
    None
}

/// Waits until the runtime's view of the given session agrees with the
/// fold of the given events, and panics with the difference once the
/// patience runs out. The store holds no event past the given ones while
/// it waits, so the runtime has nothing newer to show.
async fn assert_agrees_with_the_journal(
    process: &Process,
    gate: &OneAppendAtATime,
    session: &SessionId,
    events: &[Arc<SessionEvent>],
    run_reads_deferred: &mut HashSet<(usize, RunId)>,
) {
    let deadline = Instant::now() + AGREEMENT_PATIENCE;
    loop {
        let Some(difference) =
            disagreement(process, gate, session, events, run_reads_deferred).await
        else {
            return;
        };
        assert!(
            Instant::now() < deadline,
            "after {:?}, the runtime does not agree with the journal: {difference}",
            kinds(events)
        );
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

/// What the checks of a stepped process compared.
#[derive(Debug)]
struct PrefixesCompared {
    /// The length of each committed prefix compared, in order.
    lengths: Vec<usize>,
    /// How many times a run's `run()` was not read, because the gate held
    /// its `Accepted` or `Queued`, counted once for each prefix and run.
    run_reads_deferred: usize,
}

/// Lets the appends of the given gate through one at a time, and after
/// each event the store commits compares the runtime with the fold of the
/// journal read back from the file, until it is told to stop. Returns what
/// it compared.
fn check_every_committed_prefix(
    process: Arc<Process>,
    gate: Arc<OneAppendAtATime>,
    path: PathBuf,
    session: SessionId,
    stop: tokio_util::sync::CancellationToken,
) -> tokio::task::JoinHandle<PrefixesCompared> {
    tokio::spawn(async move {
        let _opened_if_this_panics = GateOpenedOnPanic(Arc::clone(&gate));
        let mut compared: Vec<usize> = Vec::new();
        let mut run_reads_deferred = HashSet::new();
        let mut arrived = gate.arrived.subscribe();
        let mut let_through = gate.let_through.subscribe();
        let mut released: u64 = 0;
        loop {
            let stopping = tokio::select! {
                biased;
                came = arrived.wait_for(|arrived| *arrived > released) => {
                    came.expect("the gate's count is never dropped");
                    false
                }
                () = stop.cancelled() => true,
            };
            let events = journal_in_the_file(&path, &session);
            if compared.last() != Some(&events.len()) {
                assert_agrees_with_the_journal(
                    &process,
                    &gate,
                    &session,
                    &events,
                    &mut run_reads_deferred,
                )
                .await;
                compared.push(events.len());
            }
            if stopping {
                return PrefixesCompared {
                    lengths: compared,
                    run_reads_deferred: run_reads_deferred.len(),
                };
            }
            released += 1;
            gate.go.add_permits(1);
            let_through
                .wait_for(|let_through| *let_through >= released)
                .await
                .expect("the gate's count is never dropped");
        }
    })
}

/// Opens the gate for good if the task holding it panics, so the test's
/// own waits end and the panic is read when the task is joined.
struct GateOpenedOnPanic(Arc<OneAppendAtATime>);

impl Drop for GateOpenedOnPanic {
    fn drop(&mut self) {
        if std::thread::panicking() {
            self.0.go.add_permits(Semaphore::MAX_PERMITS / 2);
        }
    }
}

/// A process over the given file whose every append waits at a gate, and
/// the task that lets them through one at a time, checking the runtime
/// against the journal after each one the store commits.
struct SteppedProcess {
    process: Arc<Process>,
    stop: tokio_util::sync::CancellationToken,
    checker: tokio::task::JoinHandle<PrefixesCompared>,
}

impl SteppedProcess {
    async fn over(path: &Path, session: &SessionId, scripts: Scripts) -> Self {
        let gate = Mutex::new(None);
        let process = Arc::new(
            Process::over_journal(path, scripts, |sqlite| {
                let one_at_a_time = Arc::new(OneAppendAtATime::new(sqlite));
                *gate.lock().unwrap() = Some(Arc::clone(&one_at_a_time));
                one_at_a_time
            })
            .await,
        );
        let gate = gate.into_inner().unwrap().unwrap();
        let stop = tokio_util::sync::CancellationToken::new();
        let checker = check_every_committed_prefix(
            Arc::clone(&process),
            gate,
            path.to_path_buf(),
            session.clone(),
            stop.clone(),
        );
        Self {
            process,
            stop,
            checker,
        }
    }

    /// Stops the checks, after one last comparison, and returns what they
    /// compared.
    async fn prefixes_compared(self) -> PrefixesCompared {
        self.stop.cancel();
        self.checker
            .await
            .expect("the runtime agreed with every committed prefix")
    }
}

/// Reads operator events until a stalled journal at the given attempt,
/// and returns every stall read on the way.
async fn stalls_through_attempt(
    events: &mut aura::runtime::OperatorEvents,
    attempt: u32,
    patience: Duration,
) -> Vec<aura::journal::SessionJournalStalled> {
    let mut stalls = Vec::new();
    tokio::time::timeout(patience, async {
        loop {
            match events.next().await {
                Some(OperatorItem::Event(OperatorEvent::SessionJournalStalled(stalled))) => {
                    let reached = stalled.attempt >= attempt;
                    stalls.push(stalled);
                    if reached {
                        return;
                    }
                }
                Some(_) => {}
                None => panic!("the operator events ended"),
            }
        }
    })
    .await
    .unwrap_or_else(|_| panic!("no stall reached attempt {attempt}: {stalls:?}"));
    stalls
}

/// Waits until the runtime holds no live run.
async fn idle(process: &Process, patience: Duration) {
    tokio::time::timeout(patience, process.runtime.idle())
        .await
        .expect("the runtime never went idle");
}

fn queued(start: StartRun) -> StartRun {
    StartRun {
        when_busy: WhenBusy::Queue,
        ..start
    }
}

/// Waits until the given run's opening events are on the journal, so the
/// run writes nothing more until it is stopped.
async fn until_opened(path: &Path, session: &SessionId, run: RunId) {
    eventually(
        &format!("run {run}'s opening events land"),
        PATIENCE,
        || {
            kinds_of_run(&journal_in_the_file(path, session), run)
                .iter()
                .any(|kind| kind == "session_info")
        },
    )
    .await;
}

// ---------------------------------------------------------------------------
// Faults: owed events land in order once the fault clears
// ---------------------------------------------------------------------------

/// A claimant leaves a session whose run it claims while a second
/// connection holds the database's write lock. The run is stopped at once,
/// but nothing it owes the journal lands: each try waits out the lock and is
/// refused, the detach at the head of the line, and from its fifth attempt
/// every refused try is a stalled journal on the operator events. Meanwhile
/// the runtime still shows the claim and the run running, as the journal
/// does. Once the lock goes, the detach, `ClaimsExhausted`, the stop and the
/// run's ending land in that order, each once, the detach with the id the
/// stall named. After every event the store commits, the runtime agrees with
/// the journal folded alone.
#[tokio::test]
async fn a_claim_lost_behind_a_held_write_lock_lands_in_order_once_the_lock_goes() {
    let dir = tempfile::tempdir().unwrap();
    let path = database(&dir);
    let s = session("claim-lost");
    let stepped = SteppedProcess::over(&path, &s, Scripts::of([Script::UntilStopped])).await;
    let p = Arc::clone(&stepped.process);
    let mut operator_events = p.runtime.operator_events();
    let claim = p
        .runtime
        .attach(&s, Attach::claiming(ClaimToken::mint()))
        .await
        .expect("the claim on a fresh session is granted");
    let holder = claim.observer().id.clone();
    let run = p.start_on(&s, StartRun::new("q")).await;
    p.until_status(&run, RunStatus::Running).await;
    until_opened(&path, &s, run).await;
    let before_the_fault = journal_in_the_file(&path, &s);

    let lock = HeldWriteLock::take(&path);
    drop(claim);
    let stalls = stalls_through_attempt(&mut operator_events, 5, PATIENCE_UNDER_LOCK).await;
    let stall = stalls.last().unwrap();
    assert_eq!(
        stalls.iter().map(|stall| stall.attempt).collect::<Vec<_>>(),
        [5],
        "no stall before the fifth attempt"
    );
    assert_eq!(stall.session_id, s);
    assert_eq!(stall.run_id, Some(run), "the detach names the run going");
    assert_eq!(stall.event_type.as_deref(), Some("observer_detached"));
    assert_eq!(
        stall.refusal_class,
        aura::journal::RefusalClass::Recoverable
    );
    assert_eq!(
        p.runtime.claimant(&s),
        Some(holder.clone()),
        "the claim is shown until its detach lands"
    );
    assert_eq!(
        p.runtime.facts(&run).map(|facts| facts.run().status),
        Some(RunStatus::Running),
        "the run is shown running until its stop lands"
    );
    assert_eq!(
        journal_in_the_file(&path, &s).len(),
        before_the_fault.len(),
        "nothing landed while the lock was held"
    );

    lock.release();
    assert_eq!(p.ended(&run, PATIENCE).await, RunStatus::Cancelled);
    idle(&p, PATIENCE).await;
    let events = journal_in_the_file(&path, &s);
    assert_dense_and_each_event_once(&events);
    assert_eq!(
        kinds(&events[before_the_fault.len()..]),
        [
            "observer_detached",
            "claims_exhausted",
            "stop_requested",
            "usage",
            "cancelled"
        ],
        "the owed events landed out of order"
    );
    let detach = &events[before_the_fault.len()];
    assert_eq!(
        detach.id, stall.event_id,
        "the stalled detach landed with its id"
    );
    let compared = stepped.prefixes_compared().await;
    assert_eq!(compared.lengths, (0..=events.len()).collect::<Vec<_>>());
    assert_eq!(
        compared.run_reads_deferred, 0,
        "no run was queued, so no check had to skip run()"
    );
}

/// A detach and a stop while a second connection holds the database's write
/// lock are refused. A stop waiting on the run answers that the stop is not
/// recorded yet. Once the lock goes, the detach, the stop and the run's
/// ending land in the order they happened, each once. After every event the
/// store commits, the runtime agrees with the journal folded alone.
#[tokio::test]
async fn a_stop_and_a_detach_refused_by_a_held_write_lock_land_once_it_goes() {
    let dir = tempfile::tempdir().unwrap();
    let path = database(&dir);
    let s = session("stop-and-detach");
    let stepped = SteppedProcess::over(&path, &s, Scripts::of([Script::UntilStopped])).await;
    let p = Arc::clone(&stepped.process);
    let _watching = p
        .runtime
        .attach(&s, Attach::collecting())
        .await
        .expect("the attach lands");
    let leaving = p
        .runtime
        .attach(&s, Attach::collecting())
        .await
        .expect("the attach lands");
    let run = p.start_on(&s, StartRun::new("q")).await;
    p.until_status(&run, RunStatus::Running).await;
    until_opened(&path, &s, run).await;
    let before_the_fault = journal_in_the_file(&path, &s);

    let lock = HeldWriteLock::take(&path);
    drop(leaving);
    let answer = tokio::time::timeout(
        PATIENCE_UNDER_LOCK,
        p.runtime.stop(&run, CancelCause::External, None),
    )
    .await
    .expect("the stop answers at the next refused try");
    assert!(
        matches!(answer, Ok(StopOutcome::StopNotRecorded { .. })),
        "the stop did not answer that it is not recorded yet: {answer:?}"
    );
    assert_eq!(
        p.runtime.facts(&run).map(|facts| facts.run().status),
        Some(RunStatus::Running)
    );

    lock.release();
    assert_eq!(p.ended(&run, PATIENCE).await, RunStatus::Cancelled);
    idle(&p, PATIENCE).await;
    let events = journal_in_the_file(&path, &s);
    assert_dense_and_each_event_once(&events);
    assert_eq!(
        kinds(&events[before_the_fault.len()..]),
        ["observer_detached", "stop_requested", "usage", "cancelled"],
        "the owed events landed out of order"
    );
    let compared = stepped.prefixes_compared().await;
    assert_eq!(compared.lengths, (0..=events.len()).collect::<Vec<_>>());
    assert_eq!(
        compared.run_reads_deferred, 0,
        "no run was queued, so no check had to skip run()"
    );
}

/// A run queued behind a run whose ending a held write lock refuses does
/// not start while the ending is owed, and the journal and the runtime both
/// keep the first run holding the session. Once the lock goes, the ending
/// lands, then the queued run starts and finishes. After every event the
/// store commits, the runtime agrees with the journal folded alone.
#[tokio::test]
async fn a_run_queued_behind_an_ending_a_held_write_lock_refuses_starts_once_it_lands() {
    let dir = tempfile::tempdir().unwrap();
    let path = database(&dir);
    let s = session("queued-behind-ending");
    let stepped = SteppedProcess::over(
        &path,
        &s,
        Scripts::of([Script::UntilStopped, Script::Answer("second")]),
    )
    .await;
    let p = Arc::clone(&stepped.process);
    let first = p.start_on(&s, StartRun::new("first")).await;
    p.until_status(&first, RunStatus::Running).await;
    until_opened(&path, &s, first).await;
    let second = p.start_on(&s, queued(StartRun::new("second"))).await;
    p.until_status(&second, RunStatus::Queued).await;
    let before_the_fault = journal_in_the_file(&path, &s);

    let lock = HeldWriteLock::take(&path);
    assert!(p.runtime.cancel(&first, CancelCause::External, None));
    let answer = tokio::time::timeout(
        PATIENCE_UNDER_LOCK,
        p.runtime.stop(&first, CancelCause::External, None),
    )
    .await
    .expect("the stop answers at the next refused try");
    assert!(
        matches!(
            answer,
            Ok(StopOutcome::StopNotRecorded { .. } | StopOutcome::EndingNotRecorded { .. })
        ),
        "the stop did not answer that the run's events are not recorded yet: {answer:?}"
    );
    assert_eq!(
        p.runtime.facts(&second).map(|facts| facts.run().status),
        Some(RunStatus::Queued),
        "the queued run started while the run ahead owed its ending"
    );

    lock.release();
    assert_eq!(p.ended(&first, PATIENCE).await, RunStatus::Cancelled);
    assert_eq!(p.ended(&second, PATIENCE).await, RunStatus::Finished);
    idle(&p, PATIENCE).await;
    let events = journal_in_the_file(&path, &s);
    assert_dense_and_each_event_once(&events);
    let landed = &events[before_the_fault.len()..];
    let place = |run: RunId, wanted: &str| {
        landed
            .iter()
            .position(|event| event.run_id == Some(run) && kind(event) == wanted)
            .unwrap_or_else(|| panic!("no `{wanted}` of {run} in {:?}", kinds(landed)))
    };
    assert!(place(first, "stop_requested") < place(first, "cancelled"));
    assert!(place(first, "cancelled") < place(second, "started"));
    let compared = stepped.prefixes_compared().await;
    assert_eq!(compared.lengths, (0..=events.len()).collect::<Vec<_>>());
    assert_eq!(
        compared.run_reads_deferred, 1,
        "run() is skipped only while the queued run's `Queued` waits at the gate"
    );
}

/// Two runs queued behind a run whose ending a held write lock refuses do
/// not start while the ending is owed. Once the lock goes, the ending lands,
/// and the queued runs start in the order they were accepted, the later one
/// only once the earlier has ended. The runtime has no view of its line of
/// runs a test outside the crate can read, so the order is read from the
/// `started` events in the journal. After every event the store commits,
/// the runtime agrees with the journal folded alone.
#[tokio::test]
async fn runs_queued_behind_an_ending_a_held_write_lock_refuses_start_in_the_order_accepted() {
    let dir = tempfile::tempdir().unwrap();
    let path = database(&dir);
    let s = session("two-queued-behind-ending");
    let stepped = SteppedProcess::over(
        &path,
        &s,
        Scripts::of([
            Script::UntilStopped,
            Script::Answer("second"),
            Script::Answer("third"),
        ]),
    )
    .await;
    let p = Arc::clone(&stepped.process);
    let first = p.start_on(&s, StartRun::new("first")).await;
    p.until_status(&first, RunStatus::Running).await;
    until_opened(&path, &s, first).await;
    let second = p.start_on(&s, queued(StartRun::new("second"))).await;
    p.until_status(&second, RunStatus::Queued).await;
    let third = p.start_on(&s, queued(StartRun::new("third"))).await;
    p.until_status(&third, RunStatus::Queued).await;

    let lock = HeldWriteLock::take(&path);
    assert!(p.runtime.cancel(&first, CancelCause::External, None));
    let answer = tokio::time::timeout(
        PATIENCE_UNDER_LOCK,
        p.runtime.stop(&first, CancelCause::External, None),
    )
    .await
    .expect("the stop answers at the next refused try");
    assert!(
        matches!(
            answer,
            Ok(StopOutcome::StopNotRecorded { .. } | StopOutcome::EndingNotRecorded { .. })
        ),
        "the stop did not answer that the run's events are not recorded yet: {answer:?}"
    );
    for waiting in [second, third] {
        assert_eq!(
            p.runtime.facts(&waiting).map(|facts| facts.run().status),
            Some(RunStatus::Queued),
            "a queued run started while the run ahead owed its ending"
        );
    }

    lock.release();
    assert_eq!(p.ended(&first, PATIENCE).await, RunStatus::Cancelled);
    assert_eq!(p.ended(&second, PATIENCE).await, RunStatus::Finished);
    assert_eq!(p.ended(&third, PATIENCE).await, RunStatus::Finished);
    idle(&p, PATIENCE).await;
    let events = journal_in_the_file(&path, &s);
    assert_dense_and_each_event_once(&events);
    let runs_in_order_of = |wanted: &str| -> Vec<RunId> {
        events
            .iter()
            .filter(|event| kind(event) == wanted)
            .filter_map(|event| event.run_id)
            .collect()
    };
    assert_eq!(runs_in_order_of("accepted"), [first, second, third]);
    assert_eq!(
        runs_in_order_of("started"),
        runs_in_order_of("accepted"),
        "the runs started in another order than they were accepted"
    );
    let place = |run: RunId, wanted: &str| {
        events
            .iter()
            .position(|event| event.run_id == Some(run) && kind(event) == wanted)
            .unwrap_or_else(|| panic!("no `{wanted}` of {run} in {:?}", kinds(&events)))
    };
    assert!(place(first, "cancelled") < place(second, "started"));
    assert!(
        place(second, "finished") < place(third, "started"),
        "the third run started before the second ended"
    );
    let compared = stepped.prefixes_compared().await;
    assert_eq!(compared.lengths, (0..=events.len()).collect::<Vec<_>>());
    assert_eq!(
        compared.run_reads_deferred, 2,
        "run() is skipped only while each queued run's `Queued` waits at the gate"
    );
}

/// Whether the given payload is an observer's detach.
fn is_detach(payload: &SessionEventPayload) -> bool {
    matches!(
        payload,
        SessionEventPayload::Lifecycle(LifecycleEvent::ObserverDetached { .. })
    )
}

/// Checks that each try in the given list came 5s after the one before it:
/// never sooner, and later only by what a loaded machine adds. A retry
/// every 10s still fails.
fn assert_tried_every_5s(tries: &[Instant]) {
    for (number, pair) in tries.windows(2).enumerate() {
        let wait = pair[1] - pair[0];
        assert!(
            (Duration::from_millis(4_950)..=Duration::from_millis(8_000)).contains(&wait),
            "try {} came {wait:?} after the one before it, not 5s",
            number + 2
        );
    }
}

/// A detach the store refuses with a refusal no later try can pass is tried
/// every 5s and never given up. Its fifth and sixth refused tries are each a
/// stalled journal naming the request class, and no try before them is.
/// Once the store takes it, it lands once, with the id the stall named. The
/// refusal comes from a wrapper over the SQLite store, since an open SQLite
/// connection has no such refusal to time. The wrapper notes when each try
/// comes to it, so the waits between tries are measured at the store.
#[tokio::test]
async fn a_detach_refused_for_good_is_tried_every_5s_and_lands_once_taken() {
    let dir = tempfile::tempdir().unwrap();
    let path = database(&dir);
    let s = session("refused-for-good");
    let refusing = Mutex::new(None);
    let p = Process::over_journal(&path, Scripts::default(), |sqlite| {
        let wrapper = Arc::new(RefusingFor::new(sqlite, is_detach));
        *refusing.lock().unwrap() = Some(Arc::clone(&wrapper));
        wrapper
    })
    .await;
    let refusing = refusing.into_inner().unwrap().unwrap();
    let mut operator_events = p.runtime.operator_events();
    let _watching = p
        .runtime
        .attach(&s, Attach::collecting())
        .await
        .expect("the attach lands");
    let leaving = p
        .runtime
        .attach(&s, Attach::collecting())
        .await
        .expect("the attach lands");

    refusing.armed.send_replace(true);
    drop(leaving);
    eventually("the store refuses the detach twice", PATIENCE, || {
        refusing.tries_of_picked_events().len() >= 2
    })
    .await;
    assert_tried_every_5s(&refusing.tries_of_picked_events());
    let stalls = stalls_through_attempt(&mut operator_events, 6, PATIENCE_UNDER_LOCK).await;
    assert_eq!(
        stalls.iter().map(|stall| stall.attempt).collect::<Vec<_>>(),
        [5, 6],
        "the stalls did not begin at the fifth attempt and go on at the sixth"
    );
    let stall = stalls.last().unwrap();
    assert_eq!(stalls[0].event_id, stall.event_id);
    assert_eq!(stall.refusal_class, aura::journal::RefusalClass::Request);
    assert_eq!(stall.event_type.as_deref(), Some("observer_detached"));
    let refused_tries = refusing.tries_of_picked_events();
    assert_eq!(
        refused_tries.len(),
        6,
        "the stall at the sixth attempt came at another try"
    );
    assert_tried_every_5s(&refused_tries);

    refusing.armed.send_replace(false);
    eventually("the detach lands", PATIENCE, || {
        kinds(&journal_in_the_file(&path, &s)).contains(&"observer_detached".to_owned())
    })
    .await;
    let tries = refusing.tries_of_picked_events();
    assert_eq!(
        tries.len(),
        7,
        "the detach landed at another try than the seventh"
    );
    assert_tried_every_5s(&tries);
    let events = journal_in_the_file(&path, &s);
    assert_dense_and_each_event_once(&events);
    assert_eq!(
        kinds(&events),
        [
            "observer_attached",
            "observer_attached",
            "observer_detached"
        ]
    );
    assert_eq!(events[2].id, stall.event_id);
}

// ---------------------------------------------------------------------------
// Restart against the same database
// ---------------------------------------------------------------------------

/// Runs the given steps in a process over the given file, on an async
/// runtime of its own, and then stops the process without warning: the
/// async runtime is shut down with every task of the process on it, so
/// nothing the process owes its journal is written after the steps, and
/// its connection to the file closes. The steps' answer is returned.
fn process_that_stops_without_warning<F, Fut, T>(
    path: &Path,
    scripts: Scripts,
    journal: fn(Arc<dyn JournalStore>) -> Arc<dyn JournalStore>,
    steps: F,
) -> T
where
    F: FnOnce(Arc<Process>) -> Fut + Send + 'static,
    Fut: std::future::Future<Output = T>,
    T: Send + 'static,
{
    let path = path.to_path_buf();
    std::thread::spawn(move || {
        let tokio_runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("the stopped process's async runtime builds");
        let answer = tokio_runtime.block_on(async move {
            let process = Arc::new(Process::over_journal(&path, scripts, journal).await);
            steps(process).await
        });
        tokio_runtime.shutdown_background();
        answer
    })
    .join()
    .expect("the stopped process's steps panicked")
}

/// A process that stops without warning leaves a claim and a finished run
/// on the journal. The process started after it over the same file, with a
/// run store of its own and nothing else carried over, needs no step to
/// take the session up. Its first opening journals one `ObserversReset`
/// right after the last stored event. Once it has let the session go, its
/// next opening, for a start, journals none. The new run's events go on
/// from there, with no gap and no number used twice, and a claim on the
/// session is granted.
#[tokio::test]
async fn a_restarted_process_takes_the_session_up_after_its_last_stored_event() {
    let dir = tempfile::tempdir().unwrap();
    let path = database(&dir);
    let s = session("restart");
    process_that_stops_without_warning(
        &path,
        Scripts::of([Script::Answer("one")]),
        |sqlite| sqlite,
        {
            let s = s.clone();
            move |p| async move {
                let claim = p
                    .runtime
                    .attach(&s, Attach::claiming(ClaimToken::mint()))
                    .await
                    .expect("the claim on a fresh session is granted");
                let run = p.start_on(&s, StartRun::new("one")).await;
                assert_eq!(p.ended(&run, PATIENCE).await, RunStatus::Finished);
                idle(&p, PATIENCE).await;
                // The process stops without warning, so its claim is never
                // let go.
                std::mem::forget(claim);
            }
        },
    );
    let stored = journal_in_the_file(&path, &s);
    assert_eq!(kind(stored.last().unwrap()), "finished");

    let p = Process::over(&path, Scripts::of([Script::Answer("two")])).await;
    let watching = p
        .runtime
        .attach(&s, Attach::collecting())
        .await
        .expect("an attach on the old session goes ahead");
    watching.detach().await;
    eventually(
        "the restarted process lets the session go",
        PATIENCE,
        || p.runtime.observer_counts(&s).is_none(),
    )
    .await;
    let run = p.start_on(&s, StartRun::new("two")).await;
    assert_eq!(p.ended(&run, PATIENCE).await, RunStatus::Finished);
    let claim = p
        .runtime
        .attach(&s, Attach::claiming(ClaimToken::mint()))
        .await
        .expect("a claim on the old session is granted");

    let events = journal_in_the_file(&path, &s);
    assert_dense_and_each_event_once(&events);
    assert_eq!(
        events[..stored.len()]
            .iter()
            .map(|event| event.id)
            .collect::<Vec<_>>(),
        stored.iter().map(|event| event.id).collect::<Vec<_>>(),
        "the stored events are kept as they were"
    );
    let after_restart = kinds(&events[stored.len()..]);
    assert_eq!(
        after_restart[..3],
        ["observers_reset", "observer_attached", "observer_detached"]
    );
    assert_eq!(after_restart[3], "accepted");
    assert_eq!(
        after_restart
            .iter()
            .filter(|kind| *kind == "observers_reset")
            .count(),
        1,
        "the session got a reset on a later opening: {after_restart:?}"
    );
    assert_eq!(
        FoldedSession::of(&events).claimant(),
        Some(claim.observer().id.clone()),
        "the journal alone folds to the claim held after the restart"
    );
    assert!(FoldedSession::of(&events).line_of_runs().is_empty());
}

/// Whether the given payload is a run's terminal event.
fn is_terminal(payload: &SessionEventPayload) -> bool {
    matches!(
        payload,
        SessionEventPayload::Lifecycle(
            LifecycleEvent::Finished { .. }
                | LifecycleEvent::Cancelled { .. }
                | LifecycleEvent::Failed { .. }
        )
    )
}

fn refusing_endings_for_good(sqlite: Arc<dyn JournalStore>) -> Arc<dyn JournalStore> {
    let refusing = RefusingFor::new(sqlite, is_terminal);
    refusing.armed.send_replace(true);
    Arc::new(refusing)
}

/// The events a process owes its journal live in its memory only, so a
/// process that stops before the store takes them loses them. This test
/// shows that loss, which is known and not wanted: a run's ending the store
/// refuses for good is owed when the process stops, and is never written.
///
/// The process started after it over the same file says this about the
/// run: `facts()` has none and `run()` finds none, since its run store is
/// new and the old process's records are gone, so the run routes answer
/// 404. The session too reads as `None`, as the run store has none of its
/// runs. The journal still holds the run's events up to its stop, with no
/// ending, so a fold of the journal alone keeps the run holding the
/// session. The restarted process does not hold it: a start on the session
/// goes ahead and finishes.
#[tokio::test]
async fn an_ending_owed_when_the_process_stops_is_lost() {
    let dir = tempfile::tempdir().unwrap();
    let path = database(&dir);
    let s = session("lost-ending");
    let run = process_that_stops_without_warning(
        &path,
        Scripts::of([Script::UntilStopped]),
        refusing_endings_for_good,
        {
            let (s, path) = (s.clone(), path.clone());
            move |p| async move {
                let run = p.start_on(&s, StartRun::new("q")).await;
                p.until_status(&run, RunStatus::Running).await;
                until_opened(&path, &s, run).await;
                let answer = p.runtime.stop(&run, CancelCause::External, None).await;
                assert!(
                    matches!(answer, Ok(StopOutcome::Stopping(_))),
                    "the stop was not recorded: {answer:?}"
                );
                eventually("the store refuses the run's ending", PATIENCE, || {
                    kinds_of_run(&journal_in_the_file(&path, &s), run)
                        .last()
                        .is_some_and(|kind| kind == "usage")
                })
                .await;
                run
            }
        },
    );
    let stored = journal_in_the_file(&path, &s);
    assert_eq!(
        kinds_of_run(&stored, run),
        [
            "accepted",
            "started",
            "session_info",
            "stop_requested",
            "usage"
        ],
        "the run's ending was written"
    );
    assert_eq!(FoldedSession::of(&stored).line_of_runs(), [run]);

    let p = Process::over(&path, Scripts::of([Script::Answer("again")])).await;
    assert!(p.runtime.facts(&run).is_none());
    assert!(matches!(p.runtime.run(&run).await, Ok(None)));
    assert!(matches!(p.runtime.session(&s).await, Ok(None)));
    let latest = p
        .runtime
        .latest_event(&s)
        .await
        .expect("the journal store reads")
        .expect("the journal store holds the session");
    assert_eq!(
        latest,
        SessionEventRef::from(stored.last().unwrap().as_ref())
    );

    let again = p.start_on(&s, StartRun::new("again")).await;
    assert_eq!(p.ended(&again, PATIENCE).await, RunStatus::Finished);
    let events = journal_in_the_file(&path, &s);
    assert_dense_and_each_event_once(&events);
    assert_eq!(
        kinds_of_run(&events, run),
        [
            "accepted",
            "started",
            "session_info",
            "stop_requested",
            "usage"
        ],
        "the lost ending was written after the restart"
    );
    assert_eq!(
        FoldedSession::of(&events).line_of_runs(),
        [run],
        "the journal alone still has the run holding the session"
    );
    assert!(matches!(p.runtime.run(&run).await, Ok(None)));
}

/// A buffer the log of a test is written to.
#[derive(Default)]
struct LogText(Mutex<Vec<u8>>);

impl std::io::Write for &LogText {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        self.0.lock().unwrap().extend_from_slice(bytes);
        Ok(bytes.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

/// A drain whose grace runs out while a run's stop is owed behind a held
/// write lock seals the session's writer and hands the run's owed events
/// back. It logs them by event and run id, and counts them on
/// `aura.journal.events_lost_at_shutdown`. None of them is written, even
/// once the lock goes.
#[tokio::test]
async fn a_drain_under_a_held_write_lock_logs_and_counts_what_it_hands_back() {
    aura::metrics::init(false).expect("the metrics start");
    let log = Arc::new(LogText::default());
    let _logging = tracing::subscriber::set_default(
        tracing_subscriber::fmt()
            .with_writer(Arc::clone(&log))
            .with_max_level(tracing::Level::INFO)
            .with_ansi(false)
            .finish(),
    );
    let _second_dispatcher = tracing::Dispatch::new(tracing::subscriber::NoSubscriber::default());
    let dir = tempfile::tempdir().unwrap();
    let path = database(&dir);
    let s = session("drain");
    let p = Process::over(&path, Scripts::of([Script::UntilStopped])).await;
    let run = p.start_on(&s, StartRun::new("q")).await;
    p.until_status(&run, RunStatus::Running).await;
    until_opened(&path, &s, run).await;
    let before_the_fault = journal_in_the_file(&path, &s);

    let lock = HeldWriteLock::take(&path);
    let drain_began = tokio::time::Instant::now();
    tokio::time::timeout(PATIENCE, p.runtime.drain(Duration::from_millis(500)))
        .await
        .expect("the drain ends once its grace runs out");

    let text = String::from_utf8(log.0.lock().unwrap().clone()).unwrap();
    let sealed: Vec<&str> = text
        .lines()
        .filter(|line| line.contains("still owed events when shutdown sealed its writer"))
        .collect();
    assert_eq!(sealed.len(), 1, "{text}");
    assert!(sealed[0].contains(&s.to_string()), "{sealed:?}");
    // The stop's try was at the store, waiting out the lock, when the
    // writer was sealed. The run's closing reading and ending were behind
    // it.
    let in_the_line = |state: &str| -> usize {
        let after = sealed[0]
            .split(&format!(" {state}=["))
            .nth(1)
            .unwrap_or_else(|| panic!("no `{state}` list in {sealed:?}"));
        let list = &after[..after.find(']').unwrap()];
        assert!(
            list.is_empty()
                || list.matches(&format!("(run {run})")).count() == list.matches('"').count() / 2,
            "an event of `{state}` is logged without its run: {list}"
        );
        list.matches('"').count() / 2
    };
    assert_eq!(
        (
            in_the_line("uncertain"),
            in_the_line("refused"),
            in_the_line("not_tried")
        ),
        (1, 0, 2),
        "{sealed:?}"
    );
    let metrics = aura::metrics::render_prometheus().expect("the metrics render");
    for series in [
        r#"aura_journal_events_lost_at_shutdown_total{aura_state="uncertain"} 1"#,
        r#"aura_journal_events_lost_at_shutdown_total{aura_state="not_tried"} 2"#,
    ] {
        assert!(
            metrics.contains(series),
            "missing `{series}` in:\n{metrics}"
        );
    }

    // The try still at the store when the writer was sealed waits out
    // SQLite's 5s lock timeout. The lock is held past it, so that try is
    // refused too and nothing lands.
    tokio::time::sleep_until(drain_began + Duration::from_secs(6)).await;
    lock.release();
    assert_eq!(
        kinds(&journal_in_the_file(&path, &s)),
        kinds(&before_the_fault),
        "an event the drain handed back was written"
    );
}

/// Puts the given path's permissions back when dropped, so the temp dir
/// can be removed whatever the test did to them.
#[cfg(unix)]
struct PermissionsPutBack(PathBuf, std::fs::Permissions);

#[cfg(unix)]
impl Drop for PermissionsPutBack {
    fn drop(&mut self) {
        let _ = std::fs::set_permissions(&self.0, self.1.clone());
    }
}

/// Changes the given path's permissions to the given mode until the
/// returned guard is dropped.
#[cfg(unix)]
fn with_mode(path: &Path, mode: u32) -> PermissionsPutBack {
    use std::os::unix::fs::PermissionsExt;
    let before = std::fs::metadata(path).unwrap().permissions();
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode)).unwrap();
    PermissionsPutBack(path.to_path_buf(), before)
}

/// Why the faults above hold the write lock rather than take the file's
/// permissions away: SQLite writes through the database file and its side
/// files once it has them open, so a journal file made read-only, a
/// directory without write permission, and a file moved away after the
/// store opened it do not refuse the open store's writes.
#[cfg(unix)]
#[tokio::test]
async fn an_open_store_writes_through_a_file_made_read_only_or_moved() {
    let dir = tempfile::tempdir().unwrap();
    let path = database(&dir);
    let s = session("permissions");
    let p = Process::over(&path, Scripts::default()).await;
    let first = p
        .runtime
        .attach(&s, Attach::collecting())
        .await
        .expect("the attach lands");

    let file_read_only = with_mode(&path, 0o444);
    let directory_read_only = with_mode(dir.path(), 0o500);
    let second = p
        .runtime
        .attach(&s, Attach::collecting())
        .await
        .expect("the attach lands though the file and its directory are read-only");
    drop(directory_read_only);
    drop(file_read_only);

    let moved = dir.path().join("moved.db");
    std::fs::rename(&path, &moved).unwrap();
    let third = p
        .runtime
        .attach(&s, Attach::collecting())
        .await
        .expect("the attach lands though the file has moved");
    let journals = p.store.journals();
    let newest = journals.latest(&s).await.unwrap().unwrap();
    let stored = journals
        .read(&s, SequenceNumber::FIRST, newest, 16)
        .await
        .expect("the store reads its journal");
    assert_eq!(
        stored.iter().map(JournalEntry::seq).collect::<Vec<_>>(),
        [1, 2, 3].map(|n| SequenceNumber::try_from(n).unwrap()),
        "every attach was written"
    );
    drop((first, second, third));
}
