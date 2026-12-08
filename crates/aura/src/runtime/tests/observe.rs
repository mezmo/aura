//! Observer tests: attaching and detaching, claims and attendance, and how
//! observers fare through reopens, drains and stalled journal writes.

use aura_events::SessionEventId;
use aura_events::run::{DetachCause, ObserverKind};
use futures::StreamExt;

use super::*;
use crate::journal::{Cursor, JournalItem};

fn session(name: &str) -> SessionId {
    SessionId::new(name).unwrap()
}

/// The next item on a subscription. Fails the test if none arrives in time.
async fn next_item(sub: &mut Subscription) -> JournalItem {
    tokio::time::timeout(PATIENCE, sub.next())
        .await
        .expect("an item arrives in time")
        .expect("the subscription is open")
}

impl Harness {
    /// The run's context, once the run streams.
    async fn context(&self, run: RunId) -> Arc<RunContext> {
        let record = self
            .runtime
            .shared
            .run(&run)
            .expect("the runtime holds the run");
        eventually("the run binds its context", || record.context().is_some()).await;
        record.context().expect("the run's context is bound")
    }

    /// Waits until the store holds an event of `kind` for `session`.
    async fn journaled(&self, session: &SessionId, kind: &str) {
        tokio::time::timeout(PATIENCE, async {
            while !kinds(&self.journal(session).await).contains(&kind) {
                tokio::time::sleep(Duration::from_millis(1)).await;
            }
        })
        .await
        .unwrap_or_else(|_| panic!("timed out waiting for `{kind}` on the journal"));
    }
}

/// Attaching opens the session and records the observer. Detaching records
/// `Released` and lets the now-idle session go. Neither event names a run,
/// since none was live.
#[tokio::test]
async fn an_observer_attaches_and_detaches_before_any_run() {
    let h = harness(TestPreparer::new(&["a"], vec![]));
    let s = session("s1");

    let sub = h
        .runtime
        .attach(&s, Attach::collecting().present())
        .await
        .unwrap();
    let id = sub.observer().id.clone();
    assert_eq!(sub.observer().kind, ObserverKind::Collecting);
    assert!(sub.observer().presence);
    assert_eq!(
        h.runtime.observer_counts(&s),
        Some(ObserverCounts {
            collecting: 1,
            claiming: 0,
            present: 1,
        })
    );

    sub.detach().await;
    assert_eq!(
        h.runtime.observer_counts(&s),
        None,
        "the session went with its last observer"
    );

    let events = h.journal(&s).await;
    assert_eq!(kinds(&events), ["observer_attached", "observer_detached"]);
    assert!(events.iter().all(|event| event.run_id.is_none()));
    match &events[1].payload {
        SessionEventPayload::Lifecycle(LifecycleEvent::ObserverDetached { observer, because }) => {
            assert_eq!(observer.id, id);
            assert_eq!(*because, DetachCause::Released);
        }
        other => panic!("not ObserverDetached: {other:?}"),
    }
}

/// Dropping a subscription detaches the observer the same way.
#[tokio::test]
async fn dropping_a_subscription_detaches_its_observer() {
    let h = harness(TestPreparer::new(&["a"], vec![]));
    let s = session("s1");

    let sub = h.runtime.attach(&s, Attach::claiming()).await.unwrap();
    assert_eq!(h.runtime.observer_counts(&s).unwrap().claiming, 1);
    drop(sub);

    assert_eq!(
        h.runtime.observer_counts(&s).unwrap().claiming,
        0,
        "the claim goes with the drop itself"
    );
    h.journaled(&s, "observer_detached").await;
    eventually("the session is let go", || {
        h.runtime.observer_counts(&s).is_none()
    })
    .await;
}

/// A live subscription starts at its own attach. One from the start replays
/// everything the store holds first.
#[tokio::test]
async fn a_subscription_reads_the_sessions_stream_from_its_cursor() {
    let h = harness(TestPreparer::new(
        &["a"],
        vec![Prepared::Scripted(vec![ScriptedTurn::text("hello")])],
    ));
    let s = session("s1");

    let mut live = h.runtime.attach(&s, Attach::claiming()).await.unwrap();
    let run = h.runtime.start(on_session("s1", "q")).await.unwrap();
    let facts = h.ended(run).await;
    assert_eq!(
        facts.run().status,
        RunStatus::Finished,
        "the claim held through the run"
    );

    let mut seen = Vec::new();
    loop {
        match next_item(&mut live).await {
            JournalItem::Recorded(event) => {
                seen.push(kind(&event));
                if event.ends_run() {
                    break;
                }
            }
            other => panic!("not an event: {other:?}"),
        }
    }
    assert_eq!(
        seen[..3],
        ["observer_attached", "accepted", "started"],
        "{seen:?}"
    );
    assert_eq!(seen.last(), Some(&"finished"), "{seen:?}");

    let mut replay = h
        .runtime
        .attach(&s, Attach::collecting().from(Cursor::Start))
        .await
        .unwrap();
    match next_item(&mut replay).await {
        JournalItem::Recorded(event) => {
            assert_eq!(event.seq, SequenceNumber::FIRST);
            assert_eq!(kind(&event), "observer_attached");
        }
        other => panic!("not an event: {other:?}"),
    }

    // A live attach to a session with history starts at its own attach, not
    // at the start of the session.
    let mut later = h.runtime.attach(&s, Attach::collecting()).await.unwrap();
    match next_item(&mut later).await {
        JournalItem::Recorded(event) => match &event.payload {
            SessionEventPayload::Lifecycle(LifecycleEvent::ObserverAttached { observer }) => {
                assert_eq!(observer.id, later.observer().id);
            }
            other => panic!("not its own attach: {other:?}"),
        },
        other => panic!("not an event: {other:?}"),
    }
}

/// A second claim is refused with the claimant's id, and succeeds once the
/// claimant detaches. Collecting observers do not count against the claim.
#[tokio::test]
async fn a_second_claim_is_refused_until_the_first_lets_go() {
    let h = harness(TestPreparer::new(&["a"], vec![]));
    let s = session("s1");

    let first = h.runtime.attach(&s, Attach::claiming()).await.unwrap();
    let _collector = h.runtime.attach(&s, Attach::collecting()).await.unwrap();
    let _another = h
        .runtime
        .attach(&s, Attach::collecting().present())
        .await
        .unwrap();
    match h.runtime.attach(&s, Attach::claiming()).await {
        Err(AttachError::AlreadyClaimed { by }) => assert_eq!(by, first.observer().id),
        other => panic!("not refused: {other:?}"),
    }
    assert_eq!(
        h.runtime.observer_counts(&s),
        Some(ObserverCounts {
            collecting: 2,
            claiming: 1,
            present: 1,
        })
    );

    first.detach().await;
    let second = h.runtime.attach(&s, Attach::claiming()).await.unwrap();
    assert_eq!(h.runtime.observer_counts(&s).unwrap().claiming, 1);
    second.detach().await;
}

/// A run started on a session with a claim and presence sees both from the
/// start. The agent receives them when it begins streaming, the run's
/// context reports them, and a child context, as a worker uses, reads the
/// same values.
#[tokio::test]
async fn a_run_started_under_a_claim_sees_it_from_the_start() {
    let gate = Arc::new(Notify::new());
    let h = harness(TestPreparer::new(
        &["a"],
        vec![Prepared::Fake(vec![Step::Wait(Arc::clone(&gate))])],
    ));
    let s = session("s1");

    let claim = h
        .runtime
        .attach(&s, Attach::claiming().present())
        .await
        .unwrap();
    let run = h.runtime.start(on_session("s1", "q")).await.unwrap();
    let context = h.context(run).await;
    let attended = Attendance {
        present: true,
        claimed: true,
    };
    assert_eq!(context.attendance(), attended);
    assert_eq!(
        h.preparer.attended.lock().unwrap().as_slice(),
        [attended],
        "the agent saw the session's attendance as it began streaming"
    );
    let worker = RunContext::child(&context, None, None, None);
    assert_eq!(worker.attendance(), attended);

    gate.notify_one();
    assert_eq!(h.ended(run).await.run().status, RunStatus::Finished);
    claim.detach().await;
}

/// When the claimant leaves a live run, `ClaimsExhausted` follows the
/// detach and, under the Cancel policy, the run ends `Cancelled` as
/// `Unclaimed`. A collecting observer leaving changes nothing. Events
/// recorded during the run carry its id.
#[tokio::test]
async fn a_live_run_whose_last_claimant_leaves_is_cancelled_as_unclaimed() {
    let gate = Arc::new(Notify::new());
    let h = harness(TestPreparer::new(
        &["a"],
        vec![Prepared::Fake(vec![Step::Wait(gate)])],
    ));
    let s = session("s1");

    let claim = h.runtime.attach(&s, Attach::claiming()).await.unwrap();
    let collector = h.runtime.attach(&s, Attach::collecting()).await.unwrap();
    let run = h.runtime.start(on_session("s1", "q")).await.unwrap();
    let context = h.context(run).await;
    h.journaled(&s, "session_info").await;

    collector.detach().await;
    assert!(context.attendance().claimed);
    assert_eq!(
        h.runtime.facts(&run).unwrap().run().status,
        RunStatus::Running
    );

    claim.detach().await;
    assert!(!context.attendance().claimed);
    let facts = h.ended(run).await;
    assert_eq!(facts.run().status, RunStatus::Cancelled);

    let events = h.journal(&s).await;
    assert_eq!(
        kinds(&events),
        [
            "observer_attached",
            "observer_attached",
            "accepted",
            "started",
            "session_info",
            "observer_detached",
            "observer_detached",
            "claims_exhausted",
            "stop_requested",
            "usage",
            "cancelled",
        ]
    );
    assert!(
        events[2..].iter().all(|event| event.run_id == Some(run)),
        "events while the run was live name it"
    );
    match last_lifecycle(&events) {
        LifecycleEvent::Cancelled {
            cause: CancelCause::Unclaimed,
            ..
        } => {}
        other => panic!("not cancelled as unclaimed: {other:?}"),
    }
}

/// Under the Continue policy the run goes on unclaimed.
#[tokio::test]
async fn a_run_under_continue_outlives_its_claimant() {
    let gate = Arc::new(Notify::new());
    let h = harness(TestPreparer::new(
        &["a"],
        vec![Prepared::Fake(vec![Step::Wait(Arc::clone(&gate))])],
    ));
    let s = session("s1");

    let claim = h.runtime.attach(&s, Attach::claiming()).await.unwrap();
    let run = h
        .runtime
        .start(StartRun {
            liveness: Liveness {
                policy: LivenessPolicy::Continue,
                grace: Duration::ZERO,
            },
            ..on_session("s1", "q")
        })
        .await
        .unwrap();
    h.context(run).await;

    claim.detach().await;
    h.journaled(&s, "claims_exhausted").await;
    assert_eq!(
        h.runtime.facts(&run).unwrap().run().status,
        RunStatus::Running
    );

    gate.notify_one();
    assert_eq!(h.ended(run).await.run().status, RunStatus::Finished);
}

/// Attaching and detaching during a run update the run's context at once.
/// A run with no claimant keeps going, and one claimed mid-run is cancelled
/// when that claimant leaves.
#[tokio::test]
async fn attaching_mid_run_reaches_the_runs_context() {
    let gate = Arc::new(Notify::new());
    let h = harness(TestPreparer::new(
        &["a"],
        vec![Prepared::Fake(vec![Step::Wait(gate)])],
    ));
    let s = session("s1");

    let run = h.runtime.start(on_session("s1", "q")).await.unwrap();
    let context = h.context(run).await;
    assert!(!context.attendance().present);
    assert!(!context.attendance().claimed);

    let present = h
        .runtime
        .attach(&s, Attach::collecting().present())
        .await
        .unwrap();
    assert!(context.attendance().present);
    assert!(!context.attendance().claimed);
    let claim = h.runtime.attach(&s, Attach::claiming()).await.unwrap();
    assert!(context.attendance().claimed);

    drop(present);
    assert!(!context.attendance().present);
    assert!(context.attendance().claimed);

    claim.detach().await;
    assert_eq!(h.ended(run).await.run().status, RunStatus::Cancelled);
    let events = h.journal(&s).await;
    let attaches: Vec<_> = events
        .iter()
        .filter(|event| kind(event) == "observer_attached")
        .collect();
    assert_eq!(attaches.len(), 2);
    assert!(attaches.iter().all(|event| event.run_id == Some(run)));
}

/// A session with an observer is kept after its runs are let go, and is let
/// go when the observer detaches.
#[tokio::test]
async fn a_session_with_an_observer_outlives_its_runs_retention() {
    let h = harness_retaining(
        TestPreparer::new(
            &["a"],
            vec![Prepared::Scripted(vec![ScriptedTurn::text("hello")])],
        ),
        Duration::from_millis(10),
    );
    let s = session("s1");

    let sub = h.runtime.attach(&s, Attach::collecting()).await.unwrap();
    let run = h.runtime.start(on_session("s1", "q")).await.unwrap();
    h.ended(run).await;
    eventually("the run is let go", || h.runtime.facts(&run).is_none()).await;
    assert!(
        h.runtime.observer_counts(&s).is_some(),
        "the session stays for its observer"
    );

    sub.detach().await;
    assert!(h.runtime.observer_counts(&s).is_none());
}

/// Draining ends existing subscriptions, since each session's journal goes
/// with it, and refuses new attaches.
#[tokio::test]
async fn drain_ends_subscriptions_and_refuses_new_ones() {
    let h = harness(TestPreparer::new(&["a"], vec![]));
    let s = session("s1");

    let mut sub = h.runtime.attach(&s, Attach::collecting()).await.unwrap();
    match next_item(&mut sub).await {
        JournalItem::Recorded(event) => assert_eq!(kind(&event), "observer_attached"),
        other => panic!("not an event: {other:?}"),
    }
    h.runtime.drain(Duration::from_millis(10)).await;

    let ended = tokio::time::timeout(PATIENCE, sub.next())
        .await
        .expect("the stream ends in time");
    assert!(ended.is_none(), "{ended:?}");
    assert!(matches!(
        h.runtime.attach(&s, Attach::collecting()).await,
        Err(AttachError::ShuttingDown)
    ));
}

/// A session reopened after another writer fenced it keeps its observers.
/// The claim still holds, a run started afterwards sees it, the claimant's
/// stream moves to the new journal with the other writer's events in it,
/// and the observer's detach is recorded on the new journal.
#[tokio::test]
async fn a_reopened_fenced_session_keeps_its_observers() {
    // The journal is fenced (two writers detected) before the run starts,
    // so the run is never prepared, and the preparer's list below has no
    // entry for it.
    let gate = Arc::new(Notify::new());
    let h = harness(TestPreparer::new(
        &["a"],
        vec![Prepared::Fake(vec![Step::Wait(gate)])],
    ));
    let s = session("s1");

    let mut claim = h.runtime.attach(&s, Attach::claiming()).await.unwrap();
    h.journals
        .append(
            &s,
            h.journals.latest(&s).await.unwrap(),
            SessionEventId::mint(),
            None,
            aura_events::Timestamp::now(),
            SessionEventPayload::Agent(AgentEvent::single_agent(AgentEventPayload::TextDelta {
                content: "from another writer".to_owned(),
            })),
        )
        .await
        .unwrap();
    let fenced = h.runtime.start(on_session("s1", "q")).await.unwrap();
    assert_eq!(
        h.settled(fenced).await,
        None,
        "the journal, fenced (two writers detected), refused the run's `Accepted`"
    );

    match h.runtime.attach(&s, Attach::claiming()).await {
        Err(AttachError::AlreadyClaimed { by }) => assert_eq!(by, claim.observer().id),
        other => panic!("the claim did not survive the reopen: {other:?}"),
    }
    let run = h.runtime.start(on_session("s1", "q")).await.unwrap();
    let context = h.context(run).await;
    assert!(context.attendance().claimed);

    let mut seen = Vec::new();
    while seen.last() != Some(&"started") {
        match next_item(&mut claim).await {
            JournalItem::Recorded(event) => seen.push(kind(&event)),
            other => panic!("not an event: {other:?}"),
        }
    }
    assert_eq!(
        seen,
        ["observer_attached", "text_delta", "accepted", "started"]
    );

    claim.detach().await;
    assert_eq!(h.ended(run).await.run().status, RunStatus::Cancelled);
    let events = h.journal(&s).await;
    let tail: Vec<_> = kinds(&events).into_iter().rev().take(5).collect();
    assert_eq!(
        tail,
        [
            "cancelled",
            "usage",
            "stop_requested",
            "claims_exhausted",
            "observer_detached"
        ]
    );
}

/// A claimant that leaves while the run is writing its ending is recorded
/// without naming the run, and no `ClaimsExhausted` follows the run's
/// ending.
#[tokio::test]
async fn a_claimant_leaving_as_the_run_ends_does_not_name_it() {
    let gate = Arc::new(Notify::new());
    let runs = Arc::new(InMemoryRunStore::new());
    let store = Arc::new(GatedRunStore::over(&runs, Arc::clone(&gate)));
    let h = harness_over(
        TestPreparer::new(&["a"], vec![Prepared::Fake(Vec::new())]),
        DEFAULT_RETENTION,
        Arc::clone(&store) as Arc<dyn RunStore>,
        runs,
    );
    let s = session("s1");

    let claim = h.runtime.attach(&s, Attach::claiming()).await.unwrap();
    let run = h.runtime.start(on_session("s1", "q")).await.unwrap();
    eventually("the run is writing its ending", || {
        store.gated_writes.load(Ordering::SeqCst) == 1
    })
    .await;
    // The ending's append holds the journal while the store writes the
    // run's ending, so the detach is written once the gate opens.
    let detached = tokio::spawn(claim.detach());
    eventually("the claimant has left", || {
        h.runtime
            .observer_counts(&s)
            .is_some_and(|counts| counts.claiming == 0)
    })
    .await;
    gate.notify_one();
    detached.await.unwrap();

    assert_eq!(h.ended(run).await.run().status, RunStatus::Finished);
    let events = h.journal(&s).await;
    assert_eq!(
        kinds(&events),
        [
            "observer_attached",
            "accepted",
            "started",
            "session_info",
            "usage",
            "finished",
            "observer_detached",
        ]
    );
    assert_eq!(events.last().unwrap().run_id, None);
}

/// A detach is recorded, and the session let go, even if the caller stops
/// waiting part-way.
#[tokio::test]
async fn a_detach_dropped_part_way_is_still_recorded() {
    let h = harness(TestPreparer::new(&["a"], vec![]));
    let s = session("s1");

    let sub = h.runtime.attach(&s, Attach::collecting()).await.unwrap();
    let _ = tokio::time::timeout(Duration::ZERO, sub.detach()).await;

    h.journaled(&s, "observer_detached").await;
    eventually("the session is let go", || {
        h.runtime.observer_counts(&s).is_none()
    })
    .await;
}

/// A journal store with a gate on `append`.
pub(super) struct GatedJournalStore {
    pub(super) inner: Arc<dyn JournalStore>,
    pub(super) gate: Arc<Notify>,
    /// Which appends wait for the gate.
    pub(super) gates: fn(&SessionEventPayload) -> bool,
    /// Whether an append that waited for the gate is refused, rather than
    /// stored.
    pub(super) refuses: bool,
}

pub(super) fn observer_attached(payload: &SessionEventPayload) -> bool {
    matches!(
        payload,
        SessionEventPayload::Lifecycle(LifecycleEvent::ObserverAttached { .. })
    )
}

fn observer_detached(payload: &SessionEventPayload) -> bool {
    matches!(
        payload,
        SessionEventPayload::Lifecycle(LifecycleEvent::ObserverDetached { .. })
    )
}

#[async_trait]
impl JournalStore for GatedJournalStore {
    /// Waits for the gate before an append that the store's `gates` check
    /// picks, which lets a test pause a caller mid-append. After the gate,
    /// refuses the append when `refuses` is set, as a durable store that
    /// fails to write would.
    async fn append(
        &self,
        session: &SessionId,
        expected: Option<SequenceNumber>,
        id: SessionEventId,
        run_id: Option<RunId>,
        at: aura_events::Timestamp,
        payload: SessionEventPayload,
    ) -> Result<Arc<SessionEvent>, SessionStoreError> {
        if (self.gates)(&payload) {
            self.gate.notified().await;
            if self.refuses {
                return Err(SessionStoreError::Request {
                    reason: "the gated append is refused".to_owned(),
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

/// The observer an attach or detach event names.
fn observer_named(event: &SessionEvent) -> &ObserverId {
    match &event.payload {
        SessionEventPayload::Lifecycle(
            LifecycleEvent::ObserverAttached { observer }
            | LifecycleEvent::ObserverDetached { observer, .. },
        ) => &observer.id,
        other => panic!("not an attach or detach: {other:?}"),
    }
}

/// An attach dropped while it waits for its turn, before its event's
/// append has started, leaves no observer, no claim and no event behind.
#[tokio::test]
async fn an_attach_dropped_before_its_append_starts_leaves_nothing_behind() {
    let gate = Arc::new(Notify::new());
    let h = harness_gating(
        TestPreparer::new(&["a"], vec![]),
        DEFAULT_RETENTION,
        &gate,
        observer_attached,
    );
    let s = session("s1");
    // The store holds the first attach's event, so the second waits its
    // turn behind it.
    let first = tokio::spawn({
        let runtime = Arc::clone(&h.runtime);
        let s = s.clone();
        async move { runtime.attach(&s, Attach::collecting()).await }
    });
    eventually("the first attach is registered", || {
        h.runtime
            .observer_counts(&s)
            .is_some_and(|counts| counts.collecting == 1)
    })
    .await;

    let dropped = tokio::time::timeout(
        Duration::from_millis(20),
        h.runtime.attach(&s, Attach::claiming().present()),
    )
    .await;
    assert!(dropped.is_err(), "the attach was still waiting its turn");
    assert_eq!(
        h.runtime
            .observer_counts(&s)
            .map_or(0, |counts| counts.claiming),
        0,
        "the claim goes with the dropped attach"
    );

    gate.notify_one();
    let first = first.await.unwrap().unwrap();
    let events = h.journal(&s).await;
    assert_eq!(kinds(&events), ["observer_attached"]);
    assert_eq!(observer_named(&events[0]), &first.observer().id);
    first.detach().await;
    eventually("the session is let go", || {
        h.runtime.observer_counts(&s).is_none()
    })
    .await;
}

/// An attach dropped while its event is being appended is still journaled,
/// since an append that has started finishes. Its detach is journaled after
/// it. The claim goes at once, and the stream shows the observer coming and
/// going.
#[tokio::test]
async fn an_attach_dropped_while_its_event_is_appended_is_journaled_and_detached() {
    let gate = Arc::new(Notify::new());
    let h = harness_gating(
        TestPreparer::new(&["a"], vec![]),
        DEFAULT_RETENTION,
        &gate,
        observer_attached,
    );
    let s = session("s1");

    let dropped = tokio::time::timeout(
        Duration::from_millis(20),
        h.runtime.attach(&s, Attach::claiming().present()),
    )
    .await;
    assert!(dropped.is_err(), "the attach was still appending its event");
    assert_eq!(
        h.runtime
            .observer_counts(&s)
            .map_or(0, |counts| counts.claiming),
        0,
        "the claim goes with the dropped attach"
    );

    gate.notify_one();
    h.journaled(&s, "observer_detached").await;
    let events = h.journal(&s).await;
    assert_eq!(kinds(&events), ["observer_attached", "observer_detached"]);
    assert_eq!(observer_named(&events[0]), observer_named(&events[1]));
    eventually("the session is let go", || {
        h.runtime.observer_counts(&s).is_none()
    })
    .await;
}

/// An attach is dropped while its event is being appended, and the store
/// then refuses the event. The attach leaves nothing behind. The observer
/// and its claim go at once, and the runtime holds the session until the
/// store answers. The stream then has no attach, no detach and no lost
/// claim, and the session is let go.
#[tokio::test]
async fn an_attach_dropped_while_its_event_is_appended_and_then_refused_leaves_nothing_behind() {
    let gate = Arc::new(Notify::new());
    let h = harness_refusing_at_gate(TestPreparer::new(&["a"], vec![]), &gate, observer_attached);
    let s = session("s1");

    let dropped = tokio::time::timeout(
        Duration::from_millis(20),
        h.runtime.attach(&s, Attach::claiming().present()),
    )
    .await;
    assert!(dropped.is_err(), "the attach was still appending its event");
    assert_eq!(
        h.runtime.observer_counts(&s),
        Some(ObserverCounts::default()),
        "the observer goes at once, and the session is held"
    );

    gate.notify_one();
    eventually("the session is let go", || {
        h.runtime.observer_counts(&s).is_none()
    })
    .await;
    // A detach would be written after the observer is taken off, so wait
    // long enough for one to be journaled before checking that none was.
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert_eq!(kinds(&h.journal(&s).await), Vec::<&str>::new());
}

/// A claim is dropped while its attach event is being appended, and the
/// store then refuses the event. The session's live run has the Cancel
/// liveness policy, but it never sees the claim: no attach, detach, lost
/// claim or stop is journaled, and the run goes on.
#[tokio::test]
async fn a_claim_dropped_mid_append_and_refused_does_not_stop_the_live_run() {
    let gate = Arc::new(Notify::new());
    let never = Arc::new(Notify::new());
    let h = harness_refusing_at_gate(
        TestPreparer::new(&["a"], vec![Prepared::Fake(vec![Step::Wait(never)])]),
        &gate,
        observer_attached,
    );
    let s = session("s1");
    let run = h.runtime.start(on_session("s1", "q")).await.unwrap();
    eventually("the run is running", || {
        h.runtime
            .facts(&run)
            .is_some_and(|facts| facts.run().status == RunStatus::Running)
    })
    .await;

    let dropped = tokio::time::timeout(
        Duration::from_millis(20),
        h.runtime.attach(&s, Attach::claiming()),
    )
    .await;
    assert!(dropped.is_err(), "the attach was still appending its event");
    gate.notify_one();
    eventually("the observer is taken off", || {
        h.runtime
            .observer_counts(&s)
            .is_some_and(|counts| counts.claiming == 0)
    })
    .await;
    // A detach or a stop would be written after the observer is taken off,
    // so wait long enough for one to be journaled before checking that none
    // was.
    tokio::time::sleep(Duration::from_millis(50)).await;

    let events = h.journal(&s).await;
    assert!(
        kinds(&events).iter().all(|kind| ![
            "observer_attached",
            "observer_detached",
            "claims_exhausted",
            "stop_requested"
        ]
        .contains(kind)),
        "{:?}",
        kinds(&events)
    );
    assert_eq!(
        h.runtime.facts(&run).map(|facts| facts.run().status),
        Some(RunStatus::Running),
        "the run goes on"
    );
    h.runtime.drain(Duration::ZERO).await;
}

/// A claim dropped while its attach event is being appended comes off the
/// session at once. So a claimed start on the session in the meantime is
/// not refused because of that claim. The dropped attach and its detach are
/// journaled, and the start's own attach comes after them.
#[tokio::test]
async fn a_claim_dropped_mid_append_does_not_refuse_a_claimed_start_meanwhile() {
    let gate = Arc::new(Notify::new());
    let never = Arc::new(Notify::new());
    let h = harness_gating(
        TestPreparer::new(&["a"], vec![Prepared::Fake(vec![Step::Wait(never)])]),
        DEFAULT_RETENTION,
        &gate,
        observer_attached,
    );
    let s = session("s1");

    let dropped = tokio::time::timeout(
        Duration::from_millis(20),
        h.runtime.attach(&s, Attach::claiming()),
    )
    .await;
    assert!(dropped.is_err(), "the attach was still appending its event");
    assert_eq!(
        h.runtime
            .observer_counts(&s)
            .map_or(0, |counts| counts.claiming),
        0,
        "the claim goes with the dropped attach"
    );
    let start = tokio::spawn({
        let runtime = Arc::clone(&h.runtime);
        async move {
            runtime
                .start_attached(on_session("s1", "q"), Attach::claiming())
                .await
        }
    });
    eventually("the claimed start's observer is registered", || {
        h.runtime
            .observer_counts(&s)
            .is_some_and(|counts| counts.claiming == 1)
    })
    .await;

    gate.notify_one();
    h.journaled(&s, "observer_detached").await;
    gate.notify_one();
    let admitted = tokio::time::timeout(PATIENCE, start)
        .await
        .expect("the claimed start is written")
        .unwrap()
        .expect("the claimed start is not refused");
    let events = h.journal(&s).await;
    let observer_events: Vec<&Arc<SessionEvent>> = events
        .iter()
        .filter(|event| kind(event).starts_with("observer_"))
        .collect();
    assert_eq!(
        observer_events
            .iter()
            .map(|event| kind(event))
            .collect::<Vec<_>>(),
        [
            "observer_attached",
            "observer_detached",
            "observer_attached"
        ]
    );
    assert_eq!(
        observer_named(observer_events[2]),
        &admitted.subscription.observer().id
    );
    h.runtime.drain(Duration::ZERO).await;
}

/// A claim on a live run with the Cancel liveness policy is dropped while
/// its attach event is being appended. Once the attach is journaled, the
/// runtime acts on the lost claim: the stream shows the attach, the detach
/// and the lost claim, and the run is stopped as `Unclaimed`.
#[tokio::test]
async fn a_claim_dropped_mid_append_that_lands_stops_the_live_run_as_unclaimed() {
    let gate = Arc::new(Notify::new());
    let never = Arc::new(Notify::new());
    let h = harness_gating(
        TestPreparer::new(&["a"], vec![Prepared::Fake(vec![Step::Wait(never)])]),
        DEFAULT_RETENTION,
        &gate,
        observer_attached,
    );
    let s = session("s1");
    let run = h.runtime.start(on_session("s1", "q")).await.unwrap();
    eventually("the run is running", || {
        h.runtime
            .facts(&run)
            .is_some_and(|facts| facts.run().status == RunStatus::Running)
    })
    .await;

    let dropped = tokio::time::timeout(
        Duration::from_millis(20),
        h.runtime.attach(&s, Attach::claiming()),
    )
    .await;
    assert!(dropped.is_err(), "the attach was still appending its event");
    gate.notify_one();

    let facts = h.ended(run).await;
    assert_eq!(facts.run().status, RunStatus::Cancelled);
    let events = h.journal(&s).await;
    let after_the_run_started: Vec<&str> = kinds(&events)
        .into_iter()
        .filter(|kind| {
            [
                "observer_attached",
                "observer_detached",
                "claims_exhausted",
                "stop_requested",
            ]
            .contains(kind)
        })
        .collect();
    assert_eq!(
        after_the_run_started,
        [
            "observer_attached",
            "observer_detached",
            "claims_exhausted",
            "stop_requested"
        ]
    );
    match last_lifecycle(&events) {
        LifecycleEvent::Cancelled {
            cause: CancelCause::Unclaimed,
            ..
        } => {}
        other => panic!("not cancelled as unclaimed: {other:?}"),
    }
}

/// While a dropped attach is still being appended, the runtime does not let
/// go of its session. So an attach in the meantime joins the same journal
/// instead of opening a second one for the session. Its event comes after
/// the dropped attach and its detach, and no append is refused as another
/// writer's.
#[tokio::test]
async fn a_session_is_not_reopened_under_a_dropped_attach_still_landing() {
    let gate = Arc::new(Notify::new());
    let h = harness_gating(
        TestPreparer::new(&["a"], vec![]),
        DEFAULT_RETENTION,
        &gate,
        observer_attached,
    );
    let s = session("s1");

    let dropped = tokio::time::timeout(
        Duration::from_millis(20),
        h.runtime.attach(&s, Attach::claiming()),
    )
    .await;
    assert!(dropped.is_err(), "the attach was still appending its event");
    assert!(
        h.runtime.observer_counts(&s).is_some(),
        "the session is held while the dropped attach lands"
    );
    let next = tokio::spawn({
        let runtime = Arc::clone(&h.runtime);
        let s = s.clone();
        async move { runtime.attach(&s, Attach::collecting()).await }
    });
    eventually("the next attach is registered", || {
        h.runtime
            .observer_counts(&s)
            .is_some_and(|counts| counts.collecting == 1)
    })
    .await;

    gate.notify_one();
    h.journaled(&s, "observer_detached").await;
    gate.notify_one();
    let next = tokio::time::timeout(PATIENCE, next)
        .await
        .expect("the next attach is written")
        .unwrap()
        .expect("the next attach is not refused");
    let events = h.journal(&s).await;
    assert_eq!(
        kinds(&events),
        [
            "observer_attached",
            "observer_detached",
            "observer_attached"
        ]
    );
    assert_eq!(observer_named(&events[2]), &next.observer().id);
    let numbers: Vec<u64> = events.iter().map(|event| event.seq.get()).collect();
    assert_eq!(numbers, [1, 2, 3], "one journal numbered the three");
    drop(next);
}

/// A harness whose runtime writes events through a journal store that holds
/// the appends `gates` picks until `gate` is notified.
pub(super) fn harness_gating(
    preparer: TestPreparer,
    retention: Duration,
    gate: &Arc<Notify>,
    gates: fn(&SessionEventPayload) -> bool,
) -> Harness {
    harness_over_gated_store(preparer, retention, gate, gates, false)
}

/// A harness whose runtime writes events through a journal store that holds
/// the appends the given check picks until the given gate is notified, and
/// then refuses them.
fn harness_refusing_at_gate(
    preparer: TestPreparer,
    gate: &Arc<Notify>,
    gates: fn(&SessionEventPayload) -> bool,
) -> Harness {
    harness_over_gated_store(preparer, DEFAULT_RETENTION, gate, gates, true)
}

fn harness_over_gated_store(
    preparer: TestPreparer,
    retention: Duration,
    gate: &Arc<Notify>,
    gates: fn(&SessionEventPayload) -> bool,
    refuses: bool,
) -> Harness {
    let runs = Arc::new(InMemoryRunStore::new());
    let journals = Arc::new(InMemoryJournalStore::new());
    harness_with(
        preparer,
        retention,
        Arc::clone(&runs) as Arc<dyn RunStore>,
        runs,
        Arc::new(GatedJournalStore {
            inner: Arc::clone(&journals) as Arc<dyn JournalStore>,
            gate: Arc::clone(gate),
            gates,
            refuses,
        }),
        journals,
    )
}

/// An attach waiting on a stalled journal write does not hold up a start.
/// The started run appends its `Accepted`, and then `Started`, after the
/// attach.
#[tokio::test]
async fn a_stalled_attach_does_not_hold_up_a_start() {
    let gate = Arc::new(Notify::new());
    let h = harness_gating(
        TestPreparer::new(
            &["a"],
            vec![Prepared::Scripted(vec![ScriptedTurn::text("hello")])],
        ),
        DEFAULT_RETENTION,
        &gate,
        observer_attached,
    );
    let s = session("s1");

    let attach = h.runtime.attach(&s, Attach::claiming());
    tokio::pin!(attach);
    assert!(
        tokio::time::timeout(Duration::from_millis(20), attach.as_mut())
            .await
            .is_err(),
        "the attach is waiting on its write"
    );
    let run = tokio::time::timeout(PATIENCE, h.runtime.start(on_session("s1", "q")))
        .await
        .expect("the start is not held up by the stalled attach")
        .unwrap();

    gate.notify_one();
    let claim = attach.await.unwrap();
    assert_eq!(h.ended(run).await.run().status, RunStatus::Finished);
    let events = h.journal(&s).await;
    assert_eq!(
        kinds(&events)[..3],
        ["observer_attached", "accepted", "started"]
    );
    assert_eq!(events[0].run_id, None, "no run had started at the attach");
    drop(claim);
}

/// An attach to a session whose live run has not yet journaled its
/// `Accepted` waits for that `Accepted`. The attach event then has the
/// run's id, and the run's `Accepted` comes first on the session's stream.
#[tokio::test]
async fn an_attach_waits_for_the_live_runs_accepted() {
    let h = harness(TestPreparer::new(
        &["a"],
        vec![Prepared::Scripted(vec![ScriptedTurn::text("hello")])],
    ));
    let s = session("s1");

    let run = h.runtime.start(on_session("s1", "q")).await.unwrap();
    assert_eq!(
        h.runtime.facts(&run),
        None,
        "the run's task has not yet journaled its `Accepted`"
    );
    let observer = h.runtime.attach(&s, Attach::collecting()).await.unwrap();
    h.ended(run).await;

    let events = h.journal(&s).await;
    assert_eq!(
        kinds(&events)[..3],
        ["accepted", "observer_attached", "started"]
    );
    assert_eq!(events[1].run_id, Some(run), "the attach names the live run");
    drop(observer);
}

/// Before it opens its stream, a run waits for the attaches counted before
/// that wait began. It does not wait for an attach counted after, which is
/// still waiting its turn. That later attach is still journaled before
/// `Started`, since it was counted before the stream opened.
///
/// A stalled attach holds the session's journal, so the run is accepted
/// before the first attach stalls, and its agent is prepared after.
#[tokio::test]
async fn a_run_does_not_wait_for_an_attach_counted_after_it() {
    let gate = Arc::new(Notify::new());
    let preparing = Arc::new(Notify::new());
    let h = harness_gating(
        TestPreparer::new(
            &["a"],
            vec![Prepared::Fake(vec![Step::Wait(Arc::new(Notify::new()))])],
        )
        .gated(Arc::clone(&preparing)),
        DEFAULT_RETENTION,
        &gate,
        observer_attached,
    );
    let s = session("s1");

    let run = h.runtime.start(on_session("s1", "q")).await.unwrap();
    eventually("the run is accepted", || h.runtime.facts(&run).is_some()).await;
    let mut first = Box::pin(h.runtime.attach(&s, Attach::claiming()));
    assert!(
        tokio::time::timeout(Duration::from_millis(20), first.as_mut())
            .await
            .is_err(),
        "the first attach is waiting on its write"
    );
    preparing.notify_one();
    eventually("the run's agent is prepared", || {
        !h.preparer.prepared.lock().unwrap().is_empty()
    })
    .await;
    let mut second = Box::pin(h.runtime.attach(&s, Attach::collecting()));
    assert!(
        tokio::time::timeout(Duration::from_millis(20), second.as_mut())
            .await
            .is_err(),
        "the second attach waits its turn behind the first"
    );

    gate.notify_one();
    let claim = tokio::time::timeout(PATIENCE, first)
        .await
        .expect("the first attach is written")
        .unwrap();
    h.context(run).await;

    gate.notify_one();
    let collecting = tokio::time::timeout(PATIENCE, second)
        .await
        .expect("the second attach is written")
        .unwrap();
    h.journaled(&s, "started").await;
    assert_eq!(
        kinds(&h.journal(&s).await)[..4],
        [
            "accepted",
            "observer_attached",
            "observer_attached",
            "started"
        ]
    );
    drop(collecting);
    drop(claim);
}

/// A run stopped after its agent was prepared, while it waits behind an
/// attach being written, ends without a `Started` event and never opens its
/// stream.
///
/// A stalled attach holds the session's journal, so the run is accepted
/// before the attach stalls, and its agent is prepared after.
#[tokio::test]
async fn a_run_stopped_while_waiting_behind_an_attach_writes_no_started() {
    let gate = Arc::new(Notify::new());
    let preparing = Arc::new(Notify::new());
    let never = Arc::new(Notify::new());
    let h = harness_gating(
        TestPreparer::new(&["a"], vec![Prepared::Fake(vec![Step::Wait(never)])])
            .gated(Arc::clone(&preparing)),
        DEFAULT_RETENTION,
        &gate,
        observer_attached,
    );
    let s = session("s1");

    let run = h.runtime.start(on_session("s1", "q")).await.unwrap();
    eventually("the run is accepted", || h.runtime.facts(&run).is_some()).await;
    let attach = h.runtime.attach(&s, Attach::collecting());
    tokio::pin!(attach);
    assert!(
        tokio::time::timeout(Duration::from_millis(20), attach.as_mut())
            .await
            .is_err(),
        "the attach is waiting on its write"
    );
    preparing.notify_one();
    eventually("the run's agent is prepared", || {
        !h.preparer.prepared.lock().unwrap().is_empty()
    })
    .await;
    assert!(h.runtime.cancel(&run, CancelCause::External, None));

    gate.notify_one();
    let observer = attach.await.unwrap();
    assert_eq!(h.ended(run).await.run().status, RunStatus::Cancelled);
    assert_eq!(
        kinds(&h.journal(&s).await),
        [
            "accepted",
            "observer_attached",
            "stop_requested",
            "cancelled"
        ]
    );
    assert!(
        h.preparer.attended.lock().unwrap().is_empty(),
        "the stopped run never opened its stream"
    );
    drop(observer);
}

/// An observer that leaves while its run's stream is being opened has its
/// detach journaled before the run's `Started`.
#[tokio::test]
async fn a_detach_while_the_stream_opens_comes_before_started() {
    let detaching = Arc::new(Notify::new());
    let opening = Arc::new(Notify::new());
    let finish = Arc::new(Notify::new());
    let h = harness_gating(
        TestPreparer::new(
            &["a"],
            vec![Prepared::Fake(vec![Step::Wait(Arc::clone(&finish))])],
        )
        .opening_gated(Arc::clone(&opening)),
        DEFAULT_RETENTION,
        &detaching,
        observer_detached,
    );
    let s = session("s1");

    let observer = h.runtime.attach(&s, Attach::collecting()).await.unwrap();
    let run = h.runtime.start(on_session("s1", "q")).await.unwrap();
    eventually("the run is opening its stream", || {
        !h.preparer.attended.lock().unwrap().is_empty()
    })
    .await;
    drop(observer);
    opening.notify_one();
    // Time enough for a run that does not wait for the detach to append
    // `Started` ahead of it.
    tokio::time::sleep(Duration::from_millis(20)).await;
    detaching.notify_one();
    finish.notify_one();

    assert_eq!(h.ended(run).await.run().status, RunStatus::Finished);
    assert_eq!(
        kinds(&h.journal(&s).await)[..4],
        [
            "observer_attached",
            "accepted",
            "observer_detached",
            "started"
        ]
    );
}

/// A run whose last claimant leaves while its stream is being opened ends
/// without a `Started` event.
#[tokio::test]
async fn a_run_unclaimed_while_its_stream_opens_writes_no_started() {
    let detaching = Arc::new(Notify::new());
    let opening = Arc::new(Notify::new());
    let never = Arc::new(Notify::new());
    let h = harness_gating(
        TestPreparer::new(&["a"], vec![Prepared::Fake(vec![Step::Wait(never)])])
            .opening_gated(Arc::clone(&opening)),
        DEFAULT_RETENTION,
        &detaching,
        observer_detached,
    );
    let s = session("s1");

    let claim = h.runtime.attach(&s, Attach::claiming()).await.unwrap();
    let run = h.runtime.start(on_session("s1", "q")).await.unwrap();
    eventually("the run is opening its stream", || {
        !h.preparer.attended.lock().unwrap().is_empty()
    })
    .await;
    drop(claim);
    opening.notify_one();
    tokio::time::sleep(Duration::from_millis(20)).await;
    detaching.notify_one();

    assert_eq!(h.ended(run).await.run().status, RunStatus::Cancelled);
    let kinds = kinds(&h.journal(&s).await);
    assert!(!kinds.contains(&"started"), "{kinds:?}");
}

/// An attach waiting on a stalled journal write does not hold up a drain,
/// and gives up once the drain is done, so the session's other
/// subscriptions still end.
#[tokio::test]
async fn a_stalled_attach_neither_holds_up_nor_outlives_a_drain() {
    let gate = Arc::new(Notify::new());
    let h = harness_gating(
        TestPreparer::new(&["a"], vec![]),
        DEFAULT_RETENTION,
        &gate,
        observer_attached,
    );

    let s = session("s1");
    gate.notify_one();
    let mut staying = h.runtime.attach(&s, Attach::collecting()).await.unwrap();
    let attach = h.runtime.attach(&s, Attach::claiming());
    tokio::pin!(attach);
    assert!(
        tokio::time::timeout(Duration::from_millis(20), attach.as_mut())
            .await
            .is_err(),
        "the attach is waiting on its write"
    );
    tokio::time::timeout(PATIENCE, h.runtime.drain(Duration::from_millis(10)))
        .await
        .expect("the drain is not held up by the stalled attach");

    let refused = tokio::time::timeout(PATIENCE, attach)
        .await
        .expect("the attach gives up once the drain is done");
    assert!(
        matches!(refused, Err(AttachError::ShuttingDown)),
        "{refused:?}"
    );
    let ended =
        tokio::time::timeout(PATIENCE, async { while staying.next().await.is_some() {} }).await;
    assert!(ended.is_ok(), "the subscription ends after the drain");
}

/// A session is not let go while an observer's detach is still being
/// written, even once its last run's retention has passed, so a later start
/// cannot open a second journal beside the one the detach is writing to.
#[tokio::test]
async fn a_session_stays_while_a_detach_is_written() {
    let gate = Arc::new(Notify::new());
    let h = harness_gating(
        TestPreparer::new(
            &["a"],
            vec![Prepared::Scripted(vec![ScriptedTurn::text("hello")])],
        ),
        Duration::from_millis(10),
        &gate,
        observer_detached,
    );
    let s = session("s1");

    let sub = h.runtime.attach(&s, Attach::collecting()).await.unwrap();
    let run = h.runtime.start(on_session("s1", "q")).await.unwrap();
    h.ended(run).await;
    drop(sub);
    eventually("the run is let go", || h.runtime.facts(&run).is_none()).await;
    assert!(
        h.runtime.observer_counts(&s).is_some(),
        "the session stays while its detach is written"
    );

    gate.notify_one();
    h.journaled(&s, "observer_detached").await;
    eventually("the session is let go", || {
        h.runtime.observer_counts(&s).is_none()
    })
    .await;
}

/// Losing the last claim stops the run at once, without waiting for the
/// detach to be written. The run's ending waits for the detach instead, so
/// the stream still shows the claim going first.
#[tokio::test]
async fn losing_the_claim_stops_the_run_before_the_detach_is_written() {
    let journal_gate = Arc::new(Notify::new());
    let h = harness_gating(
        TestPreparer::new(
            &["a"],
            vec![Prepared::Fake(vec![Step::Wait(Arc::new(Notify::new()))])],
        ),
        DEFAULT_RETENTION,
        &journal_gate,
        observer_detached,
    );
    let s = session("s1");

    let claim = h.runtime.attach(&s, Attach::claiming()).await.unwrap();
    let run = h.runtime.start(on_session("s1", "q")).await.unwrap();
    h.context(run).await;
    h.journaled(&s, "session_info").await;
    let record = h.runtime.shared.run(&run).unwrap();

    drop(claim);
    assert_eq!(
        record.stopped(),
        Some((CancelCause::Unclaimed, None)),
        "the run is stopped as the claim goes"
    );
    eventually("the run's stream ends", || !record.stoppable()).await;
    assert!(
        !kinds(&h.journal(&s).await).contains(&"cancelled"),
        "the run's ending waits for the detach"
    );

    journal_gate.notify_one();
    assert_eq!(h.ended(run).await.run().status, RunStatus::Cancelled);
    let events = h.journal(&s).await;
    let tail: Vec<_> = kinds(&events).into_iter().rev().take(5).collect();
    assert_eq!(
        tail,
        [
            "cancelled",
            "usage",
            "stop_requested",
            "claims_exhausted",
            "observer_detached"
        ]
    );
}

/// A detach stalled on its write does not keep the session's journal alive
/// past a drain, so the session's other subscriptions still end.
#[tokio::test]
async fn a_stalled_detach_does_not_outlive_a_drain() {
    let gate = Arc::new(Notify::new());
    let h = harness_gating(
        TestPreparer::new(&["a"], vec![]),
        DEFAULT_RETENTION,
        &gate,
        observer_detached,
    );
    let s = session("s1");

    let leaving = h.runtime.attach(&s, Attach::collecting()).await.unwrap();
    let mut staying = h.runtime.attach(&s, Attach::collecting()).await.unwrap();
    drop(leaving);
    h.runtime.drain(Duration::from_millis(10)).await;

    let ended =
        tokio::time::timeout(PATIENCE, async { while staying.next().await.is_some() {} }).await;
    assert!(ended.is_ok(), "the subscription ends after the drain");
}

/// A detach still being written when its session is reopened keeps its
/// place: an attach that reopens the session waits behind it, so the new
/// journal shows the detach first, and the reopened session goes once both
/// are written and its observer has left.
#[tokio::test]
async fn a_detach_pending_across_a_reopen_keeps_its_place() {
    let h = harness(TestPreparer::new(&["a"], vec![]));
    let s = session("s1");

    let leaving = h.runtime.attach(&s, Attach::collecting()).await.unwrap();
    h.journals
        .append(
            &s,
            h.journals.latest(&s).await.unwrap(),
            SessionEventId::mint(),
            None,
            aura_events::Timestamp::now(),
            SessionEventPayload::Agent(AgentEvent::single_agent(AgentEventPayload::TextDelta {
                content: "from another writer".to_owned(),
            })),
        )
        .await
        .unwrap();
    assert!(
        matches!(
            h.runtime.attach(&s, Attach::collecting()).await,
            Err(AttachError::Store(SessionStoreError::Conflict { .. }))
        ),
        "the attach finds the journal fenced"
    );
    let pending = h
        .runtime
        .shared
        .unregister(&s, &leaving.observer().id)
        .expect("the observer is attached");

    let reopening = h.runtime.attach(&s, Attach::collecting());
    tokio::pin!(reopening);
    assert!(
        tokio::time::timeout(Duration::from_millis(20), reopening.as_mut())
            .await
            .is_err(),
        "the reopening attach waits behind the pending detach"
    );
    assert!(
        h.runtime.observer_counts(&s).is_some(),
        "the session is held while the detach is pending"
    );

    h.runtime
        .shared
        .record_detach(pending, DetachCause::Released)
        .await;
    let reopened = tokio::time::timeout(PATIENCE, reopening)
        .await
        .expect("the attach goes ahead once the detach is written")
        .unwrap();
    let events = h.journal(&s).await;
    let tail: Vec<_> = kinds(&events).into_iter().rev().take(2).collect();
    assert_eq!(tail, ["observer_attached", "observer_detached"]);

    reopened.detach().await;
    assert_eq!(
        h.runtime.observer_counts(&s),
        None,
        "the reopened session goes once its writes are done and its observer has left"
    );
    drop(leaving);
}

/// A claim given up and taken straight back, as a client reconnecting does,
/// shows on the stream in that order: the old claimant's detach and the
/// run's claims going come before the new claimant's attach.
#[tokio::test]
async fn a_claim_given_up_and_retaken_journals_in_order() {
    let gate = Arc::new(Notify::new());
    let h = harness(TestPreparer::new(
        &["a"],
        vec![Prepared::Fake(vec![Step::Wait(Arc::clone(&gate))])],
    ));
    let s = session("s1");

    let first = h.runtime.attach(&s, Attach::claiming()).await.unwrap();
    let run = h
        .runtime
        .start(StartRun {
            liveness: Liveness {
                policy: LivenessPolicy::Continue,
                grace: Duration::ZERO,
            },
            ..on_session("s1", "q")
        })
        .await
        .unwrap();
    h.context(run).await;
    h.journaled(&s, "session_info").await;

    drop(first);
    let second = h.runtime.attach(&s, Attach::claiming()).await.unwrap();
    let events = h.journal(&s).await;
    let tail: Vec<_> = kinds(&events).into_iter().rev().take(3).collect();
    assert_eq!(
        tail,
        ["observer_attached", "claims_exhausted", "observer_detached"]
    );
    assert!(
        events[events.len() - 3..]
            .iter()
            .all(|event| event.run_id == Some(run)),
        "all three name the live run"
    );

    gate.notify_one();
    assert_eq!(h.ended(run).await.run().status, RunStatus::Finished);
    drop(second);
}

/// A real single agent hands its run's context to the runtime, so the
/// session's attendance reaches it.
#[tokio::test]
async fn a_single_agent_hands_its_context_to_the_runtime() {
    let h = harness(TestPreparer::new(
        &["a"],
        vec![Prepared::Scripted(vec![ScriptedTurn::text_then_stall(
            "hi",
        )])],
    ));
    let s = session("s1");

    let claim = h
        .runtime
        .attach(&s, Attach::claiming().present())
        .await
        .unwrap();
    let run = h.runtime.start(on_session("s1", "q")).await.unwrap();
    let context = h.context(run).await;
    assert_eq!(
        context.attendance(),
        Attendance {
            present: true,
            claimed: true,
        }
    );
    drop(claim);
}

/// When the attach that reopened a session gives up while waiting behind a
/// pending detach, finishing that detach lets the reopened session go.
#[tokio::test]
async fn a_pending_detach_lets_a_reopened_session_go_when_it_finishes() {
    let h = harness(TestPreparer::new(&["a"], vec![]));
    let s = session("s1");

    let leaving = h.runtime.attach(&s, Attach::collecting()).await.unwrap();
    h.journals
        .append(
            &s,
            h.journals.latest(&s).await.unwrap(),
            SessionEventId::mint(),
            None,
            aura_events::Timestamp::now(),
            SessionEventPayload::Agent(AgentEvent::single_agent(AgentEventPayload::TextDelta {
                content: "from another writer".to_owned(),
            })),
        )
        .await
        .unwrap();
    assert!(
        matches!(
            h.runtime.attach(&s, Attach::collecting()).await,
            Err(AttachError::Store(SessionStoreError::Conflict { .. }))
        ),
        "the attach finds the journal fenced"
    );
    let pending = h
        .runtime
        .shared
        .unregister(&s, &leaving.observer().id)
        .expect("the observer is attached");

    let mut reopening = Box::pin(h.runtime.attach(&s, Attach::collecting()));
    assert!(
        tokio::time::timeout(Duration::from_millis(20), reopening.as_mut())
            .await
            .is_err(),
        "the reopening attach waits behind the pending detach"
    );
    drop(reopening);
    for _ in 0..10 {
        tokio::task::yield_now().await;
    }
    assert!(
        h.runtime.observer_counts(&s).is_some(),
        "the reopened session is held while the detach is pending"
    );

    h.runtime
        .shared
        .record_detach(pending, DetachCause::Released)
        .await;
    assert_eq!(
        h.runtime.observer_counts(&s),
        None,
        "the reopened session goes once the detach is written"
    );
    drop(leaving);
}

/// A detach counted behind an attach still waiting its turn reaches the
/// stream after that attach.
#[tokio::test]
async fn a_detach_waits_behind_an_attach_counted_before_it() {
    let h = harness(TestPreparer::new(&["a"], vec![]));
    let s = session("s1");

    let claim = h.runtime.attach(&s, Attach::claiming()).await.unwrap();
    let collector = h.runtime.attach(&s, Attach::collecting()).await.unwrap();
    let pending = h
        .runtime
        .shared
        .unregister(&s, &collector.observer().id)
        .expect("the observer is attached");
    let mut joining = Box::pin(h.runtime.attach(&s, Attach::collecting()));
    assert!(
        tokio::time::timeout(Duration::from_millis(20), joining.as_mut())
            .await
            .is_err(),
        "the attach waits behind the held detach"
    );
    drop(claim);
    for _ in 0..10 {
        tokio::task::yield_now().await;
    }

    h.runtime
        .shared
        .record_detach(pending, DetachCause::Released)
        .await;
    let joined = tokio::time::timeout(PATIENCE, joining)
        .await
        .expect("the attach goes ahead once the held detach is written")
        .unwrap();
    tokio::time::timeout(PATIENCE, async {
        while kinds(&h.journal(&s).await)
            .iter()
            .filter(|kind| **kind == "observer_detached")
            .count()
            < 2
        {
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
    })
    .await
    .expect("both detaches are written");
    let events = h.journal(&s).await;
    let tail: Vec<_> = kinds(&events).into_iter().rev().take(3).collect();
    assert_eq!(
        tail,
        [
            "observer_detached",
            "observer_attached",
            "observer_detached"
        ]
    );
    drop(joined);
    drop(collector);
}
