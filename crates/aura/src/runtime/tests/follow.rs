//! Following a run for a reader that answers from how the run ends: the
//! session's recorded events, then the run's recorded ending, its emitted
//! ending while the store refuses for now, the refusal that stopped it, or
//! word that its ending was given up. Also the two values on the run's
//! record that a follower reads.

use futures::StreamExt;

use super::observe::{GatedJournalStore, observer_attached};
use super::refusals::{observer_detached, run_started, session, usage_reading};
use super::*;
use crate::journal::{JournalItem, LIVE_CAPACITY};

/// A step that emits the given text.
fn says(text: &str) -> Step {
    Step::Emit(Box::new(AgentEventPayload::TextDelta {
        content: text.to_owned(),
    }))
}

/// Whether the given payload is the session info a run's stream opens with,
/// for a refusing store.
fn session_info(payload: &SessionEventPayload) -> bool {
    matches!(
        payload,
        SessionEventPayload::Agent(AgentEvent {
            payload: AgentEventPayload::SessionInfo { .. },
            ..
        })
    )
}

/// Whether the given payload is a text delta, for a refusing store.
fn text_delta(payload: &SessionEventPayload) -> bool {
    matches!(
        payload,
        SessionEventPayload::Agent(AgentEvent {
            payload: AgentEventPayload::TextDelta { .. },
            ..
        })
    )
}

/// Whether the given payload is a single agent's usage so far, for a
/// refusing store.
fn usage_recorded(payload: &SessionEventPayload) -> bool {
    matches!(
        payload,
        SessionEventPayload::Agent(AgentEvent {
            payload: AgentEventPayload::UsageRecorded { .. },
            ..
        })
    )
}

/// Whether the given payload is a run's closing `Usage` reading or its
/// terminal event, for a refusing store.
fn usage_reading_or_ending(payload: &SessionEventPayload) -> bool {
    usage_reading(payload) || run_ending(payload)
}

/// Whether the given payload is an observer's attach or a run's closing
/// `Usage` reading, for a gated store.
fn attach_or_usage_reading(payload: &SessionEventPayload) -> bool {
    observer_attached(payload) || usage_reading(payload)
}

/// Whether the given payload is the text `refused`, a run's closing `Usage`
/// reading or its terminal event, for a refusing store.
fn refused_text_or_ending(payload: &SessionEventPayload) -> bool {
    let refused_text = matches!(
        payload,
        SessionEventPayload::Agent(AgentEvent {
            payload: AgentEventPayload::TextDelta { content },
            ..
        }) if content == "refused"
    );
    refused_text || usage_reading_or_ending(payload)
}

/// A harness whose journal store holds the appends `held` picks until the
/// given gate opens, and, once armed, refuses the appends `refused` picks
/// with the given refusal.
fn harness_holding_and_refusing(
    preparer: TestPreparer,
    held: fn(&SessionEventPayload) -> bool,
    gate: &Arc<Notify>,
    refused: fn(&SessionEventPayload) -> bool,
    refusal: Refusal,
) -> (Harness, Arc<RefusingOnceArmed>) {
    let runs = Arc::new(InMemoryRunStore::new());
    let journals = Arc::new(InMemoryJournalStore::new());
    let refusing = Arc::new(RefusingOnceArmed::over(&journals, refused, refusal));
    let h = harness_with(
        preparer,
        DEFAULT_RETENTION,
        Arc::clone(&runs) as Arc<dyn RunStore>,
        runs,
        Arc::new(GatedJournalStore {
            inner: Arc::clone(&refusing) as Arc<dyn JournalStore>,
            gate: Arc::clone(gate),
            gates: held,
            refuses: false,
        }),
        journals,
    );
    (h, refusing)
}

/// A journal store over another, with a gate on its reads.
struct ReadsGatedJournalStore {
    inner: Arc<dyn JournalStore>,
    /// Whether the gate on reads is open.
    open_for_reads: tokio::sync::watch::Sender<bool>,
}

#[async_trait]
impl JournalStore for ReadsGatedJournalStore {
    async fn append(
        &self,
        session: &SessionId,
        expected: Option<SequenceNumber>,
        id: SessionEventId,
        run_id: Option<RunId>,
        at: aura_events::Timestamp,
        payload: SessionEventPayload,
    ) -> Result<Arc<SessionEvent>, SessionStoreError> {
        self.inner
            .append(session, expected, id, run_id, at, payload)
            .await
    }

    /// Waits until the store is opened for reads, then reads.
    async fn read(
        &self,
        session: &SessionId,
        from: SequenceNumber,
        to: SequenceNumber,
        limit: usize,
    ) -> Result<Vec<JournalEntry>, SessionStoreError> {
        let mut open = self.open_for_reads.subscribe();
        // The store owns the sender, so the wait cannot fail while it runs.
        let _ = open.wait_for(|open| *open).await;
        self.inner.read(session, from, to, limit).await
    }

    async fn latest(
        &self,
        session: &SessionId,
    ) -> Result<Option<SequenceNumber>, SessionStoreError> {
        self.inner.latest(session).await
    }
}

/// The given run's record, as the runtime holds it.
fn record_of(h: &Harness, run: RunId) -> Arc<RunRecord> {
    h.runtime
        .shared
        .run(&run)
        .expect("the runtime holds the run")
}

/// Every item the given followed run gives, to its end.
async fn read_to_end(followed: FollowedRun) -> Vec<FollowedRunItem> {
    tokio::time::timeout(PATIENCE, followed.collect())
        .await
        .expect("the followed run ends in time")
}

/// A short name for each of the given items: a recorded event's kind (see
/// [`kind`]); `emitted` and the kind for an emitted event; and `gap`,
/// `unknown`, `unreadable`, `stopped by refusal` or `ending given up` for
/// the rest.
fn shape(items: &[FollowedRunItem]) -> Vec<String> {
    items
        .iter()
        .map(|item| match item {
            FollowedRunItem::Journal(JournalItem::Recorded(event)) => kind(event).to_owned(),
            FollowedRunItem::Journal(JournalItem::Gap { .. }) => "gap".to_owned(),
            FollowedRunItem::Journal(JournalItem::Unknown { .. }) => "unknown".to_owned(),
            FollowedRunItem::Journal(JournalItem::StoreUnreadable { .. }) => {
                "unreadable".to_owned()
            }
            FollowedRunItem::Emitted(event) => {
                format!("emitted {}", payload_kind(&event.payload))
            }
            FollowedRunItem::StoppedByRefusal(_) => "stopped by refusal".to_owned(),
            FollowedRunItem::EndingGivenUp => "ending given up".to_owned(),
            FollowedRunItem::EndingUnavailable(_) => "ending unavailable".to_owned(),
        })
        .collect()
}

/// How many of the given short names are the given kind, recorded or
/// emitted.
fn count_of(shape: &[String], kind: &str) -> usize {
    let emitted = format!("emitted {kind}");
    shape
        .iter()
        .filter(|name| **name == kind || **name == emitted)
        .count()
}

/// The ids of the given items' emitted events, in order.
fn emitted_ids(items: &[FollowedRunItem]) -> Vec<SessionEventId> {
    items
        .iter()
        .filter_map(|item| {
            if let FollowedRunItem::Emitted(event) = item {
                Some(event.id)
            } else {
                None
            }
        })
        .collect()
}

/// The numbers of the given items' recorded events, in order.
fn recorded_numbers(items: &[FollowedRunItem]) -> Vec<SequenceNumber> {
    items
        .iter()
        .filter_map(|item| {
            if let FollowedRunItem::Journal(JournalItem::Recorded(event)) = item {
                Some(event.seq)
            } else {
                None
            }
        })
        .collect()
}

/// The number of the last of the given events before the run's closing
/// readings and terminal event.
fn number_before_ending(events: &[Arc<SessionEvent>]) -> Option<SequenceNumber> {
    events
        .iter()
        .take_while(|event| !matches!(kind(event), "usage" | "context_usage") && !event.ends_run())
        .last()
        .map(|event| event.seq)
}

// ---------------------------------------------------------------------------
// The endings of a followed run
// ---------------------------------------------------------------------------

/// A run whose ending lands is followed through its recorded events to its
/// recorded terminal event, which ends the stream. Nothing is given as
/// emitted.
#[tokio::test(start_paused = true)]
async fn a_run_that_ends_normally_is_followed_to_its_recorded_ending() {
    let h = harness(TestPreparer::new(
        &["a"],
        vec![Prepared::Fake(vec![says("hello")])],
    ));
    let watching = h
        .runtime
        .attach(&session("s1"), Attach::collecting())
        .await
        .unwrap();
    let run = h.runtime.start(on_session("s1", "q")).await.unwrap();

    let items = read_to_end(h.runtime.follow_run(&run, watching)).await;

    assert_eq!(
        shape(&items),
        [
            "observer_attached",
            "accepted",
            "started",
            "session_info",
            "text_delta",
            "usage",
            "finished"
        ]
    );
}

/// While the store refuses a run's closing reading and terminal event for
/// now, a follower gives the run's recorded events, then the closing reading
/// and the terminal event as emitted, in order, and ends before either is
/// recorded. Once the store takes writes again, the run settles with the
/// same events on the record.
#[tokio::test(start_paused = true)]
async fn an_ending_refused_for_now_is_given_as_emitted_after_the_recorded_events() {
    let (h, refusing) = harness_refusing(
        TestPreparer::new(&["a"], vec![Prepared::Fake(vec![says("hello")])]),
        usage_reading_or_ending,
        Refusal::Recoverable,
    );
    let s = session("s1");
    let watching = h.runtime.attach(&s, Attach::collecting()).await.unwrap();
    refusing.arm_for_good();
    let run = h.runtime.start(on_session("s1", "q")).await.unwrap();

    let items = read_to_end(h.runtime.follow_run(&run, watching)).await;

    assert_eq!(
        shape(&items),
        [
            "observer_attached",
            "accepted",
            "started",
            "session_info",
            "text_delta",
            "emitted usage",
            "emitted finished"
        ]
    );
    assert!(
        !record_of(&h, run).is_settled(),
        "the follower ended before the ending was recorded"
    );
    refusing.arm(0);
    assert_eq!(h.ended(run).await.run().status, RunStatus::Finished);
    let recorded = h.journal(&s).await;
    let recorded_ending: Vec<_> = recorded[recorded.len() - 2..]
        .iter()
        .map(|event| event.id)
        .collect();
    assert_eq!(emitted_ids(&items), recorded_ending);
}

/// A follower that fell more than the journal's live buffer behind when the
/// store refuses the run's ending for now still gives every recorded event,
/// in order and with no gap, before the emitted ending. Here the store's
/// reads of what the follower missed are slow, so the fallback is armed
/// while the follower is still behind, and it waits.
#[tokio::test(start_paused = true)]
async fn a_follower_far_behind_gives_every_recorded_event_before_the_emitted_ending() {
    let deltas = LIVE_CAPACITY + 100;
    let steps = (0..deltas).map(|n| says(&n.to_string())).collect();
    let runs = Arc::new(InMemoryRunStore::new());
    let journals = Arc::new(InMemoryJournalStore::new());
    let refusing = Arc::new(RefusingOnceArmed::over(
        &journals,
        usage_reading_or_ending,
        Refusal::Recoverable,
    ));
    let reads = Arc::new(ReadsGatedJournalStore {
        inner: Arc::clone(&refusing) as Arc<dyn JournalStore>,
        open_for_reads: tokio::sync::watch::Sender::new(false),
    });
    let h = harness_with(
        TestPreparer::new(&["a"], vec![Prepared::Fake(steps)]),
        DEFAULT_RETENTION,
        Arc::clone(&runs) as Arc<dyn RunStore>,
        runs,
        Arc::clone(&reads) as Arc<dyn JournalStore>,
        journals,
    );
    let watching = h
        .runtime
        .attach(&session("s1"), Attach::collecting())
        .await
        .unwrap();
    refusing.arm_for_good();
    let run = h.runtime.start(on_session("s1", "q")).await.unwrap();
    let followed = h.runtime.follow_run(&run, watching);
    eventually("the store refused the run's closing reading", || {
        refusing.refusals_made() >= 1
    })
    .await;

    let followed = tokio::spawn(read_to_end(followed));
    let refused_before = refusing.refusals_made();
    eventually("the store refused the closing reading twice more", || {
        refusing.refusals_made() >= refused_before + 2
    })
    .await;
    assert!(
        !followed.is_finished(),
        "the follower waits for the recorded events it is behind on"
    );
    reads.open_for_reads.send_replace(true);
    let items = followed.await.unwrap();

    let shape = shape(&items);
    assert_eq!(count_of(&shape, "text_delta"), deltas);
    assert!(!shape.iter().any(|name| name == "gap"), "no gap");
    assert_eq!(
        shape[shape.len() - 2..],
        ["emitted usage", "emitted finished"]
    );
    let numbers = recorded_numbers(&items);
    assert_eq!(numbers.first(), Some(&SequenceNumber::FIRST));
    assert!(
        numbers.windows(2).all(|pair| pair[1] == pair[0].next()),
        "the recorded events come in order"
    );
    refusing.arm(0);
    h.ended(run).await;
}

/// The closing reading lands and the terminal event is refused for now. The
/// closing reading, recorded after the emitted ending's number, is given
/// once, as recorded or as emitted, both by a follower that reads as the
/// run goes and by one that reads only once the refusals have begun.
#[tokio::test(start_paused = true)]
async fn an_ending_event_recorded_after_the_endings_number_is_given_once() {
    let (h, refusing) = harness_refusing(
        TestPreparer::new(&["a"], vec![Prepared::Fake(vec![says("hello")])]),
        run_ending,
        Refusal::Recoverable,
    );
    let s = session("s1");
    let early = h.runtime.attach(&s, Attach::collecting()).await.unwrap();
    let late = h.runtime.attach(&s, Attach::collecting()).await.unwrap();
    refusing.arm_for_good();
    let run = h.runtime.start(on_session("s1", "q")).await.unwrap();
    let early = tokio::spawn(read_to_end(h.runtime.follow_run(&run, early)));
    let late = h.runtime.follow_run(&run, late);
    eventually("the store refused the run's terminal event twice", || {
        refusing.refusals_made() >= 2
    })
    .await;

    let late = read_to_end(late).await;
    let early = early.await.unwrap();

    for items in [&early, &late] {
        let shape = shape(items);
        assert_eq!(count_of(&shape, "usage"), 1, "{shape:?}");
        assert_eq!(count_of(&shape, "finished"), 1, "{shape:?}");
        assert_eq!(
            shape.last().map(String::as_str),
            Some("emitted finished"),
            "{shape:?}"
        );
    }
    refusing.arm(0);
    h.ended(run).await;
}

/// A detach counted while the run's closing reading is written is refused
/// for now, so the terminal event waits behind it. That refusal arms the
/// fallback while the ending's own writes land: the closing reading,
/// recorded after the emitted ending's number, and the terminal event are
/// each given once.
#[tokio::test(start_paused = true)]
async fn a_refused_detach_arms_the_fallback_while_the_endings_writes_land() {
    let gate = Arc::new(Notify::new());
    let (h, refusing) = harness_holding_and_refusing(
        TestPreparer::new(&["a"], vec![Prepared::Fake(vec![says("hello")])]),
        usage_reading,
        &gate,
        observer_detached,
        Refusal::Recoverable,
    );
    let s = session("s1");
    let leaving = h.runtime.attach(&s, Attach::collecting()).await.unwrap();
    let watching = h.runtime.attach(&s, Attach::collecting()).await.unwrap();
    let run = h.runtime.start(on_session("s1", "q")).await.unwrap();
    let followed = tokio::spawn(read_to_end(h.runtime.follow_run(&run, watching)));
    let record = record_of(&h, run);
    eventually("the run has decided its ending", || {
        record.emitted_ending().is_some()
    })
    .await;
    // Lets the run's task reach its closing reading's append, held at the
    // gate.
    tokio::time::sleep(Duration::from_millis(1)).await;

    refusing.arm_for_good();
    drop(leaving);
    gate.notify_one();
    let items = followed.await.unwrap();

    let shape = shape(&items);
    assert_eq!(count_of(&shape, "usage"), 1, "{shape:?}");
    assert_eq!(count_of(&shape, "finished"), 1, "{shape:?}");
    assert_eq!(
        shape.last().map(String::as_str),
        Some("emitted finished"),
        "{shape:?}"
    );
    assert!(
        !record.is_settled(),
        "the terminal event waits for the detach"
    );
    refusing.arm(0);
    h.ended(run).await;
    let kinds = kinds(&h.journal(&s).await);
    assert!(
        kinds
            .windows(3)
            .any(|three| three == ["usage", "observer_detached", "finished"]),
        "the detach was counted while the closing reading was written: {kinds:?}"
    );
}

/// When the store refuses a run's output mid-run, a follower that has read
/// none of the run's events gives all those recorded up to the refusal's
/// number, then says a refusal stopped the run. It does not wait for the
/// run's ending, which the store still refuses.
#[tokio::test(start_paused = true)]
async fn a_refusal_mid_run_comes_after_the_recorded_events_and_before_the_ending() {
    let (h, refusing) = harness_refusing(
        TestPreparer::new(
            &["a"],
            vec![Prepared::Fake(vec![
                says("one"),
                says("two"),
                says("refused"),
                Step::Wait(Arc::new(Notify::new())),
            ])],
        ),
        refused_text_or_ending,
        Refusal::Recoverable,
    );
    let watching = h
        .runtime
        .attach(&session("s1"), Attach::collecting())
        .await
        .unwrap();
    refusing.arm_for_good();
    let run = h.runtime.start(on_session("s1", "q")).await.unwrap();
    let followed = h.runtime.follow_run(&run, watching);
    let record = record_of(&h, run);
    eventually("a refusal stopped the run", || {
        record.refusal_that_stopped_run().is_some()
    })
    .await;

    let items = read_to_end(followed).await;

    assert_eq!(
        shape(&items),
        [
            "observer_attached",
            "accepted",
            "started",
            "session_info",
            "text_delta",
            "text_delta",
            "stopped by refusal"
        ]
    );
    match items.last() {
        Some(FollowedRunItem::StoppedByRefusal(refusal)) => {
            assert!(refusal.can_land_later(), "{refusal}");
        }
        other => panic!("not stopped by a refusal: {other:?}"),
    }
    assert!(
        !record.is_settled(),
        "the follower did not wait for the ending"
    );
    refusing.arm(0);
    assert_eq!(h.ended(run).await.run().status, RunStatus::Failed);
}

/// A run whose `Started` the store refuses is followed to the refusal,
/// before its `Failed` ending.
#[tokio::test(start_paused = true)]
async fn a_refused_started_stops_the_followed_run_before_its_ending() {
    let (h, refusing) = harness_refusing(
        TestPreparer::new(&["a"], vec![Prepared::Fake(vec![Step::Stall])]),
        run_started,
        Refusal::FailedRequest,
    );
    let s = session("s1");
    let watching = h.runtime.attach(&s, Attach::collecting()).await.unwrap();
    refusing.arm(1);
    let run = h.runtime.start(on_session("s1", "q")).await.unwrap();

    let items = read_to_end(h.runtime.follow_run(&run, watching)).await;

    assert_eq!(
        shape(&items),
        ["observer_attached", "accepted", "stopped by refusal"]
    );
    match items.last() {
        Some(FollowedRunItem::StoppedByRefusal(refusal)) => {
            assert!(!refusal.can_land_later(), "{refusal}");
        }
        other => panic!("not stopped by a refusal: {other:?}"),
    }
    h.ended(run).await;
    let refusal_that_stopped_run = record_of(&h, run)
        .refusal_that_stopped_run()
        .expect("the refusal of `Started` is on the run's record");
    assert_eq!(
        refusal_that_stopped_run.newest_recorded_number,
        number_before_ending(&h.journal(&s).await)
    );
}

/// A run that meets a refused detach while it waits to start does not
/// start, and is followed to that refusal, before its `Failed` ending.
#[tokio::test(start_paused = true)]
async fn a_refusal_met_while_waiting_to_start_stops_the_followed_run_before_its_ending() {
    let prepare = Arc::new(Notify::new());
    let (h, refusing) = harness_refusing(
        TestPreparer::new(&["a"], vec![Prepared::Fake(vec![Step::Stall])])
            .gated(Arc::clone(&prepare)),
        observer_detached,
        Refusal::Recoverable,
    );
    let s = session("s1");
    let leaving = h.runtime.attach(&s, Attach::collecting()).await.unwrap();
    let watching = h.runtime.attach(&s, Attach::collecting()).await.unwrap();
    let run = h.runtime.start(on_session("s1", "q")).await.unwrap();
    let followed = h.runtime.follow_run(&run, watching);
    eventually("the run is accepted", || h.runtime.facts(&run).is_some()).await;

    refusing.arm_for_good();
    drop(leaving);
    eventually("the store refused the detach", || {
        refusing.refusals_made() >= 1
    })
    .await;
    prepare.notify_one();
    let record = record_of(&h, run);
    eventually("a refusal stopped the run", || {
        record.refusal_that_stopped_run().is_some()
    })
    .await;
    refusing.arm(0);

    let items = read_to_end(followed).await;

    assert_eq!(
        shape(&items),
        ["observer_attached", "accepted", "stopped by refusal"]
    );
    assert_eq!(h.ended(run).await.run().status, RunStatus::Failed);
}

/// A run that fails on its own while the store refuses its ending for now
/// is followed to its `Failed` ending, given as emitted. No refusal stopped
/// it.
#[tokio::test(start_paused = true)]
async fn a_run_failing_on_its_own_while_the_store_refuses_ends_with_its_emitted_failure() {
    let (h, refusing) = harness_refusing(
        TestPreparer::new(&["a"], vec![Prepared::Fail("no model".to_owned())]),
        run_ending,
        Refusal::Recoverable,
    );
    let watching = h
        .runtime
        .attach(&session("s1"), Attach::collecting())
        .await
        .unwrap();
    refusing.arm_for_good();
    let run = h.runtime.start(on_session("s1", "q")).await.unwrap();

    let items = read_to_end(h.runtime.follow_run(&run, watching)).await;

    assert_eq!(
        shape(&items),
        ["observer_attached", "accepted", "emitted failed"]
    );
    match items.last() {
        Some(FollowedRunItem::Emitted(event)) => match &event.payload {
            SessionEventPayload::Lifecycle(LifecycleEvent::Failed { error, .. }) => {
                assert!(error.contains("no model"), "{error}");
            }
            other => panic!("not Failed: {other:?}"),
        },
        other => panic!("not emitted: {other:?}"),
    }
    refusing.arm(0);
    assert_eq!(h.ended(run).await.run().status, RunStatus::Failed);
}

/// A run whose ending is given up, because a second writer fenced the
/// journal (two writers detected), is followed to the word that its ending
/// was given up.
#[tokio::test(start_paused = true)]
async fn an_ending_given_up_ends_the_followed_run_as_given_up() {
    let (h, refusing) = harness_refusing(
        TestPreparer::new(&["a"], vec![Prepared::Fake(Vec::new())]),
        run_ending,
        Refusal::Conflict,
    );
    let watching = h
        .runtime
        .attach(&session("s1"), Attach::collecting())
        .await
        .unwrap();
    refusing.arm(1);
    let run = h.runtime.start(on_session("s1", "q")).await.unwrap();

    let items = read_to_end(h.runtime.follow_run(&run, watching)).await;

    let shape = shape(&items);
    assert_eq!(
        shape.last().map(String::as_str),
        Some("ending given up"),
        "{shape:?}"
    );
    assert_eq!(count_of(&shape, "finished"), 0, "{shape:?}");
}

/// A follower that still has the run's recorded events unread when the
/// run's ending is given up gives every one of them before the word that
/// the ending was given up, the closing reading recorded before the
/// terminal event was given up included.
#[tokio::test(start_paused = true)]
async fn a_follower_with_events_unread_gives_them_before_the_ending_given_up() {
    let (h, refusing) = harness_refusing(
        TestPreparer::new(&["a"], vec![Prepared::Fake(vec![says("one"), says("two")])]),
        run_ending,
        Refusal::Conflict,
    );
    let watching = h
        .runtime
        .attach(&session("s1"), Attach::collecting())
        .await
        .unwrap();
    refusing.arm(1);
    let run = h.runtime.start(on_session("s1", "q")).await.unwrap();
    let followed = h.runtime.follow_run(&run, watching);
    h.settled(run).await;

    let items = read_to_end(followed).await;

    assert_eq!(
        shape(&items),
        [
            "observer_attached",
            "accepted",
            "started",
            "session_info",
            "text_delta",
            "text_delta",
            "usage",
            "ending given up"
        ]
    );
}

/// A follower that has given every recorded event up to the emitted
/// ending's number, and not yet the closing reading recorded after it, when
/// the run settles with its ending given up gives that reading before the
/// word that the ending was given up.
#[tokio::test(start_paused = true)]
async fn a_follower_gives_the_closing_reading_recorded_past_the_endings_number_before_the_ending_given_up()
 {
    let (h, refusing) = harness_refusing(
        TestPreparer::new(&["a"], vec![Prepared::Fake(vec![says("one"), says("two")])]),
        run_ending,
        Refusal::Conflict,
    );
    let watching = h
        .runtime
        .attach(&session("s1"), Attach::collecting())
        .await
        .unwrap();
    refusing.arm(1);
    let run = h.runtime.start(on_session("s1", "q")).await.unwrap();
    let mut followed = h.runtime.follow_run(&run, watching);
    let mut read = Vec::new();
    for _ in 0..6 {
        let item = tokio::time::timeout(PATIENCE, followed.next())
            .await
            .expect("the follower gives the recorded events")
            .expect("the follower goes on");
        read.push(item);
    }
    h.settled(run).await;
    let ending = record_of(&h, run)
        .emitted_ending()
        .expect("the run decided its ending");
    assert_eq!(
        recorded_numbers(&read).last().copied(),
        ending.newest_recorded_number,
        "the follower has given every recorded event up to the ending's number"
    );

    read.extend(read_to_end(followed).await);

    assert_eq!(
        shape(&read),
        [
            "observer_attached",
            "accepted",
            "started",
            "session_info",
            "text_delta",
            "text_delta",
            "usage",
            "ending given up"
        ]
    );
}

/// A follower that fell more than the journal's live buffer behind when
/// the run's ending is given up gives every recorded event it is behind on,
/// in order and with no gap, before the word that the ending was given up.
#[tokio::test(start_paused = true)]
async fn a_follower_far_behind_gives_every_recorded_event_before_the_ending_given_up() {
    let deltas = LIVE_CAPACITY + 100;
    let steps = (0..deltas).map(|n| says(&n.to_string())).collect();
    let (h, refusing) = harness_refusing(
        TestPreparer::new(&["a"], vec![Prepared::Fake(steps)]),
        run_ending,
        Refusal::Conflict,
    );
    let watching = h
        .runtime
        .attach(&session("s1"), Attach::collecting())
        .await
        .unwrap();
    refusing.arm(1);
    let run = h.runtime.start(on_session("s1", "q")).await.unwrap();
    let followed = h.runtime.follow_run(&run, watching);
    h.settled(run).await;

    let items = read_to_end(followed).await;

    let shape = shape(&items);
    assert_eq!(count_of(&shape, "text_delta"), deltas);
    assert!(!shape.iter().any(|name| name == "gap"), "no gap");
    assert_eq!(
        shape.last().map(String::as_str),
        Some("ending given up"),
        "{:?}",
        &shape[shape.len() - 3..]
    );
    let numbers = recorded_numbers(&items);
    assert_eq!(numbers.first(), Some(&SequenceNumber::FIRST));
    assert!(
        numbers.windows(2).all(|pair| pair[1] == pair[0].next()),
        "the recorded events come in order"
    );
}

/// A closing reading the store refuses for good leaves the run's ending
/// unavailable: the follower ends with word of it after the recorded events
/// before the refusal, without waiting for the terminal event, held at a
/// gate.
#[tokio::test(start_paused = true)]
async fn a_closing_reading_refused_for_good_ends_the_follower_as_unavailable() {
    let gate = Arc::new(Notify::new());
    let (h, refusing) = harness_holding_and_refusing(
        TestPreparer::new(&["a"], vec![Prepared::Fake(Vec::new())]),
        usage_reading_or_ending,
        &gate,
        usage_reading,
        Refusal::FailedRequest,
    );
    let watching = h
        .runtime
        .attach(&session("s1"), Attach::collecting())
        .await
        .unwrap();
    refusing.arm(1);
    let run = h.runtime.start(on_session("s1", "q")).await.unwrap();
    let followed = tokio::spawn(read_to_end(h.runtime.follow_run(&run, watching)));
    let record = record_of(&h, run);
    eventually("the run has decided its ending", || {
        record.emitted_ending().is_some()
    })
    .await;
    // Lets the run's task reach its closing reading's append, held at the
    // gate.
    tokio::time::sleep(Duration::from_millis(1)).await;

    gate.notify_one();
    let items = followed.await.unwrap();

    assert_eq!(refusing.refusals_made(), 1);
    assert_eq!(
        shape(&items),
        [
            "observer_attached",
            "accepted",
            "started",
            "session_info",
            "ending unavailable"
        ]
    );
    match items.last() {
        Some(FollowedRunItem::EndingUnavailable(refusal)) => {
            assert!(!refusal.can_land_later(), "{refusal}");
        }
        other => panic!("not the ending unavailable: {other:?}"),
    }
    gate.notify_one();
}

/// A terminal event the store refuses for good, when the journal is not
/// fenced (two writers detected), leaves the run's ending unavailable: the
/// follower ends with word of it after the closing reading recorded before
/// it.
#[tokio::test(start_paused = true)]
async fn a_terminal_event_refused_for_good_ends_the_follower_as_unavailable() {
    let (h, refusing) = harness_refusing(
        TestPreparer::new(&["a"], vec![Prepared::Fake(Vec::new())]),
        run_ending,
        Refusal::FailedRequest,
    );
    let watching = h
        .runtime
        .attach(&session("s1"), Attach::collecting())
        .await
        .unwrap();
    refusing.arm(1);
    let run = h.runtime.start(on_session("s1", "q")).await.unwrap();

    let items = read_to_end(h.runtime.follow_run(&run, watching)).await;

    assert_eq!(
        shape(&items),
        [
            "observer_attached",
            "accepted",
            "started",
            "session_info",
            "usage",
            "ending unavailable"
        ]
    );
}

/// A follower that wakes to the refusal of its run's ending and to the
/// run's recorded terminal event at once does not give the terminal event:
/// an entry past the refusal's number is held back, as for a refusal that
/// stopped the run, and the follower ends with the ending unavailable.
#[tokio::test(start_paused = true)]
async fn a_recorded_ending_ready_with_its_refusal_does_not_end_the_follower_normally() {
    let gate = Arc::new(Notify::new());
    let (h, refusing) = harness_holding_and_refusing(
        TestPreparer::new(&["a"], vec![Prepared::Fake(Vec::new())]),
        usage_reading,
        &gate,
        usage_reading,
        Refusal::FailedRequest,
    );
    let watching = h
        .runtime
        .attach(&session("s1"), Attach::collecting())
        .await
        .unwrap();
    refusing.arm(1);
    let run = h.runtime.start(on_session("s1", "q")).await.unwrap();
    let mut followed = h.runtime.follow_run(&run, watching);
    let mut read = Vec::new();
    loop {
        let item = tokio::time::timeout(PATIENCE, followed.next())
            .await
            .expect("an item arrives in time")
            .expect("the follower goes on");
        let opened = shape(std::slice::from_ref(&item)) == ["session_info"];
        read.push(item);
        if opened {
            break;
        }
    }
    // The follower waits, with nothing ready, while the closing reading is
    // held at the gate.
    assert!(
        tokio::time::timeout(Duration::from_millis(1), followed.next())
            .await
            .is_err()
    );

    gate.notify_one();
    h.ended(run).await;
    assert!(record_of(&h, run).refusal_of_ending().is_some());
    assert_eq!(
        kind(h.journal(&session("s1")).await.last().unwrap()),
        "finished"
    );
    read.extend(read_to_end(followed).await);

    assert_eq!(
        shape(&read),
        [
            "observer_attached",
            "accepted",
            "started",
            "session_info",
            "ending unavailable"
        ]
    );
}

/// A refusal that stops the run while the follower waits comes before the
/// run's recorded ending, even when the ending is ready at the same wake.
#[tokio::test(start_paused = true)]
async fn a_refusal_comes_before_a_recorded_ending_ready_at_the_same_wake() {
    let prepare = Arc::new(Notify::new());
    let (h, refusing) = harness_refusing(
        TestPreparer::new(&["a"], vec![Prepared::Fake(vec![Step::Stall])])
            .gated(Arc::clone(&prepare)),
        run_started,
        Refusal::FailedRequest,
    );
    let watching = h
        .runtime
        .attach(&session("s1"), Attach::collecting())
        .await
        .unwrap();
    refusing.arm(1);
    let run = h.runtime.start(on_session("s1", "q")).await.unwrap();
    eventually("the run is accepted", || h.runtime.facts(&run).is_some()).await;
    let mut followed = h.runtime.follow_run(&run, watching);
    let mut read = Vec::new();
    for _ in 0..2 {
        let item = tokio::time::timeout(PATIENCE, followed.next())
            .await
            .expect("the follower gives the recorded events")
            .expect("the follower goes on");
        read.push(item);
    }
    assert_eq!(shape(&read), ["observer_attached", "accepted"]);
    assert!(
        tokio::time::timeout(Duration::from_millis(1), followed.next())
            .await
            .is_err(),
        "the follower waits"
    );

    prepare.notify_one();
    h.ended(run).await;

    assert_eq!(shape(&read_to_end(followed).await), ["stopped by refusal"]);
}

/// A refused try sent before the run decided its ending does not arm the
/// fallback: a detach is refused once and then lands while the run is
/// live, and the follower then waits for the run's terminal event, held at
/// a gate, rather than giving it as emitted.
#[tokio::test(start_paused = true)]
async fn a_refused_try_before_the_ending_does_not_arm_the_fallback() {
    let go = Arc::new(Notify::new());
    let gate = Arc::new(Notify::new());
    let (h, refusing) = harness_holding_and_refusing(
        TestPreparer::new(
            &["a"],
            vec![Prepared::Fake(vec![Step::Wait(Arc::clone(&go))])],
        ),
        run_ending,
        &gate,
        observer_detached,
        Refusal::Recoverable,
    );
    let s = session("s1");
    let leaving = h.runtime.attach(&s, Attach::collecting()).await.unwrap();
    let watching = h.runtime.attach(&s, Attach::collecting()).await.unwrap();
    let run = h.runtime.start(on_session("s1", "q")).await.unwrap();
    let followed = tokio::spawn(read_to_end(h.runtime.follow_run(&run, watching)));
    eventually("the run is running", || {
        h.runtime
            .facts(&run)
            .is_some_and(|facts| facts.run().status == RunStatus::Running)
    })
    .await;

    refusing.arm(1);
    drop(leaving);
    let record = record_of(&h, run);
    eventually("the store refused the detach", || {
        refusing.refusals_made() == 1
    })
    .await;
    // Long enough for the detach's next try, which the store takes.
    tokio::time::sleep(RETRY_FIRST_WAIT * 2).await;
    go.notify_one();
    eventually("the run has decided its ending", || {
        record.emitted_ending().is_some()
    })
    .await;
    tokio::time::sleep(Duration::from_secs(1)).await;

    assert!(
        !followed.is_finished(),
        "the follower waits for the terminal event"
    );
    gate.notify_one();
    let items = followed.await.unwrap();
    let shape = shape(&items);
    assert_eq!(
        shape.last().map(String::as_str),
        Some("finished"),
        "{shape:?}"
    );
    assert!(emitted_ids(&items).is_empty(), "{shape:?}");
    assert_eq!(count_of(&shape, "observer_detached"), 1, "{shape:?}");
}

/// A refused try of an event that is tried once does not arm the fallback.
/// An attach counted before the run decides its ending is refused for now
/// while the follower listens. The follower then waits for the run's
/// terminal event rather than giving the ending as emitted, while the
/// closing reading is held at a gate.
#[tokio::test(start_paused = true)]
async fn a_refused_attach_does_not_arm_the_fallback() {
    let go = Arc::new(Notify::new());
    let gate = Arc::new(Notify::new());
    let (h, refusing) = harness_holding_and_refusing(
        TestPreparer::new(
            &["a"],
            vec![Prepared::Fake(vec![
                says("hello"),
                Step::Wait(Arc::clone(&go)),
            ])],
        ),
        attach_or_usage_reading,
        &gate,
        observer_attached,
        Refusal::Recoverable,
    );
    let s = session("s1");
    // A permit for the follower's own attach, which the gate holds too.
    gate.notify_one();
    let watching = h.runtime.attach(&s, Attach::collecting()).await.unwrap();
    let run = h.runtime.start(on_session("s1", "q")).await.unwrap();
    let followed = tokio::spawn(read_to_end(h.runtime.follow_run(&run, watching)));
    eventually("the run is running", || {
        h.runtime
            .facts(&run)
            .is_some_and(|facts| facts.run().status == RunStatus::Running)
    })
    .await;
    // Lets the run record what it says before it waits.
    tokio::time::sleep(Duration::from_millis(1)).await;

    refusing.arm(1);
    let attaching = tokio::spawn({
        let runtime = Arc::clone(&h.runtime);
        let s = s.clone();
        async move { runtime.attach(&s, Attach::collecting()).await }
    });
    // Lets the attach count its write, which the run's ending then waits
    // for, and reach the gate.
    tokio::time::sleep(Duration::from_millis(1)).await;
    go.notify_one();
    let record = record_of(&h, run);
    eventually("the run has decided its ending", || {
        record.emitted_ending().is_some()
    })
    .await;
    // Lets the follower see the emitted ending and start to listen.
    tokio::time::sleep(Duration::from_millis(1)).await;

    gate.notify_one();
    match attaching.await.unwrap() {
        Err(AttachError::Store(refusal)) => assert!(refusal.can_land_later(), "{refusal}"),
        other => panic!("not refused by the store: {other:?}"),
    }
    tokio::time::sleep(Duration::from_secs(1)).await;
    assert!(
        !followed.is_finished(),
        "the follower waits for the terminal event"
    );
    gate.notify_one();
    let items = followed.await.unwrap();
    let shape = shape(&items);
    assert_eq!(
        shape.last().map(String::as_str),
        Some("finished"),
        "{shape:?}"
    );
    assert!(emitted_ids(&items).is_empty(), "{shape:?}");
}

/// A run whose ending is given up because a second writer fenced its
/// journal (two writers detected) is followed only after it settled, once
/// its session is closed and the subscription's last item says the store
/// cannot be read. A start on the session is refused. The follower gets
/// the run's recorded items in order, from the subscription's first, and
/// ends with word that the ending was given up.
#[tokio::test(start_paused = true)]
async fn a_run_followed_after_its_session_closed_ends_as_given_up() {
    let (h, refusing) = harness_refusing(
        TestPreparer::new(&["a"], vec![Prepared::Fake(vec![says("hello")])]),
        run_ending,
        Refusal::Conflict,
    );
    let s = session("s1");
    let watching = h.runtime.attach(&s, Attach::collecting()).await.unwrap();
    refusing.arm(1);
    let fenced = h.runtime.start(on_session("s1", "q")).await.unwrap();
    h.settled(fenced).await;
    assert!(
        matches!(
            h.runtime.start(on_session("s1", "q")).await,
            Err(StartError::Store(SessionStoreError::Conflict { .. }))
        ),
        "the session is closed"
    );

    let items = read_to_end(h.runtime.follow_run(&fenced, watching)).await;

    assert_eq!(
        shape(&items),
        [
            "observer_attached",
            "accepted",
            "started",
            "session_info",
            "text_delta",
            "usage",
            "ending given up"
        ]
    );
    let numbers = recorded_numbers(&items);
    assert_eq!(numbers.first(), Some(&SequenceNumber::FIRST));
    assert!(
        numbers.windows(2).all(|pair| pair[1] == pair[0].next()),
        "the recorded items come in order"
    );
}

/// Once another writer's append leaves a session's journal fenced (two
/// writers detected), the session is not opened on a new journal for a later
/// attach: it is refused with the conflict as well, and the refused tries
/// of the journal the run was admitted on, which a follower of the run
/// reads, hear of no further try, since nothing more is written.
#[tokio::test(start_paused = true)]
async fn a_runs_journal_hears_no_try_after_a_fence() {
    let h = harness(TestPreparer::new(&["a"], vec![Prepared::Fake(Vec::new())]));
    let s = session("s1");
    let run = h.runtime.start(on_session("s1", "q")).await.unwrap();
    h.ended(run).await;
    let record = record_of(&h, run);

    // A second writer appends to the session, so the journal's next append
    // is refused as a conflict, which fences it.
    let elsewhere = h
        .journals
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
    let fenced_attach = h.runtime.attach(&s, Attach::collecting()).await;
    assert!(
        matches!(
            fenced_attach,
            Err(AttachError::Store(SessionStoreError::Conflict { .. }))
        ),
        "{fenced_attach:?}"
    );
    let mut runs_refusals = record.journal_refusals_from_now();

    let later_attach = h.runtime.attach(&s, Attach::collecting()).await;
    assert!(
        matches!(
            later_attach,
            Err(AttachError::Store(SessionStoreError::Conflict { .. }))
        ),
        "the session is not opened on a new journal: {later_attach:?}"
    );
    assert!(
        tokio::time::timeout(Duration::from_secs(1), runs_refusals.next())
            .await
            .is_err(),
        "the run's journal tries nothing more"
    );
    assert_eq!(
        h.journals.latest(&s).await.unwrap(),
        Some(elsewhere.seq),
        "nothing goes on the stream after the other writer's event"
    );
}

/// A drain while a follower waits on a run that does not stop on its own
/// ends the follower's stream, at the `Cancelled` ending the drain writes
/// for the run.
#[tokio::test(start_paused = true)]
async fn a_drain_ends_a_waiting_follower() {
    let h = harness(TestPreparer::new(
        &["a"],
        vec![Prepared::Fake(vec![Step::Stall])],
    ));
    let watching = h
        .runtime
        .attach(&session("s1"), Attach::collecting())
        .await
        .unwrap();
    let run = h.runtime.start(on_session("s1", "q")).await.unwrap();
    let followed = tokio::spawn(read_to_end(h.runtime.follow_run(&run, watching)));
    eventually("the run is running", || {
        h.runtime
            .facts(&run)
            .is_some_and(|facts| facts.run().status == RunStatus::Running)
    })
    .await;
    assert!(!followed.is_finished(), "the follower waits");

    h.runtime.drain(Duration::from_secs(1)).await;

    let items = followed.await.unwrap();
    let shape = shape(&items);
    assert_eq!(
        shape.last().map(String::as_str),
        Some("cancelled"),
        "{shape:?}"
    );
}

/// A run that meets a refused detach in its second wait before `Started`,
/// the one after its stream opens, does not start: the refusal is kept on
/// its record, and a follower gets it as the refusal that stopped the run.
#[tokio::test(start_paused = true)]
async fn a_refusal_met_after_the_stream_opens_stops_the_followed_run() {
    let opening = Arc::new(Notify::new());
    let (h, refusing) = harness_refusing(
        TestPreparer::new(&["a"], vec![Prepared::Fake(vec![Step::Stall])])
            .opening_gated(Arc::clone(&opening)),
        observer_detached,
        Refusal::Recoverable,
    );
    let s = session("s1");
    let leaving = h.runtime.attach(&s, Attach::collecting()).await.unwrap();
    let watching = h.runtime.attach(&s, Attach::collecting()).await.unwrap();
    let run = h.runtime.start(on_session("s1", "q")).await.unwrap();
    let followed = h.runtime.follow_run(&run, watching);
    eventually("the run's stream is opening, past its first wait", || {
        !h.preparer.attended.lock().unwrap().is_empty()
    })
    .await;

    refusing.arm_for_good();
    drop(leaving);
    eventually("the store refused the detach", || {
        refusing.refusals_made() >= 1
    })
    .await;
    opening.notify_one();
    let record = record_of(&h, run);
    eventually("a refusal stopped the run", || {
        record.refusal_that_stopped_run().is_some()
    })
    .await;

    let items = read_to_end(followed).await;

    assert_eq!(
        shape(&items),
        ["observer_attached", "accepted", "stopped by refusal"]
    );
    let refusal_that_stopped_run = record
        .refusal_that_stopped_run()
        .expect("the refusal is on the run's record");
    assert!(
        refusal_that_stopped_run.refusal.can_land_later(),
        "{}",
        refusal_that_stopped_run.refusal
    );
    refusing.arm(0);
    assert_eq!(h.ended(run).await.run().status, RunStatus::Failed);
    let kinds = kinds(&h.journal(&s).await);
    assert!(!kinds.contains(&"started"), "{kinds:?}");
}

/// The number kept with the refusal that stopped a run is the journal's
/// newest at that refusal. A run meets a refused detach while it waits to
/// start, held at its stream's opening. The detach's next try lands before
/// the run reads the refusal. The run keeps the number from before the
/// detach, and a follower gives the refusal that stopped the run without
/// giving the detach, which landed after it.
#[tokio::test(start_paused = true)]
async fn an_event_landing_after_the_refusal_that_stopped_the_run_is_not_followed() {
    let opening = Arc::new(Notify::new());
    let (h, refusing) = harness_refusing(
        TestPreparer::new(&["a"], vec![Prepared::Fake(vec![Step::Stall])])
            .opening_gated(Arc::clone(&opening)),
        observer_detached,
        Refusal::Recoverable,
    );
    let s = session("s1");
    let leaving = h.runtime.attach(&s, Attach::collecting()).await.unwrap();
    let watching = h.runtime.attach(&s, Attach::collecting()).await.unwrap();
    let run = h.runtime.start(on_session("s1", "q")).await.unwrap();
    let followed = h.runtime.follow_run(&run, watching);
    eventually("the run's stream is opening, past its first wait", || {
        !h.preparer.attended.lock().unwrap().is_empty()
    })
    .await;
    let number_before_detach = h.journal(&s).await.last().map(|event| event.seq);

    refusing.arm(1);
    drop(leaving);
    eventually("the store refused the detach", || {
        refusing.refusals_made() == 1
    })
    .await;
    tokio::time::timeout(PATIENCE, async {
        while !kinds(&h.journal(&s).await).contains(&"observer_detached") {
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
    })
    .await
    .expect("the detach's next try lands");
    opening.notify_one();
    let record = record_of(&h, run);
    eventually("a refusal stopped the run", || {
        record.refusal_that_stopped_run().is_some()
    })
    .await;

    let items = read_to_end(followed).await;

    assert_eq!(
        shape(&items),
        ["observer_attached", "accepted", "stopped by refusal"]
    );
    assert_eq!(
        record
            .refusal_that_stopped_run()
            .expect("the refusal is on the run's record")
            .newest_recorded_number,
        number_before_detach
    );
    assert_eq!(h.ended(run).await.run().status, RunStatus::Failed);
}

/// The fallback to the emitted ending is armed while the follower's
/// subscription always has an item ready. The store refuses the run's
/// ending for now, and another event of the session is recorded before
/// each read of the follower, so its next item is always ready when it
/// looks. The follower still gives the emitted ending.
#[tokio::test(start_paused = true)]
async fn the_fallback_is_armed_while_session_events_keep_coming() {
    let (h, refusing) = harness_refusing(
        TestPreparer::new(&["a"], vec![Prepared::Fake(vec![says("hello")])]),
        usage_reading_or_ending,
        Refusal::Recoverable,
    );
    let s = session("s1");
    let watching = h.runtime.attach(&s, Attach::collecting()).await.unwrap();
    let journal = Arc::clone(
        &h.runtime
            .shared
            .lock_sessions()
            .get(&s)
            .expect("the runtime holds the session")
            .journal,
    );
    refusing.arm_for_good();
    let run = h.runtime.start(on_session("s1", "q")).await.unwrap();
    let mut followed = h.runtime.follow_run(&run, watching);

    let mut items = Vec::new();
    for n in 0..40 {
        journal
            .append(
                None,
                SessionEventPayload::Agent(AgentEvent::single_agent(
                    AgentEventPayload::TextDelta {
                        content: format!("session event {n}"),
                    },
                )),
            )
            .await
            .expect("the store takes a session event");
        tokio::time::sleep(Duration::from_millis(100)).await;
        let item = tokio::time::timeout(PATIENCE, followed.next())
            .await
            .expect("the follower gives an item in time");
        match item {
            Some(item) => items.push(item),
            None => break,
        }
    }

    let shape = shape(&items);
    assert_eq!(
        shape.last().map(String::as_str),
        Some("emitted finished"),
        "{shape:?}"
    );
    refusing.arm(0);
    h.ended(run).await;
}

// ---------------------------------------------------------------------------
// The values on the run's record
// ---------------------------------------------------------------------------

/// One place a run's task stops the run on a refusal: the event refused
/// there, and the agent whose run reaches it.
struct RefusalSite {
    name: &'static str,
    refuses: fn(&SessionEventPayload) -> bool,
    prepared: Prepared,
}

/// Each refusal of one of the run's events that stops the run is kept on
/// its record, with the newest number the journal had given then: the
/// refusal of its `Accepted`, of its `Started`, of the session info its
/// stream opens with, of its output, and of a usage reading. A run whose
/// `Accepted` was refused has no facts, so it gets no emitted ending.
#[tokio::test(start_paused = true)]
async fn each_refusal_that_stops_a_run_is_kept_on_its_record() {
    let sites = [
        RefusalSite {
            name: "accepted",
            refuses: run_accepted,
            prepared: Prepared::Fake(Vec::new()),
        },
        RefusalSite {
            name: "started",
            refuses: run_started,
            prepared: Prepared::Fake(Vec::new()),
        },
        RefusalSite {
            name: "session info",
            refuses: session_info,
            prepared: Prepared::Fake(Vec::new()),
        },
        RefusalSite {
            name: "output",
            refuses: text_delta,
            prepared: Prepared::Fake(vec![says("hello")]),
        },
        RefusalSite {
            name: "usage reading",
            refuses: usage_recorded,
            prepared: Prepared::Described(Fake::single(vec![Step::Bill {
                prompt: 3,
                completion: 2,
            }])),
        },
    ];
    for RefusalSite {
        name: site,
        refuses,
        prepared,
    } in sites
    {
        let (h, refusing) = harness_refusing(
            TestPreparer::new(&["a"], vec![prepared]),
            refuses,
            Refusal::FailedRequest,
        );
        refusing.arm(1);
        let run = h.runtime.start(on_session("s1", "q")).await.unwrap();
        h.settled(run).await;

        let record = record_of(&h, run);
        let refusal_that_stopped_run = record
            .refusal_that_stopped_run()
            .unwrap_or_else(|| panic!("the refusal of the run's {site} is on its record"));
        assert!(
            matches!(
                refusal_that_stopped_run.refusal,
                SessionStoreError::Request { .. }
            ),
            "{site}: {}",
            refusal_that_stopped_run.refusal
        );
        assert_eq!(
            refusal_that_stopped_run.newest_recorded_number,
            number_before_ending(&h.journal(&session("s1")).await),
            "{site}"
        );
        assert_eq!(
            record.emitted_ending().is_some(),
            site != "accepted",
            "{site}: only an accepted run has an emitted ending"
        );
    }
}

/// A run that ends keeps its closing readings and terminal event on its
/// record, as the ending it decided, with the ids they are recorded with
/// and the newest number the journal had given before them. A run that
/// ends with no refusal has none on its record.
#[tokio::test(start_paused = true)]
async fn a_runs_emitted_ending_is_kept_on_its_record() {
    let h = harness(TestPreparer::new(
        &["a"],
        vec![Prepared::Fake(vec![says("hello")])],
    ));
    let run = h.runtime.start(on_session("s1", "q")).await.unwrap();
    h.ended(run).await;

    let record = record_of(&h, run);
    let ending = record
        .emitted_ending()
        .expect("the run's ending is on its record");
    let events = h.journal(&session("s1")).await;
    let recorded_ending: Vec<_> = events[events.len() - 2..]
        .iter()
        .map(|event| event.id)
        .collect();
    let emitted: Vec<_> = ending.events.iter().map(|event| event.id).collect();
    assert_eq!(emitted, recorded_ending);
    assert_eq!(ending.newest_recorded_number, number_before_ending(&events));
    assert!(record.refusal_that_stopped_run().is_none());
}

/// A run a drain abandons keeps the `Cancelled` ending the drain writes for
/// it on its record.
#[tokio::test(start_paused = true)]
async fn an_abandoned_runs_emitted_ending_is_kept_on_its_record() {
    let h = harness(TestPreparer::new(
        &["a"],
        vec![Prepared::Fake(vec![Step::Stall])],
    ));
    let run = h.runtime.start(on_session("s1", "q")).await.unwrap();
    eventually("the run is running", || {
        h.runtime
            .facts(&run)
            .is_some_and(|facts| facts.run().status == RunStatus::Running)
    })
    .await;
    let record = record_of(&h, run);

    h.runtime.drain(Duration::from_secs(1)).await;

    let ending = record
        .emitted_ending()
        .expect("the abandoned run's ending is on its record");
    let recorded = h.journal(&session("s1")).await;
    let terminal = recorded.last().expect("the drain wrote the run's ending");
    assert_eq!(kind(terminal), "cancelled");
    let emitted: Vec<_> = ending.events.iter().map(|event| event.id).collect();
    assert_eq!(emitted, [terminal.id]);
}

/// A run whose ending panics while it is written keeps the ending it
/// decided on its record, and that ending is the one written: each event
/// once, in order, with the id, time and payload the run decided it with,
/// what it billed included.
#[tokio::test(start_paused = true)]
async fn a_panic_while_the_ending_is_written_keeps_the_emitted_ending_on_the_record() {
    let runs = Arc::new(InMemoryRunStore::new());
    let journals = Arc::new(InMemoryJournalStore::new());
    let h = harness_with(
        TestPreparer::new(
            &["a"],
            vec![Prepared::Described(Fake::single(vec![Step::Bill {
                prompt: 100,
                completion: 10,
            }]))],
        ),
        DEFAULT_RETENTION,
        Arc::clone(&runs) as Arc<dyn RunStore>,
        runs,
        Arc::new(PanickingJournalStore::over(&journals)) as Arc<dyn JournalStore>,
        journals,
    );
    let run = h.runtime.start(on_session("s1", "q")).await.unwrap();
    h.ended(run).await;

    let ending = record_of(&h, run)
        .emitted_ending()
        .expect("the run's ending is on its record");
    let recorded = h.journal(&session("s1")).await;
    let decided: Vec<_> = ending
        .events
        .iter()
        .map(|event| {
            (
                event.id,
                event.at,
                serde_json::to_value(&event.payload).unwrap(),
            )
        })
        .collect();
    let written: Vec<_> = recorded[recorded.len() - decided.len()..]
        .iter()
        .map(|event| {
            (
                event.id,
                event.at,
                serde_json::to_value(&event.payload).unwrap(),
            )
        })
        .collect();
    assert_eq!(written, decided);
    let mut ids: Vec<_> = recorded.iter().map(|event| event.id).collect();
    ids.sort_unstable_by_key(ToString::to_string);
    ids.dedup();
    assert_eq!(ids.len(), recorded.len(), "no event is recorded twice");
    assert_eq!(
        kinds(&recorded[recorded.len() - decided.len()..]),
        ["usage", "context_usage", "finished"]
    );
    let billed = tokens(100, 10);
    match &recorded[recorded.len() - decided.len()].payload {
        SessionEventPayload::Agent(AgentEvent {
            payload: AgentEventPayload::Usage { usage, .. },
            ..
        }) => assert_eq!(*usage, billed),
        other => panic!("not the closing Usage reading: {other:?}"),
    }
    match &recorded.last().unwrap().payload {
        SessionEventPayload::Lifecycle(LifecycleEvent::Finished { usage }) => {
            assert_eq!(*usage, billed);
        }
        other => panic!("not Finished: {other:?}"),
    }
}
