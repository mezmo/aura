//! `CancelRun`.

use aura_runtime_proto::aura::runtime::v1 as pb;
use connectrpc::ErrorCode;
use serde_json::json;

use crate::expected::{
    RunSummary, accepted, event, followed, heartbeat, lifecycle, session_info, started, text_delta,
    usage_reading, with,
};
use crate::support::{
    WAITER, assert_normalized, follow_from_start, json_of, refusal, serve, start_of,
};

fn cancel_of(run: &pb::Run) -> pb::CancelRunRequest {
    pb::CancelRunRequest {
        run_id: run.run_id.clone(),
        reason: Some("the user pressed stop".to_owned()),
        ..Default::default()
    }
}

#[tokio::test]
async fn a_cancel_stops_the_run_and_a_second_finds_it_ended() {
    let served = serve().await;
    let run = served.start(start_of(WAITER)).await;
    let mut stream = served
        .client
        .follow_run(follow_from_start(&run))
        .await
        .expect("the follow opens");
    // The run is cancelled once the waiter has said it is working, so the
    // stop comes after that on the stream.
    let mut messages = Vec::new();
    while messages.len() < 5 {
        messages.push(crate::next_message!(stream).expect("the run goes on"));
    }

    let stopping = served
        .client
        .cancel_run(cancel_of(&run))
        .await
        .expect("the cancel is taken")
        .into_owned();
    // The waiter does not notice the stop, so the run ends once the runtime
    // drops its stream.
    while let Some(message) = crate::next_message!(stream) {
        messages.push(message);
    }
    let already_ended = served
        .client
        .cancel_run(cancel_of(&run))
        .await
        .expect("the cancel is answered")
        .into_owned();

    let stop = json!({ "cause": "external", "reason": "the user pressed stop" });
    let events = [
        accepted(WAITER, "Say hello"),
        started(WAITER, "Say hello"),
        session_info(),
        text_delta("Working"),
        lifecycle("stop_requested", stop.clone()),
        usage_reading(json!({})),
        lifecycle("cancelled", with(stop, json!({ "usage": {} }))),
    ];
    let mut followed_events = vec![heartbeat()];
    followed_events.extend(
        events
            .into_iter()
            .zip(1..)
            .map(|(payload, seq)| followed(event(seq, seq, 1, 1, payload))),
    );
    // Each of the 7 events has its time, id, run id and session id
    // replaced, and each summary its run id, session id, start time and two
    // event ids, and the ended run its end time.
    assert_normalized(
        json!([json_of(&messages), stopping, already_ended]),
        json!([
            followed_events,
            {
                "outcome": "CANCEL_OUTCOME_STOPPING",
                "run": waiter_run("STOPPING", (5, 5)).json(json!({})),
            },
            {
                "outcome": "CANCEL_OUTCOME_ALREADY_ENDED",
                "run": waiter_run("CANCELLED", (7, 7)).json(json!({ "endedAtUnixMs": "<time>" })),
            },
        ]),
        28 + 5 + 6,
    );
}

/// The summary of the waiter's run, with the given status and latest
/// event.
fn waiter_run(status: &'static str, latest_event: (u64, u64)) -> RunSummary<'static> {
    RunSummary {
        run: 1,
        session: 1,
        agent: WAITER,
        status,
        first_event: (1, 1),
        latest_event,
    }
}

#[tokio::test]
async fn a_cancel_of_a_run_that_is_not_here_is_not_found() {
    let served = serve().await;

    let error = served
        .client
        .cancel_run(pb::CancelRunRequest {
            run_id: "0190a000-0000-7000-8000-000000000002".to_owned(),
            ..Default::default()
        })
        .await
        .map(|_| ())
        .expect_err("the cancel is refused");

    assert_eq!(
        refusal(&error),
        (ErrorCode::NotFound, "not_found".to_owned())
    );
}

#[tokio::test]
async fn a_cancel_of_a_run_id_that_does_not_parse_is_an_invalid_request() {
    let served = serve().await;

    let error = served
        .client
        .cancel_run(pb::CancelRunRequest {
            run_id: "not a run".to_owned(),
            ..Default::default()
        })
        .await
        .map(|_| ())
        .expect_err("the cancel is refused");

    assert_eq!(
        refusal(&error),
        (
            ErrorCode::InvalidArgument,
            "invalid_request_error".to_owned()
        )
    );
}
