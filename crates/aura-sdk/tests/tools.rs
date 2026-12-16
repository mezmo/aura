//! One tool definition, offered as client tools and, with the
//! `hosted-tools` feature, on a hosted MCP server: the same arguments give
//! the same result either way, and failed calls read alike.

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use aura_sdk::{
    ClientToolCall, HeaderValueError, SecretHeaders, Tool, ToolCallId, ToolContext,
    ToolContextError, ToolFailure, ToolName, Toolbox, ToolboxError,
};
use http::{HeaderMap, HeaderName};
use serde_json::{Map, Value, json};

/// The header that carries who asks, on a hosted call.
const REQUESTER_HEADER: HeaderName = HeaderName::from_static("x-requester");

/// The run's values the greeting tool needs: who asks.
struct Requester(String);

impl ToolContext for Requester {
    fn to_headers(&self) -> Result<SecretHeaders, HeaderValueError> {
        let mut headers = SecretHeaders::new();
        headers.insert(REQUESTER_HEADER, &self.0)?;
        Ok(headers)
    }

    fn from_headers(headers: &HeaderMap) -> Result<Self, ToolContextError> {
        let value = headers
            .get(&REQUESTER_HEADER)
            .ok_or(ToolContextError::MissingHeader(REQUESTER_HEADER))?;
        let requester = value
            .to_str()
            .map_err(|_| ToolContextError::UnreadableHeader(REQUESTER_HEADER))?;
        Ok(Self(requester.to_owned()))
    }
}

fn tool_name(name: &str) -> ToolName {
    ToolName::try_from(name).expect("a tool name")
}

fn object_schema(properties: Value) -> Map<String, Value> {
    let schema = json!({ "type": "object", "properties": properties });
    schema
        .as_object()
        .cloned()
        .expect("a schema is a JSON object")
}

/// A tool that needs nothing from its run and gives its arguments back.
fn echo_tool() -> Tool<()> {
    Tool::new(
        tool_name("echo"),
        "Gives its arguments back.",
        object_schema(json!({ "text": { "type": "string" } })),
        |_run_values, arguments| Box::pin(async move { Ok(json!({ "echoed": arguments })) }),
    )
}

/// A tool that greets as the run's requester, counting the calls that
/// reach it, and fails on an empty name.
fn greet_tool(calls_made: Arc<AtomicUsize>) -> Tool<Requester> {
    Tool::new(
        tool_name("greet"),
        "Greets someone on behalf of whoever asks.",
        object_schema(json!({ "name": { "type": "string" } })),
        move |requester: &Requester, arguments| {
            calls_made.fetch_add(1, Ordering::SeqCst);
            Box::pin(async move {
                match arguments["name"].as_str() {
                    Some(name) if !name.is_empty() => {
                        Ok(json!({ "greeting": format!("hello {name}, from {}", requester.0) }))
                    }
                    _ => Err(ToolFailure::new("`name` is empty")),
                }
            })
        },
    )
}

fn echo_toolbox() -> Toolbox<()> {
    let mut toolbox = Toolbox::new();
    toolbox.insert(echo_tool()).expect("the echo tool");
    toolbox
}

fn greet_toolbox(calls_made: &Arc<AtomicUsize>) -> Toolbox<Requester> {
    let mut toolbox = Toolbox::new();
    toolbox
        .insert(greet_tool(Arc::clone(calls_made)))
        .expect("the greeting tool");
    toolbox
}

fn call(tool: &str, arguments: &str) -> ClientToolCall {
    ClientToolCall::new(
        ToolCallId::try_from("call_1").expect("a call id"),
        tool_name(tool),
        arguments,
    )
}

/// The result the toolbox gives one client tool call.
async fn answered<C>(toolbox: &Toolbox<C>, run_values: &C, tool: &str, arguments: &str) -> String {
    let results = toolbox
        .answer(run_values, vec![call(tool, arguments)])
        .await;
    assert_eq!(results.len(), 1);
    assert_eq!(results[0].call().id().as_ref(), "call_1");
    results[0].result().to_owned()
}

#[test]
fn a_tool_named_twice_is_refused_and_the_toolbox_stays_as_it_was() {
    let mut toolbox = echo_toolbox();
    let refused = toolbox.insert(echo_tool()).expect_err("the second echo");
    assert_eq!(refused, ToolboxError::DuplicateName(tool_name("echo")));
    let offered = toolbox.client_tools();
    let names: Vec<&str> = offered.iter().map(|tool| tool.name().as_ref()).collect();
    assert_eq!(names, ["echo"]);
}

#[test]
fn the_client_tools_offered_are_the_tools_defined() {
    let calls_made = Arc::new(AtomicUsize::new(0));
    let tool = greet_tool(Arc::clone(&calls_made));
    let (description, parameters) = (tool.description().to_owned(), tool.parameters().clone());
    let mut toolbox = Toolbox::new();
    toolbox.insert(tool).expect("the greeting tool");
    let offered = toolbox.client_tools();
    let greet = offered.iter().next().expect("one tool");
    assert_eq!(greet.name(), &tool_name("greet"));
    assert_eq!(greet.description(), description);
    assert_eq!(greet.parameters(), &parameters);
}

#[tokio::test]
async fn client_calls_are_answered_in_order_with_the_tools_output() {
    let toolbox = echo_toolbox();
    let calls = vec![
        ClientToolCall::new(
            ToolCallId::try_from("call_1").expect("a call id"),
            tool_name("echo"),
            r#"{"text": "one"}"#,
        ),
        ClientToolCall::new(
            ToolCallId::try_from("call_2").expect("a call id"),
            tool_name("echo"),
            r#"{"text": "two"}"#,
        ),
    ];
    let results = toolbox.answer(&(), calls).await;
    let answered: Vec<(&str, &str)> = results
        .iter()
        .map(|result| (result.call().id().as_ref(), result.result()))
        .collect();
    assert_eq!(
        answered,
        [
            ("call_1", r#"{"echoed":{"text":"one"}}"#),
            ("call_2", r#"{"echoed":{"text":"two"}}"#),
        ]
    );
}

#[tokio::test]
async fn failed_client_calls_read_as_tool_errors_naming_the_tool() {
    let calls_made = Arc::new(AtomicUsize::new(0));
    let toolbox = greet_toolbox(&calls_made);
    let requester = Requester("ana".to_owned());
    assert_eq!(
        answered(&toolbox, &requester, "nope", "{}").await,
        "Tool returned an error: no tool named `nope`"
    );
    assert_eq!(
        answered(&toolbox, &requester, "greet", "not json").await,
        "Tool returned an error: the arguments of `greet` are wrong: expected ident at line 1 column 2"
    );
    assert_eq!(
        calls_made.load(Ordering::SeqCst),
        0,
        "no call reached the tool"
    );
    assert_eq!(
        answered(&toolbox, &requester, "greet", r#"{"name": ""}"#).await,
        "Tool returned an error: `greet` failed: `name` is empty"
    );
}

#[cfg(feature = "hosted-tools")]
mod hosted {
    use std::sync::atomic::AtomicBool;

    use aura_sdk::{HostToken, HostTokenError, McpServer, McpServerName, ToolHost, ToolsVia};
    use rmcp::ServiceExt;
    use rmcp::model::{CallToolRequestParam, CallToolResult};
    use rmcp::service::RunningService;
    use rmcp::transport::StreamableHttpClientTransport;
    use rmcp::transport::streamable_http_client::StreamableHttpClientTransportConfig;
    use tokio::net::TcpListener;

    use super::*;

    type McpClient = RunningService<rmcp::RoleClient, ()>;

    /// The toolbox served on a local port, with a random token.
    async fn served<C: ToolContext + Send + Sync + 'static>(toolbox: Toolbox<C>) -> ToolHost<C> {
        served_with_token(toolbox, HostToken::random()).await
    }

    /// The toolbox served on a local port, with the given token.
    async fn served_with_token<C: ToolContext + Send + Sync + 'static>(
        toolbox: Toolbox<C>,
        token: HostToken,
    ) -> ToolHost<C> {
        let listener = TcpListener::bind("127.0.0.1:0")
            .await
            .expect("a local port");
        let address = listener.local_addr().expect("the port's address");
        let url = format!("http://{address}/mcp")
            .parse()
            .expect("the host's URL");
        ToolHost::serve(toolbox, listener, url, token)
    }

    fn server_name() -> McpServerName {
        McpServerName::try_from("tools").expect("a server name")
    }

    /// The URL of the host as a client dials it.
    fn url_of<C>(host: &ToolHost<C>) -> String {
        host.url().to_string()
    }

    /// An MCP client as AURA is one for a run, sending the given headers on
    /// every call.
    async fn client(
        url: String,
        headers: HeaderMap,
    ) -> Result<McpClient, Box<rmcp::service::ClientInitializeError>> {
        let http = reqwest::Client::builder()
            .default_headers(headers)
            .build()
            .expect("an HTTP client");
        let transport = StreamableHttpClientTransport::with_client(
            http,
            StreamableHttpClientTransportConfig::with_uri(url),
        );
        ().serve(transport).await.map_err(Box::new)
    }

    /// An MCP client sending the headers of a run's entry for the server.
    async fn client_for_run(entry: &McpServer) -> McpClient {
        client(entry.url().to_string(), headers_of(entry))
            .await
            .expect("the run's headers are let in")
    }

    async fn hosted_call(client: &McpClient, tool: &str, arguments: Value) -> CallToolResult {
        client
            .call_tool(CallToolRequestParam {
                name: tool.to_owned().into(),
                arguments: arguments.as_object().cloned(),
            })
            .await
            .expect("a tool call is answered")
    }

    fn text_of(result: &CallToolResult) -> String {
        result
            .content
            .iter()
            .filter_map(|content| content.as_text().map(|text| text.text.clone()))
            .collect()
    }

    /// The hosted result as a client tool's result reads: the output, or
    /// the words of a failure after what AURA puts before an MCP tool's
    /// error.
    fn as_the_model_reads(result: &CallToolResult) -> String {
        if result.is_error == Some(true) {
            format!("Tool returned an error: {}", text_of(result))
        } else {
            text_of(result)
        }
    }

    fn bearer_of(entry: &McpServer) -> String {
        let (_, value) = entry
            .headers()
            .iter()
            .find(|(name, _)| *name == http::header::AUTHORIZATION)
            .expect("the entry carries the bearer");
        let text = value.to_str().expect("a bearer is text");
        text.strip_prefix("Bearer ")
            .expect("a bearer token")
            .to_owned()
    }

    #[tokio::test]
    async fn one_tool_without_run_values_answers_alike_both_ways() {
        let host = served(echo_toolbox()).await;
        let entry = host
            .mcp_server(server_name(), &())
            .expect("the run's entry");
        let client = client_for_run(&entry).await;
        let listed = client.list_all_tools().await.expect("the tools listed");
        let names: Vec<&str> = listed.iter().map(|tool| tool.name.as_ref()).collect();
        assert_eq!(names, ["echo"]);
        for (tool, arguments) in [("echo", json!({ "text": "hi" })), ("nope", json!({}))] {
            let hosted = hosted_call(&client, tool, arguments.clone()).await;
            let as_client = answered(host.toolbox(), &(), tool, &arguments.to_string()).await;
            assert_eq!(as_the_model_reads(&hosted), as_client, "{tool}");
        }
    }

    #[tokio::test]
    async fn one_tool_with_run_values_answers_alike_both_ways() {
        let calls_made = Arc::new(AtomicUsize::new(0));
        let host = served(greet_toolbox(&calls_made)).await;
        let requester = Requester("ana".to_owned());
        let entry = host
            .mcp_server(server_name(), &requester)
            .expect("the run's entry");
        let tools: Vec<&str> = entry
            .tool_names()
            .expect("the entry names its tools")
            .iter()
            .map(AsRef::as_ref)
            .collect();
        assert_eq!(tools, ["greet"]);
        let client = client_for_run(&entry).await;
        for (tool, arguments, words) in [
            (
                "greet",
                json!({ "name": "bo" }),
                r#"{"greeting":"hello bo, from ana"}"#,
            ),
            (
                "greet",
                json!({ "name": "" }),
                "Tool returned an error: `greet` failed: `name` is empty",
            ),
            (
                "nope",
                json!({}),
                "Tool returned an error: no tool named `nope`",
            ),
        ] {
            let hosted = hosted_call(&client, tool, arguments.clone()).await;
            let as_client =
                answered(host.toolbox(), &requester, tool, &arguments.to_string()).await;
            assert_eq!(as_the_model_reads(&hosted), words, "{tool} hosted");
            assert_eq!(as_client, words, "{tool} as a client tool");
        }
    }

    #[tokio::test]
    async fn a_hosted_call_missing_the_run_values_is_a_tool_error_that_calls_nothing() {
        let calls_made = Arc::new(AtomicUsize::new(0));
        let host = served(greet_toolbox(&calls_made)).await;
        let entry = host
            .mcp_server(server_name(), &Requester("ana".to_owned()))
            .expect("the run's entry");
        let bearer_alone = entry
            .headers()
            .iter()
            .filter(|(name, _)| **name != REQUESTER_HEADER)
            .map(|(name, value)| (name.clone(), value.clone()))
            .collect();
        let client = client(url_of(&host), bearer_alone)
            .await
            .expect("the bearer is let in");
        let result = hosted_call(&client, "greet", json!({ "name": "bo" })).await;
        assert_eq!(result.is_error, Some(true));
        assert_eq!(
            text_of(&result),
            "`greet` was not called: the call carries no `x-requester` header"
        );
        assert_eq!(calls_made.load(Ordering::SeqCst), 0);
    }

    #[tokio::test]
    async fn a_request_without_the_bearer_or_with_another_is_refused() {
        let host = served(echo_toolbox()).await;
        let mut wrong_bearer = HeaderMap::new();
        wrong_bearer.insert(
            http::header::AUTHORIZATION,
            "Bearer 00000000000000000000000000000000"
                .parse()
                .expect("a header value"),
        );
        for headers in [HeaderMap::new(), wrong_bearer] {
            let answer = reqwest::Client::new()
                .post(url_of(&host))
                .headers(headers.clone())
                .header(http::header::CONTENT_TYPE, "application/json")
                .body("{}")
                .send()
                .await
                .expect("an answer");
            assert_eq!(answer.status(), reqwest::StatusCode::UNAUTHORIZED);
            assert!(client(url_of(&host), headers).await.is_err());
        }
    }

    #[tokio::test]
    async fn a_request_without_the_bearer_is_refused_before_its_body_is_read() {
        let host = served(echo_toolbox()).await;
        let body_never_sent = futures::stream::pending::<Result<Vec<u8>, std::io::Error>>();
        let answer = tokio::time::timeout(
            std::time::Duration::from_secs(10),
            reqwest::Client::new()
                .post(url_of(&host))
                .body(reqwest::Body::wrap_stream(body_never_sent))
                .send(),
        )
        .await
        .expect("an answer before the body ends")
        .expect("an answer");
        assert_eq!(answer.status(), reqwest::StatusCode::UNAUTHORIZED);
    }

    #[tokio::test]
    async fn neither_the_token_nor_the_run_values_ever_print() {
        let calls_made = Arc::new(AtomicUsize::new(0));
        let host = served(greet_toolbox(&calls_made)).await;
        let requester = Requester("ana-secret".to_owned());
        let entry = host
            .mcp_server(server_name(), &requester)
            .expect("the run's entry");
        let token = bearer_of(&entry);
        let offer = ToolsVia::HostedServer {
            tools: host.every_tool(),
            name: server_name(),
        };
        let printed = [
            format!("{host:?}"),
            format!("{entry:?}"),
            format!("{offer:?}"),
            format!("{:?}", requester.to_headers().expect("the run's headers")),
            format!("{:?}", entry.headers()),
            format!(
                "{:?}",
                HostToken::try_from(token.as_str()).expect("the host's token")
            ),
        ];
        for text in printed {
            assert!(!text.contains(&token), "{text}");
            assert!(!text.contains("ana-secret"), "{text}");
        }
    }

    #[tokio::test]
    async fn a_dropped_host_takes_no_more_requests() {
        let host = served(echo_toolbox()).await;
        let entry = host
            .mcp_server(server_name(), &())
            .expect("the run's entry");
        let url = url_of(&host);
        drop(host);
        let headers = headers_of(&entry);
        let refused =
            tokio::time::timeout(std::time::Duration::from_secs(10), client(url, headers))
                .await
                .expect("an answer or a refusal in time");
        assert!(refused.is_err());
    }

    /// The headers of a run's entry, as AURA sends them on each call.
    fn headers_of(entry: &McpServer) -> HeaderMap {
        entry
            .headers()
            .iter()
            .map(|(name, value)| (name.clone(), value.clone()))
            .collect()
    }

    #[tokio::test]
    async fn a_run_keeps_calling_its_tools_on_a_host_served_again_with_the_kept_token() {
        let kept = HostToken::try_from("kept-secret-1").expect("a host token");
        let first_host = served_with_token(echo_toolbox(), kept.clone()).await;
        let entry = first_host
            .mcp_server(server_name(), &())
            .expect("the run's entry");
        drop(first_host);

        let served_again = served_with_token(echo_toolbox(), kept).await;
        let client_of_run = client(url_of(&served_again), headers_of(&entry))
            .await
            .expect("the kept token is let in");
        let result = hosted_call(&client_of_run, "echo", json!({ "text": "hi" })).await;
        assert_eq!(text_of(&result), r#"{"echoed":{"text":"hi"}}"#);

        let served_with_another = served(echo_toolbox()).await;
        assert!(
            client(url_of(&served_with_another), headers_of(&entry))
                .await
                .is_err(),
            "a host serving another token refuses the run's entry"
        );
        let answer = reqwest::Client::new()
            .post(url_of(&served_with_another))
            .headers(headers_of(&entry))
            .header(http::header::CONTENT_TYPE, "application/json")
            .body("{}")
            .send()
            .await
            .expect("an answer");
        assert_eq!(answer.status(), reqwest::StatusCode::UNAUTHORIZED);
    }

    #[test]
    fn a_kept_token_is_visible_ascii_and_not_empty() {
        assert_eq!(HostToken::try_from(""), Err(HostTokenError::Empty));
        for refused in ["two words", "tab\there", "caf\u{e9}", "line\nbreak"] {
            assert_eq!(
                HostToken::try_from(refused),
                Err(HostTokenError::NotVisibleAscii),
                "{refused:?}"
            );
        }
        let kept = HostToken::try_from("kept-secret-1").expect("a host token");
        assert_eq!(kept.secret_text(), "kept-secret-1");
        assert!(!format!("{kept:?}").contains("kept-secret-1"));
        assert_eq!(HostToken::random().secret_text().len(), 32);
    }

    /// Sets its flag when it is dropped.
    struct FlagSetOnDrop(Arc<AtomicBool>);

    impl Drop for FlagSetOnDrop {
        fn drop(&mut self) {
            self.0.store(true, Ordering::SeqCst);
        }
    }

    /// A tool whose call never finishes, with flags for when a call has
    /// started and when its work has been dropped.
    fn never_finishing_toolbox(
        call_started: &Arc<AtomicBool>,
        call_dropped: &Arc<AtomicBool>,
    ) -> Toolbox<()> {
        let (call_started, call_dropped) = (Arc::clone(call_started), Arc::clone(call_dropped));
        let mut toolbox = Toolbox::new();
        toolbox
            .insert(Tool::new(
                tool_name("wait_forever"),
                "Never answers.",
                Map::new(),
                move |_run_values, _arguments| {
                    let (call_started, call_dropped) =
                        (Arc::clone(&call_started), Arc::clone(&call_dropped));
                    Box::pin(async move {
                        let _drop_flag = FlagSetOnDrop(call_dropped);
                        call_started.store(true, Ordering::SeqCst);
                        std::future::pending::<()>().await;
                        Ok(Value::Null)
                    })
                },
            ))
            .expect("the never finishing tool");
        toolbox
    }

    /// Waits up to 5s for the flag to be set.
    async fn set_within_5s(flag: &AtomicBool) -> bool {
        let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(5);
        while !flag.load(Ordering::SeqCst) {
            if tokio::time::Instant::now() > deadline {
                return false;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        true
    }

    #[tokio::test]
    async fn a_call_running_when_the_host_drops_ends_and_its_work_is_dropped() {
        let (call_started, call_dropped) = (
            Arc::new(AtomicBool::new(false)),
            Arc::new(AtomicBool::new(false)),
        );
        let host = served(never_finishing_toolbox(&call_started, &call_dropped)).await;
        let entry = host
            .mcp_server(server_name(), &())
            .expect("the run's entry");
        let client_of_run = client_for_run(&entry).await;
        let peer = client_of_run.peer().clone();
        let call = tokio::spawn(async move {
            peer.call_tool(CallToolRequestParam {
                name: "wait_forever".into(),
                arguments: None,
            })
            .await
        });
        assert!(set_within_5s(&call_started).await, "the call started");
        drop(host);

        let result = tokio::time::timeout(std::time::Duration::from_secs(5), call)
            .await
            .expect("the call ends within 5s of the drop")
            .expect("the call's task ran")
            .expect("the caller gets an answer");
        assert_eq!(result.is_error, Some(true), "{result:?}");
        assert_eq!(
            text_of(&result),
            "`wait_forever` was stopped: the tools' host stopped before the call finished"
        );
        assert!(
            set_within_5s(&call_dropped).await,
            "the call's work was dropped"
        );
    }

    /// The rmcp client does not show its session's stream ending, so this
    /// opens one with plain HTTP, as the streamable HTTP transport does.
    #[tokio::test]
    async fn an_open_sessions_stream_ends_when_the_host_drops() {
        let host = served(echo_toolbox()).await;
        let entry = host
            .mcp_server(server_name(), &())
            .expect("the run's entry");
        let http = reqwest::Client::builder()
            .default_headers(headers_of(&entry))
            .build()
            .expect("an HTTP client");
        let accepted = "application/json, text/event-stream";
        let initialized = http
            .post(url_of(&host))
            .header(http::header::ACCEPT, accepted)
            .header(http::header::CONTENT_TYPE, "application/json")
            .body(
                json!({
                    "jsonrpc": "2.0",
                    "id": 1,
                    "method": "initialize",
                    "params": {
                        "protocolVersion": "2025-03-26",
                        "capabilities": {},
                        "clientInfo": { "name": "test", "version": "0" }
                    }
                })
                .to_string(),
            )
            .send()
            .await
            .expect("the session starts");
        let session_id = initialized
            .headers()
            .get("mcp-session-id")
            .expect("the session's id")
            .clone();
        initialized.text().await.expect("the initialize answer");
        let notified = http
            .post(url_of(&host))
            .header(http::header::ACCEPT, accepted)
            .header(http::header::CONTENT_TYPE, "application/json")
            .header("mcp-session-id", session_id.clone())
            .body(json!({ "jsonrpc": "2.0", "method": "notifications/initialized" }).to_string())
            .send()
            .await
            .expect("the initialized notice is taken");
        assert!(notified.status().is_success(), "{}", notified.status());
        let mut session_stream = http
            .get(url_of(&host))
            .header(http::header::ACCEPT, "text/event-stream")
            .header("mcp-session-id", session_id)
            .send()
            .await
            .expect("the session's stream opens");
        assert!(
            session_stream.status().is_success(),
            "{}",
            session_stream.status()
        );

        drop(host);
        let stream_ended = tokio::time::timeout(std::time::Duration::from_secs(5), async {
            while session_stream
                .chunk()
                .await
                .is_ok_and(|chunk| chunk.is_some())
            {}
        })
        .await;
        assert!(
            stream_ended.is_ok(),
            "the session's stream ends within 5s of the drop"
        );
    }

    #[tokio::test]
    async fn a_request_whose_body_never_ends_is_cut_once_the_wait_for_answers_passes() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let host = served(echo_toolbox()).await;
        let entry = host
            .mcp_server(server_name(), &())
            .expect("the run's entry");
        let address = host
            .url()
            .to_string()
            .trim_start_matches("http://")
            .trim_end_matches("/mcp")
            .to_owned();
        let mut connection = tokio::net::TcpStream::connect(&address)
            .await
            .expect("a connection");
        let head = format!(
            "POST /mcp HTTP/1.1\r\nHost: {address}\r\nAuthorization: Bearer {}\r\n\
             Content-Type: application/json\r\nAccept: application/json, text/event-stream\r\n\
             Content-Length: 1000\r\n\r\n{{\"jsonrpc\"",
            bearer_of(&entry)
        );
        connection
            .write_all(head.as_bytes())
            .await
            .expect("the request's head is sent");
        tokio::time::sleep(std::time::Duration::from_millis(200)).await;

        let dropped_at = tokio::time::Instant::now();
        drop(host);
        let closed = tokio::time::timeout(std::time::Duration::from_secs(8), async {
            let mut answer = Vec::new();
            let _closed_or_reset = connection.read_to_end(&mut answer).await;
        })
        .await;
        assert!(
            closed.is_ok(),
            "the connection is closed within the 5s wait and a margin"
        );
        assert!(dropped_at.elapsed() >= std::time::Duration::from_secs(4));
    }
}
