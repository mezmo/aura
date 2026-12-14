//! The `ObserversReset` a process journals the first time it opens a session
//! whose journal holds events, and the fold of observers from it.

use aura_events::claim::ClaimTokenHash;
use aura_events::run::{Observer, ObserverId, ObserverKind};

use super::*;

fn session(name: &str) -> SessionId {
    SessionId::new(name).unwrap()
}

/// Whether the given payload is a reset of the session's observers, for a
/// refusing store.
fn observers_reset(payload: &SessionEventPayload) -> bool {
    matches!(
        payload,
        SessionEventPayload::Lifecycle(LifecycleEvent::ObserversReset)
    )
}

/// Journals a claim that a process took on the given session and never let
/// go, as a process that stopped without warning leaves it, and returns its
/// holder.
async fn journal_claim_of_a_stopped_process(
    journals: &InMemoryJournalStore,
    session: &SessionId,
) -> ObserverId {
    let holder = ObserverId::new("ob_of_a_stopped_process").unwrap();
    journals
        .append(
            session,
            journals.latest(session).await.unwrap(),
            SessionEventId::mint(),
            None,
            aura_events::Timestamp::now(),
            SessionEventPayload::Lifecycle(LifecycleEvent::ObserverAttached {
                observer: Observer {
                    id: holder.clone(),
                    kind: ObserverKind::Claiming,
                    presence: true,
                },
                claim_token_hash: Some(ClaimTokenHash::from_bytes([1; 32])),
            }),
        )
        .await
        .unwrap();
    holder
}

/// The holders of the session's claim as a reader folds them from the given
/// events alone: each claiming attach joins, each detach leaves, and a reset
/// leaves none.
fn claim_holders_folded_from(events: &[Arc<SessionEvent>]) -> Vec<ObserverId> {
    let mut holders = Vec::new();
    for event in events {
        let SessionEventPayload::Lifecycle(lifecycle) = &event.payload else {
            continue;
        };
        match lifecycle {
            LifecycleEvent::ObserverAttached { observer, .. }
                if observer.kind == ObserverKind::Claiming =>
            {
                holders.push(observer.id.clone());
            }
            LifecycleEvent::ObserverDetached { observer, .. } => {
                holders.retain(|holder| *holder != observer.id);
            }
            LifecycleEvent::ObserversReset => holders.clear(),
            _ => {}
        }
    }
    holders
}

fn count_of_resets(events: &[Arc<SessionEvent>]) -> usize {
    kinds(events)
        .into_iter()
        .filter(|kind| *kind == "observers_reset")
        .count()
}

/// A session whose journal holds nothing had nothing attached, so its
/// opening journals no reset, and neither does a later opening of it by the
/// same process.
#[tokio::test]
async fn a_fresh_session_gets_no_reset() {
    let h = harness(TestPreparer::new(&["a"], vec![]));
    let s = session("s1");

    let first = h.runtime.attach(&s, Attach::collecting()).await.unwrap();
    first.detach().await;
    assert_eq!(h.runtime.observer_counts(&s), None, "the session is let go");
    let second = h.runtime.attach(&s, Attach::collecting()).await.unwrap();

    assert_eq!(
        kinds(&h.journal(&s).await),
        [
            "observer_attached",
            "observer_detached",
            "observer_attached"
        ]
    );
    drop(second);
}

/// A session this process opened, journaling its reset, and then let go once
/// its run's retention ran out, is opened again with no second reset: this
/// process journaled its own detaches.
#[tokio::test]
async fn a_second_opening_after_the_session_is_let_go_journals_no_second_reset() {
    let h = harness_retaining(
        TestPreparer::new(
            &["a"],
            vec![Prepared::Fake(Vec::new()), Prepared::Fake(Vec::new())],
        ),
        Duration::ZERO,
    );
    let s = session("s1");
    journal_claim_of_a_stopped_process(&h.journals, &s).await;

    let first = h.runtime.start(on_session("s1", "q")).await.unwrap();
    h.ended(first).await;
    eventually("the session is let go", || {
        h.runtime.shared.lock_sessions().get(&s).is_none()
    })
    .await;
    let second = h.runtime.start(on_session("s1", "q")).await.unwrap();
    h.ended(second).await;

    let events = h.journal(&s).await;
    assert_eq!(count_of_resets(&events), 1, "{:?}", kinds(&events));
    assert_eq!(
        &kinds(&events)[..3],
        ["observer_attached", "observers_reset", "accepted"]
    );
}

/// A session whose journal is fenced (two writers detected) is not opened
/// again, so it journals no reset: the next start is refused with the
/// conflict, and the other writer's observers are left as they are.
#[tokio::test]
async fn a_fenced_session_journals_no_reset() {
    let h = harness(TestPreparer::new(&["a"], vec![Prepared::Fake(Vec::new())]));
    let s = session("s1");
    let first = h.runtime.start(on_session("s1", "q")).await.unwrap();
    h.ended(first).await;

    journal_claim_of_a_stopped_process(&h.journals, &s).await;
    // The other writer's event is in the store, so the journal refuses this
    // run's `Accepted` and is fenced (two writers detected).
    let fenced = h.runtime.start(on_session("s1", "q")).await.unwrap();
    assert_eq!(h.settled(fenced).await, None);

    assert!(
        matches!(
            h.runtime.start(on_session("s1", "q")).await,
            Err(StartError::Store(SessionStoreError::Conflict { .. }))
        ),
        "the fenced session takes no start"
    );

    let events = h.journal(&s).await;
    assert_eq!(count_of_resets(&events), 0, "{:?}", kinds(&events));
    assert_eq!(kinds(&events).last(), Some(&"observer_attached"));
}

/// A store that refuses the reset refuses the start opening the session as
/// a store refusal, and nothing else is written. The next start journals
/// the reset and runs.
#[tokio::test]
async fn a_refused_reset_refuses_the_start_and_the_next_start_journals_it() {
    let (h, refusing) = harness_refusing(
        TestPreparer::new(&["a"], vec![Prepared::Fake(Vec::new())]),
        observers_reset,
        Refusal::FailedRequest,
    );
    let s = session("s1");
    journal_claim_of_a_stopped_process(&h.journals, &s).await;
    refusing.arm(1);

    let refused = h.runtime.start(on_session("s1", "q")).await;
    assert!(matches!(refused, Err(StartError::Store(_))), "{refused:?}");
    assert_eq!(refusing.refusals_made(), 1);
    assert_eq!(kinds(&h.journal(&s).await), ["observer_attached"]);
    assert!(h.runtime.shared.lock_sessions().get(&s).is_none());

    let run = h.runtime.start(on_session("s1", "q")).await.unwrap();
    h.ended(run).await;
    let events = h.journal(&s).await;
    assert_eq!(
        &kinds(&events)[..3],
        ["observer_attached", "observers_reset", "accepted"]
    );
    assert_eq!(count_of_resets(&events), 1);
}

/// A store that refuses the reset refuses the attach opening the session as
/// a store refusal, and nothing else is written. The next attach journals
/// the reset and attaches.
#[tokio::test]
async fn a_refused_reset_refuses_the_attach_and_the_next_attach_journals_it() {
    let (h, refusing) = harness_refusing(
        TestPreparer::new(&["a"], vec![]),
        observers_reset,
        Refusal::FailedRequest,
    );
    let s = session("s1");
    journal_claim_of_a_stopped_process(&h.journals, &s).await;
    refusing.arm(1);

    let refused = h
        .runtime
        .attach(&s, Attach::claiming(ClaimToken::mint()))
        .await;
    assert!(matches!(refused, Err(AttachError::Store(_))), "{refused:?}");
    assert_eq!(kinds(&h.journal(&s).await), ["observer_attached"]);
    assert!(h.runtime.shared.lock_sessions().get(&s).is_none());

    let attached = h
        .runtime
        .attach(&s, Attach::claiming(ClaimToken::mint()))
        .await
        .expect("the claim is granted");
    assert_eq!(
        kinds(&h.journal(&s).await),
        ["observer_attached", "observers_reset", "observer_attached"]
    );
    drop(attached);
}

/// Two attaches opening a session with history at once journal one reset
/// between them, and both attach: one opens the session's journal and the
/// other waits for it.
#[tokio::test(start_paused = true)]
async fn two_openings_at_once_journal_one_reset_and_both_attach() {
    let (h, journals, gate) = harness_stalling_on("s1", vec![]);
    let s = session("s1");
    journal_claim_of_a_stopped_process(&h.journals, &s).await;

    let attach = |how: Attach| {
        let runtime = Arc::clone(&h.runtime);
        let s = s.clone();
        tokio::spawn(async move { runtime.attach(&s, how).await })
    };
    let claiming = attach(Attach::claiming(ClaimToken::mint()));
    let collecting = attach(Attach::collecting());
    eventually("an attach is opening the session's journal", || {
        journals.stalled.load(Ordering::SeqCst) >= 1
    })
    .await;
    // Lets the other attach reach its wait for the opening.
    tokio::time::sleep(Duration::from_millis(10)).await;
    gate.notify_waiters();

    let claiming = claiming.await.unwrap().expect("the claim is granted");
    let collecting = collecting.await.unwrap().expect("the collector attaches");
    let events = h.journal(&s).await;
    assert_eq!(
        kinds(&events),
        [
            "observer_attached",
            "observers_reset",
            "observer_attached",
            "observer_attached"
        ]
    );
    assert_eq!(
        claim_holders_folded_from(&events),
        [claiming.observer().id.clone()]
    );
    drop((claiming, collecting));
}

/// A journal store that holds the first `ObserversReset` appended to it at
/// a gate, and then takes it, or refuses it when `refuses_the_held_reset` is
/// set. It takes every other append.
struct HoldingTheFirstResetAtAGate {
    inner: Arc<InMemoryJournalStore>,
    gate: Arc<Notify>,
    refuses_the_held_reset: bool,
    /// Whether a reset has reached the gate.
    reset_held: std::sync::atomic::AtomicBool,
}

#[async_trait]
impl JournalStore for HoldingTheFirstResetAtAGate {
    async fn append(
        &self,
        session: &SessionId,
        expected: Option<SequenceNumber>,
        id: SessionEventId,
        run_id: Option<RunId>,
        at: aura_events::Timestamp,
        payload: SessionEventPayload,
    ) -> Result<Arc<SessionEvent>, SessionStoreError> {
        if observers_reset(&payload) && !self.reset_held.swap(true, Ordering::SeqCst) {
            self.gate.notified().await;
            if self.refuses_the_held_reset {
                return Err(SessionStoreError::Request {
                    reason: "refused".to_owned(),
                });
            }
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

/// A harness over a [`HoldingTheFirstResetAtAGate`] store, and the store.
fn harness_holding_the_first_reset(
    refuses_the_held_reset: bool,
) -> (Harness, Arc<HoldingTheFirstResetAtAGate>) {
    let inner = Arc::new(InMemoryJournalStore::new());
    let holding = Arc::new(HoldingTheFirstResetAtAGate {
        inner: Arc::clone(&inner),
        gate: Arc::new(Notify::new()),
        refuses_the_held_reset,
        reset_held: std::sync::atomic::AtomicBool::new(false),
    });
    let runs = Arc::new(InMemoryRunStore::new());
    let h = harness_with(
        TestPreparer::new(&["a"], vec![]),
        DEFAULT_RETENTION,
        Arc::clone(&runs) as Arc<dyn RunStore>,
        runs,
        Arc::clone(&holding) as Arc<dyn JournalStore>,
        inner,
    );
    (h, holding)
}

/// Attaches a claimant to the given session on a task of its own, so the
/// test can abort it.
fn claim_on_a_task(
    h: &Harness,
    session: &SessionId,
) -> tokio::task::JoinHandle<Result<Subscription, AttachError>> {
    let runtime = Arc::clone(&h.runtime);
    let session = session.clone();
    tokio::spawn(async move {
        runtime
            .attach(&session, Attach::claiming(ClaimToken::mint()))
            .await
    })
}

/// Whether a start or attach is opening the given session's journal.
fn opening_under_way(h: &Harness, session: &SessionId) -> bool {
    h.runtime
        .shared
        .sessions_being_opened
        .lock()
        .unwrap()
        .contains_key(session)
}

/// An attach whose opening of a session with history is aborted while the
/// reset's append is held leaves the opening to run to its end: the reset
/// lands, and a later attach finds the session opened, with no second reset.
#[tokio::test(start_paused = true)]
async fn an_opening_whose_attach_is_aborted_journals_one_reset() {
    let (h, holding) = harness_holding_the_first_reset(false);
    let s = session("s1");
    journal_claim_of_a_stopped_process(&h.journals, &s).await;

    let aborted = claim_on_a_task(&h, &s);
    eventually("the reset reaches the gate", || {
        holding.reset_held.load(Ordering::SeqCst)
    })
    .await;
    aborted.abort();
    assert!(aborted.await.unwrap_err().is_cancelled());
    holding.gate.notify_one();
    tokio::time::timeout(PATIENCE, async {
        while count_of_resets(&h.journal(&s).await) == 0 {
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
    })
    .await
    .expect("the held reset lands");
    eventually("the opening is over", || !opening_under_way(&h, &s)).await;

    let attached = h
        .runtime
        .attach(&s, Attach::claiming(ClaimToken::mint()))
        .await
        .expect("the claim is granted");
    let events = h.journal(&s).await;
    assert_eq!(
        kinds(&events),
        ["observer_attached", "observers_reset", "observer_attached"]
    );
    assert_eq!(
        claim_holders_folded_from(&events),
        [attached.observer().id.clone()]
    );
    drop(attached);
}

/// An attach that waits for another attach's opening of the session keeps
/// waiting when that attach is aborted, and attaches on that one opening
/// once the held reset lands.
#[tokio::test(start_paused = true)]
async fn an_attach_waiting_for_an_aborted_attachs_opening_attaches_on_it() {
    let (h, holding) = harness_holding_the_first_reset(false);
    let s = session("s1");
    journal_claim_of_a_stopped_process(&h.journals, &s).await;

    let aborted = claim_on_a_task(&h, &s);
    eventually("the reset reaches the gate", || {
        holding.reset_held.load(Ordering::SeqCst)
    })
    .await;
    let waiting = claim_on_a_task(&h, &s);
    tokio::time::sleep(Duration::from_millis(10)).await;
    aborted.abort();
    assert!(aborted.await.unwrap_err().is_cancelled());
    tokio::time::sleep(Duration::from_millis(10)).await;
    assert!(
        !waiting.is_finished(),
        "the attach waits for the opening, not for the attach that began it"
    );

    holding.gate.notify_one();
    let attached = waiting.await.unwrap().expect("the claim is granted");
    let events = h.journal(&s).await;
    assert_eq!(
        kinds(&events),
        ["observer_attached", "observers_reset", "observer_attached"]
    );
    drop(attached);
}

/// A reset the store refuses after the attach that began the opening was
/// aborted adds no session record and leaves the session not yet opened by
/// this process, so the next attach journals the reset.
#[tokio::test(start_paused = true)]
async fn a_refused_reset_whose_attach_was_aborted_leaves_the_next_attach_to_journal_it() {
    let (h, holding) = harness_holding_the_first_reset(true);
    let s = session("s1");
    journal_claim_of_a_stopped_process(&h.journals, &s).await;

    let aborted = claim_on_a_task(&h, &s);
    eventually("the reset reaches the gate", || {
        holding.reset_held.load(Ordering::SeqCst)
    })
    .await;
    aborted.abort();
    assert!(aborted.await.unwrap_err().is_cancelled());
    holding.gate.notify_one();
    eventually("the opening is over", || !opening_under_way(&h, &s)).await;

    assert!(h.runtime.shared.lock_sessions().get(&s).is_none());
    assert!(
        !h.runtime
            .shared
            .sessions_this_process_opened
            .lock()
            .unwrap()
            .contains(&s)
    );
    assert_eq!(kinds(&h.journal(&s).await), ["observer_attached"]);

    let attached = h
        .runtime
        .attach(&s, Attach::claiming(ClaimToken::mint()))
        .await
        .expect("the claim is granted");
    assert_eq!(
        kinds(&h.journal(&s).await),
        ["observer_attached", "observers_reset", "observer_attached"]
    );
    drop(attached);
}

/// A reset the runtime's projection applies empties the session's observers
/// and takes the claim off its live run's attendance.
#[tokio::test]
async fn the_projection_empties_the_observers_on_a_reset() {
    let gate = Arc::new(Notify::new());
    let h = harness(TestPreparer::new(
        &["a"],
        vec![Prepared::Fake(vec![Step::Wait(Arc::clone(&gate))])],
    ));
    let s = session("s1");
    let claim = h
        .runtime
        .attach(&s, Attach::claiming(ClaimToken::mint()).present())
        .await
        .unwrap();
    let run = h.runtime.start(on_session("s1", "q")).await.unwrap();
    let record = h
        .runtime
        .shared
        .run(&run)
        .expect("the runtime holds the run");
    eventually("the run binds its context", || record.context().is_some()).await;
    let context = record.context().expect("the run's context is bound");
    assert!(context.attendance().claimed);

    let reset = SessionEvent {
        session_id: s.clone(),
        run_id: None,
        id: SessionEventId::mint(),
        seq: SequenceNumber::FIRST,
        at: aura_events::Timestamp::now(),
        payload: SessionEventPayload::Lifecycle(LifecycleEvent::ObserversReset),
    };
    crate::runtime::observe::ObserverProjection::new(&h.runtime.shared).apply(&reset);

    assert_eq!(h.runtime.claimant(&s), None);
    assert_eq!(
        h.runtime.observer_counts(&s),
        Some(ObserverCounts::default())
    );
    assert_eq!(
        context.attendance(),
        Attendance {
            present: false,
            claimed: false,
        }
    );
    gate.notify_one();
    h.ended(run).await;
    drop(claim);
}
