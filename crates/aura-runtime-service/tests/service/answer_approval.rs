//! `AnswerApproval`, on runs of an agent prepared from its config, whose
//! model and MCP server are stand-ins and whose `[hitl]` gates the MCP
//! server's `echo` tool.

use std::time::Duration;

use aura::RunId;
use aura::hitl::DecisionId;
use aura::session_store::RunStatus;
use aura_runtime_proto::aura::runtime::v1 as pb;
use aura_runtime_proto::aura::runtime::v1::__buffa::oneof::answer_approval_request::Answer;
use connectrpc::ErrorCode;
use serde_json::{Value, json};
use wiremock::{Mock, MockServer, Respond, ResponseTemplate, matchers::any};

use crate::support::{PATIENCE, Served, follow_from_start, json_of, refusal, start_on};

/// The agent whose calls to its MCP server's `echo` wait for an approval.
const APPROVER: &str = "approver";

/// The reason the deny test answers with.
const DENIAL_REASON: &str = "not on a friday";

/// An MCP server over streamable HTTP with the one tool `echo`, which
/// answers every call with `echoed`.
struct McpStandIn;

impl Respond for McpStandIn {
    fn respond(&self, request: &wiremock::Request) -> ResponseTemplate {
        match request.method.as_str() {
            "GET" => return ResponseTemplate::new(405),
            "DELETE" => return ResponseTemplate::new(202),
            _ => {}
        }
        let message: Value = serde_json::from_slice(&request.body).expect("JSON-RPC");
        let Some(id) = message.get("id").cloned() else {
            return ResponseTemplate::new(202);
        };
        let result = match message["method"].as_str().unwrap_or_default() {
            "initialize" => json!({
                "protocolVersion": message["params"]["protocolVersion"],
                "capabilities": { "tools": {} },
                "serverInfo": { "name": "stand-in", "version": "1.0.0" },
            }),
            "tools/list" => json!({ "tools": [{
                "name": "echo",
                "description": "The echo tool.",
                "inputSchema": { "type": "object", "properties": {} },
            }] }),
            "tools/call" => json!({
                "content": [{ "type": "text", "text": "echoed" }],
                "isError": false,
            }),
            method => panic!("the stand-in got an unexpected `{method}`"),
        };
        ResponseTemplate::new(200)
            .insert_header("mcp-session-id", "stand-in-session")
            .set_body_json(json!({ "jsonrpc": "2.0", "id": id, "result": result }))
    }
}

/// A model that streams OpenAI chat completion chunks: a call to `echo`,
/// or the text `done` once the last message is a tool's result.
struct ModelStandIn;

impl ModelStandIn {
    fn stream(chunks: &[Value]) -> ResponseTemplate {
        let mut body: String = chunks
            .iter()
            .map(|delta| {
                let chunk = json!({
                    "id": "c1",
                    "object": "chat.completion.chunk",
                    "created": 0,
                    "model": "gpt-4o-mini",
                    "choices": [delta],
                });
                format!("data: {chunk}\n\n")
            })
            .collect();
        body.push_str("data: [DONE]\n\n");
        ResponseTemplate::new(200).set_body_raw(body, "text/event-stream")
    }
}

impl Respond for ModelStandIn {
    fn respond(&self, request: &wiremock::Request) -> ResponseTemplate {
        let body: Value = serde_json::from_slice(&request.body).expect("a JSON request");
        let last = body["messages"]
            .as_array()
            .and_then(|messages| messages.last())
            .expect("the request has messages");
        if last["role"] == "tool" {
            return Self::stream(&[
                json!({ "index": 0, "delta": { "role": "assistant", "content": "done" }, "finish_reason": null }),
                json!({ "index": 0, "delta": {}, "finish_reason": "stop" }),
            ]);
        }
        Self::stream(&[
            json!({
                "index": 0,
                "delta": {
                    "role": "assistant",
                    "tool_calls": [{
                        "index": 0,
                        "id": "call_1",
                        "type": "function",
                        "function": { "name": "echo", "arguments": "{}" },
                    }],
                },
                "finish_reason": null,
            }),
            json!({ "index": 0, "delta": {}, "finish_reason": "tool_calls" }),
        ])
    }
}

/// The stand-ins and the served `approver`.
struct ServedApprover {
    served: Served,
    mcp: MockServer,
    model: MockServer,
}

impl ServedApprover {
    async fn serve() -> Self {
        let mcp = MockServer::start().await;
        Mock::given(any())
            .respond_with(McpStandIn)
            .mount(&mcp)
            .await;
        let model = MockServer::start().await;
        Mock::given(any())
            .respond_with(ModelStandIn)
            .mount(&model)
            .await;
        let approver = aura_config::load_config_from_str(&format!(
            r#"
[agent]
name = "{APPROVER}"
system_prompt = "You answer."

[agent.llm]
provider = "openai"
api_key = "test-key"
model = "gpt-4o-mini"
base_url = "{model}/v1"

[mcp.servers.tickets]
transport = "http_streamable"
url = "{mcp}/mcp"

[hitl]
require_approval = ["tickets:echo"]

[hitl.route]
mode = "conversational"
timeout_secs = 30
"#,
            model = model.uri(),
            mcp = mcp.uri(),
        ))
        .expect("the config loads");
        let served = crate::support::serve_configured_agents(vec![approver]).await;
        Self { served, mcp, model }
    }

    /// Starts a run of `approver` on the session the given name gives, and
    /// waits until its facts list the approval it waits on.
    async fn run_waiting_on_an_approval(&self, session: &str) -> (pb::Run, DecisionId) {
        let run = self.served.start(start_on(APPROVER, session)).await;
        let run_id: RunId = run.run_id.parse().expect("a run id");
        let decision = tokio::time::timeout(PATIENCE, async {
            loop {
                if let Some(decision) = self.pending_approvals(&run_id).await.first() {
                    return *decision;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("the run asks for the approval in time");
        (run, decision)
    }

    async fn pending_approvals(&self, run: &RunId) -> Vec<DecisionId> {
        self.served
            .runtime
            .run(run)
            .await
            .expect("the store answers")
            .expect("the runtime has the run")
            .facts()
            .run()
            .pending_approvals
            .clone()
    }

    async fn answer(
        &self,
        run_id: &str,
        decision_id: &str,
        answer: Option<Answer>,
    ) -> Result<(), connectrpc::ConnectError> {
        self.served
            .client
            .answer_approval(pb::AnswerApprovalRequest {
                run_id: run_id.to_owned(),
                decision_id: decision_id.to_owned(),
                answer,
                ..Default::default()
            })
            .await
            .map(|_| ())
    }

    async fn mcp_tool_calls(&self) -> usize {
        self.mcp
            .received_requests()
            .await
            .expect("the stand-in records requests")
            .iter()
            .filter(|request| {
                serde_json::from_slice::<Value>(&request.body)
                    .is_ok_and(|message| message["method"] == "tools/call")
            })
            .count()
    }

    async fn model_requests(&self) -> Vec<String> {
        self.model
            .received_requests()
            .await
            .expect("the stand-in records requests")
            .iter()
            .map(|request| String::from_utf8_lossy(&request.body).into_owned())
            .collect()
    }
}

fn allow() -> Option<Answer> {
    Some(Answer::from(pb::AllowCall::default()))
}

fn deny(reason: &str) -> Option<Answer> {
    Some(Answer::from(pb::DenyCall {
        reason: Some(reason.to_owned()),
        ..Default::default()
    }))
}

/// The agent events of the given run's stream, as proto3 JSON, by their
/// wire type names, once the run has ended.
async fn agent_events_of(served: &Served, run: &pb::Run) -> Vec<(String, Value)> {
    let messages = served
        .follow(follow_from_start(run))
        .await
        .expect("the run is followed");
    json_of(&messages)
        .as_array()
        .expect("messages write as a list")
        .iter()
        .filter_map(|message| message.pointer("/event/agent"))
        .map(|agent| {
            let kind = agent["type"].as_str().expect("a type").to_owned();
            (kind, agent.clone())
        })
        .collect()
}

/// The given run's one agent event of the given wire type name.
fn one_event<'a>(events: &'a [(String, Value)], kind: &str) -> &'a Value {
    let mut found = events.iter().filter(|(name, _)| name == kind);
    let (_, event) = found
        .next()
        .unwrap_or_else(|| panic!("no `{kind}` in {events:?}"));
    assert!(found.next().is_none(), "one `{kind}`");
    event
}

/// The run's `approval_pending` names the decision, the call's tool and its
/// server, and allowing it runs the call and lets the run finish.
#[tokio::test]
async fn an_approval_answered_allow_runs_the_call_and_the_run_finishes() {
    let approver = ServedApprover::serve().await;
    let (run, decision) = approver.run_waiting_on_an_approval("allowed").await;
    assert_eq!(approver.mcp_tool_calls().await, 0);

    approver
        .answer(&run.run_id, &decision.to_string(), allow())
        .await
        .expect("the answer is taken");
    approver
        .served
        .wait_for_status(&run.run_id, RunStatus::Finished)
        .await;

    let events = agent_events_of(&approver.served, &run).await;
    let pending = one_event(&events, "approval_pending");
    assert_eq!(
        pending["approvalPending"]["decisionId"],
        decision.to_string()
    );
    assert_eq!(pending["approvalPending"]["toolName"], "echo");
    assert_eq!(pending["approvalPending"]["toolNamespace"], "tickets");
    let completed = &one_event(&events, "approval_completed")["approvalCompleted"];
    assert_eq!(completed["decisionId"], decision.to_string());
    assert_eq!(completed["outcome"], json!({ "approved": {} }));
    assert_eq!(
        one_event(&events, "tool_complete")["toolComplete"]["outcome"],
        "success"
    );
    assert_eq!(approver.mcp_tool_calls().await, 1);
    let run_id: RunId = run.run_id.parse().expect("a run id");
    assert!(approver.pending_approvals(&run_id).await.is_empty());
    let model_requests = approver.model_requests().await;
    assert_eq!(model_requests.len(), 2);
    assert!(
        model_requests[1].contains("echoed"),
        "the tool's result reaches the model"
    );
}

/// Denying an approval keeps its call from running: the model reads the
/// denial and its reason as the call's error, and the run goes on to its
/// ending.
#[tokio::test]
async fn an_approval_answered_deny_errors_the_call_and_the_run_goes_on() {
    let approver = ServedApprover::serve().await;
    let (run, decision) = approver.run_waiting_on_an_approval("denied").await;

    approver
        .answer(&run.run_id, &decision.to_string(), deny(DENIAL_REASON))
        .await
        .expect("the answer is taken");
    approver
        .served
        .wait_for_status(&run.run_id, RunStatus::Finished)
        .await;

    let events = agent_events_of(&approver.served, &run).await;
    let completed = &one_event(&events, "approval_completed")["approvalCompleted"];
    assert_eq!(completed["decisionId"], decision.to_string());
    assert_eq!(
        completed["outcome"],
        json!({ "denied": { "reason": DENIAL_REASON } })
    );
    assert_eq!(
        one_event(&events, "tool_complete")["toolComplete"]["outcome"],
        "failure"
    );
    assert_eq!(approver.mcp_tool_calls().await, 0);
    let model_requests = approver.model_requests().await;
    assert_eq!(model_requests.len(), 2, "the run goes on after the denial");
    assert!(
        model_requests[1].contains(DENIAL_REASON),
        "the denial's reason reaches the model"
    );
}

/// A decision id the run does not wait on is not found, and the run still
/// waits on its own.
#[tokio::test]
async fn an_unknown_decision_is_not_found() {
    let approver = ServedApprover::serve().await;
    let (run, decision) = approver.run_waiting_on_an_approval("unknown").await;

    let error = approver
        .answer(&run.run_id, &DecisionId::generate().to_string(), allow())
        .await
        .expect_err("the answer is refused");

    assert_eq!(
        refusal(&error),
        (ErrorCode::NotFound, "not_found".to_owned())
    );
    let run_id: RunId = run.run_id.parse().expect("a run id");
    assert_eq!(approver.pending_approvals(&run_id).await, vec![decision]);
}

/// Answering one run's approval on another run is not found, and leaves
/// the approval waiting.
#[tokio::test]
async fn another_runs_decision_is_not_found() {
    let approver = ServedApprover::serve().await;
    let (first, _) = approver.run_waiting_on_an_approval("first").await;
    let (second, second_decision) = approver.run_waiting_on_an_approval("second").await;

    let error = approver
        .answer(&first.run_id, &second_decision.to_string(), allow())
        .await
        .expect_err("the answer is refused");

    assert_eq!(
        refusal(&error),
        (ErrorCode::NotFound, "not_found".to_owned())
    );
    let second_id: RunId = second.run_id.parse().expect("a run id");
    assert_eq!(
        approver.pending_approvals(&second_id).await,
        vec![second_decision]
    );
    assert_eq!(approver.mcp_tool_calls().await, 0);
}

/// A run id or decision id that is not a UUID, or an answer that neither
/// allows nor denies, is an invalid request; a run nobody holds is not
/// found.
#[tokio::test]
async fn a_malformed_answer_is_invalid_and_an_unknown_run_not_found() {
    let approver = ServedApprover::serve().await;
    let run = RunId::mint().to_string();
    let decision = DecisionId::generate().to_string();
    let invalid = (
        ErrorCode::InvalidArgument,
        "invalid_request_error".to_owned(),
    );

    for (run_id, decision_id, answer) in [
        ("not-a-run", decision.as_str(), allow()),
        (run.as_str(), "not-a-decision", allow()),
        (run.as_str(), decision.as_str(), None),
    ] {
        let error = approver
            .answer(run_id, decision_id, answer)
            .await
            .expect_err("the answer is refused");
        assert_eq!(refusal(&error), invalid, "{run_id} {decision_id}");
    }
    let error = approver
        .answer(&run, &decision, allow())
        .await
        .expect_err("the answer is refused");
    assert_eq!(
        refusal(&error),
        (ErrorCode::NotFound, "not_found".to_owned())
    );
}
