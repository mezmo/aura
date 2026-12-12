//! The lifecycle events of every session the runtime holds, read as one
//! stream.

use futures::StreamExt;

use super::*;

fn session(name: &str) -> SessionId {
    SessionId::new(name).unwrap()
}

/// The next event on the given stream. Panics if the reader fell behind or
/// nothing comes in time.
async fn next_event(events: &mut LifecycleEvents) -> Arc<SessionEvent> {
    match tokio::time::timeout(PATIENCE, events.next()).await {
        Ok(Some(LifecycleItem::Event(event))) => event,
        Ok(Some(LifecycleItem::ReaderFellBehind { missed_events })) => {
            panic!("the reader fell behind by {missed_events} events")
        }
        Ok(None) => panic!("the lifecycle events ended"),
        Err(_) => panic!("no lifecycle event came in time"),
    }
}

/// Events read from the given stream until the given run's ending.
async fn events_until_ending(events: &mut LifecycleEvents, run: RunId) -> Vec<Arc<SessionEvent>> {
    let mut read = Vec::new();
    loop {
        let event = next_event(events).await;
        let ends_run = event.run_id == Some(run) && event.ends_run();
        read.push(event);
        if ends_run {
            return read;
        }
    }
}

fn lifecycle_only(events: &[Arc<SessionEvent>]) -> Vec<Arc<SessionEvent>> {
    events
        .iter()
        .filter(|event| matches!(event.payload, SessionEventPayload::Lifecycle(_)))
        .cloned()
        .collect()
}

fn ids_of(events: &[Arc<SessionEvent>]) -> Vec<SessionEventId> {
    events.iter().map(|event| event.id).collect()
}

/// Two sessions' runs come through one stream: each session's lifecycle
/// events, all of them and in its journal's order, and none of the agent's
/// own events.
#[tokio::test]
async fn every_sessions_lifecycle_events_come_through_one_stream() {
    let h = harness(TestPreparer::new(
        &["a"],
        vec![
            Prepared::Scripted(vec![ScriptedTurn::text("one")]),
            Prepared::Scripted(vec![ScriptedTurn::text("two")]),
        ],
    ));
    let mut events = h.runtime.lifecycle_events();

    let first = h.runtime.start(on_session("s1", "q")).await.unwrap();
    h.ended(first).await;
    let second = h.runtime.start(on_session("s2", "q")).await.unwrap();
    h.ended(second).await;

    let mut read = events_until_ending(&mut events, first).await;
    read.extend(events_until_ending(&mut events, second).await);

    assert!(
        read.iter()
            .all(|event| matches!(event.payload, SessionEventPayload::Lifecycle(_))),
        "only lifecycle events: {:?}",
        kinds(&read)
    );
    for name in ["s1", "s2"] {
        let id = session(name);
        let from_stream: Vec<_> = read
            .iter()
            .filter(|event| event.session_id == id)
            .cloned()
            .collect();
        let journaled = lifecycle_only(&h.journal(&id).await);
        assert_eq!(
            ids_of(&from_stream),
            ids_of(&journaled),
            "{name}: {:?} against {:?}",
            kinds(&from_stream),
            kinds(&journaled)
        );
        assert_eq!(
            kinds(&from_stream),
            ["accepted", "started", "finished"],
            "{name}"
        );
    }
}

/// When a reader gets a run's lifecycle event, reading the run and its
/// session already shows that event or a newer one.
#[tokio::test]
async fn the_run_and_session_read_after_a_lifecycle_event_already_hold_it() {
    let h = harness(TestPreparer::new(
        &["a"],
        vec![Prepared::Scripted(vec![ScriptedTurn::text("hello")])],
    ));
    let mut events = h.runtime.lifecycle_events();

    let run = h.runtime.start(on_session("s1", "q")).await.unwrap();
    loop {
        let event = next_event(&mut events).await;
        let run_snapshot = h
            .runtime
            .run(&run)
            .await
            .unwrap()
            .expect("the run can be read once its `Accepted` is out");
        let session_snapshot = h
            .runtime
            .session(&event.session_id)
            .await
            .unwrap()
            .expect("the session can be read once its first `Accepted` is out");
        assert!(
            run_snapshot.facts().run().latest_event.seq >= event.seq,
            "the run's facts hold {} ({})",
            event.seq,
            kind(&event)
        );
        assert!(
            session_snapshot
                .latest_event()
                .is_some_and(|latest| latest.seq >= event.seq),
            "the session's newest event is at least {} ({})",
            event.seq,
            kind(&event)
        );
        if event.ends_run() {
            break;
        }
    }
    h.ended(run).await;
}

/// An observer attaching to a session with no live run writes an event with
/// no run id. It still comes through.
#[tokio::test]
async fn an_attach_between_runs_comes_through_with_no_run_id() {
    let h = harness(TestPreparer::new(
        &["a"],
        vec![Prepared::Scripted(vec![ScriptedTurn::text("hello")])],
    ));
    let run = h.runtime.start(on_session("s1", "q")).await.unwrap();
    h.ended(run).await;
    let mut events = h.runtime.lifecycle_events();

    let subscription = h
        .runtime
        .attach(&session("s1"), Attach::collecting())
        .await
        .unwrap();

    let event = next_event(&mut events).await;
    assert_eq!(kind(&event), "observer_attached");
    assert_eq!(event.session_id, session("s1"));
    assert_eq!(event.run_id, None);
    drop(subscription);
}

/// A reader gets only what is recorded after it joined.
#[tokio::test]
async fn a_reader_gets_nothing_recorded_before_it_joined() {
    let h = harness(TestPreparer::new(
        &["a"],
        vec![
            Prepared::Scripted(vec![ScriptedTurn::text("one")]),
            Prepared::Scripted(vec![ScriptedTurn::text("two")]),
        ],
    ));
    let before = h.runtime.start(on_session("s1", "q")).await.unwrap();
    h.ended(before).await;
    let mut events = h.runtime.lifecycle_events();

    let after = h.runtime.start(on_session("s2", "q")).await.unwrap();
    h.ended(after).await;

    let first = next_event(&mut events).await;
    assert_eq!(first.run_id, Some(after));
    assert_eq!(kind(&first), "accepted");
}
