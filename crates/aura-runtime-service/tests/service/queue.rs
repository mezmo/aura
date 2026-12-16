//! A start that queues on a busy session: `when_busy`, the `QUEUED` status
//! and the `queued` event, and how a client of contract version 1 reads
//! them.

use aura::session_store::RunStatus;
use aura_runtime_proto::CONTRACT_VERSION_HEADER;
use aura_runtime_proto::aura::runtime::v1 as pb;
use connectrpc::ErrorCode;
use connectrpc::client::CallOptions;
use serde_json::Value;

use crate::support::{
    ANSWERER, GATED, Served, follow_from_start, json_of, refusal, serve, start_on,
};

/// A start of the given agent on the given session that queues when the
/// session is busy.
fn queued_start_on(agent: &str, session: &str) -> pb::StartRunRequest {
    pb::StartRunRequest {
        when_busy: pb::StartWhenBusy::START_WHEN_BUSY_QUEUE.into(),
        ..start_on(agent, session)
    }
}

fn contract_version(version: &str) -> CallOptions {
    CallOptions::default().with_header(CONTRACT_VERSION_HEADER, version)
}

impl Served {
    /// A `gated` run on the given session, held in preparing until the test
    /// lets it through.
    async fn holding_run_on(&self, session: &str) -> pb::Run {
        let holding = self.start(start_on(GATED, session)).await;
        self.wait_for_status(&holding.run_id, RunStatus::Preparing)
            .await;
        holding
    }

    async fn listed_with(
        &self,
        request: pb::ListRunsRequest,
        options: CallOptions,
    ) -> Vec<pb::Run> {
        self.client
            .list_runs_with_options(request, options)
            .await
            .expect("the runs are listed")
            .into_owned()
            .runs
    }

    /// The type names of the run's events, followed to its ending.
    async fn event_types_of(&self, run: &pb::Run) -> Vec<String> {
        let messages = self
            .follow(follow_from_start(run))
            .await
            .expect("the run is followed");
        json_of(&messages)
            .as_array()
            .expect("messages write as a list")
            .iter()
            .filter_map(|message| {
                let event = message.get("event")?;
                let payload = event.get("lifecycle").or_else(|| event.get("agent"))?;
                payload["type"].as_str().map(str::to_owned)
            })
            .collect()
    }
}

fn status(run: &pb::Run) -> pb::RunStatus {
    run.status.as_known().expect("a known status")
}

#[tokio::test]
async fn a_start_that_queues_waits_and_starts_once_the_run_ahead_has_ended() {
    let served = serve().await;
    let holding = served.holding_run_on("queue").await;

    let queued = served.start(queued_start_on(ANSWERER, "queue")).await;
    let refused = served
        .client
        .start_run(start_on(ANSWERER, "queue"))
        .await
        .map(|_| ())
        .expect_err("a start that does not queue is refused");

    assert_eq!(status(&queued), pb::RunStatus::RUN_STATUS_QUEUED);
    assert_eq!(queued.session_id, holding.session_id);
    assert_eq!(
        refusal(&refused),
        (ErrorCode::FailedPrecondition, "session_busy".to_owned())
    );
    let listed_queued = served
        .listed_with(
            pb::ListRunsRequest {
                status: Some(pb::RunStatus::RUN_STATUS_QUEUED.into()),
                ..Default::default()
            },
            CallOptions::default(),
        )
        .await;
    assert_eq!(
        listed_queued
            .iter()
            .map(|run| run.run_id.as_str())
            .collect::<Vec<_>>(),
        [queued.run_id.as_str()],
        "the listing of queued runs"
    );

    served.gate.add_permits(2);
    served
        .wait_for_status(&queued.run_id, RunStatus::Finished)
        .await;

    assert_eq!(
        served.event_types_of(&queued).await,
        [
            "accepted",
            "queued",
            "started",
            "session_info",
            "text_delta",
            "text_delta",
            "completed",
            "usage",
            "finished",
        ]
    );
}

#[tokio::test]
async fn following_a_run_reads_past_the_events_of_a_run_queued_behind_it() {
    let served = serve().await;
    let holding = served.holding_run_on("behind").await;
    let queued = served.start(queued_start_on(ANSWERER, "behind")).await;

    // The follow is polled first, so it is reading the holding run while
    // the queued run's events are written.
    let (holding_events, ()) = tokio::join!(served.event_types_of(&holding), async {
        served.gate.add_permits(2);
        served
            .wait_for_status(&queued.run_id, RunStatus::Finished)
            .await;
    });

    assert_eq!(holding_events.first().map(String::as_str), Some("accepted"));
    assert_eq!(holding_events.last().map(String::as_str), Some("finished"));
    assert!(
        !holding_events
            .iter()
            .any(|event_type| event_type == "queued"),
        "{holding_events:?}"
    );
}

#[tokio::test]
async fn a_queued_runs_accepted_holds_its_prompt_and_the_history_its_start_gave() {
    let served = serve().await;
    served.holding_run_on("history").await;

    let queued = served
        .start(pb::StartRunRequest {
            messages: vec![
                crate::support::user("Earlier question"),
                pb::ChatMessage {
                    role: pb::ChatRole::CHAT_ROLE_ASSISTANT.into(),
                    content: Some("Earlier answer".to_owned()),
                    ..Default::default()
                },
                crate::support::user("Say hello"),
            ],
            ..queued_start_on(ANSWERER, "history")
        })
        .await;
    served.gate.add_permits(2);
    let messages = served
        .follow(follow_from_start(&queued))
        .await
        .expect("the run is followed");

    let accepted = json_of(&messages)
        .as_array()
        .expect("messages write as a list")
        .iter()
        .find_map(|message| message["event"]["lifecycle"].get("accepted").cloned())
        .expect("the run's events hold its accepted");
    assert_eq!(accepted["prompt"], "Say hello");
    let history: Vec<(Value, Value)> = accepted["history"]
        .as_array()
        .expect("a history")
        .iter()
        .map(|message| (message["role"].clone(), message["content"].clone()))
        .collect();
    assert_eq!(history.len(), 2, "{accepted}");
    assert_eq!(history[0].0, "user");
    assert!(
        history[0].1.to_string().contains("Earlier question"),
        "{accepted}"
    );
    assert_eq!(history[1].0, "assistant");
    assert!(
        history[1].1.to_string().contains("Earlier answer"),
        "{accepted}"
    );
}

#[tokio::test]
async fn a_cancelled_queued_run_ends_without_starting() {
    let served = serve().await;
    served.holding_run_on("cancel").await;
    let queued = served.start(queued_start_on(ANSWERER, "cancel")).await;

    let cancelled = served
        .client
        .cancel_run(pb::CancelRunRequest {
            run_id: queued.run_id.clone(),
            reason: Some("not needed".to_owned()),
            ..Default::default()
        })
        .await
        .expect("the cancel is answered")
        .into_owned();

    assert_eq!(
        cancelled.outcome.as_known(),
        Some(pb::CancelOutcome::CANCEL_OUTCOME_STOPPING)
    );
    served
        .wait_for_status(&queued.run_id, RunStatus::Cancelled)
        .await;
    assert_eq!(
        served.event_types_of(&queued).await,
        ["accepted", "queued", "stop_requested", "cancelled"]
    );
}

#[tokio::test]
async fn a_client_of_contract_version_1_reads_a_queued_run_as_preparing_and_its_queued_as_unknown()
{
    let served = serve().await;
    served.holding_run_on("older client").await;

    let queued = served
        .client
        .start_run_with_options(
            queued_start_on(ANSWERER, "older client"),
            contract_version("1"),
        )
        .await
        .expect("the start is accepted")
        .into_owned()
        .run
        .into_option()
        .expect("the start answers with the run");
    let listed = served
        .listed_with(
            pb::ListRunsRequest {
                session_id: Some(queued.session_id.clone()),
                ..Default::default()
            },
            contract_version("1"),
        )
        .await;

    assert_eq!(status(&queued), pb::RunStatus::RUN_STATUS_PREPARING);
    assert!(
        listed
            .iter()
            .all(|run| status(run) == pb::RunStatus::RUN_STATUS_PREPARING),
        "{listed:?}"
    );

    served.gate.add_permits(2);
    let messages = served
        .follow_with(follow_from_start(&queued), contract_version("1"))
        .await
        .expect("the run is followed");
    let queued_event = json_of(&messages)
        .as_array()
        .expect("messages write as a list")
        .iter()
        .find_map(|message| {
            let lifecycle = message["event"].get("lifecycle")?;
            (lifecycle["type"] == "queued").then(|| lifecycle.clone())
        })
        .expect("the run's events hold its queued");
    assert_eq!(queued_event["unknown"]["type"], "queued", "{queued_event}");
    assert_eq!(
        serde_json::from_str::<Value>(
            queued_event["unknown"]["json"]
                .as_str()
                .expect("the event's JSON")
        )
        .expect("JSON"),
        serde_json::json!({ "type": "queued" })
    );
}
