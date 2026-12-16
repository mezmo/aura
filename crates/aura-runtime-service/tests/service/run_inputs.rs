//! What a start gives its run beside the conversation: the run's own
//! instructions, who wrote each message, MCP servers for the run alone, and
//! the tools its client runs. Each is read with the rules `POST /aura/runs`
//! reads it with, and the run's `accepted` shows what it was given, never a
//! server's headers.

use aura::runtime::RequestedMcpServers;
use aura::session_store::RunStatus;
use aura_runtime_proto::CONTRACT_VERSION_HEADER;
use aura_runtime_proto::aura::runtime::v1 as pb;
use connectrpc::ErrorCode;
use connectrpc::client::CallOptions;
use serde_json::{Value, json};

use crate::support::{
    ANSWERER, CALLER, Served, config, follow_from_start, json_of, refusal, serve_scripted,
    start_of, user,
};

/// The agent whose `mcp_server_allowlist` admits `https://mcp.example.com`.
const CONNECTOR: &str = "connector";

/// Serves `answerer`, which has no allowlist, and `connector`, which has
/// one; both answer "Hello, world.".
async fn serve_with_connector() -> Served {
    let connector = aura_config::load_config_from_str(&format!(
        "[agent]\nname = \"{CONNECTOR}\"\nsystem_prompt = \"p\"\n\
         mcp_server_allowlist = [\"https://mcp.example.com\"]\n\n\
         [agent.llm]\nprovider = \"openai\"\napi_key = \"test-key\"\nmodel = \"gpt-4o\"\n"
    ))
    .expect("the connector's config parses");
    serve_scripted(
        vec![config(ANSWERER), connector],
        aura::runtime::RuntimeStores::in_memory(),
    )
    .await
}

impl Served {
    /// The JSON of the given run's `accepted`, as a client of the given
    /// contract version reads it, once the run has finished.
    async fn accepted_of(&self, run: &pb::Run, version: &str) -> Value {
        self.wait_for_status(&run.run_id, RunStatus::Finished).await;
        let messages = self
            .follow_with(
                follow_from_start(run),
                CallOptions::default().with_header(CONTRACT_VERSION_HEADER, version),
            )
            .await
            .expect("the run is followed");
        let json = json_of(&messages);
        let accepted = json
            .as_array()
            .expect("messages write as a list")
            .iter()
            .find_map(|message| message.pointer("/event/lifecycle/accepted"))
            .expect("the run has an accepted");
        accepted.clone()
    }

    /// The code and word of a start the service refuses, and every way the
    /// refusal prints.
    async fn refused(&self, request: pb::StartRunRequest) -> ((ErrorCode, String), String) {
        let error = self
            .client
            .start_run(request)
            .await
            .map(|_| ())
            .expect_err("the start is refused");
        (refusal(&error), format!("{error} {error:?}"))
    }

    async fn listed_runs(&self) -> usize {
        self.client
            .list_runs(pb::ListRunsRequest::default())
            .await
            .expect("the runs are listed")
            .into_owned()
            .runs
            .len()
    }
}

fn invalid_request() -> (ErrorCode, String) {
    (
        ErrorCode::InvalidArgument,
        "invalid_request_error".to_owned(),
    )
}

fn authored(content: &str, name: &str) -> pb::ChatMessage {
    pb::ChatMessage {
        name: Some(name.to_owned()),
        ..user(content)
    }
}

fn assistant(content: &str) -> pb::ChatMessage {
    pb::ChatMessage {
        role: pb::ChatRole::CHAT_ROLE_ASSISTANT.into(),
        content: Some(content.to_owned()),
        ..Default::default()
    }
}

fn mcp_server(url: &str) -> pb::McpServer {
    pb::McpServer {
        name: "tickets".to_owned(),
        url: url.to_owned(),
        headers: [("authorization".to_owned(), "Bearer s3cret".to_owned())]
            .into_iter()
            .collect(),
        tools: vec!["open_ticket".to_owned()],
        ..Default::default()
    }
}

#[tokio::test]
async fn a_runs_instructions_are_on_its_accepted() {
    let served = serve_with_connector().await;

    let run = served
        .start(pb::StartRunRequest {
            instructions: Some("Answer in French.".to_owned()),
            ..start_of(ANSWERER)
        })
        .await;

    let accepted = served.accepted_of(&run, "3").await;
    assert_eq!(accepted["instructions"], "Answer in French.");
}

#[tokio::test]
async fn blank_instructions_or_more_than_32_kib_start_nothing() {
    let served = serve_with_connector().await;

    for instructions in [" \n ".to_owned(), "x".repeat(32 * 1024 + 1)] {
        let (word, _) = served
            .refused(pb::StartRunRequest {
                instructions: Some(instructions),
                ..start_of(ANSWERER)
            })
            .await;
        assert_eq!(word, invalid_request());
    }
    assert_eq!(served.listed_runs().await, 0);
}

#[tokio::test]
async fn the_authors_of_the_prompt_and_a_history_message_are_on_the_accepted_apart_from_their_text()
{
    let served = serve_with_connector().await;

    let run = served
        .start(pb::StartRunRequest {
            messages: vec![
                authored("hi", "U1"),
                assistant("hello"),
                authored("and then?", "U2"),
            ],
            ..start_of(ANSWERER)
        })
        .await;

    let accepted = served.accepted_of(&run, "3").await;
    assert_eq!(accepted["prompt"], "and then?");
    assert_eq!(accepted["promptAuthor"], "U2");
    let history = accepted["history"].as_array().expect("a history");
    assert_eq!(history[0]["author"], "U1");
    assert_eq!(history[0]["message"]["role"], "user");
    assert_eq!(history[1]["role"], "assistant");
    assert!(history[1].get("author").is_none(), "{}", history[1]);

    // A client of version 2 reads each history message as the message
    // alone, as its history holds only that.
    let accepted = served.accepted_of(&run, "2").await;
    let history = accepted["history"].as_array().expect("a history");
    assert_eq!(history[0]["role"], "user");
    assert!(history[0].get("author").is_none(), "{}", history[0]);
}

#[tokio::test]
async fn a_name_on_a_message_not_the_users_or_one_not_an_author_starts_nothing() {
    let served = serve_with_connector().await;
    let named_assistant = pb::ChatMessage {
        name: Some("U1".to_owned()),
        ..assistant("hello")
    };

    let starts = [
        vec![named_assistant, user("and then?")],
        vec![authored("hi", " ")],
        vec![authored("hi", "U1\nU2")],
        vec![authored("hi", &"x".repeat(65))],
    ];
    for messages in starts {
        let (word, _) = served
            .refused(pb::StartRunRequest {
                messages,
                ..start_of(ANSWERER)
            })
            .await;
        assert_eq!(word, invalid_request());
    }
    assert_eq!(served.listed_runs().await, 0);
}

#[tokio::test]
async fn a_runs_mcp_servers_are_on_its_accepted_without_their_headers() {
    let served = serve_with_connector().await;

    let run = served
        .start(pb::StartRunRequest {
            mcp_servers: vec![mcp_server("https://mcp.example.com/mcp")],
            ..start_of(CONNECTOR)
        })
        .await;

    let accepted = served.accepted_of(&run, "3").await;
    assert_eq!(
        accepted["mcpServers"],
        json!([{
            "name": "tickets",
            "url": "https://mcp.example.com/mcp",
            "tools": ["open_ticket"]
        }])
    );
    let whole_run = served
        .follow(follow_from_start(&run))
        .await
        .expect("the run is followed");
    let words = json_of(&whole_run).to_string();
    assert!(!words.contains("s3cret"), "{words}");
}

#[tokio::test]
async fn an_mcp_server_the_agent_does_not_connect_starts_nothing_and_names_no_secret() {
    let served = serve_with_connector().await;

    let starts = [
        // No allowlist.
        pb::StartRunRequest {
            mcp_servers: vec![mcp_server("https://mcp.example.com/mcp")],
            ..start_of(ANSWERER)
        },
        // A URL outside the allowlist, with a key in its query.
        pb::StartRunRequest {
            mcp_servers: vec![mcp_server("https://elsewhere.example.com/mcp?key=q1")],
            ..start_of(CONNECTOR)
        },
        // A user and password in the URL.
        pb::StartRunRequest {
            mcp_servers: vec![mcp_server("https://bot:pw@mcp.example.com/mcp")],
            ..start_of(CONNECTOR)
        },
        // More servers than a start may name.
        pb::StartRunRequest {
            mcp_servers: (0..=RequestedMcpServers::MAX)
                .map(|n| pb::McpServer {
                    name: format!("s{n}"),
                    ..mcp_server("https://mcp.example.com/mcp")
                })
                .collect(),
            ..start_of(CONNECTOR)
        },
    ];
    for request in starts {
        let (word, words) = served.refused(request).await;
        assert_eq!(word, invalid_request(), "{words}");
        for secret in ["s3cret", "key=q1", "bot:pw"] {
            assert!(!words.contains(secret), "{secret} in {words}");
        }
    }
    assert_eq!(served.listed_runs().await, 0);
}

/// The agent that takes client tools, beside `answerer`, which takes none.
const TAKER: &str = "taker";

/// The config of an agent that takes client tools.
fn taking_config(name: &str) -> aura_config::Config {
    aura_config::load_config_from_str(&format!(
        "[agent]\nname = \"{name}\"\nsystem_prompt = \"p\"\nenable_client_tools = true\n\n\
         [agent.llm]\nprovider = \"openai\"\napi_key = \"test-key\"\nmodel = \"gpt-4o\"\n"
    ))
    .expect("the taking config parses")
}

/// Serves `answerer`, which takes no client tools, `orchestrated`, which
/// takes none either, and `taker` and `caller`, which take them; `caller`
/// calls the client tool `lookup` and the others answer "Hello, world.".
async fn serve_with_client_tools() -> Served {
    let orchestrated = aura_config::load_config_from_str(
        "[agent]\nname = \"orchestrated\"\nsystem_prompt = \"p\"\n\n\
         [agent.llm]\nprovider = \"openai\"\napi_key = \"test-key\"\nmodel = \"gpt-4o\"\n\n\
         [orchestration]\nenabled = true\n",
    )
    .expect("the orchestrated config parses");
    serve_scripted(
        vec![
            config(ANSWERER),
            orchestrated,
            taking_config(TAKER),
            taking_config(CALLER),
        ],
        aura::runtime::RuntimeStores::in_memory(),
    )
    .await
}

fn lookup_tool() -> pb::ClientTool {
    pb::ClientTool {
        name: "lookup".to_owned(),
        description: "Looks a thing up.".to_owned(),
        parameters: buffa::MessageField::some(
            serde_json::from_value(json!({
                "type": "object",
                "properties": { "q": { "type": "string" } }
            }))
            .expect("a JSON object is a struct"),
        ),
        ..Default::default()
    }
}

fn calling_lookup() -> pb::ChatMessage {
    pb::ChatMessage {
        role: pb::ChatRole::CHAT_ROLE_ASSISTANT.into(),
        tool_calls: vec![pb::ChatToolCall {
            id: "call_1".to_owned(),
            name: "lookup".to_owned(),
            arguments: r#"{"q":"x"}"#.to_owned(),
            ..Default::default()
        }],
        ..Default::default()
    }
}

fn answering(call: &str, result: &str) -> pb::ChatMessage {
    pb::ChatMessage {
        role: pb::ChatRole::CHAT_ROLE_TOOL.into(),
        content: Some(result.to_owned()),
        tool_call_id: Some(call.to_owned()),
        ..Default::default()
    }
}

/// A run that calls a client tool ends `finished` with no `completed`, the
/// call's result being the passthrough marker, and its `accepted` holds the
/// tools its start offered. The scripted agent runs no hook, so it sends no
/// `tool_requested`; a prepared agent's is checked where `POST /aura/runs`
/// is.
#[tokio::test]
async fn a_run_that_calls_a_client_tool_finishes_with_the_call_and_no_completed() {
    let served = serve_with_client_tools().await;

    let run = served
        .start(pb::StartRunRequest {
            client_tools: vec![lookup_tool()],
            ..start_of(CALLER)
        })
        .await;

    served
        .wait_for_status(&run.run_id, RunStatus::Finished)
        .await;
    let messages = served
        .follow(follow_from_start(&run))
        .await
        .expect("the run is followed");
    let json = json_of(&messages);
    let events: Vec<&Value> = json
        .as_array()
        .expect("messages write as a list")
        .iter()
        .filter_map(|message| message.get("event"))
        .collect();
    let kinds: Vec<&str> = events
        .iter()
        .filter_map(|event| {
            event
                .pointer("/agent/type")
                .or_else(|| event.pointer("/lifecycle/type"))
                .and_then(Value::as_str)
        })
        .collect();
    assert!(!kinds.contains(&"completed"), "{kinds:?}");
    assert_eq!(kinds.last(), Some(&"finished"), "{kinds:?}");
    let accepted = events
        .iter()
        .find_map(|event| event.pointer("/lifecycle/accepted"))
        .expect("an accepted");
    assert_eq!(
        accepted["clientTools"],
        json!([{
            "name": "lookup",
            "description": "Looks a thing up.",
            "parameters": { "type": "object", "properties": { "q": { "type": "string" } } }
        }])
    );
    let completed_call = events
        .iter()
        .find_map(|event| event.pointer("/agent/toolComplete"))
        .expect("a tool_complete");
    assert_eq!(completed_call["toolCallId"], "call_1");
    let result = completed_call["result"].as_str().expect("a result");
    assert!(result.contains(aura::PASSTHROUGH_MARKER), "{result}");
}

/// A start that ends with a tool's result asks its last user message, by
/// its author, and its `accepted` holds the call and the result in its
/// history.
#[tokio::test]
async fn the_next_start_takes_the_call_and_its_result_in_its_history() {
    let served = serve_with_client_tools().await;

    let run = served
        .start(pb::StartRunRequest {
            messages: vec![
                authored("q", "U1"),
                calling_lookup(),
                answering("call_1", "42"),
            ],
            client_tools: vec![lookup_tool()],
            ..start_of(TAKER)
        })
        .await;

    let accepted = served.accepted_of(&run, "3").await;
    assert_eq!(accepted["prompt"], "q");
    assert_eq!(accepted["promptAuthor"], "U1");
    let history = accepted["history"].as_array().expect("a history");
    assert_eq!(history.len(), 2, "{history:?}");
    assert_eq!(history[0]["role"], "assistant");
    let call = history[0].to_string();
    assert!(call.contains(r#""id":"call_1""#), "{call}");
    assert!(call.contains(r#""name":"lookup""#), "{call}");
    assert_eq!(history[1]["role"], "user");
    let result = history[1].to_string();
    assert!(
        result.contains("call_1") && result.contains("42"),
        "{result}"
    );
}

/// An agent whose config does not set `enable_client_tools`, and an
/// orchestrated agent, refuse a start that offers client tools as
/// `client_tools_not_taken`, starting nothing, and an empty list offers
/// none.
#[tokio::test]
async fn an_agent_that_takes_no_client_tools_refuses_them_and_starts_nothing() {
    let served = serve_with_client_tools().await;

    for agent in [ANSWERER, "orchestrated"] {
        let (word, words) = served
            .refused(pb::StartRunRequest {
                client_tools: vec![lookup_tool()],
                ..start_of(agent)
            })
            .await;
        assert_eq!(
            word,
            (
                ErrorCode::InvalidArgument,
                "client_tools_not_taken".to_owned()
            ),
            "{words}"
        );
    }
    assert_eq!(served.listed_runs().await, 0);

    let run = served.start(start_of(ANSWERER)).await;
    served
        .wait_for_status(&run.run_id, RunStatus::Finished)
        .await;
}

/// A client tool with a blank name or a name given twice, and a tool
/// message that answers no earlier call or has no content, start nothing,
/// and are refused
/// before the agent is looked up, as `POST /aura/runs` refuses them as it
/// reads the body.
#[tokio::test]
async fn a_malformed_client_tool_or_tool_message_starts_nothing() {
    let served = serve_with_client_tools().await;
    let blank = pb::ClientTool {
        name: " ".to_owned(),
        ..lookup_tool()
    };

    let starts = [
        pb::StartRunRequest {
            client_tools: vec![blank],
            ..start_of(TAKER)
        },
        pb::StartRunRequest {
            client_tools: vec![lookup_tool(), lookup_tool()],
            ..start_of(TAKER)
        },
        pb::StartRunRequest {
            messages: vec![
                user("q"),
                calling_lookup(),
                pb::ChatMessage {
                    tool_call_id: None,
                    ..answering("call_1", "42")
                },
            ],
            client_tools: vec![lookup_tool()],
            ..start_of(TAKER)
        },
        pb::StartRunRequest {
            messages: vec![
                user("q"),
                calling_lookup(),
                pb::ChatMessage {
                    content: None,
                    ..answering("call_1", "")
                },
            ],
            client_tools: vec![lookup_tool()],
            ..start_of(TAKER)
        },
        pb::StartRunRequest {
            messages: vec![user("q"), calling_lookup(), answering("call_2", "42")],
            client_tools: vec![lookup_tool()],
            ..start_of("no-such-agent")
        },
    ];
    for request in starts {
        let (word, words) = served.refused(request).await;
        assert_eq!(word, invalid_request(), "{words}");
    }
    assert_eq!(served.listed_runs().await, 0);
}

/// A tool message with empty content answers its call with an empty
/// result, as `POST /aura/runs` takes one.
#[tokio::test]
async fn a_tool_message_with_empty_content_answers_its_call() {
    let served = serve_with_client_tools().await;

    let run = served
        .start(pb::StartRunRequest {
            messages: vec![user("q"), calling_lookup(), answering("call_1", "")],
            client_tools: vec![lookup_tool()],
            ..start_of(TAKER)
        })
        .await;

    let accepted = served.accepted_of(&run, "3").await;
    let history = accepted["history"].as_array().expect("a history");
    assert_eq!(history.len(), 2, "{history:?}");
    let result = history[1].to_string();
    assert!(result.contains("call_1"), "{result}");
}

/// A message's `name` is read before the agent is looked up, as
/// `POST /aura/runs` reads it with the body, so a name on an assistant
/// message is an invalid request, not `client_tools_not_taken` from an
/// agent that takes none nor `agent_not_found`, and starts nothing.
#[tokio::test]
async fn a_name_off_a_user_message_is_refused_before_the_agent_is_looked_up() {
    let served = serve_with_client_tools().await;
    let named_assistant = pb::ChatMessage {
        name: Some("U1".to_owned()),
        ..assistant("hello")
    };

    for agent in [ANSWERER, "no-such-agent"] {
        let (word, words) = served
            .refused(pb::StartRunRequest {
                messages: vec![user("hi"), named_assistant.clone(), user("q")],
                client_tools: vec![lookup_tool()],
                ..start_of(agent)
            })
            .await;
        assert_eq!(word, invalid_request(), "{agent}: {words}");
        assert!(words.contains("`assistant`"), "{agent}: {words}");
    }
    assert_eq!(served.listed_runs().await, 0);
}
