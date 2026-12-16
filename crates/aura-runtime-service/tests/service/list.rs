//! `ListRuns`.

use std::collections::BTreeSet;

use aura::session_store::RunStatus;
use aura_runtime_proto::METADATA_HEADER;
use aura_runtime_proto::aura::runtime::v1 as pb;
use connectrpc::ErrorCode;
use connectrpc::client::CallOptions;
use serde_json::json;

use crate::expected::{RunSummary, answered};
use crate::support::{
    ANSWERER, GATED, Served, assert_normalized, refusal, serve, start_of, start_on,
};

impl Served {
    async fn list(&self, request: pb::ListRunsRequest) -> pb::ListRunsResponse {
        self.client
            .list_runs(request)
            .await
            .expect("the runs are listed")
            .into_owned()
    }
}

/// Two finished `answerer` runs on sessions `first` and `second`, then a
/// `gated` run let through to running and held there.
async fn three_runs(served: &Served) -> [pb::Run; 3] {
    let first = served.start(start_on(ANSWERER, "first")).await;
    served
        .wait_for_status(&first.run_id, RunStatus::Finished)
        .await;
    let second = served.start(start_on(ANSWERER, "second")).await;
    served
        .wait_for_status(&second.run_id, RunStatus::Finished)
        .await;
    let going = served.start(start_of(GATED)).await;
    served.gate.add_permits(1);
    // The run's `started` is followed by its `session_info`, number 3.
    served
        .wait_for_status_and_latest_event(&going.run_id, RunStatus::Running, 3)
        .await;
    [first, second, going]
}

fn answered_run(run: u64) -> serde_json::Value {
    RunSummary {
        run,
        session: run,
        agent: ANSWERER,
        status: "FINISHED",
        first_event: (2 * run - 1, 1),
        latest_event: (2 * run, 8),
    }
    .json(answered())
}

#[tokio::test]
async fn runs_are_listed_whole_by_session_by_status_and_by_page() {
    let served = serve().await;
    let [first, ..] = three_runs(&served).await;

    let every_run = served.list(pb::ListRunsRequest::default()).await;
    let on_first = served
        .list(pb::ListRunsRequest {
            session_id: Some(first.session_id.clone()),
            ..Default::default()
        })
        .await;
    let running = served
        .list(pb::ListRunsRequest {
            status: Some(pb::RunStatus::RUN_STATUS_RUNNING.into()),
            ..Default::default()
        })
        .await;
    let first_page = served
        .list(pb::ListRunsRequest {
            limit: Some(1),
            ..Default::default()
        })
        .await;
    let second_page = served
        .list(pb::ListRunsRequest {
            limit: Some(1),
            cursor: first_page.next_cursor.clone(),
            ..Default::default()
        })
        .await;

    let going = RunSummary {
        run: 3,
        session: 3,
        agent: GATED,
        status: "RUNNING",
        first_event: (5, 1),
        latest_event: (6, 3),
    }
    .json(json!({}));
    assert_normalized(
        json!([every_run, on_first, running, first_page, second_page]),
        json!([
            { "runs": [answered_run(1), answered_run(2), going.clone()] },
            { "runs": [answered_run(1)] },
            { "runs": [going] },
            { "runs": [answered_run(1)], "nextCursor": "<run 1>" },
            { "runs": [answered_run(2)], "nextCursor": "<run 2>" },
        ]),
        // Each summary has its run id, session id, start time and two event
        // ids replaced, and a finished run its end time: 6 + 6 + 5, 6, 5,
        // then 6 and 6 with each page's cursor.
        17 + 6 + 5 + 7 + 7,
    );
}

/// The agent `other` answers as `answerer` does, under its own name.
const OTHER: &str = "other";

impl Served {
    /// Starts a run of the given agent with the given `x-aura-metadata`
    /// value, and gives its id.
    async fn start_labelled(&self, agent: &str, labels: &str) -> String {
        self.client
            .start_run_with_options(
                start_of(agent),
                CallOptions::default().with_header(METADATA_HEADER, labels),
            )
            .await
            .expect("the start is accepted")
            .into_owned()
            .run
            .into_option()
            .expect("the start answers with the run")
            .run_id
    }

    /// The ids of the runs a listing gives, in its order.
    async fn ids_listed(&self, request: pb::ListRunsRequest) -> Vec<String> {
        self.list(request)
            .await
            .runs
            .into_iter()
            .map(|run| run.run_id)
            .collect()
    }
}

fn by_agent(agent: &str) -> pb::ListRunsRequest {
    pb::ListRunsRequest {
        agent: Some(agent.to_owned()),
        ..Default::default()
    }
}

#[tokio::test]
async fn a_listing_by_agent_holds_only_that_agents_runs_and_labels_narrow_it() {
    let served = serve().await;
    let answerer_sre = served.start_labelled(ANSWERER, "team:sre").await;
    let other_sre = served.start_labelled(OTHER, "team:sre").await;
    let answerer_ops = served.start_labelled(ANSWERER, "team:ops").await;
    let other_ops = served.start_labelled(OTHER, "team:ops").await;
    let ids = |ids: &[&String]| ids.iter().map(|&id| id.clone()).collect::<BTreeSet<_>>();

    let cases = [
        (Some(ANSWERER), None, ids(&[&answerer_sre, &answerer_ops])),
        (Some(OTHER), None, ids(&[&other_sre, &other_ops])),
        (Some(ANSWERER), Some("team:sre"), ids(&[&answerer_sre])),
        (Some(OTHER), Some("team:ops"), ids(&[&other_ops])),
        (Some(OTHER), Some("team:dev"), ids(&[])),
        (Some(GATED), None, ids(&[])),
        (None, Some("team:sre"), ids(&[&answerer_sre, &other_sre])),
    ];
    for (agent, labels, expected) in cases {
        let listed = served
            .ids_listed(pb::ListRunsRequest {
                agent: agent.map(str::to_owned),
                metadata: labels.into_iter().map(str::to_owned).collect(),
                ..Default::default()
            })
            .await;
        assert_eq!(
            listed.into_iter().collect::<BTreeSet<_>>(),
            expected,
            "{agent:?} {labels:?}"
        );
    }
}

#[tokio::test]
async fn a_listing_by_agent_pages_through_that_agents_runs_alone() {
    let served = serve().await;
    for agent in [OTHER, ANSWERER, OTHER, ANSWERER, OTHER, ANSWERER, OTHER] {
        served.start(start_of(agent)).await;
    }
    let every_answerer_run = served.ids_listed(by_agent(ANSWERER)).await;
    assert_eq!(every_answerer_run.len(), 3, "{every_answerer_run:?}");

    let mut pages = Vec::new();
    let mut cursor = None;
    loop {
        let page = served
            .list(pb::ListRunsRequest {
                limit: Some(1),
                cursor,
                ..by_agent(ANSWERER)
            })
            .await;
        let ids: Vec<String> = page.runs.into_iter().map(|run| run.run_id).collect();
        pages.push((ids, page.next_cursor.clone()));
        match page.next_cursor {
            Some(next) => cursor = Some(next),
            None => break,
        }
    }
    let [first, second, third] = &every_answerer_run[..] else {
        unreachable!("three runs, checked above")
    };
    assert_eq!(
        pages,
        [
            (vec![first.clone()], Some(first.clone())),
            (vec![second.clone()], Some(second.clone())),
            (vec![third.clone()], None),
        ],
        "a page of one, each run of `answerer` alone, the last with no next page"
    );

    let whole = served
        .list(pb::ListRunsRequest {
            limit: Some(3),
            ..by_agent(ANSWERER)
        })
        .await;
    assert_eq!(
        (
            whole
                .runs
                .into_iter()
                .map(|run| run.run_id)
                .collect::<Vec<_>>(),
            whole.next_cursor
        ),
        (every_answerer_run, None),
        "a page that holds every run of the agent has no next page"
    );
}

#[tokio::test]
async fn a_listing_by_an_agent_no_config_loads_is_refused_as_agent_not_found() {
    let served = serve().await;
    served.start(start_of(ANSWERER)).await;

    let error = served
        .client
        .list_runs(by_agent("nobody"))
        .await
        .map(|_| ())
        .expect_err("the listing is refused");

    assert_eq!(
        refusal(&error),
        (ErrorCode::InvalidArgument, "agent_not_found".to_owned())
    );
}
