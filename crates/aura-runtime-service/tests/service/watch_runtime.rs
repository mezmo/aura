//! `WatchRuntime`, and the SDK's runtime watch reading it.

use std::sync::Arc;
use std::time::Duration;

use aura::runtime::{OPERATOR_EVENTS_CAPACITY, StartIngress, StartRefusalReason, StartRefused};
use aura::session_store::JournalStore;
use aura_events::SessionId;
use aura_events::run::CancelCause;
use aura_runtime_proto::CONTRACT_VERSION_HEADER;
use aura_runtime_proto::aura::runtime::v1 as pb;
use connectrpc::ErrorCode;
use connectrpc::client::{CallOptions, ClientTransport, HttpClient, ServerStream};
use serde_json::{Value, json};

use crate::expected::closing;
use crate::next_message;
use crate::support::{
    JournalStoreRefusingAppends, PATIENCE, Served, WAITER, follow_from_start, json_of, refusal,
    serve, serve_with, start_on, stores_with_journals,
};

/// An open runtime watch, as the generated client reads it.
type RuntimeStream = ServerStream<
    <HttpClient as ClientTransport>::ResponseBody,
    pb::__buffa::view::WatchRuntimeResponseView<'static>,
>;

impl Served {
    /// Opens the runtime watch with the given request and options, and
    /// reads its first heartbeat. The service reads the operator events
    /// from before it answers, so the watch sends every event from here on.
    async fn watching_runtime_with(
        &self,
        request: pb::WatchRuntimeRequest,
        options: CallOptions,
    ) -> RuntimeStream {
        let mut stream = self
            .client
            .watch_runtime_with_options(request, options)
            .await
            .expect("the watch opens");
        let first = next_message!(stream).expect("a first message");
        assert_eq!(json_of(&[first]), json!([{ "heartbeat": {} }]));
        stream
    }

    async fn watching_runtime(&self, request: pb::WatchRuntimeRequest) -> RuntimeStream {
        self.watching_runtime_with(request, CallOptions::default())
            .await
    }

    /// Starts a `waiter` run on the session the given name gives, and waits
    /// until its text is journaled, so the run writes nothing more until it
    /// is stopped.
    async fn working_waiter(&self, session: &str) -> pb::Run {
        let run = self.start(start_on(WAITER, session)).await;
        let mut stream = self
            .client
            .follow_run(follow_from_start(&run))
            .await
            .expect("the run is followed");
        loop {
            let message = next_message!(stream).expect("the run's events go on");
            let message = json_of(&[message])[0].clone();
            if message["event"]["agent"]["type"] == "text_delta" {
                return run;
            }
        }
    }
}

/// The watch's next message that is not a heartbeat, in the contract's
/// JSON.
async fn next_beside_heartbeats(stream: &mut RuntimeStream) -> Value {
    loop {
        let message = next_message!(stream).expect("the watch is still open");
        let message = json_of(&[message])[0].clone();
        if message.get("heartbeat").is_none() {
            return message;
        }
    }
}

fn types(names: &[&str]) -> Vec<String> {
    names.iter().map(|name| (*name).to_owned()).collect()
}

/// A start refused on `POST /aura/runs` as busy, naming no session.
fn busy_start_on_the_runs_api() -> StartRefused {
    StartRefused {
        ingress: StartIngress::RunsApi,
        session_id: None,
        agent: Some("solo".to_owned()),
        reason: StartRefusalReason::SessionBusy,
        status: 409,
    }
}

/// A runtime served over a journal store that refuses appends while armed.
async fn serve_over_refusing_journal() -> (Served, Arc<JournalStoreRefusingAppends>) {
    let journals = Arc::new(JournalStoreRefusingAppends::new());
    let served = serve_with(stores_with_journals(
        Arc::clone(&journals) as Arc<dyn JournalStore>
    ))
    .await;
    (served, journals)
}

/// Stops the given run while the store refuses every append, so the run's
/// `stop_requested`, an event the session owes its journal, is refused
/// until the store takes appends again.
fn stop_while_refused(served: &Served, journals: &JournalStoreRefusingAppends, run: &pb::Run) {
    journals.arm();
    let run = run.run_id.parse().expect("a run id");
    assert!(
        served.runtime.cancel(&run, CancelCause::External, None),
        "the run is stopped"
    );
}

/// The `stop_requested` event of the given run, as `FollowRun` sends it,
/// once the store takes it.
async fn journaled_stop(served: &Served, run: &pb::Run) -> Value {
    let followed = served
        .follow(follow_from_start(run))
        .await
        .expect("the run is followed");
    json_of(&followed)
        .as_array()
        .expect("messages write as a list")
        .iter()
        .find(|message| message["event"]["lifecycle"]["type"] == "stop_requested")
        .map(|message| message["event"].clone())
        .expect("the run's events hold its stop")
}

/// A journal that keeps refusing an event its session owes it comes
/// through as `session_journal_stalled`, from the event's fifth try, naming
/// the event that lands once the store takes it. A start the service
/// refuses comes through as `start_refused`.
#[tokio::test]
async fn a_stalled_journal_and_a_refused_start_come_through() {
    let (served, journals) = serve_over_refusing_journal().await;
    let run = served.working_waiter("s1").await;
    let mut stream = served
        .watching_runtime(pb::WatchRuntimeRequest::default())
        .await;

    stop_while_refused(&served, &journals, &run);
    let stalled = next_beside_heartbeats(&mut stream).await;
    journals.disarm();
    let stop = journaled_stop(&served, &run).await;
    let refused = served
        .client
        .start_run(start_on("nobody", "s2"))
        .await
        .map(|_| ())
        .expect_err("the start is refused");
    let refused_start = loop {
        let message = next_beside_heartbeats(&mut stream).await;
        if message["event"]["type"] == "start_refused" {
            break message;
        }
    };

    assert_eq!(
        stalled,
        json!({ "event": {
            "type": "session_journal_stalled",
            "sessionJournalStalled": {
                "sessionId": run.session_id,
                "runId": run.run_id,
                "eventId": stop["id"],
                "eventType": "stop_requested",
                "attempt": 5,
                "refusalClass": "recoverable",
            },
        }})
    );
    assert_eq!(
        refusal(&refused),
        (ErrorCode::InvalidArgument, "agent_not_found".to_owned())
    );
    let session = SessionId::from_name(SessionId::new("s2").expect("a session name"));
    assert_eq!(
        refused_start,
        json!({ "event": {
            "type": "start_refused",
            "startRefused": {
                "ingress": "runtime_service",
                "sessionId": session.to_string(),
                "agent": "nobody",
                "reason": "agent_not_found",
                "status": 400,
            },
        }})
    );
}

/// `include_types` sends only its types, and `skip_types` every type but
/// its own.
#[tokio::test]
async fn the_filter_keeps_and_skips_types() {
    let (served, journals) = serve_over_refusing_journal().await;
    let mut only_refused_starts = served
        .watching_runtime(pb::WatchRuntimeRequest {
            include_types: types(&["start_refused"]),
            ..Default::default()
        })
        .await;
    let mut all_but_refused_starts = served
        .watching_runtime(pb::WatchRuntimeRequest {
            skip_types: types(&["start_refused"]),
            ..Default::default()
        })
        .await;
    let mut every_event = served.runtime.operator_events();

    served
        .runtime
        .report_start_refused(busy_start_on_the_runs_api());
    let run = served.working_waiter("s1").await;
    stop_while_refused(&served, &journals, &run);
    // The watch of every type reads the stall after the refused start.
    let mut seen = Vec::new();
    while seen.len() < 2 {
        let item = tokio::time::timeout(PATIENCE, futures_util::StreamExt::next(&mut every_event))
            .await
            .expect("an operator event in time")
            .expect("the operator events go on");
        seen.push(item);
    }
    journals.disarm();
    served
        .runtime
        .report_start_refused(busy_start_on_the_runs_api());

    let kept = next_beside_heartbeats(&mut only_refused_starts).await;
    let kept_after = next_beside_heartbeats(&mut only_refused_starts).await;
    let skipped_to = next_beside_heartbeats(&mut all_but_refused_starts).await;
    assert_eq!(kept["event"]["type"], "start_refused", "{kept}");
    assert_eq!(
        kept_after["event"]["type"], "start_refused",
        "the stall between the two refused starts is held back: {kept_after}"
    );
    assert_eq!(
        skipped_to["event"]["type"], "session_journal_stalled",
        "the refused start before the stall is held back: {skipped_to}"
    );
}

/// A filter that does not parse is refused before the watch reads
/// anything: both lists, and a name that is not a runtime event type,
/// names in another case and session event types included.
#[tokio::test]
async fn a_filter_that_does_not_parse_is_an_invalid_request_and_opens_nothing() {
    let served = serve().await;
    let requests = [
        pb::WatchRuntimeRequest {
            include_types: types(&["start_refused"]),
            skip_types: types(&["session_journal_stalled"]),
            ..Default::default()
        },
        pb::WatchRuntimeRequest {
            include_types: types(&["finished"]),
            ..Default::default()
        },
        pb::WatchRuntimeRequest {
            skip_types: types(&["Start_Refused"]),
            ..Default::default()
        },
        pb::WatchRuntimeRequest {
            include_types: types(&[""]),
            ..Default::default()
        },
    ];

    for request in requests {
        let case = format!("{request:?}");
        let mut stream = served
            .client
            .watch_runtime(request)
            .await
            .expect("the call is answered");
        let error = tokio::time::timeout(PATIENCE, stream.message())
            .await
            .expect("an answer in time")
            .map(|message| message.map(|message| message.to_owned_message()))
            .expect_err("the watch is refused before it sends anything");
        assert_eq!(
            refusal(&error),
            (
                ErrorCode::InvalidArgument,
                "invalid_request_error".to_owned()
            ),
            "{case}"
        );
    }
}

/// A reader that has read nothing while more events were sent than the
/// runtime buffers for it gets one `resync` with how many it missed, then
/// the events the buffer still has, then goes on.
#[tokio::test]
async fn a_slow_reader_gets_one_resync_with_the_count_and_goes_on() {
    let served = serve().await;
    let mut stream = served
        .watching_runtime(pb::WatchRuntimeRequest::default())
        .await;
    let missed = 100;

    // Sent with no await between them, so the watch reads none of them
    // until every one is sent.
    for _ in 0..OPERATOR_EVENTS_CAPACITY + missed {
        served
            .runtime
            .report_start_refused(busy_start_on_the_runs_api());
    }
    let resync = next_beside_heartbeats(&mut stream).await;
    let mut kept = 0;
    while kept < OPERATOR_EVENTS_CAPACITY {
        let message = next_beside_heartbeats(&mut stream).await;
        assert_eq!(message["event"]["type"], "start_refused", "{message}");
        kept += 1;
    }
    served.runtime.report_start_refused(StartRefused {
        status: 503,
        reason: StartRefusalReason::ShuttingDown,
        ..busy_start_on_the_runs_api()
    });
    let after = next_beside_heartbeats(&mut stream).await;

    assert_eq!(
        resync,
        json!({ "resync": { "missedEvents": missed.to_string() } })
    );
    assert_eq!(after["event"]["startRefused"]["reason"], "shutting_down");
}

/// Once the server is shutting down with no run going, the watch sends
/// `stream_closing` with `server_shutting_down` and ends.
#[tokio::test]
async fn shutdown_sends_closing_and_ends_the_watch() {
    let served = serve().await;
    let mut stream = served
        .watching_runtime(pb::WatchRuntimeRequest::default())
        .await;

    served.shutting_down.cancel();
    let closing_message = next_beside_heartbeats(&mut stream).await;
    let end = next_message!(stream);

    assert_eq!(
        closing_message,
        closing("SERVER_SHUTTING_DOWN", None),
        "the closing"
    );
    assert!(end.is_none(), "the watch ends after its closing: {end:?}");
}

/// A client of contract version 3 does not know the runtime event kinds,
/// so the watch sends each as `unknown`, with its type name and its JSON as
/// `GET /aura/runtime` sends it.
#[tokio::test]
async fn a_client_of_contract_version_3_reads_each_kind_as_unknown() {
    let (served, journals) = serve_over_refusing_journal().await;
    let mut stream = served
        .watching_runtime_with(
            pb::WatchRuntimeRequest::default(),
            CallOptions::default().with_header(CONTRACT_VERSION_HEADER, "3"),
        )
        .await;
    let run = served.working_waiter("s1").await;

    served
        .runtime
        .report_start_refused(busy_start_on_the_runs_api());
    let refused = next_beside_heartbeats(&mut stream).await;
    stop_while_refused(&served, &journals, &run);
    let stalled = next_beside_heartbeats(&mut stream).await;
    journals.disarm();
    let stop = journaled_stop(&served, &run).await;

    assert_eq!(refused["event"]["type"], "start_refused");
    assert_eq!(refused["event"]["unknown"]["type"], "start_refused");
    let refused_json: Value = serde_json::from_str(
        refused["event"]["unknown"]["json"]
            .as_str()
            .expect("the JSON is text"),
    )
    .expect("the JSON parses");
    assert_eq!(
        refused_json,
        json!({
            "ingress": "runs_api",
            "session_id": null,
            "agent": "solo",
            "reason": "session_busy",
            "status": 409,
        })
    );
    assert_eq!(stalled["event"]["type"], "session_journal_stalled");
    assert_eq!(
        stalled["event"]["unknown"]["type"],
        "session_journal_stalled"
    );
    let stalled_json: Value = serde_json::from_str(
        stalled["event"]["unknown"]["json"]
            .as_str()
            .expect("the JSON is text"),
    )
    .expect("the JSON parses");
    assert_eq!(
        stalled_json,
        json!({
            "session_id": run.session_id,
            "run_id": run.run_id,
            "event_id": stop["id"],
            "event_type": "stop_requested",
            "attempt": 5,
            "refusal_class": "recoverable",
        })
    );
}

/// The SDK's runtime watch, reading the served contract: a start the
/// service refuses reaches the program as a typed refused start.
#[tokio::test]
async fn the_sdks_runtime_watch_reads_a_refused_start() {
    use aura_sdk::{
        Aura, RefusedStartReason, RuntimeActivity, RuntimeEvent, RuntimeEventFilter,
        StartIngress as SdkStartIngress,
    };
    let served = serve().await;
    let aura = Aura::builder(served.url.parse().expect("the served URL"))
        .build()
        .expect("the client builds");
    let mut watch = aura.watch_runtime(RuntimeEventFilter::Every);

    // The watch opens on its first poll, and sends only what is refused
    // after it opens, so a start is refused again until the watch reads one.
    let activity = tokio::time::timeout(PATIENCE, async {
        loop {
            let refused = served.client.start_run(start_on("nobody", "s2")).await;
            assert!(refused.is_err(), "the start is refused");
            let next = futures_util::StreamExt::next(&mut watch);
            if let Ok(item) = tokio::time::timeout(Duration::from_millis(200), next).await {
                return item;
            }
        }
    })
    .await
    .expect("an item in time")
    .expect("the watch goes on")
    .expect("the item reads");

    let RuntimeActivity::Event(RuntimeEvent::StartRefused(refused)) = activity else {
        panic!("not a refused start: {activity:?}");
    };
    assert_eq!(refused.ingress(), &SdkStartIngress::RuntimeService);
    assert_eq!(refused.reason(), &RefusedStartReason::AgentNotFound);
    assert_eq!(refused.status(), http::StatusCode::BAD_REQUEST);
    assert_eq!(
        refused.agent().map(AsRef::as_ref),
        Some("nobody"),
        "the agent the start named"
    );
}
