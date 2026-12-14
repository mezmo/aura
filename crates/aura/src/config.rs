//! The context an agent is built from.
//!
//! Pure, serializable config types live in the `aura-config` crate. This module
//! holds [`AgentBuildContext`], which composes those TOML-parsed values with
//! non-serializable fields: tool wrappers, persistence handles, scratchpad
//! state, and the session id.

use crate::forwarded_headers::ForwardedHeaders;
use crate::hitl::HitlPolicy;
use crate::scratchpad::ScratchpadToolsConfig;
use crate::tool_middleware::{MiddlewareStack, ToolMiddleware};
use crate::tool_wrapper::{ToolCallContext, ToolWrapper};
use aura_config::GlobPattern;
use std::sync::Arc;

// Re-export the pure config types from `aura-config` so existing
// `crate::config::*` paths keep resolving after the structs moved out. These
// are the single source of truth — `aura` no longer defines its own copies.
pub use aura_config::{
    AgentSettings, EmbeddingConfig, LlmConfig, McpConfig, McpServerConfig, McpUserAgent,
    OrchestrationConfig, ReasoningEffort, SkillConfig, SkillName, TodoToolsConfig, ToolsConfig,
    VectorStoreConfig, VectorStoreType, default_mcp_user_agent,
};

/// Type alias for tool context factory function.
pub type ToolContextFactory = Arc<dyn Fn(&str) -> ToolCallContext + Send + Sync>;

/// Resolved per-worker skill override.
///
/// Inheriting `[agent.skills]` is not a variant: there is deliberately no
/// `Inherit` and no `Default` impl, so a map lookup cannot silently turn
/// "inherit" into "disable" via `unwrap_or_default()`.
#[derive(Debug, Clone)]
pub enum WorkerSkills {
    /// `skills.local = []`: the worker gets no skills.
    Disable,
    /// Discovered skills replacing `[agent.skills]` wholesale (no merging).
    Override(Vec<SkillConfig>),
}

pub use aura_events::{RunId, SessionId};

/// The resolved input to preparing an agent: the TOML sections, what one
/// request resolves before the build (forwarded headers, the HITL route,
/// discovered skills), and what the orchestrator injects for a worker (tool
/// wrapper, middleware, persistence, the `submit_result` decision).
///
/// The TOML `[agent]` table is the distinct `aura_config::AgentConfig`.
#[derive(Default)]
pub struct AgentBuildContext {
    pub llm: LlmConfig,
    pub agent: AgentSettings,
    /// The loaded config's identifier, as the server routes it: its alias
    /// when set, otherwise its `[agent].name`.
    pub config_agent: String,
    /// The name the metrics label this worker by.
    pub worker: Option<String>,
    pub vector_stores: Vec<VectorStoreConfig>,
    pub mcp: Option<McpConfig>,
    pub tools: Option<ToolsConfig>,
    /// Top-level persistence directory shared by scratchpad and orchestration
    /// artifacts. Scratchpad: `{memory_dir}/scratchpad/` (single-agent) or
    /// `{memory_dir}/{run_id}/iteration-{n}/scratchpad/` (orchestration).
    /// `[orchestration.artifacts].memory_dir` is still honored as a legacy fallback.
    pub memory_dir: Option<String>,
    /// Orchestration mode configuration (multi-agent workflows)
    pub orchestration: Option<OrchestrationConfig>,

    /// Discovered per-worker skill overrides keyed by worker name. Populated
    /// by `RigBuilder` at build time because skill discovery does filesystem
    /// IO and can fail, so it cannot live on the pure config types. A present
    /// key overrides `[agent.skills]` for that worker; an absent key inherits.
    pub worker_skills: std::collections::HashMap<String, WorkerSkills>,

    // === Extension fields ===
    // These allow callers to customize agent building without modifying the builder.
    // The orchestrator uses these to inject tool wrappers and override preambles.
    /// Optional tool wrapper applied to all MCP tools.
    /// When set, all MCP tools are wrapped with this wrapper.
    pub tool_wrapper: Option<Arc<dyn ToolWrapper + Send + Sync>>,

    /// Layers MCP tools run through, outside `tool_wrapper`.
    pub tool_middleware: Option<MiddlewareStack>,

    /// Factory for creating ToolCallContext per tool.
    /// Allows callers to inject metadata (task_id, attempt) into wrapped tool calls.
    pub tool_context_factory: Option<ToolContextFactory>,

    /// Override for system prompt.
    /// When set, this replaces agent.system_prompt entirely.
    pub preamble_override: Option<String>,

    /// Glob patterns selecting which MCP tools to include.
    pub mcp_filter: Option<Vec<GlobPattern>>,

    /// Shared persistence for injecting `read_artifact` tool into workers.
    /// When set, workers get access to result artifacts via the read_artifact tool.
    pub orchestration_persistence:
        Option<Arc<tokio::sync::Mutex<crate::orchestration::ExecutionPersistence>>>,

    /// The session this agent runs in.
    pub session_id: Option<SessionId>,

    /// Scratchpad storage/budget handed to the 8 exploration tools.
    /// `Some` when scratchpad is wired up for this agent or worker.
    pub scratchpad_tools_config: Option<ScratchpadToolsConfig>,

    /// Shared decision state for worker `submit_result` tool.
    /// When set, workers get the `submit_result` tool for structured output.
    pub orchestration_submit_result: Option<crate::orchestration::SubmitResultDecision>,

    /// The resolved `[hitl]` approval policy.
    pub hitl: Option<HitlPolicy>,

    /// The `[hitl]` config gate as a tool middleware layer.
    pub hitl_gate_layer: Option<Arc<dyn ToolMiddleware>>,

    /// The `[agent.tool_limits]` layer.
    pub tool_limit_layer: Option<Arc<dyn ToolMiddleware>>,

    /// The run this build serves.
    pub run_id: Option<RunId>,

    /// The request headers this build forwards; see [`ForwardedHeaders`].
    pub forwarded_headers: ForwardedHeaders,

    /// Computed instance UUID for this agent, derived from agent config and
    /// host identity. Threaded into HITL approval requests so webhook
    /// receivers can identify which instance raised each approval.
    pub instance_id: String,

    /// The `request_approval` tool, pre-built with its [`AgentScope`].
    ///
    /// [`AgentScope`]: crate::hitl::AgentScope
    pub hitl_request_approval_tool: Option<crate::hitl::RequestApprovalTool>,

    /// Recorder for this request's skill-tool invocations.
    pub skill_recorder: Option<Arc<crate::skill_tool::SkillInvocationRecorder>>,

    /// The MCP servers a start connected for this run alone.
    pub mcp_servers_for_run: crate::mcp::McpServersForRun,
}

// Manual Clone implementation because Arc<dyn Trait> fields require special handling
impl Clone for AgentBuildContext {
    fn clone(&self) -> Self {
        Self {
            llm: self.llm.clone(),
            agent: self.agent.clone(),
            config_agent: self.config_agent.clone(),
            worker: self.worker.clone(),
            vector_stores: self.vector_stores.clone(),
            mcp: self.mcp.clone(),
            tools: self.tools.clone(),
            memory_dir: self.memory_dir.clone(),
            orchestration: self.orchestration.clone(),
            worker_skills: self.worker_skills.clone(),
            // Arc fields clone the Arc (shared reference)
            tool_wrapper: self.tool_wrapper.clone(),
            tool_middleware: self.tool_middleware.clone(),
            tool_context_factory: self.tool_context_factory.clone(),
            preamble_override: self.preamble_override.clone(),
            mcp_filter: self.mcp_filter.clone(),
            orchestration_persistence: self.orchestration_persistence.clone(),
            session_id: self.session_id.clone(),
            scratchpad_tools_config: self.scratchpad_tools_config.clone(),
            orchestration_submit_result: self.orchestration_submit_result.clone(),
            hitl: self.hitl.clone(),
            hitl_gate_layer: self.hitl_gate_layer.clone(),
            tool_limit_layer: self.tool_limit_layer.clone(),
            run_id: self.run_id,
            forwarded_headers: self.forwarded_headers.clone(),
            instance_id: self.instance_id.clone(),
            hitl_request_approval_tool: self.hitl_request_approval_tool.clone(),
            skill_recorder: self.skill_recorder.clone(),
            mcp_servers_for_run: self.mcp_servers_for_run.clone(),
        }
    }
}

// Manual Debug implementation because Arc<dyn Trait> fields don't implement Debug
impl std::fmt::Debug for AgentBuildContext {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AgentBuildContext")
            .field("llm", &self.llm)
            .field("agent", &self.agent)
            .field("vector_stores", &self.vector_stores)
            .field("mcp", &self.mcp)
            .field("tools", &self.tools)
            .field("orchestration", &self.orchestration)
            .field(
                "tool_wrapper",
                &self.tool_wrapper.as_ref().map(|_| "<wrapper>"),
            )
            .field(
                "tool_middleware",
                &self.tool_middleware.as_ref().map(|s| s.layers().len()),
            )
            .field(
                "tool_context_factory",
                &self.tool_context_factory.as_ref().map(|_| "<factory>"),
            )
            .field("preamble_override", &self.preamble_override)
            .field("mcp_filter", &self.mcp_filter)
            .field(
                "orchestration_persistence",
                &self
                    .orchestration_persistence
                    .as_ref()
                    .map(|_| "<persistence>"),
            )
            .field("session_id", &self.session_id)
            .field(
                "orchestration_submit_result",
                &self
                    .orchestration_submit_result
                    .as_ref()
                    .map(|_| "<submit_result>"),
            )
            .field("hitl", &self.hitl.as_ref().map(|_| "<hitl>"))
            .field(
                "hitl_gate_layer",
                &self.hitl_gate_layer.as_ref().map(|_| "<gate>"),
            )
            .field(
                "tool_limit_layer",
                &self.tool_limit_layer.as_ref().map(|_| "<limits>"),
            )
            .field("run_id", &self.run_id)
            .field("forwarded_headers", &self.forwarded_headers)
            .field("instance_id", &self.instance_id)
            .field(
                "hitl_request_approval_tool",
                &self
                    .hitl_request_approval_tool
                    .as_ref()
                    .map(|_| "<request_approval>"),
            )
            .field(
                "skill_recorder",
                &self.skill_recorder.as_ref().map(|_| "<recorder>"),
            )
            .field("mcp_servers_for_run", &self.mcp_servers_for_run)
            .finish()
    }
}

impl AgentBuildContext {
    /// How this agent's metrics name it: the loaded config's identifier on
    /// both labels for the config's own agent, which is what `declare_config`
    /// declares its series under, and the worker's name beside it for a named
    /// worker.
    pub fn agent_labels(&self) -> crate::metrics::AgentLabels {
        match &self.worker {
            Some(worker) => crate::metrics::AgentLabels::new(&self.config_agent, worker),
            None => crate::metrics::AgentLabels::main(&self.config_agent),
        }
    }

    /// The stack MCP tools run through: the placed layers outside the
    /// caller's `tool_wrapper`, so the wrapper sees the raw tool output and
    /// every layer still runs when both are set.
    pub fn tool_middleware_stack(&self) -> Option<MiddlewareStack> {
        let wrapper = self
            .tool_wrapper
            .clone()
            .map(|wrapper| MiddlewareStack::from_wrapper(wrapper));
        match (self.tool_middleware.clone(), wrapper) {
            (Some(layers), Some(inner)) => Some(layers.around(inner)),
            (layers, inner) => layers.or(inner),
        }
    }

    /// Place `layer` outside every layer MCP tools already run through.
    pub fn add_outer_tool_layer(&mut self, layer: Arc<dyn ToolMiddleware>) {
        self.tool_middleware = Some(match self.tool_middleware.take() {
            Some(stack) => stack.wrapped_by(layer),
            None => MiddlewareStack::new(vec![layer]),
        });
    }

    /// Hold the agent's MCP and native run tools to its tool limits, counted
    /// on the run `run` holds. The layer goes outside every layer already
    /// placed, the HITL gate included, so a call past a limit never asks
    /// for an approval. Places nothing for an agent with no limits.
    pub fn add_tool_limit_layer(&mut self, run: &Arc<crate::run_context::BoundRun>) {
        if let Some(layer) =
            crate::tool_limits::ToolLimitLayer::for_agent(&self.agent.tool_limits, run)
        {
            self.add_outer_tool_layer(Arc::clone(&layer));
            self.tool_limit_layer = Some(layer);
        }
    }

    /// The layers a native run tool runs through: the tool limits outside
    /// the HITL gate, each when placed.
    pub fn native_tool_layers(&self) -> Option<MiddlewareStack> {
        let layers: Vec<Arc<dyn ToolMiddleware>> = [&self.tool_limit_layer, &self.hitl_gate_layer]
            .into_iter()
            .flatten()
            .cloned()
            .collect();
        (!layers.is_empty()).then(|| MiddlewareStack::new(layers))
    }

    /// Check if orchestration mode is enabled.
    ///
    /// Returns true if the `[orchestration]` section exists and `enabled = true`.
    /// Used by `build_streaming_agent()` to decide between Agent and Orchestrator.
    pub fn orchestration_enabled(&self) -> bool {
        self.orchestration
            .as_ref()
            .map(|o| o.enabled)
            .unwrap_or(false)
    }

    /// Resolve the effective persistence directory: top-level `memory_dir`,
    /// or `[orchestration.artifacts].memory_dir` as a legacy fallback.
    pub fn effective_memory_dir(&self) -> Option<&str> {
        self.memory_dir
            .as_deref()
            .or_else(|| self.orchestration.as_ref().and_then(|o| o.memory_dir()))
    }

    /// Check if a tool matches the mcp_filter patterns. A pattern containing
    /// `:` scopes the glob to a namespace — see
    /// [`crate::mcp::AuraTool::is_match`] — and [`GlobPattern::new`] documents
    /// the syntax. No filter (`None`) passes everything; an empty filter
    /// (`mcp_filter = []`) is the explicit no-tools assignment and matches
    /// nothing.
    ///
    /// Checks the extension field (`self.mcp_filter`, set by orchestrator)
    /// first, then falls back to `self.agent.mcp_filter`.
    pub fn tool_matches_filter(&self, tool: &crate::mcp::AuraTool) -> bool {
        let effective = self.mcp_filter.as_ref().or(self.agent.mcp_filter.as_ref());
        match effective {
            None => true,
            Some(patterns) => patterns.iter().any(|p| tool.is_match(p)),
        }
    }

    /// Check if a client-side tool name matches the configured filter.
    ///
    /// Returns true if:
    /// - No filter is set (None) - all client tools pass
    /// - Filter is empty - all client tools pass
    /// - Tool name matches at least one pattern
    ///
    /// Reads `[agent].client_tool_filter` from the TOML config. Client-side
    /// tools are only supported in single-agent mode.
    ///
    /// Client tools are named by the CLI, not discovered from an MCP server,
    /// so there is no namespace to scope against and a `<ns>:<name>` pattern
    /// never matches here.
    pub fn client_tool_matches_filter(&self, tool_name: &str) -> bool {
        match self.agent.client_tool_filter.as_ref() {
            None => true,
            Some(patterns) if patterns.is_empty() => true,
            Some(patterns) => patterns.iter().any(|p| p.matches(None, tool_name)),
        }
    }

    /// Keeps the client tools that pass `[agent].client_tool_filter`.
    pub fn filter_client_tools(
        &self,
        tools: Vec<crate::builder::ClientTool>,
    ) -> Vec<crate::builder::ClientTool> {
        tools
            .into_iter()
            .filter(|t| self.client_tool_matches_filter(&t.name))
            .collect()
    }

    /// Get the effective system prompt for agent building.
    ///
    /// Returns `preamble_override` if set, otherwise `agent.system_prompt`.
    /// This allows callers (like Orchestrator) to customize the preamble
    /// without the builder knowing about orchestration.
    pub fn effective_preamble(&self) -> &str {
        self.preamble_override
            .as_deref()
            .unwrap_or(&self.agent.system_prompt)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    mod tool_stack {
        use super::*;
        use crate::tool_middleware::{
            CallFailure, MiddlewareTool, Next, ToolMiddleware, ToolReply, ToolRequest,
        };
        use crate::tool_wrapper::TransformOutputResult;
        use async_trait::async_trait;
        use rig::tool::{Tool as _, ToolError};
        use serde_json::Value;

        /// Appends its tag to the output, so the result shows which ran and
        /// in what order on the way up.
        struct TagWrapper(&'static str);

        #[async_trait]
        impl ToolWrapper for TagWrapper {
            async fn transform_output(
                &self,
                output: String,
                _is_error: bool,
                _ctx: &ToolCallContext,
                _extracted: Option<&Value>,
            ) -> TransformOutputResult {
                TransformOutputResult::new(format!("{output}<{}", self.0))
            }
        }

        struct TagLayer(&'static str);

        #[async_trait]
        impl ToolMiddleware for TagLayer {
            async fn call(
                &self,
                req: ToolRequest,
                next: Next<'_>,
            ) -> Result<ToolReply, CallFailure> {
                match next.run(req).await? {
                    ToolReply::Tool { output, is_error } => Ok(ToolReply::Tool {
                        output: format!("{output}<{}", self.0),
                        is_error,
                    }),
                    other => Ok(other),
                }
            }
        }

        #[derive(Clone)]
        struct Raw;

        impl rig::tool::Tool for Raw {
            const NAME: &'static str = "raw";
            type Error = ToolError;
            type Args = Value;
            type Output = String;

            async fn definition(&self, _prompt: String) -> rig::completion::ToolDefinition {
                rig::completion::ToolDefinition {
                    name: Self::NAME.to_string(),
                    description: String::new(),
                    parameters: serde_json::json!({ "type": "object" }),
                }
            }

            async fn call(&self, _args: Value) -> Result<String, ToolError> {
                Ok("raw".to_string())
            }
        }

        async fn run(build_context: &AgentBuildContext) -> String {
            let stack = build_context.tool_middleware_stack().expect("a stack");
            MiddlewareTool::new(Raw, stack)
                .call(serde_json::json!({}))
                .await
                .unwrap()
        }

        #[tokio::test]
        async fn a_placed_layer_runs_outside_the_caller_wrapper() {
            let mut build_context = AgentBuildContext {
                tool_wrapper: Some(Arc::new(TagWrapper("w"))),
                ..Default::default()
            };
            build_context.add_outer_tool_layer(Arc::new(TagLayer("a")));
            build_context.add_outer_tool_layer(Arc::new(TagLayer("b")));
            assert_eq!(run(&build_context).await, "raw<w<a<b");
        }

        #[tokio::test]
        async fn a_supplied_stack_keeps_the_caller_wrapper() {
            let build_context = AgentBuildContext {
                tool_wrapper: Some(Arc::new(TagWrapper("w"))),
                tool_middleware: Some(MiddlewareStack::new(vec![Arc::new(TagLayer("a"))])),
                ..Default::default()
            };
            assert_eq!(run(&build_context).await, "raw<w<a");
        }

        #[tokio::test]
        async fn either_alone_is_the_stack() {
            let wrapper_only = AgentBuildContext {
                tool_wrapper: Some(Arc::new(TagWrapper("w"))),
                ..Default::default()
            };
            assert_eq!(run(&wrapper_only).await, "raw<w");
            let mut layers_only = AgentBuildContext::default();
            layers_only.add_outer_tool_layer(Arc::new(TagLayer("a")));
            assert_eq!(run(&layers_only).await, "raw<a");
            assert!(
                AgentBuildContext::default()
                    .tool_middleware_stack()
                    .is_none()
            );
        }
    }

    fn aura_tool(namespace: &str, tool_name: &str) -> crate::mcp::AuraTool {
        let tool = rmcp::model::Tool::new(
            tool_name.to_owned(),
            "test tool".to_owned(),
            std::sync::Arc::new(serde_json::Map::new()),
        );
        crate::mcp::AuraTool::new(tool, namespace)
    }

    #[test]
    fn test_tool_matches_filter_none() {
        let build_context = AgentBuildContext::default();
        assert!(build_context.tool_matches_filter(&aura_tool("mezmo", "any_tool")));
    }

    #[test]
    fn test_tool_matches_filter_empty_denies_all() {
        let build_context = AgentBuildContext {
            mcp_filter: Some(vec![]),
            ..Default::default()
        };
        assert!(!build_context.tool_matches_filter(&aura_tool("mezmo", "any_tool")));
    }

    #[test]
    fn test_tool_matches_filter_patterns() {
        let build_context = AgentBuildContext {
            mcp_filter: Some(vec!["mezmo_*".into(), "QueryKnowledgeBases".into()]),
            ..Default::default()
        };

        assert!(build_context.tool_matches_filter(&aura_tool("mezmo", "mezmo_logs")));
        assert!(build_context.tool_matches_filter(&aura_tool("mezmo", "mezmo_pipelines")));
        assert!(build_context.tool_matches_filter(&aura_tool("kb", "QueryKnowledgeBases")));
        assert!(!build_context.tool_matches_filter(&aura_tool("mezmo", "other_tool")));
    }

    #[test]
    fn test_tool_matches_filter_namespace_scoped_pattern() {
        let build_context = AgentBuildContext {
            mcp_filter: Some(vec!["k8s:*".into()]),
            ..Default::default()
        };

        assert!(build_context.tool_matches_filter(&aura_tool("k8s", "get_pods")));
        assert!(!build_context.tool_matches_filter(&aura_tool("mezmo", "get_pods")));
    }

    #[test]
    fn test_client_tool_matches_filter_none() {
        let build_context = AgentBuildContext::default();
        assert!(build_context.client_tool_matches_filter("Read"));
    }

    #[test]
    fn test_client_tool_matches_filter_empty() {
        let build_context = AgentBuildContext {
            agent: AgentSettings {
                client_tool_filter: Some(vec![]),
                ..AgentSettings::default()
            },
            ..Default::default()
        };
        assert!(build_context.client_tool_matches_filter("Read"));
    }

    #[test]
    fn test_client_tool_matches_filter_patterns() {
        let build_context = AgentBuildContext {
            agent: AgentSettings {
                client_tool_filter: Some(vec!["Read".into(), "Find*".into()]),
                ..AgentSettings::default()
            },
            ..Default::default()
        };
        assert!(build_context.client_tool_matches_filter("Read"));
        assert!(build_context.client_tool_matches_filter("FindFiles"));
        assert!(!build_context.client_tool_matches_filter("Shell"));
    }

    #[test]
    fn filter_client_tools_keeps_only_matching_tools() {
        let build_context = AgentBuildContext {
            agent: AgentSettings {
                client_tool_filter: Some(vec!["Read".into()]),
                ..AgentSettings::default()
            },
            ..Default::default()
        };
        let tool = |name: &str| crate::builder::ClientTool {
            name: name.to_string(),
            description: String::new(),
            parameters: serde_json::json!({}),
        };

        let kept = build_context.filter_client_tools(vec![tool("Read"), tool("Shell")]);

        let names: Vec<_> = kept.iter().map(|t| t.name.as_str()).collect();
        assert_eq!(names, ["Read"]);
    }
}
