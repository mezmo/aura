use anyhow::Result;
use clap::Parser;

use aura_cli::backend::Backend;
use aura_cli::cli::Args;
use aura_cli::config::AppConfig;
use aura_cli::oneshot::run_oneshot;
use aura_cli::permissions::PermissionChecker;
use aura_cli::repl::r#loop::run_repl;
use aura_cli::ui::pre_launch;
use aura_cli::ui::prompt::AgentHost;

/// Resolves loading the .env files into the current environment so config
/// template resolution has overrides.
///
/// Returns whether the process is running standalone or not.
#[cfg_attr(
    not(feature = "standalone-cli"),
    expect(
        unused_variables,
        reason = "an HTTP-only build never runs standalone, so it loads only the \
                  working directory's .env and has no config path to read from args"
    )
)]
fn resolve_env_config(args: &Args) -> bool {
    // Loads .env so a config's {{ env.* }} references resolve without manual
    // exporting. CWD first, then the config file's directory (init writes
    // .env next to the config). dotenvy never overwrites — shell exports and
    // earlier .env entries win.
    dotenvy::dotenv().ok();

    // `resolve_standalone` reads AURA_API_URL from the process environment, so
    // it must run after the CWD `.env` is loaded.
    #[cfg(feature = "standalone-cli")]
    let is_standalone = aura_cli::cli::resolve_standalone(args);
    #[cfg(not(feature = "standalone-cli"))]
    let is_standalone = false;

    // Then the agent config's own directory, so a config outside the working
    // directory still gets the `.env` written beside it. A resolution failure
    // is ignored here — the backend reports it.
    #[cfg(feature = "standalone-cli")]
    if is_standalone
        && let Ok(path) = aura_cli::agent_config::resolve(args.agent_config.as_deref())
        && let Some(dir) = aura_cli::agent_config::env_dir(&path)
    {
        dotenvy::from_path(dir.join(".env")).ok();
    }

    is_standalone
}

fn main() -> Result<()> {
    // Catch --config/--standalone before clap parses when standalone-cli is not enabled.
    #[cfg(not(feature = "standalone-cli"))]
    aura_cli::cli::check_standalone_flag();

    let args = Args::parse();

    // Do this first since subcommands may depend on env var values
    let is_standalone = resolve_env_config(&args);

    // Subcommands run before any backend/REPL setup (and before the tokio
    // runtime exists — init and governance uses blocking HTTP for model discovery).
    match &args.command {
        Some(aura_cli::cli::Command::Init(init_args)) => {
            return aura_cli::init::run_init(init_args);
        }
        #[cfg(feature = "webserver")]
        Some(aura_cli::cli::Command::Webserver { args }) => return aura_cli::webserver::run(args),
        #[cfg(feature = "standalone-cli")]
        Some(aura_cli::cli::Command::Governance { command }) => {
            let conf_path = aura_cli::agent_config::resolve(args.agent_config.as_deref())?;
            let confs = aura_config::load_config(conf_path)?;
            return aura_cli::governance::run(&confs, command);
        }
        None => {}
    }

    let mut config = AppConfig::load(&args)?;

    // One process-wide tokio runtime, owned by `main` and threaded into
    // `Backend::from_config`, `run_oneshot`, and `run_repl`.
    let rt = tokio::runtime::Runtime::new()?;

    // Brief `enter` window: `init_otel_provider` reads `Handle::current()`
    // during the tonic exporter build. Drops as soon as init returns — we
    // can't `block_on` from inside `_enter`, and `Backend::from_config`
    // does exactly that.
    {
        let _enter = rt.enter();
        aura_cli::logging::init(config.log_file.as_deref(), is_standalone)?;
    }

    // Telemetry init runs inside the runtime so the background batch task
    // can spawn cleanly. See `docs/telemetry.md` for the user-facing
    // contract; the bootstrap helper centralises env-var resolution.
    // `cli_session_started` is captured by `run_repl` once the session is
    // Enabled (a recorded preference, or the first-message consent gate),
    // never here — emitting during `Unknown` would be held/no-backfill,
    // and it must not fire for one-shot `--query` at all.
    let telemetry = {
        let _enter = rt.enter();
        let tcfg =
            aura_telemetry::bootstrap::build_config_from_env_and_file(config.telemetry.as_ref());
        tracing::info!(
            "{}",
            aura_telemetry::bootstrap::startup_log_line(&tcfg.state)
        );
        aura_telemetry::init(tcfg)
    };

    // `run_oneshot`/`run_repl` block the main thread inside `rt.block_on`,
    // so a cooperative flag (as `install_sigint_handler` uses) can't
    // preempt either — a SIGTERM handler needs its own task on `rt` to
    // fire regardless of which mode is running. Without this, SIGTERM hits
    // the OS default and skips `shutdown_tracer` entirely, dropping
    // whatever OTel spans are still buffered (#305).
    {
        let telemetry = telemetry.clone();
        rt.spawn(async move {
            let mut sigterm =
                tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
                    .expect("failed to register SIGTERM handler");
            sigterm.recv().await;
            eprintln!("warning: received SIGTERM, flushing telemetry before exit");
            telemetry.shutdown(std::time::Duration::from_secs(2)).await;
            #[cfg(feature = "standalone-cli")]
            aura::logging::shutdown_tracer().await;
            // Restore the terminal last: the REPL runs through the flush.
            // Only where aura is the terminal's foreground group: from the
            // background, touching the terminal can stop it with SIGTTOU.
            let in_foreground = |fd| unsafe { libc::tcgetpgrp(fd) == libc::getpgrp() };
            if in_foreground(libc::STDIN_FILENO) {
                // A keypress prompt may hold crossterm's raw mode.
                let _ = crossterm::terminal::disable_raw_mode();
                aura_cli::ui::prompt::restore_terminal_mode();
            }
            if in_foreground(libc::STDOUT_FILENO) {
                let _ = crossterm::execute!(std::io::stdout(), crossterm::cursor::Show);
            }
            std::process::exit(143); // 128 + SIGTERM
        });
    }

    // Make sure `~/.aura/cli.toml` exists and has a `style` line. First-run
    // users get a discoverable file with `style = "normal"` they can edit.
    // Failure is silent — read-only filesystems and weird home setups
    // shouldn't block startup, and the in-memory default is `"normal"`
    // anyway.
    if config.style.is_none() {
        let _ = aura_cli::config::save_style_to_global_cli_toml("normal");
        config.style = Some("normal".to_string());
    }

    // Apply the persisted visual style before any output is rendered. An
    // unknown name falls back to the default theme; we don't fail startup
    // over a bad `style` value in `cli.toml`.
    if let Some(name) = config.style.as_deref()
        && let Some(t) = aura_cli::theme::theme_by_name(name)
    {
        aura_cli::theme::set_theme(t);
    }

    // Visual-flourish gate. Non-default OFF — `--pretty` / `AURA_PRETTY`
    // opts in. Read by the welcome printer in `repl::loop` and by
    // `render_queued_wave` in `ui::animation`.
    aura_cli::ui::prompt::set_pretty(config.pretty);
    if let Some(segments) = config.status_line_segments.clone() {
        aura_cli::ui::prompt::set_status_segments(segments);
    }
    aura_cli::ui::prompt::set_agent_host(if is_standalone {
        AgentHost::Local
    } else {
        AgentHost::Remote {
            server: aura_cli::ui::status_line::server_display(&config.api_url),
            client_tools: config.enable_client_tools,
        }
    });
    let permissions = PermissionChecker::load(&std::env::current_dir()?)?;
    let mut backend = Backend::from_config(&rt, &config, &args, is_standalone)?;

    let is_query = config.query.is_some();

    // Validate --model against loaded configs in standalone mode (new conversation only)
    let model_warning = if is_standalone && config.model.is_some() && config.resume.is_none() {
        #[cfg(feature = "standalone-cli")]
        {
            pre_launch::validate_standalone_model(&mut config, &backend)?
        }
        #[cfg(not(feature = "standalone-cli"))]
        {
            None
        }
    } else {
        None
    };

    // Warn at startup if --enable-client-tools is set but no loaded config
    // opts in via [agent].enable_client_tools = true. Without this, the
    // request fires but the in-process server silently drops the tools.
    let client_tools_warning = if is_standalone {
        #[cfg(feature = "standalone-cli")]
        {
            pre_launch::validate_standalone_client_tools(&config, &backend)
        }
        #[cfg(not(feature = "standalone-cli"))]
        {
            None
        }
    } else {
        None
    };

    // Handle --resume conflicts (model and system prompt)
    let resume_warnings = if config.resume.is_some() {
        pre_launch::resolve_resume_conflicts(&mut config, &mut backend, is_query, is_standalone)?
    } else {
        pre_launch::ResumeWarnings::default()
    };

    // Resolve --system-prompt for new conversations
    if config.resume.is_none() && config.system_prompt.is_some() {
        if is_standalone {
            #[cfg(feature = "standalone-cli")]
            pre_launch::resolve_standalone_system_prompt(&mut config, &mut backend, is_query)?;
        } else {
            pre_launch::resolve_http_system_prompt(&config, is_query)?;
        }
    }

    // Merge warnings for the REPL to display post-launch
    let post_launch_warning = model_warning
        .or(resume_warnings.model_warning)
        .or(client_tools_warning.clone());

    let result = if is_query {
        // One-shot mode skips the REPL panel — surface the warning on stderr
        // so it remains visible in scripted contexts.
        if let Some(msg) = client_tools_warning {
            eprintln!("warning: {msg}");
        }
        run_oneshot(&rt, config, permissions, &backend)
    } else {
        run_repl(
            &rt,
            config,
            permissions,
            &backend,
            post_launch_warning,
            &telemetry,
            is_standalone,
        )
    };

    // Drain telemetry before the runtime drops. Two-second budget; if the
    // network sink is hanging we exit anyway — telemetry must never block
    // user-facing shutdown. (One-shot never enabled it, so this is a
    // cheap no-op there.)
    rt.block_on(telemetry.shutdown(std::time::Duration::from_secs(2)));

    // Flush any buffered OTel spans before `rt` drops — the
    // `BatchSpanProcessor` exports on a timer (~5s) and we'd lose the
    // tail of the trace otherwise.
    #[cfg(feature = "standalone-cli")]
    rt.block_on(aura::logging::shutdown_tracer());

    result
}
