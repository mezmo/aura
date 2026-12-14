//! A conflict from the journal store, which fences the session's journal
//! (two writers detected), ends this process's ownership of the session:
//! its runs are stopped and let go without a handoff, nothing more is
//! written to the store for it, and every later start and attach on it is
//! refused with the conflict for the rest of the process.

use aura_events::claim::ClaimToken;
use futures::StreamExt;

use super::*;
use crate::journal::JournalItem;

fn session(name: &str) -> SessionId {
    SessionId::new(name).unwrap()
}

/// Whether the given payload is an observer's attach, for a refusing store.
fn observer_attached(payload: &SessionEventPayload) -> bool {
    matches!(
        payload,
        SessionEventPayload::Lifecycle(LifecycleEvent::ObserverAttached { .. })
    )
}

/// Whether the given payload is a reset of the session's observers, for a
/// refusing store.
fn observers_reset(payload: &SessionEventPayload) -> bool {
    matches!(
        payload,
        SessionEventPayload::Lifecycle(LifecycleEvent::ObserversReset)
    )
}

/// Checks that the given session takes no start and no attach of either
/// kind, each refused with the conflict its journal store answered.
async fn assert_refused_with_the_conflict(h: &Harness, s: &SessionId) {
    match h.runtime.start(on_session(s.as_ref(), "q")).await {
        Err(StartError::Store(SessionStoreError::Conflict { .. })) => {}
        other => panic!("the start was not refused with the conflict: {other:?}"),
    }
    for how in [Attach::claiming(ClaimToken::mint()), Attach::collecting()] {
        match h.runtime.attach(s, how).await {
            Err(AttachError::Store(SessionStoreError::Conflict { .. })) => {}
            other => panic!(
                "the attach was not refused with the conflict: {:?}",
                other.err()
            ),
        }
    }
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

/// A conflict on an attach while run B waits queued behind live run A. A is
/// stopped and let go with no ending, B is let go without ever running, and
/// the count of runs going comes back to zero. Nothing more reaches the
/// store, and the session's state does not fall back to the earlier run
/// that finished.
#[tokio::test]
async fn a_conflict_with_a_run_queued_behind_a_live_run_runs_neither_on() {
    let gate = Arc::new(Notify::new());
    let (h, refusing) = harness_refusing(
        TestPreparer::new(
            &["a"],
            vec![
                Prepared::Fake(Vec::new()),
                Prepared::Fake(vec![Step::Wait(Arc::clone(&gate))]),
            ],
        ),
        observer_attached,
        Refusal::Conflict,
    );
    let s = session("s1");
    let earlier = h.runtime.start(on_session("s1", "q")).await.unwrap();
    assert_eq!(h.ended(earlier).await.run().status, RunStatus::Finished);

    let live = h.runtime.start(on_session("s1", "a")).await.unwrap();
    h.run_reads(live, RunStatus::Running).await;
    let queued = h
        .runtime
        .start(StartRun {
            when_busy: WhenBusy::Queue,
            ..on_session("s1", "b")
        })
        .await
        .unwrap();
    h.run_reads(queued, RunStatus::Queued).await;
    let live_record = h.runtime.shared.run(&live).unwrap();
    let queued_record = h.runtime.shared.run(&queued).unwrap();

    refusing.arm(1);
    let refused = h.runtime.attach(&s, Attach::collecting()).await;
    assert!(
        matches!(
            refused,
            Err(AttachError::Store(SessionStoreError::Conflict { .. }))
        ),
        "{:?}",
        refused.err()
    );
    let appends_at_the_conflict = refusing.appends_asked();

    tokio::time::timeout(PATIENCE, h.runtime.idle())
        .await
        .expect("no run is left going");
    tokio::time::timeout(PATIENCE, live_record.settled())
        .await
        .expect("the live run settles");
    tokio::time::timeout(PATIENCE, queued_record.settled())
        .await
        .expect("the queued run settles");
    assert!(live_record.cancel.is_cancelled(), "the live run is stopped");
    assert_eq!(
        live_record.facts().unwrap().run().status,
        RunStatus::Running,
        "no ending is made up for the live run"
    );
    assert_eq!(
        queued_record.facts().unwrap().run().status,
        RunStatus::Queued
    );
    assert_eq!(
        *h.preparer.prepared.lock().unwrap(),
        ["a", "a"],
        "the queued run is never prepared"
    );
    let events = h.journal(&s).await;
    let queued_kinds: Vec<_> = events
        .iter()
        .filter(|event| event.run_id == Some(queued))
        .map(|event| kind(event))
        .collect();
    assert_eq!(queued_kinds, ["accepted", "queued"]);
    let last = events.last().unwrap();
    assert_eq!(
        (kind(last), last.run_id),
        ("text_delta", None),
        "the other writer's event is the last: {:?}",
        kinds(&events)
    );
    assert_eq!(
        h.runtime.session_state(&s),
        None,
        "the session's state is not read from the run that finished before"
    );

    assert_refused_with_the_conflict(&h, &s).await;
    assert_eq!(
        refusing.appends_asked(),
        appends_at_the_conflict,
        "nothing reaches the store after the conflict"
    );
}

/// A conflict on an attach refuses every later start and attach on the
/// session. An open subscription gets the events recorded before the
/// conflict, not the other writer's, and then word that the store cannot be
/// read. Nothing more reaches the store, the open subscription's detach
/// included.
#[tokio::test]
async fn a_conflict_on_an_attach_refuses_every_later_start_and_attach() {
    let (h, refusing) = harness_refusing(
        TestPreparer::new(&["a"], Vec::new()),
        observer_attached,
        Refusal::Conflict,
    );
    let s = session("s1");
    let watching = h.runtime.attach(&s, Attach::collecting()).await.unwrap();

    refusing.arm(1);
    let refused = h.runtime.attach(&s, Attach::collecting()).await;
    assert!(
        matches!(
            refused,
            Err(AttachError::Store(SessionStoreError::Conflict { .. }))
        ),
        "{:?}",
        refused.err()
    );
    let appends_at_the_conflict = refusing.appends_asked();

    assert_refused_with_the_conflict(&h, &s).await;
    let read = read_until_the_end(watching).await;
    assert!(
        matches!(
            read.as_slice(),
            [JournalItem::Recorded(attached), JournalItem::StoreUnreadable { .. }]
                if kind(attached) == "observer_attached"
        ),
        "{read:?}"
    );
    eventually("the session is let go", || {
        h.runtime.shared.lock_sessions().get(&s).is_none()
    })
    .await;
    assert_refused_with_the_conflict(&h, &s).await;
    assert_eq!(
        refusing.appends_asked(),
        appends_at_the_conflict,
        "nothing reaches the store after the conflict"
    );
}

/// A conflict on the reset that the first opening of a session with history
/// journals refuses the start that opened it, and every later start and
/// attach: the next opening does not try again.
#[tokio::test]
async fn a_conflict_on_the_openings_reset_refuses_every_later_start_and_attach() {
    let (h, refusing) = harness_refusing(
        TestPreparer::new(&["a"], Vec::new()),
        observers_reset,
        Refusal::Conflict,
    );
    let s = session("s1");
    h.journals
        .append(
            &s,
            None,
            SessionEventId::mint(),
            None,
            aura_events::Timestamp::now(),
            second_writers_event(),
        )
        .await
        .unwrap();

    refusing.arm(1);
    match h.runtime.start(on_session("s1", "q")).await {
        Err(StartError::Store(SessionStoreError::Conflict { .. })) => {}
        other => panic!("the start was not refused with the conflict: {other:?}"),
    }
    assert_eq!(refusing.refusals_made(), 1);
    let appends_at_the_conflict = refusing.appends_asked();

    assert_refused_with_the_conflict(&h, &s).await;
    assert!(h.runtime.shared.lock_sessions().get(&s).is_none());
    assert_eq!(kinds(&h.journal(&s).await), ["text_delta", "text_delta"]);
    assert_eq!(
        refusing.appends_asked(),
        appends_at_the_conflict,
        "nothing reaches the store after the conflict"
    );
}

/// A session whose journal a conflict fenced (two writers detected) is let
/// go once its runs' retention has run out, and a later start or attach is
/// still refused with the conflict, without opening it again.
#[tokio::test(start_paused = true)]
async fn a_fenced_session_let_go_after_its_retention_is_still_refused() {
    let (h, refusing) = harness_refusing(
        TestPreparer::new(&["a"], vec![Prepared::Fake(Vec::new())]),
        run_accepted,
        Refusal::Conflict,
    );
    let s = session("s1");
    let earlier = h.runtime.start(on_session("s1", "q")).await.unwrap();
    h.ended(earlier).await;

    refusing.arm(1);
    let fenced = h.runtime.start(on_session("s1", "q")).await.unwrap();
    assert_eq!(h.settled(fenced).await, None, "the run is never accepted");
    let appends_at_the_conflict = refusing.appends_asked();

    tokio::time::sleep(DEFAULT_RETENTION + Duration::from_secs(1)).await;
    eventually("the session is let go", || {
        h.runtime.shared.lock_sessions().get(&s).is_none()
    })
    .await;

    assert_refused_with_the_conflict(&h, &s).await;
    assert!(
        h.runtime.shared.lock_sessions().get(&s).is_none(),
        "the session is not opened again"
    );
    assert_eq!(
        refusing.appends_asked(),
        appends_at_the_conflict,
        "nothing reaches the store after the conflict"
    );
}
