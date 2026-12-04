//! # Rig Agent Builder
//!
//! A library for constructing Rig.rs agents from configuration structs.
//! This crate is independent of TOML parsing and can be used directly
//! in web services or other applications that need to build agents
//! programmatically.

// Counts the cargo-hakari workspace hack as used (cargo::unused_dependencies).
use workspace_hack as _;

pub mod approver_headers;
pub mod bedrock_embedding;
pub mod builder;
pub mod config;
pub mod conversation;
pub mod env_flags;
pub mod error;
pub mod fallback_tool_parser;
pub mod fallback_tool_stream;
pub mod forwarded_headers;
pub mod governance;
pub mod hitl;
pub mod hooks;
pub mod inactivity;
pub mod instance_id;
pub mod journal;
pub mod logging;
pub mod mcp;
mod metered_tool;
pub mod metrics;
#[cfg(feature = "otel")]
pub mod openinference_exporter;
pub mod orchestration;
pub mod passthrough_tool;
pub mod prompts;
mod provider_agent; // Private - internal implementation detail
pub mod rag_tools;
pub mod request_cancellation;
pub mod rig_builder;
pub mod run_context;
pub mod runtime;
mod schema_sanitize; // Private - MCP schema sanitization for OpenAI compatibility
pub mod scratchpad;
pub mod session_store;
pub mod skill_rehydration;
pub mod skill_tool;
pub mod stream_events;
pub mod streaming;
pub mod streaming_request_hook;
pub(crate) mod string_utils;
#[cfg(all(feature = "otel", any(test, feature = "test-support")))]
pub mod test_span_capture;
pub mod tool_call_observer;
pub mod tool_error_detection;
pub mod tool_middleware;
pub mod tool_wrapper;
pub mod tools;
pub mod turn_nudge;
pub mod vector_dynamic;
pub mod vector_store;
pub mod webhook_utils;

pub use builder::{
    Agent, AgentBuilder, BeginRunError, FilesystemTools, PreparedAgent, RunToolFactory,
    build_streaming_agent, build_streaming_agent_with_tools, no_run_tools,
};
pub use config::{AgentBuildContext, RunId, SessionId, ToolContextFactory};
pub use conversation::{Conversation, LANES_PER_CONVERSATION, Lane, LaneNumber, RunSession};
// Pure config types are owned by `aura-config` and re-exported here for
// ergonomic consumption (`aura::LlmConfig`, etc.).
pub use aura_config::{
    AgentConfig, AgentSettings, CatalogHmacConfig, CatalogWebhookConfig, EmbeddingConfig,
    GovernanceConfig, LlmConfig, McpConfig, McpServerConfig, ReasoningEffort, SkillConfig,
    TodoToolsConfig, ToolsConfig, VectorStoreConfig, VectorStoreType, lenient_int,
};
pub use error::{BuilderError, BuilderResult};
pub use forwarded_headers::ForwardedHeaders;
pub use orchestration::tools::{
    CreatePlanTool, RequestClarificationTool, RespondDirectlyTool, RoutingDecision, RoutingToolSet,
};
pub use orchestration::{
    ArtifactsConfig, EventContext, OrchestrationConfig, OrchestrationStreamEvent, Orchestrator,
    OrchestratorFactory, Plan, PlanningResponse, RoutingMode, Task, TaskIdentity, TaskJson,
    TaskState, TaskStatus, TimeoutsConfig, agent_info, agent_info_with_tools, summarize_tools,
    worker_overview,
};
pub use passthrough_tool::{PASSTHROUGH_MARKER, PassthroughTool};
pub use provider_agent::{
    FinalResponseInfo, StreamError, StreamItem, StreamedAssistantContent, StreamedUserContent,
    ToolCall, ToolResult, ToolResultKind,
};
pub use rig::completion::{Message, ToolDefinition as RigToolDefinition};
pub use rig::message::{AssistantContent, ToolCall as RigToolCall, ToolResultContent, UserContent};
pub use rig::one_or_many::OneOrMany;
pub use rig::tool::{Tool as RigTool, ToolDyn};
pub use rig_builder::{RigBuilder, resolve_mcp_headers_in};
pub use run_context::{BoundRun, RunContext, RunInProgress, RunLease};
pub use runtime::{
    AgentRuntime, AgentState, BlockReason, RigBuilderPreparer, RunTarget, RuntimeStores,
    StartError, StartRun,
};
pub use scratchpad::{ScratchpadConfig, ScratchpadToolEntry};
pub use streaming::StreamingAgent;

// Legacy aliases (deprecated)
#[deprecated(since = "1.2.0", note = "use StreamedAssistantContent instead")]
pub type AuraStreamedAssistantContent = provider_agent::StreamedAssistantContent;
#[deprecated(since = "1.2.0", note = "use StreamedUserContent instead")]
pub type AuraStreamedUserContent = provider_agent::StreamedUserContent;
#[deprecated(since = "1.2.0", note = "use ToolCall instead")]
pub type AuraToolCall = provider_agent::ToolCall;
#[deprecated(since = "1.2.0", note = "use ToolResult instead")]
pub type AuraToolResult = provider_agent::ToolResult;

pub use aura_events::{TokenUsage, ToolCallId, ToolName};
pub use mcp::{InFlightRequests, McpManager, ProgressEnabledHandler};
pub use rag_tools::{AutoIngest, VectorIngestTool};
pub use request_cancellation::{RequestCancelToken, RequestId};
pub use rmcp::model::{NumberOrString, ProgressToken};
pub use skill_tool::{LoadSkillTool, ReadSkillFileTool, SkillToolset, render_skill_catalog};
pub use stream_events::{
    AuraStreamEvent, CorrelationContext, CorrelationContextExt, EmittingAgent, WorkerPhase,
    format_named_sse,
};
pub use streaming_request_hook::{
    BilledUsage, CacheSplit, ResponseContent, StreamingRequestHook, UsageState,
};
pub use tool_call_observer::{ToolCallObserver, ToolEvent};
pub use tool_middleware::{
    CallFailure, MiddlewareStack, MiddlewareTool, Next, ToolMiddleware, ToolReply, ToolRequest,
    WrapperLayer,
};
pub use tool_wrapper::{
    ComposedWrapper, ToolCallContext, ToolWrapper, TransformArgsResult, TransformOutputResult,
    WrappedTool,
};
pub use tools::{FilesystemTool, ListDirTool, ReadFileTool, WriteFileTool};
pub use vector_dynamic::DynamicVectorSearchTool;

// Fallback tool parser and stream wrapper for Ollama
pub use fallback_tool_parser::{ParsedToolCall, parse_fallback_tool_calls};
pub use fallback_tool_stream::FallbackToolExecutor;
