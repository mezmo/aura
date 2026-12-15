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
/// stays owed: the stop answers with the store's error, the session's
/// writer tries the event every 5s, and it lands once the store takes it,
/// before the run's ending.
#[tokio::test(start_paused = true)]
async fn a_stop_requested_refused_for_good_answers_the_stores_error_and_lands_after() {
    let (h, refusing) = harness_refusing(
        TestPreparer::new(&["a"], vec![Prepared::Fake(vec![Step::Stall])]),
        stop_requested,
        Refusal::FailedRequest,
    );
    let s = session("s1");
    let run = h.runtime.start(on_session("s1", "q")).await.unwrap();
    eventually("the run is running", || {
        h.runtime
            .facts(&run)
            .is_some_and(|facts| facts.run().status == RunStatus::Running)
    })
    .await;
    refusing.arm_for_good();

    match h.runtime.stop(&run, CancelCause::External, None).await {
        Err(SessionStoreError::Request { .. }) => {}
        other => panic!("not the store's error: {other:?}"),
    }
    for tries in 2..=3 {
        eventually("the store refused the stop again", || {
            refusing.refusals_made() >= tries
        })
        .await;
    }
    assert!(!kinds(&h.journal(&s).await).contains(&"stop_requested"));

    refusing.arm(0);
    assert_eq!(h.ended(run).await.run().status, RunStatus::Cancelled);
    let kinds = kinds(&h.journal(&s).await);
    assert!(
        place_of(&kinds, "stop_requested") < place_of(&kinds, "cancelled"),
        "{kinds:?}"
    );
}

/// A run's ending refused with a refusal no later try can get through
/// stays owed: the run holds its session and does not settle, a stop
/// answers with the store's error, and the ending lands once the store
/// takes it.
#[tokio::test(start_paused = true)]
async fn an_ending_refused_for_good_answers_the_stores_error_and_lands_after() {
    let (h, refusing) = harness_refusing(
        TestPreparer::new(&["a"], vec![Prepared::Fake(Vec::new())]),
        run_ending,
        Refusal::FailedRequest,
    );
    refusing.arm_for_good();
    let run = h.runtime.start(on_session("s1", "q")).await.unwrap();
    eventually("the store refused the run's ending", || {
        refusing.refusals_made() >= 1
    })
    .await;

    match h.runtime.stop(&run, CancelCause::External, None).await {
        Err(SessionStoreError::Request { .. }) => {}
        other => panic!("not the store's error: {other:?}"),
    }
    eventually("the store refused the run's ending again", || {
        refusing.refusals_made() >= 2
    })
    .await;
    let record = h.runtime.shared.run(&run).expect("the run is held");
    assert!(!record.is_settled(), "the run waits for its ending");
    assert!(
        !h.runtime
            .facts(&run)
            .is_some_and(|facts| facts.run().status.is_terminal())
    );

    refusing.arm(0);
    assert_eq!(h.ended(run).await.run().status, RunStatus::Finished);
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

/// A closing reading refused with a refusal no later try can get through
/// is tried again until the store takes it, and the run's terminal event
/// waits behind it, so the reading lands before the run's ending.
#[tokio::test(start_paused = true)]
async fn a_closing_reading_refused_for_good_lands_before_the_runs_ending() {
    let (h, refusing) = harness_refusing(
        TestPreparer::new(&["a"], vec![Prepared::Fake(Vec::new())]),
        usage_reading,
        Refusal::FailedRequest,
    );
    let s = session("s1");
    refusing.arm(2);
    let run = h.runtime.start(on_session("s1", "q")).await.unwrap();
    eventually("the store refused the closing reading", || {
        refusing.refusals_made() >= 1
    })
    .await;
    assert!(!kinds(&h.journal(&s).await).contains(&"finished"));

    let facts = h.ended(run).await;

    assert_eq!(facts.run().status, RunStatus::Finished);
    assert_eq!(refusing.refusals_made(), 2);
    let kinds = kinds(&h.journal(&s).await);
    assert_eq!(kinds[kinds.len() - 2..], ["usage", "finished"], "{kinds:?}");
}

/// An attach to a session whose live run's ending the store keeps
/// refusing waits in the session's line behind the ending, so it is
/// refused at the ending's next refused try rather than passing it.
#[tokio::test(start_paused = true)]
async fn an_attach_behind_a_live_runs_refused_ending_is_refused() {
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

    match h.runtime.attach(&session("s1"), Attach::collecting()).await {
        Err(AttachError::BehindRefusedWrite { refusal }) => {
            assert!(refusal.can_land_later(), "{refusal}");
        }
        other => panic!("not refused behind the ending: {:?}", other.err()),
    }
    refusing.arm(0);
    assert_eq!(h.ended(run).await.run().status, RunStatus::Finished);
}

/// A subscriber that has not read its session's items when the journal is
/// fenced (two writers detected) still reads them: every number from its
/// own attach to the run's ending, in order, with no gap, then word that
/// the store cannot be read, and never the other writer's event. The fence
/// comes from a refused attach, which the journal tries once. The session
/// is not opened again: the next start is refused with the conflict.
#[tokio::test(start_paused = true)]
async fn a_fenced_session_hands_its_subscriber_the_events_before_the_fence() {
    let (h, refusing) = harness_refusing(
        TestPreparer::new(&["a"], vec![Prepared::Fake(Vec::new())]),
        super::observe::observer_attached,
        Refusal::Conflict,
    );
    let s = session("s1");
    let watching = h.runtime.attach(&s, Attach::collecting()).await.unwrap();
    let run = h.runtime.start(on_session("s1", "q")).await.unwrap();
    h.ended(run).await;
    refusing.arm(1);
    assert!(
        h.runtime.attach(&s, Attach::collecting()).await.is_err(),
        "a second writer fences the journal under the attach"
    );
    match h.runtime.start(on_session("s1", "q")).await {
        Err(StartError::Store(SessionStoreError::Conflict { .. })) => {}
        other => panic!("the start was not refused with the conflict: {other:?}"),
    }

    let read = read_until_the_end(watching).await;
    let (last, recorded) = read.split_last().expect("the subscription gave items");
    assert!(
        matches!(last, JournalItem::StoreUnreadable { .. }),
        "{:?}",
        item_kinds(&read)
    );
    let recorded: Vec<&Arc<SessionEvent>> = recorded
        .iter()
        .map(|item| match item {
            JournalItem::Recorded(event) => event,
            other => panic!("not a recorded event: {other:?}"),
        })
        .collect();
    let numbers: Vec<u64> = recorded.iter().map(|event| event.seq.get()).collect();
    let expected: Vec<u64> = (1..=u64::try_from(numbers.len()).unwrap()).collect();
    assert_eq!(numbers, expected, "every number, in order, with no gap");
    let last_recorded = recorded.last().expect("the run's events");
    assert!(
        last_recorded.run_id == Some(run) && last_recorded.ends_run(),
        "the run's ending is the last event read: {:?}",
        item_kinds(&read)
    );
    assert!(
        recorded
            .iter()
            .all(|event| !(event.run_id.is_none() && kind(event) == "text_delta")),
        "the other writer's event is not read: {:?}",
        item_kinds(&read)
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

/// Reads the given subscription until an event of the given kind, and
/// returns the kind of each item read.
async fn read_through(subscription: &mut Subscription, kind_to_read: &str) -> Vec<&'static str> {
    tokio::time::timeout(PATIENCE, async {
        let mut read = Vec::new();
        while let Some(item) = subscription.next().await {
            let item_kind = item_kinds(std::slice::from_ref(&item))[0];
            read.push(item_kind);
            if item_kind == kind_to_read {
                return read;
            }
        }
        panic!("the subscription ended before `{kind_to_read}`: {read:?}")
    })
    .await
    .unwrap_or_else(|_| panic!("timed out reading through `{kind_to_read}`"))
}

/// A claim holder's detach refused with a refusal no later try can get
/// through is tried again until the store takes it. The session stays
/// open: an open subscription reads the detach and goes on, and a later
/// attach and start go ahead.
#[tokio::test(start_paused = true)]
async fn a_detach_refused_for_good_lands_and_the_session_stays_open() {
    let (h, refusing) = harness_refusing(
        TestPreparer::new(&["a"], vec![Prepared::Fake(Vec::new())]),
        observer_detached,
        Refusal::FailedRequest,
    );
    let s = session("s1");
    let mut watching = h.runtime.attach(&s, Attach::collecting()).await.unwrap();
    let holder = h
        .runtime
        .attach(&s, Attach::claiming(ClaimToken::mint()))
        .await
        .unwrap();
    refusing.arm(2);

    holder.detach().await;

    assert_eq!(refusing.refusals_made(), 2);
    assert_eq!(
        read_through(&mut watching, "observer_detached").await,
        [
            "observer_attached",
            "observer_attached",
            "observer_detached"
        ]
    );
    let claimant = h
        .runtime
        .attach(&s, Attach::claiming(ClaimToken::mint()))
        .await
        .expect("the session is open");
    claimant.detach().await;
    let run = h.runtime.start(on_session("s1", "q")).await.unwrap();
    assert_eq!(h.ended(run).await.run().status, RunStatus::Finished);
    read_through(&mut watching, "finished").await;
}

/// A run's ending refused with a refusal no later try can get through
/// holds its session meanwhile: a start on the session is refused, and the
/// session is not closed. Once the store takes the ending, an open
/// subscription reads it and goes on, and a start tried again goes ahead.
#[tokio::test(start_paused = true)]
async fn a_start_tried_again_after_a_refused_ending_lands_goes_ahead() {
    let (h, refusing) = harness_refusing(
        TestPreparer::new(
            &["a"],
            vec![Prepared::Fake(Vec::new()), Prepared::Fake(Vec::new())],
        ),
        run_ending,
        Refusal::FailedRequest,
    );
    let s = session("s1");
    let mut watching = h.runtime.attach(&s, Attach::collecting()).await.unwrap();
    refusing.arm_for_good();
    let run = h.runtime.start(on_session("s1", "q")).await.unwrap();
    eventually("the store refused the run's ending", || {
        refusing.refusals_made() >= 1
    })
    .await;
    let refused = h.runtime.start(on_session("s1", "q")).await;
    assert!(
        matches!(refused, Err(StartError::RunInProgress(id)) if id == run),
        "{refused:?}"
    );

    refusing.arm(0);
    assert_eq!(h.ended(run).await.run().status, RunStatus::Finished);
    read_through(&mut watching, "finished").await;
    let next = h
        .runtime
        .start(on_session("s1", "q"))
        .await
        .expect("the session still takes starts");
    assert_eq!(h.ended(next).await.run().status, RunStatus::Finished);
    let read = read_through(&mut watching, "finished").await;
    assert!(!read.contains(&"store_unreadable"), "{read:?}");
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
/// up, and the conflict closes the session: a start is refused with the
/// conflict, and the session is not opened on a new journal.
#[tokio::test(start_paused = true)]
async fn a_fenced_session_with_a_given_up_detach_refuses_a_later_start() {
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
    assert!(
        record.journal.is_fenced(),
        "the session was opened on a new journal"
    );
    let read = item_kinds(&read_until_the_end(watching).await);
    assert_eq!(read.last(), Some(&"store_unreadable"), "{read:?}");
}

/// A claim holder's detach refused with a refusal no later try can get
/// through keeps its `ClaimsExhausted`: once the store takes the detach,
/// `ObserverDetached` and then `ClaimsExhausted` land, in that order.
#[tokio::test(start_paused = true)]
async fn a_detach_refused_for_good_keeps_its_claims_exhausted() {
    let (h, refusing) = harness_refusing(
        TestPreparer::new(&["a"], vec![Prepared::Fake(vec![Step::Stall])]),
        observer_detached,
        Refusal::FailedRequest,
    );
    let s = session("s1");
    let claimant = h
        .runtime
        .attach(&s, Attach::claiming(ClaimToken::mint()))
        .await
        .unwrap();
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
    eventually("the run is running", || {
        h.runtime
            .facts(&run)
            .is_some_and(|facts| facts.run().status == RunStatus::Running)
    })
    .await;

    refusing.arm_for_good();
    drop(claimant);
    eventually("the store refused the detach twice", || {
        refusing.refusals_made() >= 2
    })
    .await;
    let while_refused = kinds(&h.journal(&s).await);
    assert!(
        !while_refused.contains(&"observer_detached")
            && !while_refused.contains(&"claims_exhausted"),
        "{while_refused:?}"
    );

    refusing.arm(0);
    h.journaled(&s, "claims_exhausted").await;
    let kinds = kinds(&h.journal(&s).await);
    assert_eq!(
        place_of(&kinds, "observer_detached") + 1,
        place_of(&kinds, "claims_exhausted"),
        "{kinds:?}"
    );
    h.runtime.cancel(&run, CancelCause::External, None);
    assert_eq!(h.ended(run).await.run().status, RunStatus::Cancelled);
}

/// Two observers that leave a session while the store refuses detaches
/// owe their detaches in the order they left. Once the store takes them,
/// both land, in that order.
#[tokio::test(start_paused = true)]
async fn two_detaches_refused_by_the_store_land_in_order_once_it_recovers() {
    let (h, refusing) = harness_refusing(
        TestPreparer::new(&["a"], vec![]),
        observer_detached,
        Refusal::Recoverable,
    );
    let s = session("s1");
    let watching = h.runtime.attach(&s, Attach::collecting()).await.unwrap();
    let first = h.runtime.attach(&s, Attach::collecting()).await.unwrap();
    let second = h.runtime.attach(&s, Attach::collecting()).await.unwrap();
    let first_id = first.observer().id.clone();
    let second_id = second.observer().id.clone();
    refusing.arm_for_good();
    drop(first);
    eventually("the store refused the first detach", || {
        refusing.refusals_made() >= 1
    })
    .await;
    drop(second);
    eventually("the store refused the first detach again", || {
        refusing.refusals_made() >= 3
    })
    .await;
    assert!(!kinds(&h.journal(&s).await).contains(&"observer_detached"));

    refusing.arm(0);
    eventually("both detaches land", || h.places_in_line(&s).is_empty()).await;
    let events = h.journal(&s).await;
    let detached: Vec<&ObserverId> = events
        .iter()
        .filter(|event| kind(event) == "observer_detached")
        .map(|event| super::observe::observer_named(event))
        .collect();
    assert_eq!(detached, [&first_id, &second_id]);
    drop(watching);
}

/// A harness over a store that refuses the appends `refuses` picks, once
/// armed, whose runtime lets an ended run go with no retention window.
fn harness_refusing_with_no_retention(
    preparer: TestPreparer,
    refuses: fn(&SessionEventPayload) -> bool,
    refusal: Refusal,
) -> (Harness, Arc<RefusingOnceArmed>) {
    let runs = Arc::new(InMemoryRunStore::new());
    let journals = Arc::new(InMemoryJournalStore::new());
    let refusing = Arc::new(RefusingOnceArmed::over(&journals, refuses, refusal));
    let h = harness_with(
        preparer,
        Duration::ZERO,
        Arc::clone(&runs) as Arc<dyn RunStore>,
        runs,
        Arc::clone(&refusing) as Arc<dyn JournalStore>,
        journals,
    );
    (h, refusing)
}

/// Whether the runtime holds the given session.
fn holds_session(h: &Harness, s: &SessionId) -> bool {
    h.runtime.shared.lock_sessions().contains_key(s)
}

/// With no retention window, a session whose run has ended and whose
/// writer owes nothing is let go as soon as the run settles.
#[tokio::test(start_paused = true)]
async fn with_no_retention_a_session_that_owes_nothing_is_let_go_at_once() {
    let (h, _refusing) = harness_refusing_with_no_retention(
        TestPreparer::new(&["a"], vec![Prepared::Fake(Vec::new())]),
        observer_detached,
        Refusal::FailedRequest,
    );
    let s = session("s1");
    let run = h.runtime.start(on_session("s1", "q")).await.unwrap();
    let record = h.runtime.shared.run(&run).expect("the run is held");
    tokio::time::timeout(PATIENCE, record.settled())
        .await
        .expect("the run settles");
    let settled_at = tokio::time::Instant::now();

    eventually("the session is let go", || !holds_session(&h, &s)).await;
    assert!(
        settled_at.elapsed() < Duration::from_millis(50),
        "{:?}",
        settled_at.elapsed()
    );
}

/// With no retention window, a session whose writer owes a detach the
/// store refuses is held, however long that lasts, and let go once the
/// detach lands.
#[tokio::test(start_paused = true)]
async fn with_no_retention_a_session_that_owes_a_detach_is_held_until_it_lands() {
    let (h, refusing) = harness_refusing_with_no_retention(
        TestPreparer::new(&["a"], vec![]),
        observer_detached,
        Refusal::FailedRequest,
    );
    let s = session("s1");
    let leaving = h.runtime.attach(&s, Attach::collecting()).await.unwrap();
    refusing.arm_for_good();
    drop(leaving);
    for tries in 1..=3 {
        eventually("the store refused the detach again", || {
            refusing.refusals_made() >= tries
        })
        .await;
    }
    assert!(holds_session(&h, &s), "the session owes its detach");

    refusing.arm(0);
    eventually("the session is let go", || !holds_session(&h, &s)).await;
    assert!(kinds(&h.journal(&s).await).contains(&"observer_detached"));
}

/// A run queued behind a cancelled run whose ending the store refuses does
/// not start while the ending is owed. Once the store takes the ending, the
/// queued run starts, after it.
#[tokio::test(start_paused = true)]
async fn a_queued_run_starts_only_once_the_cancelled_runs_ending_lands() {
    let (h, refusing) = harness_refusing(
        TestPreparer::new(
            &["a"],
            vec![
                Prepared::Fake(vec![Step::Stall]),
                Prepared::Fake(Vec::new()),
            ],
        ),
        run_ending,
        Refusal::FailedRequest,
    );
    let s = session("s1");
    let first = h.runtime.start(on_session("s1", "q")).await.unwrap();
    eventually("the first run is running", || {
        h.runtime
            .facts(&first)
            .is_some_and(|facts| facts.run().status == RunStatus::Running)
    })
    .await;
    let second = h
        .runtime
        .start(StartRun {
            when_busy: WhenBusy::Queue,
            ..on_session("s1", "again")
        })
        .await
        .unwrap();
    eventually("the second run is queued", || {
        h.runtime
            .facts(&second)
            .is_some_and(|facts| facts.run().status == RunStatus::Queued)
    })
    .await;

    refusing.arm_for_good();
    assert!(h.runtime.cancel(&first, CancelCause::External, None));
    for tries in 1..=3 {
        eventually("the store refused the first run's ending again", || {
            refusing.refusals_made() >= tries
        })
        .await;
    }
    let while_refused = h.journal(&s).await;
    assert!(
        !while_refused
            .iter()
            .any(|event| event.run_id == Some(second) && kind(event) == "started"),
        "{:?}",
        kinds(&while_refused)
    );
    assert_eq!(
        h.runtime.facts(&second).map(|facts| facts.run().status),
        Some(RunStatus::Queued)
    );

    refusing.arm(0);
    assert_eq!(h.ended(first).await.run().status, RunStatus::Cancelled);
    assert_eq!(h.ended(second).await.run().status, RunStatus::Finished);
    let events = h.journal(&s).await;
    let place = |run: RunId, wanted: &str| {
        events
            .iter()
            .position(|event| event.run_id == Some(run) && kind(event) == wanted)
            .unwrap_or_else(|| panic!("no `{wanted}` of {run}"))
    };
    assert!(place(first, "cancelled") < place(second, "started"));
}

/// A drain waits for the writer of a session with no run that owes a
/// detach the store refuses for now, so the detach lands once the store
/// takes it within the drain's grace.
#[tokio::test(start_paused = true)]
async fn a_drain_waits_for_a_detach_owed_by_a_session_with_no_run() {
    let (h, refusing) = harness_refusing(
        TestPreparer::new(&["a"], vec![]),
        observer_detached,
        Refusal::Recoverable,
    );
    let s = session("s1");
    let watching = h.runtime.attach(&s, Attach::collecting()).await.unwrap();
    let leaving = h.runtime.attach(&s, Attach::collecting()).await.unwrap();
    refusing.arm_for_good();
    drop(leaving);
    eventually("the store refused the detach", || {
        refusing.refusals_made() >= 1
    })
    .await;

    let drain = tokio::spawn({
        let runtime = Arc::clone(&h.runtime);
        async move { runtime.drain(Duration::from_secs(60)).await }
    });
    eventually("the store refused the detach again", || {
        refusing.refusals_made() >= 3
    })
    .await;
    assert!(!drain.is_finished(), "the drain waits for the detach");

    refusing.arm(0);
    tokio::time::timeout(PATIENCE, drain)
        .await
        .expect("the drain ends once the detach lands")
        .unwrap();
    assert!(kinds(&h.journal(&s).await).contains(&"observer_detached"));
    drop(watching);
}

/// A drain whose grace runs out while a session with no run owes a detach
/// the store refuses seals the session's writer, and logs the detach it
/// hands back as refused, by its id. The detach is never written.
#[tokio::test(start_paused = true)]
async fn a_drain_seals_the_writer_of_a_session_with_no_run_and_logs_its_detach() {
    let log = CapturedLog::start();
    let (h, refusing) = harness_refusing(
        TestPreparer::new(&["a"], vec![]),
        observer_detached,
        Refusal::FailedRequest,
    );
    let s = session("s1");
    let watching = h.runtime.attach(&s, Attach::collecting()).await.unwrap();
    let leaving = h.runtime.attach(&s, Attach::collecting()).await.unwrap();
    refusing.arm_for_good();
    drop(leaving);
    eventually("the store refused the detach", || {
        refusing.refusals_made() >= 1
    })
    .await;

    tokio::time::timeout(PATIENCE, h.runtime.drain(Duration::from_secs(1)))
        .await
        .expect("the drain ends once its grace runs out");

    let sealed = log.lines_with("still owed events when shutdown sealed its writer");
    assert_eq!(sealed.len(), 1, "{sealed:?}");
    assert!(sealed[0].contains(&s.to_string()), "{sealed:?}");
    assert!(sealed[0].contains("refused=[\""), "{sealed:?}");
    assert!(sealed[0].contains("not_tried=[]"), "{sealed:?}");
    refusing.arm(0);
    assert!(!kinds(&h.journal(&s).await).contains(&"observer_detached"));
    drop(watching);
}

/// A detach refused with a refusal no later try can get through is tried
/// every 5s, many times, never given up, and lands once the store takes
/// it.
#[tokio::test(start_paused = true)]
async fn a_lasting_refusal_is_tried_every_5s_until_the_event_lands() {
    let (h, refusing) = harness_refusing(
        TestPreparer::new(&["a"], vec![]),
        observer_detached,
        Refusal::FailedRequest,
    );
    let s = session("s1");
    let watching = h.runtime.attach(&s, Attach::collecting()).await.unwrap();
    let leaving = h.runtime.attach(&s, Attach::collecting()).await.unwrap();
    refusing.arm_for_good();
    drop(leaving);

    let mut refused_at = Vec::new();
    for tries in 1..=12 {
        eventually("the store refused the detach again", || {
            refusing.refusals_made() >= tries
        })
        .await;
        refused_at.push(tokio::time::Instant::now());
    }
    for pair in refused_at.windows(2) {
        let between = pair[1] - pair[0];
        assert!(
            between >= Duration::from_secs(5) && between < Duration::from_millis(5100),
            "{between:?}"
        );
    }
    assert!(!kinds(&h.journal(&s).await).contains(&"observer_detached"));

    refusing.arm(0);
    h.journaled(&s, "observer_detached").await;
    assert_eq!(refusing.refusals_made(), 12);
    drop(watching);
}

/// With no retention window, a session whose writer owes an event the
/// store refuses, and that holds nothing else, is held until the event
/// lands. The leaving observer's detach lands first, so only the owed
/// event keeps the session.
#[tokio::test(start_paused = true)]
async fn with_no_retention_a_session_held_only_by_an_owed_event_is_let_go_once_it_lands() {
    let (h, refusing) = harness_refusing_with_no_retention(
        TestPreparer::new(&["a"], vec![]),
        claims_exhausted,
        Refusal::FailedRequest,
    );
    let s = session("s1");
    let leaving = h.runtime.attach(&s, Attach::collecting()).await.unwrap();
    let record = h
        .runtime
        .shared
        .lock_sessions()
        .get(&s)
        .cloned()
        .expect("the runtime holds the session");
    refusing.arm_for_good();
    // The detach takes its place in the session's order as the observer
    // goes, so the owed event below is behind it.
    drop(leaving);
    record
        .journal
        .reserve_place()
        .fill_owed(vec![record.journal.emit(
            None,
            SessionEventPayload::Lifecycle(LifecycleEvent::ClaimsExhausted),
        )]);
    h.journaled(&s, "observer_detached").await;
    for tries in 1..=3 {
        eventually("the store refused the owed event again", || {
            refusing.refusals_made() >= tries
        })
        .await;
    }
    assert!(
        record.holds_nothing_but_owed_writes(),
        "only the owed event keeps the session"
    );
    assert!(holds_session(&h, &s), "the session owes an event");

    refusing.arm(0);
    eventually("the session is let go", || !holds_session(&h, &s)).await;
    assert!(kinds(&h.journal(&s).await).contains(&"claims_exhausted"));
}

/// A detach whose own append meets a second writer, which fences the
/// journal (two writers detected), ends this process's ownership of the
/// session: the leaving claimant is taken out of the session's observers,
/// and the session, which then holds nothing, is let go.
#[tokio::test(start_paused = true)]
async fn a_detach_fenced_at_its_own_append_lets_the_claimant_and_the_session_go() {
    let (h, refusing) = harness_refusing(
        TestPreparer::new(&["a"], vec![]),
        observer_detached,
        Refusal::Conflict,
    );
    let s = session("s1");
    let claimant = h
        .runtime
        .attach(&s, Attach::claiming(ClaimToken::mint()))
        .await
        .unwrap();
    let record = h
        .runtime
        .shared
        .lock_sessions()
        .get(&s)
        .cloned()
        .expect("the runtime holds the session");
    refusing.arm(1);

    claimant.detach().await;

    assert_eq!(refusing.refusals_made(), 1);
    assert!(record.journal.is_fenced());
    assert!(
        record.lock().observers.is_empty(),
        "the claimant is taken out of the session's observers"
    );
    eventually("the session is let go", || !holds_session(&h, &s)).await;
}

/// An approval store that notes the request id of every request whose
/// approvals are cancelled.
#[derive(Default)]
struct NotingCancelledRequests {
    inner: crate::session_store::InMemoryApprovalStore,
    cancelled: std::sync::Mutex<Vec<String>>,
}

#[async_trait]
impl crate::session_store::ApprovalStore for NotingCancelledRequests {
    async fn register(&self, parked: crate::hitl::ParkedApproval) -> Result<(), SessionStoreError> {
        self.inner.register(parked).await
    }

    async fn get(
        &self,
        id: &DecisionId,
    ) -> Result<Option<crate::hitl::ParkedApproval>, SessionStoreError> {
        self.inner.get(id).await
    }

    async fn resolve(
        &self,
        id: &DecisionId,
        decision: crate::hitl::ApprovalDecision,
    ) -> Result<(), crate::hitl::ResolveError> {
        self.inner.resolve(id, decision).await
    }

    async fn decision(
        &self,
        id: &DecisionId,
    ) -> Result<Option<crate::hitl::ApprovalDecision>, SessionStoreError> {
        self.inner.decision(id).await
    }

    async fn remove(&self, id: &DecisionId) -> Result<(), SessionStoreError> {
        self.inner.remove(id).await
    }

    async fn cancel_request(
        &self,
        request_id: &str,
    ) -> Result<Vec<crate::hitl::ParkedApproval>, SessionStoreError> {
        self.cancelled.lock().unwrap().push(request_id.to_owned());
        self.inner.cancel_request(request_id).await
    }
}

/// A run whose ending the store refuses lets go of what its execution
/// holds without waiting for the ending to land: its context is unbound,
/// its approvals are cancelled and its agent is dropped while the ending is
/// still owed and the run has not settled. The run settles once the ending
/// lands.
#[tokio::test(start_paused = true)]
async fn a_run_whose_ending_is_refused_cleans_up_its_execution_before_the_ending_lands() {
    let runs = Arc::new(InMemoryRunStore::new());
    let journals = Arc::new(InMemoryJournalStore::new());
    let refusing = Arc::new(RefusingOnceArmed::over(
        &journals,
        run_ending,
        Refusal::FailedRequest,
    ));
    let approvals = Arc::new(NotingCancelledRequests::default());
    let h = harness_with_approvals(
        TestPreparer::new(&["a"], vec![Prepared::Fake(Vec::new())]),
        DEFAULT_RETENTION,
        Arc::clone(&runs) as Arc<dyn RunStore>,
        runs,
        Arc::clone(&refusing) as Arc<dyn JournalStore>,
        journals,
        PendingApprovals::with_backend(
            Arc::clone(&approvals) as Arc<dyn crate::session_store::ApprovalStore>,
            Arc::new(InMemoryEventBus::new()),
        ),
    );
    refusing.arm_for_good();
    let run = h.runtime.start(on_session("s1", "q")).await.unwrap();
    let record = h
        .runtime
        .shared
        .run(&run)
        .expect("the runtime holds the run");
    for tries in 1..=2 {
        eventually("the store refused the run's ending again", || {
            refusing.refusals_made() >= tries
        })
        .await;
    }

    assert!(!record.is_settled(), "the run's ending is still owed");
    assert!(record.context().is_none(), "the run's context is unbound");
    assert_eq!(
        *approvals.cancelled.lock().unwrap(),
        [run.to_string()],
        "the run's approvals are cancelled"
    );
    assert_eq!(
        Arc::strong_count(&h.preparer.closed),
        1,
        "the run's agent is dropped"
    );

    refusing.arm(0);
    assert_eq!(h.ended(run).await.run().status, RunStatus::Finished);
}

/// A run whose ending panics after the run has left its session still lets
/// go of what its execution holds: its context is unbound and its approvals
/// are cancelled. Its ending landed already, so nothing is written again.
#[tokio::test(start_paused = true)]
async fn a_released_run_whose_ending_panicked_lets_go_of_its_execution() {
    let runs = Arc::new(InMemoryRunStore::new());
    let journals = Arc::new(InMemoryJournalStore::new());
    let approvals = Arc::new(NotingCancelledRequests::default());
    let h = harness_with_approvals(
        TestPreparer::new(&["a"], vec![Prepared::Fake(Vec::new())]),
        Duration::from_secs(3600),
        Arc::clone(&runs) as Arc<dyn RunStore>,
        runs,
        Arc::clone(&journals) as Arc<dyn JournalStore>,
        journals,
        PendingApprovals::with_backend(
            Arc::clone(&approvals) as Arc<dyn crate::session_store::ApprovalStore>,
            Arc::new(InMemoryEventBus::new()),
        ),
    );
    let s = session("s1");
    let run = h.runtime.start(on_session("s1", "q")).await.unwrap();
    h.ended(run).await;
    let record = h
        .runtime
        .shared
        .run(&run)
        .expect("the runtime holds the run for its retention window");
    let session_record = h
        .runtime
        .shared
        .lock_sessions()
        .get(&s)
        .cloned()
        .expect("the runtime holds the session of the retained run");
    assert!(record.is_released(), "the run has left its session");
    let events_before = h.journal(&s).await.len();
    approvals.cancelled.lock().unwrap().clear();
    record.bind_context(RunContext::detached(run), Attendance::default());

    super::task::fail_after_ending_panicked(
        &h.runtime.shared,
        &session_record,
        &record,
        "the agent's drop panicked".to_owned(),
    )
    .await;

    assert!(record.context().is_none(), "the run's context is unbound");
    assert_eq!(
        *approvals.cancelled.lock().unwrap(),
        [run.to_string()],
        "the run's approvals are cancelled"
    );
    assert_eq!(
        h.journal(&s).await.len(),
        events_before,
        "no ending is written again"
    );
}
