//! `WatchSessions`.

use aura::session_store::RunStatus;
use aura_runtime_proto::aura::runtime::v1 as pb;
use serde_json::{Value, json};

use crate::expected::{
    RunSummary, accepted, answered, closing, event, finished, heartbeat, session_summary, started,
};
use crate::next_message;
use crate::support::{
    ANSWERER, GATED, Served, assert_normalized, follow_from_start, json_of, serve, start_of,
};

/// Takes the latest event out of the started change's run and session,
/// after checking it names one of the given events by its id and number.
/// The summaries are read when the change is sent, and the run's
/// `session_info` goes on the journal right after its `started`, so the
/// read finds the one or the other.
fn without_latest_event_after_started(change: &mut Value, started_or_session_info: &[Value]) {
    for summary in ["run", "session"] {
        let latest_event = change["change"][summary]
            .as_object_mut()
            .and_then(|fields| fields.remove("latestEvent"))
            .unwrap_or_else(|| panic!("the started change's {summary} has a latest event"));
        assert!(
            started_or_session_info.contains(&latest_event),
            "the {summary}'s latest event is the `started` or the `session_info` \
             ({started_or_session_info:?}): {latest_event}"
        );
    }
}

/// The given run's events with the given numbers, each as an event
/// reference `{id, seq}` in the contract's JSON.
async fn event_refs(served: &Served, run: &pb::Run, numbers: &[u64]) -> Vec<Value> {
    let messages = served
        .follow(follow_from_start(run))
        .await
        .expect("the run's events");
    json_of(&messages)
        .as_array()
        .expect("a list of messages")
        .iter()
        .filter_map(|message| message.get("event"))
        .filter(|event| {
            event["seq"]
                .as_str()
                .and_then(|seq| seq.parse::<u64>().ok())
                .is_some_and(|seq| numbers.contains(&seq))
        })
        .map(|event| json!({ "id": event["id"], "seq": event["seq"] }))
        .collect()
}

#[tokio::test]
async fn the_watch_sends_a_snapshot_then_each_lifecycle_change_then_closes_at_shutdown() {
    let served = serve().await;
    let earlier = served.start(start_of(ANSWERER)).await;
    served
        .wait_for_status(&earlier.run_id, RunStatus::Finished)
        .await;
    let mut stream = served
        .client
        .watch_sessions(pb::WatchSessionsRequest::default())
        .await
        .expect("the watch opens");
    let mut messages = vec![
        next_message!(stream).expect("a heartbeat"),
        next_message!(stream).expect("a snapshot"),
    ];

    let gated = served.start(start_of(GATED)).await;
    messages.push(next_message!(stream).expect("the accepted change"));
    served.gate.add_permits(1);
    messages.push(next_message!(stream).expect("the started change"));
    served.gate.add_permits(1);
    messages.push(next_message!(stream).expect("the finished change"));
    let started_or_session_info = event_refs(&served, &gated, &[2, 3]).await;
    assert_eq!(
        started_or_session_info.len(),
        2,
        "{started_or_session_info:?}"
    );
    served.shutting_down.cancel();
    messages.push(next_message!(stream).expect("the closing"));
    let end = next_message!(stream);

    assert!(end.is_none(), "the watch ends after its closing: {end:?}");
    let mut actual = json_of(&messages);
    without_latest_event_after_started(&mut actual[3], &started_or_session_info);
    let earlier_run = RunSummary {
        run: 1,
        session: 1,
        agent: ANSWERER,
        status: "FINISHED",
        first_event: (1, 1),
        latest_event: (2, 8),
    };
    let gated_run = |status, latest_event| RunSummary {
        run: 2,
        session: 2,
        agent: GATED,
        status,
        first_event: (3, 1),
        latest_event,
    };
    let change = |event: Value, run: Value, session: Value| json!({ "change": { "event": event, "run": run, "session": session } });
    let drop_latest_event = |mut summary: Value| {
        summary
            .as_object_mut()
            .and_then(|fields| fields.remove("latestEvent"));
        summary
    };
    assert_normalized(
        actual,
        json!([
            heartbeat(),
            { "sessions": {
                "runs": [earlier_run.json(answered())],
                "sessions": [session_summary(1, ANSWERER, "DONE", (2, 8), json!({ "lastRun": "<run 1>" }))],
            } },
            change(
                event(3, 1, 2, 2, accepted(GATED, "Say hello")),
                gated_run("PREPARING", (3, 1)).json(json!({})),
                session_summary(2, GATED, "PREPARING", (3, 1), json!({ "currentRun": "<run 2>" })),
            ),
            change(
                event(4, 2, 2, 2, started(GATED, "Say hello")),
                drop_latest_event(gated_run("RUNNING", (4, 2)).json(json!({}))),
                drop_latest_event(session_summary(
                    2,
                    GATED,
                    "RUNNING",
                    (4, 2),
                    json!({ "currentRun": "<run 2>" }),
                )),
            ),
            change(
                event(5, 8, 2, 2, finished()),
                gated_run("FINISHED", (5, 8)).json(answered()),
                session_summary(2, GATED, "DONE", (5, 8), json!({ "lastRun": "<run 2>" })),
            ),
            closing("SERVER_SHUTTING_DOWN", None),
        ]),
        // The snapshot: the run's 6 and the session's 3. Each change: the
        // event's 4, the run's 5 (6 once ended, 4 with no latest event) and
        // the session's 3 (2 with no latest event).
        9 + 12 + 10 + 13,
    );
}
