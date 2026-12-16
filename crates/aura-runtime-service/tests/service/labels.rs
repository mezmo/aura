//! Labels: a start's `x-aura-metadata` pairs, given back on the run and
//! its `accepted` event, and a listing filtered by them.

use std::collections::{BTreeMap, BTreeSet};

use aura_runtime_proto::METADATA_HEADER;
use aura_runtime_proto::aura::runtime::v1 as pb;
use connectrpc::client::CallOptions;
use connectrpc::{ConnectError, ErrorCode};
use http::HeaderValue;
use serde_json::{Value, json};

use crate::support::{ANSWERER, Served, follow_from_start, json_of, refusal, serve, start_of};

/// A secret a label's value could hold, which no refusal may repeat.
const SECRET: &str = "s3cret";

impl Served {
    /// Starts an `answerer` run with one `x-aura-metadata` header for each
    /// given value.
    async fn start_with_labels(&self, header_values: &[&str]) -> pb::Run {
        self.client
            .start_run_with_options(start_of(ANSWERER), label_headers(header_values))
            .await
            .expect("the start is accepted")
            .into_owned()
            .run
            .into_option()
            .expect("the start answers with the run")
    }

    /// The ids of the runs a listing by the given `metadata` values gives.
    async fn ids_of_runs_holding(&self, metadata: &[&str]) -> BTreeSet<String> {
        self.runs_holding(metadata)
            .await
            .into_iter()
            .map(|run| run.run_id)
            .collect()
    }

    /// The runs a listing by the given `metadata` values gives.
    async fn runs_holding(&self, metadata: &[&str]) -> Vec<pb::Run> {
        self.client
            .list_runs(pb::ListRunsRequest {
                metadata: metadata.iter().map(|&list| list.to_owned()).collect(),
                ..Default::default()
            })
            .await
            .expect("the runs are listed")
            .into_owned()
            .runs
    }
}

fn label_headers(header_values: &[&str]) -> CallOptions {
    header_values
        .iter()
        .fold(CallOptions::default(), |options, &value| {
            options.with_header(METADATA_HEADER, value)
        })
}

fn labels(pairs: &[(&str, &str)]) -> BTreeMap<String, String> {
    pairs
        .iter()
        .map(|&(key, value)| (key.to_owned(), value.to_owned()))
        .collect()
}

fn labels_of(run: &pb::Run) -> BTreeMap<String, String> {
    run.metadata
        .iter()
        .map(|(key, value)| (key.clone(), value.clone()))
        .collect()
}

/// The `accepted` event among the given followed messages, as proto3 JSON.
fn accepted_of(messages: &[pb::FollowRunResponse]) -> Value {
    json_of(messages)
        .as_array()
        .expect("messages write as a list")
        .iter()
        .find_map(|message| message["event"]["lifecycle"].get("accepted").cloned())
        .expect("the run's events hold its accepted")
}

/// Checks that the refusal is an invalid request whose message names the
/// given input and whose words hold no label value.
#[track_caller]
fn assert_refused_without_values(error: &ConnectError, input: &str, case: &str) {
    assert_eq!(
        refusal(error),
        (
            ErrorCode::InvalidArgument,
            "invalid_request_error".to_owned()
        ),
        "{case}"
    );
    let message = error.message.as_deref().unwrap_or_default();
    assert!(message.contains(input), "{case}: {message}");
    let words = format!("{error} {error:?}");
    assert!(!words.contains(SECRET), "{case}: {words}");
}

#[tokio::test]
async fn a_starts_labels_come_back_on_its_summary_its_accepted_and_a_listing() {
    let served = serve().await;
    let expected = labels(&[("team", "sre"), ("ticket", "INC-1:a"), ("note", "")]);

    let labelled = served
        .start_with_labels(&[" team : sre , ticket:INC-1:a", "note:"])
        .await;
    let unlabelled = served.start(start_of(ANSWERER)).await;

    assert_eq!(labels_of(&labelled), expected, "the start's summary");
    assert_eq!(labels_of(&unlabelled), BTreeMap::new(), "no labels");

    let labelled_events = served
        .follow(follow_from_start(&labelled))
        .await
        .expect("the run is followed");
    let unlabelled_events = served
        .follow(follow_from_start(&unlabelled))
        .await
        .expect("the run is followed");
    assert_eq!(
        accepted_of(&labelled_events)["metadata"],
        json!({ "team": "sre", "ticket": "INC-1:a", "note": "" }),
        "the run's accepted"
    );
    assert_eq!(
        accepted_of(&unlabelled_events).get("metadata"),
        None,
        "an accepted with no labels"
    );

    let listed: BTreeMap<String, BTreeMap<String, String>> = served
        .runs_holding(&[])
        .await
        .iter()
        .map(|run| (run.run_id.clone(), labels_of(run)))
        .collect();
    assert_eq!(
        listed,
        BTreeMap::from([
            (labelled.run_id, expected),
            (unlabelled.run_id, BTreeMap::new()),
        ]),
        "the listing"
    );
}

#[tokio::test]
async fn a_listing_by_labels_gives_only_the_runs_holding_every_pair() {
    let served = serve().await;
    let sre_ticket = served
        .start_with_labels(&["team:sre,ticket:INC-1"])
        .await
        .run_id;
    let sre = served.start_with_labels(&["team:sre"]).await.run_id;
    let ops_ticket = served
        .start_with_labels(&["team:ops", "ticket:INC-1"])
        .await
        .run_id;
    let unlabelled = served.start(start_of(ANSWERER)).await.run_id;
    let ids = |ids: &[&String]| ids.iter().map(|&id| id.clone()).collect::<BTreeSet<_>>();

    let cases = [
        (&[][..], ids(&[&sre_ticket, &sre, &ops_ticket, &unlabelled])),
        (&["team:sre"][..], ids(&[&sre_ticket, &sre])),
        (&["ticket:INC-1"][..], ids(&[&sre_ticket, &ops_ticket])),
        (&["team:sre", "ticket:INC-1"][..], ids(&[&sre_ticket])),
        (&[" team : sre , ticket:INC-1"][..], ids(&[&sre_ticket])),
        (&["team:sre", "ticket:INC-2"][..], ids(&[])),
        (&["team:"][..], ids(&[])),
    ];
    for (metadata, expected) in cases {
        assert_eq!(
            served.ids_of_runs_holding(metadata).await,
            expected,
            "{metadata:?}"
        );
    }
}

#[tokio::test]
async fn a_start_with_labels_that_do_not_parse_is_refused_without_their_values() {
    let served = serve().await;
    let seventeen_pairs = (0..17)
        .map(|n| format!("k{n}:{SECRET}"))
        .collect::<Vec<_>>()
        .join(",");
    let cases = [
        (
            "a pair with no colon",
            vec![HeaderValue::from_static(SECRET)],
        ),
        (
            "an empty key",
            vec![HeaderValue::from_str(&format!(":{SECRET}")).expect("a header value")],
        ),
        (
            "a key in two headers",
            vec![
                HeaderValue::from_str(&format!("team:{SECRET}")).expect("a header value"),
                HeaderValue::from_str(&format!("team:{SECRET}-too")).expect("a header value"),
            ],
        ),
        (
            "seventeen pairs",
            vec![HeaderValue::from_str(&seventeen_pairs).expect("a header value")],
        ),
        (
            "a value that is not visible ASCII",
            vec![
                HeaderValue::from_bytes(format!("team:{SECRET}\u{e9}").as_bytes())
                    .expect("a header value"),
            ],
        ),
    ];

    for (case, header_values) in cases {
        let options = header_values
            .into_iter()
            .fold(CallOptions::default(), |options, value| {
                options.with_header(METADATA_HEADER, value)
            });
        let error = served
            .client
            .start_run_with_options(start_of(ANSWERER), options)
            .await
            .map(|_| ())
            .expect_err("the start is refused");
        assert_refused_without_values(&error, "`x-aura-metadata`", case);
    }
    assert_eq!(served.runs_holding(&[]).await, Vec::new(), "no run started");
}

#[tokio::test]
async fn a_listing_by_labels_that_do_not_parse_is_refused_without_their_values() {
    let served = serve().await;
    let seventeen_pairs = (0..17)
        .map(|n| format!("k{n}:{SECRET}"))
        .collect::<Vec<_>>()
        .join(",");
    let no_colon = SECRET.to_owned();
    let empty_key = format!(":{SECRET}");
    let first_team = format!("team:{SECRET}");
    let second_team = format!("team:{SECRET}-too");
    let cases: [(&str, Vec<&str>); 4] = [
        ("a pair with no colon", vec!["team:sre", &no_colon]),
        ("an empty key", vec![&empty_key]),
        ("a key in two values", vec![&first_team, &second_team]),
        ("seventeen pairs", vec![&seventeen_pairs]),
    ];

    for (case, metadata) in cases {
        let error = served
            .client
            .list_runs(pb::ListRunsRequest {
                metadata: metadata.into_iter().map(str::to_owned).collect(),
                ..Default::default()
            })
            .await
            .map(|_| ())
            .expect_err("the listing is refused");
        assert_refused_without_values(&error, "`metadata`", case);
    }
}
