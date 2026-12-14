use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use aura_events::agent::{AgentEvent, AgentEventPayload};
use aura_events::event_types::EventType;
use aura_events::run::{CancelCause, LifecycleEvent, Liveness, SessionEvent, SessionEventPayload};
use aura_events::{
    RunId, SequenceNumber, SessionEventId, SessionId, Timestamp, TokenCount, TokenUsage,
};
use tokio::sync::{oneshot, watch};
use tokio::time::Instant;

use super::{OneShotRefused, RefusalClass, SessionJournalStalled};
use crate::journal::{JournalEventKind, JournalProjection, SessionJournal};
use crate::session_store::{
    InMemoryJournalStore, JournalEntry, JournalStore, SessionStoreError, StoreFault,
};

/// One append that reached the scripted store.
#[derive(Debug, Clone)]
struct StoreTry {
    id: SessionEventId,
    at: Timestamp,
    /// When the try reached the store, on the test's clock.
    reached_at: Instant,
    landed: bool,
}

/// An in-memory journal store that refuses appends on cue and notes every
/// append that reaches it.
struct ScriptedStore {
    inner: InMemoryJournalStore,
    /// The answers for the next appends, one each: a refusal, or `None` to
    /// take the append. Read before `refusal`.
    cued: Mutex<VecDeque<Option<SessionStoreError>>>,
    /// The refusal every append gets while no answer is cued, or `None` to
    /// take it.
    refusal: Mutex<Option<SessionStoreError>>,
    /// How many of the next appends panic. Read before any cued answer.
    panicking_appends: Mutex<usize>,
    /// The gate the next append waits at before it is answered.
    next_append_gate: Mutex<Option<StoreSideGate>>,
    tries: watch::Sender<Vec<StoreTry>>,
}

/// The store's side of a held append: it says the append has reached the
/// store, then waits to be let go.
struct StoreSideGate {
    arrival: oneshot::Sender<()>,
    release: oneshot::Receiver<()>,
}

/// The test's side of a held append.
struct HeldAppend {
    arrival: oneshot::Receiver<()>,
    release: oneshot::Sender<()>,
}

impl ScriptedStore {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            inner: InMemoryJournalStore::new(),
            cued: Mutex::new(VecDeque::new()),
            refusal: Mutex::new(None),
            panicking_appends: Mutex::new(0),
            next_append_gate: Mutex::new(None),
            tries: watch::channel(Vec::new()).0,
        })
    }

    fn refusing(refusal: SessionStoreError) -> Arc<Self> {
        let store = Self::new();
        store.refuse_every_append(Some(refusal));
        store
    }

    fn refuse_every_append(&self, refusal: Option<SessionStoreError>) {
        *self.refusal.lock().unwrap() = refusal;
    }

    fn cue(&self, answers: impl IntoIterator<Item = Option<SessionStoreError>>) {
        self.cued.lock().unwrap().extend(answers);
    }

    fn panic_on_next_appends(&self, count: usize) {
        *self.panicking_appends.lock().unwrap() = count;
    }

    /// Holds the next append open, before it is answered, until the test
    /// lets it go.
    fn hold_next_append(&self) -> HeldAppend {
        let (arrival_sender, arrival) = oneshot::channel();
        let (release, release_receiver) = oneshot::channel();
        *self.next_append_gate.lock().unwrap() = Some(StoreSideGate {
            arrival: arrival_sender,
            release: release_receiver,
        });
        HeldAppend { arrival, release }
    }

    fn tries(&self) -> Vec<StoreTry> {
        self.tries.borrow().clone()
    }

    fn note_try(&self, id: SessionEventId, at: Timestamp, landed: bool) {
        self.tries.send_modify(|tries| {
            tries.push(StoreTry {
                id,
                at,
                reached_at: Instant::now(),
                landed,
            });
        });
    }

    /// Waits until at least the given number of appends reached the store,
    /// and returns them all.
    async fn wait_for_tries(&self, count: usize) -> Vec<StoreTry> {
        self.wait_for(|tries| tries.len() >= count).await
    }

    /// Waits until at least the given number of appends landed, and returns
    /// every try.
    async fn wait_for_landed(&self, count: usize) -> Vec<StoreTry> {
        self.wait_for(|tries| tries.iter().filter(|try_| try_.landed).count() >= count)
            .await
    }

    async fn wait_for(&self, enough: impl FnMut(&Vec<StoreTry>) -> bool) -> Vec<StoreTry> {
        let mut tries = self.tries.subscribe();
        tokio::time::timeout(Duration::from_secs(3600), tries.wait_for(enough))
            .await
            .expect("the tries reach the store within an hour")
            .expect("the store is open")
            .clone()
    }

    /// What the store holds of the test session, as labels.
    async fn stored(&self) -> Vec<String> {
        self.inner
            .read(&session(), SequenceNumber::FIRST, seq(1000), 1000)
            .await
            .unwrap()
            .into_iter()
            .map(|entry| match entry {
                JournalEntry::Event(event) => label(&event),
                JournalEntry::Undecodable { seq, .. } => format!("undecodable {seq}"),
            })
            .collect()
    }

    /// The events the store holds of the test session.
    async fn stored_events(&self) -> Vec<Arc<SessionEvent>> {
        self.inner
            .read(&session(), SequenceNumber::FIRST, seq(1000), 1000)
            .await
            .unwrap()
            .into_iter()
            .filter_map(|entry| match entry {
                JournalEntry::Event(event) => Some(event),
                JournalEntry::Undecodable { .. } => None,
            })
            .collect()
    }
}

#[async_trait::async_trait]
impl JournalStore for ScriptedStore {
    async fn append(
        &self,
        session: &SessionId,
        expected: Option<SequenceNumber>,
        id: SessionEventId,
        run_id: Option<RunId>,
        at: Timestamp,
        payload: SessionEventPayload,
    ) -> Result<Arc<SessionEvent>, SessionStoreError> {
        let gate = self.next_append_gate.lock().unwrap().take();
        if let Some(gate) = gate {
            let _ = gate.arrival.send(());
            let _ = gate.release.await;
        }
        let panics = {
            let mut panicking_appends = self.panicking_appends.lock().unwrap();
            let panics = *panicking_appends > 0;
            *panicking_appends = panicking_appends.saturating_sub(1);
            panics
        };
        if panics {
            self.note_try(id, at, false);
            panic!("the scripted store panics on cue");
        }
        let cued = self.cued.lock().unwrap().pop_front();
        let refusal = cued.unwrap_or_else(|| self.refusal.lock().unwrap().clone());
        let answer = match refusal {
            Some(refusal) => Err(refusal),
            None => {
                self.inner
                    .append(session, expected, id, run_id, at, payload)
                    .await
            }
        };
        self.note_try(id, at, answer.is_ok());
        answer
    }

    async fn read(
        &self,
        session: &SessionId,
        from: SequenceNumber,
        to: SequenceNumber,
        limit: usize,
    ) -> Result<Vec<JournalEntry>, SessionStoreError> {
        self.inner.read(session, from, to, limit).await
    }

    async fn latest(
        &self,
        session: &SessionId,
    ) -> Result<Option<SequenceNumber>, SessionStoreError> {
        self.inner.latest(session).await
    }
}

/// A projection that notes whether the journal was fenced (two writers
/// detected).
#[derive(Clone, Default)]
struct FenceNotes {
    fenced: Arc<AtomicBool>,
}

#[async_trait::async_trait]
impl JournalProjection for FenceNotes {
    async fn apply(&self, _: &SessionEvent) {}

    fn fenced(&self, _: &SessionId, _: &SessionStoreError) {
        self.fenced.store(true, Ordering::SeqCst);
    }
}

/// The stalled reports a journal's writer gave.
#[derive(Clone)]
struct StalledReports(watch::Sender<Vec<SessionJournalStalled>>);

impl StalledReports {
    fn all(&self) -> Vec<SessionJournalStalled> {
        self.0.borrow().clone()
    }

    async fn wait_for(&self, count: usize) -> Vec<SessionJournalStalled> {
        let mut reports = self.0.subscribe();
        tokio::time::timeout(
            Duration::from_secs(3600),
            reports.wait_for(|reports| reports.len() >= count),
        )
        .await
        .expect("the reports come within an hour")
        .expect("the reports are open")
        .clone()
    }
}

fn session() -> SessionId {
    SessionId::new("sess_1").unwrap()
}

fn seq(n: u64) -> SequenceNumber {
    SequenceNumber::try_from(n).expect("test sequence numbers start at 1")
}

/// A refusal a later try can get through.
fn recoverable() -> SessionStoreError {
    SessionStoreError::Recoverable(StoreFault::new(std::io::Error::other("store busy")))
}

/// A refusal not known to pass.
fn lasting() -> SessionStoreError {
    SessionStoreError::Request {
        reason: "disk full".to_owned(),
    }
}

fn conflict() -> SessionStoreError {
    SessionStoreError::Conflict {
        expected: None,
        actual: Some(seq(1)),
    }
}

fn said(text: &str) -> SessionEventPayload {
    SessionEventPayload::Agent(AgentEvent::single_agent(AgentEventPayload::TextDelta {
        content: text.to_owned(),
    }))
}

fn started() -> SessionEventPayload {
    SessionEventPayload::Lifecycle(LifecycleEvent::Started {
        agent: "sre".to_owned(),
        prompt: "hi".to_owned(),
        timeout: None,
        liveness: Liveness::default(),
    })
}

fn claims_exhausted() -> SessionEventPayload {
    SessionEventPayload::Lifecycle(LifecycleEvent::ClaimsExhausted)
}

fn stop_requested() -> SessionEventPayload {
    SessionEventPayload::Lifecycle(LifecycleEvent::StopRequested {
        cause: CancelCause::External,
        reason: None,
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

/// An agent text's content, or any other event's wire type.
fn label(event: &SessionEvent) -> String {
    match &event.payload {
        SessionEventPayload::Agent(AgentEvent {
            payload: AgentEventPayload::TextDelta { content },
            ..
        }) => content.clone(),
        _ => EventType::name_of_event(event).unwrap_or_else(|| "unknown".to_owned()),
    }
}

/// Opens the test session's journal over the given store, with a projection
/// that notes a fence and the writer's stalled reports kept.
async fn open(store: &Arc<ScriptedStore>) -> (SessionJournal, StalledReports, FenceNotes) {
    let reports = StalledReports(watch::channel(Vec::new()).0);
    let fence_notes = FenceNotes::default();
    let journal = SessionJournal::open_reporting_stalls(
        session(),
        Arc::clone(store) as Arc<dyn JournalStore>,
        Box::new(fence_notes.clone()),
        Arc::new({
            let reports = reports.clone();
            move |report: &SessionJournalStalled| {
                reports
                    .0
                    .send_modify(|reports| reports.push(report.clone()));
            }
        }),
    )
    .await
    .expect("the scripted store opens");
    (journal, reports, fence_notes)
}

/// The gaps between the given tries, in milliseconds.
fn gaps_in_millis(tries: &[StoreTry]) -> Vec<u128> {
    tries
        .windows(2)
        .map(|pair| (pair[1].reached_at - pair[0].reached_at).as_millis())
        .collect()
}

/// Every try of an owed event carries the id and time it was emitted with,
/// and it lands with them.
#[tokio::test(start_paused = true)]
async fn an_owed_event_keeps_its_id_and_time_on_every_try() {
    let store = ScriptedStore::refusing(recoverable());
    let (journal, _, _) = open(&store).await;
    let ending = journal.emit(Some(RunId::mint()), finished());
    let (id, at) = (ending.event().id, ending.event().at);

    journal.reserve_place().fill_owed(vec![ending]);
    store.wait_for_tries(4).await;
    store.refuse_every_append(None);
    let tries = store.wait_for_landed(1).await;

    assert_eq!(tries.len(), 5);
    for try_ in &tries {
        assert_eq!((try_.id, try_.at), (id, at));
    }
    let stored = store.stored_events().await;
    assert_eq!(stored.len(), 1);
    assert_eq!((stored[0].id, stored[0].at), (id, at));
}

/// A group of owed events goes in order. When the first lands and the
/// second is refused, nothing after the second lands, the rest of its group
/// or a later owed event, until it does.
#[tokio::test(start_paused = true)]
async fn a_partial_group_keeps_the_rest_owed_until_its_refused_event_lands() {
    let store = ScriptedStore::new();
    store.cue([None]);
    store.refuse_every_append(Some(lasting()));
    let (journal, _, _) = open(&store).await;
    let run = Some(RunId::mint());
    let group = ["a", "b", "c"].map(|text| journal.emit(run, said(text)));
    let refused_id = group[1].event().id;

    journal.reserve_place().fill_owed(group.into());
    journal
        .reserve_place()
        .fill_owed(vec![journal.emit(run, said("d"))]);
    store.wait_for_tries(3).await;
    tokio::time::sleep(Duration::from_secs(60)).await;

    assert_eq!(store.stored().await, ["a"]);
    let tries = store.tries();
    assert!(
        tries[1..].iter().all(|try_| try_.id == refused_id),
        "only the refused event was tried after the first landed"
    );

    store.refuse_every_append(None);
    store.wait_for_landed(4).await;
    assert_eq!(store.stored().await, ["a", "b", "c", "d"]);
}

/// A place whose producer drops it unfilled is let go, and the event
/// reserved behind it lands. While it is held, nothing behind it is
/// written.
#[tokio::test(start_paused = true)]
async fn a_dropped_producers_place_does_not_block_the_events_behind_it() {
    let store = ScriptedStore::new();
    let (journal, _, _) = open(&store).await;
    let held = journal.reserve_place();
    journal
        .reserve_place()
        .fill_owed(vec![journal.emit(None, claims_exhausted())]);

    tokio::time::sleep(Duration::from_secs(60)).await;
    assert!(
        store.tries().is_empty(),
        "a held place holds up what is behind it"
    );

    drop(held);
    store.wait_for_landed(1).await;
    assert_eq!(store.stored().await, ["claims_exhausted"]);
}

/// A one-shot write behind an owed event the store refuses is answered at
/// the owed event's next refused try, with that refusal, and is never
/// written: it does not pass the owed event, which keeps its place and
/// lands once the store takes it. A one-shot write after that lands behind
/// it.
#[tokio::test(start_paused = true)]
async fn a_one_shot_behind_a_refused_owed_event_is_refused_and_not_reordered() {
    let store = ScriptedStore::refusing(lasting());
    let (journal, _, _) = open(&store).await;
    let run = Some(RunId::mint());
    let owed = journal.emit(run, claims_exhausted());
    let owed_id = owed.event().id;
    journal.reserve_place().fill_owed(vec![owed]);
    store.wait_for_tries(1).await;

    let answer = journal.reserve_place().fill_once(run, started()).await;

    match answer {
        Err(OneShotRefused::BehindRefusedWrite(refused)) => {
            assert_eq!(refused.kind, JournalEventKind::ClaimsExhausted);
            assert_eq!(refused.error, lasting());
        }
        other => panic!("expected the one-shot refused behind the owed event, got {other:?}"),
    }
    assert_eq!(
        store.tries().len(),
        2,
        "answered at the owed event's next try"
    );
    assert!(store.tries().iter().all(|try_| try_.id == owed_id));

    store.refuse_every_append(None);
    store.wait_for_landed(1).await;
    let after = journal
        .reserve_place()
        .fill_once(run, said("after"))
        .await
        .expect("a one-shot after the owed event lands");
    assert_eq!(after.seq, seq(2));
    assert_eq!(store.stored().await, ["claims_exhausted", "after"]);
}

/// A one-shot write the store refuses at its turn is answered with the
/// refusal and not tried again, and the owed event behind it lands.
#[tokio::test(start_paused = true)]
async fn a_one_shot_refused_at_its_turn_is_tried_once() {
    let store = ScriptedStore::new();
    store.cue([Some(recoverable())]);
    let (journal, _, _) = open(&store).await;
    let run = Some(RunId::mint());
    let one_shot = journal.reserve_place();
    journal
        .reserve_place()
        .fill_owed(vec![journal.emit(run, stop_requested())]);

    let answer = one_shot.fill_once(run, started()).await;

    match answer {
        Err(OneShotRefused::Refused(refused)) => {
            assert_eq!(refused.kind, JournalEventKind::Started);
        }
        other => panic!("expected the one-shot's own refusal, got {other:?}"),
    }
    store.wait_for_landed(1).await;
    tokio::time::sleep(Duration::from_secs(60)).await;
    assert_eq!(store.tries().len(), 2);
    assert_eq!(store.stored().await, ["stop_requested"]);
}

/// A run's ending waits for every write reserved before it (the first
/// barrier), and its terminal event waits for every write reserved while
/// its closing readings were written (the second). The two resolve in
/// order, and what follows the terminal event's landing runs once it has
/// landed.
#[tokio::test(start_paused = true)]
async fn an_endings_terminal_event_waits_for_writes_reserved_while_its_readings_were_written() {
    let store = ScriptedStore::new();
    store.cue([None, None, Some(lasting())]);
    let (journal, _, _) = open(&store).await;
    let run = Some(RunId::mint());
    let earlier = journal.reserve_place();
    let terminal = journal.emit(run, finished());
    let terminal_id = terminal.event().id;
    let landed_terminals = Arc::new(Mutex::new(Vec::new()));

    journal.reserve_place().fill_ending(
        vec![journal.emit(run, said("r1")), journal.emit(run, said("r2"))],
        terminal,
        Box::new({
            let landed_terminals = Arc::clone(&landed_terminals);
            move |event: &Arc<SessionEvent>| {
                landed_terminals.lock().unwrap().push((event.id, event.seq));
            }
        }),
    );
    tokio::time::sleep(Duration::from_secs(60)).await;
    assert!(
        store.tries().is_empty(),
        "the readings wait for the earlier place"
    );

    let started = earlier.fill_once(run, started());
    started.await.expect("the earlier one-shot lands");
    store.wait_for_tries(3).await;
    journal
        .reserve_place()
        .fill_owed(vec![journal.emit(None, claims_exhausted())]);
    store.wait_for_landed(5).await;

    assert_eq!(
        store.stored().await,
        ["started", "r1", "r2", "claims_exhausted", "finished"]
    );
    assert_eq!(*landed_terminals.lock().unwrap(), [(terminal_id, seq(5))]);
}

/// An ending with no closing readings puts its terminal event at its own
/// place, ahead of the writes reserved after it.
#[tokio::test(start_paused = true)]
async fn an_ending_without_readings_lands_at_its_own_place() {
    let store = ScriptedStore::new();
    let (journal, _, _) = open(&store).await;
    let run = Some(RunId::mint());
    let ending = journal.reserve_place();
    journal
        .reserve_place()
        .fill_owed(vec![journal.emit(None, claims_exhausted())]);

    ending.fill_ending(Vec::new(), journal.emit(run, finished()), Box::new(|_| {}));
    store.wait_for_landed(2).await;

    assert_eq!(store.stored().await, ["finished", "claims_exhausted"]);
}

/// A write reserved on the condition that an earlier one-shot lands is let
/// go, filled or not, when that one-shot is refused, and the writes behind
/// it go on. When the one-shot lands, the conditional write is written.
#[tokio::test(start_paused = true)]
async fn a_conditional_place_is_let_go_when_the_write_it_depends_on_does_not_land() {
    let store = ScriptedStore::new();
    store.cue([Some(lasting())]);
    let (journal, _, _) = open(&store).await;
    let run = Some(RunId::mint());

    let accepted = journal.reserve_place();
    let stop = journal.reserve_place_if_landed(&accepted.outcome());
    journal
        .reserve_place()
        .fill_owed(vec![journal.emit(None, said("x"))]);
    accepted
        .fill_once(run, started())
        .await
        .expect_err("the store refuses the one-shot");
    store.wait_for_landed(1).await;
    stop.fill_owed(vec![journal.emit(run, stop_requested())]);
    tokio::time::sleep(Duration::from_secs(60)).await;
    assert_eq!(store.stored().await, ["x"]);

    let accepted = journal.reserve_place();
    let stop = journal.reserve_place_if_landed(&accepted.outcome());
    accepted
        .fill_once(run, started())
        .await
        .expect("the one-shot lands");
    stop.fill_owed(vec![journal.emit(run, stop_requested())]);
    store.wait_for_landed(3).await;
    assert_eq!(store.stored().await, ["x", "started", "stop_requested"]);
}

/// An owed event the store refuses as recoverable is tried again after
/// 50ms, then after twice the wait before, up to 5s.
#[tokio::test(start_paused = true)]
async fn a_recoverable_refusal_backs_off_from_50ms_doubling_to_5s() {
    let store = ScriptedStore::refusing(recoverable());
    let (journal, _, _) = open(&store).await;
    journal
        .reserve_place()
        .fill_owed(vec![journal.emit(None, finished())]);

    let tries = store.wait_for_tries(12).await;

    assert_eq!(
        gaps_in_millis(&tries[..12]),
        [50, 100, 200, 400, 800, 1600, 3200, 5000, 5000, 5000, 5000]
    );
}

/// An owed event the store refuses in a way not known to pass is tried
/// again every 5s, and never given up: after 25 tries it is still owed,
/// each refused try goes to the session's refusals, and it lands with its
/// id once the store takes it.
#[tokio::test(start_paused = true)]
async fn a_lasting_refusal_is_tried_every_5s_and_never_given_up() {
    let store = ScriptedStore::refusing(lasting());
    let (journal, _, _) = open(&store).await;
    let mut refusals = journal.refusals();
    let ending = journal.emit(Some(RunId::mint()), finished());
    let id = ending.event().id;
    journal.reserve_place().fill_owed(vec![ending]);

    let tries = store.wait_for_tries(25).await;

    assert!(gaps_in_millis(&tries[..25]).iter().all(|gap| *gap == 5000));
    for _ in 0..25 {
        let refused = refusals.take_sent().expect("each refused try is sent");
        assert_eq!(refused.kind, JournalEventKind::Ending);
        assert_eq!(refused.error, lasting());
    }
    store.refuse_every_append(None);
    store.wait_for_landed(1).await;
    assert_eq!(store.stored_events().await[0].id, id);
}

/// From an owed event's fifth attempt, each refused try is reported as a
/// stalled journal with the event's identity, its attempt and the class of
/// the refusal. Attempts 1 to 4 report nothing, and the next owed event
/// counts from 1 again.
#[tokio::test(start_paused = true)]
async fn a_stalled_journal_is_reported_from_the_fifth_attempt_and_resets_when_the_event_lands() {
    let store = ScriptedStore::refusing(lasting());
    let (journal, reports, _) = open(&store).await;
    let run = RunId::mint();
    let owed = journal.emit(Some(run), claims_exhausted());
    let owed_id = owed.event().id;
    journal.reserve_place().fill_owed(vec![owed]);

    let first = reports.wait_for(1).await;
    assert_eq!(store.tries().len(), 5, "no report for attempts 1 to 4");
    assert_eq!(
        first[0],
        SessionJournalStalled {
            session_id: session(),
            run_id: Some(run),
            event_id: owed_id,
            event_type: Some("claims_exhausted".to_owned()),
            attempt: 5,
            refusal_class: RefusalClass::Request,
        }
    );
    let attempts: Vec<u32> = reports
        .wait_for(3)
        .await
        .iter()
        .map(|report| report.attempt)
        .collect();
    assert_eq!(attempts, [5, 6, 7]);

    store.refuse_every_append(None);
    let landed_after = store.wait_for_landed(1).await.len();
    let reported_before_the_next = reports.all().len();
    store.refuse_every_append(Some(recoverable()));
    let next = journal.emit(None, stop_requested());
    let next_id = next.event().id;
    journal.reserve_place().fill_owed(vec![next]);
    store.wait_for_tries(landed_after + 4).await;
    assert_eq!(reports.all().len(), reported_before_the_next);

    let reported = reports.wait_for(reported_before_the_next + 1).await;
    let report = reported.last().unwrap();
    assert_eq!(
        (
            report.event_id,
            report.run_id,
            report.attempt,
            report.refusal_class
        ),
        (next_id, None, 5, RefusalClass::Recoverable)
    );
    assert_eq!(report.event_type.as_deref(), Some("stop_requested"));
}

/// A conflict stops the writer at once: the journal is fenced (two writers
/// detected), the one-shot behind is answered with the conflict, and
/// nothing more reaches the store, the rest of the group and later writes
/// included.
#[tokio::test(start_paused = true)]
async fn a_conflict_stops_the_writer_and_nothing_more_reaches_the_store() {
    let store = ScriptedStore::new();
    store.cue([Some(conflict())]);
    let (journal, _, fence_notes) = open(&store).await;
    let run = Some(RunId::mint());

    journal.reserve_place().fill_owed(vec![
        journal.emit(run, said("a")),
        journal.emit(run, said("b")),
    ]);
    let behind = journal.reserve_place().fill_once(run, started()).await;

    match behind {
        Err(OneShotRefused::BehindRefusedWrite(refused)) => assert_eq!(refused.error, conflict()),
        other => panic!("expected the one-shot refused behind the conflict, got {other:?}"),
    }
    assert!(journal.is_fenced());
    assert!(fence_notes.fenced.load(Ordering::SeqCst));

    journal
        .reserve_place()
        .fill_owed(vec![journal.emit(run, said("c"))]);
    let after = journal.reserve_place().fill_once(run, said("d")).await;
    assert!(
        matches!(&after, Err(OneShotRefused::Refused(refused)) if refused.error == conflict()),
        "{after:?}"
    );
    tokio::time::sleep(Duration::from_secs(600)).await;
    assert_eq!(store.tries().len(), 1);
    assert!(store.stored().await.is_empty());
}

/// Sealing the writer stops its tries at once, even in a retry's wait,
/// hands back the owed events that did not land, in order, and answers a
/// one-shot still waiting. A write filled after the seal reaches no store.
#[tokio::test(start_paused = true)]
async fn sealing_hands_back_the_owed_events_and_stops_the_tries() {
    let store = ScriptedStore::refusing(lasting());
    let (journal, _, _) = open(&store).await;
    let run = Some(RunId::mint());
    let group = [journal.emit(run, said("a")), journal.emit(run, finished())];
    let owed_ids: Vec<_> = group.iter().map(|write| write.event().id).collect();
    journal.reserve_place().fill_owed(group.into());
    store.wait_for_tries(1).await;
    let waiting = journal.reserve_place().fill_once(run, started());

    let sealing_began = Instant::now();
    let unwritten = journal.seal_writes().await;

    assert_eq!(
        sealing_began.elapsed(),
        Duration::ZERO,
        "the retry's wait was cut short"
    );
    let unwritten_ids: Vec<_> = unwritten.iter().map(|event| event.id).collect();
    assert_eq!(unwritten_ids, owed_ids);
    assert!(matches!(waiting.await, Err(OneShotRefused::ShuttingDown)));

    journal
        .reserve_place()
        .fill_owed(vec![journal.emit(run, said("c"))]);
    let after = journal.reserve_place().fill_once(run, said("d")).await;
    assert!(
        matches!(after, Err(OneShotRefused::ShuttingDown)),
        "{after:?}"
    );
    store.refuse_every_append(None);
    tokio::time::sleep(Duration::from_secs(600)).await;
    assert_eq!(store.tries().len(), 1);
}

/// A stalled hook that panics does not stop the writer: the owed event is
/// still tried again, the hook hears of the next refused try, and the event
/// lands with its id and time once the store takes it.
#[tokio::test(start_paused = true)]
async fn a_stalled_hook_that_panics_does_not_stop_the_writer() {
    let store = ScriptedStore::refusing(lasting());
    let reports = StalledReports(watch::channel(Vec::new()).0);
    let journal = SessionJournal::open_reporting_stalls(
        session(),
        Arc::clone(&store) as Arc<dyn JournalStore>,
        Box::new(FenceNotes::default()),
        Arc::new({
            let reports = reports.clone();
            move |report: &SessionJournalStalled| {
                reports
                    .0
                    .send_modify(|reports| reports.push(report.clone()));
                assert_ne!(report.attempt, 5, "the stalled hook panics at attempt 5");
            }
        }),
    )
    .await
    .expect("the scripted store opens");
    let ending = journal.emit(Some(RunId::mint()), finished());
    let (id, at) = (ending.event().id, ending.event().at);
    journal.reserve_place().fill_owed(vec![ending]);

    store.wait_for_tries(6).await;
    store.refuse_every_append(None);
    let tries = store.wait_for_landed(1).await;

    let attempts: Vec<u32> = reports.all().iter().map(|report| report.attempt).collect();
    assert_eq!(attempts, [5, 6]);
    assert_eq!(tries.len(), 7);
    assert!(tries.iter().all(|try_| (try_.id, try_.at) == (id, at)));
    let stored = store.stored_events().await;
    assert_eq!(stored.len(), 1);
    assert_eq!((stored[0].id, stored[0].at), (id, at));
}

/// A store that panics while appending an owed event is answered as a
/// refusal not known to pass: the refusal goes to the session's refusals,
/// the event is tried again 5s later with the same id and time and lands,
/// and the draining task goes on to the event behind it.
#[tokio::test(start_paused = true)]
async fn a_store_that_panics_is_tried_again_like_a_refusal() {
    let store = ScriptedStore::new();
    store.panic_on_next_appends(1);
    let (journal, _, _) = open(&store).await;
    let mut refusals = journal.refusals();
    let run = Some(RunId::mint());
    let owed = journal.emit(run, claims_exhausted());
    let (id, at) = (owed.event().id, owed.event().at);
    journal.reserve_place().fill_owed(vec![owed]);
    journal
        .reserve_place()
        .fill_owed(vec![journal.emit(run, said("behind"))]);

    let tries = store.wait_for_landed(2).await;

    assert_eq!(tries.len(), 3);
    assert!(tries[..2].iter().all(|try_| (try_.id, try_.at) == (id, at)));
    assert!(!tries[0].landed && tries[1].landed);
    assert_eq!(gaps_in_millis(&tries[..2]), [5000]);
    let refused = refusals
        .take_sent()
        .expect("the panic is sent as a refusal");
    assert_eq!(refused.kind, JournalEventKind::ClaimsExhausted);
    assert!(matches!(refused.error, SessionStoreError::Request { .. }));
    assert_eq!(store.stored().await, ["claims_exhausted", "behind"]);
    let first_stored = &store.stored_events().await[0];
    assert_eq!((first_stored.id, first_stored.at), (id, at));
}

/// What follows a run's landed terminal event panicking does not stop the
/// writer: the owed event behind it in the line still lands.
#[tokio::test(start_paused = true)]
async fn an_after_landing_closure_that_panics_does_not_stop_draining() {
    let store = ScriptedStore::new();
    let (journal, _, _) = open(&store).await;
    let run = Some(RunId::mint());
    journal.reserve_place().fill_ending(
        Vec::new(),
        journal.emit(run, finished()),
        Box::new(|_| panic!("what follows the landed terminal event panics")),
    );
    journal
        .reserve_place()
        .fill_owed(vec![journal.emit(None, claims_exhausted())]);

    store.wait_for_landed(2).await;

    assert_eq!(store.stored().await, ["finished", "claims_exhausted"]);
}

/// Sealing while an owed event's try is at the store lets the try finish
/// and honours its answer: a terminal event that lands is not handed back
/// and what follows it runs once, the events still owed behind it are
/// handed back, and nothing more reaches the store.
#[tokio::test(start_paused = true)]
async fn sealing_during_a_try_that_lands_hands_back_only_what_is_still_owed() {
    let store = ScriptedStore::new();
    let held = store.hold_next_append();
    let (journal, _, _) = open(&store).await;
    let run = Some(RunId::mint());
    let after_landing_runs = Arc::new(AtomicUsize::new(0));
    journal.reserve_place().fill_ending(
        Vec::new(),
        journal.emit(run, finished()),
        Box::new({
            let after_landing_runs = Arc::clone(&after_landing_runs);
            move |_| {
                after_landing_runs.fetch_add(1, Ordering::SeqCst);
            }
        }),
    );
    let behind = journal.emit(run, said("behind"));
    let behind_id = behind.event().id;
    journal.reserve_place().fill_owed(vec![behind]);
    held.arrival
        .await
        .expect("the terminal event's try reaches the store");

    let sealing = journal.seal_writes();
    tokio::pin!(sealing);
    assert!(
        futures::poll!(sealing.as_mut()).is_pending(),
        "the seal waits for the try at the store"
    );
    held.release.send(()).unwrap();
    let unwritten = sealing.await;

    let unwritten_ids: Vec<_> = unwritten.iter().map(|event| event.id).collect();
    assert_eq!(unwritten_ids, [behind_id]);
    assert_eq!(store.stored().await, ["finished"]);
    tokio::time::sleep(Duration::from_secs(600)).await;
    assert_eq!(store.tries().len(), 1);
    assert_eq!(after_landing_runs.load(Ordering::SeqCst), 1);
}

/// Sealing while an owed event's try is at the store, when the store then
/// refuses it, does not try it again: the event is handed back with those
/// behind it, and what follows a landed terminal event never runs.
#[tokio::test(start_paused = true)]
async fn sealing_during_a_try_that_is_refused_hands_its_event_back() {
    let store = ScriptedStore::new();
    let held = store.hold_next_append();
    store.cue([Some(recoverable())]);
    let (journal, _, _) = open(&store).await;
    let run = Some(RunId::mint());
    let after_landing_runs = Arc::new(AtomicUsize::new(0));
    let terminal = journal.emit(run, finished());
    let terminal_id = terminal.event().id;
    journal.reserve_place().fill_ending(
        Vec::new(),
        terminal,
        Box::new({
            let after_landing_runs = Arc::clone(&after_landing_runs);
            move |_| {
                after_landing_runs.fetch_add(1, Ordering::SeqCst);
            }
        }),
    );
    let behind = journal.emit(run, said("behind"));
    let behind_id = behind.event().id;
    journal.reserve_place().fill_owed(vec![behind]);
    held.arrival
        .await
        .expect("the terminal event's try reaches the store");

    let sealing = journal.seal_writes();
    tokio::pin!(sealing);
    assert!(
        futures::poll!(sealing.as_mut()).is_pending(),
        "the seal waits for the try at the store"
    );
    held.release.send(()).unwrap();
    let unwritten = sealing.await;

    let unwritten_ids: Vec<_> = unwritten.iter().map(|event| event.id).collect();
    assert_eq!(unwritten_ids, [terminal_id, behind_id]);
    tokio::time::sleep(Duration::from_secs(600)).await;
    assert_eq!(store.tries().len(), 1);
    assert!(store.stored().await.is_empty());
    assert_eq!(after_landing_runs.load(Ordering::SeqCst), 0);
}
