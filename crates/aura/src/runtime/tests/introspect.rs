//! Introspection tests: reading and listing sessions and runs, and stopping
//! a run, as a caller outside the runtime does.

use futures::StreamExt;

use super::*;
use crate::conversation::{Lane, LaneNumber};
use crate::journal::{Cursor, JournalItem, JournalSubscription, LIVE_CAPACITY};

fn session(name: &str) -> SessionId {
    SessionId::new(name).unwrap()
}

fn on_chat(chat: &str, prompt: &str) -> StartRun {
    StartRun {
        target: RunTarget::Conversation {
            chat: session(chat),
        },
        ..StartRun::new(prompt)
    }
}

fn seq(n: u64) -> SequenceNumber {
    SequenceNumber::try_from(n).unwrap()
}

fn parked_on(decision: DecisionId) -> AgentEventPayload {
    AgentEventPayload::RunParked {
        run_id: "ignored".to_owned(),
        decision_ids: vec![decision.to_string()],
        expires_at: "2026-10-21T00:00:00Z".to_owned(),
        iteration: 1,
    }
}

/// Everything a session's snapshot shows, read through its accessors, so a
/// test compares all of it at once.
#[derive(Clone, Debug, PartialEq)]
struct Shown {
    id: SessionId,
    run_session: RunSession,
    agent: String,
    state: AgentState,
    current_run: Option<RunId>,
    last_ended_run: Option<RunId>,
    latest_event: Option<SequenceNumber>,
    observers: ObserverCounts,
}

impl Shown {
    fn of(snapshot: &SessionSnapshot) -> Self {
        Self {
            id: snapshot.id(),
            run_session: snapshot.run_session().clone(),
            agent: snapshot.agent().to_owned(),
            state: snapshot.state().clone(),
            current_run: snapshot.current_run(),
            last_ended_run: snapshot.last_ended_run(),
            latest_event: snapshot.latest_event().map(|event| event.seq),
            observers: snapshot.observers(),
        }
    }

    /// What the given plain session shows when its newest run is by the
    /// agent `a` and it has no observers.
    fn plain(
        id: &SessionId,
        state: AgentState,
        current_run: Option<RunId>,
        last_ended_run: Option<RunId>,
        latest_event: Option<SequenceNumber>,
    ) -> Self {
        Self {
            id: id.clone(),
            run_session: RunSession::Plain(id.clone()),
            agent: "a".to_owned(),
            state,
            current_run,
            last_ended_run,
            latest_event,
            observers: ObserverCounts::default(),
        }
    }
}

async fn read_session(h: &Harness, id: &SessionId) -> Option<Shown> {
    h.runtime.session(id).await.unwrap().as_ref().map(Shown::of)
}

/// The sessions on the page the given query asks for, and the page's `next`.
async fn listed_sessions(h: &Harness, query: SessionQuery) -> (Vec<Shown>, Option<SessionId>) {
    let page = h.runtime.sessions(&query).await.unwrap();
    (
        page.sessions().iter().map(Shown::of).collect(),
        page.next().cloned(),
    )
}

/// The ids of the sessions on the page the given query asks for, and the
/// page's `next`.
async fn listed_session_ids(
    h: &Harness,
    query: SessionQuery,
) -> (Vec<SessionId>, Option<SessionId>) {
    let page = h.runtime.sessions(&query).await.unwrap();
    (
        page.sessions().iter().map(SessionSnapshot::id).collect(),
        page.next().cloned(),
    )
}

/// The runs on the page the given query asks for, each as its facts and its
/// session's observers, and the page's `next`.
async fn listed_runs(
    h: &Harness,
    query: RunQuery,
) -> (Vec<(RunFacts, ObserverCounts)>, Option<RunId>) {
    let page = h.runtime.runs(&query).await.unwrap();
    (
        page.runs()
            .iter()
            .map(|run| (run.facts().clone(), run.observers()))
            .collect(),
        page.next(),
    )
}

/// The ids of the runs on the page the given query asks for, and the page's
/// `next`.
async fn listed_run_ids(h: &Harness, query: RunQuery) -> (Vec<RunId>, Option<RunId>) {
    let page = h.runtime.runs(&query).await.unwrap();
    (
        page.runs()
            .iter()
            .map(|run| run.facts().run().run_id)
            .collect(),
        page.next(),
    )
}

fn in_state(kind: AgentStateKind) -> SessionQuery {
    SessionQuery {
        state: Some(kind),
        ..SessionQuery::default()
    }
}

/// The newest sequence number the journal store holds for the given session.
async fn latest(h: &Harness, id: &SessionId) -> Option<SequenceNumber> {
    h.journals.latest(id).await.unwrap()
}

async fn until_running(h: &Harness, run: RunId) {
    eventually("the run is running", || {
        h.runtime
            .facts(&run)
            .is_some_and(|facts| facts.run().status == RunStatus::Running)
    })
    .await;
}

/// Waits until the run store holds the given run with facts that pass the
/// given check.
async fn until_stored(h: &Harness, run: RunId, check: impl Fn(&RunFacts) -> bool) {
    tokio::time::timeout(PATIENCE, async {
        loop {
            if h.runs
                .get(&run)
                .await
                .unwrap()
                .is_some_and(|facts| check(&facts))
            {
                return;
            }
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
    })
    .await
    .expect("the run store has the run's facts in time");
}

/// Waits until the run store holds the given run as stopping, which it does
/// once the run's `StopRequested` is journaled.
async fn until_stopping(h: &Harness, run: RunId) {
    until_stored(h, run, |facts| facts.run().status == RunStatus::Stopping).await;
}

/// A session is listed for as long as the run store keeps one of its runs.
/// Once the runtime has let the session go, it shows no observers, and its
/// newest event number comes from the journal store. Here that number is
/// past the run's own newest event, because an observer attached and
/// detached after the run.
#[tokio::test(start_paused = true)]
async fn a_session_whose_run_ended_past_retention_is_still_listed() {
    let retention = Duration::from_secs(60);
    let h = harness_retaining(
        TestPreparer::new(&["a"], vec![Prepared::Fake(Vec::new())]),
        retention,
    );
    let s1 = session("s1");
    let run = h.runtime.start(on_session("s1", "q")).await.unwrap();
    let facts = h.ended(run).await;
    stored(&h, run).await;
    h.runtime
        .attach(&s1, Attach::collecting())
        .await
        .unwrap()
        .detach()
        .await;
    let newest = latest(&h, &s1).await;
    assert_eq!(
        newest.map(SequenceNumber::get),
        Some(facts.run().latest_event.seq.get() + 2),
        "the attach and detach come after the run's ending"
    );

    tokio::time::sleep(retention + Duration::from_secs(1)).await;
    eventually("the runtime lets the session go", || {
        h.runtime.session_state(&s1).is_none()
    })
    .await;

    let expected = Shown::plain(&s1, AgentState::Done, None, Some(run), newest);
    assert_eq!(read_session(&h, &s1).await, Some(expected.clone()));
    assert_eq!(
        listed_sessions(&h, SessionQuery::default()).await,
        (vec![expected], None)
    );
}

/// Whether the given session's stream has the given event as an event of
/// the given run.
async fn is_event_of_run(h: &Harness, id: &SessionId, event: SessionEventRef, run: RunId) -> bool {
    matches!(
        h.runtime.event_in_journal_store(id, event).await.unwrap(),
        Some(found) if found.run_id == Some(run)
    )
}

/// An event on a session's stream is found in the journal store at its
/// number and matched by its id. That works while the runtime holds the
/// session and after the runtime lets it go, with no row for the session in
/// the run store. Nothing is found for another session's event, even when
/// this session has an event at that number, or for a session the journal
/// store does not know.
#[tokio::test(start_paused = true)]
async fn an_event_of_a_session_needs_no_row_in_the_run_store() {
    let retention = Duration::from_secs(60);
    let runs = Arc::new(InMemoryRunStore::with_bounds(1));
    let h = harness_over(
        TestPreparer::new(
            &["a"],
            vec![Prepared::Fake(Vec::new()), Prepared::Fake(Vec::new())],
        ),
        retention,
        Arc::clone(&runs) as Arc<dyn RunStore>,
        runs,
    );
    let s1 = session("s1");
    let run = h.runtime.start(on_session("s1", "q")).await.unwrap();
    let last = h.ended(run).await.run().latest_event;
    let other = h.runtime.start(on_session("s2", "q")).await.unwrap();
    let last_of_other = h.ended(other).await.run().latest_event;
    assert!(
        h.runs.get(&run).await.unwrap().is_none(),
        "the run store dropped the session's row"
    );

    assert!(
        is_event_of_run(&h, &s1, last, run).await,
        "while the runtime holds the session"
    );
    tokio::time::sleep(retention + Duration::from_secs(1)).await;
    eventually("the runtime lets the session go", || {
        h.runtime.session_state(&s1).is_none()
    })
    .await;
    assert!(
        is_event_of_run(&h, &s1, last, run).await,
        "after the runtime lets the session go"
    );
    assert!(
        h.runtime
            .event_in_journal_store(&s1, last_of_other)
            .await
            .unwrap()
            .is_none()
    );
    assert!(
        h.runtime
            .event_in_journal_store(&session("s3"), last)
            .await
            .unwrap()
            .is_none()
    );
}

/// Reads a run's events to their end and returns each event's number.
/// Fails the test on an item that is not an event, or on a read that does
/// not end in time.
async fn read_event_numbers(read: JournalSubscription) -> Vec<u64> {
    let items = tokio::time::timeout(PATIENCE, read.collect::<Vec<_>>())
        .await
        .expect("the read ends in time");
    items
        .iter()
        .map(|item| match item {
            JournalItem::Recorded(event) => event.seq.get(),
            other => panic!("not an event: {other:?}"),
        })
        .collect()
}

/// A run that has ended is read from the journal store alone, from its
/// `Accepted` through its ending, while the runtime holds its session and
/// once the runtime has let the session go. The read stops before the
/// session's next run, and it opens no session.
#[tokio::test(start_paused = true)]
async fn an_ended_run_is_read_from_the_journal_store_through_its_ending() {
    let retention = Duration::from_secs(60);
    let h = harness_retaining(
        TestPreparer::new(
            &["a"],
            vec![Prepared::Fake(Vec::new()), Prepared::Fake(Vec::new())],
        ),
        retention,
    );
    let s1 = session("s1");
    let first = h.runtime.start(on_session("s1", "q")).await.unwrap();
    let facts = h.ended(first).await;
    let second = h.runtime.start(on_session("s1", "q")).await.unwrap();
    h.ended(second).await;
    let expected: Vec<u64> =
        (facts.run().first_event.seq.get()..=facts.run().latest_event.seq.get()).collect();
    let read_first_run = || async {
        let snapshot = h
            .runtime
            .run(&first)
            .await
            .unwrap()
            .expect("the run is known");
        let range = snapshot
            .events_after(None)
            .expect("the run has events to read");
        read_event_numbers(h.runtime.run_events(&snapshot, range)).await
    };

    assert_eq!(
        read_first_run().await,
        expected,
        "while the runtime holds the session"
    );
    tokio::time::sleep(retention + Duration::from_secs(1)).await;
    eventually("the runtime lets the session go", || {
        h.runtime.session_state(&s1).is_none()
    })
    .await;
    assert_eq!(
        read_first_run().await,
        expected,
        "once the runtime has let the session go"
    );
    assert_eq!(
        h.runtime.session_state(&s1),
        None,
        "the read opened no session"
    );
}

/// A reader of a live run reads nothing while the run writes more events
/// than a live reader's buffer holds and then ends. It also reads nothing
/// while the runtime lets the session go after the run's retention window.
/// The read does not keep the session held, so the session is let go with
/// its run. The read still reaches the run's ending. The events the buffer
/// dropped come from the journal store, and the rest come from the buffer,
/// which outlives the session's journal.
#[tokio::test]
async fn a_reader_far_behind_a_live_run_reads_to_its_ending_after_the_session_is_let_go() {
    let gate = Arc::new(Notify::new());
    let mut steps = vec![Step::Wait(Arc::clone(&gate))];
    steps.extend((0..LIVE_CAPACITY + 64).map(|n| {
        Step::Emit(Box::new(AgentEventPayload::TextDelta {
            content: format!("w{n}"),
        }))
    }));
    let h = harness_retaining(
        TestPreparer::new(&["a"], vec![Prepared::Fake(steps)]),
        Duration::from_millis(10),
    );
    let s1 = session("s1");
    let run = h.runtime.start(on_session("s1", "q")).await.unwrap();
    until_running(&h, run).await;
    let snapshot = h
        .runtime
        .run(&run)
        .await
        .unwrap()
        .expect("the runtime holds the run");
    let range = snapshot
        .events_after(None)
        .expect("the run has events to read");
    assert_eq!(range.to, None, "the run has not ended");
    let read = h.runtime.run_events(&snapshot, range);

    gate.notify_one();
    let facts = h.ended(run).await;
    eventually("the runtime lets the session go", || {
        h.runtime.session_state(&s1).is_none()
    })
    .await;

    let first = facts.run().first_event.seq.get();
    let last = facts.run().latest_event.seq.get();
    assert!(
        last - first > LIVE_CAPACITY as u64,
        "the run wrote more than a live reader's buffer holds"
    );
    assert_eq!(
        read_event_numbers(read).await,
        (first..=last).collect::<Vec<_>>()
    );
}

/// A reader of a live run falls so far behind that, by the time it reads
/// on, the session's next run has written more events than a live reader's
/// buffer and the journal store hold. The run's ending is gone from both,
/// so the reader gets a gap past it, and the read ends after that gap. An
/// observer keeps the session held, so nothing else would end the read.
#[tokio::test]
async fn a_live_run_read_that_loses_the_run_s_ending_in_a_gap_ends_after_the_gap() {
    let gate = Arc::new(Notify::new());
    let next_run_steps = (0..LIVE_CAPACITY + 64)
        .map(|n| {
            Step::Emit(Box::new(AgentEventPayload::TextDelta {
                content: format!("w{n}"),
            }))
        })
        .collect();
    let runs = Arc::new(InMemoryRunStore::new());
    let journals = Arc::new(InMemoryJournalStore::with_bounds(16, 8));
    let h = harness_with(
        TestPreparer::new(
            &["a"],
            vec![
                Prepared::Fake(vec![Step::Wait(Arc::clone(&gate))]),
                Prepared::Fake(next_run_steps),
            ],
        ),
        DEFAULT_RETENTION,
        Arc::clone(&runs) as Arc<dyn RunStore>,
        runs,
        Arc::clone(&journals) as Arc<dyn JournalStore>,
        journals,
    );
    let s1 = session("s1");
    let _keeping_the_session = h.runtime.attach(&s1, Attach::collecting()).await.unwrap();
    let run = h.runtime.start(on_session("s1", "q")).await.unwrap();
    until_running(&h, run).await;
    let snapshot = h
        .runtime
        .run(&run)
        .await
        .unwrap()
        .expect("the runtime holds the run");
    let range = snapshot
        .events_after(None)
        .expect("the run has events to read");
    assert_eq!(range.to, None, "the run has not ended");
    let read = h.runtime.run_events(&snapshot, range);

    gate.notify_one();
    let facts = h.ended(run).await;
    let next = h.runtime.start(on_session("s1", "q")).await.unwrap();
    h.ended(next).await;

    let items = tokio::time::timeout(PATIENCE, read.collect::<Vec<_>>())
        .await
        .expect("the read ends in time");
    let last = facts.run().latest_event.seq;
    assert!(
        matches!(items.last(), Some(JournalItem::Gap { resumed_at }) if *resumed_at > last),
        "{items:?}"
    );
    assert!(
        !items
            .iter()
            .any(|item| matches!(item, JournalItem::Recorded(event) if event.run_id == Some(next))),
        "{items:?}"
    );
}

/// An observer that attaches after a run's stream has ended, while the
/// journal refuses the run's ending and it is tried again, writes its
/// attach with no run id, among the run's events. A read of the run's
/// events leaves it out.
#[tokio::test(start_paused = true)]
async fn a_read_of_a_run_s_events_leaves_out_events_with_no_run_id() {
    let (h, refusing) = harness_refusing(
        TestPreparer::new(&["a"], vec![Prepared::Fake(Vec::new())]),
        run_ending,
        Refusal::Recoverable,
    );
    let s1 = session("s1");
    refusing.arm_for_good();
    let run = h.runtime.start(on_session("s1", "q")).await.unwrap();
    eventually("the journal has refused the run's ending", || {
        refusing.refusals_made() >= 1
    })
    .await;
    let _late_observer = h.runtime.attach(&s1, Attach::collecting()).await.unwrap();
    refusing.arm(0);
    let facts = h.ended(run).await;

    let journal = h.journal(&s1).await;
    let (first, last) = (facts.run().first_event.seq, facts.run().latest_event.seq);
    assert!(
        journal
            .iter()
            .any(|event| event.run_id.is_none() && event.seq > first && event.seq < last),
        "the late attach has no run id and is among the run's events: {journal:?}"
    );
    let snapshot = h
        .runtime
        .run(&run)
        .await
        .unwrap()
        .expect("the runtime holds the run");
    let range = snapshot
        .events_after(None)
        .expect("the run has events to read");
    let expected: Vec<u64> = journal
        .iter()
        .filter(|event| event.run_id == Some(run))
        .map(|event| event.seq.get())
        .collect();
    assert_eq!(
        read_event_numbers(h.runtime.run_events(&snapshot, range)).await,
        expected
    );
}

/// A read of a live run's events ends once the run settles with its ending
/// given up and the reader has been given the run's events, even while
/// another run's events keep coming: one is recorded before each read of
/// the reader, so its next item is always ready when it looks.
#[tokio::test(start_paused = true)]
async fn a_live_run_read_ends_at_an_ending_given_up_while_other_events_keep_coming() {
    let go = Arc::new(Notify::new());
    let (h, refusing) = harness_refusing(
        TestPreparer::new(
            &["a"],
            vec![Prepared::Fake(vec![Step::Wait(Arc::clone(&go))])],
        ),
        run_ending,
        Refusal::FailedRequest,
    );
    let s1 = session("s1");
    let run = h.runtime.start(on_session("s1", "q")).await.unwrap();
    until_running(&h, run).await;
    let snapshot = h
        .runtime
        .run(&run)
        .await
        .unwrap()
        .expect("the runtime holds the run");
    let range = snapshot
        .events_after(None)
        .expect("the run has events to read");
    assert_eq!(range.to, None, "the run has not ended");
    let mut read = h.runtime.run_events(&snapshot, range);
    let journal = Arc::clone(
        &h.runtime
            .shared
            .lock_sessions()
            .get(&s1)
            .expect("the runtime holds the session")
            .journal,
    );

    refusing.arm(1);
    go.notify_one();
    let facts = h
        .settled(run)
        .await
        .expect("the run was accepted, so it has facts");
    assert!(
        !facts.run().status.is_terminal(),
        "the run's ending was given up"
    );

    let next_run = RunId::mint();
    let mut ended = false;
    for n in 0..40 {
        journal
            .append(
                Some(next_run),
                SessionEventPayload::Agent(AgentEvent::single_agent(
                    AgentEventPayload::TextDelta {
                        content: format!("next run {n}"),
                    },
                )),
            )
            .await
            .expect("the store takes the next run's event");
        let item = tokio::time::timeout(PATIENCE, read.next())
            .await
            .expect("the read gives an item in time");
        if item.is_none() {
            ended = true;
            break;
        }
    }
    assert!(
        ended,
        "the read ends while the next run's events keep coming"
    );
}

/// Waits until the run store no longer holds the given run.
async fn until_dropped(h: &Harness, run: RunId) {
    tokio::time::timeout(PATIENCE, async {
        while h.runs.get(&run).await.unwrap().is_some() {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("the run store lets the run go in time");
}

/// Past its bound the run store keeps a run the runtime is stopping, since
/// the run has not ended. The store's row shows the run as stopping once
/// its `StopRequested` is journaled. The session can still be read, and is
/// listed, as stopping. The stopped run's agent stalls and never notices
/// the stop, so the run stays stopping for the stop grace.
#[tokio::test]
async fn a_stopping_session_past_the_run_stores_bound_still_reads() {
    let runs = Arc::new(InMemoryRunStore::with_bounds(1));
    let h = harness_over(
        TestPreparer::new(
            &["a"],
            vec![
                Prepared::Fake(vec![Step::Stall]),
                Prepared::Fake(Vec::new()),
                Prepared::Fake(Vec::new()),
            ],
        ),
        DEFAULT_RETENTION,
        Arc::clone(&runs) as Arc<dyn RunStore>,
        runs,
    );
    let s1 = session("s1");
    let run = h.runtime.start(on_session("s1", "q")).await.unwrap();
    until_running(&h, run).await;
    let outcome = h
        .runtime
        .stop(&run, CancelCause::External, None)
        .await
        .unwrap();
    assert!(matches!(outcome, StopOutcome::Stopping(_)), "{outcome:?}");
    let mut ended_runs = Vec::new();
    for name in ["s2", "s3"] {
        let ended_run = h.runtime.start(on_session(name, "q")).await.unwrap();
        stored(&h, ended_run).await;
        ended_runs.push(ended_run);
    }
    until_dropped(&h, ended_runs[0]).await;
    until_stored(&h, run, |facts| facts.run().status == RunStatus::Stopping).await;

    let snapshot = h
        .runtime
        .session(&s1)
        .await
        .unwrap()
        .expect("the runtime holds the session");
    assert_eq!(snapshot.state().kind(), AgentStateKind::Stopping);
    let (listed, _) = listed_sessions(&h, in_state(AgentStateKind::Stopping)).await;
    assert_eq!(
        listed
            .iter()
            .map(|shown| shown.id.clone())
            .collect::<Vec<_>>(),
        [s1]
    );
}

/// An ended run that the runtime keeps for its retention window, but whose
/// row the run store dropped for a newer run, is not listed. Its session is
/// neither read nor listed, since only the run store says which runs a
/// session has. The run itself can still be read, from its record.
#[tokio::test]
async fn a_run_the_run_store_let_go_is_not_listed_while_the_runtime_keeps_it() {
    let runs = Arc::new(InMemoryRunStore::with_bounds(1));
    let h = harness_over(
        TestPreparer::new(
            &["a"],
            vec![Prepared::Fake(Vec::new()), Prepared::Fake(Vec::new())],
        ),
        DEFAULT_RETENTION,
        Arc::clone(&runs) as Arc<dyn RunStore>,
        runs,
    );
    let run = h.runtime.start(on_session("s1", "q")).await.unwrap();
    h.ended(run).await;
    let other = h.runtime.start(on_session("s2", "q")).await.unwrap();
    h.ended(other).await;
    until_dropped(&h, run).await;

    assert_eq!(read_session(&h, &session("s1")).await, None);
    assert_eq!(
        listed_run_ids(&h, RunQuery::default()).await,
        (vec![other], None)
    );
    assert_eq!(
        listed_session_ids(&h, SessionQuery::default()).await,
        (vec![session("s2")], None)
    );
    assert!(
        h.runtime.run(&run).await.unwrap().is_some(),
        "the runtime keeps the run"
    );
}

/// Past its bound the run store keeps a live run, however long ago it
/// started, and drops the run that ended earliest, `s2`'s. The live run is
/// listed, and so is its session, under a query for any state and one for
/// running. `s2`'s run and `s2` are not listed. The live run stalls.
#[tokio::test]
async fn a_live_run_past_the_run_stores_bound_is_still_listed() {
    let runs = Arc::new(InMemoryRunStore::with_bounds(1));
    let h = harness_over(
        TestPreparer::new(
            &["a"],
            vec![
                Prepared::Fake(vec![Step::Stall]),
                Prepared::Fake(Vec::new()),
                Prepared::Fake(Vec::new()),
            ],
        ),
        DEFAULT_RETENTION,
        Arc::clone(&runs) as Arc<dyn RunStore>,
        runs,
    );
    let live = h.runtime.start(on_session("s1", "q")).await.unwrap();
    until_running(&h, live).await;
    let mut ended_runs = Vec::new();
    for name in ["s2", "s3"] {
        let ended_run = h.runtime.start(on_session(name, "q")).await.unwrap();
        stored(&h, ended_run).await;
        ended_runs.push(ended_run);
    }
    until_dropped(&h, ended_runs[0]).await;
    assert!(h.runs.get(&live).await.unwrap().is_some());

    assert_eq!(
        listed_run_ids(&h, RunQuery::default()).await,
        (vec![live, ended_runs[1]], None)
    );
    assert_eq!(
        listed_session_ids(&h, SessionQuery::default()).await,
        (vec![session("s1"), session("s3")], None)
    );
    assert_eq!(
        listed_session_ids(&h, in_state(AgentStateKind::Running)).await,
        (vec![session("s1")], None)
    );
}

/// The run store's row for the given session.
async fn session_row(h: &Harness, id: &SessionId) -> SessionRuns {
    let filter = SessionFilter {
        session: Some(id.clone()),
        limit: 1,
        ..SessionFilter::default()
    };
    h.runs
        .newest_per_session(&filter)
        .await
        .unwrap()
        .pop()
        .expect("the run store has a run of the session")
}

/// A snapshot shows the runs of the row it is built from, whatever ran on
/// the session after the row was read. One row is read while the session's
/// first run is running, and another once that run has ended. The session's
/// next run then starts and ends. A snapshot built from either row shows
/// the first run as the newest, with the status in that row. It shows the
/// row's previous ended run, which is none, and never shows the later run.
#[tokio::test]
async fn a_session_snapshot_shows_the_runs_of_the_row_it_is_built_from() {
    let gate = Arc::new(Notify::new());
    let h = harness(TestPreparer::new(
        &["a"],
        vec![
            Prepared::Fake(vec![Step::Wait(Arc::clone(&gate))]),
            Prepared::Fake(Vec::new()),
        ],
    ));
    let s1 = session("s1");
    let first_run = h.runtime.start(on_session("s1", "q")).await.unwrap();
    until_running(&h, first_run).await;
    until_stored(&h, first_run, |facts| {
        facts.run().status == RunStatus::Running
    })
    .await;
    let row_while_running = session_row(&h, &s1).await;
    gate.notify_one();
    h.ended(first_run).await;
    let row_once_ended = session_row(&h, &s1).await;
    let later_run = h.runtime.start(on_session("s1", "q")).await.unwrap();
    stored(&h, later_run).await;

    let newest_event = h
        .journal(&s1)
        .await
        .last()
        .map(|event| SessionEventRef::from(event.as_ref()));
    for row in [row_while_running, row_once_ended] {
        let snapshot = h.runtime.session_snapshot(row.clone()).await.unwrap();
        let (newest_run, previous_ended) = row.into_parts();
        assert_eq!(newest_run.run().run_id, first_run);
        assert_eq!(previous_ended, None);
        assert_eq!(
            snapshot,
            SessionSnapshot::of(
                newest_run,
                previous_ended,
                newest_event,
                ObserverCounts::default()
            )
        );
    }
}

/// Past its bound the run store drops ended runs in the order they ended,
/// so the runs it keeps of a session are the session's newest. Here it
/// keeps one ended run. `s1`'s first run ends, `s1`'s second run is
/// running, and then `s2`'s run ends, which drops `s1`'s first run. `s1` is
/// read, and listed, by its newest run. It shows no ended run before that
/// one, since the store has none.
#[tokio::test]
async fn a_session_whose_runs_pass_the_run_stores_bound_is_listed_by_its_newest_run() {
    let runs = Arc::new(InMemoryRunStore::with_bounds(1));
    let h = harness_over(
        TestPreparer::new(
            &["a"],
            vec![
                Prepared::Fake(Vec::new()),
                Prepared::Fake(vec![Step::Stall]),
                Prepared::Fake(Vec::new()),
            ],
        ),
        DEFAULT_RETENTION,
        Arc::clone(&runs) as Arc<dyn RunStore>,
        runs,
    );
    let s1 = session("s1");
    let first_run = h.runtime.start(on_session("s1", "q")).await.unwrap();
    h.ended(first_run).await;
    let newest_run = h.runtime.start(on_session("s1", "q")).await.unwrap();
    until_running(&h, newest_run).await;
    until_stored(&h, newest_run, |facts| {
        facts.run().status == RunStatus::Running
    })
    .await;
    let s2_run = h.runtime.start(on_session("s2", "q")).await.unwrap();
    stored(&h, s2_run).await;
    until_dropped(&h, first_run).await;

    let expected = Shown::plain(
        &s1,
        AgentState::Running,
        Some(newest_run),
        None,
        latest(&h, &s1).await,
    );
    assert_eq!(read_session(&h, &s1).await, Some(expected.clone()));
    assert_eq!(
        listed_sessions(&h, in_state(AgentStateKind::Running)).await,
        (vec![expected], None)
    );
}

/// A run store with a gate on a session read.
struct RunStorePausingAfterSessionRead {
    inner: Arc<InMemoryRunStore>,
    /// Whether the next session read pauses.
    next_read_pauses: AtomicBool,
    /// Signals that a paused read has its rows.
    rows_read: Notify,
    gate: Notify,
}

#[async_trait]
impl RunStore for RunStorePausingAfterSessionRead {
    async fn put(&self, facts: &RunFacts) -> Result<(), SessionStoreError> {
        self.inner.put(facts).await
    }

    async fn get(&self, run: &RunId) -> Result<Option<RunFacts>, SessionStoreError> {
        self.inner.get(run).await
    }

    async fn list(&self, filter: &RunFilter) -> Result<Vec<RunFacts>, SessionStoreError> {
        self.inner.list(filter).await
    }

    async fn run_with_idempotency_key(
        &self,
        key: &aura_events::idempotency::IdempotencyKey,
    ) -> Result<Option<RunFacts>, SessionStoreError> {
        self.inner.run_with_idempotency_key(key).await
    }

    /// Reads the rows. A read that is to pause then signals that it has
    /// them, and returns them once the gate opens.
    async fn newest_per_session(
        &self,
        filter: &SessionFilter,
    ) -> Result<Vec<SessionRuns>, SessionStoreError> {
        let rows = self.inner.newest_per_session(filter).await?;
        if self.next_read_pauses.swap(false, Ordering::SeqCst) {
            self.rows_read.notify_one();
            self.gate.notified().await;
        }
        Ok(rows)
    }
}

/// A page holds the sessions the run store's read returned, as that read
/// returned them. Nothing that happens on the runtime after that read adds
/// a session to the page, takes one off it, or changes its state. Between
/// the read and the snapshots, `s1`'s run ends and a newer run of `s1`
/// starts and ends, a run on `s0` starts, and `s2`'s run is stopped. The
/// page of running sessions has `s1` with the run the read returned, `s2`
/// as running, and `s3`. It does not have `s0`, which the read did not
/// return.
#[tokio::test]
async fn a_sessions_page_holds_the_sessions_the_run_stores_read_returned() {
    let runs = Arc::new(InMemoryRunStore::new());
    let store = Arc::new(RunStorePausingAfterSessionRead {
        inner: Arc::clone(&runs),
        next_read_pauses: AtomicBool::new(false),
        rows_read: Notify::new(),
        gate: Notify::new(),
    });
    let s1_run_gate = Arc::new(Notify::new());
    let h = harness_over(
        TestPreparer::new(
            &["a"],
            vec![
                Prepared::Fake(vec![Step::Wait(Arc::clone(&s1_run_gate))]),
                Prepared::Fake(vec![Step::Stall]),
                Prepared::Fake(vec![Step::Stall]),
                Prepared::Fake(Vec::new()),
                Prepared::Fake(vec![Step::Stall]),
            ],
        ),
        DEFAULT_RETENTION,
        Arc::clone(&store) as Arc<dyn RunStore>,
        runs,
    );
    let mut runs_before_read = Vec::new();
    for name in ["s1", "s2", "s3"] {
        let run = h.runtime.start(on_session(name, "q")).await.unwrap();
        until_running(&h, run).await;
        until_stored(&h, run, |facts| facts.run().status == RunStatus::Running).await;
        runs_before_read.push(run);
    }
    let [s1_run, s2_run, s3_run] = runs_before_read[..] else {
        panic!("three runs started");
    };

    store.next_read_pauses.store(true, Ordering::SeqCst);
    let page = tokio::spawn({
        let runtime = Arc::clone(&h.runtime);
        async move { runtime.sessions(&in_state(AgentStateKind::Running)).await }
    });
    tokio::time::timeout(PATIENCE, store.rows_read.notified())
        .await
        .expect("the page reads the run store in time");

    s1_run_gate.notify_one();
    h.ended(s1_run).await;
    let s1_newer_run = h.runtime.start(on_session("s1", "q")).await.unwrap();
    stored(&h, s1_newer_run).await;
    let s0_run = h.runtime.start(on_session("s0", "q")).await.unwrap();
    until_running(&h, s0_run).await;
    until_stored(&h, s0_run, |facts| facts.run().status == RunStatus::Running).await;
    assert!(h.runtime.cancel(&s2_run, CancelCause::External, None));
    until_stopping(&h, s2_run).await;
    store.gate.notify_one();

    let page = page.await.unwrap().unwrap();
    assert_eq!(
        page.sessions()
            .iter()
            .map(|snapshot| (
                snapshot.id(),
                snapshot.state().clone(),
                snapshot.current_run()
            ))
            .collect::<Vec<_>>(),
        [
            (session("s1"), AgentState::Running, Some(s1_run)),
            (session("s2"), AgentState::Running, Some(s2_run)),
            (session("s3"), AgentState::Running, Some(s3_run)),
        ]
    );
    assert_eq!(page.next(), None);
}

/// A run store that counts its `newest_per_session` reads.
struct CountingRunStore {
    inner: Arc<InMemoryRunStore>,
    session_reads: std::sync::atomic::AtomicUsize,
}

#[async_trait]
impl RunStore for CountingRunStore {
    async fn put(&self, facts: &RunFacts) -> Result<(), SessionStoreError> {
        self.inner.put(facts).await
    }

    async fn get(&self, run: &RunId) -> Result<Option<RunFacts>, SessionStoreError> {
        self.inner.get(run).await
    }

    async fn list(&self, filter: &RunFilter) -> Result<Vec<RunFacts>, SessionStoreError> {
        self.inner.list(filter).await
    }

    async fn run_with_idempotency_key(
        &self,
        key: &aura_events::idempotency::IdempotencyKey,
    ) -> Result<Option<RunFacts>, SessionStoreError> {
        self.inner.run_with_idempotency_key(key).await
    }

    async fn newest_per_session(
        &self,
        filter: &SessionFilter,
    ) -> Result<Vec<SessionRuns>, SessionStoreError> {
        self.session_reads.fetch_add(1, Ordering::SeqCst);
        self.inner.newest_per_session(filter).await
    }
}

/// Listing a page of sessions is one read of the run store, and so is
/// reading one session. The store keeps one ended run. Three sessions' runs
/// have ended, and the runtime keeps those sessions for its retention
/// window, but the store has only `s3`'s run. The page holds `s3` alone,
/// reading `s1` returns `None`, and nothing reads the store again for the
/// sessions it dropped.
#[tokio::test]
async fn a_sessions_page_and_a_session_are_each_one_read_of_the_run_store() {
    let runs = Arc::new(InMemoryRunStore::with_bounds(1));
    let store = Arc::new(CountingRunStore {
        inner: Arc::clone(&runs),
        session_reads: std::sync::atomic::AtomicUsize::new(0),
    });
    let h = harness_over(
        TestPreparer::new(
            &["a"],
            vec![
                Prepared::Fake(Vec::new()),
                Prepared::Fake(Vec::new()),
                Prepared::Fake(Vec::new()),
            ],
        ),
        DEFAULT_RETENTION,
        Arc::clone(&store) as Arc<dyn RunStore>,
        runs,
    );
    let mut ended_runs = Vec::new();
    for name in ["s1", "s2", "s3"] {
        let run = h.runtime.start(on_session(name, "q")).await.unwrap();
        stored(&h, run).await;
        ended_runs.push(run);
    }
    until_dropped(&h, ended_runs[0]).await;
    until_dropped(&h, ended_runs[1]).await;

    let before = store.session_reads.load(Ordering::SeqCst);
    let page = SessionQuery {
        limit: PageLimit::from(2),
        ..SessionQuery::default()
    };
    assert_eq!(
        listed_session_ids(&h, page).await,
        (vec![session("s3")], None)
    );
    assert_eq!(store.session_reads.load(Ordering::SeqCst) - before, 1);

    let before = store.session_reads.load(Ordering::SeqCst);
    assert_eq!(read_session(&h, &session("s1")).await, None);
    assert_eq!(store.session_reads.load(Ordering::SeqCst) - before, 1);

    let before = store.session_reads.load(Ordering::SeqCst);
    assert!(read_session(&h, &session("s3")).await.is_some());
    assert_eq!(store.session_reads.load(Ordering::SeqCst) - before, 1);
}

/// A session the runtime holds shows who is attached to it, and so does
/// each of its runs.
#[tokio::test]
async fn a_held_session_reports_its_observers() {
    let gate = Arc::new(Notify::new());
    let h = harness(TestPreparer::new(
        &["a"],
        vec![Prepared::Fake(vec![Step::Wait(Arc::clone(&gate))])],
    ));
    let s1 = session("s1");
    let run = h.runtime.start(on_session("s1", "q")).await.unwrap();
    until_running(&h, run).await;
    until_stored(&h, run, |facts| facts.run().status == RunStatus::Running).await;
    let _watching = h
        .runtime
        .attach(&s1, Attach::collecting().present())
        .await
        .unwrap();
    let _claiming = h
        .runtime
        .attach(&s1, Attach::claiming(ClaimToken::mint()))
        .await
        .unwrap();

    let observers = ObserverCounts {
        collecting: 1,
        claiming: 1,
        present: 1,
    };
    let expected = Shown {
        observers,
        ..Shown::plain(
            &s1,
            AgentState::Running,
            Some(run),
            None,
            latest(&h, &s1).await,
        )
    };
    assert_eq!(read_session(&h, &s1).await, Some(expected.clone()));
    assert_eq!(
        listed_sessions(&h, SessionQuery::default()).await,
        (vec![expected], None)
    );
    assert_eq!(
        listed_runs(&h, RunQuery::default()).await,
        (vec![(h.runtime.facts(&run).unwrap(), observers)], None)
    );

    gate.notify_one();
    h.ended(run).await;
}

/// Six sessions, one in each state. Each reads as that state, and a listing
/// by the state's kind lists that session alone. The last one is never let
/// past preparing.
#[tokio::test(start_paused = true)]
async fn each_state_reads_as_its_kind_and_is_listed_under_it() {
    let prepare = Arc::new(Notify::new());
    let (on_hold, on_approval) = (Arc::new(Notify::new()), Arc::new(Notify::new()));
    let decision = DecisionId::generate();
    let h = harness(
        TestPreparer::new(
            &["a"],
            vec![
                Prepared::Fake(Vec::new()),
                Prepared::Fake(vec![Step::Emit(Box::new(
                    parked_on(DecisionId::generate()),
                ))]),
                Prepared::Fake(vec![Step::Wait(Arc::clone(&on_hold))]),
                Prepared::Fake(vec![
                    Step::Emit(Box::new(requested(decision))),
                    Step::Wait(Arc::clone(&on_approval)),
                ]),
                Prepared::Fake(vec![Step::Stall]),
            ],
        )
        .gated(Arc::clone(&prepare)),
    );

    let done = h.runtime.start(on_session("s-done", "q")).await.unwrap();
    prepare.notify_one();
    h.ended(done).await;
    stored(&h, done).await;

    let parked = h.runtime.start(on_session("s-parked", "q")).await.unwrap();
    prepare.notify_one();
    assert_eq!(h.ended(parked).await.run().status, RunStatus::Parked);
    stored(&h, parked).await;

    let running = h.runtime.start(on_session("s-running", "q")).await.unwrap();
    prepare.notify_one();
    until_running(&h, running).await;
    until_stored(&h, running, |facts| {
        facts.run().status == RunStatus::Running
    })
    .await;

    let blocked = h.runtime.start(on_session("s-blocked", "q")).await.unwrap();
    prepare.notify_one();
    until_stored(&h, blocked, |facts| {
        facts.run().pending_approvals == vec![decision]
    })
    .await;

    let stopping = h
        .runtime
        .start(on_session("s-stopping", "q"))
        .await
        .unwrap();
    prepare.notify_one();
    until_running(&h, stopping).await;
    until_stored(&h, stopping, |facts| {
        facts.run().status == RunStatus::Running
    })
    .await;
    assert!(h.runtime.cancel(&stopping, CancelCause::External, None));
    until_stopping(&h, stopping).await;

    let preparing = h
        .runtime
        .start(on_session("s-preparing", "q"))
        .await
        .unwrap();
    until_stored(&h, preparing, |facts| {
        facts.run().status == RunStatus::Preparing
    })
    .await;

    let mut every = Vec::new();
    for (name, state, current_run, last_ended_run) in [
        (
            "s-blocked",
            AgentState::Blocked {
                on: BlockReason::Approval {
                    decisions: vec![decision],
                },
            },
            Some(blocked),
            None,
        ),
        ("s-done", AgentState::Done, None, Some(done)),
        ("s-parked", AgentState::Parked, None, Some(parked)),
        ("s-preparing", AgentState::Preparing, Some(preparing), None),
        ("s-running", AgentState::Running, Some(running), None),
        ("s-stopping", AgentState::Stopping, Some(stopping), None),
    ] {
        let id = session(name);
        let expected = Shown::plain(
            &id,
            state.clone(),
            current_run,
            last_ended_run,
            latest(&h, &id).await,
        );
        assert_eq!(h.runtime.session_state(&id), Some(state.clone()), "{name}");
        assert_eq!(
            read_session(&h, &id).await,
            Some(expected.clone()),
            "{name}"
        );
        assert_eq!(
            listed_sessions(&h, in_state(state.kind())).await,
            (vec![expected.clone()], None),
            "{name}"
        );
        every.push(expected);
    }
    assert_eq!(
        listed_sessions(&h, SessionQuery::default()).await,
        (every, None)
    );
}

/// A stopped run reads `stopping` once its `StopRequested` is journaled and
/// until its ending, both in the session's state and in its snapshot. It is
/// listed under `stopping` and not under `running`, since the store holds
/// it as stopping. Once it ends it reads `done`.
#[tokio::test(start_paused = true)]
async fn a_stopped_run_reads_stopping_until_it_ends() {
    let h = harness(TestPreparer::new(
        &["a"],
        vec![Prepared::Fake(vec![Step::Stall])],
    ));
    let s1 = session("s1");
    let run = h.runtime.start(on_session("s1", "q")).await.unwrap();
    until_running(&h, run).await;
    until_stored(&h, run, |facts| facts.run().status == RunStatus::Running).await;

    assert!(h.runtime.cancel(&run, CancelCause::External, None));
    until_stopping(&h, run).await;

    let stopping = Shown::plain(
        &s1,
        AgentState::Stopping,
        Some(run),
        None,
        latest(&h, &s1).await,
    );
    assert_eq!(h.runtime.session_state(&s1), Some(AgentState::Stopping));
    assert_eq!(read_session(&h, &s1).await, Some(stopping.clone()));
    assert_eq!(
        listed_sessions(&h, in_state(AgentStateKind::Stopping)).await,
        (vec![stopping], None)
    );
    assert_eq!(
        listed_sessions(&h, in_state(AgentStateKind::Running)).await,
        (vec![], None)
    );

    assert_eq!(h.ended(run).await.run().status, RunStatus::Cancelled);
    stored(&h, run).await;

    let done = Shown::plain(
        &s1,
        AgentState::Done,
        None,
        Some(run),
        latest(&h, &s1).await,
    );
    assert_eq!(h.runtime.session_state(&s1), Some(AgentState::Done));
    assert_eq!(read_session(&h, &s1).await, Some(done.clone()));
    assert_eq!(
        listed_sessions(&h, in_state(AgentStateKind::Stopping)).await,
        (vec![], None)
    );
    assert_eq!(
        listed_sessions(&h, in_state(AgentStateKind::Done)).await,
        (vec![done], None)
    );
}

/// A stop comes before a pending approval: a stopped run that waits on one
/// reads `stopping`, not `blocked`.
#[tokio::test(start_paused = true)]
async fn a_stopped_run_waiting_on_an_approval_reads_stopping() {
    let decision = DecisionId::generate();
    let h = harness(TestPreparer::new(
        &["a"],
        vec![Prepared::Fake(vec![
            Step::Emit(Box::new(requested(decision))),
            Step::Stall,
        ])],
    ));
    let s1 = session("s1");
    let run = h.runtime.start(on_session("s1", "q")).await.unwrap();
    until_stored(&h, run, |facts| {
        facts.run().pending_approvals == vec![decision]
    })
    .await;

    assert!(h.runtime.cancel(&run, CancelCause::External, None));
    until_stopping(&h, run).await;

    let stopping = Shown::plain(
        &s1,
        AgentState::Stopping,
        Some(run),
        None,
        latest(&h, &s1).await,
    );
    assert_eq!(h.runtime.session_state(&s1), Some(AgentState::Stopping));
    assert_eq!(read_session(&h, &s1).await, Some(stopping.clone()));
    assert_eq!(
        listed_sessions(&h, in_state(AgentStateKind::Stopping)).await,
        (vec![stopping], None)
    );
    assert_eq!(
        listed_sessions(&h, in_state(AgentStateKind::Blocked)).await,
        (vec![], None)
    );
}

/// When the runtime lets a session go and then reopens it for a new run,
/// its record of the session has no last run. The session's last ended run is
/// the earlier run, which the run store returns as the session's previous
/// ended run.
#[tokio::test(start_paused = true)]
async fn last_ended_run_on_a_session_reopened_with_a_live_run_is_the_earlier_run() {
    let retention = Duration::from_secs(60);
    let gate = Arc::new(Notify::new());
    let h = harness_retaining(
        TestPreparer::new(
            &["a"],
            vec![
                Prepared::Fake(Vec::new()),
                Prepared::Fake(vec![Step::Wait(Arc::clone(&gate))]),
            ],
        ),
        retention,
    );
    let s1 = session("s1");
    let first = h.runtime.start(on_session("s1", "q")).await.unwrap();
    h.ended(first).await;
    stored(&h, first).await;
    tokio::time::sleep(retention + Duration::from_secs(1)).await;
    eventually("the runtime lets the session go", || {
        h.runtime.session_state(&s1).is_none()
    })
    .await;

    let second = h.runtime.start(on_session("s1", "q")).await.unwrap();
    until_running(&h, second).await;
    until_stored(&h, second, |facts| facts.run().status == RunStatus::Running).await;

    let expected = Shown::plain(
        &s1,
        AgentState::Running,
        Some(second),
        Some(first),
        latest(&h, &s1).await,
    );
    assert_eq!(read_session(&h, &s1).await, Some(expected.clone()));
    assert_eq!(
        listed_sessions(&h, SessionQuery::default()).await,
        (vec![expected], None)
    );

    gate.notify_one();
    h.ended(second).await;
}

/// A session with no run in the store is `None`, even while an observer
/// holds it open, and is not listed.
#[tokio::test]
async fn a_session_that_never_ran_is_none() {
    let h = harness(TestPreparer::new(&["a"], Vec::new()));

    assert_eq!(read_session(&h, &session("nowhere")).await, None);

    let s1 = session("s1");
    let _watching = h.runtime.attach(&s1, Attach::collecting()).await.unwrap();
    assert!(
        h.runtime.observer_counts(&s1).is_some(),
        "the runtime holds s1"
    );
    assert_eq!(read_session(&h, &s1).await, None);
    assert_eq!(
        listed_sessions(&h, SessionQuery::default()).await,
        (vec![], None)
    );
}

/// A live run's row in the run store has the usage and newest event its
/// record has, since the journal's projection writes both from the run's
/// events. A listing shows the row, and reading the run alone shows the
/// record. The run is a single agent's, whose task journals its usage so
/// far after each turn.
#[tokio::test]
async fn a_live_runs_row_has_its_usage_and_newest_event() {
    let gate = Arc::new(Notify::new());
    let h = harness(TestPreparer::new(
        &["a"],
        vec![Prepared::Described(Fake::single(vec![
            Step::Bill {
                prompt: 1_000,
                completion: 50,
            },
            Step::Emit(Box::new(AgentEventPayload::TextDelta {
                content: "partial".to_owned(),
            })),
            Step::Wait(Arc::clone(&gate)),
        ]))],
    ));
    let run = h.runtime.start(on_session("s1", "q")).await.unwrap();
    // `Accepted`, `Started`, the session info, then the usage so far and
    // the text.
    eventually("the run has journaled its usage and its text", || {
        h.runtime.facts(&run).is_some_and(|facts| {
            facts.run().latest_event.seq == seq(5) && facts.run().usage == tokens(1_000, 50)
        })
    })
    .await;

    let live = h.runtime.facts(&run).unwrap();
    assert_eq!(h.runs.get(&run).await.unwrap(), Some(live.clone()));

    assert_eq!(
        listed_runs(&h, RunQuery::default()).await,
        (vec![(live.clone(), ObserverCounts::default())], None)
    );
    let read = h.runtime.run(&run).await.unwrap().expect("the run is held");
    assert_eq!(
        (read.facts().clone(), read.observers()),
        (live, ObserverCounts::default())
    );

    gate.notify_one();
    h.ended(run).await;
}

/// A run the runtime holds is read from its record, and once the runtime
/// lets it go, from the store. Here events 1 and 2 are an observer's attach
/// and detach, 3 is the run's `Accepted`, and 4 its `Failed`: the run
/// failed before `Started`.
#[tokio::test(start_paused = true)]
async fn run_reads_a_held_run_from_its_record_and_a_run_let_go_from_the_store() {
    let retention = Duration::from_secs(60);
    let h = harness_retaining(
        TestPreparer::new(&["a"], vec![Prepared::Fail("no provider".to_owned())]),
        retention,
    );
    let s1 = session("s1");
    h.runtime
        .attach(&s1, Attach::collecting())
        .await
        .unwrap()
        .detach()
        .await;
    let run = h.runtime.start(on_session("s1", "q")).await.unwrap();
    let facts = h.ended(run).await;
    stored(&h, run).await;
    assert_eq!(
        (facts.run().first_event.seq, facts.run().latest_event.seq),
        (seq(3), seq(4))
    );

    let snapshot = h.runtime.run(&run).await.unwrap().expect("the run is held");
    assert_eq!(
        (snapshot.facts().clone(), snapshot.observers()),
        (facts.clone(), ObserverCounts::default())
    );
    assert_eq!(
        snapshot.events_after(None),
        Some(EventRange {
            from: Cursor::From(seq(3)),
            to: Some(facts.run().latest_event),
        })
    );

    tokio::time::sleep(retention + Duration::from_secs(1)).await;
    eventually("the runtime lets the run go", || {
        h.runtime.facts(&run).is_none()
    })
    .await;

    let from_store = h
        .runtime
        .run(&run)
        .await
        .unwrap()
        .expect("the store keeps the run");
    assert_eq!(
        (from_store.facts().clone(), from_store.observers()),
        (facts.clone(), ObserverCounts::default())
    );
    assert_eq!(
        from_store.events_after(None),
        Some(EventRange {
            from: Cursor::From(seq(3)),
            to: Some(facts.run().latest_event),
        })
    );
    assert_eq!(h.runtime.run(&RunId::mint()).await.unwrap(), None);
}

fn accepted(payload: &SessionEventPayload) -> bool {
    matches!(
        payload,
        SessionEventPayload::Lifecycle(LifecycleEvent::Accepted { .. })
    )
}

/// A read of a held run waits for the run to be accepted, and stops waiting
/// once a drain has let everything go. Here the journal store holds back
/// the run's `Accepted` until after the drain. The drain runs past both its
/// grace periods and lets the run go before the run settles or has facts,
/// so the `Accepted` is journaled for a run nothing holds. The read is then
/// answered from the run store.
#[tokio::test(start_paused = true)]
async fn a_read_of_a_run_a_drain_let_go_before_it_was_accepted_answers() {
    let gate = Arc::new(Notify::new());
    let h = observe::harness_gating(
        TestPreparer::new(&["a"], vec![Prepared::Fake(Vec::new())]),
        DEFAULT_RETENTION,
        &gate,
        accepted,
    );
    let run = h.runtime.start(on_session("s1", "q")).await.unwrap();
    let record = h
        .runtime
        .shared
        .run(&run)
        .expect("the runtime holds the run");
    let mut read = Box::pin(h.runtime.run(&run));
    assert!(
        tokio::time::timeout(Duration::from_millis(20), &mut read)
            .await
            .is_err(),
        "the read waits while the store holds the run's `Accepted`"
    );

    h.runtime.drain(Duration::ZERO).await;
    assert!(
        h.runtime.shared.run(&run).is_none(),
        "the drain let the run go"
    );
    assert!(
        !record.is_settled() && record.facts().is_none(),
        "the run neither settled nor was accepted"
    );
    gate.notify_one();

    tokio::time::timeout(PATIENCE, read)
        .await
        .expect("the read answers")
        .expect("the run store answers");
}

/// A stop stops the run at once, and returns once the run's `StopRequested`
/// is journaled. It returns the run as its facts read at that point, which
/// is stopping. The session then reads `stopping` too. Here the journal
/// store holds back the `StopRequested` until the gate opens.
#[tokio::test]
async fn a_stop_answers_once_its_stop_requested_is_journaled_and_the_run_reads_stopping() {
    let gate = Arc::new(Notify::new());
    let h = super::observe::harness_gating(
        TestPreparer::new(&["a"], vec![Prepared::Fake(vec![Step::Stall])]),
        DEFAULT_RETENTION,
        &gate,
        stop_requested,
    );
    let s1 = session("s1");
    let run = h.runtime.start(on_session("s1", "q")).await.unwrap();
    until_running(&h, run).await;
    let record = h
        .runtime
        .shared
        .run(&run)
        .expect("the runtime holds the run");

    let stop = tokio::spawn({
        let runtime = Arc::clone(&h.runtime);
        async move {
            runtime
                .stop(
                    &run,
                    CancelCause::External,
                    Some("the user pressed stop".to_owned()),
                )
                .await
        }
    });
    tokio::time::sleep(Duration::from_millis(20)).await;
    assert!(record.cancel.is_cancelled(), "the run is stopped at once");
    assert!(
        !stop.is_finished(),
        "the stop waits for its `StopRequested` to be journaled"
    );
    gate.notify_one();

    let snapshot = match stop.await.unwrap().unwrap() {
        StopOutcome::Stopping(snapshot) => snapshot,
        other => panic!("not Stopping: {other:?}"),
    };
    let events = h.journal(&s1).await;
    let journaled = stop_requests(&events);
    let [stop_requested_event] = journaled.as_slice() else {
        panic!("one `StopRequested`: {journaled:?}");
    };
    assert_eq!(snapshot.facts().run().status, RunStatus::Stopping);
    assert_eq!(
        snapshot.facts().run().latest_event,
        SessionEventRef::from(stop_requested_event.as_ref())
    );
    assert_eq!(
        read_session(&h, &s1).await.map(|shown| shown.state),
        Some(AgentState::Stopping)
    );
}

/// A stop on a live run returns `Stopping`, with the run's facts as they
/// are once the stop's `StopRequested` is journaled. A second stop returns
/// `Stopping` again, with the same facts as after the first, since only the
/// first stop is journaled. The run ends with the first stop's cause and
/// reason.
#[tokio::test(start_paused = true)]
async fn stopping_a_live_run_twice_keeps_the_first_cause_and_reason() {
    let h = harness(TestPreparer::new(
        &["a"],
        vec![Prepared::Fake(vec![Step::Stall])],
    ));
    let run = h.runtime.start(on_session("s1", "q")).await.unwrap();
    until_running(&h, run).await;

    let mut snapshots = Vec::new();
    for (cause, reason) in [
        (CancelCause::External, "the user pressed stop"),
        (CancelCause::Unclaimed, "a second stop"),
    ] {
        match h
            .runtime
            .stop(&run, cause, Some(reason.to_owned()))
            .await
            .unwrap()
        {
            StopOutcome::Stopping(snapshot) => {
                snapshots.push((snapshot.facts().clone(), snapshot.observers()));
            }
            other => panic!("not Stopping: {other:?}"),
        }
    }
    let events = h.journal(&session("s1")).await;
    let journaled = stop_requests(&events);
    let [stop_requested_event] = journaled.as_slice() else {
        panic!("one `StopRequested`: {journaled:?}");
    };
    match &stop_requested_event.payload {
        SessionEventPayload::Lifecycle(LifecycleEvent::StopRequested { cause, reason }) => {
            assert_eq!(
                (*cause, reason.as_deref()),
                (CancelCause::External, Some("the user pressed stop"))
            );
        }
        other => panic!("not StopRequested: {other:?}"),
    }
    let stopping = h.runtime.facts(&run).unwrap();
    assert_eq!(stopping.run().status, RunStatus::Stopping);
    assert_eq!(
        stopping.run().latest_event,
        SessionEventRef::from(stop_requested_event.as_ref())
    );
    assert_eq!(
        snapshots,
        [
            (stopping.clone(), ObserverCounts::default()),
            (stopping, ObserverCounts::default())
        ]
    );

    assert_eq!(h.ended(run).await.run().status, RunStatus::Cancelled);
    match last_lifecycle(&h.journal(&session("s1")).await) {
        LifecycleEvent::Cancelled { cause, reason, .. } => assert_eq!(
            (*cause, reason.as_deref()),
            (CancelCause::External, Some("the user pressed stop"))
        ),
        other => panic!("not Cancelled: {other:?}"),
    }
}

/// A stop on a run that has ended is `AlreadyEnded` with the run's final
/// facts, while the runtime holds the run and after it lets the run go. The
/// run keeps the one ending it had.
#[tokio::test(start_paused = true)]
async fn stopping_an_ended_run_is_already_ended_whether_held_or_not() {
    let retention = Duration::from_secs(60);
    let h = harness_retaining(
        TestPreparer::new(&["a"], vec![Prepared::Fake(Vec::new())]),
        retention,
    );
    let run = h.runtime.start(on_session("s1", "q")).await.unwrap();
    let facts = h.ended(run).await;
    stored(&h, run).await;

    match h
        .runtime
        .stop(&run, CancelCause::External, None)
        .await
        .unwrap()
    {
        StopOutcome::AlreadyEnded(snapshot) => assert_eq!(
            (snapshot.facts().clone(), snapshot.observers()),
            (facts.clone(), ObserverCounts::default())
        ),
        other => panic!("not AlreadyEnded: {other:?}"),
    }

    tokio::time::sleep(retention + Duration::from_secs(1)).await;
    eventually("the runtime lets the run go", || {
        h.runtime.facts(&run).is_none()
    })
    .await;

    match h
        .runtime
        .stop(&run, CancelCause::External, None)
        .await
        .unwrap()
    {
        StopOutcome::AlreadyEnded(snapshot) => assert_eq!(
            (snapshot.facts().clone(), snapshot.observers()),
            (facts, ObserverCounts::default())
        ),
        other => panic!("not AlreadyEnded: {other:?}"),
    }
    let events = h.journal(&session("s1")).await;
    assert_eq!(
        events.iter().filter(|event| event.ends_run()).count(),
        1,
        "the run has one ending"
    );
    assert_eq!(kinds(&events).last(), Some(&"finished"));
}

fn finished(payload: &SessionEventPayload) -> bool {
    matches!(
        payload,
        SessionEventPayload::Lifecycle(LifecycleEvent::Finished { .. })
    )
}

/// A stop after the run's stream ended, while the run's ending is still
/// being written, is refused. The stop waits for the ending to be
/// journaled, so its snapshot shows how the run ended. Here the journal
/// store holds back the run's `Finished` until the gate opens.
#[tokio::test]
async fn a_stop_while_the_ending_is_written_waits_for_it() {
    let gate = Arc::new(Notify::new());
    let h = super::observe::harness_gating(
        TestPreparer::new(&["a"], vec![Prepared::Fake(Vec::new())]),
        DEFAULT_RETENTION,
        &gate,
        finished,
    );
    let run = h.runtime.start(on_session("s1", "q")).await.unwrap();
    eventually("the run's stream has ended", || {
        h.runtime
            .shared
            .run(&run)
            .is_some_and(|record| !record.stoppable())
    })
    .await;

    let stop = tokio::spawn({
        let runtime = Arc::clone(&h.runtime);
        async move { runtime.stop(&run, CancelCause::External, None).await }
    });
    tokio::time::sleep(Duration::from_millis(20)).await;
    assert!(!stop.is_finished(), "the stop waits for the run's ending");
    gate.notify_one();
    match stop.await.unwrap().unwrap() {
        StopOutcome::AlreadyEnded(snapshot) => {
            assert_eq!(snapshot.facts().run().status, RunStatus::Finished);
        }
        other => panic!("not AlreadyEnded: {other:?}"),
    }
}

/// A stop on a run this process does not hold returns `NotHere`, both for
/// an id nothing knows and for a run the run store has as not ended. Here
/// the journal store keeps refusing that run's ending, and a drain lets the
/// run go without it. So the run's row in the run store still shows the run
/// as live.
#[tokio::test(start_paused = true)]
async fn stopping_a_run_that_is_not_held_and_not_ended_is_not_here() {
    let (h, refusing) = harness_refusing(
        TestPreparer::new(&["a"], vec![Prepared::Fake(Vec::new())]),
        run_ending,
        Refusal::Recoverable,
    );

    assert_eq!(
        h.runtime
            .stop(&RunId::mint(), CancelCause::External, None)
            .await
            .unwrap(),
        StopOutcome::NotHere
    );

    refusing.arm_for_good();
    let run = h.runtime.start(on_session("s1", "q")).await.unwrap();
    eventually("the run's ending is refused", || {
        refusing.refusals_made() >= 1
    })
    .await;
    h.runtime.drain(Duration::from_secs(1)).await;
    assert_eq!(h.runtime.facts(&run), None, "the drain let the run go");
    let row = h
        .runs
        .get(&run)
        .await
        .unwrap()
        .expect("the store keeps the run");
    assert!(!row.run().status.is_terminal(), "{row:?}");

    assert_eq!(
        h.runtime
            .stop(&run, CancelCause::External, None)
            .await
            .unwrap(),
        StopOutcome::NotHere
    );
}

/// A `chat` query lists the lanes of that chat and nothing else: not a lane
/// of another chat, and not a plain session named for the chat. A query for
/// `stopping` with a chat narrows the same way.
#[tokio::test(start_paused = true)]
async fn a_chat_query_lists_only_that_chats_lanes() {
    let gate = Arc::new(Notify::new());
    let h = harness(TestPreparer::new(
        &["a"],
        vec![
            Prepared::Fake(vec![Step::Stall]),
            Prepared::Fake(vec![Step::Wait(Arc::clone(&gate))]),
            Prepared::Fake(vec![Step::Stall]),
            Prepared::Fake(vec![Step::Stall]),
        ],
    ));
    let mut started = Vec::new();
    for start in [
        on_chat("c1", "q"),
        on_chat("c1", "q"),
        on_chat("c2", "q"),
        on_session("c1", "q"),
    ] {
        let run = h.runtime.start(start).await.unwrap();
        until_running(&h, run).await;
        until_stored(&h, run, |facts| facts.run().status == RunStatus::Running).await;
        started.push(run);
    }
    let [home, second, other_chat, plain] = started[..] else {
        panic!("four runs started");
    };
    for run in [home, other_chat, plain] {
        assert!(h.runtime.cancel(&run, CancelCause::External, None));
        until_stopping(&h, run).await;
    }

    let lane_of = |chat: &str, number: u8| {
        Lane::new(
            Conversation::new(session(chat)),
            LaneNumber::new(number).unwrap(),
        )
        .session_id()
    };
    // Sessions are listed in the order of their ids.
    let sorted = |mut ids: Vec<SessionId>| {
        ids.sort();
        ids
    };
    let in_c1 = SessionQuery {
        chat: Some(session("c1")),
        ..SessionQuery::default()
    };
    assert_eq!(
        listed_session_ids(&h, in_c1.clone()).await,
        (sorted(vec![lane_of("c1", 0), lane_of("c1", 1)]), None)
    );
    assert_eq!(
        listed_session_ids(
            &h,
            SessionQuery {
                state: Some(AgentStateKind::Running),
                ..in_c1.clone()
            }
        )
        .await,
        (vec![lane_of("c1", 1)], None)
    );
    let home_lane = lane_of("c1", 0);
    assert_eq!(
        listed_sessions(
            &h,
            SessionQuery {
                state: Some(AgentStateKind::Stopping),
                ..in_c1
            }
        )
        .await,
        (
            vec![Shown {
                id: home_lane.clone(),
                run_session: RunSession::Lane(Lane::new(
                    Conversation::new(session("c1")),
                    LaneNumber::HOME,
                )),
                agent: "a".to_owned(),
                state: AgentState::Stopping,
                current_run: Some(home),
                last_ended_run: None,
                latest_event: latest(&h, &home_lane).await,
                observers: ObserverCounts::default(),
            }],
            None
        )
    );
    assert_eq!(
        listed_session_ids(&h, in_state(AgentStateKind::Stopping)).await,
        (
            sorted(vec![session("c1"), lane_of("c1", 0), lane_of("c2", 0)]),
            None
        ),
        "without a chat, every stopping session is listed"
    );
    assert_eq!(
        listed_run_ids(
            &h,
            RunQuery {
                chat: Some(session("c1")),
                ..RunQuery::default()
            }
        )
        .await,
        (vec![home, second], None)
    );
}

/// Whether the given payload is a run's `StopRequested` or its terminal
/// event, for a refusing store.
fn stop_requested_or_ending(payload: &SessionEventPayload) -> bool {
    stop_requested(payload) || run_ending(payload)
}

/// When the journal store refuses a stop's `StopRequested`, the run has
/// still taken the stop and is stopped. The stop answers at the first
/// refusal that the stop is not recorded yet, with the store's refusal,
/// rather than waiting out the outage. Once the store takes writes again,
/// the `StopRequested` and then the run's `Cancelled` land, in that order.
#[tokio::test(start_paused = true)]
async fn a_stop_whose_stop_requested_is_refused_answers_not_recorded_and_lands_later() {
    let (h, refusing) = harness_refusing(
        TestPreparer::new(&["a"], vec![Prepared::Fake(vec![Step::Stall])]),
        stop_requested_or_ending,
        Refusal::Recoverable,
    );
    let run = h.runtime.start(on_session("s1", "q")).await.unwrap();
    until_running(&h, run).await;
    refusing.arm_for_good();

    let outcome = h
        .runtime
        .stop(&run, CancelCause::External, None)
        .await
        .unwrap();
    match outcome {
        StopOutcome::StopNotRecorded {
            refusal: Some(refusal),
        } => assert!(refusal.can_land_later(), "{refusal}"),
        other => panic!("not StopNotRecorded: {other:?}"),
    }
    assert!(stop_requests(&h.journal(&session("s1")).await).is_empty());

    refusing.arm(0);
    assert_eq!(h.ended(run).await.run().status, RunStatus::Cancelled);
    let kinds = kinds(&h.journal(&session("s1")).await);
    let stop_requested = kinds.iter().position(|kind| *kind == "stop_requested");
    let cancelled = kinds.iter().position(|kind| *kind == "cancelled");
    assert!(
        stop_requested.is_some() && stop_requested < cancelled,
        "the stop lands before the ending: {kinds:?}"
    );
}

/// A stop that a run takes returns `Stopping`, even when the ending the
/// stop caused may be journaled before the stop reads the run. Here the
/// stop ends the run's preparing at once, and the run journals its
/// `Cancelled` right after its `StopRequested`. So the snapshot shows the
/// run as stopping or as cancelled, depending on whether the stop reads the
/// run before or after the ending is journaled. The run ends cancelled.
#[tokio::test(start_paused = true)]
async fn a_stop_a_run_takes_is_stopping_whether_or_not_its_ending_has_landed() {
    let prepare = Arc::new(Notify::new());
    let h = harness(
        TestPreparer::new(&["a"], vec![Prepared::Fake(Vec::new())]).gated(Arc::clone(&prepare)),
    );
    let run = h.runtime.start(on_session("s1", "q")).await.unwrap();
    until_stored(&h, run, |facts| facts.run().status == RunStatus::Preparing).await;

    let outcome = h
        .runtime
        .stop(&run, CancelCause::External, None)
        .await
        .unwrap();

    match outcome {
        StopOutcome::Stopping(snapshot) => assert!(
            matches!(
                snapshot.facts().run().status,
                RunStatus::Stopping | RunStatus::Cancelled
            ),
            "{snapshot:?}"
        ),
        other => panic!("not Stopping: {other:?}"),
    }
    assert_eq!(h.ended(run).await.run().status, RunStatus::Cancelled);
}

/// A run stopped while its agent is still being prepared reads `stopping`,
/// and is listed under it, until it ends. It ends `Cancelled` without
/// `Started`, and the session then reads `done`. The stop ends the
/// preparing at once, so the journal store holds back the run's ending
/// until the gate opens, to keep the run stopping while the test checks it.
#[tokio::test(start_paused = true)]
async fn a_run_stopped_while_preparing_reads_stopping_until_it_ends() {
    let prepare = Arc::new(Notify::new());
    let ending_gate = Arc::new(Notify::new());
    let h = super::observe::harness_gating(
        TestPreparer::new(&["a"], vec![Prepared::Fake(Vec::new())]).gated(Arc::clone(&prepare)),
        DEFAULT_RETENTION,
        &ending_gate,
        run_ending,
    );
    let run = h.runtime.start(on_session("s1", "q")).await.unwrap();
    until_stored(&h, run, |facts| facts.run().status == RunStatus::Preparing).await;

    let outcome = h
        .runtime
        .stop(&run, CancelCause::External, None)
        .await
        .unwrap();
    assert!(matches!(outcome, StopOutcome::Stopping(_)), "{outcome:?}");
    assert_eq!(
        h.runtime.session_state(&session("s1")),
        Some(AgentState::Stopping)
    );
    let (listed, _) = listed_sessions(&h, in_state(AgentStateKind::Stopping)).await;
    assert_eq!(listed.len(), 1, "{listed:?}");

    prepare.notify_one();
    ending_gate.notify_one();
    let facts = h.ended(run).await;
    assert_eq!(facts.run().status, RunStatus::Cancelled);
    let events = h.journal(&session("s1")).await;
    assert_eq!(
        (facts.run().first_event, kinds(&events)[0]),
        (SessionEventRef::from(events[0].as_ref()), "accepted"),
        "the run begins at its `Accepted`"
    );
    assert!(
        !kinds(&events).contains(&"started"),
        "it ended without `Started`"
    );
    stored(&h, run).await;
    assert_eq!(
        h.runtime.session_state(&session("s1")),
        Some(AgentState::Done)
    );
    let (listed, _) = listed_sessions(&h, in_state(AgentStateKind::Done)).await;
    assert_eq!(listed.len(), 1, "{listed:?}");
}
