//! Idempotency key tests: a start with a key the run store holds answers
//! with that key's run and starts nothing, two starts with one key at once
//! admit one run, and the lookup from key to run is the fold of the
//! journal's `Accepted` events.

use std::collections::HashMap;

use aura_events::idempotency::IdempotencyKey;

use super::*;
use crate::runtime::idempotency::IdempotencyKeyReservations;

fn key(text: &str) -> IdempotencyKey {
    text.parse().expect("an idempotency key")
}

/// A start of `prompt` on a fresh session with the given key.
fn keyed(text: &str, prompt: &str) -> StartRun {
    StartRun {
        idempotency_key: Some(key(text)),
        ..StartRun::new(prompt)
    }
}

/// A fake agent that runs until `gate` is notified or the run is stopped.
fn waiting_on(gate: &Arc<Notify>) -> Prepared {
    Prepared::Described(Fake::single(vec![Step::Wait(Arc::clone(gate))]))
}

/// A fake agent that finishes at once.
fn finishing() -> Prepared {
    Prepared::Described(Fake::single(Vec::new()))
}

/// The run a start answered with, and whether it was this start's own.
fn run_of(answer: AcceptedStart) -> (RunId, bool) {
    let started_here = matches!(answer, AcceptedStart::Started(_));
    (answer.into_snapshot().facts().run().run_id, started_here)
}

impl Harness {
    /// How many runs the run store holds.
    async fn stored_run_count(&self) -> usize {
        self.runs
            .list(&RunFilter {
                limit: usize::MAX,
                ..RunFilter::default()
            })
            .await
            .unwrap()
            .len()
    }

    /// Waits until the given run's facts read the given status.
    async fn reads(&self, run: RunId, status: RunStatus) {
        eventually(&format!("the run reads {status:?}"), || {
            self.runtime
                .facts(&run)
                .is_some_and(|facts| facts.run().status == status)
        })
        .await;
    }
}

/// A start repeated with the key of a running run answers with that run as
/// it reads now, whatever else the repeat asks for, and starts nothing.
#[tokio::test]
async fn a_repeated_start_answers_with_the_running_run_of_its_key() {
    let gate = Arc::new(Notify::new());
    let h = harness(TestPreparer::new(&["a", "b"], vec![waiting_on(&gate)]));

    let (first, started_here) = run_of(h.runtime.start_accepted(keyed("k1", "q")).await.unwrap());
    assert!(started_here);
    h.reads(first, RunStatus::Running).await;

    let repeat = h
        .runtime
        .start_accepted(StartRun {
            agent: Some("b".to_owned()),
            target: RunTarget::Session(SessionId::new("elsewhere").unwrap()),
            ..keyed("k1", "another prompt")
        })
        .await
        .unwrap();
    let AcceptedStart::FoundByKey(snapshot) = repeat else {
        panic!("the repeat starts nothing: {repeat:?}");
    };
    assert_eq!(snapshot.facts().run().run_id, first);
    assert_eq!(snapshot.facts().run().status, RunStatus::Running);
    assert_eq!(h.stored_run_count().await, 1);
    assert!(
        h.runtime
            .session_state(&SessionId::new("elsewhere").unwrap())
            .is_none(),
        "the repeat opened no session"
    );

    gate.notify_one();
    assert_eq!(h.ended(first).await.run().status, RunStatus::Finished);
}

/// A start repeated with the key of a queued run answers with the queued
/// run, and queues nothing more.
#[tokio::test]
async fn a_repeated_start_answers_with_the_queued_run_of_its_key() {
    let gate = Arc::new(Notify::new());
    let h = harness(TestPreparer::new(
        &["a"],
        vec![waiting_on(&gate), finishing()],
    ));
    let s = SessionId::new("s1").unwrap();
    let ahead = h.runtime.start(on_session("s1", "q1")).await.unwrap();
    h.reads(ahead, RunStatus::Running).await;
    let queued_start = || StartRun {
        when_busy: WhenBusy::Queue,
        idempotency_key: Some(key("k1")),
        ..on_session("s1", "q2")
    };

    let (queued, started_here) = run_of(h.runtime.start_accepted(queued_start()).await.unwrap());
    assert!(started_here);
    let repeat = h.runtime.start_accepted(queued_start()).await.unwrap();
    let AcceptedStart::FoundByKey(snapshot) = repeat else {
        panic!("the repeat queues nothing: {repeat:?}");
    };
    assert_eq!(snapshot.facts().run().run_id, queued);
    assert_eq!(snapshot.facts().run().status, RunStatus::Queued);
    let accepted_runs: Vec<_> = h
        .journal(&s)
        .await
        .iter()
        .filter(|event| kind(event) == "accepted")
        .filter_map(|event| event.run_id)
        .collect();
    assert_eq!(accepted_runs, [ahead, queued]);

    gate.notify_one();
    h.ended(ahead).await;
    assert_eq!(h.ended(queued).await.run().status, RunStatus::Finished);
}

/// A start repeated with the key of a run that has ended answers with the
/// ended run, while the runtime holds it and once only the run store does.
#[tokio::test]
async fn a_repeated_start_answers_with_the_ended_run_of_its_key() {
    let h = harness_retaining(TestPreparer::new(&["a"], vec![finishing()]), Duration::ZERO);
    let (first, _) = run_of(h.runtime.start_accepted(keyed("k1", "q")).await.unwrap());
    h.ended(first).await;

    let held = h.runtime.start_accepted(keyed("k1", "q")).await.unwrap();
    assert!(matches!(&held, AcceptedStart::FoundByKey(_)), "{held:?}");
    eventually("the runtime lets the run go", || {
        h.runtime.shared.run(&first).is_none()
    })
    .await;

    let repeat = h.runtime.start_accepted(keyed("k1", "q")).await.unwrap();
    let AcceptedStart::FoundByKey(snapshot) = repeat else {
        panic!("the repeat starts nothing: {repeat:?}");
    };
    assert_eq!(snapshot.facts().run().run_id, first);
    assert_eq!(snapshot.facts().run().status, RunStatus::Finished);
    assert_eq!(h.stored_run_count().await, 1);
}

/// Starts with different keys, or with none, start runs of their own.
#[tokio::test]
async fn starts_with_distinct_keys_start_distinct_runs() {
    let h = harness(TestPreparer::new(
        &["a"],
        vec![finishing(), finishing(), finishing()],
    ));
    let mut runs = Vec::new();
    for start in [keyed("k1", "q"), keyed("k2", "q"), StartRun::new("q")] {
        let (run, started_here) = run_of(h.runtime.start_accepted(start).await.unwrap());
        assert!(started_here);
        runs.push(run);
    }
    runs.dedup();
    assert_eq!(runs.len(), 3);
    for run in runs {
        h.ended(run).await;
    }
}

/// A start refused before its `Accepted` records nothing about its key, so
/// the key starts a run when it is tried again.
#[tokio::test]
async fn a_start_refused_before_its_accepted_leaves_its_key_free() {
    let gate = Arc::new(Notify::new());
    let h = harness(TestPreparer::new(
        &["a"],
        vec![waiting_on(&gate), finishing()],
    ));
    let live = h.runtime.start(on_session("s1", "q")).await.unwrap();
    h.reads(live, RunStatus::Running).await;

    let refused = h
        .runtime
        .start_accepted(StartRun {
            idempotency_key: Some(key("k1")),
            ..on_session("s1", "q")
        })
        .await;
    assert!(
        matches!(refused, Err(StartError::RunInProgress(run)) if run == live),
        "{refused:?}"
    );
    assert!(!h.runtime.shared.idempotency_keys.is_reserved(&key("k1")));

    let (retried, started_here) = run_of(h.runtime.start_accepted(keyed("k1", "q")).await.unwrap());
    assert!(started_here);
    assert_ne!(retried, live);
    gate.notify_one();
    h.ended(live).await;
    h.ended(retried).await;
}

/// Two starts with one key at once admit one run. The second waits while
/// the first holds the key, and answers with the first's run once its
/// `Accepted` lands.
#[tokio::test]
async fn two_starts_with_one_key_at_once_admit_one_run() {
    let gate = Arc::new(Notify::new());
    let h = observe::harness_gating(
        TestPreparer::new(&["a"], vec![finishing(), finishing()]),
        DEFAULT_RETENTION,
        &gate,
        run_accepted,
    );
    let first = tokio::spawn({
        let runtime = Arc::clone(&h.runtime);
        async move { runtime.start_accepted(keyed("k1", "q")).await }
    });
    eventually("the first start holds the key", || {
        h.runtime.shared.idempotency_keys.is_reserved(&key("k1"))
    })
    .await;
    let second = tokio::spawn({
        let runtime = Arc::clone(&h.runtime);
        async move { runtime.start_accepted(keyed("k1", "q")).await }
    });
    tokio::time::sleep(Duration::from_millis(20)).await;
    assert!(
        !second.is_finished(),
        "the second start waits for the first"
    );
    assert_eq!(h.runtime.shared.runs.read().unwrap().len(), 1);

    gate.notify_one();
    let (first, first_started) = run_of(first.await.unwrap().unwrap());
    let (second, second_started) = run_of(
        tokio::time::timeout(PATIENCE, second)
            .await
            .expect("the second start answers")
            .unwrap()
            .unwrap(),
    );
    assert_eq!(second, first);
    assert!(first_started && !second_started);
    assert_eq!(h.stored_run_count().await, 1);
    assert!(!h.runtime.shared.idempotency_keys.is_reserved(&key("k1")));
    h.ended(first).await;
}

/// A key's reservation holds off a second start until it is dropped, and
/// the key is free once it is.
#[tokio::test]
async fn a_reservation_holds_its_key_until_it_is_dropped() {
    let reservations = IdempotencyKeyReservations::default();
    let Ok(held) = reservations.reserve(&key("k1")) else {
        panic!("the key is free");
    };
    let Err(another_start) = reservations.reserve(&key("k1")) else {
        panic!("the key is held");
    };
    assert!(reservations.reserve(&key("k2")).is_ok());

    let waiting = tokio::spawn(another_start.let_go());
    tokio::time::sleep(Duration::from_millis(5)).await;
    assert!(!waiting.is_finished());
    drop(held);
    tokio::time::timeout(PATIENCE, waiting)
        .await
        .expect("the wait ends once the key is let go")
        .unwrap();
    assert!(reservations.reserve(&key("k1")).is_ok());
}

/// The lookup from key to run is the fold of the journal's `Accepted`
/// events: rebuilt from them alone, it finds every key's run as the run
/// store does and as a repeated start answers.
#[tokio::test]
async fn the_key_lookup_rebuilt_from_accepted_events_is_what_the_runtime_answers() {
    let gate = Arc::new(Notify::new());
    let h = harness(TestPreparer::new(
        &["a"],
        vec![
            waiting_on(&gate),
            finishing(),
            finishing(),
            finishing(),
            finishing(),
        ],
    ));
    let mut sessions = Vec::new();
    let mut runs = Vec::new();
    for start in [
        StartRun {
            idempotency_key: Some(key("on-s1")),
            ..on_session("s1", "q")
        },
        StartRun {
            idempotency_key: Some(key("queued-on-s1")),
            when_busy: WhenBusy::Queue,
            ..on_session("s1", "q")
        },
        keyed("fresh", "q"),
        StartRun::new("no key"),
        keyed("another", "q"),
    ] {
        let snapshot = h
            .runtime
            .start_accepted(start)
            .await
            .unwrap()
            .into_snapshot();
        sessions.push(snapshot.facts().session_id());
        runs.push(snapshot.facts().run().run_id);
    }
    gate.notify_one();
    for run in &runs {
        h.ended(*run).await;
    }
    sessions.dedup();

    let mut rebuilt: HashMap<IdempotencyKey, RunId> = HashMap::new();
    for session in &sessions {
        for event in h.journal(session).await {
            if let SessionEventPayload::Lifecycle(LifecycleEvent::Accepted {
                idempotency_key: Some(key),
                ..
            }) = &event.payload
            {
                rebuilt.insert(
                    key.clone(),
                    event.run_id.expect("an `Accepted` names its run"),
                );
            }
        }
    }

    assert_eq!(
        rebuilt
            .keys()
            .map(IdempotencyKey::as_str)
            .collect::<std::collections::BTreeSet<_>>(),
        ["another", "fresh", "on-s1", "queued-on-s1"].into()
    );
    for (key, run) in &rebuilt {
        let stored = h.runs.run_with_idempotency_key(key).await.unwrap();
        assert_eq!(
            stored.map(|facts| facts.run().run_id),
            Some(*run),
            "{key:?}"
        );
        let repeat = h
            .runtime
            .start_accepted(StartRun {
                idempotency_key: Some(key.clone()),
                ..StartRun::new("again")
            })
            .await
            .unwrap();
        assert!(matches!(&repeat, AcceptedStart::FoundByKey(_)), "{key:?}");
        assert_eq!(run_of(repeat).0, *run, "{key:?}");
    }
}
