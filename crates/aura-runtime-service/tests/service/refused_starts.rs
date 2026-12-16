//! Each start `StartRun` refuses before its run is admitted, reported to
//! the runtime's operator events.

use std::time::Duration;

use aura::runtime::{
    OperatorEvent, OperatorEvents, OperatorItem, StartIngress, StartRefusalReason, StartRefused,
};
use aura_events::SessionId;
use aura_runtime_proto::IDEMPOTENCY_KEY_HEADER;
use aura_runtime_proto::aura::runtime::v1 as pb;
use connectrpc::client::CallOptions;
use futures_util::{FutureExt, StreamExt};

use crate::support::{ANSWERER, Served, WAITER, serve, start_of, start_on};

/// The refused starts the given operator events have sent so far.
fn refused_starts_sent(events: &mut OperatorEvents) -> Vec<StartRefused> {
    let mut sent = Vec::new();
    while let Some(Some(item)) = events.next().now_or_never() {
        if let OperatorItem::Event(OperatorEvent::StartRefused(refused)) = item {
            sent.push(refused);
        }
    }
    sent
}

fn session_named(name: &str) -> SessionId {
    SessionId::from_name(SessionId::new(name).expect("a session name"))
}

impl Served {
    /// Sends the given start, which the service refuses, and gives the
    /// refused starts the operator events sent for it.
    async fn refused_starts_reported(&self, request: pb::StartRunRequest) -> Vec<StartRefused> {
        let mut events = self.runtime.operator_events();
        self.client
            .start_run(request)
            .await
            .map(|_| ())
            .expect_err("the start is refused");
        refused_starts_sent(&mut events)
    }
}

#[tokio::test]
async fn a_start_on_a_busy_session_is_reported_once_as_busy_with_409() {
    let served = serve().await;
    served.start(start_on(WAITER, "busy")).await;

    let reported = served
        .refused_starts_reported(start_on(ANSWERER, "busy"))
        .await;

    assert_eq!(
        reported,
        [StartRefused {
            ingress: StartIngress::RuntimeService,
            session_id: Some(session_named("busy")),
            agent: Some(ANSWERER.to_owned()),
            reason: StartRefusalReason::SessionBusy,
            status: 409,
        }]
    );
}

#[tokio::test]
async fn a_start_of_an_unknown_agent_is_reported_once_as_agent_not_found_with_400() {
    let served = serve().await;

    let reported = served
        .refused_starts_reported(start_on("nobody", "unknown agent"))
        .await;

    assert_eq!(
        reported,
        [StartRefused {
            ingress: StartIngress::RuntimeService,
            session_id: Some(session_named("unknown agent")),
            agent: Some("nobody".to_owned()),
            reason: StartRefusalReason::AgentNotFound,
            status: 400,
        }]
    );
}

#[tokio::test]
async fn a_bad_request_is_reported_once_as_invalid_request_with_400() {
    let served = serve().await;

    let reported = served
        .refused_starts_reported(pb::StartRunRequest {
            timeout_secs: Some(0),
            ..start_of(ANSWERER)
        })
        .await;

    assert_eq!(
        reported,
        [StartRefused {
            ingress: StartIngress::RuntimeService,
            session_id: None,
            agent: Some(ANSWERER.to_owned()),
            reason: StartRefusalReason::InvalidRequest,
            status: 400,
        }]
    );
}

#[tokio::test]
async fn a_start_while_shutting_down_is_reported_once_as_shutting_down_with_503() {
    let served = serve().await;
    served.runtime.drain(Duration::ZERO).await;

    let reported = served
        .refused_starts_reported(start_on(ANSWERER, "late"))
        .await;

    assert_eq!(
        reported,
        [StartRefused {
            ingress: StartIngress::RuntimeService,
            session_id: Some(session_named("late")),
            agent: Some(ANSWERER.to_owned()),
            reason: StartRefusalReason::ShuttingDown,
            status: 503,
        }]
    );
}

/// A start the service answers reports nothing, whether it started its run
/// or found the run an earlier start with its key started.
#[tokio::test]
async fn an_answered_start_reports_nothing() {
    let served = serve().await;
    let mut events = served.runtime.operator_events();
    let with_key = || CallOptions::default().with_header(IDEMPOTENCY_KEY_HEADER, "key-1");

    let started = served
        .client
        .start_run_with_options(start_of(ANSWERER), with_key())
        .await
        .expect("the start is answered")
        .into_owned();
    let found = served
        .client
        .start_run_with_options(start_of(ANSWERER), with_key())
        .await
        .expect("the start is answered")
        .into_owned();

    assert!(!started.found_by_key);
    assert!(found.found_by_key, "the second start finds the first's run");
    assert_eq!(refused_starts_sent(&mut events), []);
}
