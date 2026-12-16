//! Starts whose history comes from their session: the run is prepared with
//! the conversation the session's journal holds, its `accepted` names the
//! source, and a start that is not one user message is refused as
//! `POST /aura/runs` refuses it, starting nothing.

use std::sync::Arc;

use aura::session_store::{InMemoryJournalStore, JournalStore, RunStatus};
use aura_events::SessionId;
use aura_runtime_proto::aura::runtime::v1 as pb;
use connectrpc::ErrorCode;
use serde_json::{Value, json};
use wiremock::matchers::any;
use wiremock::{Mock, MockServer, ResponseTemplate};

use crate::support::{
    ANSWERER, Served, follow_from_start, json_of, refusal, serve_configured_agents, serve_with,
    start_on, stores_with_journals, user,
};

/// The agent prepared from its config against the model stand-in.
const AGENT: &str = "kept";

/// A model that answers every request with the text `answer`, streamed as
/// OpenAI chat completion chunks.
async fn model_stand_in() -> MockServer {
    let chunks = [
        json!({ "index": 0, "delta": { "role": "assistant", "content": "answer" }, "finish_reason": null }),
        json!({ "index": 0, "delta": {}, "finish_reason": "stop" }),
    ];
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
    let model = MockServer::start().await;
    Mock::given(any())
        .respond_with(ResponseTemplate::new(200).set_body_raw(body, "text/event-stream"))
        .mount(&model)
        .await;
    model
}

/// The config of an agent whose model is the given stand-in.
fn config_against(model: &MockServer) -> aura_config::Config {
    aura_config::load_config_from_str(&format!(
        r#"
[agent]
name = "{AGENT}"
system_prompt = "You answer."

[agent.llm]
provider = "openai"
api_key = "test-key"
model = "gpt-4o-mini"
base_url = "{uri}/v1"
"#,
        uri = model.uri()
    ))
    .expect("the config loads")
}

/// Each message of a model request as its role and its text.
fn roles_and_texts(request: &Value) -> Vec<(String, String)> {
    request["messages"]
        .as_array()
        .expect("the request has messages")
        .iter()
        .map(|message| {
            let text = match &message["content"] {
                Value::String(text) => text.clone(),
                content => content[0]["text"].as_str().unwrap_or_default().to_owned(),
            };
            (
                message["role"].as_str().unwrap_or_default().to_owned(),
                text,
            )
        })
        .collect()
}

fn authored(content: &str, name: &str) -> pb::ChatMessage {
    pb::ChatMessage {
        name: Some(name.to_owned()),
        ..user(content)
    }
}

fn message(role: pb::ChatRole, content: &str) -> pb::ChatMessage {
    pb::ChatMessage {
        role: role.into(),
        content: Some(content.to_owned()),
        ..Default::default()
    }
}

/// A start of the given agent on the session named `kept`, whose history
/// comes from the session, with the given messages.
fn from_session(agent: &str, messages: Vec<pb::ChatMessage>) -> pb::StartRunRequest {
    pb::StartRunRequest {
        messages,
        history: pb::HistorySource::HISTORY_SOURCE_SESSION.into(),
        ..start_on(agent, "kept")
    }
}

/// The JSON of the given run's `accepted`, once the run has finished.
async fn accepted_of(served: &Served, run: &pb::Run) -> Value {
    served
        .wait_for_status(&run.run_id, RunStatus::Finished)
        .await;
    let messages = served
        .follow(follow_from_start(run))
        .await
        .expect("the run is followed");
    json_of(&messages)
        .as_array()
        .expect("messages write as a list")
        .iter()
        .find_map(|message| message.pointer("/event/lifecycle/accepted"))
        .expect("the run has an accepted")
        .clone()
}

/// A start with `history` `SESSION` and one user message sends the model
/// the session's conversation before its prompt: the earlier run's prompt,
/// by its author, and its answer. Its `accepted` names the source and holds
/// no history, and the earlier run's, whose start supplied its history,
/// names none.
#[tokio::test]
async fn a_start_from_the_session_sends_the_model_the_sessions_conversation() {
    let model = model_stand_in().await;
    let served = serve_configured_agents(vec![config_against(&model)]).await;

    let first = served
        .start(pb::StartRunRequest {
            messages: vec![authored("q1", "U1")],
            ..start_on(AGENT, "kept")
        })
        .await;
    let first_accepted = accepted_of(&served, &first).await;
    let second = served
        .start(from_session(AGENT, vec![authored("q2", "U2")]))
        .await;
    let second_accepted = accepted_of(&served, &second).await;

    let requests = model
        .received_requests()
        .await
        .expect("the stand-in records requests");
    let second_request: Value = serde_json::from_slice(&requests[1].body).expect("a JSON request");
    let expected: Vec<(String, String)> = [
        ("system", "You answer."),
        ("user", "U1: q1"),
        ("assistant", "answer"),
        ("user", "U2: q2"),
    ]
    .into_iter()
    .map(|(role, text)| (role.to_owned(), text.to_owned()))
    .collect();
    assert_eq!(roles_and_texts(&second_request), expected);

    assert_eq!(
        second_accepted["historySource"], "HISTORY_SOURCE_SESSION",
        "{second_accepted}"
    );
    assert_eq!(second_accepted["prompt"], "q2", "{second_accepted}");
    assert_eq!(second_accepted["promptAuthor"], "U2", "{second_accepted}");
    assert!(
        second_accepted.get("history").is_none(),
        "{second_accepted}"
    );
    assert!(
        first_accepted.get("historySource").is_none(),
        "{first_accepted}"
    );
}

/// A `history` the contract does not have, and with `SESSION` any messages
/// but one user message, are an invalid request in `POST /aura/runs`'s
/// words, read before the agent is looked up: no run starts and the
/// session's journal stays empty.
#[tokio::test]
async fn a_start_from_the_session_that_is_not_one_user_message_starts_nothing() {
    let journals = Arc::new(InMemoryJournalStore::new());
    let served = serve_with(stores_with_journals(Arc::clone(&journals) as _)).await;
    let call = pb::ChatMessage {
        tool_calls: vec![pb::ChatToolCall {
            id: "call_1".to_owned(),
            name: "lookup".to_owned(),
            arguments: "{}".to_owned(),
            ..Default::default()
        }],
        ..message(pb::ChatRole::CHAT_ROLE_ASSISTANT, "")
    };
    let answer = pb::ChatMessage {
        tool_call_id: Some("call_1".to_owned()),
        ..message(pb::ChatRole::CHAT_ROLE_TOOL, "42")
    };

    let starts = [
        (
            pb::StartRunRequest {
                history: buffa::EnumValue::from(7),
                ..start_on(ANSWERER, "kept")
            },
            "`history` takes `supplied` or `session`",
        ),
        (
            from_session(
                ANSWERER,
                vec![message(pb::ChatRole::CHAT_ROLE_ASSISTANT, "earlier")],
            ),
            "this start's message is `assistant`",
        ),
        (
            from_session(
                ANSWERER,
                vec![message(pb::ChatRole::CHAT_ROLE_SYSTEM, "be brief")],
            ),
            "this start's message is `system`",
        ),
        (
            from_session(ANSWERER, vec![user("before"), user("q")]),
            "this start sends 2 messages",
        ),
        (
            from_session(ANSWERER, Vec::new()),
            "this start sends 0 messages",
        ),
        (
            from_session(ANSWERER, vec![user("q"), call, answer]),
            "this start sends 3 messages",
        ),
        (
            from_session("no-such-agent", vec![user("before"), user("q")]),
            "this start sends 2 messages",
        ),
    ];
    for (request, why) in starts {
        let error = served
            .client
            .start_run(request)
            .await
            .map(|_| ())
            .expect_err("the start is refused");
        let words = format!("{error} {error:?}");
        assert_eq!(
            refusal(&error),
            (
                ErrorCode::InvalidArgument,
                "invalid_request_error".to_owned()
            ),
            "{why}: {words}"
        );
        assert!(words.contains(why), "{why}: {words}");
    }

    let listed = served
        .client
        .list_runs(pb::ListRunsRequest::default())
        .await
        .expect("the runs are listed")
        .into_owned()
        .runs;
    assert!(listed.is_empty(), "{listed:?}");
    let session = SessionId::from_name(SessionId::new("kept").expect("a session name"));
    assert_eq!(
        journals
            .latest(&session)
            .await
            .expect("the journal store answers"),
        None
    );
}
