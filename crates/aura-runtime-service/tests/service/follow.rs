//! `StartRun`'s answer and `FollowRun`.

use std::sync::Arc;

use aura::session_store::{InMemoryJournalStore, RunStatus};
use aura_runtime_proto::aura::runtime::v1 as pb;
use aura_runtime_proto::{CLAIM_TOKEN_HEADER, CONTRACT_VERSION_HEADER};
use connectrpc::ErrorCode;
use connectrpc::client::CallOptions;
use serde_json::{Value, json};

use crate::expected::{
    RunSummary, accepted, answered_run_messages, closing, event, event_ref, followed, gap,
    heartbeat, lifecycle, session_info, started, usage_reading,
};
use crate::support::{
    ANSWERER, FAILING, GATED, JournalStoreFailingRangeReads, JournalStoreWithAnUndecodableEntry,
    REASONER, Served, assert_normalized, event_ref_of, follow_from_start, json_of, refusal, serve,
    serve_with, start_of, stores_with_journals,
};

/// Starts an `answerer` run and waits until it has finished.
async fn finished_run(served: &Served) -> pb::Run {
    let run = served.start(start_of(ANSWERER)).await;
    served
        .wait_for_status(&run.run_id, RunStatus::Finished)
        .await;
    run
}

#[tokio::test]
async fn a_start_answers_with_the_run_once_it_is_accepted() {
    let served = serve().await;

    let run = served.start(start_of(GATED)).await;

    let summary = RunSummary {
        run: 1,
        session: 1,
        agent: GATED,
        status: "PREPARING",
        first_event: (1, 1),
        latest_event: (1, 1),
    };
    // runId, sessionId, startedAtUnixMs and the two event ids.
    assert_normalized(json_of(&[run]), json!([summary.json(json!({}))]), 5);
}

#[tokio::test]
async fn a_run_is_followed_from_its_start_to_its_ending() {
    let served = serve().await;
    let run = served.start(start_of(GATED)).await;
    served.gate.add_permits(2);

    let messages = served
        .follow(follow_from_start(&run))
        .await
        .expect("the run is followed");

    let mut expected = vec![heartbeat()];
    expected.extend(answered_run_messages(GATED, 1, 1, 1, 1));
    // Each of the 8 events has its time, id, run id and session id replaced.
    assert_normalized(json_of(&messages), Value::Array(expected), 32);
}

#[tokio::test]
async fn a_follow_after_an_event_sends_only_the_events_after_it() {
    let served = serve().await;
    let run = finished_run(&served).await;
    let from_start = served
        .follow(follow_from_start(&run))
        .await
        .expect("the run is followed");

    let after_fourth = served
        .follow(pb::FollowRunRequest {
            after: Some(event_ref_of(&from_start[4])).into(),
            ..follow_from_start(&run)
        })
        .await
        .expect("the run is followed");

    let mut every_event = vec![heartbeat()];
    every_event.extend(answered_run_messages(ANSWERER, 1, 1, 1, 1));
    let mut events_after_fourth = vec![heartbeat()];
    events_after_fourth.extend(answered_run_messages(ANSWERER, 1, 1, 5, 5));
    // The first follow's 8 events, which give the names, then the 4 after
    // the fourth, each with its time, id, run id and session id replaced.
    assert_normalized(
        json!([json_of(&from_start), json_of(&after_fourth)]),
        json!([every_event, events_after_fourth]),
        32 + 16,
    );
}

#[tokio::test]
async fn a_follow_after_the_runs_ending_sends_only_a_heartbeat() {
    let served = serve().await;
    let run = finished_run(&served).await;
    let from_start = served
        .follow(follow_from_start(&run))
        .await
        .expect("the run is followed");

    let after_ending = served
        .follow(pb::FollowRunRequest {
            after: Some(event_ref_of(&from_start[8])).into(),
            ..follow_from_start(&run)
        })
        .await
        .expect("the run is followed");

    assert_normalized(json_of(&after_ending), json!([heartbeat()]), 0);
}

#[tokio::test]
async fn events_the_journal_no_longer_holds_are_a_gap() {
    // The journal store keeps a session's newest 3 events.
    let served = serve_with(stores_with_journals(Arc::new(
        InMemoryJournalStore::with_bounds(3, 8),
    )))
    .await;
    let run = finished_run(&served).await;

    let messages = served
        .follow(follow_from_start(&run))
        .await
        .expect("the run is followed");

    let mut expected = vec![heartbeat(), gap(None)];
    expected.extend(answered_run_messages(ANSWERER, 1, 1, 6, 1));
    // The 3 events kept, each with its time, id, run id and session id
    // replaced.
    assert_normalized(json_of(&messages), Value::Array(expected), 12);
}

#[tokio::test]
async fn an_event_the_journal_does_not_have_opens_with_a_gap_and_sends_every_event() {
    let served = serve().await;
    let run = finished_run(&served).await;
    let unknown_event = pb::EventRef {
        id: "0190a000-0000-7000-8000-000000000001".to_owned(),
        seq: 4,
        ..Default::default()
    };

    let messages = served
        .follow(pb::FollowRunRequest {
            after: Some(unknown_event).into(),
            ..follow_from_start(&run)
        })
        .await
        .expect("the run is followed");

    // The gap names no event: the stream has sent none, and the client's
    // event is not one the journal has.
    let mut expected = vec![heartbeat(), gap(None)];
    expected.extend(answered_run_messages(ANSWERER, 1, 1, 1, 1));
    // The 8 events, each with its time, id, run id and session id replaced.
    assert_normalized(json_of(&messages), Value::Array(expected), 32);
}

#[tokio::test]
async fn a_store_that_fails_to_read_the_run_closes_the_stream() {
    let journals = Arc::new(JournalStoreFailingRangeReads::new());
    let served = serve_with(stores_with_journals(Arc::clone(&journals) as _)).await;
    let run = finished_run(&served).await;
    let from_start = served
        .follow(follow_from_start(&run))
        .await
        .expect("the run is followed");
    journals.arm();

    let without_after = served
        .follow(follow_from_start(&run))
        .await
        .expect("the stream opens");
    let after_second = served
        .follow(pb::FollowRunRequest {
            after: Some(event_ref_of(&from_start[2])).into(),
            ..follow_from_start(&run)
        })
        .await
        .expect("the stream opens");

    assert_normalized(
        json!([json_of(&without_after), json_of(&after_second)]),
        json!([
            [heartbeat(), closing("STORE_UNAVAILABLE", None)],
            [
                heartbeat(),
                closing("STORE_UNAVAILABLE", Some(event_ref(1, 2)))
            ],
        ]),
        1,
    );
}

#[tokio::test]
async fn a_follow_of_a_run_that_is_not_here_is_not_found() {
    let served = serve().await;

    let error = served
        .follow(pb::FollowRunRequest {
            run_id: "0190a000-0000-7000-8000-000000000002".to_owned(),
            ..Default::default()
        })
        .await
        .expect_err("the follow is refused");

    assert_eq!(
        refusal(&error),
        (ErrorCode::NotFound, "not_found".to_owned())
    );
}

#[tokio::test]
async fn a_follow_that_sends_a_claim_token_is_an_invalid_request() {
    let served = serve().await;
    let run = finished_run(&served).await;

    let error = served
        .follow_with(
            follow_from_start(&run),
            CallOptions::default()
                .with_header(CLAIM_TOKEN_HEADER, "6f1c2a4e-9b3d-4c8e-a1f0-2d5e7b9c0a13"),
        )
        .await
        .expect_err("the follow is refused");

    assert_eq!(
        refusal(&error),
        (
            ErrorCode::InvalidArgument,
            "invalid_request_error".to_owned()
        )
    );
}

/// The token is read before the run id, which does not parse here either.
#[tokio::test]
async fn a_malformed_claim_token_is_refused_before_the_run_id_is_read() {
    let served = serve().await;

    let error = served
        .follow_with(
            pb::FollowRunRequest {
                run_id: "not a run".to_owned(),
                ..Default::default()
            },
            CallOptions::default().with_header(CLAIM_TOKEN_HEADER, "not-a-uuid"),
        )
        .await
        .expect_err("the follow is refused");

    assert_eq!(
        refusal(&error),
        (
            ErrorCode::InvalidArgument,
            "invalid_request_error".to_owned()
        )
    );
    assert!(
        error
            .message
            .as_deref()
            .unwrap_or_default()
            .contains(CLAIM_TOKEN_HEADER),
        "the refusal names the claim token, not the run id: {error:?}"
    );
}

#[tokio::test]
async fn a_follow_that_does_not_parse_is_an_invalid_request() {
    let served = serve().await;
    let run = finished_run(&served).await;
    let event = |id: &str, seq: u64| pb::EventRef {
        id: id.to_owned(),
        seq,
        ..Default::default()
    };
    let requests = [
        pb::FollowRunRequest {
            run_id: "not a run".to_owned(),
            ..Default::default()
        },
        pb::FollowRunRequest {
            after: Some(event("not an event", 1)).into(),
            ..follow_from_start(&run)
        },
        pb::FollowRunRequest {
            after: Some(event("0190a000-0000-7000-8000-000000000001", 0)).into(),
            ..follow_from_start(&run)
        },
    ];

    for request in requests {
        let error = served
            .follow(request)
            .await
            .expect_err("the follow is refused");
        assert_eq!(
            refusal(&error),
            (
                ErrorCode::InvalidArgument,
                "invalid_request_error".to_owned()
            )
        );
    }
}

#[tokio::test]
async fn a_contract_version_this_server_does_not_have_is_an_invalid_request() {
    let served = serve().await;
    let run = finished_run(&served).await;

    let newer = (aura_runtime_proto::CONTRACT_VERSION + 1).to_string();
    for version in [newer.as_str(), "0", "one"] {
        let error = served
            .follow_with(
                follow_from_start(&run),
                CallOptions::default().with_header(CONTRACT_VERSION_HEADER, version),
            )
            .await
            .expect_err("the follow is refused");
        assert_eq!(
            refusal(&error),
            (
                ErrorCode::InvalidArgument,
                "invalid_request_error".to_owned()
            ),
            "version {version}"
        );
    }
}

#[tokio::test]
async fn the_current_and_every_earlier_contract_version_is_served() {
    let served = serve().await;
    let run = finished_run(&served).await;

    for version in ["3", "2", "1"] {
        let messages = served
            .follow_with(
                follow_from_start(&run),
                CallOptions::default().with_header(CONTRACT_VERSION_HEADER, version),
            )
            .await
            .expect("the run is followed");

        let mut expected = vec![heartbeat()];
        expected.extend(answered_run_messages(ANSWERER, 1, 1, 1, 1));
        assert_normalized(json_of(&messages), Value::Array(expected), 32);
    }
}

#[tokio::test]
async fn a_failed_runs_error_is_the_one_clients_are_shown() {
    let served = serve().await;
    let run = served.start(start_of(FAILING)).await;
    served.wait_for_status(&run.run_id, RunStatus::Failed).await;

    let messages = served
        .follow(follow_from_start(&run))
        .await
        .expect("the run is followed");

    // The journal keeps the provider's own error; clients get the message
    // that names the agent's model and leaves the provider's text out.
    let shown_error = "The upstream model provider (openai/gpt-4o) returned an error and the \
                       request could not be completed. Please try again or contact support if \
                       the issue persists.";
    let payloads = [
        accepted(FAILING, "Say hello"),
        started(FAILING, "Say hello"),
        session_info(),
        usage_reading(json!({})),
        lifecycle("failed", json!({ "error": shown_error, "usage": {} })),
    ];
    let mut expected = vec![heartbeat()];
    expected.extend(
        payloads
            .into_iter()
            .zip(1..)
            .map(|(payload, seq)| followed(event(seq, seq, 1, 1, payload))),
    );
    // Each of the 5 events has its time, id, run id and session id replaced.
    assert_normalized(json_of(&messages), Value::Array(expected), 20);
}

#[tokio::test]
async fn a_gap_after_an_undecodable_entry_names_that_entry() {
    let journals = Arc::new(JournalStoreWithAnUndecodableEntry::new());
    let served = serve_with(stores_with_journals(Arc::clone(&journals) as _)).await;
    let run = finished_run(&served).await;
    journals.arm(aura_events::SequenceNumber::try_from(5).expect("a number"));

    let messages = json_of(
        &served
            .follow(follow_from_start(&run))
            .await
            .expect("the run is followed"),
    );

    let messages = messages.as_array().expect("a list of messages");
    let [.., undecodable, gap] = messages.as_slice() else {
        panic!("at least two messages: {messages:?}");
    };
    assert_eq!(undecodable["event"]["seq"], json!("5"), "{undecodable}");
    assert!(
        undecodable["event"]["unknown"].is_object(),
        "the entry at 5 is sent as unknown: {undecodable}"
    );
    assert_eq!(
        gap,
        &json!({ "gap": { "after": {
            "id": undecodable["event"]["id"],
            "seq": "5",
        } } }),
        "the gap names the undecodable entry the client read last"
    );

    let reopened = json_of(
        &served
            .follow(pb::FollowRunRequest {
                after: Some(pb::EventRef {
                    id: undecodable["event"]["id"]
                        .as_str()
                        .expect("an id")
                        .to_owned(),
                    seq: 5,
                    ..Default::default()
                })
                .into(),
                ..follow_from_start(&run)
            })
            .await
            .expect("the run is followed again"),
    );
    let numbers: Vec<&Value> = reopened
        .as_array()
        .expect("a list of messages")
        .iter()
        .map(|message| message.get("event").map_or(message, |event| &event["seq"]))
        .collect();
    assert_eq!(
        numbers,
        [&heartbeat(), &json!("6"), &json!("7"), &json!("8")],
        "a follow after the undecodable entry goes on after it, with no gap"
    );
}

#[tokio::test]
async fn a_run_whose_ending_is_undecodable_is_followed_to_it() {
    let journals = Arc::new(JournalStoreWithAnUndecodableEntry::new());
    let served = serve_with(stores_with_journals(Arc::clone(&journals) as _)).await;
    let run = finished_run(&served).await;
    journals.arm(aura_events::SequenceNumber::try_from(8).expect("a number"));

    let messages = json_of(
        &served
            .follow(follow_from_start(&run))
            .await
            .expect("the run is followed"),
    );
    let messages = messages.as_array().expect("a list of messages");
    let numbers: Vec<&Value> = messages
        .iter()
        .map(|message| message.get("event").map_or(message, |event| &event["seq"]))
        .collect();
    assert_eq!(
        numbers,
        [
            &heartbeat(),
            &json!("1"),
            &json!("2"),
            &json!("3"),
            &json!("4"),
            &json!("5"),
            &json!("6"),
            &json!("7"),
            &json!("8"),
        ],
        "every event is sent, the undecodable ending last, with no gap"
    );
    let ending = messages.last().expect("the ending");
    assert!(
        ending["event"]["unknown"].is_object(),
        "the entry at 8 is sent as unknown: {ending}"
    );

    let reopened = json_of(
        &served
            .follow(pb::FollowRunRequest {
                after: Some(pb::EventRef {
                    id: ending["event"]["id"].as_str().expect("an id").to_owned(),
                    seq: 8,
                    ..Default::default()
                })
                .into(),
                ..follow_from_start(&run)
            })
            .await
            .expect("the run is followed again"),
    );
    assert_eq!(
        reopened,
        json!([heartbeat()]),
        "a follow after the undecodable ending sends nothing more"
    );
}

/// Starts a `reasoner` run and waits until it has finished.
async fn finished_reasoner_run(served: &Served) -> pb::Run {
    let run = served.start(start_of(REASONER)).await;
    served
        .wait_for_status(&run.run_id, RunStatus::Finished)
        .await;
    run
}

/// A follow of the given run from its start that sends only the given
/// event types.
fn follow_only(run: &pb::Run, types: &[&str]) -> pb::FollowRunRequest {
    pb::FollowRunRequest {
        include_types: types.iter().map(|name| (*name).to_owned()).collect(),
        ..follow_from_start(run)
    }
}

/// What each message is: `heartbeat`, `gap`, `closing`, or the `type` of
/// the event it holds.
fn kinds_of(messages: &[pb::FollowRunResponse]) -> Vec<String> {
    let Value::Array(messages) = json_of(messages) else {
        panic!("messages write as a JSON array");
    };
    messages
        .iter()
        .map(|message| {
            let event = &message["event"];
            let event_type = event["agent"]["type"]
                .as_str()
                .or_else(|| event["lifecycle"]["type"].as_str());
            match (event_type, message.as_object()) {
                (Some(event_type), _) => event_type.to_owned(),
                (None, Some(fields)) => fields.keys().next().expect("a message").clone(),
                (None, None) => panic!("a message is an object: {message}"),
            }
        })
        .collect()
}

#[tokio::test]
async fn skip_types_reasoning_leaves_no_reasoning_and_keeps_the_ending() {
    let served = serve().await;
    let run = finished_reasoner_run(&served).await;

    let messages = served
        .follow(pb::FollowRunRequest {
            skip_types: vec!["reasoning".to_owned()],
            ..follow_from_start(&run)
        })
        .await
        .expect("the run is followed");

    assert_eq!(
        kinds_of(&messages),
        [
            "heartbeat",
            "accepted",
            "started",
            "session_info",
            "tool_start",
            "text_delta",
            "text_delta",
            "completed",
            "usage",
            "finished"
        ]
    );
}

#[tokio::test]
async fn include_types_tool_start_still_ends_with_the_ending() {
    let served = serve().await;
    let run = finished_reasoner_run(&served).await;

    let messages = served
        .follow(follow_only(&run, &["tool_start"]))
        .await
        .expect("the run is followed");

    assert_eq!(kinds_of(&messages), ["heartbeat", "tool_start", "finished"]);
}

/// The events after the one resumed after that the filter holds back are
/// skipped, numbers and all, with no gap.
#[tokio::test]
async fn a_follow_resumed_after_the_last_event_a_filtered_follow_sent_has_no_gap() {
    let served = serve().await;
    let run = finished_reasoner_run(&served).await;
    let filtered = served
        .follow(follow_only(&run, &["tool_start"]))
        .await
        .expect("the run is followed");
    let tool_start = event_ref_of(&filtered[1]);

    let resumed = served
        .follow(pb::FollowRunRequest {
            after: Some(tool_start.clone()).into(),
            ..follow_only(&run, &["tool_start"])
        })
        .await
        .expect("the run is followed again");

    assert_eq!(kinds_of(&resumed), ["heartbeat", "finished"]);
    let ending = event_ref_of(&resumed[1]);
    assert!(
        ending.seq > tool_start.seq + 1,
        "the ending's number skips the events held back: {} after {}",
        ending.seq,
        tool_start.seq
    );
}

#[tokio::test]
async fn a_name_that_is_not_an_event_type_is_an_invalid_request() {
    let served = serve().await;
    let run = finished_run(&served).await;

    for (include_types, skip_types, words) in [
        (
            vec!["thinking"],
            vec![],
            "`include_types` names `thinking`, which is not an event type",
        ),
        (
            vec![],
            vec!["Reasoning"],
            "`skip_types` names `Reasoning`, which is not an event type",
        ),
        // Each name is read whole, so commas do not join two names.
        (
            vec!["reasoning,finished"],
            vec![],
            "`include_types` names `reasoning,finished`, which is not an event type",
        ),
        (
            vec!["reasoning"],
            vec!["text_delta"],
            "`include_types` and `skip_types` cannot be given together: give one or neither",
        ),
    ] {
        let error = served
            .follow(pb::FollowRunRequest {
                include_types: include_types
                    .iter()
                    .map(|name| (*name).to_owned())
                    .collect(),
                skip_types: skip_types.iter().map(|name| (*name).to_owned()).collect(),
                ..follow_from_start(&run)
            })
            .await
            .expect_err("the follow is refused");
        assert_eq!(
            refusal(&error),
            (
                ErrorCode::InvalidArgument,
                "invalid_request_error".to_owned()
            ),
            "{include_types:?} {skip_types:?}"
        );
        assert_eq!(error.message.as_deref(), Some(words));
    }
}
