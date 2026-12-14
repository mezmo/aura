//! The events of every run the runtime holds, read as one stream.

use std::sync::atomic::Ordering;

use futures::StreamExt;

use super::*;

fn session(name: &str) -> SessionId {
    SessionId::new(name).unwrap()
}

/// A preparer of one agent, `a`, for two runs that answer `one` and `two`.
fn two_answering_runs() -> TestPreparer {
    TestPreparer::new(
        &["a"],
        vec![
            Prepared::Scripted(vec![ScriptedTurn::text("one")]),
            Prepared::Scripted(vec![ScriptedTurn::text("two")]),
        ],
    )
}

/// The next event on the given stream. Panics if the reader fell behind or
/// nothing comes in time.
async fn next_event(events: &mut BroadcastEvents) -> Arc<SessionEvent> {
    match tokio::time::timeout(PATIENCE, events.next()).await {
        Ok(Some(BroadcastItem::Event(event))) => event,
        Ok(Some(BroadcastItem::ReaderFellBehind { missed_events })) => {
            panic!("the reader fell behind by {missed_events} events")
        }
        Ok(None) => panic!("the run events ended"),
        Err(_) => panic!("no run event came in time"),
    }
}

/// Events read from the given stream until the given run's ending.
async fn events_until_ending(events: &mut BroadcastEvents, run: RunId) -> Vec<Arc<SessionEvent>> {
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

fn ids_of(events: &[Arc<SessionEvent>]) -> Vec<SessionEventId> {
    events.iter().map(|event| event.id).collect()
}

/// Two sessions' runs come through one stream: every event of each run,
/// agent events included, in its journal's order, the first run's before
/// the second's.
#[tokio::test]
async fn every_event_of_two_sessions_runs_comes_through_one_stream() {
    let h = harness(two_answering_runs());
    let mut events = h.runtime.events_of_every_run();

    let first = h.runtime.start(on_session("s1", "q")).await.unwrap();
    h.ended(first).await;
    let second = h.runtime.start(on_session("s2", "q")).await.unwrap();
    h.ended(second).await;

    let first_read = events_until_ending(&mut events, first).await;
    let second_read = events_until_ending(&mut events, second).await;

    for (name, run, read) in [("s1", first, &first_read), ("s2", second, &second_read)] {
        let journaled = h.journal(&session(name)).await;
        assert_eq!(
            ids_of(read),
            ids_of(&journaled),
            "{name}: {:?}",
            kinds(read)
        );
        assert!(
            read.iter().all(|event| event.run_id == Some(run)),
            "{name}: every event is the run's"
        );
        assert!(
            read.iter().any(|event| kind(event) == "text_delta"),
            "{name}: agent events come too: {:?}",
            kinds(read)
        );
    }
}

/// An observer attaching to a session with no live run writes an event with
/// no run id, which is not a run's, so it does not come through.
#[tokio::test]
async fn an_attach_between_runs_does_not_come_through() {
    let h = harness(two_answering_runs());
    let run = h.runtime.start(on_session("s1", "q")).await.unwrap();
    h.ended(run).await;
    let mut events = h.runtime.events_of_every_run();

    let subscription = h
        .runtime
        .attach(&session("s1"), Attach::collecting())
        .await
        .unwrap();
    drop(subscription);
    let next = h.runtime.start(on_session("s2", "q")).await.unwrap();
    h.ended(next).await;

    let first = next_event(&mut events).await;
    assert_eq!(first.run_id, Some(next));
    assert_eq!(kind(&first), "accepted");
}

/// With no reader of the run events, the runtime copies no agent event to
/// send it. A reader makes it copy each one it reads.
#[tokio::test]
async fn with_no_reader_no_agent_event_is_copied() {
    let h = harness(two_answering_runs());
    let copied = || {
        h.runtime
            .shared
            .broadcasts
            .agent_events_copied
            .load(Ordering::Relaxed)
    };

    let unread = h.runtime.start(on_session("s1", "q")).await.unwrap();
    h.ended(unread).await;
    assert_eq!(copied(), 0);

    let mut events = h.runtime.events_of_every_run();
    let read = h.runtime.start(on_session("s2", "q")).await.unwrap();
    h.ended(read).await;
    let read_events = events_until_ending(&mut events, read).await;
    let agent_events_read = read_events
        .iter()
        .filter(|event| matches!(event.payload, SessionEventPayload::Agent(_)))
        .count();
    assert!(agent_events_read > 0);
    assert_eq!(copied(), agent_events_read);
}
