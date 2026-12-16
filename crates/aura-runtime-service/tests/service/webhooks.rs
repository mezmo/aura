//! A start's webhooks: read from its `x-aura-webhook` headers by the
//! server's side of them, refused in their turn among the start's checks,
//! journaled on the run's `accepted`, and followed once the run is accepted.
//! Posting to them is the server's, and its tests cover it.

use std::future::Future;
use std::pin::Pin;
use std::sync::{Arc, Mutex};

use aura::runtime::RunSnapshot;
use aura::session_store::RunStatus;
use aura_events::event_types::EventType;
use aura_events::webhooks::Webhook;
use aura_runtime_proto::aura::runtime::v1 as pb;
use aura_runtime_proto::{CLAIM_TOKEN_HEADER, IDEMPOTENCY_KEY_HEADER, WEBHOOK_HEADER};
use aura_runtime_service::{RunWebhooks, WebhookRefusal};
use connectrpc::client::CallOptions;
use connectrpc::{ConnectError, ErrorCode};
use serde_json::{Value, json};

use crate::support::{
    ANSWERER, NO_WEBHOOKS, Served, config, follow_from_start, json_of, refusal, serve,
    serve_scripted_with_webhooks, start_of,
};

/// The origin the test's server posts to.
const ALLOWED: &str = "https://hooks.example.com";

/// The words [`WebhooksToOneOrigin`] refuses a webhook to another origin
/// with, which hold no URL.
const NOT_ALLOWED: &str = "a webhook's origin is not one this server posts to";

/// The server's side of webhooks in these tests: each `x-aura-webhook`
/// header is one webhook, `<url>; events=<type>,<type>`, to [`ALLOWED`]
/// alone, and each run followed is noted with the webhooks it was
/// followed for.
#[derive(Default)]
struct WebhooksToOneOrigin {
    runs_followed: Mutex<Vec<String>>,
}

impl WebhooksToOneOrigin {
    fn runs_followed(&self) -> Vec<String> {
        self.runs_followed.lock().expect("the lock holds").clone()
    }
}

impl RunWebhooks for WebhooksToOneOrigin {
    fn webhooks_from_headers(
        &self,
        headers: &http::HeaderMap,
    ) -> Result<Vec<Webhook>, WebhookRefusal> {
        headers
            .get_all(WEBHOOK_HEADER)
            .iter()
            .map(|value| {
                let text = value.to_str().map_err(|_| "a webhook that is not text")?;
                let (url, names) = text
                    .split_once("; events=")
                    .ok_or("a webhook with no events")?;
                if !url.starts_with(&format!("{ALLOWED}/")) {
                    return Err(NOT_ALLOWED.into());
                }
                let events = names
                    .split(',')
                    .map(|name| EventType::known(name).ok_or("not an event type"))
                    .collect::<Result<_, _>>()?;
                Ok(Webhook {
                    url: url.to_owned(),
                    events,
                })
            })
            .collect()
    }

    fn follow_run<'a>(
        &'a self,
        snapshot: &'a RunSnapshot,
    ) -> Pin<Box<dyn Future<Output = ()> + Send + 'a>> {
        self.runs_followed
            .lock()
            .expect("the lock holds")
            .push(snapshot.facts().run().run_id.to_string());
        Box::pin(std::future::ready(()))
    }
}

/// Serves `answerer` with [`WebhooksToOneOrigin`], and returns it beside
/// the served contract.
async fn serve_with_webhooks() -> (Served, Arc<WebhooksToOneOrigin>) {
    let webhooks = Arc::new(WebhooksToOneOrigin::default());
    let served = serve_scripted_with_webhooks(
        vec![config(ANSWERER)],
        aura::runtime::RuntimeStores::in_memory(),
        Arc::clone(&webhooks) as Arc<dyn RunWebhooks>,
    )
    .await;
    (served, webhooks)
}

fn with_webhook(value: &str) -> CallOptions {
    CallOptions::default().with_header(WEBHOOK_HEADER, value)
}

impl Served {
    async fn start_with(
        &self,
        request: pb::StartRunRequest,
        options: CallOptions,
    ) -> Result<pb::StartRunResponse, ConnectError> {
        self.client
            .start_run_with_options(request, options)
            .await
            .map(|answer| answer.into_owned())
    }

    async fn run_count(&self) -> usize {
        self.client
            .list_runs(pb::ListRunsRequest::default())
            .await
            .expect("the runs are listed")
            .into_owned()
            .runs
            .len()
    }
}

/// Checks that the refusal is an invalid request whose message holds the
/// given words.
#[track_caller]
fn assert_invalid_request_saying(error: &ConnectError, words: &str) {
    assert_eq!(
        refusal(error),
        (
            ErrorCode::InvalidArgument,
            "invalid_request_error".to_owned()
        ),
    );
    let message = error.message.as_deref().unwrap_or_default();
    assert!(message.contains(words), "{words} not in {message}");
}

/// A start's webhooks are journaled on its run's `accepted`, which a
/// follow gives back with each webhook's URL and event type names, and the
/// run is followed once it is accepted.
#[tokio::test]
async fn a_started_run_is_followed_for_its_webhooks_and_its_accepted_names_them() {
    let (served, webhooks) = serve_with_webhooks().await;

    let answer = served
        .start_with(
            start_of(ANSWERER),
            with_webhook(&format!("{ALLOWED}/hook?team=sre; events=finished,failed")).with_header(
                WEBHOOK_HEADER,
                format!("{ALLOWED}/audit; events=tool_complete"),
            ),
        )
        .await
        .expect("the start is accepted");
    assert!(!answer.found_by_key);
    let run = answer
        .run
        .into_option()
        .expect("the start answers with the run");

    assert_eq!(webhooks.runs_followed(), std::slice::from_ref(&run.run_id));
    let messages = served
        .follow(follow_from_start(&run))
        .await
        .expect("the run is followed");
    let accepted = json_of(&messages)
        .as_array()
        .expect("messages write as a list")
        .iter()
        .find_map(|message| message["event"]["lifecycle"].get("accepted").cloned())
        .expect("the run's events hold its accepted");
    assert_eq!(
        accepted["webhooks"],
        json!([
            { "url": "https://hooks.example.com/hook?team=sre", "events": ["failed", "finished"] },
            { "url": "https://hooks.example.com/audit", "events": ["tool_complete"] },
        ])
    );
}

/// A start with no webhook is followed as any started run is, and its
/// `accepted` names none, so the server posts nothing.
#[tokio::test]
async fn a_start_with_no_webhook_has_an_accepted_that_names_none() {
    let (served, webhooks) = serve_with_webhooks().await;

    let run = served.start(start_of(ANSWERER)).await;

    assert_eq!(webhooks.runs_followed(), std::slice::from_ref(&run.run_id));
    let messages = served
        .follow(follow_from_start(&run))
        .await
        .expect("the run is followed");
    let accepted = json_of(&messages)
        .as_array()
        .expect("messages write as a list")
        .iter()
        .find_map(|message| message["event"]["lifecycle"].get("accepted").cloned())
        .expect("the run's events hold its accepted");
    assert_eq!(accepted.get("webhooks"), None::<&Value>);
}

/// A start sent again with its key is answered with the first start's run,
/// which is followed once, by the first start.
#[tokio::test]
async fn a_run_found_by_its_key_is_not_followed_again() {
    let (served, webhooks) = serve_with_webhooks().await;
    let options = || {
        with_webhook(&format!("{ALLOWED}/hook; events=finished"))
            .with_header(IDEMPOTENCY_KEY_HEADER, "retry-webhook-1")
    };

    let first = served
        .start_with(start_of(ANSWERER), options())
        .await
        .expect("the start is accepted");
    let run = first
        .run
        .into_option()
        .expect("the start answers with the run");
    served
        .wait_for_status(&run.run_id, RunStatus::Finished)
        .await;
    let again = served
        .start_with(start_of(ANSWERER), options())
        .await
        .expect("the start is answered");

    assert!(again.found_by_key);
    assert_eq!(
        again.run.into_option().map(|found| found.run_id),
        Some(run.run_id.clone())
    );
    assert_eq!(webhooks.runs_followed(), [run.run_id]);
}

/// A webhook the server's side refuses is an invalid request in the
/// refusal's words, and the start starts nothing and follows nothing.
#[tokio::test]
async fn a_webhook_the_server_refuses_is_an_invalid_request_that_starts_nothing() {
    let (served, webhooks) = serve_with_webhooks().await;

    let error = served
        .start_with(
            start_of(ANSWERER),
            with_webhook("https://elsewhere.example.com/hook?token=t0k; events=finished"),
        )
        .await
        .map(|_| ())
        .expect_err("the start is refused");

    assert_invalid_request_saying(&error, NOT_ALLOWED);
    assert!(!format!("{error} {error:?}").contains("t0k"));
    assert_eq!(served.run_count().await, 0);
    assert!(webhooks.runs_followed().is_empty());
}

/// A server that posts to no webhook refuses any, and the start starts
/// nothing.
#[tokio::test]
async fn with_no_webhooks_taken_any_webhook_is_refused() {
    let served = serve().await;

    let error = served
        .start_with(
            start_of(ANSWERER),
            with_webhook(&format!("{ALLOWED}/hook; events=finished")),
        )
        .await
        .map(|_| ())
        .expect_err("the start is refused");

    assert_invalid_request_saying(&error, NO_WEBHOOKS);
    assert_eq!(served.run_count().await, 0);
}

/// The webhooks are read after the claim token and the idempotency key,
/// and before the request's fields, as `POST /aura/runs` reads them before
/// its body.
#[tokio::test]
async fn the_webhooks_are_refused_after_the_claim_token_and_key_and_before_the_fields() {
    let (served, _webhooks) = serve_with_webhooks().await;
    let bad_fields = pb::StartRunRequest {
        messages: Vec::new(),
        timeout_secs: Some(0),
        ..start_of(ANSWERER)
    };
    let bad_webhook = || with_webhook("https://elsewhere.example.com/hook; events=finished");

    for (case, options, words) in [
        (
            "a bad claim token",
            bad_webhook().with_header(CLAIM_TOKEN_HEADER, "not-a-token"),
            CLAIM_TOKEN_HEADER,
        ),
        (
            "a bad idempotency key",
            bad_webhook().with_header(IDEMPOTENCY_KEY_HEADER, "with space"),
            IDEMPOTENCY_KEY_HEADER,
        ),
        ("bad fields", bad_webhook(), NOT_ALLOWED),
    ] {
        let error = served
            .start_with(bad_fields.clone(), options)
            .await
            .map(|_| ())
            .expect_err("the start is refused");
        let message = error.message.as_deref().unwrap_or_default();
        assert!(message.contains(words), "{case}: {message}");
    }
    assert_eq!(served.run_count().await, 0);
}
