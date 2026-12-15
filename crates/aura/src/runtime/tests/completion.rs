//! Completion tests: a run's ending decided once, its session freed once
//! that ending is recorded, and a run stopped at the last moment before its
//! `Started` ending without it.

use aura_events::agent::AgentEventPayload;

use super::observe::GatedJournalStore;
use super::record::EmittedEnding;
use super::*;

fn session(name: &str) -> SessionId {
    SessionId::new(name).unwrap()
}

/// Whether the given payload is a text delta, which only the tests below
/// append.
fn text_delta(payload: &SessionEventPayload) -> bool {
    matches!(
        payload,
        SessionEventPayload::Agent(AgentEvent {
            payload: AgentEventPayload::TextDelta { .. },
            ..
        })
    )
}

/// A harness whose journal store holds every append the given check picks
/// at the given gate.
fn harness_holding_appends(
    preparer: TestPreparer,
    gate: &Arc<Notify>,
    gates: fn(&SessionEventPayload) -> bool,
) -> Harness {
    let runs = Arc::new(InMemoryRunStore::new());
    let journals = Arc::new(InMemoryJournalStore::new());
    harness_with(
        preparer,
        DEFAULT_RETENTION,
        Arc::clone(&runs) as Arc<dyn RunStore>,
        runs,
        Arc::new(GatedJournalStore {
            inner: Arc::clone(&journals) as Arc<dyn JournalStore>,
            gate: Arc::clone(gate),
            gates,
            refuses: false,
        }),
        journals,
    )
}

/// A run stopped after its last check before `Started`, while its `Started`
/// waits for the session journal's lock, ends without `Started`: the stop is
/// checked again once the run holds the lock.
#[tokio::test(start_paused = true)]
async fn a_run_stopped_while_its_started_waits_for_the_journal_ends_without_started() {
    let opening = Arc::new(Notify::new());
    let held = Arc::new(Notify::new());
    let never = Arc::new(Notify::new());
    let h = harness_holding_appends(
        TestPreparer::new(&["a"], vec![Prepared::Fake(vec![Step::Wait(never)])])
            .opening_gated(Arc::clone(&opening)),
        &held,
        text_delta,
    );
    let s1 = session("s1");

    let run = h.runtime.start(on_session("s1", "q")).await.unwrap();
    eventually("the run opens its stream", || {
        !h.preparer.streamed.lock().unwrap().is_empty()
    })
    .await;
    let journal = Arc::clone(
        &h.runtime
            .shared
            .lock_sessions()
            .get(&s1)
            .expect("the runtime holds the session")
            .journal,
    );
    // Holds the journal's lock: the append waits at the store's gate.
    let holding_the_lock = tokio::spawn(async move {
        journal
            .append(
                None,
                SessionEventPayload::Agent(AgentEvent::single_agent(
                    AgentEventPayload::TextDelta {
                        content: "held".to_owned(),
                    },
                )),
            )
            .await
    });
    tokio::time::sleep(Duration::from_millis(1)).await;
    opening.notify_one();
    // Lets the run pass its checks and wait for the lock with its `Started`.
    tokio::time::sleep(Duration::from_millis(1)).await;

    assert!(h.runtime.cancel(&run, CancelCause::External, None));
    held.notify_one();
    holding_the_lock.await.unwrap().unwrap();

    let facts = h.ended(run).await;
    assert_eq!(facts.run().status, RunStatus::Cancelled);
    let kinds = kinds(&h.journal(&s1).await);
    assert!(!kinds.contains(&"started"), "{kinds:?}");
}

/// A run whose ending panics before the run decides it ends `Failed`, and
/// its session is freed for the next run.
#[tokio::test(start_paused = true)]
async fn a_panic_before_a_run_decides_its_ending_ends_it_failed() {
    let h = harness(TestPreparer::new(
        &["a"],
        vec![
            Prepared::Described(Fake {
                context_window_panics_at_close: true,
                ..Fake::single(vec![Step::Bill {
                    prompt: 100,
                    completion: 10,
                }])
            }),
            Prepared::Fake(Vec::new()),
        ],
    ));
    let s1 = session("s1");

    let run = h.runtime.start(on_session("s1", "q")).await.unwrap();
    let facts = h.ended(run).await;

    assert_eq!(facts.run().status, RunStatus::Failed);
    match last_lifecycle(&h.journal(&s1).await) {
        LifecycleEvent::Failed { error, .. } => {
            assert!(error.contains("ending the run panicked"), "{error}");
        }
        other => panic!("not Failed: {other:?}"),
    }
    let next = h.runtime.start(on_session("s1", "again")).await.unwrap();
    assert_eq!(h.ended(next).await.run().status, RunStatus::Finished);
}

/// The ending of a run emitted on the session `s1`, with only a terminal
/// event.
fn ending_with_terminal(run: RunId, terminal: LifecycleEvent) -> EmittedEnding {
    EmittedEnding {
        events: vec![Arc::new(crate::journal::EmittedEvent {
            session_id: session("s1"),
            run_id: Some(run),
            id: SessionEventId::mint(),
            at: aura_events::Timestamp::now(),
            payload: SessionEventPayload::Lifecycle(terminal),
        })],
        newest_recorded_number: None,
    }
}

/// A run's record refuses a second ending, and keeps the first.
#[tokio::test]
async fn a_run_record_keeps_the_first_ending_it_is_given() {
    let record = record_on_s1().await;
    let first = ending_with_terminal(
        record.id,
        LifecycleEvent::Finished {
            usage: TokenUsage::default(),
        },
    );
    let first_id = first.events[0].id;
    let second = ending_with_terminal(
        record.id,
        LifecycleEvent::Failed {
            error: "a second ending".to_owned(),
            usage: TokenUsage::default(),
        },
    );

    assert!(record.set_emitted_ending(first).is_ok());
    let refused = record
        .set_emitted_ending(second)
        .expect_err("a second ending is refused");

    assert!(matches!(
        &refused.events[0].payload,
        SessionEventPayload::Lifecycle(LifecycleEvent::Failed { .. })
    ));
    let kept = record.emitted_ending().expect("the first ending stands");
    assert_eq!(kept.events[0].id, first_id);
}

/// A run's session is freed only once its terminal event is recorded, and
/// completing the run a second time changes nothing: the next run keeps the
/// session, and the ended run is counted once.
#[tokio::test(start_paused = true)]
async fn a_run_is_completed_once_its_ending_is_recorded_and_only_once() {
    let endings = Arc::new(Notify::new());
    let next = Arc::new(Notify::new());
    let h = super::observe::harness_gating(
        TestPreparer::new(
            &["a"],
            vec![
                Prepared::Fake(Vec::new()),
                Prepared::Fake(vec![Step::Wait(Arc::clone(&next))]),
            ],
        ),
        DEFAULT_RETENTION,
        &endings,
        run_ending,
    );
    let s1 = session("s1");

    let first = h.runtime.start(on_session("s1", "q")).await.unwrap();
    let first_record = h.runtime.shared.run(&first).expect("the run is held");
    eventually("the run has decided its ending", || {
        first_record.emitted_ending().is_some()
    })
    .await;
    tokio::time::sleep(Duration::from_millis(1)).await;
    let session_record = Arc::clone(
        h.runtime
            .shared
            .lock_sessions()
            .get(&s1)
            .expect("the runtime holds the session"),
    );
    assert_eq!(
        session_record.lock().live.as_ref().map(|live| live.id),
        Some(first),
        "the run keeps its session until its ending is recorded"
    );
    assert!(!first_record.is_released());

    endings.notify_one();
    assert_eq!(h.ended(first).await.run().status, RunStatus::Finished);
    eventually("the session is freed", || {
        session_record.lock().live.is_none()
    })
    .await;
    let terminal = Arc::clone(
        h.journal(&s1)
            .await
            .last()
            .expect("the run's ending is recorded"),
    );

    let second = h.runtime.start(on_session("s1", "again")).await.unwrap();
    eventually("the next run holds the session", || {
        session_record.lock().live.as_ref().map(|live| live.id) == Some(second)
    })
    .await;
    super::task::complete_recorded_run(
        &h.runtime.shared,
        &session_record,
        &first_record,
        &terminal,
    );

    {
        let state = session_record.lock();
        assert_eq!(state.live.as_ref().map(|live| live.id), Some(second));
        assert_eq!(state.retained, 1, "the ended run is counted once");
        assert_eq!(state.last_run, Some((first, RunStatus::Finished)));
    }
    assert_eq!(*h.runtime.shared.live_runs.borrow(), 1);

    next.notify_one();
    endings.notify_one();
    assert_eq!(h.ended(second).await.run().status, RunStatus::Finished);
}

/// A panic while a run is completed, after its ending is recorded, still
/// frees its session: the run keeps the ending it recorded, and the next
/// run on the session starts and finishes.
#[tokio::test(start_paused = true)]
async fn a_panic_while_completing_a_run_still_frees_its_session() {
    let h = harness(TestPreparer::new(
        &["a"],
        vec![Prepared::Fake(Vec::new()), Prepared::Fake(Vec::new())],
    ));
    *h.runtime.shared.next_completion_panic.lock().unwrap() =
        Some(super::CompletionPanicPoint::BeforeFree);

    let run = h.runtime.start(on_session("s1", "q")).await.unwrap();
    // The run is let go as soon as it is freed, so its ending is read from
    // the run store.
    assert_eq!(stored(&h, run).await.run().status, RunStatus::Finished);
    tokio::time::timeout(PATIENCE, h.runtime.idle())
        .await
        .expect("the session is freed");
    assert_eq!(
        *h.runtime.shared.next_completion_panic.lock().unwrap(),
        None,
        "the completion panicked"
    );

    let next = h.runtime.start(on_session("s1", "again")).await.unwrap();
    assert_eq!(h.ended(next).await.run().status, RunStatus::Finished);
}

/// A start on the session `s1` that queues behind the session's runs.
fn queued_on_s1(prompt: &str) -> StartRun {
    StartRun {
        when_busy: WhenBusy::Queue,
        ..on_session("s1", prompt)
    }
}

/// A harness with a run on `s1` held at the given gate, and a second run
/// queued behind it. Returns the two runs.
async fn harness_with_a_run_queued_behind_another(gate: &Arc<Notify>) -> (Harness, RunId, RunId) {
    let h = harness(TestPreparer::new(
        &["a"],
        vec![
            Prepared::Fake(vec![Step::Wait(Arc::clone(gate))]),
            Prepared::Fake(Vec::new()),
        ],
    ));
    let first = h.runtime.start(on_session("s1", "q")).await.unwrap();
    eventually("the first run is running", || {
        h.runtime
            .facts(&first)
            .is_some_and(|facts| facts.run().status == RunStatus::Running)
    })
    .await;
    let second = h.runtime.start(queued_on_s1("again")).await.unwrap();
    eventually("the second run is queued", || {
        h.runtime
            .facts(&second)
            .is_some_and(|facts| facts.run().status == RunStatus::Queued)
    })
    .await;
    (h, first, second)
}

/// Whether the given event ends a run, for a line of runs that panics on
/// every run's ending.
fn ends_a_run(event: &SessionEvent) -> bool {
    event.ends_run()
}

/// Whether the given event is a run's `Started`, for a line of runs that
/// panics on it.
fn starts_a_run(event: &SessionEvent) -> bool {
    kind(event) == "started"
}

/// Whether the given event is a run's `Accepted`, for a line of runs that
/// panics on it.
fn accepts_a_run(event: &SessionEvent) -> bool {
    kind(event) == "accepted"
}

/// Checks that this process no longer owns the given session because its
/// projection panicked, and that the session takes no start and no attach
/// of either kind, each refused as on a session whose ownership ended.
async fn assert_ownership_ended_by_a_projection_panic(h: &Harness, s: &SessionId) {
    assert!(
        matches!(
            h.runtime.shared.lock_closed_sessions().get(s),
            Some(super::ClosedSessionCause::ProjectionPanicked)
        ),
        "the session is not closed for a projection panic"
    );
    assert!(!h.runtime.shared.owns_session(s));
    match h.runtime.start(on_session(s.as_ref(), "later")).await {
        Err(StartError::Store(SessionStoreError::Request { .. })) => {}
        other => panic!("the start was not refused: {other:?}"),
    }
    for how in [Attach::claiming(ClaimToken::mint()), Attach::collecting()] {
        match h.runtime.attach(s, how).await {
            Err(AttachError::Store(SessionStoreError::Request { .. })) => {}
            other => panic!("the attach was not refused: {:?}", other.err()),
        }
    }
}

/// When applying a run's recorded terminal event to its session's line of
/// runs panics, every time, this process no longer owns the session: the
/// run queued behind it never starts and is let go, the runtime goes idle,
/// the terminal event is recorded once, and the session takes no later
/// start or attach.
#[tokio::test(start_paused = true)]
async fn a_projection_that_panics_on_an_ending_ends_the_sessions_ownership() {
    let gate = Arc::new(Notify::new());
    let (h, first, second) = harness_with_a_run_queued_behind_another(&gate).await;
    *h.runtime.shared.run_queue_panics_on.lock().unwrap() = Some(ends_a_run);

    gate.notify_one();

    tokio::time::timeout(PATIENCE, h.runtime.idle())
        .await
        .expect("the runtime goes idle");
    let s1 = session("s1");
    let events = h.journal(&s1).await;
    let kinds_of = |run: RunId| -> Vec<&'static str> {
        events
            .iter()
            .filter(|event| event.run_id == Some(run))
            .map(|event| kind(event))
            .collect()
    };
    assert_eq!(
        kinds_of(first)
            .iter()
            .filter(|kind| **kind == "finished")
            .count(),
        1,
        "{:?}",
        kinds_of(first)
    );
    assert!(
        !kinds_of(second).contains(&"started"),
        "the queued run started: {:?}",
        kinds_of(second)
    );
    assert!(
        h.runtime
            .shared
            .run(&second)
            .is_none_or(|record| record.is_released()),
        "the queued run is not let go"
    );
    assert_ownership_ended_by_a_projection_panic(&h, &s1).await;
}

/// A reader of the lifecycle broadcast and a reader of the broadcast of
/// every run's events, each opened before a projection panics, are each
/// told that they missed an event, so they list again.
#[tokio::test(start_paused = true)]
async fn a_projection_panic_tells_the_readers_of_the_broadcasts_they_missed_an_event() {
    let gate = Arc::new(Notify::new());
    let (h, _first, _second) = harness_with_a_run_queued_behind_another(&gate).await;
    let lifecycle = h.runtime.lifecycle_events();
    let every_run = h.runtime.events_of_every_run();
    *h.runtime.shared.run_queue_panics_on.lock().unwrap() = Some(ends_a_run);

    gate.notify_one();

    for (name, mut items) in [("lifecycle", lifecycle), ("every run", every_run)] {
        let told = tokio::time::timeout(PATIENCE, async {
            while let Some(item) = items.next().await {
                if let BroadcastItem::ReaderFellBehind { missed_events } = item {
                    return Some(missed_events);
                }
            }
            None
        })
        .await
        .unwrap_or_else(|_| panic!("the {name} reader is told in time"));
        assert_eq!(told, Some(1), "the {name} reader");
    }
}

/// When applying an event that does not end a run, a run's `Started`, to
/// its session's line of runs panics, this process no longer owns the
/// session either: the run is stopped and let go, the runtime goes idle,
/// and the session takes no later start or attach.
#[tokio::test(start_paused = true)]
async fn a_projection_that_panics_on_a_runs_started_ends_the_sessions_ownership() {
    let never = Arc::new(Notify::new());
    let h = harness(TestPreparer::new(
        &["a"],
        vec![Prepared::Fake(vec![Step::Wait(never)])],
    ));
    *h.runtime.shared.run_queue_panics_on.lock().unwrap() = Some(starts_a_run);

    let run = h.runtime.start(on_session("s1", "q")).await.unwrap();

    tokio::time::timeout(PATIENCE, h.runtime.idle())
        .await
        .expect("the runtime goes idle");
    let s1 = session("s1");
    let kinds: Vec<&str> = h
        .journal(&s1)
        .await
        .iter()
        .filter(|event| event.run_id == Some(run))
        .map(|event| kind(event))
        .collect();
    assert_eq!(
        kinds.iter().filter(|kind| **kind == "started").count(),
        1,
        "{kinds:?}"
    );
    assert_eq!(kinds.last(), Some(&"cancelled"), "{kinds:?}");
    assert_ownership_ended_by_a_projection_panic(&h, &s1).await;
}

/// When applying a run's `Accepted` to its session's line of runs panics,
/// every time, the run's facts are never given, but the journal store took
/// the `Accepted`, so the run still owes its ending: it is stopped, and its
/// `Accepted` is followed by one `Cancelled`. The runtime goes idle, and
/// this process no longer owns the session.
#[tokio::test(start_paused = true)]
async fn a_projection_that_panics_on_a_runs_accepted_still_ends_the_run() {
    let never = Arc::new(Notify::new());
    let h = harness(TestPreparer::new(
        &["a"],
        vec![Prepared::Fake(vec![Step::Wait(never)])],
    ));
    *h.runtime.shared.run_queue_panics_on.lock().unwrap() = Some(accepts_a_run);

    let run = h.runtime.start(on_session("s1", "q")).await.unwrap();

    tokio::time::timeout(PATIENCE, h.runtime.idle())
        .await
        .expect("the runtime goes idle");
    let s1 = session("s1");
    let kinds: Vec<&str> = h
        .journal(&s1)
        .await
        .iter()
        .filter(|event| event.run_id == Some(run))
        .map(|event| kind(event))
        .collect();
    assert_eq!(kinds, ["accepted", "cancelled"]);
    assert!(
        h.runtime
            .shared
            .run(&run)
            .is_none_or(|record| record.facts().is_none()),
        "the run was given facts"
    );
    assert_ownership_ended_by_a_projection_panic(&h, &s1).await;
}

/// Whether the given payload is a run's `Accepted`, for a store that holds
/// it.
fn accepted(payload: &SessionEventPayload) -> bool {
    matches!(
        payload,
        SessionEventPayload::Lifecycle(LifecycleEvent::Accepted { .. })
    )
}

/// A run whose task a drain aborts while its `Accepted` is being appended,
/// and whose `Accepted` the projection then panics on, still gets its
/// ending: the journal notes the `Accepted` on the run's record inside the
/// append, so the drain's ending of the aborted run finds it. The run's
/// `Accepted` is followed by the drain's `StopRequested` and one
/// `Cancelled`, and the drain finishes.
#[tokio::test(start_paused = true)]
async fn a_drain_that_aborts_a_run_whose_accepted_the_projection_panics_on_still_ends_it() {
    let gate = Arc::new(Notify::new());
    let never = Arc::new(Notify::new());
    let h = harness_holding_appends(
        TestPreparer::new(&["a"], vec![Prepared::Fake(vec![Step::Wait(never)])]),
        &gate,
        accepted,
    );
    *h.runtime.shared.run_queue_panics_on.lock().unwrap() = Some(accepts_a_run);
    let run = h.runtime.start(on_session("s1", "q")).await.unwrap();
    // Paused time moves only once every task waits, so the run's `Accepted`
    // is then held at the gate.
    tokio::time::sleep(Duration::from_millis(1)).await;

    let grace = Duration::from_secs(1);
    let runtime = Arc::clone(&h.runtime);
    let drain = tokio::spawn(async move { runtime.drain(grace).await });
    // Past the first grace period, the drain has aborted the run's task,
    // and its ending of the run waits for the held append.
    tokio::time::sleep(grace + grace / 2).await;
    gate.notify_one();

    tokio::time::timeout(PATIENCE, drain)
        .await
        .expect("the drain finishes")
        .expect("the drain does not panic");
    let kinds: Vec<&str> = h
        .journal(&session("s1"))
        .await
        .iter()
        .filter(|event| event.run_id == Some(run))
        .map(|event| kind(event))
        .collect();
    // The drain's stop for the shutdown is journaled once the run's
    // `Accepted` is noted, ahead of the ending.
    assert_eq!(kinds, ["accepted", "stop_requested", "cancelled"]);
}

/// A panic in a run's completion once its session is handed on keeps the
/// handoff: the run queued behind it gets its task, and the runtime goes
/// idle.
#[tokio::test(start_paused = true)]
async fn a_panic_after_the_session_is_handed_on_keeps_the_handoff() {
    let gate = Arc::new(Notify::new());
    let (h, first, second) = harness_with_a_run_queued_behind_another(&gate).await;
    *h.runtime.shared.next_completion_panic.lock().unwrap() =
        Some(super::CompletionPanicPoint::AfterFree);

    gate.notify_one();

    // The first run is let go as soon as it is freed, so its ending is read
    // from the run store.
    assert_eq!(stored(&h, first).await.run().status, RunStatus::Finished);
    assert_eq!(
        *h.runtime.shared.next_completion_panic.lock().unwrap(),
        None,
        "the completion panicked"
    );
    assert_eq!(h.ended(second).await.run().status, RunStatus::Finished);
    tokio::time::timeout(PATIENCE, h.runtime.idle())
        .await
        .expect("the runtime goes idle");
}

/// A panic in a run's completion while it hands the session to the run
/// queued behind it keeps the handoff: the queued run gets its task, and
/// the runtime goes idle.
#[tokio::test(start_paused = true)]
async fn a_panic_while_the_session_is_handed_on_keeps_the_queued_run() {
    let gate = Arc::new(Notify::new());
    let (h, first, second) = harness_with_a_run_queued_behind_another(&gate).await;
    *h.runtime.shared.next_completion_panic.lock().unwrap() =
        Some(super::CompletionPanicPoint::InHandoff);

    gate.notify_one();

    assert_eq!(stored(&h, first).await.run().status, RunStatus::Finished);
    assert_eq!(
        *h.runtime.shared.next_completion_panic.lock().unwrap(),
        None,
        "the completion panicked"
    );
    assert_eq!(h.ended(second).await.run().status, RunStatus::Finished);
    tokio::time::timeout(PATIENCE, h.runtime.idle())
        .await
        .expect("the runtime goes idle");
}
