pub mod http;

#[cfg(feature = "standalone-cli")]
pub mod direct;

use std::sync::Arc;
use std::sync::atomic::AtomicBool;

use anyhow::Result;

use crate::api::stream::{StreamHandler, StreamResult};
use crate::api::types::{Message, ToolDefinition};
use crate::cli::Args;
use crate::config::AppConfig;

/// Backend for communicating with an LLM.
///
/// `Http` connects to an aura-web-server via HTTP/SSE (existing behavior).
/// `Direct` (behind `standalone-cli` feature) builds an agent in-process
/// from TOML config and consumes the native stream directly.
pub enum Backend {
    Http(http::HttpBackend),
    #[cfg(feature = "standalone-cli")]
    Direct(direct::DirectBackend),
}

impl Backend {
    /// Create the appropriate backend based on config.
    ///
    /// When `is_standalone` is true, uses `DirectBackend` with the config
    /// resolved by [`crate::agent_config::resolve`]. Otherwise, uses
    /// `HttpBackend` (HTTP/SSE to aura-web-server).
    pub fn from_config(
        _rt: &tokio::runtime::Runtime,
        config: &AppConfig,
        _args: &Args,
        _is_standalone: bool,
    ) -> Result<Self> {
        #[cfg(feature = "standalone-cli")]
        if _is_standalone {
            let config_path = crate::agent_config::resolve(_args.agent_config.as_deref())?;
            let direct = _rt.block_on(direct::DirectBackend::from_toml(
                &config_path,
                config.extra_headers.clone(),
            ))?;
            return Ok(Self::Direct(direct));
        }

        // Parsed here, once HTTP mode is chosen: standalone mode ignores the
        // server URL, so one that is not a URL must not stop it.
        let api_url = crate::api::api_url::ApiUrl::parse(&config.api_url)?;
        Ok(Self::Http(http::HttpBackend::new(config.clone(), api_url)))
    }

    /// Send a streaming chat completion and process the response, invoking
    /// `handler`'s methods for each event.
    ///
    /// The liveness policy applies only to runs the HTTP backend starts on
    /// the runtime API. Standalone turns ignore it.
    pub async fn stream_chat(
        &self,
        messages: &[Message],
        tools: Option<&[ToolDefinition]>,
        session_id: &aura_events::SessionId,
        liveness: aura_events::run::LivenessPolicy,
        cancel: Arc<AtomicBool>,
        handler: &mut impl StreamHandler,
    ) -> Result<StreamResult> {
        match self {
            Self::Http(http) => {
                http.stream_chat(messages, tools, session_id, liveness, cancel, handler)
                    .await
            }
            #[cfg(feature = "standalone-cli")]
            Self::Direct(direct) => {
                direct
                    .stream_chat(messages, tools, session_id, cancel, handler)
                    .await
            }
        }
    }

    /// Ask the LLM for a short summary/title of the given text.
    /// Returns (summary_text, optional (prompt_tokens, completion_tokens)).
    ///
    /// `session_id` should be the resolved summary session ID (typically the
    /// chat session ID with a `-summary` suffix) so server-side tracing can
    /// correlate title-gen calls with their parent chat session without
    /// polluting the chat session itself.
    pub async fn summarize(
        &self,
        text: &str,
        session_id: &aura_events::SessionId,
    ) -> Result<(String, Option<(u64, u64)>)> {
        match self {
            Self::Http(http) => http.summarize(text, session_id).await,
            #[cfg(feature = "standalone-cli")]
            Self::Direct(direct) => direct.summarize(text, session_id).await,
        }
    }

    /// Fetch available model IDs.
    pub async fn list_models(&self) -> Result<Vec<String>> {
        match self {
            Self::Http(http) => http.list_models().await,
            #[cfg(feature = "standalone-cli")]
            Self::Direct(direct) => direct.list_models().await,
        }
    }

    /// Human-readable description of what this CLI is connected to, for the
    /// startup banner. Standalone mode runs the agent in-process (no remote
    /// server); HTTP mode reports the server's base URL and version.
    pub async fn connection_summary(&self) -> String {
        match self {
            Self::Http(http) => http.connection_summary().await,
            #[cfg(feature = "standalone-cli")]
            Self::Direct(_) => "standalone".to_string(),
        }
    }

    pub async fn startup_agent_overview(&self) -> Option<aura_events::AgentInfo> {
        match self {
            Self::Http(http) => http.startup_agent_overview().await,
            #[cfg(feature = "standalone-cli")]
            Self::Direct(direct) => direct.startup_agent_overview(),
        }
    }

    /// A new conversation.
    ///
    /// In HTTP mode over the runtime API the conversation is a server
    /// session, kept on the server: the session `AURA_EXTRA_HEADERS` locks
    /// this CLI to, or else a fresh one, so the conversation and its session
    /// share one id. Otherwise it is kept on disk under a UUID.
    pub fn new_conversation(
        &self,
    ) -> std::io::Result<crate::repl::conversations::ConversationStore> {
        use crate::repl::conversations::ConversationStore;
        match self
            .as_http()
            .filter(|http| http.runtime_client().is_some())
        {
            Some(http) => Ok(match http.session_from_headers() {
                Some(session) => ConversationStore::kept_on_server(&session),
                None => ConversationStore::new_on_server(),
            }),
            None => ConversationStore::new_on_disk(),
        }
    }

    /// The session that `x-chat-session-id` in `AURA_EXTRA_HEADERS` locks
    /// this CLI to. `None` in standalone mode.
    pub fn session_name_from_headers(&self) -> Option<&aura_events::SessionId> {
        self.as_http()?.session_name_from_headers()
    }

    /// The HTTP backend, which `/sessions` and `/attach` use to read the
    /// server's runtime. `None` in standalone mode.
    pub fn as_http(&self) -> Option<&http::HttpBackend> {
        match self {
            Self::Http(http) => Some(http),
            #[cfg(feature = "standalone-cli")]
            Self::Direct(_) => None,
        }
    }

    /// Access the direct backend (standalone mode only). Panics if not Direct.
    #[cfg(feature = "standalone-cli")]
    pub fn as_direct(&self) -> &direct::DirectBackend {
        match self {
            Self::Direct(d) => d,
            _ => panic!("as_direct() called on non-Direct backend"),
        }
    }

    /// Access the direct backend mutably (standalone mode only). Panics if not Direct.
    #[cfg(feature = "standalone-cli")]
    pub fn as_direct_mut(&mut self) -> &mut direct::DirectBackend {
        match self {
            Self::Direct(d) => d,
            _ => panic!("as_direct_mut() called on non-Direct backend"),
        }
    }

    /// Initialize the model cache for the `/model` command.
    ///
    /// - HttpBackend: configures background HTTP fetching from `/v1/models`
    /// - DirectBackend: seeds the cache immediately from loaded configs
    pub fn setup_model_cache(&self, config: &AppConfig) {
        match self {
            Self::Http(http) => {
                crate::ui::prompt::set_model_fetch_config(
                    http.api_url().models_url().to_string(),
                    config.api_key.clone(),
                    config.extra_headers.clone(),
                );
                if let Some(runtime) = http.runtime_client() {
                    crate::ui::session_list::set_runtime_client(runtime);
                }
            }
            #[cfg(feature = "standalone-cli")]
            Self::Direct(direct) => {
                crate::ui::prompt::seed_model_cache(direct.model_choices());
            }
        }
    }
}

/// Priority: single-agent passthrough > selected model > default_agent.
/// Id matching is case-insensitive.
pub(crate) fn select_agent(
    info: aura_events::ServerInfo,
    selected: Option<&str>,
) -> Option<aura_events::AgentInfo> {
    if info.agents.len() == 1 {
        return info.agents.into_iter().next();
    }
    let target = selected.or(info.default_agent.as_deref())?;
    info.agents
        .into_iter()
        .find(|agent| agent.id.eq_ignore_ascii_case(target))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_fixtures::{agent, worker};
    use aura_events::{AgentInfo, McpServerOverview, ServerInfo};
    use std::collections::BTreeMap;

    fn server_info(agents: Vec<AgentInfo>, default_agent: Option<&str>) -> ServerInfo {
        ServerInfo {
            default_agent: default_agent.map(str::to_owned),
            agents,
        }
    }

    #[test]
    fn select_agent_resolves_expected_agent() {
        let cases = [
            (
                "single-agent passthrough",
                server_info(vec![agent("solo", vec![])], None),
                None,
                Some("solo"),
            ),
            (
                "multi-agent selected match is case-insensitive",
                server_info(vec![agent("solo", vec![]), agent("orch", vec![])], None),
                Some("ORCH"),
                Some("orch"),
            ),
            (
                "multi-agent default agent fallback is case-insensitive",
                server_info(
                    vec![agent("solo", vec![]), agent("orch", vec![])],
                    Some("Orch"),
                ),
                None,
                Some("orch"),
            ),
            (
                "selected miss does not fall back to default agent",
                server_info(
                    vec![agent("solo", vec![]), agent("orch", vec![])],
                    Some("orch"),
                ),
                Some("nonexistent"),
                None,
            ),
        ];

        for (name, info, selected, expected_id) in cases {
            let agent = select_agent(info, selected);
            assert_eq!(
                agent.as_ref().map(|agent| agent.id.as_str()),
                expected_id,
                "{name}"
            );
        }
    }

    #[test]
    fn select_agent_passes_agent_info_through_whole() {
        let mut orch = agent("orch", vec![worker("planner"), worker("writer")]);
        let mut servers = BTreeMap::new();
        servers.insert(
            "logs".to_string(),
            McpServerOverview::Sse {
                url: "https://logs.example.com/sse".to_string(),
                description: None,
                tools: None,
            },
        );
        orch.mcp_servers = Some(servers.clone());
        let info = server_info(vec![agent("solo", vec![]), orch], None);
        let agent = select_agent(info, Some("orch")).expect("orch should be selected");
        let names: Vec<_> = agent.workers.iter().map(|w| w.name.as_str()).collect();
        assert_eq!(names, ["planner", "writer"]);
        assert_eq!(agent.model, "gpt-4o");
        assert_eq!(agent.mcp_servers, Some(servers));
    }

    #[test]
    fn select_agent_accepts_old_server_payload_without_mcp_presence() {
        let info: ServerInfo = serde_json::from_value(serde_json::json!({
            "default_agent": "orch",
            "agents": [{
                "id": "orch",
                "model": "gpt-4o",
                "workers": []
            }]
        }))
        .unwrap();
        let agent = select_agent(info, None).expect("old server agent should remain selectable");

        assert_eq!(agent.mcp_servers, None);
    }
}
