//! A journal store that refuses writes: which writes are tried again, which
//! runs do not start, and what each waiter answers.

use super::*;

pub(super) fn session(name: &str) -> SessionId {
    SessionId::new(name).unwrap()
}

/// Whether the given payload is a run's `ClaimsExhausted`, for a refusing
/// store.
fn claims_exhausted(payload: &SessionEventPayload) -> bool {
    matches!(
        payload,
        SessionEventPayload::Lifecycle(LifecycleEvent::ClaimsExhausted)
    )
}

/// Whether the given payload is an observer's detach, for a refusing store.
pub(super) fn observer_detached(payload: &SessionEventPayload) -> bool {
    matches!(
        payload,
        SessionEventPayload::Lifecycle(LifecycleEvent::ObserverDetached { .. })
    )
}

/// Whether the given payload is a run's `Started`, for a refusing store.
pub(super) fn run_started(payload: &SessionEventPayload) -> bool {
    matches!(
        payload,
        SessionEventPayload::Lifecycle(LifecycleEvent::Started { .. })
    )
}

/// The place of the first event of the given kind in the given kinds.
fn place_of(kinds: &[&str], kind: &str) -> usize {
    kinds
        .iter()
        .position(|each| *each == kind)
        .unwrap_or_else(|| panic!("no `{kind}` in {kinds:?}"))
}

/// A claimant that leaves while the store refuses the run's
/// `ClaimsExhausted` stops the run all the same. The detach lands, the
/// `ClaimsExhausted` is written again until the store takes it, and they
/// land in order, before the stop and the run's ending.
#[tokio::test(start_paused = true)]
async fn a_refused_claims_exhausted_is_written_until_it_lands_in_order() {
    let (h, refusing) = harness_refusing(
        TestPreparer::new(&["a"], vec![Prepared::Fake(vec![Step::Stall])]),
        claims_exhausted,
        Refusal::Recoverable,
    );
    let s = session("s1");
    let claimant = h
        .runtime
        .attach(&s, Attach::claiming(ClaimToken::mint()))
        .await
        .unwrap();
    let run = h.runtime.start(on_session("s1", "q")).await.unwrap();
    eventually("the run is running", || {
        h.runtime
            .facts(&run)
            .is_some_and(|facts| facts.run().status == RunStatus::Running)
    })
    .await;

    refusing.arm_for_good();
    drop(claimant);
    eventually(
        "the store refused the run's ClaimsExhausted three times",
        || refusing.refusals_made() >= 3,
    )
    .await;
    let while_refused = kinds(&h.journal(&s).await);
    assert!(
        while_refused.contains(&"observer_detached"),
        "{while_refused:?}"
    );
    assert!(
        !while_refused.contains(&"claims_exhausted"),
        "{while_refused:?}"
    );

    refusing.arm(0);
    let facts = h.ended(run).await;
    assert_eq!(facts.run().status, RunStatus::Cancelled);
    let kinds = kinds(&h.journal(&s).await);
    let detached = place_of(&kinds, "observer_detached");
    let exhausted = place_of(&kinds, "claims_exhausted");
    let stop = place_of(&kinds, "stop_requested");
    let cancelled = place_of(&kinds, "cancelled");
    assert!(
        detached < exhausted && exhausted < stop && stop < cancelled,
        "{kinds:?}"
    );
}

/// A `StopRequested` refused by a journal fenced (two writers detected) is
/// not tried again: the stop answers that it is given up, with the conflict.
#[tokio::test(start_paused = true)]
async fn a_fenced_stop_requested_is_given_up_and_the_stop_says_so() {
    let (h, refusing) = harness_refusing(
        TestPreparer::new(&["a"], vec![Prepared::Fake(vec![Step::Stall])]),
        stop_requested,
        Refusal::Conflict,
    );
    let run = h.runtime.start(on_session("s1", "q")).await.unwrap();
    eventually("the run is running", || {
        h.runtime
            .facts(&run)
            .is_some_and(|facts| facts.run().status == RunStatus::Running)
    })
    .await;
    refusing.arm(1);

    let outcome = h
        .runtime
        .stop(&run, CancelCause::External, None)
        .await
        .unwrap();

    match outcome {
        StopOutcome::StopGivenUp {
            refusal: Some(refusal),
        } => assert!(!refusal.can_land_later(), "{refusal}"),
        other => panic!("not StopGivenUp: {other:?}"),
    }
    h.settled(run).await;
    assert_eq!(refusing.refusals_made(), 1, "the stop was not tried again");
}

/// A run whose `Started` the store refuses does not start. It writes a
/// `Failed` ending without `Started`, and its emitted ending is the one
/// recorded. What a follower of the run reads is in `tests/follow.rs`.
#[tokio::test(start_paused = true)]
async fn a_run_whose_started_is_refused_ends_failed_without_started() {
    let (h, refusing) = harness_refusing(
        TestPreparer::new(&["a"], vec![Prepared::Fake(vec![Step::Stall])]),
        run_started,
        Refusal::FailedRequest,
    );
    let s = session("s1");
    refusing.arm(1);

    let run = h.runtime.start(on_session("s1", "q")).await.unwrap();
    let facts = h.ended(run).await;

    assert_eq!(facts.run().status, RunStatus::Failed);
    let events = h.journal(&s).await;
    assert!(!kinds(&events).contains(&"started"), "{:?}", kinds(&events));
    match last_lifecycle(&events) {
        LifecycleEvent::Failed { error, .. } => {
            assert!(error.contains("refused"), "{error}");
        }
        other => panic!("not Failed: {other:?}"),
    }
    let emitted_ending = h
        .runtime
        .shared
        .run(&run)
        .and_then(|record| record.emitted_ending())
        .expect("the run's record holds its emitted ending");
    let recorded_ending = events.last().expect("the run's ending was recorded");
    assert_eq!(
        emitted_ending.events.last().map(|event| event.id),
        Some(recorded_ending.id),
        "the ending was emitted before it was recorded, with the id it is recorded with"
    );
}

/// A run whose `Started` waits in line behind a detach the store refuses
/// does not start, even though the detach lands right after: it ends
/// `Failed` without `Started`, after the detach.
#[tokio::test(start_paused = true)]
async fn a_run_behind_a_refused_write_does_not_start_even_when_the_write_lands_after() {
    let prepare = Arc::new(Notify::new());
    let (h, refusing) = harness_refusing(
        TestPreparer::new(&["a"], vec![Prepared::Fake(vec![Step::Stall])])
            .gated(Arc::clone(&prepare)),
        observer_detached,
        Refusal::Recoverable,
    );
    let s = session("s1");
    let collector = h.runtime.attach(&s, Attach::collecting()).await.unwrap();
    let run = h.runtime.start(on_session("s1", "q")).await.unwrap();
    eventually("the run is accepted", || h.runtime.facts(&run).is_some()).await;

    refusing.arm_for_good();
    drop(collector);
    eventually("the store refused the detach", || {
        refusing.refusals_made() >= 1
    })
    .await;
    prepare.notify_one();
    eventually("the store refused the detach again", || {
        refusing.refusals_made() >= 2
    })
    .await;
    refusing.arm(0);

    let facts = h.ended(run).await;
    assert_eq!(facts.run().status, RunStatus::Failed);
    let kinds = kinds(&h.journal(&s).await);
    assert!(!kinds.contains(&"started"), "{kinds:?}");
    assert!(
        place_of(&kinds, "observer_detached") < place_of(&kinds, "failed"),
        "{kinds:?}"
    );
}

/// A stop of a run whose stream has ended, while the store refuses the
/// run's ending, answers that the ending is not recorded yet. The stop
/// starts after the first refusal, so it hears of the next try's, within
/// one retry interval.
#[tokio::test(start_paused = true)]
async fn a_late_stop_hears_the_next_refusal_within_one_retry_interval() {
    let (h, refusing) = harness_refusing(
        TestPreparer::new(&["a"], vec![Prepared::Fake(Vec::new())]),
        run_ending,
        Refusal::Recoverable,
    );
    refusing.arm_for_good();
    let run = h.runtime.start(on_session("s1", "q")).await.unwrap();
    eventually("the store refused the run's ending", || {
        refusing.refusals_made() >= 1
    })
    .await;

    let asked_at = tokio::time::Instant::now();
    let outcome = h
        .runtime
        .stop(&run, CancelCause::External, None)
        .await
        .unwrap();

    assert!(
        asked_at.elapsed() <= RETRY_LONGEST_WAIT,
        "{:?}",
        asked_at.elapsed()
    );
    match outcome {
        StopOutcome::EndingNotRecorded {
            refusal: Some(refusal),
        } => assert!(refusal.can_land_later(), "{refusal}"),
        other => panic!("not EndingNotRecorded: {other:?}"),
    }
    refusing.arm(0);
    assert_eq!(h.ended(run).await.run().status, RunStatus::Finished);
}

/// A stop the run took whose `StopRequested` is not recorded when a drain
/// lets the run go answers that the stop is not recorded yet.
#[tokio::test(start_paused = true)]
async fn a_stop_unrecorded_when_a_drain_lets_the_run_go_is_not_recorded() {
    let gate = Arc::new(Notify::new());
    let h = super::observe::harness_gating(
        TestPreparer::new(&["a"], vec![Prepared::Fake(vec![Step::Stall])]),
        DEFAULT_RETENTION,
        &gate,
        stop_requested,
    );
    let run = h.runtime.start(on_session("s1", "q")).await.unwrap();
    eventually("the run is running", || {
        h.runtime
            .facts(&run)
            .is_some_and(|facts| facts.run().status == RunStatus::Running)
    })
    .await;

    let stop = tokio::spawn({
        let runtime = Arc::clone(&h.runtime);
        async move { runtime.stop(&run, CancelCause::External, None).await }
    });
    tokio::task::yield_now().await;
    h.runtime.drain(Duration::ZERO).await;

    match stop.await.unwrap().unwrap() {
        StopOutcome::StopNotRecorded { refusal: None } => {}
        other => panic!("not StopNotRecorded: {other:?}"),
    }
    gate.notify_waiters();
}

/// An attach that waits in line behind a detach the store refuses is
/// refused at once, with the store's refusal, rather than waiting for the
/// detach to land.
#[tokio::test(start_paused = true)]
async fn an_attach_behind_a_refused_detach_is_refused_at_once() {
    let (h, refusing) = harness_refusing(
        TestPreparer::new(&["a"], vec![]),
        observer_detached,
        Refusal::Recoverable,
    );
    let s = session("s1");
    let first = h.runtime.attach(&s, Attach::collecting()).await.unwrap();
    let second = h.runtime.attach(&s, Attach::collecting()).await.unwrap();
    refusing.arm_for_good();
    drop(first);
    eventually("the store refused the detach", || {
        refusing.refusals_made() >= 1
    })
    .await;

    let asked_at = tokio::time::Instant::now();
    match h.runtime.attach(&s, Attach::collecting()).await {
        Err(AttachError::BehindRefusedWrite { refusal }) => {
            assert!(refusal.can_land_later(), "{refusal}");
        }
        other => panic!("not refused behind the detach: {other:?}"),
    }
    assert!(asked_at.elapsed() <= RETRY_LONGEST_WAIT);
    refusing.arm(0);
    drop(second);
}

/// A `StopRequested` refused with a refusal no later try can get through
/// is given up after its one try, and the stop answers that it is given up.
#[tokio::test(start_paused = true)]
async fn a_stop_requested_refused_for_good_is_given_up_and_the_stop_says_so() {
    let (h, refusing) = harness_refusing(
        TestPreparer::new(&["a"], vec![Prepared::Fake(vec![Step::Stall])]),
        stop_requested,
        Refusal::FailedRequest,
    );
    let run = h.runtime.start(on_session("s1", "q")).await.unwrap();
    eventually("the run is running", || {
        h.runtime
            .facts(&run)
            .is_some_and(|facts| facts.run().status == RunStatus::Running)
    })
    .await;
    refusing.arm_for_good();

    let outcome = h
        .runtime
        .stop(&run, CancelCause::External, None)
        .await
        .unwrap();

    match outcome {
        StopOutcome::StopGivenUp {
            refusal: Some(refusal),
        } => assert!(!refusal.can_land_later(), "{refusal}"),
        other => panic!("not StopGivenUp: {other:?}"),
    }
    refusing.arm(0);
    assert_eq!(h.ended(run).await.run().status, RunStatus::Cancelled);
    assert_eq!(refusing.refusals_made(), 1, "the stop was not tried again");
}

/// A run's ending refused with a refusal no later try can get through is
/// given up after its one try: the run settles without an ending in its
/// facts, and a stop then answers that the ending is given up.
#[tokio::test(start_paused = true)]
async fn an_ending_refused_for_good_is_given_up_and_the_stop_says_so() {
    let (h, refusing) = harness_refusing(
        TestPreparer::new(&["a"], vec![Prepared::Fake(Vec::new())]),
        run_ending,
        Refusal::FailedRequest,
    );
    refusing.arm_for_good();
    let run = h.runtime.start(on_session("s1", "q")).await.unwrap();

    let facts = h.ended(run).await;
    assert!(
        !facts.run().status.is_terminal(),
        "{:?}",
        facts.run().status
    );
    assert_eq!(
        refusing.refusals_made(),
        1,
        "the ending was not tried again"
    );

    match h
        .runtime
        .stop(&run, CancelCause::External, None)
        .await
        .unwrap()
    {
        StopOutcome::EndingGivenUp { .. } => {}
        other => panic!("not EndingGivenUp: {other:?}"),
    }
}

/// Whether the given payload is a run's closing `Usage` reading, for a
/// refusing store.
pub(super) fn usage_reading(payload: &SessionEventPayload) -> bool {
    matches!(
        payload,
        SessionEventPayload::Agent(AgentEvent {
            payload: AgentEventPayload::Usage { .. },
            ..
        })
    )
}

/// A closing reading given up for a refusal that is not a fence (two
/// writers detected) leaves the terminal event to write: the run still ends
/// with its ending on the record.
#[tokio::test(start_paused = true)]
async fn a_closing_reading_given_up_still_lets_the_ending_land() {
    let (h, refusing) = harness_refusing(
        TestPreparer::new(&["a"], vec![Prepared::Fake(Vec::new())]),
        usage_reading,
        Refusal::FailedRequest,
    );
    refusing.arm(1);
    let run = h.runtime.start(on_session("s1", "q")).await.unwrap();

    let facts = h.ended(run).await;

    assert_eq!(facts.run().status, RunStatus::Finished);
    assert_eq!(refusing.refusals_made(), 1);
    let kinds = kinds(&h.journal(&session("s1")).await);
    assert!(!kinds.contains(&"usage"), "{kinds:?}");
    assert_eq!(kinds.last(), Some(&"finished"), "{kinds:?}");
}

/// An attach to a session whose live run's ending the store keeps
/// refusing is not refused: the ending does not wait in the session's line,
/// so it holds up no attach.
#[tokio::test(start_paused = true)]
async fn an_attach_while_a_live_runs_ending_is_refused_is_not_refused() {
    let (h, refusing) = harness_refusing(
        TestPreparer::new(&["a"], vec![Prepared::Fake(Vec::new())]),
        run_ending,
        Refusal::Recoverable,
    );
    refusing.arm_for_good();
    let run = h.runtime.start(on_session("s1", "q")).await.unwrap();
    eventually("the store refused the run's ending twice", || {
        refusing.refusals_made() >= 2
    })
    .await;

    let attached = h.runtime.attach(&session("s1"), Attach::collecting()).await;

    assert!(attached.is_ok(), "{:?}", attached.err());
    refusing.arm(0);
    assert_eq!(h.ended(run).await.run().status, RunStatus::Finished);
}

/// A subscriber that has not read the old journal's items when its session
/// is reopened after a fence (two writers detected) still reads them, then
/// the other writer's event and the next run's events from the new journal:
/// every number from its own attach to the next run's ending, in order,
/// with no gap. The fence comes from a refused attach, which the journal
/// tries once, so nothing is given up and the session is not closed.
#[tokio::test(start_paused = true)]
async fn a_reopened_session_hands_on_the_old_journals_unread_items() {
    let (h, refusing) = harness_refusing(
        TestPreparer::new(
            &["a"],
            vec![Prepared::Fake(Vec::new()), Prepared::Fake(Vec::new())],
        ),
        super::observe::observer_attached,
        Refusal::Conflict,
    );
    let s = session("s1");
    let mut watching = h.runtime.attach(&s, Attach::collecting()).await.unwrap();
    let fenced = h.runtime.start(on_session("s1", "q")).await.unwrap();
    h.ended(fenced).await;
    refusing.arm(1);
    assert!(
        h.runtime.attach(&s, Attach::collecting()).await.is_err(),
        "a second writer fences the journal under the attach"
    );
    let next = h.runtime.start(on_session("s1", "q")).await.unwrap();
    h.ended(next).await;

    let mut read = Vec::new();
    tokio::time::timeout(PATIENCE, async {
        while let Some(item) = watching.next().await {
            let JournalItem::Recorded(event) = item else {
                panic!("not a recorded event: {item:?}");
            };
            let ends_next_run = event.run_id == Some(next) && event.ends_run();
            read.push(event);
            if ends_next_run {
                return;
            }
        }
        panic!("the subscription ended before the next run's ending");
    })
    .await
    .expect("the subscriber reads the next run's ending");

    let numbers: Vec<u64> = read.iter().map(|event| event.seq.get()).collect();
    let expected: Vec<u64> = (1..=u64::try_from(numbers.len()).unwrap()).collect();
    assert_eq!(numbers, expected, "every number, in order, with no gap");
    let last_of_fenced = read
        .iter()
        .rposition(|event| event.run_id == Some(fenced))
        .expect("the fenced run's events");
    let first_of_next = read
        .iter()
        .position(|event| event.run_id == Some(next))
        .expect("the next run's events");
    assert!(last_of_fenced < first_of_next, "{:?}", kinds(&read));
    assert!(
        read[last_of_fenced..first_of_next]
            .iter()
            .any(|event| event.run_id.is_none() && kind(event) == "text_delta"),
        "the other writer's event comes between: {:?}",
        kinds(&read)
    );
}

/// Every item of the given subscription until it ends.
async fn read_until_the_end(mut subscription: Subscription) -> Vec<JournalItem> {
    tokio::time::timeout(PATIENCE, async {
        let mut read = Vec::new();
        while let Some(item) = subscription.next().await {
            read.push(item);
        }
        read
    })
    .await
    .expect("the subscription ends")
}

/// The kind of each recorded item, and `store_unreadable` for word that the
/// store cannot be read.
fn item_kinds(items: &[JournalItem]) -> Vec<&'static str> {
    items
        .iter()
        .map(|item| match item {
            JournalItem::Recorded(event) => kind(event),
            JournalItem::StoreUnreadable { .. } => "store_unreadable",
            JournalItem::Gap { .. } => "gap",
            JournalItem::Unknown { .. } => "unknown",
        })
        .collect()
}

/// Checks that the given session takes no attach of either kind and no
/// start, each refused with a store request failure.
async fn assert_closed(h: &Harness, s: &SessionId) {
    for how in [Attach::claiming(ClaimToken::mint()), Attach::collecting()] {
        match h.runtime.attach(s, how).await {
            Err(AttachError::Store(SessionStoreError::Request { .. })) => {}
            other => panic!("the attach was not refused by the store: {:?}", other.err()),
        }
    }
    match h.runtime.start(on_session(s.as_ref(), "q")).await {
        Err(StartError::Store(SessionStoreError::Request { .. })) => {}
        other => panic!("the start was not refused by the store: {other:?}"),
    }
}

/// A claim holder's detach is given up, so the session's stream will never
/// hold it. The session is closed for the rest of the process: a later
/// attach, claiming or not, and a start are refused with the store's
/// refusal, and an open subscription ends with word that the store cannot
/// be read, after the events recorded before the close.
#[tokio::test(start_paused = true)]
async fn a_given_up_detach_closes_the_session() {
    let (h, refusing) = harness_refusing(
        TestPreparer::new(&["a"], vec![Prepared::Fake(Vec::new())]),
        observer_detached,
        Refusal::FailedRequest,
    );
    let s = session("s1");
    let watching = h.runtime.attach(&s, Attach::collecting()).await.unwrap();
    let holder = h
        .runtime
        .attach(&s, Attach::claiming(ClaimToken::mint()))
        .await
        .unwrap();
    refusing.arm(1);

    holder.detach().await;

    assert_eq!(refusing.refusals_made(), 1);
    assert_eq!(
        item_kinds(&read_until_the_end(watching).await),
        ["observer_attached", "observer_attached", "store_unreadable"]
    );
    assert_closed(&h, &s).await;
    assert_eq!(
        kinds(&h.journal(&s).await),
        ["observer_attached", "observer_attached"],
        "nothing is written after the close"
    );
}

/// A run's ending is given up, so the session is closed as for a given-up
/// detach. An open subscription ends once the run settles, after the run's
/// recorded events.
#[tokio::test(start_paused = true)]
async fn a_given_up_run_ending_closes_the_session() {
    let (h, refusing) = harness_refusing(
        TestPreparer::new(&["a"], vec![Prepared::Fake(Vec::new())]),
        run_ending,
        Refusal::FailedRequest,
    );
    let s = session("s1");
    let watching = h.runtime.attach(&s, Attach::collecting()).await.unwrap();
    refusing.arm(1);
    let run = h.runtime.start(on_session("s1", "q")).await.unwrap();
    h.settled(run).await;

    let read = item_kinds(&read_until_the_end(watching).await);
    assert_eq!(read.first(), Some(&"observer_attached"), "{read:?}");
    assert_eq!(read.last(), Some(&"store_unreadable"), "{read:?}");
    assert!(read.contains(&"started"), "{read:?}");
    assert!(!read.contains(&"finished"), "{read:?}");
    assert_closed(&h, &s).await;
}

/// An attach the store refuses is tried once and has not happened, so
/// nothing is given up: the session stays open, and the next attach and
/// start go ahead.
#[tokio::test(start_paused = true)]
async fn a_refused_attach_leaves_the_session_open() {
    let (h, refusing) = harness_refusing(
        TestPreparer::new(&["a"], vec![Prepared::Fake(Vec::new())]),
        super::observe::observer_attached,
        Refusal::FailedRequest,
    );
    let s = session("s1");
    refusing.arm(1);
    match h
        .runtime
        .attach(&s, Attach::claiming(ClaimToken::mint()))
        .await
    {
        Err(AttachError::Store(SessionStoreError::Request { .. })) => {}
        other => panic!("the attach was not refused by the store: {:?}", other.err()),
    }

    let claimant = h
        .runtime
        .attach(&s, Attach::claiming(ClaimToken::mint()))
        .await
        .expect("the session is open");
    claimant.detach().await;
    let run = h.runtime.start(on_session("s1", "q")).await.unwrap();
    assert_eq!(h.ended(run).await.run().status, RunStatus::Finished);
}

/// A detach refused by a journal fenced (two writers detected) is given
/// up, so the fenced session is closed and not reopened: a start is
/// refused with the conflict, and the session keeps its fenced journal.
#[tokio::test(start_paused = true)]
async fn a_fenced_session_with_a_given_up_detach_is_not_reopened() {
    let (h, refusing) = harness_refusing(
        TestPreparer::new(&["a"], vec![Prepared::Fake(Vec::new())]),
        observer_detached,
        Refusal::Conflict,
    );
    let s = session("s1");
    let watching = h.runtime.attach(&s, Attach::collecting()).await.unwrap();
    let holder = h.runtime.attach(&s, Attach::collecting()).await.unwrap();
    refusing.arm(1);
    holder.detach().await;
    assert_eq!(refusing.refusals_made(), 1);

    match h.runtime.start(on_session("s1", "q")).await {
        Err(StartError::Store(SessionStoreError::Conflict { .. })) => {}
        other => panic!("the start was not refused with the conflict: {other:?}"),
    }
    let record = h
        .runtime
        .shared
        .lock_sessions()
        .get(&s)
        .cloned()
        .expect("the watcher keeps the session held");
    assert!(record.journal.is_fenced(), "the session was not reopened");
    let read = item_kinds(&read_until_the_end(watching).await);
    assert_eq!(read.last(), Some(&"store_unreadable"), "{read:?}");
}
