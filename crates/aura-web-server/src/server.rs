//! Web-server entry point, shared by every binary that can launch the server.

use crate::a2a::{
    AuraAgentExecutor, AuraRequestHandler, BusBridgedExecutor, SharedTaskStore, agent_card_router,
    legacy_jsonrpc_router,
};
use crate::handlers;
use crate::metrics;
use crate::refused_starts::{self, StartAdmission};
use crate::session_store::{SessionStore, build_session_store};
use crate::streaming::ToolResultMode;
use crate::types::{ActiveRequestTracker, AppState};
use aura::instance_id::instance_id as compute_instance_id;
use aura::runtime::StartRefusalReason;
use aura_config::load_config;
use aura_runtime_proto::aura::runtime::v1::RUNTIME_SERVICE_SERVICE_NAME;
use aura_runtime_service::{AuraRuntimeService, ServiceState};
use axum::extract::{Request, State};
use axum::middleware::Next;
use axum::response::Response;
use axum::{
    Router, middleware,
    routing::{get, post},
};
use clap::{CommandFactory, FromArgMatches, Parser};
use std::ffi::OsString;
use std::sync::Arc;
use std::time::Duration;
use tokio::time::timeout;
use tokio_util::sync::CancellationToken;
use tower_http::trace::TraceLayer;
use tracing::{error, info, warn};

/// Command-line and environment configuration for the web server.
#[derive(Parser, Debug)]
#[command(author, version, about = "AURA OpenAI-compatible web server", long_about = None)]
pub struct ServerArgs {
    /// Path to the configuration file
    #[arg(short, long, env = "CONFIG_PATH", default_value = "config.toml")]
    pub config: String,

    /// Host to bind to
    #[arg(long, env = "HOST", default_value = "127.0.0.1")]
    pub host: String,

    /// Port to bind to
    #[arg(short, long, env = "PORT", default_value = "8080")]
    pub port: u16,

    /// Verbose output (enables INFO level logging)
    #[arg(short, long)]
    pub verbose: bool,

    /// Debug output (enables DEBUG level logging for all rig crates)
    #[arg(short, long)]
    pub debug: bool,

    /// Tool result streaming mode (default: none)
    /// - none: Spec-compliant, no streaming (results in LLM summary only)
    /// - open-web-ui: Stream via tool_calls for OpenWebUI "View Results" UI
    /// - aura: Stream via aura.tool_complete SSE events (requires aura_custom_events)
    #[arg(long, env = "TOOL_RESULT_MODE", default_value = "none")]
    pub tool_result_mode: ToolResultMode,

    /// Maximum length for tool results in streaming (0 = no truncation)
    /// Results exceeding this will be truncated with "... [truncated]" suffix
    #[arg(long, env = "TOOL_RESULT_MAX_LENGTH", default_value = "1000")]
    pub tool_result_max_length: usize,

    /// Streaming buffer size - number of chunks to buffer before backpressure
    /// Higher values use more memory but reduce latency, lower values are safer for many connections
    #[arg(long, env = "STREAMING_BUFFER_SIZE", default_value = "400")]
    pub streaming_buffer_size: usize,

    /// Enable Aura custom SSE events (aura.tool_requested, aura.tool_start, aura.tool_complete, etc.)
    /// These are emitted alongside OpenAI-compatible chunks for enhanced client UX.
    /// Accepts the canonical boolean vocabulary (1/0, true/false, yes/no, on/off, t/f, y/n).
    #[arg(
        long,
        env = "AURA_CUSTOM_EVENTS",
        default_value = "false",
        action = clap::ArgAction::Set,
        value_parser = clap::builder::BoolishValueParser::new(),
    )]
    pub aura_custom_events: bool,

    /// Enable reasoning event emission (aura.reasoning).
    /// Only effective when aura_custom_events is also enabled.
    /// Accepts the canonical boolean vocabulary (1/0, true/false, yes/no, on/off, t/f, y/n).
    #[arg(
        long,
        env = "AURA_EMIT_REASONING",
        default_value = "false",
        action = clap::ArgAction::Set,
        value_parser = clap::builder::BoolishValueParser::new(),
    )]
    pub aura_emit_reasoning: bool,

    /// Serve chat completions from the agent runtime. When off, each request
    /// builds and runs its own agent.
    /// Accepts the canonical boolean vocabulary (1/0, true/false, yes/no, on/off, t/f, y/n).
    #[arg(
        long,
        env = aura_events::env_flags::RUNTIME_CHAT_COMPLETIONS_VAR,
        default_value = "false",
        action = clap::ArgAction::Set,
        value_parser = clap::builder::BoolishValueParser::new(),
    )]
    pub runtime_chat_completions: bool,

    /// Serve the runtime routes under `/aura/sessions` and `/aura/runs`:
    /// list and read sessions and runs, stream their events, start a run,
    /// and cancel a run. When off, those routes are not mounted.
    /// Accepts the canonical boolean vocabulary (1/0, true/false, yes/no, on/off, t/f, y/n).
    #[arg(
        long,
        env = "AURA_RUNTIME_API",
        default_value = "false",
        action = clap::ArgAction::Set,
        value_parser = clap::builder::BoolishValueParser::new(),
    )]
    pub runtime_api: bool,

    /// Serve the runtime contract the SDK calls (`aura.runtime.v1.RuntimeService`)
    /// over Connect, gRPC and gRPC-Web on the server's port. When off, it is
    /// not mounted.
    /// Accepts the canonical boolean vocabulary (1/0, true/false, yes/no, on/off, t/f, y/n).
    #[arg(
        long,
        env = "AURA_RUNTIME_SERVICE",
        default_value = "false",
        action = clap::ArgAction::Set,
        value_parser = clap::builder::BoolishValueParser::new(),
    )]
    pub runtime_service: bool,

    /// Dev-only: surface the raw upstream provider error to clients on failure.
    /// Leave OFF for public-facing deployments — provider error bodies can echo
    /// request content. When off, clients get a generic message; the raw error
    /// is always available in server logs/OTel regardless.
    /// Accepts the canonical boolean vocabulary (1/0, true/false, yes/no, on/off, t/f, y/n).
    #[arg(
        long,
        env = "AURA_DEBUG_PROVIDER_ERRORS",
        default_value = "false",
        action = clap::ArgAction::Set,
        value_parser = clap::builder::BoolishValueParser::new(),
    )]
    pub debug_provider_errors: bool,

    /// SSE streaming request timeout in seconds.
    /// This is the maximum time a streaming request can run before being cancelled.
    /// Set higher for long-running tool operations (e.g., log analysis).
    /// Set to 0 to disable the bound (not recommended for production). No other
    /// flag caps total run length.
    #[arg(long, env = "STREAMING_TIMEOUT_SECS", default_value = "900")]
    pub streaming_timeout_secs: u64,

    /// First chunk timeout in seconds.
    /// Maximum time to wait for the first chunk from the LLM provider before
    /// treating the connection as hung. Protects against non-streaming error
    /// responses that leave the connection open. Set to 0 to disable.
    /// Default: 90 seconds. Allows for slower providers (Gemini, local
    /// models) and extended-thinking warm-up time.
    #[arg(long, env = "FIRST_CHUNK_TIMEOUT_SECS", default_value = "90")]
    pub first_chunk_timeout_secs: u64,

    /// Inactivity timeout in seconds (streaming requests only).
    /// Maximum silence between stream items after the first chunk before the
    /// stream is failed. Single-agent tool execution is exempt; orchestrated
    /// worker tools are bounded by the TOML stream_inactivity_timeout_secs instead,
    /// so size this window above it for orchestrated configs. Set to 0 to
    /// disable.
    /// Note: some providers emit nothing during long mid-stream reasoning
    /// phases; the window must exceed the longest such gap, not just startup
    /// latency.
    #[arg(long, env = "STREAM_INACTIVITY_TIMEOUT_SECS", default_value = "0")]
    pub stream_inactivity_timeout_secs: u64,

    /// Serve `/metrics` on this address instead of the API port, for
    /// deployments where the API port is public, with a `/health` beside it
    /// that answers 503 through a drain as the API port's does. Example:
    /// `0.0.0.0:9464`. When unset, `/metrics` is served on the API port.
    #[arg(long, env = "AURA_METRICS_LISTEN")]
    pub metrics_listen: Option<std::net::SocketAddr>,

    /// Push metrics over OTLP as well, when an OTLP endpoint is configured
    /// (`OTEL_EXPORTER_OTLP_ENDPOINT` or `OTEL_EXPORTER_OTLP_METRICS_ENDPOINT`,
    /// as the OTLP spec resolves them). Set false when that endpoint takes
    /// traces only (Phoenix, for one), which otherwise fails an export every
    /// interval. `/metrics` is served either way.
    /// Accepts the canonical boolean vocabulary (1/0, true/false, yes/no, on/off, t/f, y/n).
    #[arg(
        long,
        env = "AURA_METRICS_OTLP",
        default_value = "true",
        action = clap::ArgAction::Set,
        value_parser = clap::builder::BoolishValueParser::new(),
    )]
    pub metrics_otlp: bool,

    /// Graceful shutdown timeout in seconds.
    /// On SIGTERM/SIGINT, new requests are rejected immediately (503), but in-flight
    /// streaming requests are given this long to finish naturally before being terminated.
    /// Default: 30 seconds
    #[arg(long, env = "SHUTDOWN_TIMEOUT_SECS", default_value = "30")]
    pub shutdown_timeout_secs: u64,

    /// Default agent name or alias, used when `model` is omitted from the request.
    /// Not required when only one configuration is loaded via CONFIG_PATH.
    #[arg(long, env = "DEFAULT_AGENT")]
    pub default_agent: Option<String>,

    /// Canonical, externally-reachable base URL of this server (e.g.
    /// `https://aura.example.com`). It is published in the A2A agent card's
    /// interface endpoints — A2A clients require absolute URLs and pass them
    /// straight to their HTTP layer. When unset, this is derived from
    /// --host/--port (0.0.0.0 / :: mapped to 127.0.0.1), which is fine for local
    /// use but should be set explicitly behind a proxy or in K8s. Integration
    /// tests reuse this same value to know where to reach the server.
    #[arg(long, env = "AURA_SERVER_URL")]
    pub server_url: Option<String>,

    /// Enable the A2A (Agent-to-Agent) server interface.
    /// Exposes JSON-RPC at /a2a/v1/rpc, REST at /a2a/v1/, and agent card at
    /// /.well-known/agent-card.json. Disabled by default.
    #[arg(long, env = "AURA_ENABLE_A2A", action = clap::ArgAction::SetTrue)]
    pub enable_a2a: bool,

    /// The URLs `POST /aura/runs` may name in `x-aura-webhook` for AURA to
    /// post a run's events to, as `scheme://host[:port]` patterns separated
    /// by commas: `http` or `https`, a host glob whose `*` and `?` stay
    /// within one DNS label, and the scheme's port when none is given.
    /// Example: `https://*.hooks.example.com,http://127.0.0.1:9000`. When
    /// unset, a start naming a webhook is refused.
    #[arg(
        long,
        env = "AURA_WEBHOOK_ALLOWLIST",
        value_delimiter = ',',
        value_parser = crate::webhooks::allowlist_pattern,
    )]
    pub webhook_allowlist: Vec<aura_config::UrlOriginPattern>,

    /// Enable the Slack ingress: the server connects to Slack over Socket
    /// Mode and answers @mentions and direct messages in a thread. Needs
    /// --slack-bot-token and --slack-app-token. Disabled by default.
    #[arg(long, env = "AURA_ENABLE_SLACK", action = clap::ArgAction::SetTrue)]
    pub enable_slack: bool,

    /// Slack bot user OAuth token (`xoxb-...`) the ingress reads threads
    /// and posts replies with.
    #[arg(long, env = "AURA_SLACK_BOT_TOKEN", hide_env_values = true, value_parser = parse_bot_token)]
    pub slack_bot_token: Option<crate::slack::BotToken>,

    /// Slack app-level token (`xapp-...`, scope `connections:write`) the
    /// ingress opens its Socket Mode connection with.
    #[arg(long, env = "AURA_SLACK_APP_TOKEN", hide_env_values = true, value_parser = parse_app_token)]
    pub slack_app_token: Option<crate::slack::AppToken>,

    /// Agent name or alias the Slack ingress runs. Falls back to
    /// --default-agent, or to the only loaded configuration.
    #[arg(long, env = "AURA_SLACK_AGENT")]
    pub slack_agent: Option<String>,

    /// Maximum Slack messages the ingress answers concurrently; further
    /// messages wait for a slot.
    #[arg(long, env = "AURA_SLACK_CONCURRENCY", default_value = "4", value_parser = parse_concurrency)]
    pub slack_concurrency: usize,
}

fn parse_bot_token(raw: &str) -> Result<crate::slack::BotToken, String> {
    crate::slack::BotToken::new(raw.to_owned()).map_err(|e| e.to_string())
}

fn parse_app_token(raw: &str) -> Result<crate::slack::AppToken, String> {
    crate::slack::AppToken::new(raw.to_owned()).map_err(|e| e.to_string())
}

fn parse_concurrency(raw: &str) -> Result<usize, String> {
    match raw.parse::<usize>() {
        Ok(0) => Err("must be at least 1".to_owned()),
        Ok(n) => Ok(n),
        Err(e) => Err(e.to_string()),
    }
}

/// Parse `argv` (leading program path ignored), titling `--help`/`--version`
/// with `name` and usage lines with `bin_name`. Exits like [`Parser::parse`].
pub fn parse_args<I, T>(argv: I, name: &'static str, bin_name: &'static str) -> ServerArgs
where
    I: IntoIterator<Item = T>,
    T: Into<OsString> + Clone,
{
    let matches = ServerArgs::command()
        .name(name)
        .bin_name(bin_name)
        .get_matches_from(argv);
    ServerArgs::from_arg_matches(&matches).unwrap_or_else(|e| e.exit())
}

/// Resolve the externally-advertised base URL for the A2A agent card.
///
/// A2A clients reject relative interface URLs, so the card must carry an absolute
/// origin. Prefer an explicit `--server-url`; otherwise derive one from the bind
/// host/port, mapping wildcard binds to a loopback address since `0.0.0.0` is not
/// a routable destination.
fn advertised_base_url(server_url: Option<&str>, host: &str, port: u16) -> String {
    if let Some(url) = server_url {
        return url.trim_end_matches('/').to_string();
    }
    let host = match host {
        "0.0.0.0" | "::" | "[::]" => "127.0.0.1",
        other => other,
    };
    format!("http://{host}:{port}")
}

/// The server's own routes, before any layer. The runtime's routes
/// (`runtime_api::routes`) are among them only when `runtime_api` is on, and
/// the runtime service's calls only when one is given, so with either off a
/// request for one of its paths is a 404. They are added here and not after
/// the layers, so every layer the caller adds covers them too.
fn routes(runtime_api: bool, runtime_service: Option<AuraRuntimeService>) -> Router<Arc<AppState>> {
    let routes = Router::new()
        .route("/health", get(handlers::health))
        .route("/aura/info", get(handlers::info))
        .route("/v1/models", get(handlers::list_models))
        .route("/v1/chat/completions", post(handlers::chat_completions))
        .route(
            "/v1/approvals/{decision_id}",
            post(handlers::resolve_approval),
        );
    let routes = if runtime_api {
        routes.merge(crate::runtime_api::routes())
    } else {
        routes
    };
    match runtime_service {
        // The Connect router finds a call by the request's whole path, so the
        // service is routed with the path kept, not nested under a prefix.
        Some(service) => routes.route_service(
            &format!("/{RUNTIME_SERVICE_SERVICE_NAME}/{{*method}}"),
            service.router().into_axum_service(),
        ),
        None => routes,
    }
}

/// The server's own routes over the given state, with the layers every one
/// of them goes through: the HMAC key approvals are checked with, the
/// request's trace, the shutdown guard, and, outermost, the report of each
/// start a start endpoint refuses (see
/// [`report_refused_starts`](refused_starts::report_refused_starts)), so
/// the guard's refusals are reported too. The A2A and scrape routes are
/// merged after, outside these layers.
pub(crate) fn api_router(
    state: &Arc<AppState>,
    runtime_api: bool,
    runtime_service: Option<AuraRuntimeService>,
) -> Router {
    let start_endpoints = refused_starts::StartEndpoints::new(
        Arc::clone(&state.runtime),
        runtime_api,
        state.runtime_chat_completions,
        runtime_service.is_some(),
    );
    routes(runtime_api, runtime_service)
        .layer(axum::extract::Extension(handlers::IngressHmac(
            state.hitl_webhook_hmac.clone(),
        )))
        .layer(TraceLayer::new_for_http())
        .layer(middleware::from_fn_with_state(
            Arc::clone(state),
            shutdown_guard,
        ))
        .layer(middleware::from_fn_with_state(
            start_endpoints,
            refused_starts::report_refused_starts,
        ))
        .with_state(Arc::clone(state))
}

/// The runtime service over what the given state holds, read as the runtime
/// API's routes read it, with the server's shutdown gate as the signal its
/// streams end on.
pub(crate) fn runtime_service(state: &Arc<AppState>) -> AuraRuntimeService {
    AuraRuntimeService::new(ServiceState {
        runtime: Arc::clone(&state.runtime),
        pending_approvals: state.pending_approvals.clone(),
        agent_configs: Arc::clone(&state.configs),
        default_agent: state.default_agent.clone(),
        streaming_timeout: handlers::optional_secs(state.streaming_timeout_secs),
        shutting_down: state.shutdown_token.clone(),
        debug_provider_errors: state.debug_provider_errors,
        run_webhooks: Arc::new(crate::runtime_api::ServerRunWebhooks(Arc::clone(state))),
    })
}

/// Middleware that rejects new requests with 503 when shutdown_token is
/// cancelled. A start it refuses is refused as `shutting_down`.
pub(crate) async fn shutdown_guard(
    State(state): State<Arc<AppState>>,
    request: Request,
    next: Next,
) -> Response {
    if state.shutdown_token.is_cancelled() {
        return StartAdmission::refused(StartRefusalReason::ShuttingDown)
            .on(handlers::shutting_down_response());
    }
    next.run(request).await
}

/// Startup warnings relating the per-request budgets (CLI/env) to an agent's
/// orchestration timeouts (TOML). `aura-config` validation sees only the TOML
/// layer, so cross-layer checks live here.
fn warn_timeout_relationships(agent_id: &str, config: &aura_config::Config, args: &ServerArgs) {
    let Some(orch) = config.orchestration.as_ref().filter(|o| o.enabled) else {
        return;
    };
    let per_call = orch.timeouts.per_call_timeout_secs;
    let toml_inactivity = orch.timeouts.stream_inactivity_timeout_secs;
    let streaming = args.streaming_timeout_secs;
    let server_inactivity = args.stream_inactivity_timeout_secs;

    if let Some(msg) = per_call_vs_streaming_warning(per_call, streaming) {
        tracing::warn!("agent '{agent_id}': {msg}");
    }
    if let Some(msg) = server_window_shadows_tools_warning(server_inactivity, toml_inactivity) {
        tracing::warn!("agent '{agent_id}': {msg}");
    }
    if let Some(msg) = server_inactivity_vs_orchestration_warning(server_inactivity) {
        tracing::warn!("agent '{agent_id}': {msg}");
    }
    if let Some(hitl) = config.hitl.as_ref() {
        let route_timeout = match &hitl.route {
            aura_config::DecisionRouteConfig::Webhook { timeout_secs, .. } => *timeout_secs,
            aura_config::DecisionRouteConfig::Conversational { timeout_secs, .. } => *timeout_secs,
        };
        if let Some(msg) = hitl_route_vs_server_window_warning(route_timeout, server_inactivity) {
            tracing::warn!("agent '{agent_id}': {msg}");
        }
    }
}

/// Warn when a single worker task cannot finish inside the request budget.
fn per_call_vs_streaming_warning(per_call: u64, streaming: u64) -> Option<String> {
    if streaming > 0 && per_call >= streaming {
        return Some(format!(
            "per_call_timeout_secs ({per_call}s) >= streaming timeout ({streaming}s); a single worker task cannot finish inside the request budget"
        ));
    }
    None
}

/// Warn when the server inactivity window fires before (or instead of) the
/// TOML window that exempts orchestrated worker tools.
fn server_window_shadows_tools_warning(
    server_inactivity: u64,
    toml_inactivity: u64,
) -> Option<String> {
    if server_inactivity > 0 && (toml_inactivity == 0 || server_inactivity <= toml_inactivity) {
        return Some(format!(
            "the server inactivity window ({server_inactivity}s) does not exempt orchestrated worker tools; set [orchestration.timeouts].stream_inactivity_timeout_secs below it (currently {toml_inactivity}s) so the inner window, which does exempt tools, fires first"
        ));
    }
    None
}

/// Warn when the server-level inactivity timeout is set for an orchestration agent.
///
/// The server-layer deadline re-arms on tool and progress events but cannot
/// suspend during tool execution — only stream items carry the suspend signal.
/// A long MCP tool call will trip the server deadline even when the TOML
/// deadline is correctly suspended.
fn server_inactivity_vs_orchestration_warning(server_inactivity: u64) -> Option<String> {
    if server_inactivity > 0 {
        return Some(format!(
            "STREAM_INACTIVITY_TIMEOUT_SECS ({server_inactivity}s) is set for an orchestrated agent; \
             the server-level inactivity deadline does not suspend during MCP tool calls — a long \
             tool call can trip it. Use [orchestration.timeouts].stream_inactivity_timeout_secs instead, \
             which suspends correctly. Set STREAM_INACTIVITY_TIMEOUT_SECS=0 for orchestration deployments."
        ));
    }
    None
}

/// Warn when a parked HITL approval can outlive the server inactivity window.
fn hitl_route_vs_server_window_warning(
    route_timeout: u64,
    server_inactivity: u64,
) -> Option<String> {
    if server_inactivity > 0 && route_timeout >= server_inactivity {
        return Some(format!(
            "hitl route timeout ({route_timeout}s) >= server inactivity window ({server_inactivity}s); approvals parked during orchestrated runs may be killed as stalls"
        ));
    }
    None
}

/// Serve until SIGINT/SIGTERM, then drain in-flight streams and flush spans.
pub async fn serve(args: ServerArgs) -> std::io::Result<()> {
    let result = run(args).await;
    // Independent exporters with a bound each; a stalled one does not hold
    // the other's flush.
    tokio::join!(aura::metrics::shutdown(), aura::logging::shutdown_tracer());
    result
}

async fn run(args: ServerArgs) -> std::io::Result<()> {
    // Load .env from the working directory before resolving config templates, so
    // {{ env.* }} references work without manual exporting (parity with the
    // Docker quickstart's `env_file: .env`). Shell exports take precedence; an
    // absent .env is not an error.
    dotenvy::dotenv().ok();

    // Initialize logging using shared module
    aura::logging::init_logging(args.debug, args.verbose, "aura_web_server");
    // Before any agent is built: instruments bind to the provider that is
    // global when they are first used, and MCP connection status is
    // recorded as agents come up.
    match aura::metrics::init(args.metrics_otlp) {
        Ok(()) => {}
        Err(aura::metrics::MetricsError::Disabled) => {
            warn!("built without the `otel` feature: /metrics is not served")
        }
        Err(e) => warn!("metrics disabled: {e}"),
    }

    info!("Starting Aura Web Server v{}", env!("CARGO_PKG_VERSION"));
    info!("Loading configuration from: {}", args.config);

    let configs = match load_config(&args.config) {
        Ok(cfgs) => cfgs,
        Err(e) => {
            error!("Failed to load configuration: {}", e);
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                format!("Configuration error: {e}"),
            ));
        }
    };

    for config in &configs {
        let id = config.agent.alias.as_deref().unwrap_or(&config.agent.name);
        let (provider, model) = config.agent.llm.model_info();
        let iid = compute_instance_id(&config.agent);
        info!(
            "Loaded agent '{}' ({}/{}) [instance_id={}]",
            id, provider, model, iid
        );
        warn_timeout_relationships(id, config, &args);
        aura::metrics::declare_config(config);
    }

    // Tool-name collisions are a config fault the request path can only warn
    // about per request, so report them once here where an operator is
    // watching. Pre-filter and non-gating: an agent's `mcp_filter` may well
    // resolve a collision reported below.
    for config in &configs {
        let Some(mcp_config) = &config.mcp else {
            continue;
        };
        let id = config.agent.alias.as_deref().unwrap_or(&config.agent.name);
        match aura::McpManager::initialize_from_config(mcp_config).await {
            Ok(manager) => {
                manager.record_connection_metrics(config.agent_id());
                for line in manager.collision_report() {
                    warn!("agent '{}': {}", id, line);
                }
            }
            Err(e) => warn!("agent '{}': could not check MCP tool names: {}", id, e),
        }
    }

    // Validate DEFAULT_AGENT matches a loaded config
    if let Some(ref default_agent) = args.default_agent {
        let exists = configs
            .iter()
            .any(|c| c.agent.alias.as_deref().unwrap_or(&c.agent.name) == default_agent);
        if !exists {
            error!(
                "DEFAULT_AGENT '{}' does not match any loaded agent name or alias",
                default_agent
            );
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                format!(
                    "DEFAULT_AGENT '{}' does not match any loaded agent name or alias",
                    default_agent
                ),
            ));
        }
        info!("Default agent: '{}'", default_agent);
    }

    let configs_arc = Arc::new(configs);

    // Two-phase shutdown: gate (immediate 503) → grace period → stream drain ([DONE])
    let shutdown_token = CancellationToken::new();
    let stream_shutdown_token = CancellationToken::new();
    let active_requests = Arc::new(ActiveRequestTracker::new());

    let shutdown_timeout = Duration::from_secs(args.shutdown_timeout_secs);

    // Deployment-scoped, env-only configuration (AURA_SESSION_STORE*).
    let session_store_config = aura_config::SessionStoreConfig::from_env().map_err(|e| {
        error!("Invalid session store configuration: {e}");
        std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            format!("session store configuration error: {e}"),
        )
    })?;
    let session_store: Arc<dyn SessionStore> = build_session_store(&session_store_config)
        .await
        .map_err(|e| {
            error!("Failed to build session store: {e}");
            std::io::Error::other(format!("session store error: {e}"))
        })?;
    // Fail fast at startup if the session-state backend is unreachable.
    if let Err(e) = session_store.ping().await {
        error!("Session store unreachable: {e}");
        return Err(std::io::Error::other(format!(
            "session store unreachable: {e}"
        )));
    }
    info!("Session store backend: {}", session_store.backend());
    info!(
        "Chat completions path: {}",
        if args.runtime_chat_completions {
            "runtime (AURA_RUNTIME_CHAT_COMPLETIONS=true)"
        } else {
            "request-bound"
        }
    );
    info!(
        "Runtime API routes: {}",
        if args.runtime_api {
            "on (AURA_RUNTIME_API=true)"
        } else {
            "off"
        }
    );
    if args.webhook_allowlist.is_empty() {
        info!("Webhooks: off (no AURA_WEBHOOK_ALLOWLIST)");
    } else {
        let patterns: Vec<&str> = args
            .webhook_allowlist
            .iter()
            .map(aura_config::UrlOriginPattern::as_str)
            .collect();
        info!("Webhooks: AURA may post to {}", patterns.join(", "));
    }
    info!(
        "Runtime service: {}",
        if args.runtime_service {
            "on (AURA_RUNTIME_SERVICE=true)"
        } else {
            "off"
        }
    );

    // HITL webhook HMAC (AURA_HITL_WEBHOOK_SECRET*): fail startup loud on a
    // misconfiguration instead of silently serving unsigned, unverified
    // traffic. One load serves both legs: egress signing via AppState,
    // ingress verification via the IngressHmac extension.
    let ingress_hmac = aura::hitl::WebhookHmac::load_from_env().map_err(|e| {
        error!("Invalid HITL webhook HMAC configuration: {e}");
        std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            format!("HITL webhook HMAC configuration error: {e}"),
        )
    })?;
    // With a secret configured, a plaintext webhook URL fails at boot rather
    // than on the first approval request. Cleartext response-header capture
    // (a usable, unsigned configuration) warns here too, once per config —
    // not from `WebhookClient` construction, which runs fresh on every
    // request that builds an agent.
    for config in configs_arc.iter() {
        if let Some(hitl) = &config.hitl {
            aura::hitl::validate_webhook_signing_config(hitl, ingress_hmac.as_ref()).map_err(
                |e| {
                    error!("Invalid HITL webhook configuration: {e}");
                    std::io::Error::new(
                        std::io::ErrorKind::InvalidData,
                        format!("HITL webhook configuration error: {e}"),
                    )
                },
            )?;
            aura::hitl::warn_on_cleartext_capture(hitl);
        }
    }

    let slack_api = if args.enable_slack {
        let (Some(bot_token), Some(app_token)) =
            (args.slack_bot_token.clone(), args.slack_app_token.clone())
        else {
            error!("--enable-slack needs both --slack-bot-token and --slack-app-token");
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                "slack ingress enabled without both tokens",
            ));
        };
        Some(crate::slack::SlackApi::new(bot_token, app_token))
    } else {
        None
    };
    if slack_api.is_none() {
        for config in configs_arc.iter().filter(|c| c.agent.enable_slack_tools) {
            warn!(
                agent = config.agent.name,
                "agent opts into slack tools but the slack ingress is off (--enable-slack); none will be attached"
            );
        }
    }

    let pending_approvals =
        aura::hitl::PendingApprovals::with_backend(session_store.approvals(), session_store.bus());
    let runtime = crate::types::build_runtime(
        &configs_arc,
        args.default_agent.clone(),
        &pending_approvals,
        ingress_hmac.clone(),
        &session_store,
    );
    let app_state = Arc::new(AppState {
        runtime,
        configs: configs_arc,
        tool_result_mode: args.tool_result_mode,
        tool_result_max_length: args.tool_result_max_length,
        streaming_buffer_size: args.streaming_buffer_size,
        runtime_chat_completions: args.runtime_chat_completions,
        aura_custom_events: args.aura_custom_events,
        aura_emit_reasoning: args.aura_emit_reasoning,
        debug_provider_errors: args.debug_provider_errors,
        streaming_timeout_secs: args.streaming_timeout_secs,
        first_chunk_timeout_secs: args.first_chunk_timeout_secs,
        stream_inactivity_timeout_secs: args.stream_inactivity_timeout_secs,
        shutdown_token: shutdown_token.clone(),
        stream_shutdown_token: stream_shutdown_token.clone(),
        active_requests: active_requests.clone(),
        default_agent: args.default_agent.clone(),
        additional_tools: Arc::new(Vec::new),
        slack_api: slack_api.clone(),
        pending_approvals,
        hitl_webhook_hmac: ingress_hmac.clone(),
        session_store: session_store.clone(),
        webhook_allowlist: crate::webhooks::WebhookAllowlist::new(args.webhook_allowlist.clone()),
        webhook_delivery: crate::webhooks::WebhookDelivery::default(),
    });

    if let Some(api) = slack_api {
        crate::slack::start(
            app_state.clone(),
            api,
            args.slack_agent.as_deref(),
            args.slack_concurrency,
        )
        .await
        .map_err(|e| {
            error!("Slack ingress failed to start: {e}");
            std::io::Error::other(format!("slack ingress error: {e}"))
        })?;
    }

    info!(
        "Starting server on {}:{} (shutdown_timeout={shutdown_timeout:?})",
        args.host, args.port
    );

    let runtime_service = args.runtime_service.then(|| runtime_service(&app_state));
    let app = api_router(&app_state, args.runtime_api, runtime_service);

    // Build the A2A router only when explicitly enabled.
    // A2A server:
    // JSON-RPC at /a2a/v1/rpc
    // REST at /a2a/v1/message:send, /a2a/v1/tasks/
    // v0.3 JSON-RPC at /
    // Agent card at /.well-known/agent-card.json
    let app = if args.enable_a2a {
        let task_store = SharedTaskStore::from_store(session_store.tasks());
        let executor = AuraAgentExecutor::new(app_state.clone(), task_store.clone());
        let base_url = advertised_base_url(args.server_url.as_deref(), &args.host, args.port);
        let agent_card = executor.build_agent_card(&base_url);
        // Bridge execution events and cancels over the session-store bus so
        // subscribe/cancel work across instances.
        let executor = BusBridgedExecutor::new(executor, session_store.bus());
        let a2a_handler = Arc::new(AuraRequestHandler::new(
            executor,
            task_store,
            session_store.bus(),
        ));
        let a2a_router = Router::new()
            .nest(
                "/a2a/v1/rpc",
                a2a_server::jsonrpc::jsonrpc_router(a2a_handler.clone()),
            )
            .merge(legacy_jsonrpc_router(a2a_handler.clone()))
            .nest("/a2a/v1", a2a_server::rest::rest_router(a2a_handler))
            .merge(agent_card_router(agent_card))
            .layer(tower_http::timeout::TimeoutLayer::with_status_code(
                axum::http::StatusCode::REQUEST_TIMEOUT,
                std::time::Duration::from_secs(120),
            ));

        app.merge(a2a_router)
    } else {
        app
    };

    // Scrape routes are merged after the shutdown guard's layer so a
    // draining server stays scrapable; `--metrics-listen` moves them to
    // their own port and off the API port entirely.
    let exit_token = CancellationToken::new();
    let app = if aura::metrics::is_available() {
        match args.metrics_listen {
            None => app.merge(metrics::router()),
            Some(addr) => {
                metrics::listener(addr, app_state.clone(), exit_token.clone()).await?;
                app
            }
        }
    } else {
        app
    };
    // Last, so every mounted route (A2A included) reports its duration.
    let app = app.layer(middleware::from_fn(metrics::record_request));

    let listener = tokio::net::TcpListener::bind(format!("{}:{}", args.host, args.port)).await?;

    let (shutdown_tx, shutdown_rx) = tokio::sync::oneshot::channel::<()>();

    use tokio::signal::unix::{SignalKind, signal};
    let mut sigterm = signal(SignalKind::terminate()).expect("failed to register SIGTERM handler");
    tokio::spawn({
        let shutdown_token = shutdown_token.clone();
        let stream_shutdown_token = stream_shutdown_token.clone();
        let active_requests = active_requests.clone();
        let runtime = Arc::clone(&app_state.runtime);
        async move {
            tokio::select! {
                _ = tokio::signal::ctrl_c() => {
                    info!("Received SIGINT, initiating graceful shutdown");
                }
                _ = sigterm.recv() => {
                    info!("Received SIGTERM, initiating graceful shutdown");
                }
            }

            // Phase 1: reject new requests (middleware returns 503) and let
            // the runtime's runs and the tracked requests end on their own.
            let mut clean_shutdown = false;
            shutdown_token.cancel();
            info!("Allowing {shutdown_timeout:?} for in-flight requests to complete");
            let finished =
                futures_util::future::join(runtime.idle(), active_requests.wait_for_drain());
            if timeout(shutdown_timeout, finished).await.is_ok() {
                clean_shutdown = true;
            }

            // Phase 2: terminate the remaining streams ([DONE] → MCP cleanup).
            // Tracked requests stop through the stream shutdown token, and
            // the runtime's runs through its drain.
            if !clean_shutdown {
                info!("Grace period expired, terminating remaining streams");
                stream_shutdown_token.cancel();
                let grace = Duration::from_secs(5);
                let ((), drained) = tokio::join!(
                    runtime.drain(grace),
                    timeout(grace, active_requests.wait_for_drain()),
                );
                clean_shutdown = drained.is_ok();
            }

            // Phase 3: hard-stop any request task that ignored the
            // cooperative signal above, so its `agent.stream` span closes
            // before the OTel provider shuts down/flushes below (#305).
            let mut unaborted_tasks = false;
            if !clean_shutdown {
                warn!("Stream shutdown grace period expired, aborting stragglers");
                let abort_timeout = Duration::from_millis(400);
                if timeout(abort_timeout, active_requests.abort_unfinished())
                    .await
                    .is_err()
                {
                    unaborted_tasks = true;
                }
            }

            info!(clean_shutdown, unaborted_tasks, "shutdown complete");
            exit_token.cancel();
            let _ = shutdown_tx.send(());
        }
    });

    serve_until_shutdown(
        listener,
        app,
        async {
            shutdown_rx.await.ok();
        },
        shutdown_timeout,
    )
    .await
}

/// Serves the given app on the given listener until the given shutdown
/// resolves, then waits for the connections still open to close, for at
/// most the given deadline. A connection still open then, such as an
/// events stream that has no end of its own, is cut once this returns, and
/// a warning says so.
async fn serve_until_shutdown(
    listener: tokio::net::TcpListener,
    app: Router,
    shutdown: impl std::future::Future<Output = ()> + Send + 'static,
    deadline: Duration,
) -> std::io::Result<()> {
    let handed_over = CancellationToken::new();
    let serving = axum::serve(listener, app).with_graceful_shutdown({
        let handed_over = handed_over.clone();
        async move {
            shutdown.await;
            handed_over.cancel();
        }
    });
    let mut serving = std::pin::pin!(serving.into_future());
    tokio::select! {
        served = &mut serving => return served,
        () = handed_over.cancelled() => {}
    }
    match timeout(deadline, serving).await {
        Ok(served) => served,
        Err(_) => {
            warn!(
                ?deadline,
                "connections were still open when the shutdown deadline ran out; cutting them"
            );
            Ok(())
        }
    }
}

#[cfg(test)]
mod timeout_warning_tests {
    use super::*;

    #[test]
    fn per_call_vs_streaming_boundaries() {
        assert!(per_call_vs_streaming_warning(900, 900).is_some());
        assert!(per_call_vs_streaming_warning(901, 900).is_some());
        assert!(per_call_vs_streaming_warning(899, 900).is_none());
        assert!(per_call_vs_streaming_warning(900, 0).is_none());
    }

    #[test]
    fn server_window_shadows_tools_boundaries() {
        assert!(server_window_shadows_tools_warning(30, 0).is_some());
        assert!(server_window_shadows_tools_warning(30, 30).is_some());
        assert!(server_window_shadows_tools_warning(30, 60).is_some());
        assert!(server_window_shadows_tools_warning(30, 20).is_none());
        assert!(server_window_shadows_tools_warning(0, 0).is_none());
        assert!(server_window_shadows_tools_warning(0, 60).is_none());
    }

    #[test]
    fn hitl_route_vs_server_window_boundaries() {
        assert!(hitl_route_vs_server_window_warning(300, 300).is_some());
        assert!(hitl_route_vs_server_window_warning(600, 300).is_some());
        assert!(hitl_route_vs_server_window_warning(299, 300).is_none());
        assert!(hitl_route_vs_server_window_warning(600, 0).is_none());
    }

    #[test]
    fn server_inactivity_vs_orchestration_boundaries() {
        assert!(server_inactivity_vs_orchestration_warning(30).is_some());
        assert!(server_inactivity_vs_orchestration_warning(1).is_some());
        assert!(server_inactivity_vs_orchestration_warning(0).is_none());
    }
}

/// Tests of the server's routes with the runtime's routes and the runtime
/// service turned on and off.
#[cfg(test)]
mod router_tests {
    use std::sync::Arc;
    use std::time::Duration;

    use aura::runtime::{AgentForRun, AgentRuntime, RunTarget, RuntimeStores, StartRun};
    use aura::session_store::RunFilter;
    use aura_events::{EmittingAgent, RunId, SessionId};
    use aura_runtime_proto::aura::runtime::v1 as pb;
    use aura_runtime_proto::aura::runtime::v1::__buffa::oneof::watch_sessions_response::Item as WatchItem;
    use aura_test_utils::mock_agent::{MockAgent, Step, items};
    use axum::body::Body;
    use axum::http::{Method, Request, StatusCode};
    use axum::response::Response;
    use connectrpc::Protocol;
    use connectrpc::client::{CallOptions, ClientConfig, HttpClient};
    use tower::ServiceExt;

    use crate::types::AppState;

    /// A state whose one agent, `solo`, answers "answer".
    fn answering_state() -> AppState {
        let config = aura_config::Config {
            agent: aura_config::AgentConfig {
                name: "solo".to_owned(),
                ..aura_config::AgentConfig::default()
            },
            ..aura_config::Config::default()
        };
        let mut state = AppState::for_tests(vec![config]);
        state.runtime = Arc::new(AgentRuntime::over_agents(
            Arc::clone(&state.configs),
            None,
            RuntimeStores::in_memory(),
            |_, run| {
                let agent = MockAgent::scripted(vec![Step::item(items::text("answer"))])
                    .for_run(run)
                    .with_run_context();
                Ok(AgentForRun {
                    agent: Arc::new(agent),
                    attribution: EmittingAgent::single_agent(),
                })
            },
        ));
        state
    }

    /// A state with one ended run on the session `s1`, so each runtime
    /// route has a session or a run to return.
    async fn state_with_an_ended_run() -> (Arc<AppState>, RunId) {
        let state = Arc::new(answering_state());
        let run = state
            .runtime
            .start(StartRun {
                target: RunTarget::Session(SessionId::new("s1").expect("a session id")),
                ..StartRun::new("q")
            })
            .await
            .expect("the run starts");
        tokio::time::timeout(Duration::from_secs(10), async {
            loop {
                let runs = state
                    .runtime
                    .list(&RunFilter::default())
                    .await
                    .expect("the run store lists runs");
                if runs
                    .iter()
                    .any(|facts| facts.run().run_id == run && facts.run().status.is_terminal())
                {
                    return;
                }
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .expect("the run ends in time");
        (state, run)
    }

    /// One request to each of the eight runtime routes, using session `s1`
    /// or the given run. The start is sent with no body, so it is rejected
    /// and starts nothing.
    fn runtime_requests(run: RunId) -> [(Method, String); 8] {
        [
            (Method::GET, "/aura/sessions".to_owned()),
            (Method::GET, "/aura/sessions/s1".to_owned()),
            (Method::GET, "/aura/sessions/s1/events".to_owned()),
            (Method::GET, "/aura/runs".to_owned()),
            (Method::POST, "/aura/runs".to_owned()),
            (Method::GET, format!("/aura/runs/{run}")),
            (Method::GET, format!("/aura/runs/{run}/events")),
            (Method::POST, format!("/aura/runs/{run}/cancel")),
        ]
    }

    async fn send(state: &Arc<AppState>, runtime_api: bool, method: Method, uri: &str) -> Response {
        super::routes(runtime_api, None)
            .with_state(Arc::clone(state))
            .oneshot(
                Request::builder()
                    .method(method)
                    .uri(uri)
                    .body(Body::empty())
                    .expect("a request"),
            )
            .await
            .expect("the router answers")
    }

    /// With the flag off the routes do not exist, so each answers axum's
    /// own 404, with no body, and not the error envelope a missing session
    /// or run gets.
    #[tokio::test]
    async fn with_the_flag_off_each_runtime_route_is_an_empty_404() {
        let (state, run) = state_with_an_ended_run().await;
        for (method, uri) in runtime_requests(run) {
            let response = send(&state, false, method.clone(), &uri).await;
            assert_eq!(response.status(), StatusCode::NOT_FOUND, "{method} {uri}");
            let body = axum::body::to_bytes(response.into_body(), usize::MAX)
                .await
                .expect("the body reads");
            assert!(body.is_empty(), "{method} {uri}: {body:?}");
        }
    }

    #[tokio::test]
    async fn with_the_flag_on_each_runtime_route_answers() {
        let (state, run) = state_with_an_ended_run().await;
        for (method, uri) in runtime_requests(run) {
            let response = send(&state, true, method.clone(), &uri).await;
            assert_ne!(response.status(), StatusCode::NOT_FOUND, "{method} {uri}");
        }
    }

    /// The server's routes with the given state, served on a local port as
    /// the server serves them. Returns the port's address and the task
    /// serving it.
    async fn serve_routes(
        state: &Arc<AppState>,
        runtime_service: bool,
    ) -> (std::net::SocketAddr, tokio::task::JoinHandle<()>) {
        let runtime_service = runtime_service.then(|| super::runtime_service(state));
        let app = super::routes(false, runtime_service).with_state(Arc::clone(state));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("a free port");
        let address = listener.local_addr().expect("the bound address");
        let serving = tokio::spawn(async move {
            super::serve_until_shutdown(
                listener,
                app,
                std::future::pending(),
                Duration::from_secs(1),
            )
            .await
            .expect("the server serves");
        });
        (address, serving)
    }

    /// A client of the runtime service at the given address, over the given
    /// HTTP client and protocol.
    fn client(
        address: std::net::SocketAddr,
        http: HttpClient,
        protocol: Protocol,
    ) -> pb::RuntimeServiceClient<HttpClient> {
        pb::RuntimeServiceClient::new(
            http,
            ClientConfig::new(
                format!("http://{address}")
                    .parse()
                    .expect("the address is a URI"),
            )
            .with_protocol(protocol),
        )
    }

    #[tokio::test]
    async fn with_the_service_on_each_protocol_lists_the_runtimes_runs() {
        let (state, run) = state_with_an_ended_run().await;
        let (address, serving) = serve_routes(&state, true).await;
        // gRPC needs HTTP/2, which a plaintext client speaks only when told
        // to; Connect and gRPC-Web go over HTTP/1.1.
        for (http, protocol) in [
            (HttpClient::plaintext(), Protocol::Connect),
            (HttpClient::plaintext_http2_only(), Protocol::Grpc),
            (HttpClient::plaintext(), Protocol::GrpcWeb),
        ] {
            let listed = client(address, http, protocol)
                .list_runs(pb::ListRunsRequest::default())
                .await
                .unwrap_or_else(|error| panic!("{protocol:?}: {error:?}"))
                .into_owned();
            let run_ids: Vec<String> = listed.runs.into_iter().map(|run| run.run_id).collect();
            assert_eq!(run_ids, [run.to_string()], "{protocol:?}");
        }
        serving.abort();
    }

    /// The service's streams end on the signal the runtime API's events
    /// streams end on: the server's shutdown, once no run is going.
    #[tokio::test]
    async fn the_services_watch_closes_when_the_server_begins_shutting_down() {
        let (state, _run) = state_with_an_ended_run().await;
        let (address, serving) = serve_routes(&state, true).await;
        let mut stream = client(address, HttpClient::plaintext(), Protocol::Connect)
            .watch_sessions(pb::WatchSessionsRequest::default())
            .await
            .expect("the watch opens");
        let mut next = async || {
            tokio::time::timeout(Duration::from_secs(10), stream.message())
                .await
                .expect("a message or the end in time")
                .expect("the stream sends no error")
                .map(|message| message.to_owned_message().item)
        };
        assert!(matches!(next().await, Some(Some(WatchItem::Heartbeat(_)))));
        assert!(matches!(next().await, Some(Some(WatchItem::Sessions(_)))));

        state.shutdown_token.cancel();
        let Some(Some(WatchItem::Closing(closing))) = next().await else {
            panic!("the watch sends its closing");
        };
        assert_eq!(
            closing.reason,
            pb::StreamClosingReason::STREAM_CLOSING_REASON_SERVER_SHUTTING_DOWN
        );
        assert!(next().await.is_none(), "the watch ends after its closing");
        serving.abort();
    }

    /// With the service off its path does not exist: a plain request gets
    /// axum's 404, which a Connect client reads as `unimplemented`.
    #[tokio::test]
    async fn with_the_service_off_its_path_is_not_found() {
        let (state, _run) = state_with_an_ended_run().await;
        let (address, serving) = serve_routes(&state, false).await;
        let error = client(address, HttpClient::plaintext(), Protocol::Connect)
            .list_runs(pb::ListRunsRequest::default())
            .await
            .expect_err("nothing answers the call");
        assert_eq!(
            error.code,
            connectrpc::ErrorCode::Unimplemented,
            "{error:?}"
        );
        let response = reqwest::Client::new()
            .post(format!(
                "http://{address}/aura.runtime.v1.RuntimeService/ListRuns"
            ))
            .header("content-type", "application/json")
            .body("{}")
            .send()
            .await
            .expect("the server answers");
        assert_eq!(response.status(), reqwest::StatusCode::NOT_FOUND);
        serving.abort();
    }

    /// A local HTTP server that answers every request 200 and keeps the
    /// path and JSON body of each.
    struct Receiver {
        /// The receiver's `http://127.0.0.1:<port>`.
        origin: String,
        requests: Arc<std::sync::Mutex<Vec<(String, serde_json::Value)>>>,
        server: tokio::task::JoinHandle<()>,
    }

    impl Receiver {
        async fn start() -> Self {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
                .await
                .expect("a free port");
            let origin = format!("http://{}", listener.local_addr().expect("an address"));
            let requests = Arc::new(std::sync::Mutex::new(Vec::new()));
            let app = axum::Router::new().fallback({
                let requests = Arc::clone(&requests);
                move |uri: axum::http::Uri, body: bytes::Bytes| {
                    let requests = Arc::clone(&requests);
                    async move {
                        let body = serde_json::from_slice(&body).expect("a posted body is JSON");
                        requests
                            .lock()
                            .expect("the lock holds")
                            .push((uri.to_string(), body));
                        StatusCode::OK
                    }
                }
            });
            let server = tokio::spawn(async move {
                axum::serve(listener, app)
                    .await
                    .expect("the receiver serves");
            });
            Self {
                origin,
                requests,
                server,
            }
        }

        fn requests(&self) -> Vec<(String, serde_json::Value)> {
            self.requests.lock().expect("the lock holds").clone()
        }
    }

    impl Drop for Receiver {
        fn drop(&mut self) {
            self.server.abort();
        }
    }

    /// The given state, posting webhooks to the given origin.
    fn posting_to(mut state: AppState, origin: &str) -> Arc<AppState> {
        state.webhook_allowlist = crate::webhooks::WebhookAllowlist::new(vec![
            crate::webhooks::allowlist_pattern(origin).expect("a pattern"),
        ]);
        Arc::new(state)
    }

    /// Starts a run of the service at the given address with one
    /// `x-aura-webhook` header holding the given value.
    async fn start_with_webhook(
        address: std::net::SocketAddr,
        webhook: &str,
    ) -> Result<pb::StartRunResponse, connectrpc::ConnectError> {
        client(address, HttpClient::plaintext(), Protocol::Connect)
            .start_run_with_options(
                pb::StartRunRequest {
                    messages: vec![pb::ChatMessage {
                        role: pb::ChatRole::CHAT_ROLE_USER.into(),
                        content: Some("q".to_owned()),
                        ..Default::default()
                    }],
                    ..Default::default()
                },
                CallOptions::default().with_header(aura_runtime_proto::WEBHOOK_HEADER, webhook),
            )
            .await
            .map(|answer| answer.into_owned())
    }

    async fn run_count(state: &AppState) -> usize {
        state
            .runtime
            .list(&RunFilter::default())
            .await
            .expect("the run store lists runs")
            .len()
    }

    /// A start over the service reads its webhooks as `POST /aura/runs`
    /// does, and the server posts the run's ending to its webhook's URL
    /// whole, and nothing else when the webhook asks only for it.
    #[tokio::test]
    async fn a_start_over_the_service_posts_its_runs_ending_to_its_webhook() {
        let receiver = Receiver::start().await;
        let state = posting_to(answering_state(), &receiver.origin);
        let (address, serving) = serve_routes(&state, true).await;

        let answer = start_with_webhook(
            address,
            &format!("{}/hook?token=SECRET; events=finished", receiver.origin),
        )
        .await
        .expect("the start is accepted");
        let run = answer
            .run
            .into_option()
            .expect("the start answers with the run");

        tokio::time::timeout(Duration::from_secs(10), async {
            while state.webhook_delivery.followers_running() > 0 || receiver.requests().is_empty() {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .expect("the run's ending is posted and its follower ends in time");
        let requests = receiver.requests();
        assert_eq!(requests.len(), 1, "{requests:?}");
        let (path, body) = &requests[0];
        assert_eq!(path, "/hook?token=SECRET");
        assert_eq!(body["run_id"], serde_json::json!(run.run_id));
        assert_eq!(body["payload"]["event"]["type"], "finished");
        serving.abort();
    }

    /// A webhook the allowlist refuses, and with no allowlist any webhook,
    /// is an invalid request over the service whose words hold no URL, and
    /// the start starts nothing.
    #[tokio::test]
    async fn a_start_over_the_service_with_a_refused_webhook_starts_nothing() {
        let receiver = Receiver::start().await;
        for (case, state, words) in [
            (
                "not allowed",
                posting_to(answering_state(), &receiver.origin),
                "matches no pattern",
            ),
            (
                "no allowlist",
                Arc::new(answering_state()),
                crate::webhooks::ALLOWLIST_SETTING,
            ),
        ] {
            let (address, serving) = serve_routes(&state, true).await;
            let error = start_with_webhook(
                address,
                "https://elsewhere.example.com/hook?token=SECRET; events=finished",
            )
            .await
            .map(|_| ())
            .expect_err("the start is refused");

            assert_eq!(error.code, connectrpc::ErrorCode::InvalidArgument, "{case}");
            let message = error.message.as_deref().unwrap_or_default();
            assert!(message.contains(words), "{case}: {message}");
            let all_words = format!("{error} {error:?}");
            assert!(!all_words.contains("SECRET"), "{case}: {all_words}");
            assert!(!all_words.contains("/hook"), "{case}: {all_words}");
            assert_eq!(run_count(&state).await, 0, "{case}");
            serving.abort();
        }
        assert!(receiver.requests().is_empty());
    }
}

#[cfg(test)]
mod parse_args_tests {
    use super::*;

    #[test]
    fn parses_explicit_argv() {
        let args = parse_args(
            ["aura", "--config", "agents.toml", "--port", "9999"],
            "aura",
            "aura webserver",
        );
        assert_eq!(args.config, "agents.toml");
        assert_eq!(args.port, 9999);
    }

    #[test]
    fn metrics_flags_default_to_the_api_port_and_otlp_push() {
        let args = parse_args(["aura"], "aura", "aura webserver");
        assert!(args.metrics_listen.is_none());
        assert!(args.metrics_otlp);

        let args = parse_args(
            [
                "aura",
                "--metrics-listen",
                "0.0.0.0:9464",
                "--metrics-otlp",
                "off",
            ],
            "aura",
            "aura webserver",
        );
        assert_eq!(args.metrics_listen.map(|a| a.port()), Some(9464));
        assert!(!args.metrics_otlp);
    }

    #[test]
    fn the_webhook_allowlist_is_patterns_separated_by_commas() {
        let args = parse_args(
            [
                "aura",
                "--webhook-allowlist",
                "https://*.hooks.example.com, http://127.0.0.1:9000",
            ],
            "aura",
            "aura webserver",
        );
        let patterns: Vec<&str> = args
            .webhook_allowlist
            .iter()
            .map(aura_config::UrlOriginPattern::as_str)
            .collect();
        assert_eq!(
            patterns,
            ["https://*.hooks.example.com", "http://127.0.0.1:9000"]
        );

        let refused =
            ServerArgs::try_parse_from(["aura", "--webhook-allowlist", "hooks.example.com"])
                .expect_err("a pattern needs a scheme");
        assert!(
            refused.to_string().contains("AURA_WEBHOOK_ALLOWLIST"),
            "{refused}"
        );
    }

    #[test]
    fn version_matches_package_version() {
        let rendered = ServerArgs::command()
            .name("aura")
            .render_version()
            .to_string();
        assert_eq!(
            rendered.trim(),
            format!("aura {}", env!("CARGO_PKG_VERSION"))
        );
    }

    #[test]
    fn usage_reflects_bin_name() {
        let usage = ServerArgs::command()
            .name("aura")
            .bin_name("aura webserver")
            .render_usage()
            .to_string();
        assert!(usage.contains("aura webserver"), "usage was: {usage}");
    }
}

#[cfg(test)]
mod final_wait_tests {
    use std::time::Instant;

    use axum::body::Body;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    use super::*;

    /// A response body that never ends, as an events stream's has no end of
    /// its own.
    async fn endless() -> Body {
        Body::from_stream(futures_util::stream::pending::<
            Result<Vec<u8>, std::io::Error>,
        >())
    }

    /// Once shutdown is handed over, a connection whose response never ends
    /// does not keep the server serving past the deadline.
    #[tokio::test]
    async fn the_final_wait_ends_at_the_deadline_with_a_connection_still_open() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("a free port");
        let address = listener.local_addr().expect("the bound address");
        let app = Router::new().route("/endless", get(endless));
        let (shutdown_tx, shutdown_rx) = tokio::sync::oneshot::channel::<()>();
        let deadline = Duration::from_millis(200);
        let serving = tokio::spawn(serve_until_shutdown(
            listener,
            app,
            async {
                shutdown_rx.await.ok();
            },
            deadline,
        ));

        let mut connection = tokio::net::TcpStream::connect(address)
            .await
            .expect("the server accepts");
        connection
            .write_all(b"GET /endless HTTP/1.1\r\nhost: test\r\n\r\n")
            .await
            .expect("the request goes out");
        let mut head = [0_u8; 12];
        connection
            .read_exact(&mut head)
            .await
            .expect("the response starts");
        assert_eq!(&head, b"HTTP/1.1 200");

        let handed_over_at = Instant::now();
        shutdown_tx.send(()).expect("the server waits for shutdown");
        tokio::time::timeout(Duration::from_secs(5), serving)
            .await
            .expect("the final wait ends")
            .expect("the server task finishes")
            .expect("serving ends cleanly");
        assert!(handed_over_at.elapsed() >= deadline);
        drop(connection);
    }
}
