//! The operations a case makes, as a program makes them with the SDK.

use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::{Duration, UNIX_EPOCH};

use aura_sdk::{
    AgentId, AgentName, ApprovalAnswer, Aura, BaseUrl, BearerToken, CancelCause, CancelReason,
    CheckpointRef, ClaimToken, ClientTool, ClientToolCall, ClientToolResult, ClientTools,
    Conversation, DecisionId, DenialReason, Ending, EventId, EventType, EventTypes, ExtraHeader,
    History, IdempotencyKey, Instructions, LabelKey, LabelValue, Labels, ListingRetryPolicy,
    ListingRetryPolicyError, LivenessPolicy, McpServer, McpServerName, McpServerUrl, McpServers,
    McpToolName, Message, MessageAuthor, Position, Prompt, Protocol, Reply, ResumePoint, RunGroups,
    RunId, RunListing, RunOfRound, RunTimeout, RuntimeEventFilter, RuntimeEventType,
    RuntimeEventTypes, Sequence, SessionId, SessionName, SessionTarget, StartRetryPolicy,
    StartRetryPolicyError, StartRun, Tool, ToolCallId, ToolFailure, ToolName, ToolNames, Toolbox,
    ToolsVia, Usage, Webhook, WebhookUrl, WhenBusy, webhook,
};
use futures::{Stream, StreamExt};
use serde_json::{Value, json};

use crate::case::{BuilderSpec, ClientSpec};
use crate::render::{self, CaseError, ok, result};

/// The environment is the process's, so clients are made in turn.
static ENVIRONMENT: Mutex<()> = Mutex::new(());

/// Sets an environment variable, or removes it for `None`.
fn set_environment(name: &str, value: Option<&std::ffi::OsStr>) {
    // SAFETY: clients are made in turn under ENVIRONMENT, and nothing else in
    // this test binary reads the variables the runner sets: `AURA_URL` and
    // `AURA_TOKEN`, read by `Aura::from_env`, and `SSL_CERT_FILE` and
    // `SSL_CERT_DIR`, read when a client of an https URL is built.
    unsafe {
        match value {
            Some(value) => std::env::set_var(name, value),
            None => std::env::remove_var(name),
        }
    }
}

fn text(op: &Value, key: &str) -> String {
    op[key]
        .as_str()
        .unwrap_or_else(|| panic!("the operation needs `{key}` as text: {op}"))
        .to_owned()
}

fn texts(value: &Value) -> Vec<String> {
    value
        .as_array()
        .unwrap_or_else(|| panic!("not a list of text: {value}"))
        .iter()
        .map(|item| {
            item.as_str()
                .unwrap_or_else(|| panic!("not text: {item}"))
                .to_owned()
        })
        .collect()
}

/// A value the case gives the SDK as already valid, made as the program
/// would make it.
fn given<T, E: std::fmt::Debug>(made: Result<T, E>, what: &str) -> T {
    made.unwrap_or_else(|error| panic!("the case gives an invalid {what}: {error:?}"))
}

fn event_types(value: &Value) -> Result<EventTypes, Value> {
    let mut names = texts(value).into_iter();
    let first = names.next().expect("at least one event type");
    let mut types = EventTypes::new(EventType::try_from(first).map_err(|e| e.render())?);
    for name in names {
        types = types.with(EventType::try_from(name).map_err(|e| e.render())?);
    }
    Ok(types)
}

/// One filter call a follow makes, with the types it names.
enum FilterCall {
    Include(EventTypes),
    Skip(EventTypes),
}

/// The runtime event types the given list names, by their wire names.
fn runtime_event_types(names: &Value) -> RuntimeEventTypes {
    let mut types = names
        .as_array()
        .expect("runtime event types are a list")
        .iter()
        .map(|name| match name.as_str() {
            Some("session_journal_stalled") => RuntimeEventType::SessionJournalStalled,
            Some("start_refused") => RuntimeEventType::StartRefused,
            _ => panic!("not a runtime event type: {name}"),
        });
    let first = types.next().expect("at least one runtime event type");
    types.fold(RuntimeEventTypes::new(first), RuntimeEventTypes::with)
}

/// The runtime watch's filter an operation gives: its `include` types, its
/// `skip` types, or every type when it gives neither.
fn runtime_event_filter(op: &Value) -> RuntimeEventFilter {
    match (op.get("include"), op.get("skip")) {
        (None, None) => RuntimeEventFilter::Every,
        (Some(types), None) => RuntimeEventFilter::Only(runtime_event_types(types)),
        (None, Some(types)) => RuntimeEventFilter::AllBut(runtime_event_types(types)),
        (Some(_), Some(_)) => panic!("a runtime watch gives `include` or `skip`, not both: {op}"),
    }
}

/// The filter calls an operation makes, in order: those its `filters` list
/// gives, or `include` and then `skip` when it gives them.
fn filter_calls(op: &Value) -> Vec<FilterCall> {
    let call = |key: &str, types: &Value| match key {
        "include" => FilterCall::Include(given(event_types(types), "event types")),
        "skip" => FilterCall::Skip(given(event_types(types), "event types")),
        other => panic!("a filter call is `include` or `skip`, not `{other}`: {op}"),
    };
    match op.get("filters") {
        Some(filters) => {
            assert!(
                op.get("include").is_none() && op.get("skip").is_none(),
                "an operation gives `filters` or `include` and `skip`, not both: {op}"
            );
            filters
                .as_array()
                .expect("`filters` is a list")
                .iter()
                .map(|filter| {
                    let (key, types) = filter
                        .as_object()
                        .filter(|filter| filter.len() == 1)
                        .and_then(|filter| filter.iter().next())
                        .unwrap_or_else(|| panic!("a filter is one call and its types: {filter}"));
                    call(key, types)
                })
                .collect()
        }
        None => ["include", "skip"]
            .into_iter()
            .filter_map(|key| op.get(key).map(|types| call(key, types)))
            .collect(),
    }
}

fn position(value: &Value) -> Position {
    Position {
        event: given(EventId::try_from(text(value, "id")), "event id"),
        sequence: given(
            Sequence::try_from(value["seq"].as_u64().expect("a position's seq is a number")),
            "sequence",
        ),
    }
}

fn labels(pairs: &Value) -> Result<Labels, Value> {
    let mut labels = Labels::new();
    for pair in pairs.as_array().expect("label pairs are a list") {
        let key = LabelKey::try_from(item(pair, 0)).map_err(|error| error.render())?;
        let value = LabelValue::try_from(item(pair, 1)).map_err(|error| error.render())?;
        labels.insert(key, value).map_err(|error| error.render())?;
    }
    Ok(labels)
}

/// The text at a position of a JSON list.
fn item(list: &Value, index: usize) -> String {
    list[index]
        .as_str()
        .unwrap_or_else(|| panic!("item {index} of {list} is not text"))
        .to_owned()
}

fn mcp_server(spec: &Value) -> Result<McpServer, Value> {
    let name = McpServerName::try_from(text(spec, "name")).map_err(|error| error.render())?;
    let url: McpServerUrl = text(spec, "url")
        .parse()
        .map_err(|error: aura_sdk::McpServerUrlError| error.render())?;
    let mut server = McpServer::new(name, url);
    for header in spec
        .get("headers")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
    {
        let header_name = http::HeaderName::from_bytes(item(header, 0).as_bytes())
            .expect("the case gives a valid header name");
        server = server
            .header(header_name, &item(header, 1))
            .map_err(|error| error.render())?;
    }
    if let Some(tools) = spec.get("tools") {
        let mut names = texts(tools)
            .into_iter()
            .map(|tool| given(McpToolName::try_from(tool), "MCP tool name"));
        let mut set = ToolNames::new(names.next().expect("at least one tool"));
        for tool in names {
            set = set.with(tool);
        }
        server = server.tools(set);
    }
    Ok(server)
}

fn client_tools(specs: &Value) -> Result<ClientTools, Value> {
    let mut tools = ClientTools::new();
    insert_client_tools(&mut tools, specs)?;
    Ok(tools)
}

/// Adds each client tool the specs give to the given set, in order, and
/// stops at the first one the set refuses.
fn insert_client_tools(tools: &mut ClientTools, specs: &Value) -> Result<(), Value> {
    for spec in specs.as_array().expect("client tools are a list") {
        let parameters = match spec.get("parameters") {
            Some(parameters) => parameters
                .as_object()
                .expect("a client tool's parameters are an object")
                .clone(),
            None => serde_json::Map::new(),
        };
        let tool = ClientTool::new(
            given(ToolName::try_from(text(spec, "name")), "tool name"),
            spec["description"].as_str().unwrap_or_default(),
            parameters,
        );
        tools.insert(tool).map_err(|error| error.render())?;
    }
    Ok(())
}

fn client_tool_call(spec: &Value) -> ClientToolCall {
    ClientToolCall::new(
        given(ToolCallId::try_from(text(spec, "id")), "tool call id"),
        given(ToolName::try_from(text(spec, "tool")), "tool name"),
        text(spec, "arguments"),
    )
}

/// One run's client tool calls and the results the program gave them.
fn client_tool_results(specs: &Value) -> Vec<ClientToolResult> {
    specs
        .as_array()
        .expect("client tool results are a list")
        .iter()
        .map(|spec| client_tool_call(&spec["call"]).with_result(text(spec, "result")))
        .collect()
}

fn message_list(value: &Value) -> Vec<Message> {
    value
        .as_array()
        .into_iter()
        .flatten()
        .map(|message| {
            if let Some(user) = message.get("user") {
                let text = user.as_str().expect("text");
                match message.get("author").and_then(Value::as_str) {
                    Some(author) => Message::user_with_author(
                        given(MessageAuthor::try_from(author), "message author"),
                        text,
                    ),
                    None => Message::user(text),
                }
            } else if let Some(assistant) = message.get("assistant") {
                Message::assistant(assistant.as_str().expect("text"))
            } else if let Some(results) = message.get("client_tool_results") {
                Message::ClientToolResults(client_tool_results(results))
            } else {
                panic!("not a message: {message}");
            }
        })
        .collect()
}

fn messages(value: &Value) -> History {
    let mut history = History::new();
    for message in message_list(value) {
        history.push(message);
    }
    history
}

/// The conversation of the earlier messages under `earlier_key`, then the
/// prompt, by `prompt_author` when the spec names one, then each run's
/// `client_tool_results`.
fn conversation(spec: &Value, earlier_key: &str) -> Conversation {
    let prompt = given(Prompt::try_from(text(spec, "prompt")), "prompt");
    let mut conversation = messages(&spec[earlier_key]).prompt(prompt);
    if let Some(author) = spec.get("prompt_author").and_then(Value::as_str) {
        conversation = conversation
            .with_prompt_author(given(MessageAuthor::try_from(author), "prompt author"));
    }
    for results in spec
        .get("client_tool_results")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
    {
        conversation = conversation.with_client_tool_results(client_tool_results(results));
    }
    conversation
}

/// The deadline per try, first wait, longest wait and window a retry
/// policy's spec gives, each in milliseconds.
fn retry_policy_times(spec: &Value) -> [Duration; 4] {
    let millis = |key: &str| {
        Duration::from_millis(
            spec[key]
                .as_u64()
                .unwrap_or_else(|| panic!("a retry policy needs `{key}` as a number: {spec}")),
        )
    };
    [
        millis("deadline_per_try_ms"),
        millis("first_wait_ms"),
        millis("longest_wait_ms"),
        millis("window_ms"),
    ]
}

/// The start's retry policy the spec gives.
fn start_retry_policy(spec: &Value) -> Result<StartRetryPolicy, StartRetryPolicyError> {
    let [deadline_per_try, first_wait, longest_wait, window] = retry_policy_times(spec);
    StartRetryPolicy::new(deadline_per_try, first_wait, longest_wait, window)
}

/// The listing's retry policy the spec gives.
fn listing_retry_policy(spec: &Value) -> Result<ListingRetryPolicy, ListingRetryPolicyError> {
    let [deadline_per_try, first_wait, longest_wait, window] = retry_policy_times(spec);
    ListingRetryPolicy::new(deadline_per_try, first_wait, longest_wait, window)
}

/// The groups the op names: its labels, its group keys, and when given the
/// time the groups' first runs started since and the listing's retry
/// policy, or how the SDK refused them.
fn run_groups(op: &Value) -> Result<RunGroups, Value> {
    let labels = labels(&op["labels"])?;
    let group_keys = texts(&op["group_keys"])
        .into_iter()
        .map(|key| given(LabelKey::try_from(key), "group key"));
    let mut groups = RunGroups::new(labels, group_keys).map_err(|error| error.render())?;
    if let Some(since) = op.get("started_since_unix_ms") {
        let since = since
            .as_u64()
            .unwrap_or_else(|| panic!("`started_since_unix_ms` is a number: {op}"));
        groups = groups.started_since(UNIX_EPOCH + Duration::from_millis(since));
    }
    if let Some(spec) = op.get("policy") {
        groups = groups.retry_policy(listing_retry_policy(spec).map_err(|error| error.render())?);
    }
    Ok(groups)
}

/// The error of the program's own work on a round's run, in a case whose
/// program fails in a round.
#[derive(Debug)]
struct ProgramFailed;

/// A toolbox of the tools the specs give, each answering every call with
/// its `output`, or failing with its `failure` words.
fn toolbox(specs: &Value) -> Toolbox<()> {
    let mut toolbox = Toolbox::new();
    for spec in specs.as_array().expect("a toolbox is a list") {
        let parameters = match spec.get("parameters") {
            Some(parameters) => parameters
                .as_object()
                .expect("a tool's parameters are an object")
                .clone(),
            None => serde_json::Map::new(),
        };
        let answer = match spec.get("failure") {
            Some(failure) => Err(ToolFailure::new(
                failure.as_str().expect("a failure is text"),
            )),
            None => Ok(spec
                .get("output")
                .unwrap_or_else(|| panic!("a tool gives `output` or `failure`: {spec}"))
                .clone()),
        };
        let tool = Tool::new(
            given(ToolName::try_from(text(spec, "name")), "tool name"),
            spec["description"].as_str().unwrap_or_default(),
            parameters,
            move |_run_values, _arguments| {
                let answer = answer.clone();
                Box::pin(async move { answer })
            },
        );
        given(toolbox.insert(tool), "toolbox");
    }
    toolbox
}

/// The toolbox served on a host, as the spec gives it: the URL AURA would
/// reach the host at, and its token. Nothing in a case calls the host.
#[cfg(feature = "hosted-tools")]
async fn tool_host(toolbox: Toolbox<()>, spec: &Value) -> aura_sdk::ToolHost<()> {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("a local port");
    aura_sdk::ToolHost::serve(
        toolbox,
        listener,
        given(text(spec, "url").parse(), "host URL"),
        given(
            aura_sdk::HostToken::try_from(text(spec, "token")),
            "host token",
        ),
    )
}

/// The host's tools offered as the spec gives them, under its
/// `server_name`: every tool, or only the tools `only` names. The SDK's
/// refusal of the names is rendered.
#[cfg(feature = "hosted-tools")]
fn offer_on_host<'a>(
    host: &'a aura_sdk::ToolHost<()>,
    spec: &Value,
) -> Result<ToolsVia<'a, ()>, Value> {
    let tools = match spec.get("only") {
        None => host.every_tool(),
        Some(only) => {
            let mut names = texts(only)
                .into_iter()
                .map(|name| given(McpToolName::try_from(name), "MCP tool name"));
            let first = names.next().expect("`only` names at least one tool");
            let names = names.fold(ToolNames::new(first), ToolNames::with);
            host.only_tools(names).map_err(|error| error.render())?
        }
    };
    Ok(ToolsVia::HostedServer {
        tools,
        name: given(
            McpServerName::try_from(text(spec, "server_name")),
            "server name",
        ),
    })
}

/// The start with the tools of a host offered to its run, as the spec
/// gives them, or the SDK's refusal of the offer.
#[cfg(feature = "hosted-tools")]
async fn offered_on_host(start: StartRun, spec: &Value) -> Result<StartRun, Value> {
    let host = tool_host(toolbox(&spec["toolbox"]), spec).await;
    offer_on_host(&host, spec)?
        .offer_to(start, &())
        .map_err(|error| error.render())
}

#[cfg(not(feature = "hosted-tools"))]
async fn offered_on_host(_start: StartRun, _spec: &Value) -> Result<StartRun, Value> {
    panic!("a case that hosts tools runs with the `hosted-tools` feature")
}

/// The start the spec gives, or the SDK's refusal of a start from the
/// session.
fn start(spec: &Value) -> Result<StartRun, Value> {
    let mut start = StartRun::new(conversation(spec, "messages"));
    if spec.get("history_from_session").and_then(Value::as_bool) == Some(true) {
        start = start
            .history_from_session()
            .map_err(|error| error.render())?;
    }
    if let Some(session) = spec.get("session") {
        start = start.session(if let Some(name) = session.get("named") {
            SessionTarget::Named(given(
                SessionName::try_from(name.as_str().expect("text")),
                "session name",
            ))
        } else {
            let name = session["named_for_agent"].as_str().expect("text");
            SessionTarget::NamedForAgent(given(SessionName::try_from(name), "session name"))
        });
    }
    if let Some(agent) = spec.get("agent").and_then(Value::as_str) {
        start = start.agent(given(AgentName::try_from(agent), "agent name"));
    }
    match spec.get("liveness").and_then(Value::as_str) {
        Some("cancel") => start = start.liveness(LivenessPolicy::Cancel),
        Some("continue") => start = start.liveness(LivenessPolicy::Continue),
        Some(other) => panic!("not a liveness policy: {other}"),
        None => {}
    }
    if let Some(seconds) = spec.get("timeout_secs").and_then(Value::as_u64) {
        start = start.timeout(given(RunTimeout::from_secs(seconds), "timeout"));
    }
    if let Some(pairs) = spec.get("labels") {
        start = start.labels(given(labels(pairs), "set of labels"));
    }
    if let Some(token) = spec.get("claim_token").and_then(Value::as_str) {
        start = start.claim_token(given(ClaimToken::try_from(token), "claim token"));
    }
    match spec.get("when_busy").and_then(Value::as_str) {
        Some("refuse") => start = start.when_busy(WhenBusy::Refuse),
        Some("queue") => start = start.when_busy(WhenBusy::Queue),
        Some(other) => panic!("not what a busy start does: {other}"),
        None => {}
    }
    if let Some(key) = spec.get("idempotency_key").and_then(Value::as_str) {
        start = start.idempotency_key(given(IdempotencyKey::try_from(key), "idempotency key"));
    }
    if let Some(instructions) = spec.get("instructions").and_then(Value::as_str) {
        start = start.instructions(given(Instructions::try_from(instructions), "instructions"));
    }
    for hook in spec
        .get("webhooks")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
    {
        let url: WebhookUrl = given(text(hook, "url").parse(), "webhook URL");
        start = start.webhook(Webhook::new(
            url,
            given(event_types(&hook["events"]), "event types"),
        ));
    }
    for server in spec
        .get("mcp_servers")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
    {
        start = given(
            start.mcp_server(given(mcp_server(server), "MCP server")),
            "MCP servers",
        );
    }
    if let Some(tools) = spec.get("client_tools") {
        start = start.client_tools(given(client_tools(tools), "set of client tools"));
    }
    Ok(start)
}

fn ending(spec: &Value) -> Ending {
    let usage = Usage::default();
    if spec.get("finished").is_some() {
        Ending::Finished { usage }
    } else if let Some(cancelled) = spec.get("cancelled") {
        Ending::Cancelled {
            cause: cancel_cause(&cancelled["cause"]),
            reason: cancelled["reason"].as_str().map(str::to_owned),
            usage,
        }
    } else if let Some(failed) = spec.get("failed") {
        Ending::Failed {
            message: text(failed, "message"),
            usage,
        }
    } else {
        Ending::Parked {
            checkpoint: given(
                CheckpointRef::try_from(text(&spec["parked"], "checkpoint")),
                "checkpoint",
            ),
            usage,
        }
    }
}

fn cancel_cause(value: &Value) -> CancelCause {
    match value.as_str() {
        Some("deadline") => CancelCause::Deadline,
        Some("external") => CancelCause::External,
        Some("unclaimed") => CancelCause::Unclaimed,
        Some("shutdown") => CancelCause::Shutdown,
        _ => CancelCause::Unknown(text(value, "unknown")),
    }
}

fn reply(spec: &Value) -> Reply {
    let usage = Usage::default();
    if let Some(answered) = spec.get("answered") {
        Reply::Answered {
            text: text(answered, "text"),
            usage,
        }
    } else if let Some(cancelled) = spec.get("cancelled") {
        Reply::Cancelled {
            cause: cancel_cause(&cancelled["cause"]),
            reason: cancelled["reason"].as_str().map(str::to_owned),
            partial: text(cancelled, "partial"),
            usage,
        }
    } else if let Some(failed) = spec.get("failed") {
        Reply::Failed {
            message: text(failed, "message"),
            usage,
        }
    } else if let Some(calls) = spec.get("client_tool_calls") {
        Reply::ClientToolCalls {
            calls: calls["calls"]
                .as_array()
                .expect("calls are a list")
                .iter()
                .map(client_tool_call)
                .collect(),
            usage,
        }
    } else {
        Reply::Parked {
            partial: text(&spec["parked"], "partial"),
            usage,
        }
    }
}

/// Reads a stream as the operation says: to its end, or `take` items.
async fn read<S, T, E>(
    stream: &mut S,
    take: Option<u64>,
    render: impl Fn(&T) -> Value,
) -> (Vec<Value>, &'static str)
where
    S: Stream<Item = Result<T, E>> + Unpin,
    E: CaseError,
{
    let mut items = Vec::new();
    loop {
        if take.is_some_and(|take| items.len() as u64 >= take) {
            return (items, "taken");
        }
        match stream.next().await {
            Some(Ok(item)) => items.push(render(&item)),
            Some(Err(error)) => items.push(error.render()),
            None => return (items, "ended"),
        }
    }
}

/// Where the case's operations run: the test server's URL and the client,
/// made the first time an operation needs one.
pub struct Program<'a> {
    client_spec: &'a ClientSpec,
    server_url: String,
    root_store_file: Option<PathBuf>,
    client: Option<Result<Aura, Value>>,
}

impl<'a> Program<'a> {
    /// A TLS case gives the file that stands in for the platform's root
    /// store, and the runner names it in `SSL_CERT_FILE` as the client is
    /// made.
    pub fn new(
        client_spec: &'a ClientSpec,
        server_url: String,
        root_store_file: Option<PathBuf>,
    ) -> Self {
        Self {
            client_spec,
            server_url,
            root_store_file,
            client: None,
        }
    }

    fn make_client(&self) -> Result<Aura, Value> {
        let _turn = ENVIRONMENT
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        set_environment(
            "SSL_CERT_FILE",
            self.root_store_file.as_deref().map(Path::as_os_str),
        );
        set_environment("SSL_CERT_DIR", None);
        match self.client_spec {
            ClientSpec::Builder(BuilderSpec {
                token,
                headers,
                protocol,
                url,
                unreachable_limit_ms,
            }) => {
                let (_, server_address) = self
                    .server_url
                    .split_once("://")
                    .expect("the test server's URL has a scheme");
                let url = match url {
                    Some(url) => url.replace("{server}", server_address),
                    None => self.server_url.clone(),
                };
                let base: BaseUrl = given(url.parse(), "base URL");
                let mut builder = Aura::builder(base);
                if let Some(token) = token {
                    builder = builder
                        .bearer_token(given(BearerToken::try_from(token.clone()), "bearer token"));
                }
                for (name, value) in headers {
                    builder = builder.header(given(ExtraHeader::new(name, value), "extra header"));
                }
                builder = builder.protocol(match protocol.as_deref() {
                    None | Some("connect") => Protocol::Connect,
                    Some("grpc") => Protocol::Grpc,
                    Some("grpc_web") => Protocol::GrpcWeb,
                    Some(other) => panic!("not a protocol: {other}"),
                });
                if let Some(limit) = unreachable_limit_ms {
                    builder = builder.unreachable_limit(Duration::from_millis(*limit));
                }
                builder.build().map_err(|error| error.render())
            }
            ClientSpec::Env(variables) => {
                let url = match variables.get("AURA_URL") {
                    Some(value) => value.clone(),
                    None => Some(self.server_url.clone()),
                };
                let token = variables.get("AURA_TOKEN").cloned().flatten();
                for (name, value) in [("AURA_URL", url), ("AURA_TOKEN", token)] {
                    set_environment(name, value.as_deref().map(std::ffi::OsStr::new));
                }
                Aura::from_env().map_err(|error| error.render())
            }
        }
    }

    async fn client(&mut self) -> Result<Aura, Value> {
        if self.client.is_none() {
            self.client = Some(self.make_client());
        }
        self.client.clone().expect("made above")
    }

    /// Makes one operation and hands back what the SDK handed back.
    pub async fn run(&mut self, op: &Value) -> Value {
        let name = op["op"]
            .as_str()
            .unwrap_or_else(|| panic!("an operation needs `op`: {op}"));
        match name {
            "parse" => parse(op),
            "extra_header" => result(
                ExtraHeader::new(&text(op, "name"), &text(op, "value")),
                |_| json!("made"),
            ),
            "labels" => match labels(&op["pairs"]) {
                Ok(labels) => ok(render::labels(&labels)),
                Err(error) => error,
            },
            "mcp_servers" => {
                let mut servers = McpServers::new();
                for spec in op["servers"].as_array().expect("servers are a list") {
                    let server = match mcp_server(spec) {
                        Ok(server) => server,
                        Err(error) => return error,
                    };
                    if let Err(error) = servers.insert(server) {
                        return error.render();
                    }
                }
                ok(json!("made"))
            }
            "client_tools" => {
                let mut tools = ClientTools::new();
                match insert_client_tools(&mut tools, &op["tools"]) {
                    Ok(()) => ok(render::client_tools(&tools)),
                    Err(mut refused) => {
                        refused["tools"] = render::client_tools(&tools);
                        refused
                    }
                }
            }
            "build_history" => {
                let history: History = message_list(&op["messages"]).into_iter().collect();
                ok(render::history(&match op.get("newest_turns") {
                    Some(turns) => {
                        let turns = turns.as_u64().expect("a number of turns");
                        history.newest_turns(usize::try_from(turns).expect("turns fit a usize"))
                    }
                    None => history,
                }))
            }
            "record" => ok(render::history(
                &conversation(op, "earlier").record(&reply(&op["reply"])),
            )),
            "webhook_parse" => result(webhook::parse(text(op, "body").as_bytes()), |delivery| {
                render::delivery(&delivery)
            }),
            "print" => print(&op["value"]),
            _ => self.call(name, op).await,
        }
    }

    async fn call(&mut self, name: &str, op: &Value) -> Value {
        let aura = match self.client().await {
            Ok(aura) => aura,
            Err(error) => return error,
        };
        let take = op.get("take").and_then(Value::as_u64);
        match name {
            "start_run" => {
                let mut start = match start(&op["start"]) {
                    Ok(start) => start,
                    Err(refused) => return refused,
                };
                if let Some(spec) = op.get("hosted") {
                    start = match offered_on_host(start, spec).await {
                        Ok(start) => start,
                        Err(refused) => return refused,
                    };
                }
                result(aura.start_run(start).await, |outcome| {
                    render::start_outcome(&outcome)
                })
            }
            "start_run_with_retries" => {
                let start = match start(&op["start"]) {
                    Ok(start) => start,
                    Err(refused) => return refused,
                };
                let policy = match op.get("policy") {
                    Some(spec) => match start_retry_policy(spec) {
                        Ok(policy) => policy,
                        Err(refused) => return refused.render(),
                    },
                    None => StartRetryPolicy::default(),
                };
                let key = given(IdempotencyKey::try_from(text(op, "key")), "idempotency key");
                result(
                    aura.start_run_with_retries(start, key, policy).await,
                    |outcome| render::start_outcome(&outcome),
                )
            }
            "answer_in_rounds" => {
                let start = match start(&op["start"]) {
                    Ok(start) => start,
                    Err(refused) => return refused,
                };
                let client_toolbox = toolbox(&op["toolbox"]);
                #[cfg(feature = "hosted-tools")]
                let host = match op.get("hosted") {
                    Some(spec) => Some((tool_host(toolbox(&op["toolbox"]), spec).await, spec)),
                    None => None,
                };
                #[cfg(feature = "hosted-tools")]
                let tools = match &host {
                    Some((host, spec)) => match offer_on_host(host, spec) {
                        Ok(tools) => tools,
                        Err(refused) => return refused,
                    },
                    None => ToolsVia::ClientTools(&client_toolbox),
                };
                #[cfg(not(feature = "hosted-tools"))]
                let tools = match op.get("hosted") {
                    Some(_) => {
                        panic!("a case that hosts tools runs with the `hosted-tools` feature")
                    }
                    None => ToolsVia::ClientTools(&client_toolbox),
                };
                let most_runs = op["most_runs"]
                    .as_u64()
                    .and_then(|most| u32::try_from(most).ok())
                    .and_then(std::num::NonZeroU32::new)
                    .unwrap_or_else(|| panic!("`most_runs` is a number above zero: {op}"));
                let mut rounds = aura.answer_in_rounds(start, tools, &(), most_runs);
                if let Some(spec) = op.get("policy") {
                    rounds = rounds.retry_policy(given(start_retry_policy(spec), "retry policy"));
                }
                if let Some(first_round) = op.get("first_round") {
                    let first_round = first_round
                        .as_u64()
                        .and_then(|round| u32::try_from(round).ok())
                        .and_then(std::num::NonZeroU32::new)
                        .unwrap_or_else(|| panic!("`first_round` is a number above zero: {op}"));
                    rounds = rounds.first_round(first_round);
                }
                let failing_round = op.get("program_fails_in_round").and_then(Value::as_u64);
                let mut runs = Vec::new();
                let answered = rounds
                    .reply(async |run_of_round: &RunOfRound| {
                        runs.push(render::run_of_round(run_of_round));
                        if failing_round == Some(u64::from(run_of_round.round().get())) {
                            return Err(ProgramFailed);
                        }
                        Ok(())
                    })
                    .await;
                let mut rendered = result(answered, |last| render::last_reply(&last));
                rendered["runs"] = Value::Array(runs);
                rendered
            }
            "start_and_reply" => match start(&op["start"]) {
                Ok(start) => render::reply_outcome(&aura.start_and_reply(start).await),
                Err(refused) => refused,
            },
            "follow" | "resume" => {
                let run = given(RunId::try_from(text(op, "run")), "run id");
                let after = op.get("after").map(position);
                let mut events = if name == "resume" {
                    aura.resume(ResumePoint { run, after }).events()
                } else {
                    let mut follow = aura.follow_run(run);
                    if let Some(after) = after {
                        follow = follow.after(after);
                    }
                    for filter in filter_calls(op) {
                        follow = match filter {
                            FilterCall::Include(types) => follow.include(types),
                            FilterCall::Skip(types) => follow.skip(types),
                        };
                    }
                    follow.events()
                };
                let (items, end) = read(&mut events, take, render::run_event).await;
                json!({ "items": items, "end": end, "resume_point": render::resume_point(&events.resume_point()) })
            }
            "reply" => {
                let mut follow = aura.follow_run(given(RunId::try_from(text(op, "run")), "run id"));
                if let Some(after) = op.get("after") {
                    follow = follow.after(position(after));
                }
                if let Some(include) = op.get("include") {
                    follow = follow.include(given(event_types(include), "event types"));
                }
                result(follow.reply().await, |reply| render::reply(&reply))
            }
            "cancel" => {
                let run = given(RunId::try_from(text(op, "run")), "run id");
                let reason = given(CancelReason::try_from(text(op, "reason")), "cancel reason");
                result(aura.cancel_run(&run, reason).await, |outcome| {
                    render::cancel_outcome(&outcome)
                })
            }
            "answer_approval" => {
                let decision = given(DecisionId::try_from(text(op, "decision")), "decision id");
                let answer = if op.get("allow") == Some(&Value::Bool(true)) {
                    ApprovalAnswer::Allow
                } else {
                    let deny = op
                        .get("deny")
                        .unwrap_or_else(|| panic!("an answer allows or denies: {op}"));
                    ApprovalAnswer::Deny {
                        reason: deny.get("reason").map(|_| {
                            given(
                                DenialReason::try_from(text(deny, "reason")),
                                "denial reason",
                            )
                        }),
                    }
                };
                let answered = match op.get("start") {
                    Some(spec) => match start(spec) {
                        Ok(start) => match aura.start_run(start).await {
                            Ok(outcome) => {
                                outcome.into_run().answer_approval(&decision, answer).await
                            }
                            Err(refused) => return refused.render(),
                        },
                        Err(refused) => return refused,
                    },
                    None => {
                        let run = given(RunId::try_from(text(op, "run")), "run id");
                        aura.answer_approval(&run, &decision, answer).await
                    }
                };
                result(answered, |()| json!("answered"))
            }
            "follow_session" => {
                let session = given(SessionId::try_from(text(op, "session")), "session id");
                let mut follow = aura.follow_session(session);
                if let Some(after) = op.get("after") {
                    follow = follow.after(position(after));
                }
                match op.get("claim") {
                    None | Some(Value::Bool(false)) => {}
                    Some(Value::Bool(true)) => follow = follow.claim(),
                    Some(Value::String(token)) => {
                        follow = follow.claim_with_token(given(
                            ClaimToken::try_from(token.as_str()),
                            "claim token",
                        ));
                    }
                    Some(other) => panic!("`claim` is true, false or a token: {other}"),
                }
                if op.get("presence").and_then(Value::as_bool) == Some(true) {
                    follow = follow.presence();
                }
                for filter in filter_calls(op) {
                    follow = match filter {
                        FilterCall::Include(types) => follow.include(types),
                        FilterCall::Skip(types) => follow.skip(types),
                    };
                }
                let mut events = follow.events();
                let (items, end) = read(&mut events, take, render::session_event).await;
                json!({
                    "items": items,
                    "end": end,
                    "position": events.position().map(render::position),
                    "claim_token": events.claim_token().map(ClaimToken::hyphenated),
                })
            }
            "watch_sessions" => {
                let mut watch = aura.watch_sessions();
                let (items, end) = read(&mut watch, take, render::sessions).await;
                json!({ "items": items, "end": end })
            }
            "watch_runs" => {
                let mut watch = aura.watch_runs();
                for filter in filter_calls(op) {
                    watch = match filter {
                        FilterCall::Include(types) => watch.include(types),
                        FilterCall::Skip(types) => watch.skip(types),
                    };
                }
                let mut watch = watch.events();
                let (items, end) = read(&mut watch, take, render::run_activity).await;
                json!({ "items": items, "end": end })
            }
            "watch_runtime" => {
                let mut watch = aura.watch_runtime(runtime_event_filter(op));
                let (items, end) = read(&mut watch, take, render::runtime_activity).await;
                json!({ "items": items, "end": end })
            }
            "history" => {
                let session = given(SessionId::try_from(text(op, "session")), "session id");
                result(aura.history(&session).await, |history| {
                    render::history(&history)
                })
            }
            "runs_with_labels" => {
                let labels = match labels(&op["labels"]) {
                    Ok(labels) => labels,
                    Err(error) => return error,
                };
                result(aura.runs_with_labels(&labels).await, |runs| {
                    Value::Array(
                        runs.iter()
                            .map(|run| render::summary(run.summary()))
                            .collect(),
                    )
                })
            }
            "newest_run_of_each_group" => match run_groups(op) {
                Ok(groups) => result(aura.newest_run_of_each_group(&groups).await, |newest| {
                    render::newest_runs(&newest)
                }),
                Err(refused) => refused,
            },
            "runs" => {
                let mut listing = RunListing::new();
                if op.get("agent").is_some() {
                    listing = listing.agent(given(AgentName::try_from(text(op, "agent")), "agent"));
                }
                result(aura.runs(&listing).await, |runs| {
                    Value::Array(
                        runs.iter()
                            .map(|run| render::summary(run.summary()))
                            .collect(),
                    )
                })
            }
            other => panic!("not an operation: {other}"),
        }
    }
}

fn parse(op: &Value) -> Value {
    let type_name = text(op, "type");
    if type_name == "RunTimeout" {
        let seconds = op["seconds"].as_u64().expect("a timeout's seconds");
        return result(RunTimeout::from_secs(seconds), |timeout| {
            json!(timeout.as_secs().get())
        });
    }
    let given_text = match op.get("repeat").and_then(Value::as_u64) {
        Some(times) => text(op, "text").repeat(usize::try_from(times).expect("fits a usize")),
        None => text(op, "text"),
    };
    // A value made from repeated text renders as `made`, so a case does not
    // spell out thousands of characters.
    let as_text = |value: &dyn AsRef<str>| match op.get("repeat") {
        Some(_) => json!("made"),
        None => json!(value.as_ref()),
    };
    match type_name.as_str() {
        "RunId" => result(RunId::try_from(given_text), |v| as_text(&v)),
        "SessionId" => result(SessionId::try_from(given_text), |v| as_text(&v)),
        "EventId" => result(EventId::try_from(given_text), |v| as_text(&v)),
        "AgentId" => result(AgentId::try_from(given_text), |v| as_text(&v)),
        "AgentName" => result(AgentName::try_from(given_text), |v| as_text(&v)),
        "SessionName" => result(SessionName::try_from(given_text), |v| as_text(&v)),
        "ToolCallId" => result(ToolCallId::try_from(given_text), |v| as_text(&v)),
        "ToolName" => result(ToolName::try_from(given_text), |v| as_text(&v)),
        "CheckpointRef" => result(CheckpointRef::try_from(given_text), |v| as_text(&v)),
        "McpToolName" => result(McpToolName::try_from(given_text), |v| as_text(&v)),
        "McpServerName" => result(McpServerName::try_from(given_text), |v| as_text(&v)),
        "Prompt" => result(Prompt::try_from(given_text), |v| as_text(&v)),
        "Instructions" => result(Instructions::try_from(given_text), |v| as_text(&v)),
        "MessageAuthor" => result(MessageAuthor::try_from(given_text), |v| as_text(&v)),
        "CancelReason" => result(CancelReason::try_from(given_text), |v| as_text(&v)),
        "DecisionId" => result(DecisionId::try_from(given_text), |v| as_text(&v)),
        "DenialReason" => result(DenialReason::try_from(given_text), |v| as_text(&v)),
        "EventType" => result(EventType::try_from(given_text), |v| as_text(&v)),
        "LabelKey" => result(LabelKey::try_from(given_text), |v| as_text(&v)),
        "LabelValue" => result(LabelValue::try_from(given_text), |v| as_text(&v)),
        "SessionIdFromName" => match SessionName::try_from(given_text) {
            Ok(name) => ok(as_text(&SessionId::from_name(&name))),
            Err(error) => error.render(),
        },
        "SessionNameFromSessionId" => match SessionId::try_from(given_text) {
            Ok(id) => result(SessionName::try_from(id), |v| as_text(&v)),
            Err(error) => error.render(),
        },
        "McpServerUrl" => result(given_text.parse::<McpServerUrl>(), |_| json!("made")),
        "BaseUrl" => result(given_text.parse::<BaseUrl>(), |_| json!("made")),
        "WebhookUrl" => result(given_text.parse::<WebhookUrl>(), |_| json!("made")),
        "BearerToken" => result(BearerToken::try_from(given_text), |_| json!("made")),
        "ClaimToken" => result(ClaimToken::try_from(given_text), |_| json!("made")),
        "IdempotencyKey" => result(IdempotencyKey::try_from(given_text), |v| as_text(&v)),
        other => panic!("not a type the parse operation knows: {other}"),
    }
}

/// Every way the value prints, for the checker to search.
fn print(value: &Value) -> Value {
    let printed: Vec<String> = if value.get("bearer_token").is_some() {
        let token = given(
            BearerToken::try_from(text(value, "bearer_token")),
            "bearer token",
        );
        vec![format!("{token:?}")]
    } else if value.get("claim_token").is_some() {
        let token = given(
            ClaimToken::try_from(text(value, "claim_token")),
            "claim token",
        );
        vec![format!("{token:?}")]
    } else if let Some(header) = value.get("extra_header") {
        let made = given(
            ExtraHeader::new(&item(header, 0), &item(header, 1)),
            "extra header",
        );
        vec![format!("{made:?}")]
    } else if let Some(url) = value.get("base_url") {
        let url: BaseUrl = given(url.as_str().expect("text").parse(), "base URL");
        vec![url.to_string(), format!("{url:?}")]
    } else if let Some(url) = value.get("webhook_url") {
        let url: WebhookUrl = given(url.as_str().expect("text").parse(), "webhook URL");
        vec![url.to_string(), format!("{url:?}")]
    } else if let Some(spec) = value.get("mcp_server") {
        let server = given(mcp_server(spec), "MCP server");
        vec![format!("{server:?}")]
    } else if let Some(url) = value.get("mcp_server_url") {
        let url = given(
            McpServerUrl::try_from(url.as_str().expect("text")),
            "MCP server URL",
        );
        vec![url.to_string(), format!("{url:?}")]
    } else if let Some(spec) = value.get("ending") {
        vec![ending(spec).to_string()]
    } else {
        panic!("not a value the print operation knows: {value}")
    };
    json!({ "printed": printed })
}
