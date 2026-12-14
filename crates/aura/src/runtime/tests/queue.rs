//! Queue tests: a start that asks to queue on a busy session waits behind
//! the runs ahead of it, and starts once they have ended, with their prompts
//! and answers added to its history. The session's line of runs is folded
//! from its journal alone.

use aura_events::claim::ClaimToken;
use aura_events::run::{Liveness, LivenessPolicy};

use super::*;
use crate::runtime::queue::RunQueue;

fn session(name: &str) -> SessionId {
    SessionId::new(name).unwrap()
}

/// A start on the given session that queues when the session is busy.
fn queued_on(session: &str, prompt: &str) -> StartRun {
    StartRun {
        when_busy: WhenBusy::Queue,
        ..on_session(session, prompt)
    }
}

/// A fake agent that answers with the given text, then runs until `gate` is
/// notified or the run is stopped.
fn answering_after(answer: &str, gate: &Arc<Notify>) -> Prepared {
    Prepared::Described(Fake::single(vec![
        Step::Emit(Box::new(AgentEventPayload::TextDelta {
            content: answer.to_owned(),
        })),
        Step::Wait(Arc::clone(gate)),
    ]))
}

/// A fake agent that answers with the given text and finishes.
fn answering(answer: &str) -> Prepared {
    Prepared::Described(Fake::single(vec![Step::Emit(Box::new(
        AgentEventPayload::TextDelta {
            content: answer.to_owned(),
        },
    ))]))
}

const CONTINUE: Liveness = Liveness {
    policy: LivenessPolicy::Continue,
    grace: Duration::ZERO,
};

impl Harness {
    /// The kinds of the given run's events on the session's journal.
    async fn kinds_of_run(&self, session: &SessionId, run: RunId) -> Vec<&'static str> {
        self.journal(session)
            .await
            .iter()
            .filter(|event| event.run_id == Some(run))
            .map(|event| kind(event))
            .collect()
    }

    /// Waits until the given run's facts read the given status.
    pub(super) async fn run_reads(&self, run: RunId, status: RunStatus) {
        eventually(&format!("the run reads {status:?}"), || {
            self.runtime
                .facts(&run)
                .is_some_and(|facts| facts.run().status == status)
        })
        .await;
    }

    /// The session's line of runs as the runtime holds it, or an empty line
    /// for a session it has let go.
    fn run_queue_held(&self, session: &SessionId) -> RunQueue {
        self.runtime
            .shared
            .lock_sessions()
            .get(session)
            .map(|record| record.lock().queue.clone())
            .unwrap_or_default()
    }

    /// Waits until every place reserved in the session's order of writes
    /// is written or let go.
    async fn journal_settled(&self, session: &SessionId) {
        let record = self.runtime.shared.lock_sessions().get(session).cloned();
        if let Some(record) = record {
            let _ = record.journal.wait_for_earlier_places().await;
        }
    }
}

/// Two starts that ask to queue behind a run wait with `Accepted` then
/// `Queued` and the status queued, and run one after the other, oldest
/// first, each once the run ahead of it has ended.
#[tokio::test]
async fn queued_starts_run_in_turn_after_the_run_ahead_ends() {
    let (first_gate, second_gate) = (Arc::new(Notify::new()), Arc::new(Notify::new()));
    let h = harness(TestPreparer::new(
        &["a"],
        vec![
            answering_after("one", &first_gate),
            answering_after("two", &second_gate),
            answering("three"),
        ],
    ));
    let s = session("s1");

    let first = h.runtime.start(on_session("s1", "q1")).await.unwrap();
    h.run_reads(first, RunStatus::Running).await;
    let second = h
        .runtime
        .start_accepted(queued_on("s1", "q2"))
        .await
        .map(AcceptedStart::into_snapshot)
        .unwrap();
    assert_eq!(second.facts().run().status, RunStatus::Queued);
    let third = h
        .runtime
        .start_accepted(queued_on("s1", "q3"))
        .await
        .map(AcceptedStart::into_snapshot)
        .unwrap();
    assert_eq!(third.facts().run().status, RunStatus::Queued);
    let (second, third) = (second.facts().run().run_id, third.facts().run().run_id);
    assert_eq!(h.kinds_of_run(&s, second).await, ["accepted", "queued"]);
    assert_eq!(
        h.runtime.session_state(&s).map(|state| state.kind()),
        Some(AgentStateKind::Running)
    );

    first_gate.notify_one();
    assert_eq!(h.ended(first).await.run().status, RunStatus::Finished);
    h.run_reads(second, RunStatus::Running).await;
    assert_eq!(
        h.runtime.facts(&third).unwrap().run().status,
        RunStatus::Queued
    );
    second_gate.notify_one();
    assert_eq!(h.ended(second).await.run().status, RunStatus::Finished);
    assert_eq!(h.ended(third).await.run().status, RunStatus::Finished);

    let started: Vec<_> = h
        .journal(&s)
        .await
        .iter()
        .filter(|event| kind(event) == "started")
        .filter_map(|event| event.run_id)
        .collect();
    assert_eq!(started, [first, second, third]);
}

/// A start that does not ask to queue is refused on a busy session, and so
/// is one on a session whose only runs are queued behind a run going.
#[tokio::test]
async fn a_start_that_does_not_queue_is_refused_while_runs_wait() {
    let gate = Arc::new(Notify::new());
    let h = harness(TestPreparer::new(
        &["a"],
        vec![answering_after("one", &gate), answering("two")],
    ));

    let first = h.runtime.start(on_session("s1", "q1")).await.unwrap();
    let second = h.runtime.start(queued_on("s1", "q2")).await.unwrap();
    h.run_reads(second, RunStatus::Queued).await;
    assert!(matches!(
        h.runtime.start(on_session("s1", "q3")).await,
        Err(StartError::RunInProgress(busy)) if busy == first
    ));

    gate.notify_one();
    h.ended(first).await;
    h.ended(second).await;
}

/// A queued run starts with its own history, then the prompt and answer of
/// each run that ended while it waited. A run that was cancelled adds its
/// text so far and a note, never the cancel's reason.
#[tokio::test]
async fn a_queued_run_starts_with_the_turns_of_the_runs_ahead_of_it() {
    let gate = Arc::new(Notify::new());
    let h = harness(TestPreparer::new(
        &["a"],
        vec![answering_after("half an answer", &gate), answering("two")],
    ));

    let first = h.runtime.start(on_session("s1", "q1")).await.unwrap();
    let second = h
        .runtime
        .start(StartRun {
            history: RunHistory::Supplied(vec![
                Message::user("before").into(),
                Message::assistant("earlier").into(),
            ]),
            ..queued_on("s1", "q2")
        })
        .await
        .unwrap();
    h.run_reads(second, RunStatus::Queued).await;

    h.runtime.cancel(
        &first,
        CancelCause::External,
        Some("secret reason".to_owned()),
    );
    assert!(matches!(
        h.ended(first).await.run().status,
        RunStatus::Cancelled
    ));
    h.ended(second).await;

    let streamed = h.preparer.streamed.lock().unwrap().clone();
    let StreamedInput { prompt, history } = &streamed[1];
    assert_eq!(prompt, "q2");
    assert_eq!(
        history,
        &vec![
            Message::user("before"),
            Message::assistant("earlier"),
            Message::user("q1"),
            Message::assistant("half an answer\n\n[Cancelled before the answer was finished]"),
        ]
    );
}

/// When the last claimant leaves, a queued run under `cancel` ends
/// cancelled as unclaimed, without `Started`, and one under `continue`
/// keeps its place and starts in its turn.
#[tokio::test]
async fn the_last_claimant_leaving_ends_a_queued_run_under_cancel() {
    let gate = Arc::new(Notify::new());
    let h = harness(TestPreparer::new(
        &["a"],
        vec![answering_after("one", &gate), answering("three")],
    ));
    let s = session("s1");
    let claim = h
        .runtime
        .attach(&s, Attach::claiming(ClaimToken::mint()))
        .await
        .unwrap();

    let first = h
        .runtime
        .start(StartRun {
            liveness: CONTINUE,
            ..on_session("s1", "q1")
        })
        .await
        .unwrap();
    let cancelling = h.runtime.start(queued_on("s1", "q2")).await.unwrap();
    let continuing = h
        .runtime
        .start(StartRun {
            liveness: CONTINUE,
            ..queued_on("s1", "q3")
        })
        .await
        .unwrap();
    h.run_reads(continuing, RunStatus::Queued).await;

    claim.detach().await;
    let cancelled = h.ended(cancelling).await;
    assert!(matches!(cancelled.run().status, RunStatus::Cancelled));
    assert!(!h.kinds_of_run(&s, cancelling).await.contains(&"started"));
    let ending = h
        .journal(&s)
        .await
        .iter()
        .find(|event| event.run_id == Some(cancelling) && run_ending(&event.payload))
        .cloned()
        .unwrap();
    assert!(matches!(
        &ending.payload,
        SessionEventPayload::Lifecycle(LifecycleEvent::Cancelled {
            cause: CancelCause::Unclaimed,
            ..
        })
    ));
    assert_eq!(
        h.runtime.facts(&continuing).unwrap().run().status,
        RunStatus::Queued
    );

    gate.notify_one();
    assert_eq!(h.ended(first).await.run().status, RunStatus::Finished);
    assert_eq!(h.ended(continuing).await.run().status, RunStatus::Finished);
}

/// A queued run that is cancelled ends at once, without `Started`, and the
/// run behind it keeps its place.
#[tokio::test]
async fn cancelling_a_queued_run_ends_it_without_starting() {
    let gate = Arc::new(Notify::new());
    let h = harness(TestPreparer::new(
        &["a"],
        vec![answering_after("one", &gate), answering("three")],
    ));
    let s = session("s1");

    let first = h.runtime.start(on_session("s1", "q1")).await.unwrap();
    let second = h.runtime.start(queued_on("s1", "q2")).await.unwrap();
    let third = h.runtime.start(queued_on("s1", "q3")).await.unwrap();
    h.run_reads(third, RunStatus::Queued).await;

    assert!(h.runtime.cancel(&second, CancelCause::External, None));
    let ended = h.ended(second).await;
    assert!(matches!(ended.run().status, RunStatus::Cancelled));
    assert_eq!(
        h.kinds_of_run(&s, second).await,
        ["accepted", "queued", "stop_requested", "cancelled"]
    );
    assert_eq!(
        h.runtime.facts(&first).unwrap().run().status,
        RunStatus::Running
    );

    gate.notify_one();
    h.ended(first).await;
    assert_eq!(h.ended(third).await.run().status, RunStatus::Finished);
}

/// A drain ends a queued run cancelled for shutdown, without `Started`.
#[tokio::test]
async fn a_drain_ends_queued_runs_cancelled_for_shutdown() {
    let gate = Arc::new(Notify::new());
    let h = harness(TestPreparer::new(
        &["a"],
        vec![answering_after("one", &gate)],
    ));
    let s = session("s1");

    let first = h.runtime.start(on_session("s1", "q1")).await.unwrap();
    let second = h.runtime.start(queued_on("s1", "q2")).await.unwrap();
    h.run_reads(second, RunStatus::Queued).await;
    let record = h.runtime.shared.run(&second).unwrap();

    tokio::time::timeout(PATIENCE, h.runtime.drain(Duration::from_secs(2)))
        .await
        .expect("the drain ends in time");
    let _ = first;
    assert!(matches!(
        record.facts().unwrap().run().status,
        RunStatus::Cancelled
    ));
    let second_events: Vec<_> = h
        .journal(&s)
        .await
        .into_iter()
        .filter(|event| event.run_id == Some(second))
        .collect();
    assert!(!kinds(&second_events).contains(&"started"));
    assert!(matches!(
        &second_events.last().unwrap().payload,
        SessionEventPayload::Lifecycle(LifecycleEvent::Cancelled {
            cause: CancelCause::Shutdown,
            ..
        })
    ));
}

/// A queued run's timeout counts from its `Started`, so the time it waits
/// in the queue does not count against it.
#[tokio::test]
async fn a_queued_runs_timeout_counts_from_its_start() {
    let gate = Arc::new(Notify::new());
    let h = harness(TestPreparer::new(
        &["a"],
        vec![answering_after("one", &gate), answering("two")],
    ));

    let first = h.runtime.start(on_session("s1", "q1")).await.unwrap();
    let second = h
        .runtime
        .start(StartRun {
            timeout: Some(Duration::from_millis(300)),
            ..queued_on("s1", "q2")
        })
        .await
        .unwrap();
    h.run_reads(second, RunStatus::Queued).await;
    tokio::time::sleep(Duration::from_millis(500)).await;
    gate.notify_one();
    h.ended(first).await;
    assert_eq!(h.ended(second).await.run().status, RunStatus::Finished);
}

/// A start on a conversation's lane cannot queue: it takes a free lane.
#[tokio::test]
async fn a_start_on_a_lane_cannot_queue() {
    let h = harness(TestPreparer::new(&["a"], Vec::new()));
    let refused = h
        .runtime
        .start(StartRun {
            target: RunTarget::Conversation {
                chat: session("chat-1"),
            },
            when_busy: WhenBusy::Queue,
            ..StartRun::new("q")
        })
        .await;
    assert!(matches!(refused, Err(StartError::QueueOnLane)));
}

/// `fail_on_agent_mismatch` compares a start with the session's newest
/// accepted run, a queued run included.
#[tokio::test]
async fn the_agent_check_counts_a_queued_run() {
    let gate = Arc::new(Notify::new());
    let h = harness(TestPreparer::new(
        &["a", "b"],
        vec![answering_after("one", &gate), answering("two")],
    ));

    let first = h.runtime.start(on_session("s1", "q1")).await.unwrap();
    let second = h
        .runtime
        .start(StartRun {
            agent: Some("b".to_owned()),
            ..queued_on("s1", "q2")
        })
        .await
        .unwrap();
    h.run_reads(second, RunStatus::Queued).await;

    let refused = h
        .runtime
        .start(StartRun {
            agent: Some("a".to_owned()),
            fail_on_agent_mismatch: true,
            ..queued_on("s1", "q3")
        })
        .await;
    assert!(matches!(
        refused,
        Err(StartError::SessionAgentMismatch { session_agent, .. }) if session_agent == "b"
    ));

    gate.notify_one();
    h.ended(first).await;
    h.ended(second).await;
}

/// A journal store that holds the appends `holds` picks, while it is armed,
/// until `release` is notified, and counts the appends it has held.
struct HoldingJournalStore {
    inner: Arc<dyn JournalStore>,
    holds: fn(&SessionEventPayload) -> bool,
    armed: std::sync::atomic::AtomicBool,
    held: std::sync::atomic::AtomicUsize,
    release: Notify,
}

impl HoldingJournalStore {
    fn over(inner: &Arc<InMemoryJournalStore>, holds: fn(&SessionEventPayload) -> bool) -> Self {
        Self {
            inner: Arc::clone(inner) as Arc<dyn JournalStore>,
            holds,
            armed: std::sync::atomic::AtomicBool::new(true),
            held: std::sync::atomic::AtomicUsize::new(0),
            release: Notify::new(),
        }
    }

    fn held(&self) -> usize {
        self.held.load(std::sync::atomic::Ordering::SeqCst)
    }
}

#[async_trait]
impl JournalStore for HoldingJournalStore {
    async fn append(
        &self,
        session: &SessionId,
        expected: Option<SequenceNumber>,
        id: SessionEventId,
        run_id: Option<RunId>,
        at: aura_events::Timestamp,
        payload: SessionEventPayload,
    ) -> Result<Arc<SessionEvent>, SessionStoreError> {
        if self.armed.load(std::sync::atomic::Ordering::SeqCst) && (self.holds)(&payload) {
            self.held.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            self.release.notified().await;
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
        self.inner.read(session, from, to, limit).await
    }

    async fn latest(
        &self,
        session: &SessionId,
    ) -> Result<Option<SequenceNumber>, SessionStoreError> {
        self.inner.latest(session).await
    }
}

/// A harness whose journal store holds the appends `holds` picks, and the
/// store, for the test to arm and release.
fn harness_holding(
    preparer: TestPreparer,
    holds: fn(&SessionEventPayload) -> bool,
) -> (Harness, Arc<HoldingJournalStore>) {
    let runs = Arc::new(InMemoryRunStore::new());
    let journals = Arc::new(InMemoryJournalStore::new());
    let store = Arc::new(HoldingJournalStore::over(&journals, holds));
    let h = harness_with(
        preparer,
        DEFAULT_RETENTION,
        Arc::clone(&runs) as Arc<dyn RunStore>,
        runs,
        Arc::clone(&store) as Arc<dyn JournalStore>,
        journals,
    );
    (h, store)
}

/// Whether the given payload is a run's `Queued`.
fn run_queued(payload: &SessionEventPayload) -> bool {
    matches!(
        payload,
        SessionEventPayload::Lifecycle(LifecycleEvent::Queued)
    )
}

/// The agent check compares with the newest accepted run even when that run
/// was a queued run cancelled before its turn, and even after an older run
/// ends after it.
#[tokio::test]
async fn the_agent_check_counts_a_queued_run_cancelled_before_its_turn() {
    let gate = Arc::new(Notify::new());
    let h = harness(TestPreparer::new(
        &["a", "b"],
        vec![answering_after("one", &gate)],
    ));
    let checked_start = || StartRun {
        agent: Some("a".to_owned()),
        fail_on_agent_mismatch: true,
        ..queued_on("s1", "q3")
    };
    let is_mismatch_with_b = |refused: &Result<RunId, StartError>| {
        matches!(
            refused,
            Err(StartError::SessionAgentMismatch { session_agent, .. }) if session_agent == "b"
        )
    };

    let first = h.runtime.start(on_session("s1", "q1")).await.unwrap();
    let second = h
        .runtime
        .start(StartRun {
            agent: Some("b".to_owned()),
            ..queued_on("s1", "q2")
        })
        .await
        .unwrap();
    h.run_reads(second, RunStatus::Queued).await;
    h.runtime.cancel(&second, CancelCause::External, None);
    h.ended(second).await;

    let refused = h.runtime.start(checked_start()).await;
    assert!(is_mismatch_with_b(&refused), "{refused:?}");

    gate.notify_one();
    h.ended(first).await;
    let refused = h.runtime.start(checked_start()).await;
    assert!(is_mismatch_with_b(&refused), "{refused:?}");
}

/// A queued run under `cancel` that becomes the session's holder while the
/// last claimant's detach waits its turn is stopped as unclaimed at that
/// turn. The detach is counted after the run ahead has passed its last wait
/// for the session's writes, and that run's ending lands first.
#[tokio::test]
async fn a_run_promoted_while_the_last_claimants_detach_waits_is_stopped_unclaimed() {
    let gate = Arc::new(Notify::new());
    let (h, store) = harness_holding(
        TestPreparer::new(
            &["a"],
            vec![answering_after("one", &gate), answering("two")],
        ),
        run_ending,
    );
    let s = session("s1");
    let claim = h
        .runtime
        .attach(&s, Attach::claiming(ClaimToken::mint()))
        .await
        .unwrap();
    let first = h
        .runtime
        .start(StartRun {
            liveness: CONTINUE,
            ..on_session("s1", "q1")
        })
        .await
        .unwrap();
    let second = h.runtime.start(queued_on("s1", "q2")).await.unwrap();
    h.run_reads(second, RunStatus::Queued).await;

    gate.notify_one();
    eventually("the first run's ending is held in the store", || {
        store.held() == 1
    })
    .await;
    store
        .armed
        .store(false, std::sync::atomic::Ordering::SeqCst);
    let detaching = tokio::spawn(claim.detach());
    eventually("the detach is counted", || {
        h.session_writes_under_way(&s) > 0
    })
    .await;
    store.release.notify_one();
    tokio::time::timeout(PATIENCE, detaching)
        .await
        .expect("the detach ends in time")
        .unwrap();

    assert_eq!(h.ended(first).await.run().status, RunStatus::Finished);
    h.ended(second).await;
    let ending = h
        .journal(&s)
        .await
        .iter()
        .find(|event| event.run_id == Some(second) && run_ending(&event.payload))
        .cloned()
        .unwrap();
    assert!(
        matches!(
            &ending.payload,
            SessionEventPayload::Lifecycle(LifecycleEvent::Cancelled {
                cause: CancelCause::Unclaimed,
                ..
            })
        ),
        "{:?}",
        ending.payload
    );
    assert!(!h.kinds_of_run(&s, second).await.contains(&"started"));
}

/// The session's line of runs, rebuilt from its journal alone, is the line
/// the runtime holds at every event that changes it: each `Accepted`, each
/// `Queued` and each ending. A queued run's `Queued` is held in the store,
/// so the line is compared between its `Accepted` and its `Queued` too.
#[tokio::test]
async fn the_run_queue_folds_from_the_journal_alone() {
    let (first_gate, third_gate) = (Arc::new(Notify::new()), Arc::new(Notify::new()));
    let (h, store) = harness_holding(
        TestPreparer::new(
            &["a"],
            vec![
                answering_after("one", &first_gate),
                answering_after("three", &third_gate),
            ],
        ),
        run_queued,
    );
    let s = session("s1");

    async fn folded_now(h: &Harness, s: &SessionId, step: &str) -> RunQueue {
        let journal = h.journal(s).await;
        let folded = RunQueue::fold(journal.iter().map(AsRef::as_ref));
        assert_eq!(folded, h.run_queue_held(s), "after {step}");
        folded
    }
    async fn same_line(h: &Harness, s: &SessionId, step: &str) -> RunQueue {
        h.journal_settled(s).await;
        folded_now(h, s, step).await
    }
    let line = |queue: &RunQueue| {
        (
            queue.holder().map(|holder| holder.run_id),
            queue
                .queued()
                .map(|queued| queued.run.run_id)
                .collect::<Vec<_>>(),
        )
    };

    let first = h.runtime.start(on_session("s1", "q1")).await.unwrap();
    h.run_reads(first, RunStatus::Running).await;
    let folded = same_line(&h, &s, "the first run's Accepted").await;
    assert_eq!(line(&folded), (Some(first), vec![]));

    let mut queued = Vec::new();
    for (n, prompt) in ["q2", "q3"].into_iter().enumerate() {
        let run = h.runtime.start(queued_on("s1", prompt)).await.unwrap();
        eventually("the run's Queued is held in the store", || {
            store.held() == n + 1
        })
        .await;
        let folded = folded_now(&h, &s, "a queued run's Accepted").await;
        assert_eq!(folded.accepted_behind_holder(), Some(run));
        assert_eq!(line(&folded), (Some(first), queued.clone()));

        store.release.notify_one();
        h.run_reads(run, RunStatus::Queued).await;
        queued.push(run);
        let folded = same_line(&h, &s, "a queued run's Queued").await;
        assert_eq!(folded.accepted_behind_holder(), None);
        assert_eq!(line(&folded), (Some(first), queued.clone()));
    }
    let (second, third) = (queued[0], queued[1]);

    h.runtime.cancel(&second, CancelCause::External, None);
    h.ended(second).await;
    let folded = same_line(&h, &s, "the queued second run's ending").await;
    assert_eq!(line(&folded), (Some(first), vec![third]));

    first_gate.notify_one();
    h.ended(first).await;
    h.run_reads(third, RunStatus::Running).await;
    let folded = same_line(&h, &s, "the first run's ending").await;
    assert_eq!(line(&folded), (Some(third), vec![]));

    third_gate.notify_one();
    h.ended(third).await;
    let folded = same_line(&h, &s, "the third run's ending").await;
    assert_eq!(line(&folded), (None, vec![]));
}

/// A queued run whose `Accepted` lands and whose `Queued` the store then
/// refuses was accepted. A stop made while the `Queued` is at the store is
/// owed after the `Accepted`, so it lands before the run's `Failed` ending.
#[tokio::test]
async fn a_stop_made_while_a_refused_queued_is_at_the_store_lands_after_the_accepted() {
    let first_gate = Arc::new(Notify::new());
    let queued_gate = Arc::new(Notify::new());
    let h = super::observe::harness_refusing_at_gate(
        TestPreparer::new(&["a"], vec![answering_after("one", &first_gate)]),
        &queued_gate,
        run_queued,
    );
    let s = session("s1");
    let first = h.runtime.start(on_session("s1", "q1")).await.unwrap();
    h.run_reads(first, RunStatus::Running).await;

    let second = h.runtime.start(queued_on("s1", "q2")).await.unwrap();
    eventually("the second run's Accepted has landed", || {
        h.runtime.facts(&second).is_some()
    })
    .await;
    assert!(h.runtime.cancel(&second, CancelCause::External, None));
    queued_gate.notify_one();

    assert_eq!(h.ended(second).await.run().status, RunStatus::Failed);
    assert_eq!(
        h.kinds_of_run(&s, second).await,
        ["accepted", "stop_requested", "failed"]
    );
    first_gate.notify_one();
    h.ended(first).await;
}
