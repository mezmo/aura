use aura::metrics::Ingress;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use tokio::sync::Notify;
use tokio_util::sync::CancellationToken;

use crate::session_store::SessionStore;
use crate::streaming::ToolResultMode;

/// Tracks in-flight request count for graceful shutdown.
pub struct ActiveRequestTracker {
    count: AtomicUsize,
    drained: Notify,
    tasks: std::sync::Mutex<Vec<tokio::task::JoinHandle<()>>>,
}

impl Default for ActiveRequestTracker {
    fn default() -> Self {
        Self::new()
    }
}

impl ActiveRequestTracker {
    pub fn new() -> Self {
        Self {
            count: AtomicUsize::new(0),
            drained: Notify::new(),
            tasks: std::sync::Mutex::new(Vec::new()),
        }
    }

    pub fn increment(&self) {
        self.count.fetch_add(1, Ordering::Release);
    }

    pub fn decrement(&self) {
        if self.count.fetch_sub(1, Ordering::AcqRel) == 1 {
            self.drained.notify_waiters();
        }
    }

    /// Resolves when count reaches zero. If already zero, resolves immediately.
    pub async fn wait_for_drain(&self) {
        loop {
            // Register BEFORE checking count to close TOCTOU gap:
            // if decrement() fires between register and check, the stored
            // permit ensures notified().await returns immediately.
            let notified = self.drained.notified();
            if self.count.load(Ordering::Acquire) == 0 {
                return;
            }
            notified.await;
        }
    }

    /// Register a detached per-request task handle so shutdown can abort it
    /// if it's still running once the drain grace period expires. Prunes
    /// already-finished handles first so the list doesn't grow unbounded
    /// across the process lifetime.
    pub fn track_task(&self, handle: tokio::task::JoinHandle<()>) {
        let mut tasks = self.tasks.lock().expect("tasks mutex poisoned");
        tasks.retain(|h| !h.is_finished());
        tasks.push(handle);
    }

    /// Abort and await every tracked task that hasn't finished yet. Used as the final
    /// step of shutdown so a straggler can't hold its `agent.stream` span
    /// open past the OTel provider shutdown/flush (#305).
    ///
    /// After calling, the list of tracked tasks will be empty since they should
    /// have all been aborted.
    pub async fn abort_unfinished(&self) {
        let tasks = std::mem::take(&mut *self.tasks.lock().expect("tasks mutex poisoned"));
        tasks.iter().for_each(tokio::task::JoinHandle::abort);
        for handle in tasks {
            let _ = handle.await;
        }
    }
}

/// RAII guard that increments the active request counter on creation and
/// decrements it on drop. Pair with one construction per logical request so
/// every code path (normal completion, early return, panic, consumer drop)
/// produces exactly one decrement.
pub struct ActiveRequestGuard {
    tracker: Arc<ActiveRequestTracker>,
    ingress: Option<Ingress>,
}

impl ActiveRequestGuard {
    /// A request that is a run from the start: tracked for the drain and
    /// counted in `aura.runs.active` under `ingress`.
    pub fn new(tracker: Arc<ActiveRequestTracker>, ingress: Ingress) -> Self {
        let mut guard = Self::waiting(tracker);
        guard.started(ingress);
        guard
    }

    /// A request the drain waits for that is not a run yet, such as a
    /// message queued for an answer slot. [`started`](Self::started) makes
    /// it one.
    pub fn waiting(tracker: Arc<ActiveRequestTracker>) -> Self {
        tracker.increment();
        Self {
            tracker,
            ingress: None,
        }
    }

    /// Counts the request in `aura.runs.active` under `ingress` from now
    /// until the guard drops. A second call changes nothing.
    pub fn started(&mut self, ingress: Ingress) {
        if self.ingress.is_none() {
            aura::metrics::runs_active_add(ingress, 1);
            self.ingress = Some(ingress);
        }
    }
}

impl Drop for ActiveRequestGuard {
    fn drop(&mut self) {
        if let Some(ingress) = self.ingress {
            aura::metrics::runs_active_add(ingress, -1);
        }
        self.tracker.decrement();
    }
}

/// Application state
pub struct AppState {
    pub configs: Arc<Vec<aura_config::Config>>,
    pub tool_result_mode: ToolResultMode,
    /// Maximum length for tool results (0 = no truncation)
    pub tool_result_max_length: usize,
    pub streaming_buffer_size: usize,
    /// Enable Aura custom SSE events (aura.tool_requested, aura.tool_start, aura.tool_complete, etc.)
    pub aura_custom_events: bool,
    /// Enable reasoning event emission (only when aura_custom_events is true)
    pub aura_emit_reasoning: bool,
    /// Surface raw upstream provider errors to clients (see
    /// `AURA_DEBUG_PROVIDER_ERRORS`).
    pub debug_provider_errors: bool,
    /// SSE streaming request timeout in seconds (0 = no timeout)
    pub streaming_timeout_secs: u64,
    /// First chunk timeout in seconds (0 = disabled). Protects against hung provider connections.
    pub first_chunk_timeout_secs: u64,
    /// Inactivity timeout in seconds (0 = disabled).
    pub stream_inactivity_timeout_secs: u64,
    /// Shutdown gate — cancelled immediately on SIGTERM/SIGINT to reject new requests (503)
    pub shutdown_token: CancellationToken,
    /// Stream shutdown — cancelled after grace period to terminate in-flight streams
    pub stream_shutdown_token: CancellationToken,
    /// Tracks in-flight requests for early shutdown when all requests complete
    pub active_requests: Arc<ActiveRequestTracker>,
    /// Default agent name or alias, used when `model` is omitted from the request
    pub default_agent: Option<String>,
    /// Factory for additional tools to register on every agent (e.g., CLI tools in standalone mode).
    /// Called once per request to produce fresh tool instances. Returns empty vec for the web server.
    pub additional_tools: Arc<dyn Fn() -> Vec<Box<dyn aura::ToolDyn>> + Send + Sync>,
    /// The Slack Web API client.
    pub slack_api: Option<crate::slack::SlackApi>,
    pub pending_approvals: aura::hitl::PendingApprovals,
    /// Startup-loaded HMAC secret for the HITL webhook route (egress signing).
    pub hitl_webhook_hmac: Option<aura::hitl::WebhookHmac>,
    /// The session-state backend.
    pub session_store: Arc<dyn SessionStore>,
    /// The runtime that owns this process's sessions and their runs.
    pub runtime: Arc<aura::runtime::AgentRuntime>,
    pub plugins: Arc<crate::plugins::PluginHost>,
    /// Whether chat completions are served from the runtime
    /// (`AURA_RUNTIME_CHAT_COMPLETIONS`) or by the request-bound path.
    pub runtime_chat_completions: bool,
}

/// Builds the runtime for a server or a standalone CLI from its loaded
/// configs and session store. The runtime prepares agents through
/// `RigBuilderPreparer`, and keeps runs, journals and skill invocations in
/// the session store.
pub fn build_runtime(
    configs: &Arc<Vec<aura_config::Config>>,
    default_agent: Option<String>,
    pending_approvals: &aura::hitl::PendingApprovals,
    hitl_webhook_hmac: Option<aura::hitl::WebhookHmac>,
    session_store: &Arc<dyn SessionStore>,
) -> Arc<aura::runtime::AgentRuntime> {
    let preparer =
        aura::runtime::RigBuilderPreparer::new(Arc::clone(configs), pending_approvals.clone())
            .with_default_agent(default_agent)
            .with_hitl_hmac(hitl_webhook_hmac);
    let stores = aura::runtime::RuntimeStores {
        runs: session_store.runs(),
        journals: session_store.journals(),
        skills: session_store.skills(),
    };
    Arc::new(aura::runtime::AgentRuntime::new(preparer, stores))
}

#[cfg(test)]
impl AppState {
    /// A state for tests over `configs`. It has an in-memory session store
    /// and approvals, every setting off or zero, and no default agent. Its
    /// runtime comes from `build_runtime`, as the server's does.
    pub(crate) fn for_tests(configs: Vec<aura_config::Config>) -> Self {
        let configs = Arc::new(configs);
        let pending_approvals = aura::hitl::PendingApprovals::new();
        let session_store: Arc<dyn SessionStore> =
            Arc::new(crate::session_store::InMemorySessionStore::new());
        Self {
            runtime: build_runtime(&configs, None, &pending_approvals, None, &session_store),
            plugins: Arc::new(crate::plugins::PluginHost::none()),
            runtime_chat_completions: false,
            configs,
            tool_result_mode: ToolResultMode::None,
            tool_result_max_length: 0,
            streaming_buffer_size: 32,
            aura_custom_events: false,
            aura_emit_reasoning: false,
            debug_provider_errors: false,
            streaming_timeout_secs: 0,
            first_chunk_timeout_secs: 0,
            stream_inactivity_timeout_secs: 0,
            shutdown_token: CancellationToken::new(),
            stream_shutdown_token: CancellationToken::new(),
            active_requests: Arc::new(ActiveRequestTracker::new()),
            default_agent: None,
            additional_tools: Arc::new(Vec::new),
            slack_api: None,
            pending_approvals,
            hitl_webhook_hmac: None,
            session_store,
        }
    }

    /// The same state with `default_agent` as its default agent. The runtime
    /// is rebuilt so it uses the same default.
    pub(crate) fn with_default_agent(mut self, default_agent: Option<String>) -> Self {
        self.runtime = build_runtime(
            &self.configs,
            default_agent.clone(),
            &self.pending_approvals,
            self.hitl_webhook_hmac.clone(),
            &self.session_store,
        );
        self.default_agent = default_agent;
        self
    }
}

impl AppState {
    /// The tools that exist for one run of `config`, beyond the deployment's
    /// `additional_tools`: see [`crate::slack::run_tools`].
    pub fn run_tools(&self, config: &aura_config::Config) -> aura::RunToolFactory {
        crate::slack::run_tools(self.slack_api.as_ref(), config)
    }

    /// Begins the plugin runs of chat run `run_id` (see
    /// [`PluginHost::begin_runs`](crate::plugins::PluginHost::begin_runs)) and
    /// returns them with every tool the run gets beyond the deployment's
    /// `additional_tools`: the plugin tools and [`Self::run_tools`].
    pub async fn begin_runs(
        &self,
        config: &aura_config::Config,
        run_id: aura::RunId,
    ) -> Result<crate::plugins::PluginRun, aura_plugin::StartError> {
        let mut run = self
            .plugins
            .begin_runs(
                config.agent_id(),
                aura_plugin::RunInfo {
                    run_id,
                    origin: aura_plugin::RunOrigin::Chat,
                },
            )
            .await?;
        let plugins = Arc::clone(&run.run_tools);
        let own = self.run_tools(config);
        run.run_tools = Arc::new(move || {
            let mut tools = plugins();
            tools.extend(own());
            tools
        });
        Ok(run)
    }

    /// The configuration a request for `requested_model` runs under: the
    /// only loaded one regardless of the request, else the one whose alias
    /// or name matches the request, else the default agent's.
    pub fn resolve_config(&self, requested_model: Option<&str>) -> Option<aura_config::Config> {
        if self.configs.len() == 1 {
            return self.configs.first().cloned();
        }
        let name = requested_model.or(self.default_agent.as_deref())?;
        self.configs
            .iter()
            .find(|c| c.agent.alias.as_deref().unwrap_or(&c.agent.name) == name)
            .cloned()
    }
}

/// OpenAI-compatible message role
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Role {
    System,
    User,
    Assistant,
    /// Tool result message — used in client-side tool follow-ups, where the
    /// client executed a tool locally and is sending the result back.
    Tool,
    /// Catch-all for roles we don't handle (e.g. "function").
    #[serde(other, rename = "unknown")]
    Unknown,
}

impl std::fmt::Display for Role {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Role::System => write!(f, "system"),
            Role::User => write!(f, "user"),
            Role::Assistant => write!(f, "assistant"),
            Role::Tool => write!(f, "tool"),
            Role::Unknown => write!(f, "unknown"),
        }
    }
}

/// OpenAI-compatible chat message structure.
///
/// `content` is optional because assistant messages with `tool_calls` may have
/// no text content, and `tool_call_id`/`name` are only populated for `Role::Tool`
/// follow-ups.
#[derive(Debug, Serialize, Deserialize)]
pub struct ChatMessage {
    pub role: Role,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub content: Option<String>,
    /// Tool calls emitted by an assistant message. Used when reconstructing
    /// conversation history for client-side tool follow-ups.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tool_calls: Option<Vec<ChatMessageToolCall>>,
    /// Identifier of the tool call this message is a result for (`role: "tool"`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tool_call_id: Option<String>,
    /// Tool name (`role: "tool"`). Optional — present in OpenAI's spec but not
    /// required for correlation.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
}

/// A tool call emitted by an assistant message (OpenAI shape).
#[derive(Debug, Serialize, Deserialize, Clone)]
pub struct ChatMessageToolCall {
    pub id: String,
    #[serde(rename = "type")]
    pub call_type: String,
    pub function: ChatMessageFunctionCall,
}

/// Function-call payload inside a `ChatMessageToolCall`.
#[derive(Debug, Serialize, Deserialize, Clone)]
pub struct ChatMessageFunctionCall {
    pub name: String,
    pub arguments: String,
}

/// Client-side tool definition supplied via the OpenAI `tools` request field.
///
/// Converts to [`aura::builder::ClientTool`] via the `From` impl below.
#[derive(Debug, Deserialize, Clone)]
pub struct ClientToolDefinition {
    /// Always `"function"` in OpenAI's API today — accepted for spec fidelity.
    #[serde(rename = "type")]
    #[allow(dead_code)]
    pub tool_type: String,
    pub function: ClientFunctionDefinition,
}

/// Inner function definition of a client-side tool.
#[derive(Debug, Deserialize, Clone)]
pub struct ClientFunctionDefinition {
    pub name: String,
    #[serde(default)]
    pub description: Option<String>,
    #[serde(default)]
    pub parameters: Option<serde_json::Value>,
}

impl From<&ClientToolDefinition> for aura::builder::ClientTool {
    fn from(def: &ClientToolDefinition) -> Self {
        Self {
            name: def.function.name.clone(),
            description: def.function.description.clone().unwrap_or_default(),
            parameters: def
                .function
                .parameters
                .clone()
                .unwrap_or(serde_json::json!({})),
        }
    }
}

/// OpenAI-compatible chat completions request
#[derive(Debug, Deserialize)]
#[allow(dead_code)]
pub struct ChatCompletionRequest {
    pub model: Option<String>,
    pub messages: Vec<ChatMessage>,
    pub max_tokens: Option<u32>,
    pub stream: Option<bool>,

    /// OpenAI-compatible metadata field (up to 16 key-value pairs)
    #[serde(default)]
    pub metadata: Option<HashMap<String, String>>,

    /// OpenAI-compatible end-user identifier.
    #[serde(default)]
    pub user: Option<String>,

    /// The client-side tool definitions the client offers. `prepare_request`
    /// decides which of them the agent gets.
    #[serde(default)]
    pub tools: Option<Vec<ClientToolDefinition>>,
}

/// OpenAI-compatible error responses for chat completion requests.
pub enum ChatCompletionErrorResponse {
    /// Model parameter was not provided (HTTP 400).
    ModelNotProvided,
    /// Model was specified but does not match any configured agent (HTTP 404).
    ModelNotFound(String),
}

#[derive(Serialize)]
struct ChatCompletionErrorDetail {
    message: String,
    #[serde(rename = "type")]
    error_type: String,
    param: String,
    code: String,
}

#[derive(Serialize)]
struct ChatCompletionErrorEnvelope {
    error: ChatCompletionErrorDetail,
}

impl Serialize for ChatCompletionErrorResponse {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let (message, code) = match self {
            ChatCompletionErrorResponse::ModelNotProvided => (
                "you must provide a model parameter".to_string(),
                "missing_required_parameter".to_string(),
            ),
            ChatCompletionErrorResponse::ModelNotFound(model_name) => (
                format!(
                    "The model `{}` does not exist or you do not have access to it.",
                    model_name
                ),
                "model_not_found".to_string(),
            ),
        };

        let envelope = ChatCompletionErrorEnvelope {
            error: ChatCompletionErrorDetail {
                message,
                error_type: "invalid_request_error".to_string(),
                param: "model".to_string(),
                code,
            },
        };

        envelope.serialize(serializer)
    }
}

/// OpenAI-compatible choice structure
#[derive(Debug, Serialize)]
pub struct ChatChoice {
    pub index: usize,
    pub message: ChatMessage,
    pub finish_reason: String,
}

/// Usage statistics
#[derive(Debug, Serialize)]
pub struct Usage {
    pub prompt_tokens: u64,
    pub completion_tokens: u64,
    pub total_tokens: u64,
}

/// OpenAI-compatible chat completions response
#[derive(Debug, Serialize)]
pub struct ChatCompletionResponse {
    pub id: String,
    pub object: String,
    pub created: u64,
    pub model: String,
    pub choices: Vec<ChatChoice>,
    pub usage: Option<Usage>,

    /// OpenAI-compatible metadata field (return session info)
    #[serde(skip_serializing_if = "Option::is_none")]
    pub metadata: Option<HashMap<String, String>>,
}

/// Error response structure
#[derive(Debug, Serialize)]
pub struct ErrorResponse {
    pub error: ErrorDetail,
}

#[derive(Debug, Serialize)]
pub struct ErrorDetail {
    pub message: String,
    #[serde(rename = "type")]
    pub error_type: String,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn test_active_request_tracker_immediate_drain() {
        let tracker = ActiveRequestTracker::new();
        // count=0 should resolve immediately
        tokio::time::timeout(
            std::time::Duration::from_millis(100),
            tracker.wait_for_drain(),
        )
        .await
        .expect("wait_for_drain should resolve immediately when count is 0");
    }

    #[tokio::test]
    async fn test_abort_unfinished_aborts_only_running_tasks() {
        let tracker = ActiveRequestTracker::new();

        let finished = tokio::spawn(async {});
        finished.await.expect("task should not panic");
        let running = tokio::spawn(std::future::pending::<()>());

        // Re-wrap the already-finished handle: `track_task` only observes
        // `is_finished()` at call time, so this exercises both branches.
        tracker.track_task(tokio::spawn(async {}));
        tracker.track_task(running);

        let abort_res = tokio::time::timeout(
            std::time::Duration::from_millis(50),
            tracker.abort_unfinished(),
        )
        .await;

        assert!(
            abort_res.is_ok(),
            "every tracked task should have stopped before deadline"
        );
    }

    #[tokio::test]
    async fn test_active_request_tracker_drain_after_decrement() {
        let tracker = Arc::new(ActiveRequestTracker::new());
        tracker.increment();

        let tracker_clone = tracker.clone();
        let handle = tokio::spawn(async move {
            tracker_clone.wait_for_drain().await;
        });

        // Give waiter time to register
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        tracker.decrement();

        tokio::time::timeout(std::time::Duration::from_millis(200), handle)
            .await
            .expect("wait_for_drain should resolve after decrement")
            .expect("task should not panic");
    }

    #[tokio::test]
    async fn test_active_request_tracker_multiple_requests() {
        let tracker = Arc::new(ActiveRequestTracker::new());
        tracker.increment();
        tracker.increment();
        tracker.increment();

        let tracker_clone = tracker.clone();
        let handle = tokio::spawn(async move {
            tracker_clone.wait_for_drain().await;
        });

        // Give waiter time to register
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;

        // Decrement one by one - should not resolve until count hits 0
        tracker.decrement();
        tracker.decrement();

        // Still at count=1, should not resolve yet
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        assert!(!handle.is_finished(), "Should not resolve with count > 0");

        tracker.decrement(); // Now count=0

        tokio::time::timeout(std::time::Duration::from_millis(200), handle)
            .await
            .expect("wait_for_drain should resolve when count reaches 0")
            .expect("task should not panic");
    }

    #[test]
    fn test_model_not_provided_serialization() {
        let error = ChatCompletionErrorResponse::ModelNotProvided;
        let json: serde_json::Value = serde_json::to_value(&error).unwrap();

        assert_eq!(
            json["error"]["message"],
            "you must provide a model parameter"
        );
        assert_eq!(json["error"]["type"], "invalid_request_error");
        assert_eq!(json["error"]["param"], "model");
        assert_eq!(json["error"]["code"], "missing_required_parameter");
    }

    #[test]
    fn test_model_not_found_serialization() {
        let error = ChatCompletionErrorResponse::ModelNotFound("gpt-5".to_string());
        let json: serde_json::Value = serde_json::to_value(&error).unwrap();

        assert_eq!(
            json["error"]["message"],
            "The model `gpt-5` does not exist or you do not have access to it."
        );
        assert_eq!(json["error"]["type"], "invalid_request_error");
        assert_eq!(json["error"]["param"], "model");
        assert_eq!(json["error"]["code"], "model_not_found");
    }
}
