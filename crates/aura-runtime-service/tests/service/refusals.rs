//! The starts `StartRun` refuses, each with its code and word.

use std::time::Duration;

use aura::runtime::Attach;
use aura::session_store::RunStatus;
use aura_events::SessionId;
use aura_events::claim::ClaimToken;
use aura_runtime_proto::WEBHOOK_HEADER;
use aura_runtime_proto::aura::runtime::v1 as pb;
use connectrpc::client::CallOptions;
use connectrpc::{ConnectError, ErrorCode};

use crate::support::{ANSWERER, Served, WAITER, refusal, serve, start_of, start_on, user};

impl Served {
    async fn refused_start(&self, request: pb::StartRunRequest) -> ConnectError {
        self.refused_start_with(request, CallOptions::default())
            .await
    }

    async fn refused_start_with(
        &self,
        request: pb::StartRunRequest,
        options: CallOptions,
    ) -> ConnectError {
        self.client
            .start_run_with_options(request, options)
            .await
            .map(|_| ())
            .expect_err("the start is refused")
    }
}

fn word(code: ErrorCode, word: &str) -> (ErrorCode, String) {
    (code, word.to_owned())
}

#[tokio::test]
async fn a_start_on_a_session_with_a_live_run_is_busy() {
    let served = serve().await;
    served.start(start_on(WAITER, "busy")).await;

    let error = served.refused_start(start_on(ANSWERER, "busy")).await;

    assert_eq!(
        refusal(&error),
        word(ErrorCode::FailedPrecondition, "session_busy")
    );
}

#[tokio::test]
async fn a_start_on_a_session_with_a_claimant_is_claimed() {
    let served = serve().await;
    let session = SessionId::from_name(SessionId::new("claimed").expect("a session name"));
    let _claimant = served
        .runtime
        .attach(&session, Attach::claiming(ClaimToken::mint()))
        .await
        .expect("the claim is taken");

    let error = served.refused_start(start_on(ANSWERER, "claimed")).await;

    assert_eq!(
        refusal(&error),
        word(ErrorCode::FailedPrecondition, "session_claimed")
    );
}

#[tokio::test]
async fn a_start_of_another_agent_than_the_sessions_is_a_mismatch_when_asked() {
    let served = serve().await;
    let first = served.start(start_on(ANSWERER, "mismatch")).await;
    served
        .wait_for_status(&first.run_id, RunStatus::Finished)
        .await;

    let error = served
        .refused_start(pb::StartRunRequest {
            fail_on_agent_mismatch: true,
            ..start_on("other", "mismatch")
        })
        .await;

    assert_eq!(
        refusal(&error),
        word(ErrorCode::FailedPrecondition, "agent_mismatch")
    );
}

#[tokio::test]
async fn a_start_of_an_agent_not_loaded_is_not_found() {
    let served = serve().await;

    let error = served.refused_start(start_of("nobody")).await;

    assert_eq!(
        refusal(&error),
        word(ErrorCode::InvalidArgument, "agent_not_found")
    );
}

#[tokio::test]
async fn a_start_that_does_not_parse_is_an_invalid_request() {
    let served = serve().await;
    let assistant = pb::ChatMessage {
        role: pb::ChatRole::CHAT_ROLE_ASSISTANT.into(),
        content: Some("Hi".to_owned()),
        ..Default::default()
    };
    let requests = [
        (
            "no messages",
            pb::StartRunRequest {
                messages: Vec::new(),
                ..start_of(ANSWERER)
            },
        ),
        (
            "the last message is not the user's",
            pb::StartRunRequest {
                messages: vec![user("Say hello"), assistant],
                ..start_of(ANSWERER)
            },
        ),
        (
            "a timeout of 0",
            pb::StartRunRequest {
                timeout_secs: Some(0),
                ..start_of(ANSWERER)
            },
        ),
        (
            "a timeout over a day",
            pb::StartRunRequest {
                timeout_secs: Some(86_401),
                ..start_of(ANSWERER)
            },
        ),
        (
            "a liveness policy the contract does not have",
            pb::StartRunRequest {
                liveness_policy: buffa::EnumValue::from(7),
                ..start_of(ANSWERER)
            },
        ),
        (
            "a when_busy the contract does not have",
            pb::StartRunRequest {
                when_busy: buffa::EnumValue::from(7),
                ..start_of(ANSWERER)
            },
        ),
        ("a blank session", start_on(ANSWERER, "")),
        (
            "no agent named while several are loaded",
            pb::StartRunRequest {
                agent: None,
                ..start_of(ANSWERER)
            },
        ),
    ];

    for (case, request) in requests {
        let error = served.refused_start(request).await;
        assert_eq!(
            refusal(&error),
            word(ErrorCode::InvalidArgument, "invalid_request_error"),
            "{case}"
        );
    }
}

#[tokio::test]
async fn a_start_while_the_runtime_shuts_down_is_unavailable() {
    let served = serve().await;
    served.runtime.drain(Duration::ZERO).await;

    let error = served.refused_start(start_of(ANSWERER)).await;

    assert_eq!(
        refusal(&error),
        word(ErrorCode::Unavailable, "service_unavailable")
    );
}

#[tokio::test]
async fn a_refused_start_never_repeats_its_secrets() {
    let served = serve().await;
    let webhook = served
        .client
        .start_run_with_options(
            start_of(ANSWERER),
            CallOptions::default().with_header(
                WEBHOOK_HEADER,
                "https://ops:pa55w0rd@hooks.example.com/in?token=t0k",
            ),
        )
        .await
        .map(|_| ())
        .expect_err("the start is refused");
    let mcp_server = served
        .client
        .start_run(pb::StartRunRequest {
            mcp_servers: vec![pb::McpServer {
                name: "tickets".to_owned(),
                url: "https://bot:s3cret@mcp.example.com/t?key=q".to_owned(),
                headers: [("authorization".to_owned(), "Bearer mcp-secret".to_owned())]
                    .into_iter()
                    .collect(),
                ..Default::default()
            }],
            ..start_of(ANSWERER)
        })
        .await
        .map(|_| ())
        .expect_err("the start is refused");

    for error in [webhook, mcp_server] {
        let words = format!("{error} {error:?}");
        for secret in ["pa55w0rd", "t0k", "s3cret", "key=q", "mcp-secret"] {
            assert!(!words.contains(secret), "{secret} in {words}");
        }
    }
}
