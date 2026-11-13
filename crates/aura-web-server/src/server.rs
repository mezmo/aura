//! Web-server entry point, shared by every binary that can launch the server.

use crate::a2a::{
    AuraAgentExecutor, AuraRequestHandler, BusBridgedExecutor, SharedTaskStore, agent_card_router,
    legacy_jsonrpc_router,
};
use crate::handlers;
use crate::metrics;
use crate::session_store::{SessionStore, build_session_store};
use crate::streaming::ToolResultMode;
use crate::types::{ActiveRequestTracker, AppState};
use aura::instance_id::instance_id as compute_instance_id;
use aura_config::load_config;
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
        env = "AURA_RUNTIME_CHAT_COMPLETIONS",
        default_value = "false",
        action = clap::ArgAction::Set,
        value_parser = clap::builder::BoolishValueParser::new(),
    )]
    pub runtime_chat_completions: bool,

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

    /// Address of the plugin listener (e.g. `0.0.0.0:8081`). It serves the
    /// plugin routes the internet must reach, under `/plugins/`. Expose this
    /// port and keep the API port private. When unset, those routes mount on
    /// the API listener.
    #[arg(long, env = "AURA_PLUGIN_LISTEN_ADDR")]
    pub plugin_listen_addr: Option<String>,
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

/// The API listener's routes apart from A2A: the server's own and the
/// plugins', behind the shutdown gate.
fn api_router(app_state: Arc<AppState>, ingress_hmac: Option<aura::hitl::WebhookHmac>) -> Router {
    Router::new()
        .route("/health", get(handlers::health))
        .route("/aura/info", get(handlers::info))
        .route("/v1/models", get(handlers::list_models))
        .route("/v1/chat/completions", post(handlers::chat_completions))
        .route(
            "/v1/approvals/{decision_id}",
            post(handlers::resolve_approval),
        )
        .with_state(app_state.clone())
        .merge(app_state.plugins.api_router())
        .layer(axum::extract::Extension(handlers::IngressHmac(
            ingress_hmac,
        )))
        .layer(TraceLayer::new_for_http())
        .layer(middleware::from_fn_with_state(app_state, shutdown_guard))
}

/// Middleware that rejects new requests with 503 when shutdown_token is cancelled.
pub(crate) async fn shutdown_guard(
    State(state): State<Arc<AppState>>,
    request: Request,
    next: Next,
) -> Response {
    if state.shutdown_token.is_cancelled() {
        return handlers::shutting_down_response();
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
    let plugins = crate::plugins::PluginHost::start(
        &configs_arc,
        crate::plugins::HostDeps {
            runtime: Arc::clone(&runtime),
            records: session_store.records(),
            bus: session_store.bus(),
            shutdown: shutdown_token.clone(),
            tracker: Arc::clone(&active_requests),
            streaming_timeout: (args.streaming_timeout_secs > 0)
                .then(|| Duration::from_secs(args.streaming_timeout_secs)),
        },
        crate::plugins::RouteDeps {
            plugin_listener: args.plugin_listen_addr.is_some(),
        },
    )
    .await
    .map_err(|e| {
        error!("Plugins failed to start: {e}");
        std::io::Error::new(std::io::ErrorKind::InvalidData, e.to_string())
    })?;
    let app_state = Arc::new(AppState {
        runtime,
        plugins: Arc::new(plugins),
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

    let app = api_router(app_state.clone(), ingress_hmac);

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
    let plugin_listener = match &args.plugin_listen_addr {
        Some(addr) => {
            let listener = tokio::net::TcpListener::bind(addr).await?;
            info!("Starting the plugin listener on {addr}");
            Some(listener)
        }
        None => None,
    };

    // Cancelled once the shutdown sequence below has run, which closes both
    // listeners.
    let served = CancellationToken::new();

    use tokio::signal::unix::{SignalKind, signal};
    let mut sigterm = signal(SignalKind::terminate()).expect("failed to register SIGTERM handler");
    tokio::spawn({
        let shutdown = Shutdown {
            shutdown_token: shutdown_token.clone(),
            stream_shutdown_token: stream_shutdown_token.clone(),
            active_requests: active_requests.clone(),
            runtime: Arc::clone(&app_state.runtime),
            grace: shutdown_timeout,
        };
        let served = served.clone();
        async move {
            tokio::select! {
                _ = tokio::signal::ctrl_c() => {
                    info!("Received SIGINT, initiating graceful shutdown");
                }
                _ = sigterm.recv() => {
                    info!("Received SIGTERM, initiating graceful shutdown");
                }
            }
            shutdown.run().await;
            exit_token.cancel();
            served.cancel();
        }
    });

    let api = axum::serve(listener, app).with_graceful_shutdown(served.clone().cancelled_owned());
    match plugin_listener {
        Some(listener) => {
            let plugins = serve_plugin_listener(
                listener,
                app_state
                    .plugins
                    .plugin_router()
                    .layer(middleware::from_fn(metrics::record_request)),
                served,
                PLUGIN_HEADER_READ_TIMEOUT,
                PLUGIN_CLOSE_WAIT,
            );
            let (api, ()) = tokio::join!(api.into_future(), plugins);
            api
        }
        None => api.await,
    }
}

/// How long a client of the plugin listener has to finish a request head it
/// has begun.
const PLUGIN_HEADER_READ_TIMEOUT: Duration = Duration::from_secs(10);

/// How long the plugin listener waits for its connections to close once
/// shutdown's phases have run.
const PLUGIN_CLOSE_WAIT: Duration = Duration::from_secs(5);

/// Serves `router` over HTTP/1 on the plugin listener until `served` is
/// cancelled, then waits up to `close_wait` for its connections to close. A
/// connection that has begun a request head and not finished it within
/// `header_read_timeout` is closed. One that sends nothing between requests
/// stays open, as on the API listener, so a proxy that keeps its upstream
/// connections never finds one closed under a request. A graceful close
/// leaves open a connection that has read part of a head and a client that
/// stops reading its response, so the `close_wait` bound keeps any one
/// client on this public port from holding the server's exit.
async fn serve_plugin_listener(
    mut listener: tokio::net::TcpListener,
    router: axum::Router,
    served: CancellationToken,
    header_read_timeout: Duration,
    close_wait: Duration,
) {
    use hyper_util::rt::{TokioExecutor, TokioIo};
    use hyper_util::server::conn::auto::Builder;
    use hyper_util::server::graceful::GracefulShutdown;
    use hyper_util::service::TowerToHyperService;

    let builder = Builder::new(TokioExecutor::new()).http1_only();
    let graceful = GracefulShutdown::new();
    loop {
        let (stream, _) = tokio::select! {
            accepted = axum::serve::Listener::accept(&mut listener) => accepted,
            () = served.cancelled() => break,
        };
        let clock = Arc::new(HeadClock::default());
        let timed = router.clone().layer(middleware::from_fn({
            let clock = Arc::clone(&clock);
            move |request: Request, next: Next| time_head(Arc::clone(&clock), request, next)
        }));
        let io = TokioIo::new(HeadTimed {
            io: stream,
            clock: Arc::clone(&clock),
        });
        let connection = builder
            .serve_connection(io, TowerToHyperService::new(timed))
            .into_owned();
        let connection = graceful.watch(connection);
        tokio::spawn(async move {
            tokio::select! {
                ended = connection => {
                    if let Err(error) = ended {
                        tracing::debug!(%error, "a plugin listener connection ended with an error");
                    }
                }
                () = clock.overdue(header_read_timeout) => {
                    tracing::debug!("a plugin listener connection left a request head unfinished");
                }
            }
        });
    }
    drop(listener);
    if timeout(close_wait, graceful.shutdown()).await.is_err() {
        warn!("the plugin listener stopped waiting for its connections to close");
    }
}

/// Counts a request on its connection's `clock` from its head until hyper
/// drops its response body.
async fn time_head(clock: Arc<HeadClock>, request: Request, next: Next) -> Response {
    let in_flight = clock.head_arrived();
    let response = next.run(request).await;
    response.map(|body| axum::body::Body::new(InFlightBody { body, in_flight }))
}

pin_project_lite::pin_project! {
    /// A response body and the request it answers.
    struct InFlightBody {
        #[pin]
        body: axum::body::Body,
        in_flight: InFlight,
    }
}

impl http_body::Body for InFlightBody {
    type Data = bytes::Bytes;
    type Error = axum::Error;

    fn poll_frame(
        self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<Option<Result<http_body::Frame<Self::Data>, Self::Error>>> {
        self.project().body.poll_frame(cx)
    }

    fn is_end_stream(&self) -> bool {
        self.body.is_end_stream()
    }

    fn size_hint(&self) -> http_body::SizeHint {
        self.body.size_hint()
    }
}

/// When one plugin listener connection began the request head it has yet to
/// finish.
#[derive(Default)]
struct HeadClock {
    state: std::sync::Mutex<HeadState>,
    changed: tokio::sync::Notify,
}

#[derive(Default)]
struct HeadState {
    /// When the client began the head it has yet to finish.
    began: Option<tokio::time::Instant>,
    /// Requests whose head has arrived and whose response has not ended.
    in_flight: usize,
}

/// A request whose head has arrived and whose response has not ended.
struct InFlight(Arc<HeadClock>);

impl HeadClock {
    fn state(&self) -> std::sync::MutexGuard<'_, HeadState> {
        self.state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// Notes that the client sent bytes. Bytes that arrive with no request in
    /// flight begin a head, unless a head is already begun.
    fn read(&self) {
        let mut state = self.state();
        if state.in_flight == 0 && state.began.is_none() {
            state.began = Some(tokio::time::Instant::now());
            drop(state);
            self.changed.notify_one();
        }
    }

    /// Ends the head the client had begun and counts its request.
    fn head_arrived(self: &Arc<Self>) -> InFlight {
        let mut state = self.state();
        state.began = None;
        state.in_flight += 1;
        drop(state);
        self.changed.notify_one();
        InFlight(Arc::clone(self))
    }

    /// Resolves once the client has left a head unfinished for `within`.
    async fn overdue(&self, within: Duration) {
        loop {
            let changed = self.changed.notified();
            let began = self.state().began;
            match began {
                Some(began) => tokio::select! {
                    () = tokio::time::sleep_until(began + within) => return,
                    () = changed => {}
                },
                None => changed.await,
            }
        }
    }
}

impl Drop for InFlight {
    fn drop(&mut self) {
        self.0.state().in_flight -= 1;
    }
}

pin_project_lite::pin_project! {
    /// A plugin listener connection that reports what its client sends to
    /// the connection's [`HeadClock`].
    struct HeadTimed<I> {
        #[pin]
        io: I,
        clock: Arc<HeadClock>,
    }
}

impl<I: tokio::io::AsyncRead> tokio::io::AsyncRead for HeadTimed<I> {
    fn poll_read(
        self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
        buf: &mut tokio::io::ReadBuf<'_>,
    ) -> std::task::Poll<std::io::Result<()>> {
        let this = self.project();
        let before = buf.filled().len();
        let read = this.io.poll_read(cx, buf);
        if buf.filled().len() > before {
            this.clock.read();
        }
        read
    }
}

impl<I: tokio::io::AsyncWrite> tokio::io::AsyncWrite for HeadTimed<I> {
    fn poll_write(
        self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
        buf: &[u8],
    ) -> std::task::Poll<std::io::Result<usize>> {
        self.project().io.poll_write(cx, buf)
    }

    fn poll_flush(
        self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<std::io::Result<()>> {
        self.project().io.poll_flush(cx)
    }

    fn poll_shutdown(
        self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<std::io::Result<()>> {
        self.project().io.poll_shutdown(cx)
    }

    fn poll_write_vectored(
        self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
        bufs: &[std::io::IoSlice<'_>],
    ) -> std::task::Poll<std::io::Result<usize>> {
        self.project().io.poll_write_vectored(cx, bufs)
    }

    fn is_write_vectored(&self) -> bool {
        self.io.is_write_vectored()
    }
}

pub struct Shutdown {
    pub shutdown_token: CancellationToken,
    pub stream_shutdown_token: CancellationToken,
    pub active_requests: Arc<ActiveRequestTracker>,
    pub runtime: Arc<aura::runtime::AgentRuntime>,
    /// Phase 1's wait, `SHUTDOWN_TIMEOUT_SECS`.
    pub grace: Duration,
}

impl Shutdown {
    /// Runs the shutdown phases. Once this returns, every response body the
    /// server streams has ended, and the listeners close their connections.
    pub async fn run(self) {
        let Self {
            shutdown_token,
            stream_shutdown_token,
            active_requests,
            runtime,
            grace,
        } = self;

        // Phase 1: reject new requests (middleware returns 503) and let
        // the runtime's runs and the tracked requests end on their own.
        shutdown_token.cancel();
        info!("Allowing {grace:?} for in-flight requests to complete");
        let finished = futures_util::future::join(runtime.idle(), active_requests.wait_for_drain());
        let mut clean_shutdown = timeout(grace, finished).await.is_ok();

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

#[cfg(test)]
mod plugin_listener_tests {
    use tokio::io::AsyncWriteExt;

    use super::*;

    /// The client sends part of a request head and then nothing.
    #[tokio::test]
    async fn a_client_holding_part_of_a_head_does_not_keep_the_plugin_listener_open() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let served = CancellationToken::new();
        let router = Router::new().route("/healthz", get(|| async { "ok" }));
        let serving = tokio::spawn(serve_plugin_listener(
            listener,
            router,
            served.clone(),
            Duration::from_millis(500),
            Duration::from_secs(3600),
        ));
        let mut client = tokio::net::TcpStream::connect(addr).await.unwrap();
        client
            .write_all(b"GET /healthz HTTP/1.1\r\nHost: x\r\n")
            .await
            .unwrap();
        tokio::time::sleep(Duration::from_millis(200)).await;

        served.cancel();

        tokio::time::timeout(Duration::from_secs(5), serving)
            .await
            .expect("the listener closes the connection and returns")
            .unwrap();
    }

    /// Reads from `client` until its response's body, `ok`, has arrived.
    async fn read_ok(client: &mut tokio::net::TcpStream) -> String {
        use tokio::io::AsyncReadExt;

        let mut response = Vec::new();
        let mut chunk = [0; 1024];
        while !response.ends_with(b"ok") {
            let read = tokio::time::timeout(Duration::from_secs(5), client.read(&mut chunk))
                .await
                .expect("the listener answers")
                .unwrap();
            assert_ne!(read, 0, "the listener closed the connection");
            response.extend_from_slice(&chunk[..read]);
        }
        String::from_utf8(response).unwrap()
    }

    /// A proxy keeps its upstream connection between requests for longer
    /// than a client may take over a head.
    #[tokio::test]
    async fn an_idle_keep_alive_connection_outlives_the_header_read_timeout() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let served = CancellationToken::new();
        let router = Router::new().route("/healthz", get(|| async { "ok" }));
        let serving = tokio::spawn(serve_plugin_listener(
            listener,
            router,
            served.clone(),
            Duration::from_millis(300),
            Duration::from_secs(5),
        ));
        let mut client = tokio::net::TcpStream::connect(addr).await.unwrap();
        let request = b"GET /healthz HTTP/1.1\r\nHost: x\r\n\r\n";
        client.write_all(request).await.unwrap();
        assert!(read_ok(&mut client).await.starts_with("HTTP/1.1 200"));

        tokio::time::sleep(Duration::from_millis(600)).await;
        client.write_all(request).await.unwrap();

        assert!(read_ok(&mut client).await.starts_with("HTTP/1.1 200"));
        served.cancel();
        serving.await.unwrap();
    }

    /// The client finishes one request and then holds part of the next head.
    #[tokio::test]
    async fn a_head_left_unfinished_on_a_kept_connection_closes_it() {
        use tokio::io::AsyncReadExt;

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let served = CancellationToken::new();
        let router = Router::new().route("/healthz", get(|| async { "ok" }));
        let serving = tokio::spawn(serve_plugin_listener(
            listener,
            router,
            served.clone(),
            Duration::from_millis(300),
            Duration::from_secs(5),
        ));
        let mut client = tokio::net::TcpStream::connect(addr).await.unwrap();
        client
            .write_all(b"GET /healthz HTTP/1.1\r\nHost: x\r\n\r\n")
            .await
            .unwrap();
        read_ok(&mut client).await;

        client
            .write_all(b"GET /healthz HTTP/1.1\r\nHost: x\r\n")
            .await
            .unwrap();

        let mut rest = Vec::new();
        tokio::time::timeout(Duration::from_secs(5), client.read_to_end(&mut rest))
            .await
            .expect("the listener closes the connection")
            .ok();
        served.cancel();
        serving.await.unwrap();
    }

    /// The client holds part of a head for longer than the listener waits
    /// for its connections to close.
    #[tokio::test]
    async fn a_connection_left_open_does_not_hold_the_plugin_listener_past_its_close_wait() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let served = CancellationToken::new();
        let router = Router::new().route("/healthz", get(|| async { "ok" }));
        let serving = tokio::spawn(serve_plugin_listener(
            listener,
            router,
            served.clone(),
            Duration::from_secs(3600),
            Duration::from_millis(500),
        ));
        let mut client = tokio::net::TcpStream::connect(addr).await.unwrap();
        client
            .write_all(b"GET /healthz HTTP/1.1\r\nHost: x\r\n")
            .await
            .unwrap();
        tokio::time::sleep(Duration::from_millis(200)).await;

        served.cancel();

        tokio::time::timeout(Duration::from_secs(5), serving)
            .await
            .expect("the listener stops waiting for the connection and returns")
            .unwrap();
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

    #[test]
    fn the_plugin_listener_is_off_unless_its_flag_or_variable_is_set() {
        let command = ServerArgs::command();
        let arg = command
            .get_arguments()
            .find(|arg| arg.get_id() == "plugin_listen_addr")
            .unwrap();
        assert_eq!(
            arg.get_env(),
            Some(OsString::from("AURA_PLUGIN_LISTEN_ADDR").as_os_str())
        );
        let args = ServerArgs::try_parse_from(["aura"]).unwrap();
        assert_eq!(args.plugin_listen_addr, None);
        let args =
            ServerArgs::try_parse_from(["aura", "--plugin-listen-addr", "0.0.0.0:8081"]).unwrap();
        assert_eq!(args.plugin_listen_addr.as_deref(), Some("0.0.0.0:8081"));
    }
}
