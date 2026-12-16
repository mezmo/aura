//! A start that is safe to send again: the `idempotency-key` metadata, a
//! repeated start answered with the first start's run, and the key kept
//! off everything a client reads.

use aura::session_store::RunStatus;
use aura_runtime_proto::aura::runtime::v1 as pb;
use aura_runtime_proto::{CLAIM_TOKEN_HEADER, IDEMPOTENCY_KEY_HEADER};
use connectrpc::ErrorCode;
use connectrpc::client::CallOptions;

use crate::support::{
    ANSWERER, GATED, Served, WAITER, follow_from_start, json_of, refusal, serve, start_of, start_on,
};

/// A key no other text in a run's events holds, so a search for it finds
/// only the key.
const KEY: &str = "retry-7f3a9c";

fn with_key(key: &str) -> CallOptions {
    CallOptions::default().with_header(IDEMPOTENCY_KEY_HEADER, key)
}

impl Served {
    /// The answer to a start sent with the given key.
    async fn start_with_key(
        &self,
        request: pb::StartRunRequest,
        key: &str,
    ) -> pb::StartRunResponse {
        self.client
            .start_run_with_options(request, with_key(key))
            .await
            .expect("the start is answered")
            .into_owned()
    }

    /// The ids of the runs on the given session.
    async fn run_ids_on(&self, session: &str) -> Vec<String> {
        self.client
            .list_runs(pb::ListRunsRequest {
                session_id: Some(session.to_owned()),
                ..Default::default()
            })
            .await
            .expect("the runs are listed")
            .into_owned()
            .runs
            .into_iter()
            .map(|run| run.run_id)
            .collect()
    }
}

fn run_of(answer: &pb::StartRunResponse) -> &pb::Run {
    answer
        .run
        .as_option()
        .expect("the start answers with a run")
}

fn status(run: &pb::Run) -> pb::RunStatus {
    run.status.as_known().expect("a known status")
}

#[tokio::test]
async fn a_start_sent_again_with_its_key_finds_the_first_run_going_queued_or_ended() {
    let served = serve().await;

    let running = served
        .start_with_key(start_on(WAITER, "going"), "going-1")
        .await;
    let running_again = served
        .start_with_key(start_on(WAITER, "going"), "going-1")
        .await;

    let finished = served.start_with_key(start_of(ANSWERER), "ended-1").await;
    served
        .wait_for_status(&run_of(&finished).run_id, RunStatus::Finished)
        .await;
    let finished_again = served.start_with_key(start_of(ANSWERER), "ended-1").await;

    let holding = served.start(start_on(GATED, "line")).await;
    let queue = pb::StartRunRequest {
        when_busy: pb::StartWhenBusy::START_WHEN_BUSY_QUEUE.into(),
        ..start_on(ANSWERER, "line")
    };
    let queued = served.start_with_key(queue.clone(), "queued-1").await;
    let queued_again = served.start_with_key(queue, "queued-1").await;

    for (case, first, again, status_again) in [
        (
            "running",
            &running,
            &running_again,
            pb::RunStatus::RUN_STATUS_RUNNING,
        ),
        (
            "ended",
            &finished,
            &finished_again,
            pb::RunStatus::RUN_STATUS_FINISHED,
        ),
        (
            "queued",
            &queued,
            &queued_again,
            pb::RunStatus::RUN_STATUS_QUEUED,
        ),
    ] {
        assert!(
            !first.found_by_key,
            "{case}: the first start started its run"
        );
        assert!(again.found_by_key, "{case}: the second start found it");
        assert_eq!(run_of(first).run_id, run_of(again).run_id, "{case}");
        if case != "running" {
            assert_eq!(status(run_of(again)), status_again, "{case}");
        }
    }
    assert_eq!(
        served.run_ids_on(&run_of(&running).session_id).await,
        [run_of(&running).run_id.clone()],
        "the running run's session holds one run"
    );
    assert_eq!(
        served.run_ids_on(&holding.session_id).await.len(),
        2,
        "the queue's session holds the holding run and one queued run"
    );
}

#[tokio::test]
async fn starts_with_different_keys_or_none_start_different_runs() {
    let served = serve().await;

    let first = served.start_with_key(start_of(ANSWERER), "key-a").await;
    let second = served.start_with_key(start_of(ANSWERER), "key-b").await;
    let unkeyed = served.start(start_of(ANSWERER)).await;
    let unkeyed_again = served.start(start_of(ANSWERER)).await;

    assert!(!first.found_by_key && !second.found_by_key);
    let ids = [
        run_of(&first).run_id.clone(),
        run_of(&second).run_id.clone(),
        unkeyed.run_id,
        unkeyed_again.run_id,
    ];
    let distinct: std::collections::BTreeSet<_> = ids.iter().collect();
    assert_eq!(distinct.len(), ids.len(), "{ids:?}");
}

#[tokio::test]
async fn a_key_is_refused_after_the_claim_token_and_before_the_requests_fields() {
    let served = serve().await;
    let no_messages = pb::StartRunRequest {
        messages: Vec::new(),
        ..start_of(ANSWERER)
    };
    let too_long = "k".repeat(256);

    for (case, key) in [
        ("an empty key", ""),
        ("a key with a space", "with space"),
        ("a key over 255 characters", too_long.as_str()),
    ] {
        let error = served
            .client
            .start_run_with_options(no_messages.clone(), with_key(key))
            .await
            .map(|_| ())
            .expect_err("the start is refused");
        assert_eq!(
            refusal(&error),
            (
                ErrorCode::InvalidArgument,
                "invalid_request_error".to_owned()
            ),
            "{case}"
        );
        let message = error.message.as_deref().unwrap_or_default();
        assert!(
            message.contains(IDEMPOTENCY_KEY_HEADER),
            "{case}: {message}"
        );
    }

    let sent_twice = served
        .client
        .start_run_with_options(
            no_messages.clone(),
            with_key(KEY).with_header(IDEMPOTENCY_KEY_HEADER, KEY),
        )
        .await
        .map(|_| ())
        .expect_err("the start is refused");
    let message = sent_twice.message.as_deref().unwrap_or_default();
    assert!(
        message.contains(IDEMPOTENCY_KEY_HEADER),
        "sent twice: {message}"
    );
    assert!(
        !message.contains(KEY),
        "the refusal repeats the key: {message}"
    );

    let both_malformed = served
        .client
        .start_run_with_options(
            no_messages,
            with_key("with space").with_header(CLAIM_TOKEN_HEADER, "not-a-token"),
        )
        .await
        .map(|_| ())
        .expect_err("the start is refused");
    let message = both_malformed.message.as_deref().unwrap_or_default();
    assert!(
        message.contains(CLAIM_TOKEN_HEADER),
        "the claim token comes first: {message}"
    );
}

#[tokio::test]
async fn no_answer_and_no_event_holds_the_key() {
    let served = serve().await;

    let started = served.start_with_key(start_of(ANSWERER), KEY).await;
    let run = run_of(&started).clone();
    served
        .wait_for_status(&run.run_id, RunStatus::Finished)
        .await;
    let found = served.start_with_key(start_of(ANSWERER), KEY).await;
    let events = served
        .follow(follow_from_start(&run))
        .await
        .expect("the run is followed");
    let listed = served
        .client
        .list_runs(pb::ListRunsRequest::default())
        .await
        .expect("the runs are listed")
        .into_owned();

    for (what, json) in [
        ("the start's answer", serde_json::to_string(&started)),
        ("the found start's answer", serde_json::to_string(&found)),
        ("the run's events", serde_json::to_string(&json_of(&events))),
        ("the listing", serde_json::to_string(&listed)),
    ] {
        let json = json.expect("JSON writes");
        assert!(!json.contains(KEY), "{what} holds the key: {json}");
    }
}
