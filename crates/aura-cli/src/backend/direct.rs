//! Direct backend — calls the same handler internals as the web server.
//!
//! Instead of reimplementing agent building and stream consumption, this backend
//! constructs an `AppState`, calls `prepare_request` / `execute_completion` from
//! `aura_web_server::handlers` (or `stream_chat` / `complete_chat` when
//! `AURA_RUNTIME_CHAT_COMPLETIONS` selects the runtime path), and parses the
//! resulting SSE chunks through the same `process_sse_events` parser used by
//! the HTTP backend. This guarantees identical behavior whether the CLI
//! connects via HTTP or runs standalone.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::AtomicBool;
use std::time::Duration;

use anyhow::{Context, Result};
use eventsource_stream::Eventsource;
use futures_util::StreamExt;
use tokio::sync::mpsc;
use tokio_stream::wrappers::ReceiverStream;
use tokio_util::sync::CancellationToken;
use tracing::Instrument;

use aura_web_server::handlers::{self, CollectedResult, DeliveryMode};
use aura_web_server::session_store::{InMemorySessionStore, SessionStore};
use aura_web_server::streaming::ToolResultMode;
use aura_web_server::types::{
    ActiveRequestTracker, AppState, ChatCompletionRequest, ChatMessage, ChatMessageFunctionCall,
    ChatMessageToolCall, ClientFunctionDefinition, ClientToolDefinition, Role,
};

use crate::api::stream::{StreamHandler, StreamResult, process_sse_events};
use crate::api::types::{Message, ModelEntry, ToolCallInfo, ToolDefinition};
use crate::ui::prompt::get_selected_model;

/// Factory for `additional_tools` registered on every standalone agent.
///
/// Returns no tools. Standalone mode uses the same client-side tools path as
/// HTTP mode: tool defs are passed in the request, registered as passthrough
/// tools on the agent, and execution comes back to the REPL via SSE so the
/// REPL's permission system runs. Registering tools directly here would
/// bypass that loop and execute tools server-side without prompting.
///
/// `crate::tools::rig_tools::cli_tools_as_rig_tools` exists for library
/// consumers who do want the agent to execute CLI tools itself; it is not
/// wired into the CLI binary.
fn additional_tools_factory() -> Arc<dyn Fn() -> Vec<Box<dyn aura::ToolDyn>> + Send + Sync> {
    Arc::new(Vec::new)
}

/// The variable that selects the runtime path for chat completions.
const RUNTIME_CHAT_COMPLETIONS_VAR: &str = "AURA_RUNTIME_CHAT_COMPLETIONS";

/// Reads `AURA_RUNTIME_CHAT_COMPLETIONS` to decide whether chat completions
/// in standalone mode use the runtime path. The value is parsed with
/// `aura::env_flags::parse_bool`, the same way the server parses it. An
/// unset, empty or unrecognised value means off. The CLI has no command-line
/// flag for this setting.
///
/// An unrecognised value is also printed as a warning on stderr, because the
/// CLI's tracing output is dropped unless a log file is set.
fn runtime_chat_completions_from_env() -> bool {
    let value = std::env::var(RUNTIME_CHAT_COMPLETIONS_VAR).unwrap_or_default();
    if value.is_empty() {
        return false;
    }
    aura::env_flags::parse_bool(&value).unwrap_or_else(|| {
        let warning = format!(
            "{RUNTIME_CHAT_COMPLETIONS_VAR}={value:?} is not a boolean (expected 1/0, true/false, yes/no, on/off, t/f, y/n); chat completions use the request-bound path"
        );
        tracing::warn!("{warning}");
        eprintln!("warning: {warning}");
        false
    })
}

/// Direct backend — holds AppState with loaded configs and CLI tool factory.
pub struct DirectBackend {
    app_state: Arc<AppState>,
    extra_headers: HashMap<String, String>,
    /// Filesystem source of the loaded configs (file or directory).
    config_path: PathBuf,
    agent_files: Vec<AgentFile>,
}

/// A loaded agent and the file that defines it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AgentFile {
    /// Effective agent id (alias, else name).
    pub id: String,
    pub path: PathBuf,
    /// `[agent].hidden`.
    pub hidden: bool,
}

impl DirectBackend {
    /// Load configs and construct AppState, mirroring the web server's startup.
    pub async fn from_toml(
        config_path: impl AsRef<Path>,
        extra_headers: Vec<(String, String)>,
    ) -> Result<Self> {
        let config_path = config_path.as_ref();

        // Surface a friendly, actionable message when the config is simply
        // missing, instead of leaking a raw "No such file or directory" IO
        // error.
        if !config_path.exists() {
            anyhow::bail!(crate::agent_config::missing_config_message(
                std::slice::from_ref(&config_path)
            ));
        }

        let loaded =
            aura_config::load_config_files(config_path).context("Failed to load agent config")?;
        if loaded.is_empty() {
            anyhow::bail!("No agent config found in {}", config_path.display());
        }
        let (agent_files, configs): (Vec<AgentFile>, Vec<aura_config::Config>) = loaded
            .into_iter()
            .map(|(path, config)| {
                let agent = AgentFile {
                    id: config.agent_id().to_owned(),
                    path,
                    hidden: config.agent.hidden,
                };
                (agent, config)
            })
            .unzip();

        // Load the HITL webhook HMAC once at startup; a misconfiguration
        // fails the CLI boot rather than the first approval request.
        let hitl_webhook_hmac = aura::hitl::WebhookHmac::load_from_env()
            .context("Invalid HITL webhook HMAC configuration")?;
        for config in &configs {
            if let Some(hitl) = &config.hitl {
                aura::hitl::validate_webhook_signing_config(hitl, hitl_webhook_hmac.as_ref())
                    .context("Invalid HITL webhook configuration")?;
                aura::hitl::warn_on_cleartext_capture(hitl);
                // The CLI's tracing subscriber is a no-op unless `log_file`
                // is set, so the warning rides stderr as well — silent by
                // default here would contradict the posture the ADR records.
                if let Some(warning) = aura::hitl::cleartext_capture_warning(hitl) {
                    eprintln!("warning: {warning}");
                }
            }
            if !config.plugins.is_empty() {
                eprintln!(
                    "warning: agent '{}': the standalone CLI hosts no plugins, so its \
                     [[plugins]] entries are left out",
                    config.agent_id()
                );
            }
        }

        let configs = Arc::new(configs);
        let pending_approvals = aura::hitl::PendingApprovals::new();
        let session_store: Arc<dyn SessionStore> = Arc::new(InMemorySessionStore::new());
        let app_state = Arc::new(AppState {
            runtime: aura_web_server::types::build_runtime(
                &configs,
                None,
                &pending_approvals,
                hitl_webhook_hmac.clone(),
                &session_store,
            ),
            configs,
            tool_result_mode: ToolResultMode::Aura,
            tool_result_max_length: 0,
            streaming_buffer_size: 400,
            runtime_chat_completions: runtime_chat_completions_from_env(),
            aura_custom_events: true,
            aura_emit_reasoning: true,
            debug_provider_errors: true,
            streaming_timeout_secs: 900,
            first_chunk_timeout_secs: 30,
            stream_inactivity_timeout_secs: 0,
            shutdown_token: CancellationToken::new(),
            stream_shutdown_token: CancellationToken::new(),
            active_requests: Arc::new(ActiveRequestTracker::new()),
            default_agent: None,
            additional_tools: additional_tools_factory(),
            slack_api: None,
            plugins: Arc::new(aura_web_server::plugins::PluginHost::none()),
            pending_approvals,
            hitl_webhook_hmac,
            session_store,
        });

        let headers_map = extra_headers.into_iter().collect();

        Ok(Self {
            app_state,
            extra_headers: headers_map,
            config_path: config_path.to_path_buf(),
            agent_files,
        })
    }

    /// Path the agent configs were loaded from — a file or a directory.
    /// Writers edit one agent's file: see [`Self::config_file_for`].
    pub fn config_path(&self) -> &Path {
        &self.config_path
    }

    /// Every loaded agent with the file that defines it, in load order.
    pub fn agent_files(&self) -> &[AgentFile] {
        &self.agent_files
    }

    /// The file a writer should edit: the only loaded agent's file, or the
    /// file of the agent `selected` names (any spelling
    /// [`Self::find_matching_model`] accepts). `None` when several agents
    /// are loaded and `selected` picks none of them.
    pub fn config_file_for(&self, selected: Option<&str>) -> Option<&Path> {
        if let [only] = self.agent_files.as_slice() {
            return Some(&only.path);
        }
        let id = self.find_matching_model(selected?)?;
        self.agent_files
            .iter()
            .find(|agent| agent.id == id)
            .map(|agent| agent.path.as_path())
    }

    /// Return `true` if any loaded config enables client-side tools.
    ///
    /// A config qualifies when it is single-agent (orchestration disabled)
    /// **and** has `[agent].enable_client_tools = true`. Used to surface a
    /// startup warning when the user passed `--enable-client-tools` but
    /// no loaded config opted in — the request would otherwise silently
    /// produce a chat-only experience.
    pub fn any_agent_enables_client_tools(&self) -> bool {
        self.app_state
            .configs
            .iter()
            .any(|c| !c.orchestration_enabled() && c.agent.enable_client_tools)
    }

    /// In-process pending approvals registry for direct (standalone) approval
    /// resolution. The CLI REPL uses this to resolve conversational approvals
    /// without an HTTP round-trip to `/v1/approvals/{id}`.
    pub fn pending_approvals(&self) -> aura::hitl::PendingApprovals {
        self.app_state.pending_approvals.clone()
    }

    /// Access the loaded agent configs for governance operations.
    pub fn configs(&self) -> &[aura_config::Config] {
        &self.app_state.configs
    }

    /// Return the effective model ID for each loaded config.
    pub(crate) fn model_ids(&self) -> Vec<String> {
        self.model_choices().into_iter().map(|m| m.id).collect()
    }

    /// Return the effective model ID and `[agent].description` of each
    /// loaded, non-hidden config.
    pub(crate) fn model_choices(&self) -> Vec<ModelEntry> {
        self.app_state
            .configs
            .iter()
            .filter(|c| !c.agent.hidden)
            .map(|c| ModelEntry {
                id: c.agent_id().to_string(),
                description: c.agent.description.clone(),
            })
            .collect()
    }

    /// Whether more than one agent config is loaded.
    pub fn has_multiple_configs(&self) -> bool {
        self.app_state.configs.len() > 1
    }

    /// Check if `model_name` matches any loaded config's agent.name or agent.alias.
    /// Case-insensitive comparison against both name and alias independently.
    /// Returns the canonical effective ID (alias or name) on match.
    pub fn find_matching_model(&self, model_name: &str) -> Option<String> {
        let lower = model_name.to_lowercase();
        for config in self.app_state.configs.iter() {
            let effective_id = config.agent_id().to_string();

            // Match against effective ID, name, or alias independently
            if effective_id.to_lowercase() == lower
                || config.agent.name.to_lowercase() == lower
                || config
                    .agent
                    .alias
                    .as_ref()
                    .is_some_and(|a| a.to_lowercase() == lower)
            {
                return Some(effective_id);
            }
        }
        None
    }

    /// Get the system prompt from the config matching `model` (or first config if None).
    pub fn get_config_system_prompt(&self, model: Option<&str>) -> Option<String> {
        let config = if let Some(model_name) = model {
            let lower = model_name.to_lowercase();
            self.app_state
                .configs
                .iter()
                .find(|c| c.agent_id().to_lowercase() == lower)
        } else {
            self.app_state.configs.first()
        };
        config.map(|c| c.agent.system_prompt.clone())
    }

    /// Replace the system prompt in the config matching `model` (or first config if None).
    /// Reconstructs AppState since it holds configs behind Arc.
    pub fn override_system_prompt(&mut self, model: Option<&str>, new_prompt: String) {
        let mut configs: Vec<_> = (*self.app_state.configs).clone();
        let target = if let Some(model_name) = model {
            let lower = model_name.to_lowercase();
            configs
                .iter_mut()
                .find(|c| c.agent_id().to_lowercase() == lower)
        } else {
            configs.first_mut()
        };
        if let Some(config) = target {
            config.agent.system_prompt = new_prompt;
        }

        let old = &self.app_state;
        let configs = Arc::new(configs);
        self.app_state = Arc::new(AppState {
            runtime: aura_web_server::types::build_runtime(
                &configs,
                old.default_agent.clone(),
                &old.pending_approvals,
                old.hitl_webhook_hmac.clone(),
                &old.session_store,
            ),
            configs,
            tool_result_mode: old.tool_result_mode,
            tool_result_max_length: old.tool_result_max_length,
            streaming_buffer_size: old.streaming_buffer_size,
            runtime_chat_completions: old.runtime_chat_completions,
            aura_custom_events: old.aura_custom_events,
            aura_emit_reasoning: old.aura_emit_reasoning,
            debug_provider_errors: old.debug_provider_errors,
            streaming_timeout_secs: old.streaming_timeout_secs,
            first_chunk_timeout_secs: old.first_chunk_timeout_secs,
            stream_inactivity_timeout_secs: old.stream_inactivity_timeout_secs,
            shutdown_token: old.shutdown_token.clone(),
            stream_shutdown_token: old.stream_shutdown_token.clone(),
            active_requests: old.active_requests.clone(),
            default_agent: old.default_agent.clone(),
            additional_tools: additional_tools_factory(),
            slack_api: None,
            plugins: Arc::new(aura_web_server::plugins::PluginHost::none()),
            pending_approvals: old.pending_approvals.clone(),
            hitl_webhook_hmac: old.hitl_webhook_hmac.clone(),
            session_store: old.session_store.clone(),
        });
    }

    /// Convert CLI messages to web server ChatMessage format, preserving
    /// `tool_calls` on assistant messages and the full set of fields needed
    /// for `role: "tool"` follow-ups so the server's client-side tools path
    /// can reconstruct conversation history correctly.
    fn build_chat_request(
        messages: &[Message],
        tools: Option<&[ToolDefinition]>,
        model: Option<String>,
    ) -> ChatCompletionRequest {
        let web_messages: Vec<ChatMessage> = messages.iter().map(convert_cli_message).collect();
        let web_tools: Option<Vec<ClientToolDefinition>> = tools
            .filter(|t| !t.is_empty())
            .map(|t| t.iter().map(convert_cli_tool_def).collect());

        ChatCompletionRequest {
            model,
            messages: web_messages,
            max_tokens: None,
            stream: Some(true),
            metadata: None,
            user: None,
            tools: web_tools,
        }
    }

    #[allow(clippy::too_many_arguments)]
    pub async fn stream_chat(
        &self,
        messages: &[Message],
        tools: Option<&[ToolDefinition]>,
        session_id: &aura::SessionId,
        cancel: Arc<AtomicBool>,
        handler: &mut impl StreamHandler,
    ) -> Result<StreamResult> {
        let selected = get_selected_model();
        let mut req = Self::build_chat_request(messages, tools, selected);

        if self.app_state.runtime_chat_completions {
            let span = || tracing::info_span!(parent: None, "agent.stream", run.id = tracing::field::Empty);
            let stream = handlers::stream_chat(
                &self.app_state,
                req,
                session_id.clone(),
                self.extra_headers.clone(),
                span,
            )
            .await
            .map_err(|e| anyhow::anyhow!("{e}"))?;
            let sse_stream = stream.into_bytes().eventsource();
            return process_sse_events(sse_stream, cancel, handler).await;
        }

        let setup =
            handlers::prepare_request(&self.app_state, &mut req, session_id, &self.extra_headers)
                .await
                .map_err(|e| anyhow::anyhow!("{e}"))?;

        let config = handlers::build_completion_config(&self.app_state, &setup, None, true, true);

        let (chunk_tx, chunk_rx) =
            mpsc::channel::<Result<bytes::Bytes, String>>(self.app_state.streaming_buffer_size);
        let heartbeat_interval = Duration::from_secs(15);

        tokio::spawn(
            handlers::execute_completion(
                setup,
                config,
                DeliveryMode::Sse {
                    chunk_tx,
                    heartbeat_interval,
                },
            )
            .instrument(tracing::info_span!(parent: None, "agent.stream")),
        );

        // Convert the mpsc receiver into an eventsource stream.
        // Each chunk from execute_completion is a complete SSE-formatted message
        // (e.g., "data: {json}\n\n" or "event: aura.tool_requested\ndata: {json}\n\n").
        // Use filter + map (synchronous) instead of filter_map (async) to stay Unpin.
        let byte_stream = ReceiverStream::new(chunk_rx)
            .filter(|r| std::future::ready(r.is_ok()))
            .map(|r| r.map_err(std::io::Error::other));
        let sse_stream = byte_stream.eventsource();

        // Parse SSE events through the same parser used by the HTTP backend
        process_sse_events(sse_stream, cancel, handler).await
    }

    pub async fn summarize(
        &self,
        text: &str,
        session_id: &aura::SessionId,
    ) -> Result<(String, Option<(u64, u64)>)> {
        let selected = get_selected_model();

        let prompt = format!(
            "You are a title generator. Given an assistant response, produce a single short \
             plain-text title (max 72 chars) that summarizes it. No markdown, no quotes, no \
             punctuation at the end. Just the title.\n\n{}",
            text
        );

        let mut req = ChatCompletionRequest {
            model: selected,
            messages: vec![ChatMessage {
                role: Role::User,
                content: Some(prompt),
                tool_calls: None,
                tool_call_id: None,
                name: None,
            }],
            max_tokens: None,
            stream: Some(false),
            metadata: None,
            user: None,
            tools: None,
        };

        if self.app_state.runtime_chat_completions {
            let span = || {
                tracing::info_span!(
                    parent: None,
                    "agent.stream.summarize",
                    run.id = tracing::field::Empty
                )
            };
            let response = handlers::complete_chat(
                &self.app_state,
                req,
                session_id.clone(),
                self.extra_headers.clone(),
                span,
            )
            .await
            .map_err(|e| anyhow::anyhow!("{e}"))?;
            let usage = response
                .usage
                .map(|u| (u.prompt_tokens, u.completion_tokens));
            let content = response
                .choices
                .into_iter()
                .next()
                .and_then(|choice| choice.message.content)
                .unwrap_or_default();
            return Ok((content.trim().to_string(), usage));
        }

        let setup =
            handlers::prepare_request(&self.app_state, &mut req, session_id, &self.extra_headers)
                .await
                .map_err(|e| anyhow::anyhow!("{e}"))?;

        let config = handlers::build_completion_config(&self.app_state, &setup, None, false, false);

        let (result_tx, result_rx) = tokio::sync::oneshot::channel::<CollectedResult>();

        tokio::spawn(
            handlers::execute_completion(setup, config, DeliveryMode::Collect { result_tx })
                .instrument(tracing::info_span!(parent: None, "agent.stream.summarize")),
        );

        match result_rx.await {
            Ok(collected) => {
                let usage = collected
                    .outcome
                    .usage
                    .map(|u| (u.prompt_tokens, u.completion_tokens));
                Ok((collected.outcome.content.trim().to_string(), usage))
            }
            Err(_) => Ok(("Response".to_string(), None)),
        }
    }

    pub async fn list_models(&self) -> Result<Vec<String>> {
        Ok(self.model_ids())
    }

    pub(crate) fn startup_agent_overview(&self) -> Option<aura_events::AgentInfo> {
        let selected = get_selected_model();
        self.agent_overview_for_model(selected.as_deref())
    }

    /// Project non-hidden configs into a `ServerInfo` and resolve the overview
    /// agent with the shared selection policy (`backend::select_agent`).
    /// Standalone has no default agent, so multi-config needs an explicit
    /// selection.
    fn agent_overview_for_model(&self, selected: Option<&str>) -> Option<aura_events::AgentInfo> {
        let agents = self
            .app_state
            .configs
            .iter()
            .filter(|config| !config.agent.hidden)
            .map(aura::agent_info)
            .collect();
        super::select_agent(
            aura_events::ServerInfo {
                default_agent: None,
                agents,
            },
            selected,
        )
    }
}

/// Map the CLI-side `Message` (OpenAI-shaped, with role as a string) to the
/// web-server `ChatMessage` (typed `Role` enum, separate tool fields).
fn convert_cli_message(m: &Message) -> ChatMessage {
    let role = match m.role.as_str() {
        "user" => Role::User,
        "assistant" => Role::Assistant,
        "system" => Role::System,
        "tool" => Role::Tool,
        _ => Role::Unknown,
    };
    let tool_calls = m
        .tool_calls
        .as_ref()
        .map(|calls| calls.iter().map(convert_cli_tool_call).collect());
    ChatMessage {
        role,
        content: m.content.clone(),
        tool_calls,
        tool_call_id: m.tool_call_id.clone(),
        name: m.name.clone(),
    }
}

/// Map a CLI-side `ToolCallInfo` to a web-server `ChatMessageToolCall`.
fn convert_cli_tool_call(tc: &ToolCallInfo) -> ChatMessageToolCall {
    ChatMessageToolCall {
        id: tc.id.clone(),
        call_type: tc.call_type.clone(),
        function: ChatMessageFunctionCall {
            name: tc.function.name.clone(),
            arguments: tc.function.arguments.clone(),
        },
    }
}

/// Map a CLI-side `ToolDefinition` to a web-server `ClientToolDefinition`,
/// preserving the OpenAI `{ type, function: { name, description, parameters } }` shape.
fn convert_cli_tool_def(def: &ToolDefinition) -> ClientToolDefinition {
    ClientToolDefinition {
        tool_type: def.tool_type.clone(),
        function: ClientFunctionDefinition {
            name: def.function.name.clone(),
            description: Some(def.function.description.clone()),
            parameters: Some(def.function.parameters.clone()),
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::api::types::Message;

    /// Construct a DirectBackend with test configs (no real TOML loading).
    fn make_backend(configs: Vec<aura_config::Config>) -> DirectBackend {
        let configs = Arc::new(configs);
        let pending_approvals = aura::hitl::PendingApprovals::new();
        let session_store: Arc<dyn SessionStore> = Arc::new(InMemorySessionStore::new());
        let app_state = Arc::new(AppState {
            runtime: aura_web_server::types::build_runtime(
                &configs,
                None,
                &pending_approvals,
                None,
                &session_store,
            ),
            configs,
            tool_result_mode: ToolResultMode::Aura,
            tool_result_max_length: 0,
            streaming_buffer_size: 400,
            runtime_chat_completions: false,
            aura_custom_events: true,
            aura_emit_reasoning: true,
            debug_provider_errors: true,
            streaming_timeout_secs: 900,
            first_chunk_timeout_secs: 30,
            stream_inactivity_timeout_secs: 0,
            shutdown_token: CancellationToken::new(),
            stream_shutdown_token: CancellationToken::new(),
            active_requests: Arc::new(ActiveRequestTracker::new()),
            default_agent: None,
            additional_tools: additional_tools_factory(),
            slack_api: None,
            plugins: Arc::new(aura_web_server::plugins::PluginHost::none()),
            pending_approvals,
            hitl_webhook_hmac: None,
            session_store,
        });
        // Synthetic: these configs were built in memory, not loaded from
        // disk, so point at paths that cannot exist.
        let agent_files = app_state
            .configs
            .iter()
            .map(|c| AgentFile {
                id: c.agent_id().to_owned(),
                path: PathBuf::from(format!("/nonexistent/{}.toml", c.agent_id())),
                hidden: c.agent.hidden,
            })
            .collect();
        DirectBackend {
            app_state,
            extra_headers: HashMap::new(),
            config_path: PathBuf::from("/nonexistent/in-memory-test-config.toml"),
            agent_files,
        }
    }

    /// Create a Config with the given agent name, alias, and system prompt.
    fn make_config(name: &str, alias: Option<&str>, system_prompt: &str) -> aura_config::Config {
        let mut config = aura_config::Config::default();
        config.agent.name = name.to_string();
        config.agent.alias = alias.map(|a| a.to_string());
        config.agent.system_prompt = system_prompt.to_string();
        config
    }

    fn make_orch_config(name: &str, alias: Option<&str>, worker: &str) -> aura_config::Config {
        let alias = alias
            .map(|alias| format!(r#"alias = "{alias}""#))
            .unwrap_or_default();
        aura_config::load_config_from_str(&format!(
            r#"
[agent]
name = "{name}"
{alias}
system_prompt = "p"
[agent.llm]
provider = "openai"
model = "gpt-4o"
api_key = "k"

[orchestration]
enabled = true

[orchestration.worker.{worker}]
description = "{worker} work"
preamble = "p"
"#
        ))
        .unwrap()
    }

    fn agent_worker_names(agent: Option<aura_events::AgentInfo>) -> Vec<String> {
        agent
            .map(|agent| {
                agent
                    .workers
                    .into_iter()
                    .map(|worker| worker.name)
                    .collect()
            })
            .unwrap_or_default()
    }

    // -----------------------------------------------------------------------
    // find_matching_model
    // -----------------------------------------------------------------------

    #[test]
    fn find_matching_model_by_name() {
        let backend = make_backend(vec![make_config("Math Agent", None, "You do math.")]);
        assert_eq!(
            backend.find_matching_model("Math Agent"),
            Some("Math Agent".to_string())
        );
    }

    #[test]
    fn find_matching_model_by_alias() {
        let backend = make_backend(vec![make_config("Math Agent", Some("math"), "prompt")]);
        assert_eq!(
            backend.find_matching_model("math"),
            Some("math".to_string())
        );
    }

    #[test]
    fn find_matching_model_by_name_when_alias_exists() {
        let backend = make_backend(vec![make_config("Math Agent", Some("math"), "prompt")]);
        assert_eq!(
            backend.find_matching_model("Math Agent"),
            Some("math".to_string())
        );
    }

    #[test]
    fn find_matching_model_case_insensitive() {
        let backend = make_backend(vec![make_config("Math Agent", None, "prompt")]);
        assert_eq!(
            backend.find_matching_model("math agent"),
            Some("Math Agent".to_string())
        );
    }

    #[test]
    fn find_matching_model_no_match() {
        let backend = make_backend(vec![make_config("Math Agent", None, "prompt")]);
        assert_eq!(backend.find_matching_model("Code Agent"), None);
    }

    #[test]
    fn find_matching_model_multiple_configs() {
        let backend = make_backend(vec![
            make_config("Math Agent", Some("math"), "prompt"),
            make_config("Code Agent", Some("code"), "prompt"),
        ]);
        assert_eq!(
            backend.find_matching_model("code"),
            Some("code".to_string())
        );
        assert_eq!(
            backend.find_matching_model("Math Agent"),
            Some("math".to_string())
        );
    }

    // -----------------------------------------------------------------------
    // has_multiple_configs
    // -----------------------------------------------------------------------

    #[test]
    fn has_multiple_configs_true() {
        let backend = make_backend(vec![make_config("A", None, ""), make_config("B", None, "")]);
        assert!(backend.has_multiple_configs());
    }

    #[test]
    fn has_multiple_configs_false() {
        let backend = make_backend(vec![make_config("A", None, "")]);
        assert!(!backend.has_multiple_configs());
    }

    // -----------------------------------------------------------------------
    // model_ids
    // -----------------------------------------------------------------------

    #[test]
    fn config_file_for_single_config_ignores_selection() {
        let backend = make_backend(vec![make_config("Only", None, "p")]);
        let expected = Path::new("/nonexistent/Only.toml");
        assert_eq!(backend.config_file_for(None), Some(expected));
        assert_eq!(
            backend.config_file_for(Some("something-else")),
            Some(expected)
        );
    }

    #[test]
    fn agent_files_keep_hidden_agents_and_flag_them() {
        let mut ghost = make_config("Ghost", None, "p");
        ghost.agent.hidden = true;
        let backend = make_backend(vec![make_config("Seen", None, "p"), ghost]);
        let flags: Vec<(&str, bool)> = backend
            .agent_files()
            .iter()
            .map(|agent| (agent.id.as_str(), agent.hidden))
            .collect();
        assert_eq!(flags, vec![("Seen", false), ("Ghost", true)]);
        // Hidden agents stay reachable by explicit selection.
        assert_eq!(
            backend.config_file_for(Some("ghost")),
            Some(Path::new("/nonexistent/Ghost.toml"))
        );
    }

    #[test]
    fn config_file_for_multiple_configs_needs_a_matching_selection() {
        let backend = make_backend(vec![
            make_config("Alpha", Some("a"), "p"),
            make_config("Beta", None, "p"),
        ]);
        assert_eq!(backend.config_file_for(None), None);
        assert_eq!(backend.config_file_for(Some("gamma")), None);
        assert_eq!(
            backend.config_file_for(Some("a")),
            Some(Path::new("/nonexistent/a.toml"))
        );
        // Name and alias both resolve, case-insensitively, to the alias-keyed file.
        assert_eq!(
            backend.config_file_for(Some("ALPHA")),
            Some(Path::new("/nonexistent/a.toml"))
        );
        assert_eq!(
            backend.config_file_for(Some("beta")),
            Some(Path::new("/nonexistent/Beta.toml"))
        );
    }

    #[test]
    fn model_ids_uses_alias_when_present() {
        let backend = make_backend(vec![
            make_config("Math Agent", Some("math"), ""),
            make_config("Code Agent", None, ""),
        ]);
        assert_eq!(backend.model_ids(), vec!["math", "Code Agent"]);
    }

    #[test]
    fn model_choices_carry_agent_descriptions() {
        let mut described = make_config("SRE Agent", Some("sre"), "");
        described.agent.description = Some("Triage production incidents".to_string());
        let backend = make_backend(vec![described, make_config("Plain", None, "")]);
        assert_eq!(
            backend.model_choices(),
            vec![
                ModelEntry {
                    id: "sre".to_string(),
                    description: Some("Triage production incidents".to_string()),
                },
                ModelEntry {
                    id: "Plain".to_string(),
                    description: None,
                },
            ]
        );
    }

    #[test]
    fn model_ids_excludes_hidden_agents() {
        let mut hidden = make_config("Secret Agent", None, "");
        hidden.agent.hidden = true;
        let backend = make_backend(vec![make_config("Visible Agent", None, ""), hidden]);
        assert_eq!(backend.model_ids(), vec!["Visible Agent"]);
    }

    #[test]
    fn find_matching_model_finds_hidden_agents() {
        let mut hidden = make_config("Secret Agent", None, "");
        hidden.agent.hidden = true;
        let backend = make_backend(vec![hidden]);
        assert_eq!(
            backend.find_matching_model("Secret Agent"),
            Some("Secret Agent".to_string())
        );
    }

    #[test]
    fn startup_agent_overview_uses_single_config_for_any_selected_model() {
        let backend = make_backend(vec![make_orch_config("orch", None, "planner")]);

        let agent = backend.agent_overview_for_model(Some("provider-model"));

        assert_eq!(agent.as_ref().map(|agent| agent.id.as_str()), Some("orch"));
        assert_eq!(
            agent.as_ref().map(|agent| agent.model.as_str()),
            Some("gpt-4o")
        );
        assert_eq!(
            agent.as_ref().and_then(|agent| agent.mcp_servers.as_ref()),
            Some(&std::collections::BTreeMap::new())
        );
        assert_eq!(agent_worker_names(agent), vec!["planner"]);
    }

    #[test]
    fn startup_agent_overview_requires_selected_model_with_multiple_configs() {
        let orch = make_orch_config("orch", None, "planner");
        let solo = make_config("solo", None, "p");
        let mut ghost = make_config("ghost", None, "p");
        ghost.agent.hidden = true;
        let backend = make_backend(vec![solo, orch, ghost]);

        let agent = backend.agent_overview_for_model(Some("orch"));

        assert_eq!(agent.as_ref().map(|agent| agent.id.as_str()), Some("orch"));
        assert_eq!(agent_worker_names(agent), vec!["planner"]);
        assert!(backend.agent_overview_for_model(None).is_none());
        assert!(backend.agent_overview_for_model(Some("ghost")).is_none());
    }

    // -----------------------------------------------------------------------
    // get_config_system_prompt
    // -----------------------------------------------------------------------

    #[test]
    fn get_config_system_prompt_first_when_none() {
        let backend = make_backend(vec![
            make_config("A", None, "first prompt"),
            make_config("B", None, "second prompt"),
        ]);
        assert_eq!(
            backend.get_config_system_prompt(None),
            Some("first prompt".to_string())
        );
    }

    #[test]
    fn get_config_system_prompt_by_model() {
        let backend = make_backend(vec![
            make_config("Math", Some("math"), "math prompt"),
            make_config("Code", Some("code"), "code prompt"),
        ]);
        assert_eq!(
            backend.get_config_system_prompt(Some("code")),
            Some("code prompt".to_string())
        );
    }

    // -----------------------------------------------------------------------
    // override_system_prompt
    // -----------------------------------------------------------------------

    #[test]
    fn override_system_prompt_first_when_none() {
        let mut backend = make_backend(vec![make_config("A", None, "original")]);
        backend.override_system_prompt(None, "overridden".to_string());
        assert_eq!(
            backend.get_config_system_prompt(None),
            Some("overridden".to_string())
        );
    }

    #[test]
    fn override_system_prompt_by_model() {
        let mut backend = make_backend(vec![
            make_config("Math", Some("math"), "math original"),
            make_config("Code", Some("code"), "code original"),
        ]);
        backend.override_system_prompt(Some("code"), "code overridden".to_string());
        assert_eq!(
            backend.get_config_system_prompt(Some("code")),
            Some("code overridden".to_string())
        );
        // Other config unchanged
        assert_eq!(
            backend.get_config_system_prompt(Some("math")),
            Some("math original".to_string())
        );
    }

    // -----------------------------------------------------------------------
    // build_chat_request
    // -----------------------------------------------------------------------

    #[test]
    fn user_role_mapping() {
        let msgs = vec![Message::user("hello")];
        let req = DirectBackend::build_chat_request(&msgs, None, None);
        assert_eq!(req.messages[0].role, Role::User);
    }

    #[test]
    fn assistant_role_mapping() {
        let msgs = vec![Message::assistant("hi")];
        let req = DirectBackend::build_chat_request(&msgs, None, None);
        assert_eq!(req.messages[0].role, Role::Assistant);
    }

    #[test]
    fn system_role_mapping() {
        let msgs = vec![Message::system("you are helpful")];
        let req = DirectBackend::build_chat_request(&msgs, None, None);
        assert_eq!(req.messages[0].role, Role::System);
    }

    #[test]
    fn tool_role_mapping_carries_call_id() {
        // Tool follow-ups must arrive as `Role::Tool` with the originating
        // tool_call_id so the server's client-side tools path can correlate
        // them with the assistant's prior tool_call.
        let msgs = vec![Message::tool_result("call_1", "Read", "content")];
        let req = DirectBackend::build_chat_request(&msgs, None, None);
        assert_eq!(req.messages[0].role, Role::Tool);
        assert_eq!(req.messages[0].tool_call_id.as_deref(), Some("call_1"));
        assert_eq!(req.messages[0].content.as_deref(), Some("content"));
    }

    #[test]
    fn assistant_with_tool_calls_round_trips() {
        // Empty content + tool_calls must serialize to the wire as `content: null`
        // (Option<String> = None), with the tool_calls preserved.
        let msgs = vec![Message::assistant_with_tool_calls(None, vec![])];
        let req = DirectBackend::build_chat_request(&msgs, None, None);
        assert!(req.messages[0].content.is_none());
        assert!(req.messages[0].tool_calls.is_some());
    }

    #[test]
    fn model_passed_through() {
        let msgs = vec![Message::user("hi")];
        let req = DirectBackend::build_chat_request(&msgs, None, Some("gpt-4".to_string()));
        assert_eq!(req.model, Some("gpt-4".to_string()));
    }

    #[test]
    fn model_none_passed_through() {
        let msgs = vec![Message::user("hi")];
        let req = DirectBackend::build_chat_request(&msgs, None, None);
        assert!(req.model.is_none());
    }

    #[test]
    fn stream_always_true() {
        let msgs = vec![Message::user("hi")];
        let req = DirectBackend::build_chat_request(&msgs, None, None);
        assert_eq!(req.stream, Some(true));
    }

    #[test]
    fn empty_tools_omits_field() {
        let msgs = vec![Message::user("hi")];
        let req = DirectBackend::build_chat_request(&msgs, Some(&[]), None);
        assert!(req.tools.is_none());
    }

    #[test]
    fn tools_round_trip() {
        use crate::api::types::{FunctionDefinition, ToolDefinition};
        let tools = vec![ToolDefinition {
            tool_type: "function".to_string(),
            function: FunctionDefinition {
                name: "Shell".to_string(),
                description: "run a shell command".to_string(),
                parameters: serde_json::json!({"type": "object"}),
            },
        }];
        let msgs = vec![Message::user("hi")];
        let req = DirectBackend::build_chat_request(&msgs, Some(&tools), None);
        let tools = req.tools.expect("tools should be present");
        assert_eq!(tools.len(), 1);
        assert_eq!(tools[0].function.name, "Shell");
    }
}
