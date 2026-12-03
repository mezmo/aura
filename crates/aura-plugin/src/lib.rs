//! The traits an Aura plugin implements and the host interface it calls.
//!
//! A plugin connects an agent to an outside app, gives the agent's runs
//! tools, or both. Each plugin is a [`Plugin`] compiled into the server, and
//! each `[[plugins]]` entry that names it on an agent becomes one
//! [`PluginInstance`]. The instance reaches Aura only through its [`Host`].
//!
//! # Plugins and entries
//!
//! An agent enables a plugin with a `[[plugins]]` entry in its config.
//! `name` picks the plugin by [`Plugin::name`]. `id` is the entry's id. It
//! defaults to the name and is 1 to 64 of `[a-z0-9_-]`, unique among the
//! agent's entries, so one agent can enable a plugin twice under two ids. A
//! failed [`PluginInstance::start`] fails startup, and a failed
//! [`PluginInstance::begin_run`] refuses its run. `settings` is a table only
//! the plugin reads, which [`Plugin::configure`] receives as JSON.
//!
//! This crate depends on `aura-events`, whose event and id types it
//! re-exports, and never on the agent runtime. A plugin builds without
//! Aura's agent, provider and MCP code and reaches all of it through the
//! host. A plugin joins the build through the server's plugin registry,
//! which lists every plugin compiled into the server.
//!
//! # Lifecycle
//!
//! At startup the host builds and starts every entry of every agent in this
//! order.
//!
//! 1. [`Plugin::configure`] checks one entry and returns its instance. It
//!    gets a [`PluginEntry`] with the entry's id, the [`AgentView`] of its
//!    agent and its settings. It does no I/O, and an error fails startup.
//! 2. Right after `configure`, the host reads
//!    [`PluginInstance::tool_catalog`] and [`PluginInstance::name`] once
//!    each.
//! 3. The host calls [`PluginInstance::start`] on every instance at once,
//!    each within [`START_TIMEOUT`]. `start`
//!    does the instance's first I/O, such as checking its credentials with
//!    its app.
//! 4. `start` may return an instance key in [`Started`], a stable name for
//!    the app the instance serves. The key names the instance's sessions,
//!    the namespace of its shared state and its route prefix, so every pod
//!    that serves one app shares them.
//! 5. For each instance that started, the host builds one [`HostHandle`] and
//!    passes that same handle to every later call that takes one.
//! 6. The host reads [`PluginInstance::routes`] once and mounts them.
//! 7. The host calls [`PluginInstance::run_background`] and restarts it each
//!    time it fails, until it returns `Ok` or shutdown begins.
//!
//! After startup the host calls [`PluginInstance::begin_run`] for each run
//! of the agent that gets the instance's tools, and
//! [`PluginInstance::handle_http`] for each request to the instance's
//! routes. These calls can overlap, so an instance guards its own state.
//!
//! Shutdown cancels [`Host::shutdown`] and the `stop` token that
//! `run_background` gets, and an instance has no other stop signal. From then
//! on [`Host::await_turn`] refuses and routes answer 503. The grace period
//! waits for every task given to [`Host::spawn`].
//!
//! # Names
//!
//! Each instance serves under a name, its plugin's [`Plugin::name`] unless
//! [`PluginInstance::name`] gives an [`InstanceName`] of its own. The name
//! begins the instance's session ids, the namespace of its shared state, its
//! route prefix and the keys of its runs' trace fields. An instance's own
//! name has one dot and a plugin's has none, so the two never collide.
//!
//! # Tools and run scopes
//!
//! An instance lists every tool it can give in
//! [`PluginInstance::tool_catalog`], each a [`ToolSpec`] with a JSON Schema
//! for its arguments. Each tool's [`Audience`] picks the runs of the agent
//! that get it, either the runs the instance starts or chat completions and
//! the runs other entries start. No other run gets plugin tools. A run that
//! gets any of the instance's tools also gets a
//! [`RunScope`], the instance's state for that one run, and the
//! [`RunScope`] docs say where the host takes it from.
//!
//! The scope answers each of the run's calls to the instance's tools in
//! [`RunScope::call_tool`], so per-run state, such as a budget or a token,
//! lives on it and no run sees another's. [`RunScope::guidance`] is text the
//! host adds to the run's prompt, which every agent of the run reads. The
//! entry's id is the HITL namespace of its tools, so an agent's `[hitl]`
//! patterns gate them as `{entry id}:*`, and a pattern without a namespace
//! matches them by name.
//!
//! # Starting runs
//!
//! An instance can start runs of its agent, such as to answer a message from its app. [`Host::session`]
//! names a conversation as a [`PluginSession`] under the instance's prefix.
//! [`Host::await_turn`] waits for the session's turn on this pod, and
//! [`Host::start_run`] starts a run described by a [`RunDescription`] on that
//! turn. The [`RunHandle`] it returns streams the run's events and resolves
//! with its [`RunOutcome`].
//!
//! An ingress that answers a stream of messages hands them to an
//! [`inbox::Inbox`]. The inbox keeps each session's messages in order,
//! bounds how many it answers at once, and calls the plugin's
//! [`inbox::Answerer`] to prepare each run and deliver its answer.
//!
//! # Shared state
//!
//! Each instance has three stores in one namespace of its own, so no other
//! instance reads or writes them. The namespace joins the instance's
//! [name](crate#names) with its identity, which its sessions carry as well:
//! the instance key, or the entry id and agent for an instance without a
//! key.
//!
//! - [`Host::kv`] gives a [`PluginKv`] of small values that expire.
//! - [`Host::records`] gives [`PluginRecords`], values that expire, which a
//!   write can refuse to put over a live record and a read lists by group.
//! - [`Host::bus`] gives a [`PluginBus`] of topics, best-effort and in no
//!   order.
//!
//! All three sit on the server's session store, so pods share them when that
//! store is Redis. A store that is full may drop the entry or record that
//! expires soonest before its time to live runs out. Each call returns a
//! [`StoreError`] when it fails. The host bounds each call at 5 s, a bus
//! subscribe included, and retries nothing, so the plugin decides what a
//! failure means for its work.
//!
//! # HTTP routes
//!
//! An instance with an instance key can serve HTTP. It declares
//! [`RouteSpec`]s in [`PluginInstance::routes`], and the server mounts them
//! under `/plugins/{name}/{instance key}/`, with the instance's
//! [name](crate#names), on the plugin listener that operators expose, or on
//! the server's API listener when no plugin listener runs.
//! [`PluginInstance::handle_http`] answers each request to a declared route
//! with an [`HttpResponse`].

mod bus;
mod http;
pub mod inbox;
mod kv;
mod records;
mod run;

use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use futures::future::BoxFuture;
use tokio_util::sync::CancellationToken;

pub use aura_events::run::{CancelCause, SessionEvent};
pub use aura_events::{RunId, SessionId};
pub use bus::{MAX_PAYLOAD_LEN, PluginBus};
pub use http::{HttpMethod, HttpRequest, HttpResponse, RouteSpec};
pub use kv::{MAX_KEY_LEN, MAX_TTL, MAX_VALUE_LEN, MIN_TTL, PluginKv, StoreError};
pub use records::{
    MAX_LIST_BYTES, MAX_LIST_LIMIT, MAX_RECORD_VALUE_LEN, PluginRecords, RecordPage, RecordPut,
};
pub use run::{
    Audience, ChatRole, ChatTurn, RunDescription, RunHandle, RunInfo, RunOrigin, RunOutcome,
    RunScope, StartError, ToolCall, ToolFailure, ToolSpec,
};

/// The host side of the API: the backends a host implements for each
/// instance's shared state.
///
/// A plugin never needs it. A host, or a test double of one in a plugin's
/// tests, turns on the `host` feature, which also gives the constructors of
/// [`PluginKv`], [`PluginRecords`], [`PluginBus`], [`PluginSession`],
/// [`SessionTurn`] and [`RunHandle`].
#[cfg(feature = "host")]
pub mod host {
    pub use crate::bus::BusBackend;
    pub use crate::kv::KvBackend;
    pub use crate::records::{Expect, RecordBackend};
}

/// A kind of plugin, which an agent enables with `[[plugins]]` entries.
///
/// The host holds one value per kind for the life of the process and calls
/// [`configure`](Self::configure) once for each entry that names it.
pub trait Plugin: Send + Sync + 'static {
    /// The plugin's name in `[[plugins]]`, and the [name](crate#names) its
    /// instances serve under unless they give one of their own.
    ///
    /// An entry without an `id` takes the name as its id, so the name is 1 to
    /// 64 of `[a-z0-9_-]`. The server reserves the session prefix
    /// `{name}:`, so no chat client can name a plugin's session.
    fn name(&self) -> &'static str;

    /// Parses and checks one `[[plugins]]` entry, without I/O, and returns
    /// the instance that serves it.
    ///
    /// The host calls it once per entry, at startup, before any other call.
    /// The entry's settings arrive as a JSON object, with each float that
    /// has no fraction made an integer, so a settings type can take integers
    /// strictly. A plugin refuses an agent it cannot serve. An ingress, for
    /// one, refuses an agent that has [`AgentView::has_hitl`], since
    /// [`Host::start_run`] refuses that agent's runs.
    ///
    /// # Errors
    ///
    /// Returns a [`PluginError`] for an entry the plugin cannot serve, such
    /// as a missing or malformed setting. The host fails startup with its
    /// message, and a panic does the same.
    fn configure(&self, entry: PluginEntry) -> Result<Box<dyn PluginInstance>, PluginError>;
}

/// One `[[plugins]]` entry on one agent, as [`Plugin::configure`] receives
/// it.
#[derive(Clone)]
pub struct PluginEntry {
    /// The entry's id, as the [crate docs](crate#plugins-and-entries)
    /// describe it.
    pub id: String,
    /// The agent the entry is on.
    pub agent: AgentView,
    /// The entry's `settings` table, as a JSON object.
    pub settings: serde_json::Value,
}

impl std::fmt::Debug for PluginEntry {
    /// Prints the setting names alone, since their values may be secrets.
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PluginEntry")
            .field("id", &self.id)
            .field("agent", &self.agent)
            .field("settings", &Keys(&self.settings))
            .finish()
    }
}

/// Debug-prints a JSON object's keys alone, since its values may be secrets.
struct Keys<'a>(&'a serde_json::Value);

impl std::fmt::Debug for Keys<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self.0.as_object() {
            Some(object) => f.debug_set().entries(object.keys()).finish(),
            None => f.write_str("<redacted>"),
        }
    }
}

/// What a plugin may know about its agent. It never sees the agent's config,
/// which holds resolved API keys and MCP headers, or its system prompt.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AgentView {
    /// The agent's id on the server.
    pub id: String,
    /// Whether the agent's runs may raise approvals, such as through a
    /// `[hitl]` block.
    pub has_hitl: bool,
}

/// How long [`PluginInstance::start`] has to finish, retries included, 60 s.
pub const START_TIMEOUT: Duration = Duration::from_mins(1);

/// One plugin entry on one agent, for the life of the process.
///
/// [`Plugin::configure`] builds it, and the host then calls its methods in
/// the order the [crate docs](crate#lifecycle) give. Every method has a
/// default, so an instance implements only what it uses. The host shares the
/// instance across tasks, and its calls into it can overlap.
#[async_trait]
pub trait PluginInstance: Send + Sync {
    /// Does the instance's first I/O, such as checking its credentials with
    /// its app.
    ///
    /// The host calls it after [`tool_catalog`](Self::tool_catalog) and
    /// before any other method. Each call is one attempt. It returns
    /// [`PluginError::transient`] for a failure a later attempt may avoid,
    /// such as an app that did not answer, and [`PluginError::new`] for one
    /// no retry fixes. The host calls it again after a transient failure,
    /// waiting the failure's [`retry_after`](PluginError::retry_after), never
    /// under 500 ms, or a jittered backoff that starts at 500 ms and doubles
    /// up to 8 s, while the next attempt fits within [`START_TIMEOUT`].
    ///
    /// The [`Started::instance_key`] it returns names the app the instance
    /// serves. The host builds the instance's session ids, the namespace of
    /// its [`PluginKv`], [`PluginRecords`] and [`PluginBus`], and its route
    /// prefix from the key. An instance without a key takes the keyless
    /// identity of its entry id and agent. An instance that declares routes
    /// returns a key.
    ///
    /// The default does nothing and returns no key.
    ///
    /// # Errors
    ///
    /// The last failure fails startup. A panic is a failure no retry fixes.
    /// A key that is not
    /// 1 to 128 of `[A-Za-z0-9_-]` counts as a failed start, and two
    /// instances of one plugin that return the same key fail startup.
    ///
    /// # Cancellation
    ///
    /// The host drops the future once [`START_TIMEOUT`] passes, and the
    /// attempt fails with a transient error.
    async fn start(&self) -> Result<Started, PluginError> {
        Ok(Started::default())
    }

    /// Long-lived work, such as holding a socket open to the app, that runs
    /// until `stop` is cancelled.
    ///
    /// The host calls it after `start`, on every server process (pod) that
    /// loads the agent. `host` is the instance's [`HostHandle`]. The host shows the instance as
    /// `starting` until the work reports a status through
    /// [`Host::set_status`].
    ///
    /// Returning `Ok` says the instance has no more background work, so an
    /// instance with none returns at once. The host then reports the
    /// instance `running` and calls it no more.
    ///
    /// The host restarts work that errs or panics, with the same `host`. It
    /// waits a jittered backoff that starts at 1 s and doubles up to 60 s,
    /// and work that ran for 60 s or more starts the backoff over. It
    /// reports the instance `degraded`, with the failure's reason, until the
    /// work reports again. Tasks an earlier attempt spawned keep running, so
    /// state that bounds them, such as an [`inbox::Inbox`], belongs on the
    /// instance, built once. Work that
    /// retries on its own keeps running and reports through
    /// [`Host::set_status`].
    ///
    /// `stop` is cancelled when shutdown begins, and the host restarts
    /// nothing after that. The shutdown's grace period does not wait for
    /// this work, so work that must finish within it goes through
    /// [`Host::spawn`].
    ///
    /// The default returns `Ok` at once.
    ///
    /// # Errors
    ///
    /// An error's message is the reason the host shows for `degraded`.
    ///
    /// # Cancellation
    ///
    /// The host never waits for the future. One still pending once shutdown
    /// ends is aborted, or dropped as the process exits.
    async fn run_background(
        &self,
        _host: HostHandle,
        _stop: CancellationToken,
    ) -> Result<(), PluginError> {
        Ok(())
    }

    /// The routes this instance serves, each under
    /// `/plugins/{name}/{instance key}/`.
    ///
    /// The host reads them once, after `start`, from each instance. An
    /// instance that declares any must return an instance key from `start`.
    /// The default declares none.
    ///
    /// Startup fails for any of these:
    ///
    /// - routes on an instance whose `start` returned no instance key,
    /// - a path outside the rule on [`RouteSpec::path`],
    /// - one method and path declared twice,
    /// - a panic in this method.
    fn routes(&self) -> Vec<RouteSpec> {
        Vec::new()
    }

    /// Answers a request to one of [`routes`](Self::routes).
    ///
    /// The host strips the instance's prefix, so [`HttpRequest::path`] is the
    /// path below it as received, and passes the query on in
    /// [`HttpRequest::query`]. `host` is the instance's [`HostHandle`].
    /// For a request under the prefix, the host answers with the first of
    /// these that applies and does not call this method:
    ///
    /// - 503 once shutdown begins,
    /// - 404 for a path that no route answers,
    /// - 405, with an `Allow` header, for a method that no route on the path
    ///   takes,
    /// - 413 for a body above 2 MiB,
    /// - 408 for a body that has not arrived within 10 s.
    ///
    /// [`HttpResponse`] has an example. The response must be ready within
    /// 12 s, and the request holds the shutdown's grace period until then.
    ///
    /// The default answers 404.
    ///
    /// # Errors
    ///
    /// The caller gets a 500 for an error, a timeout, a panic, a status outside 100 to 999, or a header that is not
    /// valid HTTP. The host logs the error, and the caller never sees its
    /// message.
    ///
    /// # Cancellation
    ///
    /// The host drops the future when the response is not ready within 12 s,
    /// and when the caller closes its connection before the response is
    /// ready.
    async fn handle_http(
        &self,
        _host: HostHandle,
        _request: HttpRequest,
    ) -> Result<HttpResponse, PluginError> {
        Ok(HttpResponse::not_found())
    }

    /// Every tool this instance can give a run. Each run gets the catalog
    /// tools whose [`ToolSpec::audience`] takes it in.
    ///
    /// The host reads it once, right after [`Plugin::configure`] and before
    /// `start`, so the catalog cannot depend on what `start` learns. Startup
    /// fails for a name that two entries of one agent list, and for a panic.
    /// A catalog tool takes the place of an MCP tool of the same name on the
    /// agent. The default lists none.
    fn tool_catalog(&self) -> Vec<ToolSpec> {
        Vec::new()
    }

    /// A [name](crate#names) of the instance's own, such as the name of the
    /// outside code it runs. The default returns `None`.
    ///
    /// The host reads it once, right after [`Plugin::configure`]. A name
    /// stands for one code, so startup fails for two instances whose names
    /// match and whose [`InstanceName::code`]s differ. A plugin that returns
    /// a name reads the entry's `name` setting as an override. A panic fails
    /// startup.
    fn name(&self) -> Option<InstanceName> {
        None
    }

    /// The scope that answers this run's calls to the instance's tools.
    ///
    /// A run gets a scope from each instance that gives it one of its tools,
    /// as each tool's [`ToolSpec::audience`] decides. For a run the instance
    /// starts, the scope is its [`RunDescription::scope`], and the host calls
    /// this only when the description passes none. For any other run the
    /// scope comes from here.
    ///
    /// The host calls it before the run exists. It passes the instance's
    /// [`HostHandle`] and the run's [`RunInfo`], calls the instances of one
    /// agent at once and bounds each call at 10 s.
    ///
    /// The default fails, which suits an instance that has no tools or passes
    /// its own scope to every run that gets one.
    ///
    /// # Errors
    ///
    /// An error, a timeout or a panic refuses the run.
    async fn begin_run(
        &self,
        _host: HostHandle,
        _run: RunInfo,
    ) -> Result<Arc<dyn RunScope>, PluginError> {
        Err(PluginError::new("this plugin gives runs no tools"))
    }
}

/// A name an instance serves under in place of its plugin's, from
/// [`PluginInstance::name`], with the code it runs.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct InstanceName {
    name: String,
    code: String,
}

impl InstanceName {
    /// The most bytes each part of a name holds.
    const MAX_PART_LEN: usize = 64;

    /// `name` is `owner.name`, two parts of 1 to 64 of `[a-z0-9-]` joined by
    /// one dot. `code` stands for what the instance runs, such as a digest of
    /// its code.
    ///
    /// # Errors
    ///
    /// Returns a [`PluginError`] that quotes a `name` outside the rule.
    pub fn new(name: impl Into<String>, code: impl Into<String>) -> Result<Self, PluginError> {
        let name = name.into();
        if !Self::is_valid(&name) {
            return Err(PluginError::new(format!(
                "the name `{name}` is not two parts of 1 to {} of a-z, 0-9 and `-` joined by \
                 one dot, such as `acme.tickets`",
                Self::MAX_PART_LEN
            )));
        }
        Ok(Self {
            name,
            code: code.into(),
        })
    }

    /// Whether `name` meets the rule [`new`](Self::new) checks.
    #[must_use]
    pub fn is_valid(name: &str) -> bool {
        let part = |part: &str| {
            (1..=Self::MAX_PART_LEN).contains(&part.len())
                && part
                    .bytes()
                    .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
        };
        name.split_once('.')
            .is_some_and(|(owner, rest)| part(owner) && part(rest))
    }

    /// The name, `owner.name`.
    #[must_use]
    pub fn name(&self) -> &str {
        &self.name
    }

    /// What the instance runs under the name.
    #[must_use]
    pub fn code(&self) -> &str {
        &self.code
    }
}

/// What [`PluginInstance::start`] reports.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Started {
    /// A stable key for the external app this instance serves, 1 to 128 of
    /// `[A-Za-z0-9_-]`.
    pub instance_key: Option<String>,
}

/// A status an instance reports for itself.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ReportedStatus {
    /// The instance is serving.
    Running,
    /// The instance is ready to serve but held back, such as by the app's
    /// connection limit.
    Standby,
    /// The instance is up but failing, such as while it redials a dropped
    /// connection.
    Degraded,
}

/// The host a plugin instance calls, for its agent.
///
/// Each instance that started gets one [`HostHandle`]. Through it the
/// instance reads its agent, reports its status, starts runs on its
/// sessions, spawns work that shutdown waits for, and reaches its shared
/// state.
#[async_trait]
pub trait Host: Send + Sync {
    /// The agent the instance's entry is on.
    fn agent(&self) -> &AgentView;

    /// A token cancelled when shutdown begins.
    ///
    /// Each call returns a child token, so cancelling it cancels only that
    /// token.
    fn shutdown(&self) -> CancellationToken;

    /// Reports the instance's own status, with a reason for operators.
    ///
    /// `/health` and `/aura/info` show it. The host sets `starting` itself,
    /// `running` once background work returns `Ok`, and `degraded` when
    /// background work fails. It logs each change.
    fn set_status(&self, status: ReportedStatus, reason: Option<String>);

    /// The session `{name}:{identity}:{rest}`, with the instance's
    /// [name](crate#names), where `rest` names a conversation within the
    /// instance, such as a channel and thread.
    ///
    /// The identity is the instance key, or for an instance without one
    /// `{entry id}.{agent uuid}`, with the v5 UUID of the agent id. The
    /// namespace of its shared state carries the same identity. Neither an
    /// entry id nor an instance key holds a `.`, so the two forms never
    /// collide.
    fn session(&self, rest: &str) -> PluginSession;

    /// Waits for the session's turn on this pod.
    ///
    /// It resolves once every earlier turn for this session on this pod has
    /// dropped, in the order the calls came. Hold the turn until the run's
    /// answer is posted, so the session's next run reads that answer in its
    /// history.
    ///
    /// # Errors
    ///
    /// Returns [`ShuttingDown`] once shutdown begins, before the call or
    /// while it waits.
    ///
    /// # Cancellation
    ///
    /// Dropping the future gives up the call's place in the session's line.
    async fn await_turn(&self, session: &PluginSession) -> Result<SessionTurn, ShuttingDown>;

    /// Starts a run on the turn's session without waiting for it.
    ///
    /// The run carries [`RunOrigin::Plugin`] with the entry's id. Before it
    /// starts, the host gathers a [`RunScope`] from each instance of the
    /// agent that gives the run a tool. Every agent of the run reads
    /// [`RunDescription::run_prompt`] followed by every scope's guidance, and
    /// the run's events leave both out. [`RunDescription::history`] is the
    /// run's whole history, so earlier runs on the session reach the model
    /// only through those turns, and the run replays no skills an earlier run
    /// of the session loaded. The returned [`RunHandle`] follows the run.
    ///
    /// The run takes [`RunDescription::run_id`], or an id the host mints.
    /// Each id names one run, so a starter mints a fresh one for every start.
    ///
    /// The server's streaming timeout, `--streaming-timeout-secs`, bounds
    /// the run. The host sets each [`RunDescription::trace_fields`] pair on
    /// the run's `agent.stream` span under the key `{name}.{key}`, with the
    /// instance's [name](crate#names), and the run's log lines carry them.
    ///
    /// A run still live on the session holds the start back until the
    /// runtime has let it go, such as an earlier turn's run that is still
    /// ending.
    ///
    /// The host logs every start it refuses with [`StartError::Failed`] and
    /// each run's ending, so a plugin need not.
    ///
    /// # Errors
    ///
    /// - [`StartError::ShuttingDown`] means the runtime's drain has begun. A
    ///   start after shutdown begins but before the drain goes ahead, so a
    ///   message already taken up is answered within the grace period.
    /// - [`StartError::Failed`] refuses a session outside
    ///   `{name}:{identity}:`, every run of an agent with a `[hitl]` block,
    ///   since a plugin run has nobody to approve a gated tool, a run whose
    ///   `begin_run` failed, a [`RunDescription::run_id`] that names a run
    ///   the runtime still holds, and a run the runtime cannot start.
    ///
    /// # Cancellation
    ///
    /// Dropping the future before it resolves starts no run. Once the
    /// runtime takes the run, the future resolves without waiting again.
    async fn start_run(
        &self,
        turn: &SessionTurn,
        run: RunDescription,
    ) -> Result<RunHandle, StartError>;

    /// Stops a run this instance started, and returns whether it stopped
    /// it.
    ///
    /// The run ends `Cancelled` for [`CancelCause::External`] with
    /// `reason`. The host counts a run as this instance's from the moment the
    /// runtime takes it, before [`start_run`](Self::start_run) returns, until
    /// its outcome is known. A start still waiting under a
    /// [`RunDescription::run_id`] holds nothing, so this returns `false` for
    /// that id until the runtime takes the run. Returns `false` for a run
    /// another instance started, a run this pod does not hold, and a run
    /// whose stream has ended, which keeps the ending it earned.
    fn cancel_run(&self, run: RunId, reason: Option<String>) -> bool;

    /// Runs `task` in a `plugin.task` span.
    ///
    /// The shutdown's grace period waits for `task` from this call on, and
    /// the host aborts it if it still runs once the grace period and the
    /// runtime's drain are over. Work a message starts, such as answering
    /// it, goes here, so the answer lands within the grace period.
    fn spawn(&self, task: BoxFuture<'static, ()>);

    /// The instance's key-value store, in its namespace. See
    /// [shared state](crate#shared-state).
    fn kv(&self) -> PluginKv;

    /// The instance's records. A record and a key-value entry under one key
    /// never replace each other. See [shared state](crate#shared-state).
    fn records(&self) -> PluginRecords;

    /// The instance's topics on the session store's bus, in the key-value
    /// store's namespace, so no other instance hears them.
    fn bus(&self) -> PluginBus;
}

/// The [`Host`] as an instance holds it.
///
/// An instance may keep its handle for as long as it lives. The
/// [lifecycle](crate#lifecycle) says when the host hands it over.
pub type HostHandle = Arc<dyn Host>;

/// A session under the plugin's reserved prefix, from [`Host::session`].
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct PluginSession(SessionId);

impl PluginSession {
    /// Wraps `id`, which the host has put under the plugin's prefix.
    ///
    /// A host, or a test double of one, builds sessions with it, under the
    /// `host` feature. A plugin gets its sessions from [`Host::session`].
    #[cfg(any(test, feature = "host"))]
    #[must_use]
    pub fn new(id: SessionId) -> Self {
        Self(id)
    }

    /// The session's id.
    #[must_use]
    pub fn id(&self) -> &SessionId {
        &self.0
    }
}

impl std::fmt::Display for PluginSession {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        self.0.fmt(f)
    }
}

/// A session's turn on this pod, from [`Host::await_turn`]. Dropping it lets
/// the session's next turn go.
pub struct SessionTurn {
    session: PluginSession,
    _guard: Box<dyn Send + Sync>,
}

impl SessionTurn {
    /// Builds the turn on `session`, which holds `guard` until the turn
    /// drops.
    ///
    /// A host, or a test double of one, builds turns with it, under the
    /// `host` feature.
    #[cfg(any(test, feature = "host"))]
    pub fn new(session: PluginSession, guard: impl Send + Sync + 'static) -> Self {
        Self {
            session,
            _guard: Box::new(guard),
        }
    }

    /// The session the turn is on.
    #[must_use]
    pub fn session(&self) -> &PluginSession {
        &self.session
    }
}

/// The refusal [`Host::await_turn`] returns once shutdown has begun.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ShuttingDown;

impl std::fmt::Display for ShuttingDown {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("the server is shutting down")
    }
}

impl std::error::Error for ShuttingDown {}

/// A failure a plugin reports to its host.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PluginError {
    /// What failed, in words for an operator.
    pub message: String,
    transient: bool,
    retry_after: Option<Duration>,
}

impl PluginError {
    /// A failure no retry fixes, such as a token the app refuses.
    pub fn new(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
            transient: false,
            retry_after: None,
        }
    }

    /// A failure that a later attempt may avoid, such as an app that did not
    /// answer.
    pub fn transient(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
            transient: true,
            retry_after: None,
        }
    }

    /// The failure, which a later attempt may avoid once `wait` has passed,
    /// such as the time an app's `Retry-After` names.
    #[must_use]
    pub fn with_retry_after(self, wait: Duration) -> Self {
        Self {
            transient: true,
            retry_after: Some(wait),
            ..self
        }
    }

    /// Whether the failure is transient.
    #[must_use]
    pub fn is_transient(&self) -> bool {
        self.transient
    }

    /// How long to wait before the next attempt, when the failure says.
    #[must_use]
    pub fn retry_after(&self) -> Option<Duration> {
        self.retry_after
    }
}

impl std::fmt::Display for PluginError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for PluginError {}

#[cfg(test)]
mod tests {
    use super::*;

    fn entry(settings: serde_json::Value) -> PluginEntry {
        PluginEntry {
            id: "chat".to_owned(),
            agent: AgentView {
                id: "solo".to_owned(),
                has_hitl: false,
            },
            settings,
        }
    }

    #[test]
    fn an_entry_prints_its_setting_names_but_not_their_values() {
        let printed = format!("{:?}", entry(serde_json::json!({"api_token": "s3cret"})));
        assert!(printed.contains("api_token"), "{printed}");
        assert!(!printed.contains("s3cret"), "{printed}");
    }

    #[test]
    fn an_entry_whose_settings_are_not_an_object_prints_none_of_them() {
        for settings in [serde_json::json!("s3cret"), serde_json::json!(["s3cret"])] {
            let printed = format!("{:?}", entry(settings));
            assert!(printed.contains("settings: <redacted>"), "{printed}");
            assert!(!printed.contains("s3cret"), "{printed}");
        }
    }

    #[test]
    fn a_turn_keeps_its_guard_until_dropped() {
        let guard = Arc::new(());
        let session = PluginSession::new(SessionId::new("chat:A1:C1").unwrap());
        let turn = SessionTurn::new(session, Arc::clone(&guard));
        assert_eq!(turn.session().id().as_str(), "chat:A1:C1");
        assert_eq!(Arc::strong_count(&guard), 2);
        drop(turn);
        assert_eq!(Arc::strong_count(&guard), 1);
    }

    #[test]
    fn an_instance_name_is_two_parts_joined_by_one_dot() {
        for name in [
            "acme.tickets",
            "a.b",
            "acme-labs.tickets-2",
            &format!("{}.x", "o".repeat(64)),
        ] {
            assert!(InstanceName::is_valid(name), "{name}");
        }
        for name in [
            "",
            "tickets",
            ".tickets",
            "acme.",
            "a.b.c",
            "a..b",
            "Acme.tickets",
            "acme.tick_ets",
            "acme tickets.x",
            "acme:x.y",
            &format!("{}.x", "o".repeat(65)),
        ] {
            assert!(!InstanceName::is_valid(name), "{name}");
        }
        let error = InstanceName::new("tickets", "c").unwrap_err();
        assert!(error.message.contains("`tickets`"), "{error}");
        let name = InstanceName::new("acme.tickets", "sha256:1").unwrap();
        assert_eq!((name.name(), name.code()), ("acme.tickets", "sha256:1"));
    }

    struct Bare;

    impl PluginInstance for Bare {}

    struct BareScope;

    #[async_trait]
    impl RunScope for BareScope {
        async fn call_tool(&self, _call: ToolCall) -> Result<serde_json::Value, ToolFailure> {
            unreachable!("the test calls no tool")
        }
    }

    #[tokio::test]
    async fn an_instance_that_overrides_nothing_is_keyless_and_offers_nothing() {
        let host: HostHandle = Arc::new(crate::inbox::tests::FakeHost::new());
        let run = RunInfo {
            run_id: RunId::mint(),
            origin: RunOrigin::Chat,
        };

        assert_eq!(Bare.start().await.unwrap(), Started::default());
        Bare.run_background(Arc::clone(&host), CancellationToken::new())
            .await
            .unwrap();
        assert!(Bare.routes().is_empty());
        let request = HttpRequest {
            method: HttpMethod::Post,
            path: "x".to_owned(),
            query: None,
            headers: Vec::new(),
            body: Vec::new(),
        };
        let response = Bare.handle_http(Arc::clone(&host), request).await.unwrap();
        assert_eq!(response.status, 404);
        assert!(Bare.tool_catalog().is_empty());
        assert_eq!(Bare.name(), None);
        assert!(Bare.begin_run(host, run).await.is_err());
        assert_eq!(BareScope.guidance(), None);
    }
}
