//! The plugin host: Aura's side of the plugin API.
//!
//! At startup the host builds one instance per agent and `[[plugins]]` entry
//! and starts them all at once. It runs their background work for as long as
//! the process serves, starts the runs they ask for on the runtime, and gives
//! runs of their agent the tools they offer.

mod instance;
mod registry;
mod routes;
mod runs;
mod state;
#[cfg(test)]
mod tests;

use std::collections::HashMap;
use std::panic::AssertUnwindSafe;
use std::sync::{Arc, OnceLock, Weak};
use std::time::Duration;

use async_trait::async_trait;
use aura::runtime::AgentRuntime;
use aura::session_store::{EventBus, RecordStore};
use aura_config::Config;
use aura_events::{NativeToolOverview, PluginOverview, PluginStatus};
use aura_plugin::host::{BusBackend, KvBackend, RecordBackend};
use aura_plugin::{
    AgentView, CancelCause, Host, HostHandle, Plugin, PluginBus, PluginEntry, PluginError,
    PluginKv, PluginRecords, PluginSession, ReportedStatus, RunDescription, RunHandle, RunId,
    START_TIMEOUT, SessionId, SessionTurn, ShuttingDown, StartError,
};
use backon::{BackoffBuilder, ExponentialBuilder};
use futures_util::FutureExt;
use futures_util::future::BoxFuture;
use serde::Serialize;
use tokio_util::sync::CancellationToken;
use tracing::Instrument;

use crate::types::{ActiveRequestGuard, ActiveRequestTracker};
use instance::Instance;
pub use routes::RouteDeps;
pub use runs::PluginRun;

const BACKGROUND_BACKOFF: Duration = Duration::from_secs(1);
const MAX_BACKGROUND_BACKOFF: Duration = Duration::from_secs(60);
/// Background work that ran this long before it ended restarts at the first
/// backoff step again.
const BACKGROUND_STABLE: Duration = Duration::from_secs(60);

pub struct HostDeps {
    pub runtime: Arc<AgentRuntime>,
    pub records: Arc<dyn RecordStore>,
    pub bus: Arc<dyn EventBus>,
    pub shutdown: CancellationToken,
    pub tracker: Arc<ActiveRequestTracker>,
    pub streaming_timeout: Option<Duration>,
}

pub struct PluginHost {
    shared: Option<Arc<Shared>>,
    /// The name of every plugin compiled into this build and of every
    /// instance.
    reserved: Vec<String>,
}

pub(crate) struct Shared {
    runtime: Arc<AgentRuntime>,
    kv: Arc<dyn KvBackend>,
    records: Arc<dyn RecordBackend>,
    bus: Arc<dyn BusBackend>,
    shutdown: CancellationToken,
    tracker: Arc<ActiveRequestTracker>,
    streaming_timeout: Option<Duration>,
    instances: Vec<Arc<Instance>>,
    turns: Arc<runs::Turns>,
    route_deps: RouteDeps,
    routes: OnceLock<routes::RouteTable>,
}

/// Drops every instance at once. An instance's drop may block until what it
/// runs has stopped, as a gRPC instance waits for its process, so dropping
/// them one after another would add their stop times together. The route
/// table goes first, since it holds the routed instances too.
impl Drop for Shared {
    fn drop(&mut self) {
        drop(self.routes.take());
        let instances = std::mem::take(&mut self.instances);
        std::thread::scope(|scope| {
            for instance in instances {
                scope.spawn(move || drop(instance));
            }
        });
    }
}

#[derive(Debug, thiserror::Error)]
#[error("{0}")]
pub struct PluginStartupError(String);

/// One row of `/health`'s plugin list.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct PluginHealth {
    pub agent: String,
    pub id: String,
    /// The name the instance serves under.
    pub plugin: String,
    pub status: PluginStatus,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
}

impl PluginHost {
    /// A host with no plugins, for a process that loads none.
    pub fn none() -> Self {
        Self {
            shared: None,
            reserved: registry::plugins()
                .iter()
                .map(|plugin| plugin.name().to_owned())
                .collect(),
        }
    }

    /// Builds an instance for every `[[plugins]]` entry of `configs` and
    /// starts them. Startup fails for an unknown plugin, invalid settings, a
    /// panic in `configure`, `tool_catalog` or `name`, two
    /// entries of one agent registering one tool name, two instances that
    /// name themselves alike but run different code, two instances under one
    /// name that return one instance key, a failed `start`, and routes the
    /// host cannot mount, such as a path declared twice. The routes mount on
    /// [`api_router`](Self::api_router) and
    /// [`plugin_router`](Self::plugin_router).
    pub async fn start(
        configs: &[Config],
        deps: HostDeps,
        routes: RouteDeps,
    ) -> Result<Self, PluginStartupError> {
        Self::start_with_plugins(registry::plugins(), configs, deps, routes).await
    }

    /// [`start`](Self::start) over `plugins` in place of the plugins
    /// compiled into this build. The names of `plugins` are the reserved
    /// ones.
    pub async fn start_with_plugins(
        plugins: Vec<Box<dyn Plugin>>,
        configs: &[Config],
        deps: HostDeps,
        route_deps: RouteDeps,
    ) -> Result<Self, PluginStartupError> {
        let instances = configure(&plugins, configs)?;
        let records = Arc::new(state::SessionStoreRecords(deps.records));
        let shared = Arc::new(Shared {
            runtime: deps.runtime,
            kv: Arc::clone(&records) as _,
            records,
            bus: Arc::new(state::SessionStoreBus(deps.bus)),
            shutdown: deps.shutdown,
            tracker: deps.tracker,
            streaming_timeout: deps.streaming_timeout,
            instances,
            turns: Arc::default(),
            route_deps,
            routes: OnceLock::new(),
        });
        shared.start_instances().await?;
        let mut reserved: Vec<String> = plugins
            .iter()
            .map(|plugin| plugin.name().to_owned())
            .collect();
        for instance in &shared.instances {
            if !reserved.contains(&instance.name) {
                reserved.push(instance.name.clone());
            }
        }
        Ok(Self {
            shared: Some(shared),
            reserved,
        })
    }

    /// The plugin routes the API listener serves (`routes::api_router`).
    pub fn api_router(&self) -> axum::Router {
        match &self.shared {
            Some(shared) => routes::api_router(shared),
            None => axum::Router::new(),
        }
    }

    /// The plugin listener's router (`routes::plugin_router`).
    pub fn plugin_router(&self) -> axum::Router {
        match &self.shared {
            Some(shared) => routes::plugin_router(shared),
            None => axum::Router::new(),
        }
    }

    fn instances(&self) -> impl Iterator<Item = &Arc<Instance>> {
        self.shared
            .iter()
            .flat_map(|shared| shared.instances.iter())
    }

    fn instance(&self, agent: &str, id: &str) -> Option<&Arc<Instance>> {
        self.instances()
            .find(|instance| instance.agent.id == agent && instance.id == id)
    }

    /// The instance key that entry `id` of `agent` returned from `start`.
    /// Its routes mount under `/plugins/{name}/{instance key}/`.
    pub fn instance_key(&self, agent: &str, id: &str) -> Option<String> {
        self.instance(agent, id)?
            .instance_key
            .get()?
            .as_ref()
            .map(|key| key.as_str().to_owned())
    }

    /// The namespace that holds the records and bus topics of entry `id` of
    /// `agent`. Its key-value entries are records in `{namespace}/kv`.
    pub fn namespace(&self, agent: &str, id: &str) -> Option<String> {
        let instance = self.instance(agent, id)?;
        Some(state::namespace(&instance.name, &instance.identity()))
    }

    /// Every instance's status, hidden agents included.
    pub fn health(&self) -> Vec<PluginHealth> {
        self.instances()
            .map(|instance| {
                let (status, reason) = instance.status();
                PluginHealth {
                    agent: instance.agent.id.clone(),
                    id: instance.id.to_string(),
                    plugin: instance.name.clone(),
                    status,
                    reason,
                }
            })
            .collect()
    }

    /// The plugin rows of `agent` for `/aura/info`.
    pub fn overviews(&self, agent: &str) -> Vec<PluginOverview> {
        self.instances()
            .filter(|instance| instance.agent.id == agent)
            .map(|instance| {
                let (status, reason) = instance.status();
                PluginOverview {
                    id: instance.id.to_string(),
                    plugin: instance.name.clone(),
                    status,
                    reason,
                }
            })
            .collect()
    }

    pub fn tool_overviews(&self, agent: &str) -> Vec<NativeToolOverview> {
        self.instances()
            .filter(|instance| instance.agent.id == agent)
            .flat_map(|instance| instance.catalog())
            .map(|tool| NativeToolOverview {
                name: tool.name.clone(),
                description: Some(tool.description.clone()),
            })
            .collect()
    }

    /// Calls `begin_run` on each instance of `agent` that gives `run.origin`
    /// a tool, and returns the run with their tools and guidance. The caller
    /// mints `run.run_id`.
    pub async fn begin_runs(
        &self,
        agent: &str,
        run: aura_plugin::RunInfo,
    ) -> Result<PluginRun, StartError> {
        match &self.shared {
            Some(shared) => shared.begin_runs(agent, run, None).await,
            None => Ok(PluginRun::without_plugins(run.run_id)),
        }
    }

    /// The reserved prefix of a compiled plugin or an instance's own name
    /// that reserves `session`, as `reserves` decides.
    pub fn reserved_prefix(&self, session: &SessionId) -> Option<String> {
        self.reserved
            .iter()
            .map(|name| format!("{name}:"))
            .find(|prefix| reserves(prefix, session))
    }
}

/// Whether `prefix`, a reserved name and its colon, reserves `session`. A
/// session under the prefix is reserved, and so is the name alone, since the
/// session of each lane of a chat is `{chat}:{agent}:{n}`.
fn reserves(prefix: &str, session: &SessionId) -> bool {
    let session = session.as_str();
    session.starts_with(prefix) || prefix.strip_suffix(':') == Some(session)
}

fn startup_error(message: String) -> PluginStartupError {
    PluginStartupError(message)
}

fn configure(
    plugins: &[Box<dyn Plugin>],
    configs: &[Config],
) -> Result<Vec<Arc<Instance>>, PluginStartupError> {
    let mut instances = Vec::new();
    let mut named: HashMap<String, Arc<Instance>> = HashMap::new();
    for config in configs {
        let agent = AgentView {
            id: config.agent_id().to_owned(),
            has_hitl: may_raise_approvals(config),
        };
        let mut tool_owners: HashMap<String, aura_config::PluginId> = HashMap::new();
        for entry in &config.plugins {
            let plugin = plugins
                .iter()
                .find(|plugin| plugin.name() == entry.name)
                .ok_or_else(|| {
                    startup_error(format!(
                        "agent '{}': plugin `{}` is not compiled into this build",
                        agent.id, entry.name
                    ))
                })?;
            let id = entry
                .id()
                .map_err(|error| startup_error(format!("agent '{}': {error}", agent.id)))?;
            let plugin_entry = PluginEntry {
                id: id.to_string(),
                agent: agent.clone(),
                settings: entry.settings.to_value(),
            };
            let instance = instance::guarded_sync("configure", || plugin.configure(plugin_entry))
                .and_then(|configured| configured)
                .and_then(|inner| Instance::new(id.clone(), plugin.name(), agent.clone(), inner))
                .map_err(|error| {
                    startup_error(format!("agent '{}': plugin `{id}`: {error}", agent.id))
                })?;
            for tool in instance.catalog() {
                if let Some(owner) = tool_owners.insert(tool.name.clone(), instance.id.clone()) {
                    return Err(startup_error(format!(
                        "agent '{}': plugins `{owner}` and `{}` both register the tool `{}`",
                        agent.id, instance.id, tool.name
                    )));
                }
            }
            let instance = Arc::new(instance);
            if instance.code.is_some() {
                let holder = named
                    .entry(instance.name.clone())
                    .or_insert_with(|| Arc::clone(&instance));
                if holder.code != instance.code {
                    return Err(startup_error(format!(
                        "plugins {} and {} run different code under the name `{}`; run one build \
                         under each name",
                        label(holder),
                        label(&instance),
                        instance.name
                    )));
                }
            }
            instances.push(instance);
        }
    }
    Ok(instances)
}

/// Whether the agent's runs may raise approvals. A new approval source
/// joins `[hitl]` here.
fn may_raise_approvals(config: &Config) -> bool {
    config.hitl.is_some()
}

/// `` `{entry id}` on agent '{agent}' ``, naming `instance` in an error.
fn label(instance: &Instance) -> String {
    format!("`{}` on agent '{}'", instance.id, instance.agent.id)
}

/// An instance key: 1 to 128 of `[A-Za-z0-9_-]`, safe in a route path, a
/// session id and a key-value name.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub(crate) struct InstanceKey(String);

impl InstanceKey {
    /// `key` as an instance key, or `key` back when it is not one.
    pub(crate) fn parse(key: String) -> Result<Self, String> {
        let valid = (1..=128).contains(&key.len())
            && key
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-');
        if valid { Ok(Self(key)) } else { Err(key) }
    }

    pub(crate) fn as_str(&self) -> &str {
        &self.0
    }
}

impl std::fmt::Display for InstanceKey {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl Shared {
    fn instances_of<'a>(&'a self, agent: &'a str) -> impl Iterator<Item = &'a Arc<Instance>> {
        self.instances
            .iter()
            .filter(move |instance| instance.agent.id == agent)
    }

    /// The host `instance` calls. Its sessions and the namespace of its
    /// key-value entries, records and topics come from the instance key, so
    /// it is built only once `start` has returned.
    fn host(self: &Arc<Self>, instance: &Arc<Instance>) -> HostHandle {
        let namespace = state::namespace(&instance.name, &instance.identity());
        Arc::new(InstanceHost {
            shared: Arc::downgrade(self),
            instance: Arc::downgrade(instance),
            id: instance.id.clone(),
            agent: instance.agent.clone(),
            session_prefix: instance.session_prefix(),
            shutdown: self.shutdown.clone(),
            tracker: Arc::clone(&self.tracker),
            kv: PluginKv::new(Arc::clone(&self.kv), state::kv_namespace(&namespace)),
            records: PluginRecords::new(Arc::clone(&self.records), namespace.clone()),
            bus: PluginBus::new(Arc::clone(&self.bus), namespace),
        })
    }

    /// Starts every instance at once, each within [`START_TIMEOUT`] and
    /// retrying a transient failure within it, then checks the instance
    /// keys, gives each instance its host, reads and checks the routes, and
    /// starts background work. A failed start fails startup, and so does an
    /// instance key outside the allowed set. Two instances under one name
    /// with one key fail startup, since they would share one identity.
    async fn start_instances(self: &Arc<Self>) -> Result<(), PluginStartupError> {
        let started = futures_util::future::join_all(
            self.instances
                .iter()
                .map(|instance| instance.start(START_TIMEOUT)),
        )
        .await;

        let mut holders: HashMap<(&str, InstanceKey), String> = HashMap::new();
        for (instance, started) in self.instances.iter().zip(started) {
            let key = started.and_then(|started| match started.instance_key {
                Some(key) => InstanceKey::parse(key).map(Some).map_err(|key| {
                    PluginError::new(format!(
                        "start returned the instance key `{key}`, which is not 1 to 128 of \
                         A-Z, a-z, 0-9, `_` and `-`"
                    ))
                }),
                None => Ok(None),
            });
            let key = key.map_err(|error| {
                startup_error(format!(
                    "agent '{}': plugin `{}` failed to start: {error}",
                    instance.agent.id, instance.id
                ))
            })?;
            if let Some(key) = &key {
                let label = label(instance);
                if let Some(holder) =
                    holders.insert((instance.name.as_str(), key.clone()), label.clone())
                {
                    return Err(startup_error(format!(
                        "plugins {holder} and {label} both serve the app with instance key \
                         `{key}`"
                    )));
                }
            }
            let _ = instance.instance_key.set(key);
            instance.set_host(self.host(instance));
        }

        let table = routes::RouteTable::build(&self.instances)?;
        let _ = self.routes.set(table);

        for instance in &self.instances {
            if let Some(host) = instance.host() {
                self.run_background(instance, host);
            }
        }
        Ok(())
    }

    /// Runs the instance's background work with `host` until it returns `Ok`
    /// or shutdown begins, restarting it with backoff and the same host each
    /// time it errs or panics, and marking the instance degraded meanwhile.
    /// The first attempt is
    /// polled once here, so an instance with no background work is `running`
    /// by the time startup ends.
    fn run_background(self: &Arc<Self>, instance: &Arc<Instance>, host: HostHandle) {
        let stop = self.shutdown.child_token();
        let attempt = {
            let (instance, stop) = (Arc::clone(instance), stop.clone());
            move || {
                let (instance, host, stop) =
                    (Arc::clone(&instance), Arc::clone(&host), stop.clone());
                async move {
                    AssertUnwindSafe(instance.inner.run_background(host, stop))
                        .catch_unwind()
                        .await
                }
                .boxed()
            }
        };
        let mut began = tokio::time::Instant::now();
        let mut first = attempt();
        let early = (&mut first).now_or_never();
        if matches!(early, Some(Ok(Ok(())))) && !stop.is_cancelled() {
            background_finished(instance);
            return;
        }
        let instance = Arc::clone(instance);
        self.tracker.track_task(tokio::spawn(async move {
            let mut ran = match early {
                Some(ran) => ran,
                None => first.await,
            };
            let restarts = backoff(BACKGROUND_BACKOFF, MAX_BACKGROUND_BACKOFF);
            let mut delays = restarts.build();
            loop {
                if stop.is_cancelled() {
                    return;
                }
                let reason = match ran {
                    Ok(Ok(())) => {
                        background_finished(&instance);
                        return;
                    }
                    Ok(Err(error)) => error.message,
                    Err(panic) => format!(
                        "the background work panicked: {}",
                        aura::runtime::panic_message(&*panic)
                    ),
                };
                instance.set_status(PluginStatus::Degraded, Some(reason));
                if began.elapsed() >= BACKGROUND_STABLE {
                    delays = restarts.build();
                }
                let delay = delays.next().unwrap_or(MAX_BACKGROUND_BACKOFF);
                tokio::select! {
                    () = stop.cancelled() => return,
                    () = tokio::time::sleep(delay) => {}
                }
                began = tokio::time::Instant::now();
                ran = attempt().await;
            }
        }));
    }
}

/// Waits that start at `first` and double toward `cap`. Jitter lengthens
/// each wait by up to its own length, so the steps stop at half of `cap` and
/// every wait falls between `first` and `cap`.
pub(crate) fn backoff(first: Duration, cap: Duration) -> ExponentialBuilder {
    ExponentialBuilder::new()
        .with_min_delay(first)
        .with_max_delay(cap / 2)
        .with_jitter()
        .without_max_times()
}

/// Background work that returned `Ok` has nothing more to do.
fn background_finished(instance: &Instance) {
    tracing::debug!(
        plugin = %instance.id,
        agent = %instance.agent.id,
        "the plugin has no more background work"
    );
    instance.set_status(PluginStatus::Running, None);
}

/// What an instance reports for itself, as `/health` shows it.
fn plugin_status(status: ReportedStatus) -> PluginStatus {
    match status {
        ReportedStatus::Running => PluginStatus::Running,
        ReportedStatus::Standby => PluginStatus::Standby,
        ReportedStatus::Degraded => PluginStatus::Degraded,
    }
}

/// The host one instance calls. The instance keeps it, so it holds the
/// instance and the shared state weakly.
struct InstanceHost {
    shared: Weak<Shared>,
    instance: Weak<Instance>,
    /// The instance's entry id.
    id: aura_config::PluginId,
    agent: AgentView,
    /// `{name}:{identity}:`.
    session_prefix: String,
    shutdown: CancellationToken,
    tracker: Arc<ActiveRequestTracker>,
    kv: PluginKv,
    records: PluginRecords,
    bus: PluginBus,
}

#[async_trait]
impl Host for InstanceHost {
    fn agent(&self) -> &AgentView {
        &self.agent
    }

    fn shutdown(&self) -> CancellationToken {
        self.shutdown.child_token()
    }

    fn set_status(&self, status: ReportedStatus, reason: Option<String>) {
        if let Some(instance) = self.instance.upgrade() {
            instance.set_status(plugin_status(status), reason);
        }
    }

    fn session(&self, rest: &str) -> PluginSession {
        let id = SessionId::new(format!("{}{rest}", self.session_prefix))
            .expect("a session under a plugin's name is never blank");
        PluginSession::new(id)
    }

    async fn await_turn(&self, session: &PluginSession) -> Result<SessionTurn, ShuttingDown> {
        let shared = self.shared.upgrade().ok_or(ShuttingDown)?;
        if self.shutdown.is_cancelled() {
            return Err(ShuttingDown);
        }
        tokio::select! {
            () = self.shutdown.cancelled() => Err(ShuttingDown),
            guard = shared.turns.take(session.id()) => Ok(SessionTurn::new(session.clone(), guard)),
        }
    }

    async fn start_run(
        &self,
        turn: &SessionTurn,
        run: RunDescription,
    ) -> Result<RunHandle, StartError> {
        let (Some(shared), Some(instance)) = (self.shared.upgrade(), self.instance.upgrade())
        else {
            return Err(StartError::ShuttingDown);
        };
        shared.start_run(&instance, turn, run).await
    }

    /// Stops the run through the runtime for `CancelCause::External`,
    /// once the instance is known to have started it.
    fn cancel_run(&self, run: RunId, reason: Option<String>) -> bool {
        let (Some(shared), Some(instance)) = (self.shared.upgrade(), self.instance.upgrade())
        else {
            return false;
        };
        instance.holds_run(&run) && shared.runtime.cancel(&run, CancelCause::External, reason)
    }

    fn spawn(&self, task: BoxFuture<'static, ()>) {
        let active = ActiveRequestGuard::waiting(Arc::clone(&self.tracker));
        let span = tracing::info_span!(
            "plugin.task",
            plugin = %self.id,
            agent = %self.agent.id,
        );
        self.tracker.track_task(tokio::spawn(
            async move {
                let _active = active;
                task.await;
            }
            .instrument(span),
        ));
    }

    fn kv(&self) -> PluginKv {
        self.kv.clone()
    }

    fn records(&self) -> PluginRecords {
        self.records.clone()
    }

    fn bus(&self) -> PluginBus {
        self.bus.clone()
    }
}
