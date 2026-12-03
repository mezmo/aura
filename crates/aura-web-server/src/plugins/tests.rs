//! Host tests against `probe`, a plugin whose settings script what each of
//! its instances does and which records every call the host makes.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use aura::StreamItem;
use aura::runtime::{AgentForRun, AgentRuntime, RunTarget, RuntimeStores};
use aura::streaming::{AgentRun, RunOptions};
use aura_config::{AgentConfig, Config, PluginConfig, PluginId, PluginSettings};
use aura_events::run::{CancelCause, LifecycleEvent, SessionEventPayload};
use aura_events::{EmittingAgent, PluginStatus};
use aura_plugin::{
    Audience, ChatTurn, HostHandle, HttpMethod, HttpRequest, HttpResponse, InstanceName, Plugin,
    PluginEntry, PluginError, PluginInstance, PluginSession, RecordPage, ReportedStatus, RouteSpec,
    RunDescription, RunId, RunInfo, RunOrigin, RunOutcome, RunScope, SessionId, StartError,
    Started, ToolCall, ToolFailure, ToolSpec,
};
use aura_test_utils::mock_agent::{MockAgent, Step, items};
use futures_util::StreamExt;
use futures_util::stream::BoxStream;
use serde::Deserialize;
use tokio::sync::Notify;
use tokio_util::sync::CancellationToken;

use super::*;
use crate::session_store::{InMemorySessionStore, SessionStore};
use crate::types::ActiveRequestTracker;

#[derive(Default)]
struct Log {
    /// Each call, with when it was made.
    calls: Mutex<Vec<(String, tokio::time::Instant)>>,
    /// Each host a call received, with the call.
    hosts: Mutex<Vec<(String, HostHandle)>>,
    /// Releases the tasks that background work spawned.
    release: CancellationToken,
    /// Releases the tool calls the probe holds.
    hold: CancellationToken,
    /// Releases the requests the probe holds.
    gate: CancellationToken,
}

impl Log {
    fn push(&self, call: impl Into<String>) {
        self.calls
            .lock()
            .unwrap()
            .push((call.into(), tokio::time::Instant::now()));
    }

    fn calls(&self) -> Vec<String> {
        self.calls
            .lock()
            .unwrap()
            .iter()
            .map(|(call, _)| call.clone())
            .collect()
    }

    /// The time from each call starting with `prefix` to the next.
    fn gaps(&self, prefix: &str) -> Vec<Duration> {
        let calls = self.calls.lock().unwrap();
        let at: Vec<_> = calls
            .iter()
            .filter(|(call, _)| call.starts_with(prefix))
            .map(|(_, at)| *at)
            .collect();
        at.windows(2).map(|pair| pair[1] - pair[0]).collect()
    }

    fn count(&self, prefix: &str) -> usize {
        self.calls()
            .iter()
            .filter(|call| call.starts_with(prefix))
            .count()
    }

    fn received(&self, call: String, host: &HostHandle) {
        self.hosts.lock().unwrap().push((call, Arc::clone(host)));
    }

    /// The hosts that calls starting with `prefix` received, in call order.
    fn hosts_of(&self, prefix: &str) -> Vec<HostHandle> {
        self.hosts
            .lock()
            .unwrap()
            .iter()
            .filter(|(call, _)| call.starts_with(prefix))
            .map(|(_, host)| Arc::clone(host))
            .collect()
    }

    /// The host the latest background work received.
    fn host(&self) -> HostHandle {
        self.hosts_of("background")
            .pop()
            .expect("an instance ran its background work")
    }
}

struct Probe {
    name: &'static str,
    log: Arc<Log>,
}

#[derive(Deserialize, Default)]
#[serde(default, deny_unknown_fields)]
struct ProbeSettings {
    key: Option<String>,
    /// `fail`, `flaky`, `hang`, `panic` or `meet`.
    start: Option<String>,
    /// How many attempts a `flaky` start fails before it starts.
    #[serde(default)]
    fails: usize,
    /// The `retry_after` of a `flaky` start's failures, in seconds.
    retry_after_secs: Option<u64>,
    /// The `retry_after` of a `flaky` start's failures, in milliseconds.
    retry_after_ms: Option<u64>,
    /// `hold`, `fail`, `panic`, `return`, `fail_then_return` or `spawn`.
    background: Option<String>,
    /// Seconds each attempt of failing background work runs first, in
    /// attempt order.
    fail_after: Vec<u64>,
    /// Catalog tools only runs the probe did not start get.
    tools: Vec<String>,
    /// Catalog tools only the probe's own runs get.
    own: Vec<String>,
    /// `fail` or `hang`.
    begin: Option<String>,
    guidance: Option<String>,
    /// The synchronous calls that panic: `configure`, `tool_catalog`,
    /// `name`, `guidance` and `routes`.
    panics: Vec<String>,
    routes: Vec<ProbeRoute>,
    /// A name of the instance's own.
    name: Option<String>,
    /// The code the instance runs under `name`.
    code: Option<String>,
    /// Milliseconds the instance's drop blocks, as a drop that waits for a
    /// process to stop does.
    drop_ms: Option<u64>,
}

/// A route the probe declares. What `handle_http` does depends on the first
/// segment of the request's path: `fails`, `panics`, `hangs`, `holds` until
/// the log's gate opens, or answers a `bad-status`, a `switching` 101 or a
/// `bad-header`. Any other path is echoed back as JSON.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ProbeRoute {
    method: String,
    path: String,
}

impl ProbeSettings {
    fn panics(&self, call: &str) {
        if self.panics.iter().any(|named| named == call) {
            panic!("the probe panicked in {call}");
        }
    }
}

struct ProbeInstance {
    id: String,
    settings: ProbeSettings,
    name: Option<InstanceName>,
    log: Arc<Log>,
}

impl Plugin for Probe {
    fn name(&self) -> &'static str {
        self.name
    }

    fn configure(&self, entry: PluginEntry) -> Result<Box<dyn PluginInstance>, PluginError> {
        let settings: ProbeSettings = serde_json::from_value(entry.settings)
            .map_err(|error| PluginError::new(error.to_string()))?;
        settings.panics("configure");
        let name = settings
            .name
            .clone()
            .map(|name| InstanceName::new(name, settings.code.clone().unwrap_or_default()))
            .transpose()?;
        Ok(Box::new(ProbeInstance {
            id: entry.id,
            settings,
            name,
            log: Arc::clone(&self.log),
        }))
    }
}

impl Drop for ProbeInstance {
    fn drop(&mut self) {
        if let Some(ms) = self.settings.drop_ms {
            std::thread::sleep(Duration::from_millis(ms));
        }
    }
}

#[async_trait]
impl PluginInstance for ProbeInstance {
    async fn start(&self) -> Result<Started, PluginError> {
        self.log.push(format!("start {}", self.id));
        match self.settings.start.as_deref() {
            Some("fail") => Err(PluginError::new("the token was refused")),
            Some("flaky")
                if self.log.count(&format!("start {}", self.id)) <= self.settings.fails =>
            {
                let failed = PluginError::transient("the app did not answer yet");
                let retry_after = self
                    .settings
                    .retry_after_secs
                    .map(Duration::from_secs)
                    .or(self.settings.retry_after_ms.map(Duration::from_millis));
                Err(match retry_after {
                    Some(wait) => failed.with_retry_after(wait),
                    None => failed,
                })
            }
            Some("hang") => std::future::pending().await,
            Some("panic") => panic!("the token store fell over"),
            // Returns once two starts have begun, so it finishes only when
            // the host starts instances at once.
            Some("meet") => {
                while self.log.count("start ") < 2 {
                    tokio::time::sleep(Duration::from_millis(1)).await;
                }
                Ok(Started {
                    instance_key: self.settings.key.clone(),
                })
            }
            _ => Ok(Started {
                instance_key: self.settings.key.clone(),
            }),
        }
    }

    async fn run_background(
        &self,
        host: HostHandle,
        stop: CancellationToken,
    ) -> Result<(), PluginError> {
        if self.settings.background.is_none() {
            return Ok(());
        }
        self.log.push(format!("background {}", self.id));
        self.log.received(format!("background {}", self.id), &host);
        let attempt = self.log.count(&format!("background {}", self.id));
        match self.settings.background.as_deref() {
            Some("fail") => {
                if let Some(&secs) = self.settings.fail_after.get(attempt - 1) {
                    tokio::time::sleep(Duration::from_secs(secs)).await;
                }
                return Err(PluginError::new("the socket was refused"));
            }
            Some("panic") => panic!("the socket loop fell over"),
            Some("return") => return Ok(()),
            Some("fail_then_return") if attempt == 1 => {
                return Err(PluginError::new("the socket was refused"));
            }
            Some("fail_then_return") => return Ok(()),
            Some("spawn") => {
                let log = Arc::clone(&self.log);
                host.spawn(Box::pin(async move {
                    log.release.cancelled().await;
                    log.push(format!("spawned task {attempt} finished"));
                }));
                return Err(PluginError::new("the socket was refused"));
            }
            _ => {}
        }
        host.set_status(ReportedStatus::Running, None);
        stop.cancelled().await;
        Ok(())
    }

    fn tool_catalog(&self) -> Vec<ToolSpec> {
        self.settings.panics("tool_catalog");
        self.log.push(format!("tool_catalog {}", self.id));
        let settings = &self.settings;
        [
            (&settings.tools, Audience::Others),
            (&settings.own, Audience::Own),
        ]
        .into_iter()
        .flat_map(|(names, audience)| {
            names.iter().map(move |name| ToolSpec {
                name: name.clone(),
                description: format!("{name} from {}", self.id),
                parameters: serde_json::json!({"type": "object"}),
                audience,
            })
        })
        .collect()
    }

    fn name(&self) -> Option<InstanceName> {
        self.settings.panics("name");
        self.name.clone()
    }

    fn routes(&self) -> Vec<RouteSpec> {
        self.settings.panics("routes");
        self.log.push(format!("routes {}", self.id));
        self.settings
            .routes
            .iter()
            .map(|route| {
                let method = match route.method.as_str() {
                    "POST" => HttpMethod::Post,
                    other => panic!("no method {other}"),
                };
                RouteSpec::new(method, route.path.clone())
            })
            .collect()
    }

    async fn handle_http(
        &self,
        host: HostHandle,
        request: HttpRequest,
    ) -> Result<HttpResponse, PluginError> {
        self.log.push(format!(
            "http {} {} {}",
            self.id, request.method, request.path
        ));
        self.log.received(format!("http {}", self.id), &host);
        let gate = self.log.gate.clone();
        match request.path.split('/').next().unwrap_or_default() {
            "fails" => return Err(PluginError::new("the upstream refused")),
            "panics" => panic!("the probe panicked in handle_http"),
            "hangs" => std::future::pending().await,
            "holds" => gate.cancelled().await,
            "bad-status" => return Ok(HttpResponse::status(1000)),
            "switching" => return Ok(HttpResponse::status(101)),
            "bad-header" => {
                return Ok(HttpResponse {
                    headers: vec![("bad header".to_owned(), b"x".to_vec())],
                    ..HttpResponse::status(200)
                });
            }
            _ => {}
        }
        let echo = serde_json::json!({
            "plugin": self.id,
            "method": request.method.as_str(),
            "path": request.path,
            "query": request.query,
            "probe": request
                .headers
                .iter()
                .find(|(name, _)| name == "x-probe")
                .map(|(_, value)| String::from_utf8_lossy(value)),
            "body": String::from_utf8_lossy(&request.body),
        });
        Ok(HttpResponse {
            status: 200,
            headers: vec![("content-type".to_owned(), b"application/json".to_vec())],
            body: echo.to_string().into_bytes(),
        })
    }

    async fn begin_run(
        &self,
        host: HostHandle,
        run: RunInfo,
    ) -> Result<Arc<dyn RunScope>, PluginError> {
        self.log
            .push(format!("begin_run {} for {}", self.id, run.run_id));
        self.log.received(format!("begin_run {}", self.id), &host);
        match self.settings.begin.as_deref() {
            Some("fail") => Err(PluginError::new("no budget")),
            Some("hang") => std::future::pending().await,
            _ => Ok(Arc::new(ProbeScope {
                id: self.id.clone(),
                run: Some(run.run_id),
                guidance: self.settings.guidance.clone(),
                guidance_panics: self.settings.panics.iter().any(|call| call == "guidance"),
                log: Arc::clone(&self.log),
            })),
        }
    }
}

/// A probe scope, which logs under `id`.
struct ProbeScope {
    id: String,
    /// The run `begin_run` began it for.
    run: Option<RunId>,
    guidance: Option<String>,
    guidance_panics: bool,
    log: Arc<Log>,
}

#[async_trait]
impl RunScope for ProbeScope {
    async fn call_tool(&self, call: ToolCall) -> Result<serde_json::Value, ToolFailure> {
        self.log.push(format!("call {} {}", self.id, call.name));
        if call.name.ends_with("_fails") {
            return Err(ToolFailure::new("the channel was not found"));
        }
        if call.name.ends_with("_hangs") {
            std::future::pending::<()>().await;
        }
        if call.name.ends_with("_panics") {
            panic!("the probe panicked in call_tool");
        }
        if call.name.ends_with("_holds") {
            self.log.hold.cancelled().await;
            self.log.push(format!("returned {} {}", self.id, call.name));
        }
        Ok(serde_json::json!({"echo": call.args, "run": self.run}))
    }

    fn guidance(&self) -> Option<String> {
        if self.guidance_panics {
            panic!("the probe panicked in guidance");
        }
        self.guidance.clone()
    }
}

/// A scope a test hands to `start_run` or `begin_runs` as the starting
/// instance's own.
fn own_scope(log: &Arc<Log>, guidance: Option<&str>) -> Arc<dyn RunScope> {
    Arc::new(ProbeScope {
        id: "own".to_owned(),
        run: None,
        guidance: guidance.map(str::to_owned),
        guidance_panics: false,
        log: Arc::clone(log),
    })
}

fn entry(id: Option<&str>, settings: serde_json::Value) -> PluginConfig {
    entry_of("probe", id, settings)
}

/// An entry of plugin `name`.
fn entry_of(name: &str, id: Option<&str>, settings: serde_json::Value) -> PluginConfig {
    PluginConfig::new(
        name,
        id.map(|id| PluginId::new(id).unwrap()),
        PluginSettings::from(settings.as_object().cloned().unwrap_or_default()),
    )
    .unwrap()
}

fn agent(name: &str, plugins: Vec<PluginConfig>) -> Config {
    Config {
        agent: AgentConfig {
            name: name.to_owned(),
            ..AgentConfig::default()
        },
        plugins,
        ..Config::default()
    }
}

type RunPrompts = Arc<Mutex<Vec<Option<String>>>>;

struct Harness {
    host: PluginHost,
    log: Arc<Log>,
    shutdown: CancellationToken,
    tracker: Arc<ActiveRequestTracker>,
    runtime: Arc<AgentRuntime>,
    /// The run prompt of each run the answering runtime streamed.
    run_prompts: RunPrompts,
    records: Arc<dyn aura::session_store::RecordStore>,
}

/// Streams `inner`, recording the run prompt of each stream.
struct Prompted {
    inner: MockAgent,
    run_prompts: RunPrompts,
}

#[async_trait]
impl aura::StreamingAgent for Prompted {
    fn get_provider_info(&self) -> (&str, &str) {
        self.inner.get_provider_info()
    }

    fn run_id(&self) -> RunId {
        self.inner.run_id()
    }

    async fn stream(
        &self,
        query: &str,
        chat_history: Vec<aura::Message>,
        options: RunOptions,
        request_id: &str,
    ) -> AgentRun {
        self.run_prompts
            .lock()
            .unwrap()
            .push(options.run_prompt().map(str::to_owned));
        self.inner
            .stream(query, chat_history, options, request_id)
            .await
    }

    async fn cancel_and_close_mcp(&self, request_id: &str, reason: &str) -> usize {
        self.inner.cancel_and_close_mcp(request_id, reason).await
    }
}

/// A runtime whose every run answers `hi`, and the run prompts it streamed.
fn answering_runtime(configs: &[Config]) -> (Arc<AgentRuntime>, RunPrompts) {
    answering_runtime_over(configs, RuntimeStores::in_memory())
}

fn answering_runtime_over(
    configs: &[Config],
    stores: RuntimeStores,
) -> (Arc<AgentRuntime>, RunPrompts) {
    let run_prompts = RunPrompts::default();
    let recorded = Arc::clone(&run_prompts);
    let runtime = Arc::new(AgentRuntime::over_agents(
        Arc::new(configs.to_vec()),
        None,
        stores,
        move |_, run| {
            let final_item = Ok(StreamItem::Final(aura::FinalResponseInfo {
                content: "hi".to_owned(),
                usage: rig::completion::Usage::new(),
                cache_usage: None,
            }));
            let agent =
                MockAgent::scripted(vec![Step::item(items::text("hi")), Step::item(final_item)])
                    .for_run(run)
                    .with_run_context();
            Ok(AgentForRun {
                agent: Arc::new(Prompted {
                    inner: agent,
                    run_prompts: Arc::clone(&recorded),
                }),
                attribution: EmittingAgent::single_agent(),
            })
        },
    ));
    (runtime, run_prompts)
}

/// A runtime whose every run ends once `gate` is notified.
fn gated_runtime(configs: &[Config], gate: Arc<Notify>) -> Arc<AgentRuntime> {
    gated_runtime_over(configs, gate, RuntimeStores::in_memory())
}

fn gated_runtime_over(
    configs: &[Config],
    gate: Arc<Notify>,
    stores: RuntimeStores,
) -> Arc<AgentRuntime> {
    Arc::new(AgentRuntime::over_agents(
        Arc::new(configs.to_vec()),
        None,
        stores,
        move |_, run| {
            let gate = Arc::clone(&gate);
            let agent = MockAgent::scripted(vec![Step::effect(move |_| {
                let gate = Arc::clone(&gate);
                async move { gate.notified().await }
            })])
            .for_run(run)
            .with_run_context();
            Ok(AgentForRun {
                agent: Arc::new(agent),
                attribution: EmittingAgent::single_agent(),
            })
        },
    ))
}

/// A runtime whose every run streams nothing until it is cancelled.
fn until_cancelled_runtime(configs: &[Config]) -> Arc<AgentRuntime> {
    Arc::new(AgentRuntime::over_agents(
        Arc::new(configs.to_vec()),
        None,
        RuntimeStores::in_memory(),
        |_, run| {
            let agent = MockAgent::scripted(vec![Step::effect(|_| async {
                let run = aura::run_context::current_run().expect("the run's context");
                run.cancel_token().cancelled().await;
            })])
            .for_run(run)
            .with_run_context();
            Ok(AgentForRun {
                agent: Arc::new(agent),
                attribution: EmittingAgent::single_agent(),
            })
        },
    ))
}

/// A runtime whose every run streams nothing and never notices a stop.
fn stalled_runtime(configs: &[Config]) -> Arc<AgentRuntime> {
    Arc::new(AgentRuntime::over_agents(
        Arc::new(configs.to_vec()),
        None,
        RuntimeStores::in_memory(),
        |_, run| {
            Ok(AgentForRun {
                agent: Arc::new(MockAgent::pending().for_run(run).with_run_context()),
                attribution: EmittingAgent::single_agent(),
            })
        },
    ))
}

async fn start(configs: Vec<Config>) -> Result<Harness, PluginStartupError> {
    let (runtime, run_prompts) = answering_runtime(&configs);
    let mut h = start_over(configs, runtime).await?;
    h.run_prompts = run_prompts;
    Ok(h)
}

async fn start_over(
    configs: Vec<Config>,
    runtime: Arc<AgentRuntime>,
) -> Result<Harness, PluginStartupError> {
    start_mounted(configs, runtime, Mounting::default()).await
}

/// How a test host on the server mounts routes, the server's streaming
/// timeout, and the session store the host shares with other hosts.
#[derive(Default)]
struct Mounting {
    plugin_listener: bool,
    streaming_timeout: Option<Duration>,
    store: Option<Arc<dyn SessionStore>>,
}

async fn start_mounted(
    configs: Vec<Config>,
    runtime: Arc<AgentRuntime>,
    mounting: Mounting,
) -> Result<Harness, PluginStartupError> {
    let log = Arc::new(Log::default());
    let shutdown = CancellationToken::new();
    let tracker = Arc::new(ActiveRequestTracker::new());
    let routes = RouteDeps {
        plugin_listener: mounting.plugin_listener,
    };
    let store = mounting
        .store
        .unwrap_or_else(|| Arc::new(InMemorySessionStore::new()));
    let records = store.records();
    let host = PluginHost::start_with_plugins(
        ["probe", "twin"]
            .map(|name| -> Box<dyn Plugin> {
                Box::new(Probe {
                    name,
                    log: Arc::clone(&log),
                })
            })
            .into(),
        &configs,
        HostDeps {
            runtime: Arc::clone(&runtime),
            records: Arc::clone(&records),
            bus: store.bus(),
            shutdown: shutdown.clone(),
            tracker: Arc::clone(&tracker),
            streaming_timeout: mounting.streaming_timeout,
        },
        routes,
    )
    .await?;
    Ok(Harness {
        host,
        log,
        shutdown,
        tracker,
        runtime,
        run_prompts: RunPrompts::default(),
        records,
    })
}

async fn eventually(what: &str, mut check: impl FnMut() -> bool) {
    tokio::time::timeout(Duration::from_secs(10), async {
        while !check() {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .unwrap_or_else(|_| panic!("timed out waiting until {what}"));
}

fn error_of(started: Result<Harness, PluginStartupError>) -> String {
    match started {
        Ok(_) => panic!("startup was expected to fail"),
        Err(error) => error.to_string(),
    }
}

// ---------------------------------------------------------------------------
// Startup
// ---------------------------------------------------------------------------

#[tokio::test]
async fn an_unknown_plugin_or_invalid_settings_fail_startup() {
    let mut unknown = entry(None, serde_json::json!({}));
    unknown.name = "tickets".to_owned();
    let error = error_of(start(vec![agent("a", vec![unknown])]).await);
    assert_eq!(
        error,
        "agent 'a': plugin `tickets` is not compiled into this build"
    );

    let invalid = entry(None, serde_json::json!({"bogus": 1}));
    let error = error_of(start(vec![agent("a", vec![invalid])]).await);
    assert!(
        error.starts_with("agent 'a': plugin `probe`: unknown field"),
        "{error}"
    );
}

#[tokio::test]
async fn a_failed_start_fails_startup() {
    let failing = serde_json::json!({"start": "fail", "tools": ["probe_tool"]});
    let error = error_of(start(vec![agent("a", vec![entry(None, failing)])]).await);
    assert_eq!(
        error,
        "agent 'a': plugin `probe` failed to start: the token was refused"
    );
}

#[tokio::test]
async fn a_start_that_panics_reports_the_panic() {
    let error = error_of(
        start(vec![agent(
            "a",
            vec![entry(None, serde_json::json!({"start": "panic"}))],
        )])
        .await,
    );
    assert_eq!(
        error,
        "agent 'a': plugin `probe` failed to start: start panicked: the token store fell over"
    );
}

#[tokio::test(start_paused = true)]
async fn a_start_that_hangs_times_out_after_the_servers_budget() {
    let began = tokio::time::Instant::now();
    let error = error_of(
        start(vec![agent(
            "a",
            vec![entry(None, serde_json::json!({"start": "hang"}))],
        )])
        .await,
    );
    let waited = began.elapsed();
    assert!(
        (Duration::from_secs(60)..Duration::from_secs(61)).contains(&waited),
        "{waited:?}"
    );
    assert_eq!(
        error,
        "agent 'a': plugin `probe` failed to start: start timed out after 60 s"
    );
}

#[tokio::test(start_paused = true)]
async fn a_transient_start_failure_is_retried_with_a_doubling_backoff() {
    let h = start(vec![agent(
        "a",
        vec![entry(
            None,
            serde_json::json!({"start": "flaky", "fails": 2, "key": "A1"}),
        )],
    )])
    .await
    .unwrap();

    let gaps = h.log.gaps("start probe");
    let first = instance::START_BACKOFF;
    assert_eq!(gaps.len(), 2);
    assert!((first..=first * 2).contains(&gaps[0]), "{gaps:?}");
    assert!((first * 2..=first * 4).contains(&gaps[1]), "{gaps:?}");
    let [row] = h.host.health().try_into().unwrap();
    assert_eq!(row.status, PluginStatus::Running);
}

#[tokio::test(start_paused = true)]
async fn a_failures_retry_after_sets_the_wait_and_one_past_the_deadline_ends_the_retries() {
    let began = tokio::time::Instant::now();
    let h = start(vec![agent(
        "a",
        vec![entry(
            None,
            serde_json::json!({"start": "flaky", "fails": 1, "retry_after_secs": 5}),
        )],
    )])
    .await
    .unwrap();
    assert_eq!(h.log.count("start probe"), 2);
    assert_eq!(began.elapsed(), Duration::from_secs(5));

    let began = tokio::time::Instant::now();
    let error = error_of(
        start(vec![agent(
            "a",
            vec![entry(
                None,
                serde_json::json!({"start": "flaky", "fails": 1, "retry_after_secs": 120}),
            )],
        )])
        .await,
    );
    assert_eq!(began.elapsed(), Duration::ZERO);
    assert_eq!(
        error,
        "agent 'a': plugin `probe` failed to start: the app did not answer yet"
    );
}

#[tokio::test(start_paused = true)]
async fn a_retry_after_under_the_first_backoff_waits_the_first_backoff() {
    let began = tokio::time::Instant::now();
    let h = start(vec![agent(
        "a",
        vec![entry(
            None,
            serde_json::json!({"start": "flaky", "fails": 2, "retry_after_ms": 100}),
        )],
    )])
    .await
    .unwrap();

    assert_eq!(h.log.count("start probe"), 3);
    assert_eq!(began.elapsed(), instance::START_BACKOFF * 2);
}

/// A start one at a time would leave the first `meet` waiting out its whole
/// budget for the second.
#[tokio::test(start_paused = true)]
async fn instances_start_at_once() {
    let began = tokio::time::Instant::now();
    let meet = serde_json::json!({"start": "meet"});
    let h = start(vec![
        agent("a", vec![entry(None, meet.clone())]),
        agent("b", vec![entry(None, meet)]),
    ])
    .await
    .unwrap();

    let waited = began.elapsed();
    assert!(waited < Duration::from_secs(1), "{waited:?}");
    assert!(
        h.host
            .health()
            .iter()
            .all(|row| row.status == PluginStatus::Running)
    );
}

#[tokio::test]
async fn a_panic_while_configuring_an_instance_fails_startup_with_its_message() {
    for call in ["configure", "tool_catalog", "name"] {
        let panics = serde_json::json!({"background": "hold", "panics": [call]});
        let error = error_of(start(vec![agent("a", vec![entry(None, panics)])]).await);
        assert_eq!(
            error,
            format!("agent 'a': plugin `probe`: {call} panicked: the probe panicked in {call}")
        );
    }
}

#[tokio::test]
async fn the_host_reads_each_catalog_once_before_start() {
    let h = start(vec![agent(
        "a",
        vec![entry(None, serde_json::json!({"tools": ["probe_search"]}))],
    )])
    .await
    .unwrap();
    let shared = h.host.shared.as_ref().unwrap();
    for _ in 0..2 {
        let run_id = RunId::mint();
        let run = shared
            .begin_runs("a", http_run(run_id), None)
            .await
            .unwrap();
        assert_eq!(tool_names(&run, run_id).len(), 1);
    }
    assert_eq!(h.host.tool_overviews("a").len(), 1);

    let calls = h.log.calls();
    assert_eq!(h.log.count("tool_catalog"), 1, "{calls:?}");
    let at = |prefix: &str| {
        calls
            .iter()
            .position(|call| call.starts_with(prefix))
            .unwrap_or_else(|| panic!("no {prefix} in {calls:?}"))
    };
    assert!(at("tool_catalog probe") < at("start probe"), "{calls:?}");
}

#[tokio::test]
async fn instance_keys_outside_the_set_or_claimed_twice_fail_startup() {
    let bad = serde_json::json!({"key": "app/1"});
    let error = error_of(start(vec![agent("a", vec![entry(None, bad)])]).await);
    assert!(error.contains("the instance key `app/1`"), "{error}");

    let shared = serde_json::json!({"key": "A123"});
    let error = error_of(
        start(vec![
            agent("a", vec![entry(None, shared.clone())]),
            agent("b", vec![entry(None, shared)]),
        ])
        .await,
    );
    assert_eq!(
        error,
        "plugins `probe` on agent 'a' and `probe` on agent 'b' both serve the app with \
         instance key `A123`"
    );
}

/// A `.` in a key would let it take the keyless identity of another
/// instance, `{entry id}.{agent uuid}`.
#[tokio::test]
async fn an_instance_key_past_its_length_or_with_a_dot_fails_startup() {
    let long = "k".repeat(129);
    for key in ["", long.as_str(), "app.1"] {
        let keyed = serde_json::json!({ "key": key });
        let error = error_of(start(vec![agent("a", vec![entry(None, keyed)])]).await);
        assert!(
            error.contains(&format!("the instance key `{key}`")),
            "{key}: {error}"
        );
    }

    let keyed = serde_json::json!({ "key": "k".repeat(128) });
    let started = start(vec![agent("a", vec![entry(None, keyed)])]).await;
    assert!(started.is_ok(), "a 128-byte key starts");
}

#[tokio::test]
async fn instances_of_different_plugins_may_share_a_key_and_an_entry_id() {
    let keyed =
        |plugin: &str, id: Option<&str>| entry_of(plugin, id, serde_json::json!({"key": "A123"}));

    for configs in [
        vec![agent("a", vec![keyed("probe", None), keyed("twin", None)])],
        vec![
            agent("a", vec![keyed("probe", Some("chat"))]),
            agent("b", vec![keyed("twin", Some("chat"))]),
        ],
    ] {
        let h = start(configs).await.unwrap();
        assert_eq!(h.host.health().len(), 2);
        assert!(
            h.host
                .health()
                .iter()
                .all(|row| row.status == PluginStatus::Running)
        );
    }
}

#[tokio::test]
async fn an_instance_serves_under_a_name_of_its_own() {
    let store: Arc<dyn SessionStore> = Arc::new(InMemorySessionStore::new());
    let configs = vec![agent(
        "a",
        vec![entry(
            None,
            serde_json::json!({
                "background": "hold",
                "key": "A1",
                "name": "acme.bot",
                "code": "sha256:1",
                "routes": [{"method": "POST", "path": "hello"}],
            }),
        )],
    )];
    let (runtime, _) = answering_runtime(&configs);
    let mounting = Mounting {
        store: Some(Arc::clone(&store)),
        ..Mounting::default()
    };
    let h = start_mounted(configs, runtime, mounting).await.unwrap();
    eventually("the background work ran", || h.log.count("background") == 1).await;
    let host = h.log.host();

    assert_eq!(host.session("C1").id().as_str(), "acme.bot:A1:C1");
    host.kv()
        .put("k", b"named".to_vec(), Duration::from_secs(3600))
        .await
        .unwrap();
    assert_eq!(
        store
            .records()
            .get("plugin/acme.bot/A1/kv", "k")
            .await
            .unwrap(),
        Some(b"named".to_vec())
    );
    let [row] = h.host.health().try_into().unwrap();
    assert_eq!(
        (row.id.as_str(), row.plugin.as_str()),
        ("probe", "acme.bot")
    );
    let [overview] = h.host.overviews("a").try_into().unwrap();
    assert_eq!(overview.plugin, "acme.bot");

    let named = call(
        h.host.api_router(),
        "POST",
        "/plugins/acme.bot/A1/hello",
        Vec::new(),
    );
    assert_eq!(named.await.0, axum::http::StatusCode::OK);
    let plain = call(
        h.host.api_router(),
        "POST",
        "/plugins/probe/A1/hello",
        Vec::new(),
    );
    assert_eq!(plain.await.0, axum::http::StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn a_chat_session_under_any_instances_name_is_reserved() {
    let named = serde_json::json!({"name": "acme.bot", "code": "sha256:1"});
    let h = start(vec![agent("a", vec![entry(None, named)])])
        .await
        .unwrap();

    for (session_id, prefix) in [
        ("acme.bot:A1:C1", Some("acme.bot:")),
        ("acme.bot:", Some("acme.bot:")),
        ("probe:A1:C1", Some("probe:")),
        ("twin:A1", Some("twin:")),
        ("acme.botany:A1", None),
        ("acme.bot", Some("acme.bot:")),
    ] {
        assert_eq!(
            h.host.reserved_prefix(&session(session_id)).as_deref(),
            prefix,
            "{session_id}"
        );
    }
}

#[tokio::test]
async fn instances_under_one_name_must_run_one_code() {
    let named =
        |code: &str, key: &str| serde_json::json!({"name": "acme.bot", "code": code, "key": key});

    let error = error_of(
        start(vec![
            agent("a", vec![entry(Some("bot"), named("sha256:1", "A1"))]),
            agent("b", vec![entry(Some("hook"), named("sha256:2", "A2"))]),
        ])
        .await,
    );
    assert_eq!(
        error,
        "plugins `bot` on agent 'a' and `hook` on agent 'b' run different code under the name \
         `acme.bot`; run one build under each name"
    );

    let h = start(vec![
        agent("a", vec![entry(Some("bot"), named("sha256:1", "A1"))]),
        agent("b", vec![entry(Some("bot"), named("sha256:1", "A2"))]),
    ])
    .await
    .unwrap();
    assert!(
        h.host
            .health()
            .iter()
            .all(|row| row.status == PluginStatus::Running && row.plugin == "acme.bot")
    );

    let error = error_of(
        start(vec![
            agent("a", vec![entry(Some("bot"), named("sha256:1", "A1"))]),
            agent("b", vec![entry(Some("bot"), named("sha256:1", "A1"))]),
        ])
        .await,
    );
    assert_eq!(
        error,
        "plugins `bot` on agent 'a' and `bot` on agent 'b' both serve the app with instance \
         key `A1`"
    );

    let bare = entry(None, serde_json::json!({"name": "probe"}));
    let error = error_of(start(vec![agent("a", vec![bare])]).await);
    assert!(
        error.contains("the name `probe` is not two parts"),
        "{error}"
    );
}

#[tokio::test]
async fn two_entries_registering_one_tool_fail_startup() {
    let tools = serde_json::json!({"tools": ["shared_tool"]});
    let error = error_of(
        start(vec![agent(
            "a",
            vec![entry(None, tools.clone()), entry(Some("second"), tools)],
        )])
        .await,
    );
    assert_eq!(
        error,
        "agent 'a': plugins `probe` and `second` both register the tool `shared_tool`"
    );
}

#[tokio::test]
async fn statuses_rows_and_tools_describe_each_instance() {
    let h = start(vec![agent(
        "a",
        vec![
            entry(None, serde_json::json!({"own": ["probe_post"]})),
            entry(
                Some("held"),
                serde_json::json!({"background": "hold", "key": "A1"}),
            ),
        ],
    )])
    .await
    .unwrap();
    eventually("the background work reports running", || {
        h.log.count("background held") == 1
    })
    .await;

    let health = serde_json::to_value(h.host.health()).unwrap();
    assert_eq!(
        health,
        serde_json::json!([
            {"agent": "a", "id": "probe", "plugin": "probe", "status": "running"},
            {"agent": "a", "id": "held", "plugin": "probe", "status": "running"},
        ])
    );
    assert_eq!(h.host.overviews("a").len(), 2);
    assert!(h.host.overviews("b").is_empty());
    let tools = h.host.tool_overviews("a");
    assert_eq!(tools[0].name, "probe_post");
    assert_eq!(
        tools[0].description.as_deref(),
        Some("probe_post from probe")
    );
}

fn secs(secs: u64) -> Duration {
    Duration::from_secs(secs)
}

/// Lets spawned tasks run without moving the paused clock.
async fn settle() {
    for _ in 0..50 {
        tokio::task::yield_now().await;
    }
}

#[tokio::test(start_paused = true)]
async fn failing_background_work_restarts_with_backoff_and_reports_degraded() {
    let h = start(vec![agent(
        "a",
        vec![entry(None, serde_json::json!({"background": "fail"}))],
    )])
    .await
    .unwrap();
    settle().await;
    assert_eq!(h.log.count("background"), 1);
    let row = &h.host.health()[0];
    assert_eq!(row.status, PluginStatus::Degraded);
    assert_eq!(row.reason.as_deref(), Some("the socket was refused"));

    tokio::time::sleep(Duration::from_millis(6_500)).await;
    settle().await;
    let gaps = h.log.gaps("background");
    assert_eq!(gaps.len(), 2, "{gaps:?}");
    assert!((secs(1)..=secs(2)).contains(&gaps[0]), "{gaps:?}");
    assert!((secs(2)..=secs(4)).contains(&gaps[1]), "{gaps:?}");

    h.shutdown.cancel();
    tokio::time::sleep(Duration::from_secs(120)).await;
    settle().await;
    assert_eq!(
        h.log.count("background"),
        3,
        "nothing restarts after shutdown"
    );
    let hosts = h.log.hosts_of("background");
    assert!(
        hosts.iter().all(|host| Arc::ptr_eq(host, &hosts[0])),
        "every restart gets the same host"
    );
}

#[tokio::test(start_paused = true)]
async fn background_work_that_panics_restarts_and_reports_degraded() {
    let h = start(vec![agent(
        "a",
        vec![entry(None, serde_json::json!({"background": "panic"}))],
    )])
    .await
    .unwrap();
    settle().await;
    assert_eq!(h.log.count("background"), 1);
    let row = &h.host.health()[0];
    assert_eq!(row.status, PluginStatus::Degraded);
    assert_eq!(
        row.reason.as_deref(),
        Some("the background work panicked: the socket loop fell over")
    );

    tokio::time::sleep(Duration::from_millis(2_500)).await;
    settle().await;
    assert_eq!(h.log.count("background"), 2, "restarted within 2 s");
    let hosts = h.log.hosts_of("background");
    assert!(
        Arc::ptr_eq(&hosts[0], &hosts[1]),
        "the restart gets the same host"
    );
}

#[tokio::test(start_paused = true)]
async fn background_work_that_returns_ok_ends_and_reports_running() {
    let h = start(vec![agent(
        "a",
        vec![entry(None, serde_json::json!({"background": "return"}))],
    )])
    .await
    .unwrap();
    let row = &h.host.health()[0];
    assert_eq!(
        row.status,
        PluginStatus::Running,
        "running once startup ends"
    );

    tokio::time::sleep(Duration::from_secs(120)).await;
    settle().await;
    assert_eq!(h.log.count("background"), 1, "never restarted");
    assert_eq!(h.host.health()[0].status, PluginStatus::Running);
}

#[tokio::test(start_paused = true)]
async fn background_work_that_returns_ok_after_a_failure_reports_running() {
    let h = start(vec![agent(
        "a",
        vec![entry(
            None,
            serde_json::json!({"background": "fail_then_return"}),
        )],
    )])
    .await
    .unwrap();
    settle().await;
    assert_eq!(h.host.health()[0].status, PluginStatus::Degraded);

    tokio::time::sleep(Duration::from_millis(2_500)).await;
    settle().await;
    assert_eq!(h.log.count("background"), 2);
    let row = &h.host.health()[0];
    assert_eq!(row.status, PluginStatus::Running);
    assert_eq!(row.reason, None);
}

#[tokio::test(start_paused = true)]
async fn the_background_backoff_starts_over_after_work_that_ran_a_minute() {
    let h = start(vec![agent(
        "a",
        vec![entry(
            None,
            serde_json::json!({"background": "fail", "fail_after": [0, 0, 60]}),
        )],
    )])
    .await
    .unwrap();
    settle().await;
    tokio::time::sleep(Duration::from_secs(70)).await;
    settle().await;
    let gaps = h.log.gaps("background");
    assert!(gaps.len() >= 3, "{gaps:?}");
    assert!(
        (secs(61)..=secs(62)).contains(&gaps[2]),
        "restarted 1 to 2 s after the stable work failed, not 4 to 8 s: {gaps:?}"
    );
}

#[tokio::test(start_paused = true)]
async fn the_background_backoff_stops_doubling_at_a_minute() {
    let h = start(vec![agent(
        "a",
        vec![entry(None, serde_json::json!({"background": "fail"}))],
    )])
    .await
    .unwrap();
    settle().await;
    tokio::time::sleep(Duration::from_secs(300)).await;
    settle().await;
    let gaps = h.log.gaps("background");
    assert!(gaps.len() >= 8, "{gaps:?}");
    for (step, gap) in gaps.iter().take(5).enumerate() {
        let wait = secs(1 << step);
        assert!((wait..=wait * 2).contains(gap), "doubles: {gaps:?}");
    }
    assert!(
        gaps[5..]
            .iter()
            .all(|gap| (secs(30)..=secs(60)).contains(gap)),
        "stays under 60 s: {gaps:?}"
    );
}

#[tokio::test(start_paused = true)]
async fn tasks_spawned_by_background_work_keep_running_across_its_restart() {
    let h = start(vec![agent(
        "a",
        vec![entry(None, serde_json::json!({"background": "spawn"}))],
    )])
    .await
    .unwrap();
    settle().await;
    tokio::time::sleep(Duration::from_millis(2_500)).await;
    settle().await;
    assert_eq!(h.log.count("background"), 2, "restarted within 2 s");
    assert_eq!(h.log.count("spawned task"), 0);

    h.log.release.cancel();
    settle().await;
    assert_eq!(
        h.log.count("spawned task 1 finished"),
        1,
        "the first attempt's task outlived the restart"
    );
    assert_eq!(h.log.count("spawned task 2 finished"), 1);
}

#[tokio::test]
async fn spawned_tasks_hold_the_drain_and_kv_is_namespaced() {
    let h = start(vec![agent(
        "a",
        vec![
            entry(None, serde_json::json!({"background": "hold", "key": "A1"})),
            entry(Some("keyless"), serde_json::json!({"background": "hold"})),
        ],
    )])
    .await
    .unwrap();
    eventually("the background work ran", || h.log.count("background") == 2).await;
    let host = h.log.hosts_of("background probe").pop().unwrap();
    let keyless = h.log.hosts_of("background keyless").pop().unwrap();

    let minute = Duration::from_secs(60);
    assert!(
        host.kv()
            .put_if_absent("seen", Vec::new(), minute)
            .await
            .unwrap()
    );
    assert!(
        !host
            .kv()
            .put_if_absent("seen", Vec::new(), minute)
            .await
            .unwrap()
    );
    assert!(
        keyless
            .kv()
            .put_if_absent("seen", Vec::new(), minute)
            .await
            .unwrap()
    );
    let agent = state::agent_uuid("a");
    for namespace in [
        "plugin/probe/A1".to_owned(),
        format!("plugin/probe/keyless.{agent}"),
    ] {
        let stored = h
            .records
            .get(&state::kv_namespace(&namespace), "seen")
            .await
            .unwrap();
        assert!(stored.is_some(), "nothing stored under {namespace}");
    }

    let gate = Arc::new(tokio::sync::Notify::new());
    let opened = Arc::clone(&gate);
    host.spawn(Box::pin(async move { opened.notified().await }));
    let drained = {
        let tracker = Arc::clone(&h.tracker);
        tokio::spawn(async move { tracker.wait_for_drain().await })
    };
    tokio::time::sleep(Duration::from_millis(20)).await;
    assert!(!drained.is_finished(), "the spawned task counts");
    gate.notify_one();
    tokio::time::timeout(Duration::from_secs(5), drained)
        .await
        .unwrap()
        .unwrap();

    let plugin_token = host.shutdown();
    plugin_token.cancel();
    assert!(
        !h.shutdown.is_cancelled(),
        "a plugin cannot shut the server down"
    );
    h.shutdown.cancel();
    assert!(host.shutdown().is_cancelled());
}

/// A store whose every call waits forever.
struct HangingStore;

#[tokio::test(start_paused = true)]
async fn a_key_value_call_gives_up_on_a_store_that_does_not_answer() {
    let kv = aura_plugin::PluginKv::new(
        Arc::new(state::SessionStoreRecords(Arc::new(HangingStore))),
        "plugin/probe/A1/kv",
    );
    let began = tokio::time::Instant::now();

    let failed = kv.get("seen").await.unwrap_err();

    assert_eq!(began.elapsed(), Duration::from_secs(5));
    assert!(
        matches!(
            &failed,
            aura_plugin::StoreError::Unavailable(reason)
                if reason == "the store did not answer within 5 s"
        ),
        "{failed:?}"
    );
}

#[async_trait]
impl aura::session_store::RecordStore for HangingStore {
    async fn put(
        &self,
        _namespace: &str,
        _key: &str,
        _value: Vec<u8>,
        _ttl: Duration,
        _group: Option<&str>,
        _expect: aura::session_store::RecordExpect,
    ) -> Result<bool, aura::session_store::SessionStoreError> {
        std::future::pending().await
    }

    async fn get(
        &self,
        _namespace: &str,
        _key: &str,
    ) -> Result<Option<Vec<u8>>, aura::session_store::SessionStoreError> {
        std::future::pending().await
    }

    async fn list(
        &self,
        _namespace: &str,
        _group: &str,
        _after: Option<&str>,
        _limit: usize,
        _max_bytes: usize,
    ) -> Result<Vec<(String, Vec<u8>)>, aura::session_store::SessionStoreError> {
        std::future::pending().await
    }

    async fn delete(
        &self,
        _namespace: &str,
        _key: &str,
    ) -> Result<bool, aura::session_store::SessionStoreError> {
        std::future::pending().await
    }
}

#[async_trait]
impl aura::session_store::EventBus for HangingStore {
    async fn publish(
        &self,
        _topic: &str,
        _payload: bytes::Bytes,
    ) -> Result<(), aura::session_store::SessionStoreError> {
        std::future::pending().await
    }

    async fn subscribe(
        &self,
        _topic: &str,
    ) -> Result<aura::session_store::Subscription, aura::session_store::SessionStoreError> {
        std::future::pending().await
    }
}

#[tokio::test(start_paused = true)]
async fn record_and_bus_calls_give_up_on_a_store_that_does_not_answer() {
    let records = PluginRecords::new(
        Arc::new(state::SessionStoreRecords(Arc::new(HangingStore))),
        "plugin/probe/A1",
    );
    let bus = PluginBus::new(
        Arc::new(state::SessionStoreBus(Arc::new(HangingStore))),
        "plugin/probe/A1",
    );
    let minute = Duration::from_secs(60);
    let calls: Vec<BoxFuture<'_, Option<aura_plugin::StoreError>>> = vec![
        Box::pin(async {
            records
                .put("ctx", "t1", Vec::new(), minute)
                .if_absent()
                .write()
                .await
                .err()
        }),
        Box::pin(async { records.list("ctx", None, 10).await.err() }),
        Box::pin(async { records.delete("t1").await.err() }),
        Box::pin(async { bus.publish("task/t1", Vec::new()).await.err() }),
        Box::pin(async { bus.subscribe("task/t1").await.err() }),
    ];

    for call in calls {
        let began = tokio::time::Instant::now();
        let failed = call.await;
        assert_eq!(began.elapsed(), Duration::from_secs(5));
        assert!(
            matches!(
                &failed,
                Some(aura_plugin::StoreError::Unavailable(reason))
                    if reason == "the store did not answer within 5 s"
            ),
            "{failed:?}"
        );
    }
}

/// An agent with the probe entries `probe` (key `A1`) and `other` (key
/// `B1`), both running background work.
fn two_keyed_entries() -> Vec<Config> {
    vec![agent(
        "a",
        vec![
            entry(None, serde_json::json!({"background": "hold", "key": "A1"})),
            entry(
                Some("other"),
                serde_json::json!({"background": "hold", "key": "B1"}),
            ),
        ],
    )]
}

/// A pod of [`two_keyed_entries`] over `store`, and the hosts of its
/// `probe` and `other` instances.
async fn pod_over(store: Arc<dyn SessionStore>) -> (Harness, HostHandle, HostHandle) {
    let configs = two_keyed_entries();
    let (runtime, _) = answering_runtime(&configs);
    let mounting = Mounting {
        store: Some(store),
        ..Mounting::default()
    };
    let h = start_mounted(configs, runtime, mounting).await.unwrap();
    eventually("the background work ran", || h.log.count("background") == 2).await;
    let probe = h.log.hosts_of("background probe").pop().unwrap();
    let other = h.log.hosts_of("background other").pop().unwrap();
    (h, probe, other)
}

async fn next_payload(subscription: &mut BoxStream<'static, Vec<u8>>) -> Vec<u8> {
    tokio::time::timeout(Duration::from_secs(5), subscription.next())
        .await
        .expect("a payload within 5 s")
        .expect("the subscription is open")
}

/// Two pods of one agent, each over its own handle to one session store:
/// an instance on one pod shares its records and topics with the same
/// instance on the other, and with no other instance.
async fn two_pods_share_an_instances_records_and_topics_and_no_other(
    first: Arc<dyn SessionStore>,
    second: Arc<dyn SessionStore>,
) {
    let (_first, first_probe, first_other) = pod_over(first).await;
    let (_second, second_probe, second_other) = pod_over(second).await;
    let minute = Duration::from_secs(60);

    assert!(
        first_probe
            .records()
            .put("ctx", "t1", b"working".to_vec(), minute)
            .if_absent()
            .write()
            .await
            .unwrap()
    );
    assert_eq!(
        second_probe.records().list("ctx", None, 10).await.unwrap(),
        RecordPage {
            records: vec![("t1".to_owned(), b"working".to_vec())],
            next: None,
        }
    );
    assert_eq!(
        second_other.records().list("ctx", None, 10).await.unwrap(),
        RecordPage::default()
    );

    let (first_records, second_records) = (first_probe.records(), second_probe.records());
    let (completed, canceled) = tokio::join!(
        first_records
            .put("ctx", "t2", b"completed".to_vec(), minute)
            .if_absent()
            .write(),
        second_records
            .put("ctx", "t2", b"canceled".to_vec(), minute)
            .if_absent()
            .write(),
    );
    let (completed, canceled) = (completed.unwrap(), canceled.unwrap());
    assert!(
        completed != canceled,
        "exactly one write to an absent key wins"
    );
    let winner: &[u8] = if completed { b"completed" } else { b"canceled" };
    let listed = first_probe.records().list("ctx", None, 10).await.unwrap();
    assert_eq!(listed.records[1], ("t2".to_owned(), winner.to_vec()));

    let mut probe_frames = second_probe.bus().subscribe("task/t1").await.unwrap();
    let mut other_frames = second_other.bus().subscribe("task/t1").await.unwrap();
    first_probe
        .bus()
        .publish("task/t1", b"frame 1".to_vec())
        .await
        .unwrap();
    first_other
        .bus()
        .publish("task/t1", b"other's frame".to_vec())
        .await
        .unwrap();

    assert_eq!(next_payload(&mut probe_frames).await, b"frame 1");
    assert_eq!(
        next_payload(&mut other_frames).await,
        b"other's frame",
        "the frame published first went to another instance's topic"
    );
}

#[tokio::test]
async fn two_pods_share_an_instances_records_and_topics_and_no_other_in_memory() {
    let store: Arc<dyn SessionStore> = Arc::new(InMemorySessionStore::new());
    two_pods_share_an_instances_records_and_topics_and_no_other(Arc::clone(&store), store).await;
}

#[cfg(feature = "integration-session-store")]
#[tokio::test]
async fn two_pods_share_an_instances_records_and_topics_and_no_other_over_redis() {
    use crate::session_store::RedisSessionStore;

    let config = aura_config::RedisSessionStoreConfig {
        url: std::env::var("AURA_TEST_REDIS_URL")
            .unwrap_or_else(|_| "redis://127.0.0.1:6379".to_owned()),
        key_prefix: format!("aura:test:{}", uuid::Uuid::new_v4()),
        connect_timeout: Duration::from_secs(5),
        task_ttl_secs: None,
        skills_ttl_secs: None,
    };
    let connect = async || {
        let store = RedisSessionStore::connect(&config)
            .await
            .expect("failed to connect to redis; is it running? (see AURA_TEST_REDIS_URL)");
        Arc::new(store) as Arc<dyn SessionStore>
    };
    two_pods_share_an_instances_records_and_topics_and_no_other(connect().await, connect().await)
        .await;
}

#[tokio::test]
async fn background_work_and_begin_run_get_the_instances_one_host() {
    let h = start(vec![agent(
        "a",
        vec![
            entry(
                None,
                serde_json::json!({"background": "hold", "key": "A1", "tools": ["probe_search"]}),
            ),
            entry(Some("quiet"), serde_json::json!({"tools": ["quiet_post"]})),
        ],
    )])
    .await
    .unwrap();
    eventually("the background work ran", || h.log.count("background") == 1).await;
    let shared = h.host.shared.as_ref().unwrap();
    for _ in 0..2 {
        shared
            .begin_runs("a", http_run(RunId::mint()), None)
            .await
            .unwrap();
    }

    let background = h.log.host();
    let begun = h.log.hosts_of("begin_run probe");
    assert_eq!(begun.len(), 2);
    assert!(begun.iter().all(|host| Arc::ptr_eq(host, &background)));

    let quiet = h.log.hosts_of("begin_run quiet");
    assert_eq!(
        quiet.len(),
        2,
        "an instance without background work has a host"
    );
    assert!(Arc::ptr_eq(&quiet[0], &quiet[1]));
    assert!(!Arc::ptr_eq(&quiet[0], &background));
    assert_eq!(quiet[0].agent().id, "a");
}

#[tokio::test]
async fn sessions_and_state_carry_the_instance_key_or_the_entry_and_agent() {
    let store: Arc<dyn SessionStore> = Arc::new(InMemorySessionStore::new());
    let configs = vec![agent(
        "a",
        vec![
            entry(None, serde_json::json!({"background": "hold", "key": "A1"})),
            entry(Some("keyless"), serde_json::json!({"background": "hold"})),
        ],
    )];
    let (runtime, _) = answering_runtime(&configs);
    let mounting = Mounting {
        store: Some(Arc::clone(&store)),
        ..Mounting::default()
    };
    let h = start_mounted(configs, runtime, mounting).await.unwrap();
    eventually("the background work ran", || h.log.count("background") == 2).await;
    let keyed = h.log.hosts_of("background probe").pop().unwrap();
    let keyless = h.log.hosts_of("background keyless").pop().unwrap();

    let agent = state::agent_uuid("a");
    assert_eq!(h.host.instance_key("a", "probe").as_deref(), Some("A1"));
    assert_eq!(h.host.instance_key("a", "keyless"), None);
    assert_eq!(
        h.host.namespace("a", "probe").as_deref(),
        Some("plugin/probe/A1")
    );
    assert_eq!(
        h.host.namespace("a", "keyless"),
        Some(format!("plugin/probe/keyless.{agent}"))
    );
    assert_eq!(h.host.namespace("a", "missing"), None);
    assert_eq!(keyed.session("C1:T1").id().as_str(), "probe:A1:C1:T1");
    assert_eq!(
        keyless.session("C1").id().as_str(),
        format!("probe:keyless.{agent}:C1")
    );
    let hour = Duration::from_secs(3600);
    keyed.kv().put("k", b"keyed".to_vec(), hour).await.unwrap();
    keyless
        .kv()
        .put("k", b"keyless".to_vec(), hour)
        .await
        .unwrap();
    let records = store.records();
    assert_eq!(
        records.get("plugin/probe/A1/kv", "k").await.unwrap(),
        Some(b"keyed".to_vec())
    );
    assert_eq!(
        records
            .get(&format!("plugin/probe/keyless.{agent}/kv"), "k")
            .await
            .unwrap(),
        Some(b"keyless".to_vec())
    );

    keyed
        .records()
        .put("g", "k", b"record".to_vec(), hour)
        .write()
        .await
        .unwrap();
    let page = keyed.records().list("g", None, 10).await.unwrap();
    assert_eq!(page.records, [("k".to_owned(), b"record".to_vec())]);
    assert_eq!(
        keyed.kv().get("k").await.unwrap(),
        Some(b"keyed".to_vec()),
        "a record never replaces a key-value entry"
    );
}

#[tokio::test]
async fn reported_statuses_show_in_health() {
    let h = start(vec![agent(
        "a",
        vec![entry(None, serde_json::json!({"background": "hold"}))],
    )])
    .await
    .unwrap();
    eventually("the background work ran", || h.log.count("background") == 1).await;
    let host = h.log.host();

    for (reported, shown) in [
        (ReportedStatus::Standby, PluginStatus::Standby),
        (ReportedStatus::Degraded, PluginStatus::Degraded),
        (ReportedStatus::Running, PluginStatus::Running),
    ] {
        host.set_status(reported, Some(format!("{reported:?}")));
        let [row] = h.host.health().try_into().unwrap();
        assert_eq!(row.status, shown);
        assert_eq!(row.reason, Some(format!("{reported:?}")));
    }
}

// ---------------------------------------------------------------------------
// Runs
// ---------------------------------------------------------------------------

fn session(id: &str) -> SessionId {
    SessionId::new(id).unwrap()
}

fn http_run(run_id: RunId) -> RunInfo {
    RunInfo {
        run_id,
        origin: RunOrigin::Chat,
    }
}

fn tool_names(run: &PluginRun, _run_id: RunId) -> Vec<(String, Option<String>)> {
    (run.run_tools)()
        .iter()
        .map(|tool| (tool.tool.name(), tool.namespace.clone()))
        .collect()
}

#[tokio::test]
async fn a_plugin_run_reads_its_events_and_its_answer() {
    let h = start(vec![agent(
        "a",
        vec![entry(
            None,
            serde_json::json!({"background": "hold", "own": ["probe_search"]}),
        )],
    )])
    .await
    .unwrap();
    eventually("the background work ran", || h.log.count("background") == 1).await;
    let host = h.log.host();
    let turn = host.await_turn(&host.session("C1")).await.unwrap();
    let mut run = RunDescription::new("where is it?");
    run.history = vec![ChatTurn::user("earlier"), ChatTurn::assistant("answer")];
    run.trace_fields = vec![
        ("channel".to_owned(), "C1".to_owned()),
        ("run.id".to_owned(), "forged".to_owned()),
    ];

    let mut handle = host.start_run(&turn, run).await.unwrap();

    let events: Vec<_> = handle.events().collect().await;
    assert!(matches!(
        events.first().map(|event| &event.payload),
        Some(aura_events::run::SessionEventPayload::Lifecycle(
            LifecycleEvent::Started { prompt, .. }
        )) if prompt == "where is it?"
    ));
    assert!(
        events
            .iter()
            .all(|event| event.run_id == Some(handle.run_id()))
    );
    assert_eq!(
        handle.outcome().await,
        RunOutcome::Completed {
            content: "hi".to_owned()
        }
    );
    assert_eq!(h.log.count("begin_run probe"), 1);
}

/// An in-memory journal that spends a sequence number on an entry it never
/// returns, just before each event `before` picks, so a subscriber meets a
/// gap there.
struct SkippingBefore {
    before: fn(&aura_events::run::SessionEventPayload) -> bool,
    inner: aura::session_store::InMemoryJournalStore,
    skipped: Mutex<Vec<(SessionId, aura_events::SequenceNumber)>>,
}

impl SkippingBefore {
    fn new(before: fn(&aura_events::run::SessionEventPayload) -> bool) -> Self {
        Self {
            before,
            inner: aura::session_store::InMemoryJournalStore::default(),
            skipped: Mutex::default(),
        }
    }
}

#[async_trait]
impl aura::session_store::JournalStore for SkippingBefore {
    async fn append(
        &self,
        session: &SessionId,
        mut expected: Option<aura_events::SequenceNumber>,
        run_id: Option<RunId>,
        at: aura_events::Timestamp,
        payload: aura_events::run::SessionEventPayload,
    ) -> Result<Arc<aura_plugin::SessionEvent>, aura::session_store::SessionStoreError> {
        if (self.before)(&payload) {
            let skipped = self
                .inner
                .append(session, expected, run_id, at, payload.clone())
                .await?;
            self.skipped
                .lock()
                .unwrap()
                .push((session.clone(), skipped.seq));
            expected = Some(skipped.seq);
        }
        self.inner
            .append(session, expected, run_id, at, payload)
            .await
    }

    async fn read(
        &self,
        session: &SessionId,
        from: aura_events::SequenceNumber,
        to: aura_events::SequenceNumber,
        limit: usize,
    ) -> Result<Vec<aura::session_store::JournalEntry>, aura::session_store::SessionStoreError>
    {
        let entries = self.inner.read(session, from, to, limit).await?;
        let skipped = self.skipped.lock().unwrap();
        Ok(entries
            .into_iter()
            .filter(|entry| match entry {
                aura::session_store::JournalEntry::Event(event) => {
                    !skipped.contains(&(session.clone(), event.seq))
                }
                aura::session_store::JournalEntry::Undecodable { .. } => true,
            })
            .collect())
    }

    async fn latest(
        &self,
        session: &SessionId,
    ) -> Result<Option<aura_events::SequenceNumber>, aura::session_store::SessionStoreError> {
        self.inner.latest(session).await
    }
}

fn is_started(payload: &aura_events::run::SessionEventPayload) -> bool {
    matches!(
        payload,
        aura_events::run::SessionEventPayload::Lifecycle(LifecycleEvent::Started { .. })
    )
}

fn is_finished(payload: &aura_events::run::SessionEventPayload) -> bool {
    matches!(
        payload,
        aura_events::run::SessionEventPayload::Lifecycle(LifecycleEvent::Finished { .. })
    )
}

/// Starts one run of an answering agent over a journal that skips an entry
/// before each event `before` picks, and returns its handle.
async fn run_over_gap(
    before: fn(&aura_events::run::SessionEventPayload) -> bool,
) -> (Harness, RunHandle) {
    let configs = vec![agent(
        "a",
        vec![entry(None, serde_json::json!({"background": "hold"}))],
    )];
    let (runtime, _) = answering_runtime_over(
        &configs,
        RuntimeStores {
            journals: Arc::new(SkippingBefore::new(before)),
            ..RuntimeStores::in_memory()
        },
    );
    let h = start_over(configs, runtime).await.unwrap();
    eventually("the background work ran", || h.log.count("background") == 1).await;
    let host = h.log.host();
    let turn = host.await_turn(&host.session("C1")).await.unwrap();
    let handle = host
        .start_run(&turn, RunDescription::new("where is it?"))
        .await
        .unwrap();
    (h, handle)
}

#[tokio::test]
async fn a_gap_before_a_runs_start_leaves_its_answer() {
    let (_h, handle) = run_over_gap(is_started).await;

    assert_eq!(
        handle.outcome().await,
        RunOutcome::Completed {
            content: "hi".to_owned()
        }
    );
}

#[tokio::test]
async fn a_run_whose_events_had_a_gap_fails_though_it_finished() {
    let (h, handle) = run_over_gap(is_finished).await;
    let run_id = handle.run_id();

    assert_eq!(
        handle.outcome().await,
        RunOutcome::Failed {
            message: "the run's events had a gap".to_owned()
        }
    );
    let settled = h.runtime.settled(&run_id).await.unwrap();
    assert!(
        matches!(settled.ending, Some(LifecycleEvent::Finished { .. })),
        "{:?}",
        settled.ending
    );
}

/// An in-memory journal that refuses every run's terminal event.
#[derive(Default)]
struct RefusingEndings(aura::session_store::InMemoryJournalStore);

#[async_trait]
impl aura::session_store::JournalStore for RefusingEndings {
    async fn append(
        &self,
        session: &SessionId,
        expected: Option<aura_events::SequenceNumber>,
        run_id: Option<RunId>,
        at: aura_events::Timestamp,
        payload: aura_events::run::SessionEventPayload,
    ) -> Result<Arc<aura_plugin::SessionEvent>, aura::session_store::SessionStoreError> {
        if let aura_events::run::SessionEventPayload::Lifecycle(lifecycle) = &payload
            && lifecycle.ends_run()
        {
            return Err(aura::session_store::SessionStoreError::Request {
                reason: "the store is down".to_owned(),
            });
        }
        self.0.append(session, expected, run_id, at, payload).await
    }

    async fn read(
        &self,
        session: &SessionId,
        from: aura_events::SequenceNumber,
        to: aura_events::SequenceNumber,
        limit: usize,
    ) -> Result<Vec<aura::session_store::JournalEntry>, aura::session_store::SessionStoreError>
    {
        self.0.read(session, from, to, limit).await
    }

    async fn latest(
        &self,
        session: &SessionId,
    ) -> Result<Option<aura_events::SequenceNumber>, aura::session_store::SessionStoreError> {
        self.0.latest(session).await
    }
}

/// The runtime holds an ended run, and the session's stream with it, for its
/// retention window, so the outcome of a run whose ending the journal refused
/// comes from the runtime's settled ending well before the stream ends.
#[tokio::test(start_paused = true)]
async fn a_run_whose_ending_never_reaches_the_journal_takes_the_settled_ending() {
    let configs = vec![agent(
        "a",
        vec![entry(None, serde_json::json!({"background": "hold"}))],
    )];
    let (runtime, _) = answering_runtime_over(
        &configs,
        RuntimeStores {
            journals: Arc::new(RefusingEndings::default()),
            ..RuntimeStores::in_memory()
        },
    );
    let h = start_over(configs, runtime).await.unwrap();
    eventually("the background work ran", || h.log.count("background") == 1).await;
    let host = h.log.host();
    let turn = host.await_turn(&host.session("C1")).await.unwrap();

    let handle = host
        .start_run(&turn, RunDescription::new("where is it?"))
        .await
        .unwrap();
    let outcome = tokio::time::timeout(Duration::from_secs(10), handle.outcome())
        .await
        .expect("the outcome comes soon after the runtime settles the run");

    assert_eq!(
        outcome,
        RunOutcome::Completed {
            content: "hi".to_owned()
        }
    );
}

/// A skill store that counts the reads of its logs.
#[derive(Default)]
struct CountedSkills {
    inner: aura::session_store::InMemorySkillInvocationStore,
    reads: std::sync::atomic::AtomicUsize,
}

impl CountedSkills {
    fn reads(&self) -> usize {
        self.reads.load(std::sync::atomic::Ordering::SeqCst)
    }
}

#[async_trait]
impl aura::session_store::SkillInvocationStore for CountedSkills {
    async fn record(
        &self,
        log: &aura::session_store::SkillLogKey,
        record: aura::session_store::SkillInvocationRecord,
    ) -> Result<(), aura::session_store::SessionStoreError> {
        self.inner.record(log, record).await
    }

    async fn list(
        &self,
        log: &aura::session_store::SkillLogKey,
    ) -> Result<
        Vec<aura::session_store::SkillInvocationRecord>,
        aura::session_store::SessionStoreError,
    > {
        self.reads.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        self.inner.list(log).await
    }
}

/// The runtime reads a session's skill log before a run with history only
/// when the run has skill memory and its agent has local skills. A plugin
/// run reads none, while a run with skill memory on the same session does.
#[tokio::test]
async fn a_plugin_run_starts_without_skill_memory() {
    let mut config = agent(
        "a",
        vec![entry(None, serde_json::json!({"background": "hold"}))],
    );
    config
        .agent
        .skills
        .local
        .push(aura_config::LocalSkillSource {
            source: "skills".into(),
        });
    let configs = vec![config];
    let skills = Arc::new(CountedSkills::default());
    let (runtime, _) = answering_runtime_over(
        &configs,
        RuntimeStores {
            skills: Arc::clone(&skills) as _,
            ..RuntimeStores::in_memory()
        },
    );
    let h = start_over(configs, runtime).await.unwrap();
    eventually("the background work ran", || h.log.count("background") == 1).await;
    let host = h.log.host();
    let session = host.session("C1");
    let turn = host.await_turn(&session).await.unwrap();
    let mut run = RunDescription::new("again");
    run.history = vec![ChatTurn::user("deploy it"), ChatTurn::assistant("deployed")];

    let handle = host.start_run(&turn, run).await.unwrap();
    assert!(matches!(
        handle.outcome().await,
        RunOutcome::Completed { .. }
    ));
    assert_eq!(skills.reads(), 0);
    drop(turn);

    let remembering = h
        .runtime
        .start(aura::StartRun {
            agent: Some("a".to_owned()),
            target: RunTarget::Session(session.id().clone()),
            history: vec![
                aura::Message::user("deploy it"),
                aura::Message::assistant("deployed"),
            ],
            ..aura::StartRun::new("again")
        })
        .await
        .unwrap();
    h.runtime.settled(&remembering).await;
    assert_eq!(skills.reads(), 1);
}

#[tokio::test]
async fn one_scope_serves_every_tool_an_instance_gives_a_run() {
    let h = start(vec![agent(
        "a",
        vec![entry(
            None,
            serde_json::json!({"tools": ["probe_search", "probe_post"]}),
        )],
    )])
    .await
    .unwrap();
    let shared = h.host.shared.as_ref().unwrap();
    let run_id = RunId::mint();
    let run = shared
        .begin_runs("a", http_run(run_id), None)
        .await
        .unwrap();
    let tools = (run.run_tools)();
    for tool in &tools {
        tool.tool.call("{}".to_owned()).await.unwrap();
    }

    assert_eq!(
        h.log.count("begin_run probe"),
        1,
        "one scope for both tools"
    );
    assert_eq!(h.log.count("call probe"), 2, "{:?}", h.log.calls());
}

#[tokio::test]
async fn a_run_outside_the_instances_own_sessions_is_refused() {
    let h = start(vec![agent(
        "a",
        vec![
            entry(None, serde_json::json!({"background": "hold", "key": "A1"})),
            entry(
                Some("other"),
                serde_json::json!({"background": "hold", "key": "A10"}),
            ),
        ],
    )])
    .await
    .unwrap();
    eventually("the background work ran", || h.log.count("background") == 2).await;
    let host = h.log.hosts_of("background probe").pop().unwrap();
    let other = h.log.hosts_of("background other").pop().unwrap();

    for outside in [
        PluginSession::new(session("notify:A1:C1")),
        other.session("C1"),
        PluginSession::new(session("probe:A1")),
    ] {
        let turn = host.await_turn(&outside).await.unwrap();
        let refused = host
            .start_run(&turn, RunDescription::new("q"))
            .await
            .unwrap_err();
        assert!(
            matches!(&refused, StartError::Failed { message } if message.contains("outside the instance's prefix `probe:A1:`")),
            "{outside}: {refused:?}"
        );
    }
    assert_eq!(h.log.count("begin_run"), 0);
}

/// Several turns waiting on one session get it in the order they asked.
#[tokio::test]
async fn waiting_turns_take_the_session_in_the_order_they_asked() {
    let configs = vec![agent(
        "a",
        vec![entry(
            None,
            serde_json::json!({"background": "hold", "tools": ["probe_search"]}),
        )],
    )];
    let h = start(configs).await.unwrap();
    eventually("the background work ran", || h.log.count("background") == 1).await;
    let host = h.log.host();
    let session = host.session("A1:C1");
    let first = host.await_turn(&session).await.unwrap();
    let order = Arc::new(Mutex::new(Vec::new()));
    let mut waiting = Vec::new();
    for name in ["b", "c", "d"] {
        let (host, session, order) = (Arc::clone(&host), session.clone(), Arc::clone(&order));
        waiting.push(tokio::spawn(async move {
            let turn = host.await_turn(&session).await.unwrap();
            order.lock().unwrap().push(name);
            tokio::time::sleep(Duration::from_millis(5)).await;
            drop(turn);
        }));
        tokio::time::sleep(Duration::from_millis(20)).await;
    }

    drop(first);
    for waiter in waiting {
        waiter.await.unwrap();
    }

    assert_eq!(*order.lock().unwrap(), ["b", "c", "d"]);
}

#[tokio::test]
async fn turns_go_in_arrival_order_and_a_start_waits_out_a_live_run() {
    let configs = vec![agent(
        "a",
        vec![entry(
            None,
            serde_json::json!({"background": "hold", "own": ["probe_search"]}),
        )],
    )];
    let gate = Arc::new(Notify::new());
    let runtime = gated_runtime(&configs, Arc::clone(&gate));
    let h = start_over(configs, runtime).await.unwrap();
    eventually("the background work ran", || h.log.count("background") == 1).await;
    let host = h.log.host();
    let s1 = host.session("A1:C1");

    let first = host.await_turn(&s1).await.unwrap();
    let second = {
        let host = Arc::clone(&host);
        let s1 = s1.clone();
        tokio::spawn(async move { host.await_turn(&s1).await.map(drop) })
    };
    tokio::time::sleep(Duration::from_millis(20)).await;
    assert!(!second.is_finished(), "the second turn waits for the first");

    let elsewhere = h
        .runtime
        .start(aura::StartRun {
            target: RunTarget::Session(s1.id().clone()),
            ..aura::StartRun::new("from http")
        })
        .await
        .unwrap();
    let starting = {
        let host = Arc::clone(&host);
        tokio::spawn(async move {
            let started = host.start_run(&first, RunDescription::new("q")).await;
            (first, started.map(|run| run.run_id()))
        })
    };
    tokio::time::sleep(Duration::from_millis(20)).await;
    assert!(!starting.is_finished(), "the start waits out the live run");
    gate.notify_one();
    assert!(h.runtime.settled(&elsewhere).await.is_some());
    let (first, started) = tokio::time::timeout(Duration::from_secs(5), starting)
        .await
        .unwrap()
        .unwrap();
    let ours = started.unwrap();

    drop(first);
    tokio::time::timeout(Duration::from_secs(5), second)
        .await
        .expect("the next turn goes once the first drops")
        .unwrap()
        .unwrap();
    gate.notify_one();
    assert!(h.runtime.settled(&ours).await.is_some());
}

#[tokio::test]
async fn a_run_takes_the_id_its_description_names() {
    let configs = vec![agent(
        "a",
        vec![entry(None, serde_json::json!({"background": "hold"}))],
    )];
    let h = start(configs).await.unwrap();
    eventually("the background work ran", || h.log.count("background") == 1).await;
    let host = h.log.host();
    let session = host.session("C1");
    let turn = host.await_turn(&session).await.unwrap();
    let run_id = RunId::mint();
    let described = RunDescription {
        run_id: Some(run_id),
        ..RunDescription::new("q")
    };

    let handle = host.start_run(&turn, described).await.unwrap();

    assert_eq!(handle.run_id(), run_id);
    let outcome = handle.outcome().await;
    assert!(
        matches!(outcome, RunOutcome::Completed { .. }),
        "{outcome:?}"
    );
}

#[tokio::test]
async fn a_start_under_an_id_the_runtime_still_holds_is_refused_and_leaves_that_run_alone() {
    let configs = vec![agent(
        "a",
        vec![entry(None, serde_json::json!({"background": "hold"}))],
    )];
    let h = start_over(configs.clone(), stalled_runtime(&configs))
        .await
        .unwrap();
    eventually("the background work ran", || h.log.count("background") == 1).await;
    let host = h.log.host();
    let run_id = RunId::mint();
    let described = || RunDescription {
        run_id: Some(run_id),
        ..RunDescription::new("q")
    };
    let first = host.await_turn(&host.session("C1")).await.unwrap();
    let handle = host.start_run(&first, described()).await.unwrap();

    let second = host.await_turn(&host.session("C2")).await.unwrap();
    let message = match host.start_run(&second, described()).await {
        Err(StartError::Failed { message }) => message,
        Err(other) => panic!("the start was refused otherwise: {other:?}"),
        Ok(_) => panic!("the start under a held id was not refused"),
    };

    assert!(message.contains(&run_id.to_string()), "{message}");
    assert!(h.runtime.activity(&run_id).is_some());
    assert!(host.cancel_run(run_id, None));
    assert_eq!(
        handle.outcome().await,
        RunOutcome::Cancelled {
            cause: CancelCause::External
        }
    );
}

/// A start still waiting out a live run gives its instance no hold on the id
/// it names, so another instance's run under that id stays out of reach.
#[tokio::test]
async fn a_waiting_start_cannot_cancel_a_run_under_the_id_it_names() {
    let configs = vec![agent(
        "a",
        vec![
            entry(Some("p1"), serde_json::json!({"background": "hold"})),
            entry(Some("p2"), serde_json::json!({"background": "hold"})),
        ],
    )];
    let h = start_over(configs.clone(), stalled_runtime(&configs))
        .await
        .unwrap();
    eventually("the background work ran", || h.log.count("background") == 2).await;
    let first = h.log.hosts_of("background p1").pop().unwrap();
    let second = h.log.hosts_of("background p2").pop().unwrap();
    let run_id = RunId::mint();
    let described = move || RunDescription {
        run_id: Some(run_id),
        ..RunDescription::new("q")
    };

    let waiting_on = second.session("C1");
    let live = h
        .runtime
        .start(aura::StartRun {
            target: RunTarget::Session(waiting_on.id().clone()),
            ..aura::StartRun::new("from http")
        })
        .await
        .unwrap();
    let waiting = {
        let second = Arc::clone(&second);
        tokio::spawn(async move {
            let turn = second.await_turn(&waiting_on).await.unwrap();
            second
                .start_run(&turn, described())
                .await
                .map(|run| run.run_id())
        })
    };
    tokio::time::sleep(Duration::from_millis(20)).await;
    assert!(!waiting.is_finished(), "the start waits out the live run");
    let turn = first.await_turn(&first.session("C1")).await.unwrap();
    let handle = first.start_run(&turn, described()).await.unwrap();

    assert!(!second.cancel_run(run_id, None), "a start still waiting");
    assert!(h.runtime.activity(&run_id).is_some());

    waiting.abort();
    assert!(h.runtime.cancel(&live, CancelCause::External, None));
    assert!(first.cancel_run(run_id, None));
    assert_eq!(
        handle.outcome().await,
        RunOutcome::Cancelled {
            cause: CancelCause::External
        }
    );
}

/// A plugin may wrap `await_turn` in a timeout, so a waiter dropped midway
/// must leave the line, and shutdown ends a waiter at once while the turn it
/// waits for is still held.
#[tokio::test]
async fn a_waiting_turn_leaves_the_line_when_dropped_or_at_shutdown() {
    let configs = vec![agent(
        "a",
        vec![entry(None, serde_json::json!({"background": "hold"}))],
    )];
    let h = start(configs).await.unwrap();
    eventually("the background work ran", || h.log.count("background") == 1).await;
    let host = h.log.host();
    let s1 = host.session("C1");
    let take = || {
        let (host, s1) = (Arc::clone(&host), s1.clone());
        tokio::spawn(async move { host.await_turn(&s1).await })
    };
    let held = host.await_turn(&s1).await.unwrap();

    let dropped = tokio::time::timeout(Duration::from_millis(20), host.await_turn(&s1)).await;
    assert!(dropped.is_err(), "the turn is held");
    let next = take();
    tokio::time::sleep(Duration::from_millis(20)).await;
    assert!(!next.is_finished(), "the next turn waits for the held one");
    drop(held);
    let next = tokio::time::timeout(Duration::from_secs(5), next)
        .await
        .expect("the dropped waiter left the line")
        .unwrap()
        .unwrap();

    let waiting = take();
    tokio::time::sleep(Duration::from_millis(20)).await;
    assert!(!waiting.is_finished());
    h.shutdown.cancel();
    let ended = tokio::time::timeout(Duration::from_secs(5), waiting)
        .await
        .expect("shutdown ends the wait")
        .unwrap();
    assert!(ended.is_err());
    drop(next);
}

/// Phase 1 refuses new turns, while a turn already held starts its run
/// until the runtime's drain begins.
#[tokio::test]
async fn a_held_turn_starts_its_run_until_the_drain_begins() {
    let configs = vec![agent(
        "a",
        vec![entry(None, serde_json::json!({"background": "hold"}))],
    )];
    let runtime = Arc::new(AgentRuntime::over_agents(
        Arc::new(configs.clone()),
        None,
        RuntimeStores::in_memory(),
        |_, run| {
            Ok(AgentForRun {
                agent: Arc::new(MockAgent::pending().for_run(run).with_run_context()),
                attribution: EmittingAgent::single_agent(),
            })
        },
    ));
    let h = start_over(configs, runtime).await.unwrap();
    eventually("the background work ran", || h.log.count("background") == 1).await;
    let host = h.log.host();
    let held = host.await_turn(&host.session("C1")).await.unwrap();
    let late = host.await_turn(&host.session("C2")).await.unwrap();

    h.shutdown.cancel();
    assert!(host.await_turn(&host.session("C3")).await.is_err());
    let handle = host
        .start_run(&held, RunDescription::new("q"))
        .await
        .unwrap();

    h.runtime.drain(Duration::from_secs(1)).await;
    assert_eq!(
        handle.outcome().await,
        RunOutcome::Cancelled {
            cause: CancelCause::Shutdown
        }
    );
    assert!(matches!(
        host.start_run(&late, RunDescription::new("q")).await,
        Err(StartError::ShuttingDown)
    ));
}

/// A run a plugin starts outside a spawned task holds the first shutdown
/// phase's wait until it ends.
#[tokio::test]
async fn a_plugin_run_holds_the_shutdown_wait_until_it_ends() {
    let configs = vec![agent(
        "a",
        vec![entry(
            None,
            serde_json::json!({"background": "hold", "own": ["probe_search"]}),
        )],
    )];
    let runtime = Arc::new(AgentRuntime::over_agents(
        Arc::new(configs.clone()),
        None,
        RuntimeStores::in_memory(),
        |_, run| {
            Ok(AgentForRun {
                agent: Arc::new(MockAgent::pending().for_run(run).with_run_context()),
                attribution: EmittingAgent::single_agent(),
            })
        },
    ));
    let h = start_over(configs, runtime).await.unwrap();
    eventually("the background work ran", || h.log.count("background") == 1).await;
    let host = h.log.host();
    let turn = host.await_turn(&host.session("C1")).await.unwrap();
    let handle = host
        .start_run(&turn, RunDescription::new("q"))
        .await
        .unwrap();
    drop(turn);

    let drained = tokio::time::timeout(Duration::from_millis(200), h.tracker.wait_for_drain());
    assert!(drained.await.is_err(), "the run is still live");

    h.runtime.drain(Duration::from_secs(1)).await;
    tokio::time::timeout(Duration::from_secs(5), h.tracker.wait_for_drain())
        .await
        .expect("the wait ends once the run has ended");
    drop(handle);
}

#[tokio::test]
async fn the_host_logs_every_refused_start_but_one_shutdown_refused() {
    let configs = vec![agent(
        "a",
        vec![entry(None, serde_json::json!({"background": "hold"}))],
    )];
    let runtime = Arc::new(AgentRuntime::over_agents(
        Arc::new(configs.clone()),
        None,
        RuntimeStores::in_memory(),
        |_, run| {
            Ok(AgentForRun {
                agent: Arc::new(MockAgent::pending().for_run(run).with_run_context()),
                attribution: EmittingAgent::single_agent(),
            })
        },
    ));
    let h = start_over(configs, runtime).await.unwrap();
    eventually("the background work ran", || h.log.count("background") == 1).await;
    let host = h.log.host();
    let (captured, _capture) = capture(tracing::Level::ERROR);
    let refusals = || captured.text().matches("plugin run refused").count();

    let outside = host
        .await_turn(&PluginSession::new(session("notify:A1:C1")))
        .await
        .unwrap();
    assert!(matches!(
        host.start_run(&outside, RunDescription::new("q")).await,
        Err(StartError::Failed { .. })
    ));
    assert_eq!(refusals(), 1, "{}", captured.text());

    let late = host.await_turn(&host.session("C1")).await.unwrap();
    h.shutdown.cancel();
    h.runtime.drain(Duration::from_secs(1)).await;
    assert!(matches!(
        host.start_run(&late, RunDescription::new("q")).await,
        Err(StartError::ShuttingDown)
    ));
    assert_eq!(refusals(), 1, "{}", captured.text());
}

/// The run outlives `SHUTDOWN_TIMEOUT_SECS`, so only the drain after it ends
/// the run.
#[tokio::test(start_paused = true)]
async fn shutdown_lets_accepted_plugin_work_finish_before_it_cancels_a_run() {
    let configs = vec![agent(
        "a",
        vec![entry(None, serde_json::json!({"background": "hold"}))],
    )];
    let runtime = until_cancelled_runtime(&configs);
    let h = start_over(configs, runtime).await.unwrap();
    eventually("the background work ran", || h.log.count("background") == 1).await;
    let host = h.log.host();
    let turn = host.await_turn(&host.session("C1")).await.unwrap();
    let handle = host
        .start_run(&turn, RunDescription::new("q"))
        .await
        .unwrap();
    drop(turn);
    let run_ended = Arc::new(AtomicBool::new(false));
    let outcome = tokio::spawn({
        let run_ended = Arc::clone(&run_ended);
        async move {
            let outcome = handle.outcome().await;
            run_ended.store(true, Ordering::SeqCst);
            outcome
        }
    });
    let gate = Arc::new(tokio::sync::Notify::new());
    let ended_first = Arc::new(Mutex::new(None));
    host.spawn(Box::pin({
        let (gate, run_ended, ended_first) = (
            Arc::clone(&gate),
            Arc::clone(&run_ended),
            Arc::clone(&ended_first),
        );
        async move {
            gate.notified().await;
            *ended_first.lock().unwrap() = Some(run_ended.load(Ordering::SeqCst));
        }
    }));

    let shutdown = tokio::spawn(
        crate::server::Shutdown {
            shutdown_token: h.shutdown.clone(),
            stream_shutdown_token: CancellationToken::new(),
            active_requests: Arc::clone(&h.tracker),
            runtime: Arc::clone(&h.runtime),
            grace: Duration::from_secs(30),
        }
        .run(),
    );
    settle().await;
    assert!(
        host.await_turn(&host.session("C2")).await.is_err(),
        "new plugin work is refused at once"
    );

    tokio::time::sleep(Duration::from_secs(10)).await;
    gate.notify_one();
    settle().await;
    assert_eq!(
        *ended_first.lock().unwrap(),
        Some(false),
        "the accepted work finished while the run was still live"
    );

    shutdown.await.unwrap();
    assert_eq!(
        outcome.await.unwrap(),
        RunOutcome::Cancelled {
            cause: CancelCause::Shutdown
        }
    );
}

/// A run that never notices its stop and plugin work that never ends hold
/// every phase to its limit: `SHUTDOWN_TIMEOUT_SECS`'s default of 30 s, the
/// drain's 5 s and the abort's 0.4 s.
#[tokio::test(start_paused = true)]
async fn shutdown_ends_within_its_budget_whatever_is_left_running() {
    let configs = vec![agent(
        "a",
        vec![entry(None, serde_json::json!({"background": "hold"}))],
    )];
    let runtime = stalled_runtime(&configs);
    let h = start_over(configs, runtime).await.unwrap();
    eventually("the background work ran", || h.log.count("background") == 1).await;
    let host = h.log.host();
    let turn = host.await_turn(&host.session("C1")).await.unwrap();
    let _handle = host
        .start_run(&turn, RunDescription::new("q"))
        .await
        .unwrap();
    host.spawn(Box::pin(std::future::pending()));

    let began = tokio::time::Instant::now();
    crate::server::Shutdown {
        shutdown_token: h.shutdown.clone(),
        stream_shutdown_token: CancellationToken::new(),
        active_requests: Arc::clone(&h.tracker),
        runtime: Arc::clone(&h.runtime),
        grace: Duration::from_secs(30),
    }
    .run()
    .await;
    let took = began.elapsed();

    assert!(
        Duration::from_secs(35) <= took && took <= Duration::from_millis(35_400),
        "{took:?}"
    );
}

#[tokio::test]
async fn a_drained_run_ends_cancelled_for_shutdown() {
    let configs = vec![agent(
        "a",
        vec![entry(
            None,
            serde_json::json!({"background": "hold", "own": ["probe_search"]}),
        )],
    )];
    let runtime = stalled_runtime(&configs);
    let h = start_over(configs, runtime).await.unwrap();
    eventually("the background work ran", || h.log.count("background") == 1).await;
    let host = h.log.host();
    let turn = host.await_turn(&host.session("C1")).await.unwrap();
    let handle = host
        .start_run(&turn, RunDescription::new("q"))
        .await
        .unwrap();

    h.shutdown.cancel();
    h.runtime.drain(Duration::from_secs(1)).await;

    assert_eq!(
        handle.outcome().await,
        RunOutcome::Cancelled {
            cause: CancelCause::Shutdown
        }
    );
}

#[tokio::test]
async fn run_tools_carry_the_entry_namespace_and_reach_their_scope() {
    let h = start(vec![agent(
        "a",
        vec![entry(
            None,
            serde_json::json!({"tools": ["probe_search", "probe_fails"]}),
        )],
    )])
    .await
    .unwrap();
    let shared = h.host.shared.as_ref().unwrap();
    let run_id = RunId::mint();
    let run = shared
        .begin_runs("a", http_run(run_id), None)
        .await
        .unwrap();

    let tools = (run.run_tools)();
    assert_eq!(
        tool_names(&run, run_id),
        [
            ("probe_search".to_owned(), Some("probe".to_owned())),
            ("probe_fails".to_owned(), Some("probe".to_owned())),
        ]
    );
    let answer = tools[0].tool.call("{\"q\":1}".to_owned()).await.unwrap();
    let answer: serde_json::Value = serde_json::from_str(&answer).unwrap();
    assert_eq!(answer["echo"], serde_json::json!({"q": 1}));
    assert_eq!(answer["run"], run_id.to_string());
    let failed = tools[1].tool.call("{}".to_owned()).await.unwrap_err();
    assert!(
        failed.to_string().ends_with("the channel was not found"),
        "{failed}"
    );
    assert!(
        h.log
            .calls()
            .contains(&"call probe probe_search".to_owned())
    );
}

/// A log sink a test reads back.
#[derive(Clone, Default)]
struct Captured(Arc<Mutex<Vec<u8>>>);

impl Captured {
    fn text(&self) -> String {
        String::from_utf8(self.0.lock().unwrap().clone()).unwrap()
    }
}

impl std::io::Write for Captured {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.0.lock().unwrap().extend_from_slice(buf);
        Ok(buf.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

thread_local! {
    static CAPTURING: std::cell::RefCell<Option<(Captured, tracing::Level)>> =
        const { std::cell::RefCell::new(None) };
}

/// Routes every log line to the buffer of the thread that wrote it, when
/// that thread is capturing at the line's level.
struct ThreadSink;

impl<'a> tracing_subscriber::fmt::MakeWriter<'a> for ThreadSink {
    type Writer = Box<dyn std::io::Write + 'a>;

    fn make_writer(&'a self) -> Self::Writer {
        Box::new(std::io::sink())
    }

    fn make_writer_for(&'a self, meta: &tracing::Metadata<'_>) -> Self::Writer {
        let level = *meta.level();
        CAPTURING.with(|capturing| match &*capturing.borrow() {
            Some((captured, at)) if level <= *at => {
                Box::new(captured.clone()) as Box<dyn std::io::Write>
            }
            _ => Box::new(std::io::sink()),
        })
    }
}

/// Ends a capture when dropped.
struct CaptureGuard;

impl Drop for CaptureGuard {
    fn drop(&mut self) {
        CAPTURING.with(|capturing| capturing.borrow_mut().take());
    }
}

/// Captures what this thread logs at `level` and above while the guard
/// lives. A current-thread test runtime polls its spawned tasks here too.
///
/// The subscriber is global, installed once for the test binary. A
/// thread-local default would miss lines whose callsite another test reached
/// first with no subscriber, because tracing caches that interest.
fn capture(level: tracing::Level) -> (Captured, CaptureGuard) {
    static INSTALL: std::sync::Once = std::sync::Once::new();
    INSTALL.call_once(|| {
        let subscriber = tracing_subscriber::fmt()
            .with_max_level(tracing::Level::DEBUG)
            .with_writer(ThreadSink)
            .with_ansi(false)
            .finish();
        let _ = tracing::subscriber::set_global_default(subscriber);
    });
    let captured = Captured::default();
    CAPTURING.with(|capturing| *capturing.borrow_mut() = Some((captured.clone(), level)));
    (captured, CaptureGuard)
}

#[test]
fn log_lines_within_a_plugin_run_carry_its_trace_fields() {
    let (captured, _capture) = capture(tracing::Level::INFO);
    let (span, logged) = runs::run_span(
        "probe",
        &[
            ("channel".to_owned(), "C1".to_owned()),
            ("ts".to_owned(), "1.0".to_owned()),
        ],
    );
    span.in_scope(|| tracing::info!("answering"));

    assert_eq!(logged, "probe.channel=C1 probe.ts=1.0");
    let text = captured.text();
    let line = text
        .lines()
        .find(|line| line.contains("answering"))
        .unwrap_or_else(|| panic!("no line inside the run: {text}"));
    assert!(
        line.contains("agent.stream{plugin.fields=probe.channel=C1 probe.ts=1.0}"),
        "{line}"
    );
}

#[cfg(feature = "otel")]
mod traces {
    use std::collections::HashMap;

    use aura::test_span_capture::CapturedSpans;
    use tracing::Instrument;

    use super::*;

    /// Ends a [`capture_spans`] capture when dropped.
    struct Capturing {
        _default: tracing::subscriber::DefaultGuard,
        _second: tracing::Dispatch,
    }

    /// Collects the spans this thread closes, as the server exports them.
    fn capture_spans() -> (CapturedSpans, Capturing) {
        let captured = CapturedSpans::default();
        let default = captured.install_as_exported("aura_web_server");

        // A second dispatcher stops tracing caching a callsite's interest
        // from a thread with no subscriber.
        let second = tracing::Dispatch::new(tracing::subscriber::NoSubscriber::default());
        (
            captured,
            Capturing {
                _default: default,
                _second: second,
            },
        )
    }

    /// The attributes of each exported span named `name`, in export order.
    fn exported(captured: &CapturedSpans, name: &str) -> Vec<HashMap<String, String>> {
        captured
            .spans()
            .iter()
            .filter(|span| span.name == name)
            .map(|span| {
                span.attributes
                    .iter()
                    .map(|kv| (kv.key.as_str().to_owned(), kv.value.to_string()))
                    .collect()
            })
            .collect()
    }

    fn field<'a>(span: &'a HashMap<String, String>, key: &str) -> Option<&'a str> {
        span.get(key).map(String::as_str)
    }

    async fn search_tool_run(h: &Harness) -> Vec<aura::RunTool> {
        let run_id = RunId::mint();
        let run = h
            .host
            .shared
            .as_ref()
            .unwrap()
            .begin_runs("a", http_run(run_id), None)
            .await
            .unwrap();
        (run.run_tools)()
    }

    #[tokio::test]
    async fn plugin_calls_tool_calls_and_tasks_export_their_spans() {
        let (captured, _capturing) = capture_spans();
        let h = start(vec![agent(
            "a",
            vec![entry(
                None,
                serde_json::json!({"background": "hold", "tools": ["probe_search"]}),
            )],
        )])
        .await
        .unwrap();
        eventually("the background work ran", || h.log.count("background") == 1).await;
        h.log.host().spawn(Box::pin(async {}));
        let tools = search_tool_run(&h).await;
        tools[0].tool.call("{\"q\":1}".to_owned()).await.unwrap();
        eventually("every span closed", || {
            exported(&captured, "plugin.call").len() == 2
                && captured.contains("plugin.task")
                && captured.contains("plugin.tool_call")
        })
        .await;

        let calls = exported(&captured, "plugin.call");
        let ops: Vec<_> = calls.iter().map(|span| field(span, "op")).collect();
        assert_eq!(ops, [Some("start"), Some("begin_run")]);
        for span in calls.iter().chain(&exported(&captured, "plugin.task")) {
            assert_eq!(field(span, "plugin"), Some("probe"), "{span:?}");
            assert_eq!(field(span, "agent"), Some("a"), "{span:?}");
            assert_eq!(
                field(span, "openinference.span.kind"),
                Some("CHAIN"),
                "{span:?}"
            );
        }
        let [tool_call] = exported(&captured, "plugin.tool_call").try_into().unwrap();
        assert_eq!(field(&tool_call, "tool.name"), Some("probe_search"));
        assert_eq!(field(&tool_call, "tool.namespace"), Some("probe"));
        assert_eq!(field(&tool_call, "agent"), Some("a"));
        assert_eq!(field(&tool_call, "tool.parameters.count"), Some("1"));
        assert_eq!(field(&tool_call, "openinference.span.kind"), Some("TOOL"));
    }

    #[tokio::test]
    async fn a_named_instances_run_puts_its_trace_fields_under_its_name() {
        let (captured, _capturing) = capture_spans();
        let named = serde_json::json!({"background": "hold", "name": "acme.bot"});
        let h = start(vec![agent("a", vec![entry(None, named)])])
            .await
            .unwrap();
        eventually("the background work ran", || h.log.count("background") == 1).await;
        let host = h.log.host();
        let turn = host.await_turn(&host.session("C1")).await.unwrap();
        let mut run = RunDescription::new("where is it?");
        run.trace_fields = vec![("channel".to_owned(), "C1".to_owned())];

        host.start_run(&turn, run).await.unwrap().outcome().await;
        drop(turn);
        eventually("the run's root closed", || {
            captured.contains("agent.stream")
        })
        .await;

        let [root] = exported(&captured, "agent.stream").try_into().unwrap();
        assert_eq!(field(&root, "acme.bot.channel"), Some("C1"));
        assert_eq!(field(&root, "plugin.fields"), Some("acme.bot.channel=C1"));
    }

    #[tokio::test]
    async fn a_plugin_run_roots_its_own_trace_with_its_id_and_trace_fields() {
        let (captured, _capturing) = capture_spans();
        let h = start(vec![agent(
            "a",
            vec![entry(None, serde_json::json!({"background": "hold"}))],
        )])
        .await
        .unwrap();
        eventually("the background work ran", || h.log.count("background") == 1).await;
        let host = h.log.host();
        let turn = host.await_turn(&host.session("C1")).await.unwrap();
        let mut run = RunDescription::new("where is it?");
        run.trace_fields = vec![
            ("channel".to_owned(), "C1".to_owned()),
            ("run.id".to_owned(), "forged".to_owned()),
        ];

        let handle = host
            .start_run(&turn, run)
            .instrument(tracing::info_span!("ingress"))
            .await
            .unwrap();
        let run_id = handle.run_id();
        handle.outcome().await;
        eventually("the run's root closed", || {
            captured.contains("agent.stream") && captured.contains("ingress")
        })
        .await;

        {
            let spans = captured.spans();
            let root = spans
                .iter()
                .find(|span| span.name == "agent.stream")
                .unwrap();
            let ingress = spans.iter().find(|span| span.name == "ingress").unwrap();
            assert_eq!(root.parent_span_id, opentelemetry::trace::SpanId::INVALID);
            assert_ne!(
                root.span_context.trace_id(),
                ingress.span_context.trace_id()
            );
        }
        let [root] = exported(&captured, "agent.stream").try_into().unwrap();
        let run_id = run_id.to_string();
        assert_eq!(field(&root, "run.id"), Some(run_id.as_str()));
        assert_eq!(field(&root, "probe.channel"), Some("C1"));
        assert_eq!(field(&root, "probe.run.id"), Some("forged"));
        assert_eq!(
            field(&root, "plugin.fields"),
            Some("probe.channel=C1 probe.run.id=forged")
        );
        assert_eq!(field(&root, "openinference.span.kind"), Some("LLM"));
    }

    /// An in-memory run store whose writes wait until `release` is cancelled.
    /// A run's task writes its facts before it prepares the agent, so a run
    /// stays in `Preparing` until then.
    #[derive(Default)]
    struct HoldingRuns {
        inner: aura::session_store::InMemoryRunStore,
        release: CancellationToken,
    }

    #[async_trait]
    impl aura::session_store::RunStore for HoldingRuns {
        async fn put(
            &self,
            facts: &aura::session_store::RunFacts,
        ) -> Result<(), aura::session_store::SessionStoreError> {
            self.release.cancelled().await;
            self.inner.put(facts).await
        }

        async fn get(
            &self,
            run: &RunId,
        ) -> Result<Option<aura::session_store::RunFacts>, aura::session_store::SessionStoreError>
        {
            self.inner.get(run).await
        }

        async fn list(
            &self,
            filter: &aura::session_store::RunFilter,
        ) -> Result<Vec<aura::session_store::RunFacts>, aura::session_store::SessionStoreError>
        {
            self.inner.list(filter).await
        }

        async fn finish(
            &self,
            terminal: &aura_plugin::SessionEvent,
            facts: &aura::session_store::RunFacts,
        ) -> Result<(), aura::session_store::SessionStoreError> {
            self.inner.finish(terminal, facts).await
        }
    }

    /// The runtime records nothing on the span of a run stopped before its
    /// agent is prepared, so the host records the run's id and its ending.
    #[tokio::test]
    async fn a_run_cancelled_while_preparing_ends_its_span_with_the_cancel() {
        let (captured, _capturing) = capture_spans();
        let configs = vec![agent(
            "a",
            vec![entry(None, serde_json::json!({"background": "hold"}))],
        )];
        let runs = Arc::new(HoldingRuns::default());
        let (runtime, _) = answering_runtime_over(
            &configs,
            RuntimeStores {
                runs: Arc::clone(&runs) as Arc<dyn aura::session_store::RunStore>,
                ..RuntimeStores::in_memory()
            },
        );
        let h = start_over(configs, runtime).await.unwrap();
        eventually("the background work ran", || h.log.count("background") == 1).await;
        let host = h.log.host();
        let turn = host.await_turn(&host.session("C1")).await.unwrap();

        let handle = host
            .start_run(&turn, RunDescription::new("where is it?"))
            .await
            .unwrap();
        let run_id = handle.run_id();
        assert!(h.runtime.cancel(&run_id, CancelCause::Shutdown, None));
        runs.release.cancel();
        assert_eq!(
            handle.outcome().await,
            RunOutcome::Cancelled {
                cause: CancelCause::Shutdown
            }
        );
        drop(turn);
        eventually("the run's root closed", || {
            captured.contains("agent.stream")
        })
        .await;

        let [root] = exported(&captured, "agent.stream").try_into().unwrap();
        let run_id = run_id.to_string();
        assert_eq!(field(&root, "run.id"), Some(run_id.as_str()));
        assert_eq!(field(&root, "stream.termination"), Some("shutdown"));
        let spans = captured.spans();
        let status = &spans
            .iter()
            .find(|span| span.name == "agent.stream")
            .unwrap()
            .status;
        assert_eq!(*status, opentelemetry::trace::Status::Unset);
    }

    /// The runtime records nothing on the span of a run whose agent fails to
    /// prepare, so the host records the run's id and the failure.
    #[tokio::test]
    async fn a_run_whose_agent_fails_to_prepare_ends_its_span_with_the_failure() {
        let (captured, _capturing) = capture_spans();
        let configs = vec![agent(
            "a",
            vec![entry(None, serde_json::json!({"background": "hold"}))],
        )];
        let runtime = Arc::new(AgentRuntime::over_agents(
            Arc::new(configs.clone()),
            None,
            RuntimeStores::in_memory(),
            |_, _| Err(aura::BuilderError::InvalidProvider("none".to_owned())),
        ));
        let h = start_over(configs, runtime).await.unwrap();
        eventually("the background work ran", || h.log.count("background") == 1).await;
        let host = h.log.host();
        let turn = host.await_turn(&host.session("C1")).await.unwrap();
        let mut run = RunDescription::new("where is it?");
        run.trace_fields = vec![("channel".to_owned(), "C1".to_owned())];

        let handle = host.start_run(&turn, run).await.unwrap();
        let run_id = handle.run_id().to_string();
        assert!(matches!(handle.outcome().await, RunOutcome::Failed { .. }));
        drop(turn);
        eventually("the run's root closed", || {
            captured.contains("agent.stream")
        })
        .await;

        let [root] = exported(&captured, "agent.stream").try_into().unwrap();
        assert_eq!(field(&root, "run.id"), Some(run_id.as_str()));
        assert_eq!(field(&root, "probe.channel"), Some("C1"));
        let spans = captured.spans();
        let status = &spans
            .iter()
            .find(|span| span.name == "agent.stream")
            .unwrap()
            .status;
        let opentelemetry::trace::Status::Error { description } = status else {
            panic!("the span ends in an error: {status:?}");
        };
        assert!(
            description.starts_with("preparing agent `a` failed"),
            "{description}"
        );
    }

    #[tokio::test]
    async fn a_chat_run_a_plugin_refuses_ends_its_span_with_the_refusal() {
        let (captured, _capturing) = capture_spans();
        let configs = vec![openai_agent(
            "a",
            vec![entry(
                Some("strict"),
                serde_json::json!({"tools": ["strict_post"], "begin": "fail"}),
            )],
        )];
        let h = start(configs.clone()).await.unwrap();
        let state = app_state(configs, h, true);

        let (status, body) = chat(state, "cs_1").await;
        assert_eq!(
            status,
            axum::http::StatusCode::INTERNAL_SERVER_ERROR,
            "{body}"
        );
        eventually("the run's span closed", || {
            captured.contains("agent.stream")
        })
        .await;

        let spans = captured.spans();
        let [root] = spans
            .iter()
            .filter(|span| span.name == "agent.stream")
            .collect::<Vec<_>>()
            .try_into()
            .unwrap();
        let opentelemetry::trace::Status::Error { description } = &root.status else {
            panic!("the span ends in an error: {:?}", root.status);
        };
        assert_eq!(
            description,
            "a plugin refused the run: plugin `strict` refused the run: no budget"
        );
    }

    #[tokio::test]
    async fn plugin_tool_content_is_recorded_only_under_otel_record_content() {
        let (captured, _capturing) = capture_spans();
        let h = start(vec![agent(
            "a",
            vec![entry(None, serde_json::json!({"tools": ["probe_search"]}))],
        )])
        .await
        .unwrap();
        let tools = search_tool_run(&h).await;

        let was = aura::logging::set_record_content_for_tests(false);
        let off = tools[0].tool.call("{\"q\":1}".to_owned()).await;
        aura::logging::set_record_content_for_tests(true);
        let on = tools[0].tool.call("{\"q\":2}".to_owned()).await;
        aura::logging::set_record_content_for_tests(was);
        off.unwrap();
        on.unwrap();

        let [off, on] = exported(&captured, "plugin.tool_call").try_into().unwrap();
        assert_eq!(field(&off, "tool.parameters.count"), Some("1"));
        assert_eq!(field(&off, "tool.parameters"), None);
        assert_eq!(field(&off, "tool.result"), None);
        assert_eq!(field(&on, "tool.parameters"), Some("{\"q\":2}"));
        let result = field(&on, "tool.result").unwrap_or_default();
        assert!(result.contains("\"echo\":{\"q\":2}"), "{result}");
    }

    #[tokio::test]
    async fn handle_http_opens_a_plugin_call_span_that_records_no_body() {
        let (captured, _capturing) = capture_spans();
        let h = routed(probe_routes(), Mounting::default()).await;

        let (status, _, _) = call(
            h.host.api_router(),
            "POST",
            "/plugins/probe/A1/messages",
            b"secret-body".to_vec(),
        )
        .await;
        assert_eq!(status, 200);
        let handled = || {
            exported(&captured, "plugin.call")
                .into_iter()
                .find(|span| field(span, "op") == Some("handle_http"))
        };
        eventually("the handle_http span closed", || handled().is_some()).await;

        let span = handled().unwrap();
        assert_eq!(field(&span, "plugin"), Some("probe"));
        assert_eq!(field(&span, "agent"), Some("a"));
        assert_eq!(field(&span, "openinference.span.kind"), Some("CHAIN"));
        for span in captured.spans().iter() {
            for kv in &span.attributes {
                assert!(
                    !kv.value.to_string().contains("secret-body"),
                    "{} records the body in {}",
                    span.name,
                    kv.key
                );
            }
        }
    }
}

#[tokio::test]
async fn each_run_gets_the_tools_whose_audience_takes_it_in() {
    let h = start(vec![agent(
        "a",
        vec![entry(
            None,
            serde_json::json!({
                "tools": ["probe_others"],
                "own": ["probe_own"],
            }),
        )],
    )])
    .await
    .unwrap();
    let shared = h.host.shared.as_ref().unwrap();
    let names = |origin: RunOrigin| {
        let shared = Arc::clone(shared);
        async move {
            let run_id = RunId::mint();
            let run = shared
                .begin_runs(
                    "a",
                    RunInfo {
                        origin,
                        ..http_run(run_id)
                    },
                    None,
                )
                .await
                .unwrap();
            let names: Vec<String> = tool_names(&run, run_id)
                .into_iter()
                .map(|(name, _)| name)
                .collect();
            names
        }
    };

    assert_eq!(names(RunOrigin::Chat).await, ["probe_others"]);
    assert_eq!(
        names(RunOrigin::Plugin {
            id: "probe".to_owned()
        })
        .await,
        ["probe_own"]
    );
    assert_eq!(
        names(RunOrigin::Plugin {
            id: "other".to_owned()
        })
        .await,
        ["probe_others"]
    );
}

#[tokio::test]
async fn an_own_scope_for_a_run_the_instance_gives_no_tool_adds_nothing() {
    let h = start(vec![agent(
        "a",
        vec![entry(None, serde_json::json!({"tools": ["probe_search"]}))],
    )])
    .await
    .unwrap();
    let shared = h.host.shared.as_ref().unwrap();
    let run_id = RunId::mint();
    let run = shared
        .begin_runs(
            "a",
            RunInfo {
                origin: RunOrigin::Plugin {
                    id: "probe".to_owned(),
                },
                ..http_run(run_id)
            },
            Some((
                PluginId::new("probe").unwrap(),
                own_scope(&h.log, Some("unused")),
            )),
        )
        .await
        .unwrap();
    assert!(tool_names(&run, run_id).is_empty());
    assert_eq!(run.guidance(), None);
}

#[tokio::test]
async fn a_run_asked_for_once_the_host_is_gone_is_refused_for_shutdown() {
    let h = start(vec![agent(
        "a",
        vec![entry(
            None,
            serde_json::json!({"background": "hold", "tools": ["probe_search"]}),
        )],
    )])
    .await
    .unwrap();
    eventually("the background work ran", || h.log.count("background") == 1).await;
    let host = h.log.host();
    let turn = host.await_turn(&host.session("C1")).await.unwrap();
    let mut run = RunDescription::new("q");
    run.scope = Some(own_scope(&h.log, None));
    drop(h);

    let refused = host.start_run(&turn, run).await.unwrap_err();

    assert!(matches!(refused, StartError::ShuttingDown), "{refused:?}");
}

#[tokio::test]
async fn a_run_of_an_agent_with_hitl_is_refused_before_any_scope_begins() {
    let (captured, _default) = capture(tracing::Level::ERROR);
    let mut gated = agent(
        "a",
        vec![entry(
            None,
            serde_json::json!({"background": "hold", "tools": ["probe_search"]}),
        )],
    );
    gated.hitl = Some(aura_config::HitlConfig {
        require_approval: Vec::new(),
        route: aura_config::DecisionRouteConfig::Conversational { timeout_secs: 60 },
        park: aura_config::ParkConfig::default(),
    });
    let h = start(vec![gated]).await.unwrap();
    eventually("the background work ran", || h.log.count("background") == 1).await;
    let host = h.log.host();
    assert!(host.agent().has_hitl);
    let turn = host.await_turn(&host.session("C1")).await.unwrap();

    let refused = host
        .start_run(&turn, RunDescription::new("q"))
        .await
        .unwrap_err();

    assert_eq!(
        refused,
        StartError::Failed {
            message: "agent `a` has a [hitl] block, and a plugin run has nobody to approve a \
                      gated tool"
                .to_owned()
        }
    );
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert_eq!(h.log.count("begin_run"), 0);
    assert!(h.runtime.session_state(turn.session().id()).is_none());
    let logged = captured.text();
    let line = logged
        .lines()
        .find(|line| line.contains("plugin run refused"))
        .unwrap_or_else(|| panic!("no refusal in {logged}"));
    for expected in ["ERROR", "plugin=probe", "agent=a", "has a [hitl] block"] {
        assert!(line.contains(expected), "{expected}: {line}");
    }
}

/// Reads `handle`'s events until one that `wanted` matches, and returns it.
async fn read_until(
    handle: &mut RunHandle,
    wanted: impl Fn(&LifecycleEvent) -> bool,
) -> LifecycleEvent {
    let mut events = handle.events();
    while let Some(event) = events.next().await {
        if let SessionEventPayload::Lifecycle(lifecycle) = event.payload
            && wanted(&lifecycle)
        {
            return lifecycle;
        }
    }
    panic!("the run's events ended first");
}

#[tokio::test(start_paused = true)]
async fn cancel_run_stops_a_run_the_instance_started_as_cancelled_external() {
    let configs = vec![agent(
        "a",
        vec![entry(
            None,
            serde_json::json!({"background": "hold", "own": ["probe_search"]}),
        )],
    )];
    let h = start_over(configs.clone(), stalled_runtime(&configs))
        .await
        .unwrap();
    eventually("the background work ran", || h.log.count("background") == 1).await;
    let host = h.log.host();
    let turn = host.await_turn(&host.session("C1")).await.unwrap();
    let mut handle = host
        .start_run(&turn, RunDescription::new("q"))
        .await
        .unwrap();
    let run_id = handle.run_id();
    read_until(&mut handle, |event| {
        matches!(event, LifecycleEvent::Started { .. })
    })
    .await;

    assert!(host.cancel_run(run_id, Some("the task was withdrawn".to_owned())));

    let ending = read_until(&mut handle, |event| event.ends_run()).await;
    let LifecycleEvent::Cancelled { cause, reason, .. } = ending else {
        panic!("the run ended {ending:?}");
    };
    assert_eq!(cause, CancelCause::External);
    assert_eq!(reason.as_deref(), Some("the task was withdrawn"));
    assert_eq!(
        handle.outcome().await,
        RunOutcome::Cancelled {
            cause: CancelCause::External
        }
    );
    assert!(!host.cancel_run(run_id, None), "an ended run");
}

#[tokio::test(start_paused = true)]
async fn cancel_run_refuses_a_run_the_instance_did_not_start() {
    let configs = vec![agent(
        "a",
        vec![
            entry(Some("p1"), serde_json::json!({"background": "hold"})),
            entry(Some("p2"), serde_json::json!({"background": "hold"})),
        ],
    )];
    let h = start_over(configs.clone(), stalled_runtime(&configs))
        .await
        .unwrap();
    eventually("the background work ran", || h.log.count("background") == 2).await;
    let first = h.log.hosts_of("background p1").pop().unwrap();
    let second = h.log.hosts_of("background p2").pop().unwrap();
    let turn = first.await_turn(&first.session("C1")).await.unwrap();
    let handle = first
        .start_run(&turn, RunDescription::new("q"))
        .await
        .unwrap();
    let run_id = handle.run_id();
    let outside = h
        .runtime
        .start(aura::runtime::StartRun::new("q"))
        .await
        .unwrap();

    assert!(!second.cancel_run(run_id, None), "another instance's run");
    assert!(!first.cancel_run(outside, None), "a run no plugin started");
    assert!(!first.cancel_run(RunId::mint(), None), "a run nobody holds");
    assert!(h.runtime.activity(&run_id).is_some());
    assert!(h.runtime.activity(&outside).is_some());

    assert!(first.cancel_run(run_id, None));
    assert_eq!(
        handle.outcome().await,
        RunOutcome::Cancelled {
            cause: CancelCause::External
        }
    );
    assert!(h.runtime.cancel(&outside, CancelCause::External, None));
}

/// An in-memory journal that holds each run's closing `Usage` reading,
/// which the runtime appends after the run's stream has ended, until
/// `release` is cancelled. `held` is notified as it starts holding one.
#[derive(Default)]
struct HoldingClosingReadings {
    inner: aura::session_store::InMemoryJournalStore,
    held: Notify,
    release: CancellationToken,
}

#[async_trait]
impl aura::session_store::JournalStore for HoldingClosingReadings {
    async fn append(
        &self,
        session: &SessionId,
        expected: Option<aura_events::SequenceNumber>,
        run_id: Option<RunId>,
        at: aura_events::Timestamp,
        payload: SessionEventPayload,
    ) -> Result<Arc<aura_plugin::SessionEvent>, aura::session_store::SessionStoreError> {
        if let SessionEventPayload::Agent(event) = &payload
            && matches!(
                event.payload,
                aura_events::agent::AgentEventPayload::Usage { .. }
            )
        {
            self.held.notify_one();
            self.release.cancelled().await;
        }
        self.inner
            .append(session, expected, run_id, at, payload)
            .await
    }

    async fn read(
        &self,
        session: &SessionId,
        from: aura_events::SequenceNumber,
        to: aura_events::SequenceNumber,
        limit: usize,
    ) -> Result<Vec<aura::session_store::JournalEntry>, aura::session_store::SessionStoreError>
    {
        self.inner.read(session, from, to, limit).await
    }

    async fn latest(
        &self,
        session: &SessionId,
    ) -> Result<Option<aura_events::SequenceNumber>, aura::session_store::SessionStoreError> {
        self.inner.latest(session).await
    }
}

#[tokio::test]
async fn cancel_run_leaves_a_run_whose_stream_has_ended_with_its_own_ending() {
    let configs = vec![agent(
        "a",
        vec![entry(None, serde_json::json!({"background": "hold"}))],
    )];
    let journal = Arc::new(HoldingClosingReadings::default());
    let runtime = Arc::new(AgentRuntime::over_agents(
        Arc::new(configs.clone()),
        None,
        RuntimeStores {
            journals: Arc::clone(&journal) as Arc<dyn aura::session_store::JournalStore>,
            ..RuntimeStores::in_memory()
        },
        |_, run| {
            let final_item = Ok(StreamItem::Final(aura::FinalResponseInfo {
                content: "hi".to_owned(),
                usage: rig::completion::Usage::new(),
                cache_usage: None,
            }));
            Ok(AgentForRun {
                agent: Arc::new(
                    MockAgent::yielding([items::text("hi"), final_item])
                        .for_run(run)
                        .with_run_context(),
                ),
                attribution: EmittingAgent::single_agent(),
            })
        },
    ));
    let h = start_over(configs, runtime).await.unwrap();
    eventually("the background work ran", || h.log.count("background") == 1).await;
    let host = h.log.host();
    let turn = host.await_turn(&host.session("C1")).await.unwrap();
    let handle = host
        .start_run(&turn, RunDescription::new("q"))
        .await
        .unwrap();
    let run_id = handle.run_id();
    journal.held.notified().await;

    assert!(!host.cancel_run(run_id, None));

    journal.release.cancel();
    assert_eq!(
        handle.outcome().await,
        RunOutcome::Completed {
            content: "hi".to_owned()
        }
    );
}

#[tokio::test(start_paused = true)]
async fn the_host_logs_each_plugin_runs_ending_once_at_its_level() {
    let (captured, _default) = capture(tracing::Level::DEBUG);
    let configs = vec![agent(
        "a",
        vec![entry(None, serde_json::json!({"background": "hold"}))],
    )];
    let completes = MockAgent::scripted(vec![
        Step::item(items::text("hi")),
        Step::item(Ok(StreamItem::Final(aura::FinalResponseInfo {
            content: "hi".to_owned(),
            usage: rig::completion::Usage::new(),
            cache_usage: None,
        }))),
    ]);
    let fails = MockAgent::scripted(vec![Step::item(Err("the provider fell over".into()))]);
    let agents = Arc::new(Mutex::new(std::collections::VecDeque::from([
        completes,
        fails,
        MockAgent::pending(),
    ])));
    let runtime = Arc::new(AgentRuntime::over_agents(
        Arc::new(configs.clone()),
        None,
        RuntimeStores::in_memory(),
        move |_, run| {
            let agent = agents
                .lock()
                .unwrap()
                .pop_front()
                .expect("one agent per run");
            Ok(AgentForRun {
                agent: Arc::new(agent.for_run(run).with_run_context()),
                attribution: EmittingAgent::single_agent(),
            })
        },
    ));
    let mounting = Mounting {
        streaming_timeout: Some(Duration::from_millis(50)),
        ..Mounting::default()
    };
    let h = start_mounted(configs, runtime, mounting).await.unwrap();
    eventually("the background work ran", || h.log.count("background") == 1).await;
    let host = h.log.host();

    let mut endings = Vec::new();
    for channel in ["C1", "C2", "C3"] {
        let turn = host.await_turn(&host.session(channel)).await.unwrap();
        let handle = host
            .start_run(&turn, RunDescription::new("q"))
            .await
            .unwrap();
        let run_id = handle.run_id();
        endings.push((run_id, handle.outcome().await));
    }

    let logged = captured.text();
    let ending_lines = |run_id: RunId| -> Vec<&str> {
        logged
            .lines()
            .filter(|line| {
                line.contains(&format!("run.id={run_id}"))
                    && ["completed", "cancelled", "failed"]
                        .iter()
                        .any(|ending| line.contains(&format!("plugin run {ending}")))
            })
            .collect()
    };
    let mut seen = Vec::new();
    for (run_id, outcome) in endings {
        let expected = match &outcome {
            RunOutcome::Completed { .. } => vec!["DEBUG", "plugin run completed"],
            RunOutcome::Cancelled { cause } => {
                assert_eq!(
                    *cause,
                    CancelCause::Deadline {
                        after: Duration::from_millis(50)
                    }
                );
                vec!["WARN", "plugin run cancelled", "cause=deadline after 50ms"]
            }
            RunOutcome::Failed { message } => {
                assert!(message.contains("the provider fell over"), "{message}");
                vec!["ERROR", "plugin run failed", "error=the provider fell over"]
            }
        };
        let [line] = ending_lines(run_id)
            .try_into()
            .unwrap_or_else(|lines| panic!("{outcome:?} logged {lines:?}"));
        for expected in expected.iter().chain(&["plugin=probe", "agent=a"]) {
            assert!(line.contains(expected), "{expected}: {line}");
        }
        seen.push(expected[1]);
    }
    assert_eq!(
        seen,
        [
            "plugin run completed",
            "plugin run failed",
            "plugin run cancelled"
        ]
    );
}

#[tokio::test]
async fn the_starting_instances_own_scope_stands_in_for_its_begin_run() {
    let h = start(vec![agent(
        "a",
        vec![
            entry(
                None,
                serde_json::json!({
                    "background": "hold",
                    "own": ["probe_search"],
                    "guidance": "from begin_run",
                }),
            ),
            entry(Some("other"), serde_json::json!({"tools": ["other_post"]})),
        ],
    )])
    .await
    .unwrap();
    let shared = h.host.shared.as_ref().unwrap();
    let run_id = RunId::mint();
    let run = shared
        .begin_runs(
            "a",
            RunInfo {
                origin: RunOrigin::Plugin {
                    id: "probe".to_owned(),
                },
                ..http_run(run_id)
            },
            Some((PluginId::new("probe").unwrap(), own_scope(&h.log, None))),
        )
        .await
        .unwrap();
    let tools = (run.run_tools)();
    tools[0].tool.call("{}".to_owned()).await.unwrap();
    assert_eq!(h.log.count("call own probe_search"), 1);
    assert_eq!(h.log.count("begin_run probe"), 0);
    assert_eq!(h.log.count("begin_run other"), 1);

    eventually("the background work ran", || h.log.count("background") == 1).await;
    let host = h.log.host();
    let turn = host.await_turn(&host.session("C1")).await.unwrap();
    let mut run = RunDescription::new("q");
    run.scope = Some(own_scope(&h.log, Some("from the own scope")));
    let handle = host.start_run(&turn, run).await.unwrap();
    assert!(matches!(
        handle.outcome().await,
        RunOutcome::Completed { .. }
    ));
    assert_eq!(h.log.count("begin_run probe"), 0);
    assert_eq!(
        *h.run_prompts.lock().unwrap(),
        [Some("from the own scope".to_owned())]
    );
}

#[tokio::test]
async fn guidance_follows_the_runs_own_run_prompt() {
    let h = start(vec![agent(
        "a",
        vec![
            entry(
                None,
                serde_json::json!({
                    "background": "hold",
                    "own": ["probe_search"],
                    "guidance": "Cite with links.",
                }),
            ),
            entry(
                Some("other"),
                serde_json::json!({"tools": ["other_post"], "guidance": "Post sparingly."}),
            ),
            entry(
                Some("quiet"),
                serde_json::json!({"tools": ["quiet_post"], "guidance": "  "}),
            ),
        ],
    )])
    .await
    .unwrap();
    eventually("the background work ran", || h.log.count("background") == 1).await;
    let host = h.log.host();
    let turn = host.await_turn(&host.session("C1")).await.unwrap();
    let mut run = RunDescription::new("q");
    run.run_prompt = Some("Sent by <@U1>.".to_owned());

    let handle = host.start_run(&turn, run).await.unwrap();
    handle.outcome().await;

    assert_eq!(
        *h.run_prompts.lock().unwrap(),
        [Some(
            "Sent by <@U1>.\n\nCite with links.\n\nPost sparingly.".to_owned()
        )]
    );
}

#[tokio::test]
async fn a_panic_in_guidance_leaves_the_run_without_that_scopes_guidance() {
    let (captured, _capture) = capture(tracing::Level::ERROR);
    let h = start(vec![agent(
        "a",
        vec![
            entry(
                None,
                serde_json::json!({
                    "background": "hold",
                    "own": ["probe_search"],
                    "guidance": "Cite with links.",
                }),
            ),
            entry(
                Some("broken"),
                serde_json::json!({
                    "tools": ["broken_post"],
                    "guidance": "Never shown.",
                    "panics": ["guidance"],
                }),
            ),
        ],
    )])
    .await
    .unwrap();
    eventually("the background work ran", || h.log.count("background") == 1).await;
    let host = h.log.host();
    let turn = host.await_turn(&host.session("C1")).await.unwrap();
    let mut run = RunDescription::new("q");
    run.run_prompt = Some("Sent by <@U1>.".to_owned());

    let handle = host.start_run(&turn, run).await.unwrap();
    let run_id = handle.run_id();

    assert_eq!(
        handle.outcome().await,
        RunOutcome::Completed {
            content: "hi".to_owned()
        }
    );
    assert_eq!(
        *h.run_prompts.lock().unwrap(),
        [Some("Sent by <@U1>.\n\nCite with links.".to_owned())]
    );
    let logged = captured.text();
    let line = logged
        .lines()
        .find(|line| line.contains("plugin guidance failed"))
        .unwrap_or_else(|| panic!("no error in {logged}"));
    for expected in [
        "ERROR".to_owned(),
        "plugin=broken".to_owned(),
        "agent=a".to_owned(),
        format!("run_id={run_id}"),
        "guidance panicked: the probe panicked in guidance".to_owned(),
    ] {
        assert!(line.contains(&expected), "{expected}: {line}");
    }
}

#[tokio::test]
async fn a_failed_begin_run_under_fail_refuses_the_run() {
    let h = start(vec![agent(
        "a",
        vec![
            entry(None, serde_json::json!({"tools": ["probe_search"]})),
            entry(
                Some("strict"),
                serde_json::json!({"tools": ["strict_post"], "begin": "fail"}),
            ),
        ],
    )])
    .await
    .unwrap();
    let shared = h.host.shared.as_ref().unwrap();
    let refused = shared
        .begin_runs(
            "a",
            RunInfo {
                origin: RunOrigin::Plugin {
                    id: "other".to_owned(),
                },
                ..http_run(RunId::mint())
            },
            None,
        )
        .await
        .err()
        .unwrap();
    assert!(
        matches!(&refused, StartError::Failed { message } if message.contains("`strict` refused the run: no budget")),
        "{refused:?}"
    );
}

#[tokio::test(start_paused = true)]
async fn a_begin_run_that_hangs_times_out_and_refuses_the_run() {
    let h = start(vec![agent(
        "a",
        vec![entry(
            None,
            serde_json::json!({"tools": ["probe_search"], "begin": "hang"}),
        )],
    )])
    .await
    .unwrap();
    let shared = h.host.shared.as_ref().unwrap();
    let began = tokio::time::Instant::now();

    let refused = shared
        .begin_runs("a", http_run(RunId::mint()), None)
        .await
        .err()
        .unwrap();

    assert_eq!(began.elapsed(), instance::BEGIN_RUN_TIMEOUT);
    assert_eq!(
        refused,
        StartError::Failed {
            message: "plugin `probe` refused the run: begin_run timed out after 10 s".to_owned()
        }
    );
}

#[tokio::test(start_paused = true)]
async fn a_tool_call_that_hangs_times_out_with_an_error_for_the_model() {
    let h = start(vec![agent(
        "a",
        vec![entry(None, serde_json::json!({"tools": ["probe_hangs"]}))],
    )])
    .await
    .unwrap();
    let shared = h.host.shared.as_ref().unwrap();
    let run_id = RunId::mint();
    let run = shared
        .begin_runs("a", http_run(run_id), None)
        .await
        .unwrap();
    let tools = (run.run_tools)();
    let began = tokio::time::Instant::now();

    let failed = tools[0].tool.call("{}".to_owned()).await.unwrap_err();

    assert_eq!(began.elapsed(), instance::CALL_TOOL_TIMEOUT);
    assert!(
        failed
            .to_string()
            .ends_with("probe_hangs timed out after 120 s"),
        "{failed}"
    );
}

#[tokio::test]
async fn a_tool_call_that_panics_fails_with_the_panic_for_the_model() {
    let h = start(vec![agent(
        "a",
        vec![entry(None, serde_json::json!({"tools": ["probe_panics"]}))],
    )])
    .await
    .unwrap();
    let shared = h.host.shared.as_ref().unwrap();
    let run_id = RunId::mint();
    let run = shared
        .begin_runs("a", http_run(run_id), None)
        .await
        .unwrap();
    let tools = (run.run_tools)();

    let failed = tools[0].tool.call("{}".to_owned()).await.unwrap_err();

    assert!(
        failed
            .to_string()
            .ends_with("probe_panics panicked: the probe panicked in call_tool"),
        "{failed}"
    );
}

#[test]
fn every_ending_maps_to_an_outcome() {
    use aura_events::TokenUsage;
    use runs::outcome_of;

    let usage = TokenUsage::default();
    assert_eq!(
        outcome_of(&LifecycleEvent::Finished { usage }, Some("hi")),
        Some(RunOutcome::Completed {
            content: "hi".to_owned()
        })
    );
    assert!(matches!(
        outcome_of(&LifecycleEvent::Finished { usage }, None),
        Some(RunOutcome::Failed { .. })
    ));
    assert_eq!(
        outcome_of(
            &LifecycleEvent::Cancelled {
                cause: CancelCause::Deadline {
                    after: Duration::from_secs(1)
                },
                reason: None,
                usage,
            },
            Some("partial"),
        ),
        Some(RunOutcome::Cancelled {
            cause: CancelCause::Deadline {
                after: Duration::from_secs(1)
            }
        })
    );
    assert_eq!(
        outcome_of(
            &LifecycleEvent::Failed {
                error: "boom".to_owned(),
                usage,
            },
            None,
        ),
        Some(RunOutcome::Failed {
            message: "boom".to_owned()
        })
    );
    assert_eq!(
        outcome_of(
            &LifecycleEvent::Parked {
                checkpoint: aura_events::run::CheckpointRef::new("run:x").unwrap(),
                usage,
            },
            None,
        ),
        Some(RunOutcome::Failed {
            message: "the run parked for an approval, which a plugin run cannot get".to_owned()
        })
    );
    assert_eq!(outcome_of(&LifecycleEvent::ClaimsExhausted, None), None);
}

#[test]
fn reserved_prefixes_are_the_compiled_plugins() {
    let host = PluginHost {
        shared: None,
        reserved: vec!["notify".to_owned(), "relay".to_owned()],
    };
    assert_eq!(
        host.reserved_prefix(&session("notify:A1:C1")).as_deref(),
        Some("notify:")
    );
    assert_eq!(
        host.reserved_prefix(&session("relay:a:x")).as_deref(),
        Some("relay:")
    );
    assert_eq!(
        host.reserved_prefix(&session("notify")).as_deref(),
        Some("notify:"),
        "the lanes of a chat named `notify` are sessions under `notify:`"
    );
    assert_eq!(host.reserved_prefix(&session("notifier")), None);
    assert_eq!(host.reserved_prefix(&session("cs_123")), None);
    assert_eq!(
        host.reserved_prefix(&session("3f2b8c1e-5a4d-4e6f-9b7a-1c2d3e4f5a6b")),
        None,
        "Open WebUI's and LibreChat's chat ids are UUIDs"
    );
}

#[tokio::test]
async fn health_and_info_carry_the_plugin_rows() {
    use axum::extract::{Query, State};
    use axum::http::HeaderMap;

    let configs = vec![agent(
        "a",
        vec![entry(None, serde_json::json!({"tools": ["probe_post"]}))],
    )];
    let h = start(configs.clone()).await.unwrap();
    let mut state = crate::types::AppState::for_tests(configs);
    state.plugins = Arc::new(h.host);
    let state = Arc::new(state);

    let health = crate::handlers::health(State(Arc::clone(&state))).await;
    let body = axum::body::to_bytes(health.into_body(), usize::MAX)
        .await
        .unwrap();
    let health: serde_json::Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(
        health["plugins"],
        serde_json::json!([{
            "agent": "a",
            "id": "probe",
            "plugin": "probe",
            "status": "running",
        }])
    );

    let info = crate::handlers::info(
        State(state),
        HeaderMap::new(),
        Query(crate::handlers::InfoQuery::default()),
    )
    .await;
    let body = axum::body::to_bytes(info.into_body(), usize::MAX)
        .await
        .unwrap();
    let info: aura_events::ServerInfo = serde_json::from_slice(&body).unwrap();
    assert_eq!(
        info.agents[0].plugins,
        [aura_events::PluginOverview {
            id: "probe".to_owned(),
            plugin: "probe".to_owned(),
            status: aura_events::PluginStatus::Running,
            reason: None,
        }]
    );
}

// ---------------------------------------------------------------------------
// Http and plugin runs
// ---------------------------------------------------------------------------

fn openai_agent(name: &str, plugins: Vec<PluginConfig>) -> Config {
    let mut config = aura_config::load_config_from_str(&format!(
        r#"
[agent]
name = "{name}"
system_prompt = "Help."

[agent.llm]
provider = "openai"
api_key = "test"
model = "gpt-4o"
"#
    ))
    .unwrap();
    config.plugins = plugins;
    config
}

/// An app state over `configs` whose plugin host is `h`'s, and whose runtime
/// answers every run with `hi`.
fn app_state(configs: Vec<Config>, h: Harness, runtime_path: bool) -> Arc<crate::types::AppState> {
    let mut state = crate::types::AppState::for_tests(configs);
    state.runtime = h.runtime;
    state.plugins = Arc::new(h.host);
    state.runtime_chat_completions = runtime_path;
    Arc::new(state)
}

async fn chat(
    state: Arc<crate::types::AppState>,
    session: &str,
) -> (axum::http::StatusCode, serde_json::Value) {
    chat_streamed(state, session, false).await
}

/// A chat request saying `hello`, read to the end of its body. A streamed
/// body comes back as `Null`.
async fn chat_streamed(
    state: Arc<crate::types::AppState>,
    session: &str,
    stream: bool,
) -> (axum::http::StatusCode, serde_json::Value) {
    use axum::extract::State;
    let mut headers = axum::http::HeaderMap::new();
    headers.insert("x-chat-session-id", session.parse().unwrap());
    let request = serde_json::from_value(serde_json::json!({
        "messages": [{"role": "user", "content": "hello"}],
        "stream": stream,
    }))
    .unwrap();
    let response =
        crate::handlers::chat_completions(State(state), headers, axum::Json(request)).await;
    let status = response.status();
    let body = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .unwrap();
    (status, serde_json::from_slice(&body).unwrap_or_default())
}

#[tokio::test]
async fn http_requests_cannot_name_a_plugins_session() {
    for runtime_path in [false, true] {
        let configs = vec![openai_agent("a", Vec::new())];
        let h = start(configs.clone()).await.unwrap();
        let state = app_state(configs, h, runtime_path);
        for session in ["probe:A1:C1", "probe"] {
            let (status, body) = chat(Arc::clone(&state), session).await;
            assert_eq!(status, axum::http::StatusCode::BAD_REQUEST, "{body}");
            assert_eq!(body["error"]["type"], "invalid_request_error");
            let message = body["error"]["message"].as_str().unwrap();
            assert!(message.contains("`probe:`"), "{message}");
        }
    }
}

#[tokio::test]
async fn a_runtime_chat_run_gets_plugin_tools_and_guidance() {
    let api = fake_openai().await;
    let configs = vec![answered_by(
        openai_agent(
            "a",
            vec![entry(
                None,
                serde_json::json!({"tools": ["probe_post"], "guidance": "Post sparingly."}),
            )],
        ),
        &api,
    )];
    let h = start_rig(configs.clone()).await;
    let log = Arc::clone(&h.log);
    let runtime = Arc::clone(&h.runtime);
    let state = app_state(configs, h, true);

    let (status, body) = chat(state, "cs_1").await;

    assert_eq!(status, axum::http::StatusCode::OK, "{body}");
    assert_eq!(body["choices"][0]["message"]["content"], "hi");
    let request = the_model_request(&api).await;
    assert!(offered_tools(&request).contains(&"probe_post"), "{request}");
    assert!(
        request["messages"].to_string().contains("Post sparingly."),
        "{request}"
    );
    let [run] = runtime
        .list(&aura::session_store::RunFilter::default())
        .await
        .unwrap()
        .try_into()
        .expect("one run");
    assert_eq!(
        log.calls()
            .iter()
            .filter(|call| call.starts_with("begin_run probe"))
            .collect::<Vec<_>>(),
        [&format!("begin_run probe for {}", run.run.run_id)],
        "the scope begins for the run's own id"
    );
}

/// A fake OpenAI whose every streamed completion answers `hi`.
async fn fake_openai() -> wiremock::MockServer {
    let api = wiremock::MockServer::start().await;
    let chunk = |delta: serde_json::Value, finish: Option<&str>| {
        serde_json::json!({
            "id": "c1",
            "object": "chat.completion.chunk",
            "created": 0,
            "model": "gpt-4o",
            "choices": [{"index": 0, "delta": delta, "finish_reason": finish}],
        })
    };
    let body = format!(
        "data: {}\n\ndata: {}\n\ndata: [DONE]\n\n",
        chunk(
            serde_json::json!({"role": "assistant", "content": "hi"}),
            None
        ),
        chunk(serde_json::json!({}), Some("stop")),
    );
    wiremock::Mock::given(wiremock::matchers::method("POST"))
        .and(wiremock::matchers::path("/chat/completions"))
        .respond_with(wiremock::ResponseTemplate::new(200).set_body_raw(body, "text/event-stream"))
        .mount(&api)
        .await;
    api
}

/// `config` with its OpenAI base URL pointed at `api`.
fn answered_by(mut config: Config, api: &wiremock::MockServer) -> Config {
    if let aura_config::LlmConfig::OpenAI { base_url, .. } = &mut config.agent.llm {
        *base_url = Some(api.uri());
    }
    config
}

/// The body of `api`'s one request; panics unless it received exactly one.
async fn the_model_request(api: &wiremock::MockServer) -> serde_json::Value {
    let [request] = api
        .received_requests()
        .await
        .unwrap()
        .try_into()
        .expect("one model request");
    request.body_json().unwrap()
}

fn offered_tools(body: &serde_json::Value) -> Vec<&str> {
    body["tools"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|tool| tool["function"]["name"].as_str())
        .collect()
}

#[tokio::test]
async fn a_request_bound_chat_run_gets_plugin_tools_and_guidance() {
    let api = fake_openai().await;
    let configs = vec![answered_by(
        openai_agent(
            "a",
            vec![entry(
                None,
                serde_json::json!({"tools": ["probe_post"], "guidance": "Post sparingly."}),
            )],
        ),
        &api,
    )];
    let h = start(configs.clone()).await.unwrap();
    let state = app_state(configs, h, false);

    let (status, body) = chat(state, "cs_1").await;

    assert_eq!(status, axum::http::StatusCode::OK, "{body}");
    assert_eq!(body["choices"][0]["message"]["content"], "hi");
    let request = the_model_request(&api).await;
    assert!(offered_tools(&request).contains(&"probe_post"), "{request}");
    assert!(
        request["messages"].to_string().contains("Post sparingly."),
        "{request}"
    );
}

#[tokio::test]
async fn a_begin_run_refused_under_fail_fails_the_chat_request() {
    for runtime_path in [false, true] {
        let api = fake_openai().await;
        let configs = vec![answered_by(
            openai_agent(
                "a",
                vec![
                    entry(None, serde_json::json!({"tools": ["probe_search"]})),
                    entry(
                        Some("strict"),
                        serde_json::json!({"tools": ["strict_post"], "begin": "fail"}),
                    ),
                ],
            ),
            &api,
        )];
        let h = start(configs.clone()).await.unwrap();
        let log = Arc::clone(&h.log);
        let run_prompts = Arc::clone(&h.run_prompts);
        let state = app_state(configs, h, runtime_path);

        let (status, body) = chat(state, "cs_1").await;

        assert_eq!(
            status,
            axum::http::StatusCode::INTERNAL_SERVER_ERROR,
            "runtime path {runtime_path}: {body}"
        );
        assert_eq!(body["error"]["type"], "internal_error");
        assert_eq!(body["error"]["message"], "a plugin refused the run");
        assert_eq!(log.count("begin_run strict"), 1);
        assert!(
            api.received_requests().await.unwrap().is_empty(),
            "the request-bound path asked the model"
        );
        assert!(
            run_prompts.lock().unwrap().is_empty(),
            "the runtime streamed a run"
        );
    }
}

#[tokio::test]
async fn a_begin_run_refusal_names_its_reason_only_with_debug_provider_errors() {
    for runtime_path in [false, true] {
        let api = fake_openai().await;
        let configs = vec![answered_by(
            openai_agent(
                "a",
                vec![entry(
                    Some("strict"),
                    serde_json::json!({"tools": ["strict_post"], "begin": "fail"}),
                )],
            ),
            &api,
        )];
        let h = start(configs.clone()).await.unwrap();
        let mut state = Arc::into_inner(app_state(configs, h, runtime_path)).unwrap();
        state.debug_provider_errors = true;

        let (status, body) = chat(Arc::new(state), "cs_1").await;

        assert_eq!(
            status,
            axum::http::StatusCode::INTERNAL_SERVER_ERROR,
            "runtime path {runtime_path}: {body}"
        );
        assert_eq!(
            body["error"]["message"],
            "a plugin refused the run: plugin `strict` refused the run: no budget",
            "runtime path {runtime_path}"
        );
    }
}

/// An instance whose drop blocks does not hold up the others' drops.
#[tokio::test]
async fn the_host_drops_its_instances_at_once() {
    let slow = serde_json::json!({"drop_ms": 400});
    let h = start(vec![agent(
        "a",
        vec![
            entry(Some("one"), slow.clone()),
            entry(Some("two"), slow.clone()),
            entry(Some("three"), slow),
        ],
    )])
    .await
    .unwrap();

    let began = std::time::Instant::now();
    drop(h);

    let took = began.elapsed();
    assert!(took >= Duration::from_millis(400), "{took:?}");
    assert!(took < Duration::from_millis(1000), "{took:?}");
}

/// The route table lets go of its instances before the host drops them, so
/// instances with routes stop at once too.
#[tokio::test]
async fn the_host_drops_its_routed_instances_at_once() {
    let routed = |key: &str| {
        serde_json::json!({
            "drop_ms": 400,
            "key": key,
            "routes": [{"method": "POST", "path": "hello"}],
        })
    };
    let h = start(vec![agent(
        "a",
        vec![
            entry(Some("one"), routed("K1")),
            entry(Some("two"), routed("K2")),
            entry(Some("three"), routed("K3")),
        ],
    )])
    .await
    .unwrap();

    let began = std::time::Instant::now();
    drop(h);

    let took = began.elapsed();
    assert!(took >= Duration::from_millis(400), "{took:?}");
    assert!(took < Duration::from_millis(1000), "{took:?}");
}

/// A server host over `configs`, whose runs a rig agent builds.
async fn start_rig(configs: Vec<Config>) -> Harness {
    let runtime = Arc::new(AgentRuntime::new(
        aura::runtime::RigBuilderPreparer::new(
            Arc::new(configs.clone()),
            aura::hitl::PendingApprovals::new(),
        ),
        RuntimeStores::in_memory(),
    ));
    start_over(configs, runtime).await.unwrap()
}

/// Agent `a`, answered by `api`, with a probe entry of `settings` and a
/// `starter` entry whose background work holds, so its host starts runs
/// the probe entry did not start.
fn started_by_another_entry(api: &wiremock::MockServer, settings: serde_json::Value) -> Config {
    answered_by(
        openai_agent(
            "a",
            vec![
                entry(None, settings),
                entry(Some("starter"), serde_json::json!({"background": "hold"})),
            ],
        ),
        api,
    )
}

/// The `starter` entry's host, once its background work has run.
async fn starter(h: &Harness) -> HostHandle {
    eventually("the starter's background work ran", || {
        h.log.count("background starter") == 1
    })
    .await;
    h.log.hosts_of("background starter").pop().unwrap()
}

#[tokio::test]
async fn a_run_another_entry_starts_gets_its_others_tools_and_guidance() {
    let api = fake_openai().await;
    let configs = vec![started_by_another_entry(
        &api,
        serde_json::json!({
            "own": ["probe_search"],
            "tools": ["probe_post"],
            "guidance": "Post sparingly.",
        }),
    )];
    let h = start_rig(configs).await;
    let host = starter(&h).await;
    let turn = host.await_turn(&host.session("C1")).await.unwrap();

    let handle = host
        .start_run(&turn, RunDescription::new("hello"))
        .await
        .unwrap();

    assert_eq!(
        handle.outcome().await,
        RunOutcome::Completed {
            content: "hi".to_owned()
        }
    );
    let body = the_model_request(&api).await;
    let tools = offered_tools(&body);
    assert!(tools.contains(&"probe_post"), "{tools:?}");
    assert!(!tools.contains(&"probe_search"), "{tools:?}");
    assert!(
        body["messages"].to_string().contains("Post sparingly."),
        "{body}"
    );
    assert_eq!(h.log.count("begin_run probe"), 1, "{:?}", h.log.calls());
}

#[tokio::test]
async fn a_begin_run_refused_under_fail_refuses_another_entrys_start() {
    let api = fake_openai().await;
    let configs = vec![started_by_another_entry(
        &api,
        serde_json::json!({"tools": ["probe_post"], "begin": "fail"}),
    )];
    let h = start_rig(configs).await;
    let host = starter(&h).await;
    let turn = host.await_turn(&host.session("C1")).await.unwrap();

    let refused = host
        .start_run(&turn, RunDescription::new("hello"))
        .await
        .err()
        .unwrap();

    assert!(
        matches!(&refused, StartError::Failed { message } if message.contains("plugin `probe` refused the run: no budget")),
        "{refused:?}"
    );
    assert_eq!(h.log.count("begin_run probe"), 1);
    assert!(api.received_requests().await.unwrap().is_empty());
}

// ---------------------------------------------------------------------------
// Routes
// ---------------------------------------------------------------------------

/// A route the probe echoes, and the routes that script the probe's answer.
fn probe_routes() -> serde_json::Value {
    serde_json::json!([
        {"method": "POST", "path": "messages"},
        {"method": "POST", "path": "fails"},
        {"method": "POST", "path": "panics"},
        {"method": "POST", "path": "hangs"},
        {"method": "POST", "path": "holds"},
        {"method": "POST", "path": "bad-status"},
        {"method": "POST", "path": "switching"},
        {"method": "POST", "path": "bad-header"},
    ])
}

/// A server host whose one probe instance, keyed `A1` on agent `a`,
/// declares `routes`.
async fn routed(routes: serde_json::Value, mounting: Mounting) -> Harness {
    let configs = vec![agent(
        "a",
        vec![entry(
            None,
            serde_json::json!({"key": "A1", "routes": routes}),
        )],
    )];
    let (runtime, _) = answering_runtime(&configs);
    start_mounted(configs, runtime, mounting).await.unwrap()
}

/// Serves `router` on an ephemeral port for the rest of the test and
/// returns its origin.
async fn serve(router: axum::Router) -> String {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let origin = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
    origin
}

/// `router`'s answer to `method` on `path`, without a socket.
async fn call(
    router: axum::Router,
    method: &str,
    path: &str,
    body: Vec<u8>,
) -> (axum::http::StatusCode, axum::http::HeaderMap, bytes::Bytes) {
    use tower::ServiceExt;
    let request = axum::http::Request::builder()
        .method(method)
        .uri(path)
        .body(axum::body::Body::from(body))
        .unwrap();
    let response = router.oneshot(request).await.unwrap();
    let (parts, body) = response.into_parts();
    let body = axum::body::to_bytes(body, usize::MAX).await.unwrap();
    (parts.status, parts.headers, body)
}

async fn within<T>(future: impl Future<Output = T>) -> T {
    tokio::time::timeout(Duration::from_secs(10), future)
        .await
        .expect("timed out")
}

#[tokio::test]
async fn routes_answer_their_own_path_by_method() {
    let h = routed(probe_routes(), Mounting::default()).await;
    let api = serve(h.host.api_router()).await;
    let client = reqwest::Client::new();
    let base = format!("{api}/plugins/probe/A1");

    let echoed: serde_json::Value = client
        .post(format!("{base}/messages?validationToken=a%20b&x=1"))
        .header("x-probe", "p1")
        .body("{}")
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(echoed["path"], "messages");
    assert_eq!(echoed["query"], "validationToken=a%20b&x=1");
    assert_eq!(echoed["method"], "POST");
    assert_eq!(echoed["probe"], "p1");
    assert_eq!(echoed["body"], "{}");

    for path in [
        "plugins/probe/A1/messagesx",
        "plugins/probe/A1/messages/more",
        "plugins/probe/A1/nothing",
        "plugins/probe/A1/",
        "plugins/probe/B2/messages",
        "plugins/other/A1/messages",
    ] {
        let status = client
            .post(format!("{api}/{path}"))
            .send()
            .await
            .unwrap()
            .status();
        assert_eq!(status, 404, "{path}");
    }
    for method in [
        reqwest::Method::GET,
        reqwest::Method::HEAD,
        reqwest::Method::PUT,
        reqwest::Method::from_bytes(b"PURGE").unwrap(),
    ] {
        let refused = client
            .request(method.clone(), format!("{base}/messages"))
            .send()
            .await
            .unwrap();
        assert_eq!(refused.status(), 405, "{method}");
        assert_eq!(refused.headers()["allow"], "POST", "{method}");
    }
    let calls = h.log.calls();
    assert_eq!(h.log.count("http"), 1, "{calls:?}");
    assert_eq!(h.log.count("routes probe"), 1, "{calls:?}");
    let at = |wanted: &str| calls.iter().position(|call| call == wanted).unwrap();
    assert!(at("start probe") < at("routes probe"), "{calls:?}");
}

#[tokio::test]
async fn routes_mount_on_the_plugin_listener_when_one_runs_and_on_the_api_listener_otherwise() {
    let client = reqwest::Client::new();
    let status = |url: String| {
        let request = client.post(url);
        async move { request.send().await.unwrap().status() }
    };

    let h = routed(
        probe_routes(),
        Mounting {
            plugin_listener: true,
            ..Mounting::default()
        },
    )
    .await;
    let api = serve(h.host.api_router()).await;
    let plugins = serve(h.host.plugin_router()).await;
    assert_eq!(
        status(format!("{plugins}/plugins/probe/A1/messages")).await,
        200
    );
    assert_eq!(
        status(format!("{api}/plugins/probe/A1/messages")).await,
        404
    );

    let h = routed(probe_routes(), Mounting::default()).await;
    let api = serve(h.host.api_router()).await;
    assert_eq!(
        status(format!("{api}/plugins/probe/A1/messages")).await,
        200
    );
}

#[tokio::test]
async fn the_plugin_listener_serves_routes_alone_and_503_once_shutdown_begins() {
    let h = routed(
        probe_routes(),
        Mounting {
            plugin_listener: true,
            ..Mounting::default()
        },
    )
    .await;
    let plugins = serve(h.host.plugin_router()).await;
    let api = serve(h.host.api_router()).await;
    let client = reqwest::Client::new();

    for path in [
        "/healthz",
        "/health",
        "/aura/info",
        "/v1/models",
        "/",
        "/plugins",
    ] {
        let status = client
            .get(format!("{plugins}{path}"))
            .send()
            .await
            .unwrap()
            .status();
        assert_eq!(status, 404, "{path}");
    }

    h.shutdown.cancel();

    for url in [
        format!("{plugins}/plugins/probe/A1/messages"),
        format!("{api}/plugins/probe/A1/messages"),
    ] {
        let status = client.post(&url).send().await.unwrap().status();
        assert_eq!(status, 503, "{url}");
    }
    assert_eq!(h.log.count("http"), 0);
}

#[tokio::test]
async fn a_route_that_errs_panics_or_answers_an_invalid_status_gets_a_500() {
    let h = routed(probe_routes(), Mounting::default()).await;
    let (captured, _capturing) = capture(tracing::Level::ERROR);
    for path in ["fails", "panics", "bad-status", "switching", "bad-header"] {
        let (status, _, body) = call(
            h.host.api_router(),
            "POST",
            &format!("/plugins/probe/A1/{path}"),
            Vec::new(),
        )
        .await;
        assert_eq!(status, 500, "{path}");
        let body: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(body["error"]["type"], "internal_error", "{body}");
        assert_eq!(
            body["error"]["message"], "the plugin failed to answer",
            "{body}"
        );
    }
    let logged = captured.text();
    assert!(logged.contains("the upstream refused"), "{logged}");
    let [row] = h.host.health().try_into().unwrap();
    assert_eq!(row.status, PluginStatus::Running);
}

#[tokio::test(start_paused = true)]
async fn a_route_whose_response_takes_longer_than_twelve_seconds_gets_a_500() {
    let h = routed(probe_routes(), Mounting::default()).await;
    let began = tokio::time::Instant::now();

    let (status, _, _) = call(
        h.host.api_router(),
        "POST",
        "/plugins/probe/A1/hangs",
        Vec::new(),
    )
    .await;

    assert_eq!(status, 500);
    assert_eq!(began.elapsed(), Duration::from_secs(12));
}

#[tokio::test]
async fn a_body_above_two_mib_is_refused_with_413_before_the_plugin_sees_it() {
    let h = routed(probe_routes(), Mounting::default()).await;
    let limit = 2 * 1024 * 1024;

    let (fits, _, _) = call(
        h.host.api_router(),
        "POST",
        "/plugins/probe/A1/messages",
        vec![b'x'; limit],
    )
    .await;
    let (refused, _, _) = call(
        h.host.api_router(),
        "POST",
        "/plugins/probe/A1/messages",
        vec![b'x'; limit + 1],
    )
    .await;

    assert_eq!(fits, 200);
    assert_eq!(refused, 413);
    assert_eq!(h.log.count("http probe POST messages"), 1);
}

#[tokio::test(start_paused = true)]
async fn a_body_that_does_not_arrive_in_time_gets_a_408_and_leaves_the_drain() {
    use tower::ServiceExt;

    let h = routed(probe_routes(), Mounting::default()).await;
    let trickle = futures_util::stream::once(async {
        Ok::<_, std::io::Error>(bytes::Bytes::from_static(b"{"))
    })
    .chain(futures_util::stream::pending());
    let request = axum::http::Request::builder()
        .method("POST")
        .uri("/plugins/probe/A1/messages")
        .header("content-length", "100000")
        .body(axum::body::Body::from_stream(trickle))
        .unwrap();
    let began = tokio::time::Instant::now();

    let response = tokio::time::timeout(
        super::routes::BODY_READ_TIMEOUT * 2,
        h.host.api_router().oneshot(request),
    )
    .await
    .expect("the host bounds the body read")
    .unwrap();

    assert_eq!(response.status(), 408);
    assert_eq!(began.elapsed(), super::routes::BODY_READ_TIMEOUT);
    assert_eq!(h.log.count("http probe POST messages"), 0);
    within(h.tracker.wait_for_drain()).await;
}

#[tokio::test]
async fn a_route_request_holds_the_drain_until_its_response_is_ready() {
    use futures_util::FutureExt;

    let h = routed(probe_routes(), Mounting::default()).await;
    let answered = tokio::spawn(call(
        h.host.api_router(),
        "POST",
        "/plugins/probe/A1/holds",
        Vec::new(),
    ));
    eventually("the plugin took the request", || {
        h.log.count("http probe POST holds") == 1
    })
    .await;

    assert!(
        h.tracker.wait_for_drain().now_or_never().is_none(),
        "the request counts in the drain"
    );
    h.log.gate.cancel();
    assert_eq!(within(answered).await.unwrap().0, 200);
    within(h.tracker.wait_for_drain()).await;
}

#[tokio::test]
async fn startup_refuses_routes_it_cannot_mount() {
    let one = |settings: serde_json::Value| vec![agent("a", vec![entry(None, settings)])];
    let keyed = |routes: serde_json::Value| one(serde_json::json!({"key": "A1", "routes": routes}));
    let cases = [
        (
            one(serde_json::json!({"routes": [{"method": "POST", "path": "card"}]})),
            "agent 'a': plugin `probe`: it declares routes but start returned no instance key \
             to mount them under",
        ),
        (
            keyed(serde_json::json!([{"method": "POST", "path": "/card"}])),
            "agent 'a': plugin `probe`: the route path `/card` is not segments of A-Z, a-z, 0-9, \
             `.`, `_`, `~` and `-` joined by `/`",
        ),
        (
            keyed(serde_json::json!([
                {"method": "POST", "path": "v1"},
                {"method": "POST", "path": "v1"},
            ])),
            "agent 'a': plugin `probe`: it declares POST `v1` twice",
        ),
        (
            one(serde_json::json!({"key": "A1", "panics": ["routes"]})),
            "agent 'a': plugin `probe`: routes panicked: the probe panicked in routes",
        ),
    ];
    for (configs, expected) in cases {
        let refused = error_of(start(configs).await);
        assert_eq!(refused, expected);
    }
}
