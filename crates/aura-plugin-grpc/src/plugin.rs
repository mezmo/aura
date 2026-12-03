use std::ffi::OsString;
use std::future::Future;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, OnceLock, Weak};
use std::time::Duration;

use async_trait::async_trait;
use aura_plugin::inbox::{Answerer, Delivery, Inbox, InboxLimits, Prepared};
use aura_plugin::{
    HostHandle, HttpRequest, HttpResponse, InstanceName, Plugin, PluginEntry, PluginError,
    PluginInstance, RouteSpec, RunDescription, RunId, RunInfo, RunOrigin, RunScope, Started,
    ToolSpec,
};
#[cfg(feature = "test-support")]
use aura_plugin_proto::testing::v1::Overrides;
use aura_plugin_proto::time;
use aura_plugin_proto::v1::{
    self, AnswererServiceDeliverRequest, AnswererServicePrepareRequest,
    BackgroundServiceRunRequest, BackgroundStop, HttpHandlerServiceRoutesRequest, InboxMessage,
    answerer_service_prepare_response, background_service_run_request,
    background_service_run_response, background_service_server, delivery::Kind as Delivered,
    http_handler_service_server, tools_service_server,
};
use tokio::runtime::Runtime;
use tokio::sync::mpsc;
use tokio::time::Instant;
use tokio_stream::wrappers::ReceiverStream;
use tokio_util::sync::CancellationToken;

use crate::calls::{CallError, CallSpec, Export};
use crate::client::{self, unary};
use crate::convert;
use crate::entry::{EntryShared, Queued};
use crate::follower::Follower;
use crate::handshake::Declared;
use crate::limits::oversized;
use crate::process::{self, Launcher, Os};
use crate::settings::{self, Env, Settings};
use crate::supervisor::{
    self, First, LaunchPlan, Plan, SETUP_CALL_TIMEOUT, STOP_GRACE, Supervisor, setup_failed,
};

pub const NAME: &str = "grpc";

const PREPARE_TIMEOUT: Duration = Duration::from_secs(60);

/// How long `Deliver` may go on once its run has ended, and the deadline of a
/// `Deliver` handed a refusal.
const DELIVER_TIMEOUT: Duration = Duration::from_secs(60 * 60);

const ANSWER_WAIT: Duration = Duration::from_secs(60);

const INHERITED: [&str; 3] = ["PATH", "HOME", "TMPDIR"];

/// The runtime every entry's processes and calls run on. It is separate from
/// the host's because `Plugin::configure` blocks the host's thread on it.
fn runtime() -> &'static Runtime {
    static RUNTIME: OnceLock<Runtime> = OnceLock::new();
    RUNTIME.get_or_init(|| {
        tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .thread_name("aura-plugin-grpc")
            .enable_all()
            .build()
            .expect("the grpc plugin's runtime builds")
    })
}

fn block_on<T: Send + 'static>(future: impl Future<Output = T> + Send + 'static) -> T {
    let (sent, received) = std::sync::mpsc::channel();
    runtime().spawn(async move {
        let _ = sent.send(future.await);
    });
    received
        .recv()
        .expect("the grpc plugin's setup task panicked")
}

pub struct GrpcPlugin {
    launcher: Arc<dyn Launcher>,
    stop_grace: Duration,
    #[cfg(feature = "test-support")]
    test_overrides: Option<Overrides>,
}

impl Default for GrpcPlugin {
    fn default() -> Self {
        Self::new()
    }
}

impl GrpcPlugin {
    pub fn new() -> Self {
        Self::with_launcher(Arc::new(Os))
    }

    pub(crate) fn with_launcher(launcher: Arc<dyn Launcher>) -> Self {
        Self {
            launcher,
            stop_grace: STOP_GRACE,
            #[cfg(feature = "test-support")]
            test_overrides: None,
        }
    }

    #[cfg(test)]
    pub(crate) fn with_stop_grace(self, stop_grace: Duration) -> Self {
        Self { stop_grace, ..self }
    }
}

#[cfg(feature = "test-support")]
impl GrpcPlugin {
    /// Hands `overrides` to every entry's plugin through
    /// `OverridesService.Apply` on each start of its process.
    #[must_use]
    pub fn with_test_overrides(mut self, overrides: Overrides) -> Self {
        self.test_overrides = Some(overrides);
        self
    }
}

/// The server's `PATH`, `HOME` and `TMPDIR`, overridden by the entry's `env`
/// table.
fn environment(entry_env: &Env) -> Vec<(OsString, OsString)> {
    let mut env: Vec<(OsString, OsString)> = INHERITED
        .iter()
        .filter_map(|name| std::env::var_os(name).map(|value| (OsString::from(name), value)))
        .collect();
    for (name, value) in entry_env.iter() {
        let name = OsString::from(name);
        env.retain(|(set, _)| *set != name);
        env.push((name, OsString::from(value)));
    }
    env
}

impl Plugin for GrpcPlugin {
    fn name(&self) -> &'static str {
        NAME
    }

    /// Starts the first process here, since the host reads the tool catalog and
    /// the name as soon as this returns.
    fn configure(&self, entry: PluginEntry) -> Result<Box<dyn PluginInstance>, PluginError> {
        Ok(Box::new(self.instance(entry)?))
    }
}

impl GrpcPlugin {
    pub(crate) fn instance(&self, entry: PluginEntry) -> Result<Instance, PluginError> {
        let settings = Settings::parse(&entry.settings)?;
        let plan = match &settings.mode {
            settings::Mode::Launch(launch) => {
                let program = launch.command.path().to_owned();
                if !process::is_executable(&program) {
                    return Err(PluginError::new(format!(
                        "`{}` is not an executable",
                        program.display()
                    )));
                }
                let code = process::digest(&program).map_err(|error| {
                    PluginError::new(format!(
                        "could not read the plugin's executable {}: {error}",
                        program.display()
                    ))
                })?;
                Plan::Launch(LaunchPlan {
                    program,
                    env: environment(&launch.env),
                    code,
                    stop_grace: self.stop_grace,
                })
            }
            settings::Mode::Connect(dir) => Plan::Connect(dir.path().to_owned()),
        };
        let config = serde_json::Value::Object(settings.config.clone()).to_string();
        let shared = EntryShared::new(&entry, config);
        #[cfg(feature = "test-support")]
        let shared = shared.with_test_overrides(self.test_overrides.clone());
        let shared = Arc::new(shared);
        let stop_wait = plan.stop_wait();
        let supervisor = Arc::new(Supervisor::new(
            Arc::clone(&shared),
            Arc::clone(&self.launcher),
            plan,
        ));
        let first = {
            let supervisor = Arc::clone(&supervisor);
            block_on(async move { supervisor.first().await })
        };
        let first = first.unwrap_or_else(|error| {
            shared.stop.cancel();
            First::Failed(finally(error))
        });
        Ok(Instance {
            stop_wait,
            entry: shared,
            first,
            start_began: OnceLock::new(),
            loaded: OnceLock::new(),
        })
    }
}

/// The first process has stopped, so no later attempt of the start can do
/// better: a transient error becomes final, keeping its message.
fn finally(error: PluginError) -> PluginError {
    PluginError::new(error.message)
}

pub(crate) struct Instance {
    pub(crate) entry: Arc<EntryShared>,
    pub(crate) first: First,
    /// Bounds the start's attempts together.
    start_began: OnceLock<Instant>,
    loaded: OnceLock<Arc<Loaded>>,
    stop_wait: Duration,
}

/// Blocks until the process has stopped, so the server does not exit before the
/// process has had its grace.
impl Drop for Instance {
    fn drop(&mut self) {
        self.entry.stop.cancel();
        let stopped = self.entry.stopped.clone();
        if stopped.is_cancelled() {
            return;
        }
        let (sent, received) = std::sync::mpsc::channel();
        runtime().spawn(async move {
            stopped.cancelled().await;
            let _ = sent.send(());
        });
        let _ = received.recv_timeout(self.stop_wait);
    }
}

pub(crate) struct Loaded {
    pub(crate) entry: Arc<EntryShared>,
    pub(crate) name: String,
    pub(crate) instance_key: String,
    pub(crate) routes: Vec<RouteSpec>,
    declared: Declared,
    limits: Option<InboxLimits>,
    /// Counts across the process's restarts.
    background_runs: AtomicU32,
}

impl Instance {
    pub(crate) fn loaded(&self) -> Option<Arc<Loaded>> {
        self.loaded.get().cloned()
    }

    /// Calls `PluginService.Start`, then `HttpHandlerService.Routes`. A route
    /// the host refuses is left out and reported as `degraded`.
    async fn start_ready(
        &self,
        declared: &Declared,
        limits: Option<InboxLimits>,
    ) -> Result<Started, PluginError> {
        let entry = &self.entry;
        let began = *self.start_began.get_or_init(Instant::now);
        let until = began + aura_plugin::START_TIMEOUT;
        let channel = entry
            .channel(Some(until))
            .await
            .map_err(|error| setup_failed(&entry.entry_id, error))?;
        supervisor::start(entry, channel, until).await?;
        let routes = if declared.serves(http_handler_service_server::SERVICE_NAME) {
            self.routes().await?
        } else {
            Vec::new()
        };
        if !entry.set_started() {
            return Err(PluginError::new(
                "the grpc plugin's process exited before its entry started",
            ));
        }
        let instance_key = instance_key(&entry.entry_id, &entry.agent.id);
        let loaded = Arc::new(Loaded {
            entry: Arc::clone(entry),
            name: declared.name.name().to_owned(),
            instance_key: instance_key.clone(),
            routes,
            declared: declared.clone(),
            limits,
            background_runs: AtomicU32::new(0),
        });
        entry.set_loaded(&loaded);
        let _ = self.loaded.set(loaded);
        Ok(Started {
            instance_key: Some(instance_key),
        })
    }

    async fn routes(&self) -> Result<Vec<RouteSpec>, PluginError> {
        let entry = &self.entry;
        let channel = entry
            .channel(Some(Instant::now() + SETUP_CALL_TIMEOUT))
            .await
            .map_err(|error| PluginError::new(error.to_string()))?;
        let answered = client::on(
            channel,
            entry,
            CallSpec::new(Export::Routes).within(SETUP_CALL_TIMEOUT),
            HttpHandlerServiceRoutesRequest {},
            |channel, request| async move { client::http_handler(channel).routes(request).await },
        )
        .await
        .map_err(|error| setup_failed(&entry.entry_id, error))?;
        let mut refused = Vec::new();
        let mut routes = Vec::new();
        for route in answered.routes {
            let path = route.path.clone();
            match convert::route_spec(route) {
                Ok(route) => routes.push(route),
                Err(why) => refused.push(format!("route `{path}`: {why}")),
            }
        }
        entry.refuse(refused);
        Ok(routes)
    }
}

/// `{entry id}-{agent uuid}`, where the uuid is the v5 UUID of the agent id,
/// so two entries on one agent, or one entry id on two agents, never share a
/// key.
pub(crate) fn instance_key(entry_id: &str, agent_id: &str) -> String {
    let agent = uuid::Uuid::new_v5(&uuid::Uuid::NAMESPACE_OID, agent_id.as_bytes());
    format!("{entry_id}-{agent}")
}

#[async_trait]
impl PluginInstance for Instance {
    async fn start(&self) -> Result<Started, PluginError> {
        match &self.first {
            First::Ready {
                declared, limits, ..
            } => self.start_ready(declared, *limits).await,
            First::Failed(error) => Err(error.clone()),
        }
    }

    /// A plugin that serves no `BackgroundService` waits for `stop`, since
    /// returning `Ok` would report it `running` over the status `attach`
    /// applied.
    async fn run_background(
        &self,
        host: HostHandle,
        stop: CancellationToken,
    ) -> Result<(), PluginError> {
        let Some(loaded) = self.loaded() else {
            return Ok(());
        };
        loaded.attach(&host);
        if !loaded.serves(background_service_server::SERVICE_NAME) {
            stop.cancelled().await;
            return Ok(());
        }
        loaded.run_background(stop).await
    }

    fn routes(&self) -> Vec<RouteSpec> {
        self.loaded()
            .map(|loaded| loaded.routes.clone())
            .unwrap_or_default()
    }

    async fn handle_http(
        &self,
        host: HostHandle,
        request: HttpRequest,
    ) -> Result<HttpResponse, PluginError> {
        let Some(loaded) = self.loaded() else {
            return Ok(HttpResponse::not_found());
        };
        loaded.attach(&host);
        crate::respond::handle(&loaded, &host, request).await
    }

    fn tool_catalog(&self) -> Vec<ToolSpec> {
        match &self.first {
            First::Failed(_) => Vec::new(),
            First::Ready { catalog, .. } => catalog.clone(),
        }
    }

    /// The digest of the executable's bytes is the name's code.
    fn name(&self) -> Option<InstanceName> {
        let declared = self.first.declared()?;
        Some(declared.name.clone())
    }

    async fn begin_run(
        &self,
        host: HostHandle,
        run: RunInfo,
    ) -> Result<Arc<dyn RunScope>, PluginError> {
        let Some(loaded) = self.loaded() else {
            return Err(PluginError::new("the grpc plugin has not started"));
        };
        loaded.attach(&host);
        loaded
            .begin_scope(
                v1::RunInfo {
                    origin: Some(convert::run_origin(run.origin)),
                    data: None,
                },
                run.run_id,
                None,
            )
            .await
    }
}

/// Resolves `DELIVER_TIMEOUT` past the run's end for a delivery that follows
/// its run, and `DELIVER_TIMEOUT` from now otherwise.
pub(crate) async fn past_run_end(follower: Option<&Follower>) {
    match follower {
        Some(follower) => {
            tokio::time::sleep_until(follower.ended_on().await + DELIVER_TIMEOUT).await;
        }
        None => tokio::time::sleep(DELIVER_TIMEOUT).await,
    }
}

fn inbox_message(queued: &Queued) -> InboxMessage {
    InboxMessage {
        body: queued.message.clone(),
        run_id: queued.run_id.to_string(),
    }
}

impl Loaded {
    #[cfg(test)]
    pub(crate) fn for_test(
        entry: Arc<EntryShared>,
        declared: Declared,
        instance_key: &str,
    ) -> Self {
        Self {
            entry,
            name: declared.name.name().to_owned(),
            instance_key: instance_key.to_owned(),
            routes: Vec::new(),
            declared,
            limits: None,
            background_runs: AtomicU32::new(0),
        }
    }

    pub(crate) fn attach(self: &Arc<Self>, host: &HostHandle) {
        let inbox = self.limits.map(|limits| {
            let answerer = Arc::new(GrpcAnswerer {
                loaded: Arc::downgrade(self),
            });
            move || Inbox::new(Arc::clone(host), limits, answerer)
        });
        let background = self.serves(background_service_server::SERVICE_NAME);
        self.entry.attach(host, background, inbox);
    }

    pub(crate) fn serves(&self, service: &str) -> bool {
        self.declared.serves(service)
    }

    /// Runs `BackgroundService.Run` until it returns. Every error this returns
    /// is one the entry has already reported as its status. A `done` or a
    /// final failure read before `stop` holds until `stop`, since the host
    /// calls `Run` again after an `Err` and reports the entry `running` after
    /// an `Ok`.
    async fn run_background(&self, stop: CancellationToken) -> Result<(), PluginError> {
        let channel = tokio::select! {
            channel = self.entry.channel(None) => {
                channel.map_err(|error| PluginError::new(error.to_string()))?
            }
            () = stop.cancelled() => return Ok(()),
        };
        let attempt = self
            .background_runs
            .fetch_add(1, Ordering::Relaxed)
            .saturating_add(1);
        let call = self.entry.begin(CallSpec::new(Export::Background).root());
        let (signals, received) = mpsc::channel(1);
        self.entry.background_begun(attempt);
        let request = call.streaming_request(ReceiverStream::new(received));
        let mut background = client::background(channel);
        let running = background.run(request);
        tokio::pin!(running);
        let mut stopped = false;
        let ran = tokio::select! {
            ran = &mut running => ran,
            () = stop.cancelled() => {
                let stopping = BackgroundServiceRunRequest {
                    part: Some(background_service_run_request::Part::Stop(BackgroundStop {})),
                };
                let _ = signals.send(stopping).await;
                stopped = true;
                running.await
            }
        };
        drop(call);
        let failure = match ran.map(tonic::Response::into_inner) {
            Ok(response) => match response.reply {
                Some(background_service_run_response::Reply::Done(_)) => {
                    if !stopped {
                        self.entry.background_done();
                        stop.cancelled().await;
                    }
                    return Ok(());
                }
                Some(background_service_run_response::Reply::Error(error)) => {
                    convert::plugin_error(Some(error)).message
                }
                None => CallError::shape(Export::Background, "no case").to_string(),
            },
            Err(status) => {
                let error = CallError::status(Export::Background, &status);
                if error.is_final() && !stopped {
                    tracing::error!(
                        entry = %self.entry.entry_id,
                        %error,
                        "a grpc plugin's background work cannot run; the host will not call it again"
                    );
                    self.entry.background_failed(attempt, error.to_string());
                    stop.cancelled().await;
                    return Ok(());
                }
                error.to_string()
            }
        };
        if stopped {
            tracing::warn!(
                entry = %self.entry.entry_id,
                error = %failure,
                "a grpc plugin's background work failed after the host stopped it"
            );
            return Ok(());
        }
        self.entry.background_failed(attempt, failure.clone());
        Err(PluginError::new(failure))
    }

    pub(crate) async fn begin_scope(
        &self,
        run: v1::RunInfo,
        run_id: RunId,
        session: Option<String>,
    ) -> Result<Arc<dyn RunScope>, PluginError> {
        if !self.serves(tools_service_server::SERVICE_NAME) {
            return Err(PluginError::new("the grpc plugin serves no ToolsService"));
        }
        crate::scope::begin(&self.entry, run, run_id, session).await
    }

    /// Names the run `run_id` and begins the scope its scope data asks for.
    pub(crate) async fn with_scope(
        &self,
        mut description: RunDescription,
        scope_data: Option<Vec<u8>>,
        session: String,
        run_id: RunId,
    ) -> Result<RunDescription, PluginError> {
        description.run_id = Some(run_id);
        let Some(data) = scope_data else {
            return Ok(description);
        };
        let origin = RunOrigin::Plugin {
            id: self.entry.entry_id.clone(),
        };
        let scope = self
            .begin_scope(
                v1::RunInfo {
                    origin: Some(convert::run_origin(origin)),
                    data: Some(data),
                },
                run_id,
                Some(session),
            )
            .await?;
        description.scope = Some(scope);
        Ok(description)
    }

    fn answer_spec(&self, export: Export, queued: &Queued) -> CallSpec {
        CallSpec::new(export).session(Some(&queued.session))
    }

    /// A reply the host cannot read breaks the contract's shape, so `twice`
    /// calls once more.
    async fn prepare_once(
        &self,
        queued: &Queued,
    ) -> Result<Option<(RunDescription, Option<Vec<u8>>)>, CallError> {
        let spec = self
            .answer_spec(Export::Prepare, queued)
            .within(PREPARE_TIMEOUT);
        let entry = &self.entry;
        let prepared = unary(
            entry,
            spec,
            Some(Instant::now() + ANSWER_WAIT),
            AnswererServicePrepareRequest {
                message: Some(inbox_message(queued)),
            },
            |channel, request| async move { client::answerer(channel).prepare(request).await },
        )
        .await?;
        match prepared.reply {
            Some(answerer_service_prepare_response::Reply::Run(described)) => {
                convert::run_description(described)
                    .map(Some)
                    .map_err(|what| CallError::shape(Export::Prepare, &what))
            }
            Some(answerer_service_prepare_response::Reply::Skip(_)) => Ok(None),
            None => Err(CallError::shape(Export::Prepare, "no case")),
        }
    }

    /// A started run's call follows the run while it lasts and has
    /// `DELIVER_TIMEOUT` once it ends. A refused one has `DELIVER_TIMEOUT`.
    async fn deliver_call(
        &self,
        queued: &Queued,
        follower: Option<&Arc<Follower>>,
    ) -> Result<(), CallError> {
        let channel = self
            .entry
            .channel(Some(Instant::now() + ANSWER_WAIT))
            .await?;
        let spec = self.answer_spec(Export::Deliver, queued);
        let spec = match follower {
            Some(follower) => spec.run(Some(follower.run_id())),
            None => spec.within(DELIVER_TIMEOUT),
        };
        let call = self.entry.begin(spec);
        let delivered = match follower {
            Some(_) => Delivered::Started(()),
            None => Delivered::Refused(v1::DeliveryRefused {}),
        };
        let message = AnswererServiceDeliverRequest {
            message: Some(inbox_message(queued)),
            delivery: Some(v1::Delivery {
                kind: Some(delivered),
            }),
            after_run_end: follower.map(|_| time::duration(DELIVER_TIMEOUT)),
        };
        call.fits(&message)?;
        let request = call.request(message);
        let mut answerer = client::answerer(channel);
        let delivered = answerer.deliver(request);
        let ended = past_run_end(follower.map(Arc::as_ref));
        tokio::select! {
            delivered = delivered => delivered
                .map(drop)
                .map_err(|status| CallError::status(Export::Deliver, &status)),
            () = ended => Err(CallError::timed_out(Export::Deliver)),
        }
    }

    async fn refuse(&self, queued: &Queued) {
        if let Err(error) = self.deliver_call(queued, None).await {
            tracing::error!(
                entry = %self.entry.entry_id,
                %error,
                "a grpc plugin did not hear that its run was refused"
            );
        }
    }

    /// Retries once after a failure that is not final.
    async fn twice<T, F>(&self, what: &str, mut attempt: impl FnMut() -> F) -> Result<T, CallError>
    where
        F: Future<Output = Result<T, CallError>>,
    {
        let error = match attempt().await {
            Ok(value) => return Ok(value),
            Err(error) => error,
        };
        if error.is_final() {
            tracing::warn!(entry = %self.entry.entry_id, %error, "a grpc plugin's {what} failed");
            return Err(error);
        }
        tracing::warn!(
            entry = %self.entry.entry_id,
            %error,
            "a grpc plugin's {what} failed; trying again"
        );
        if matches!(error, CallError::Severed(_)) {
            self.entry.settle_after_break().await;
        }
        attempt().await
    }
}

/// A second failed `Prepare` refuses the message. A failed `Deliver` cancels
/// its run.
struct GrpcAnswerer {
    loaded: Weak<Loaded>,
}

#[async_trait]
impl Answerer<Queued> for GrpcAnswerer {
    async fn prepare(&self, queued: &Queued) -> Prepared {
        let Some(loaded) = self.loaded.upgrade() else {
            return Prepared::Skip;
        };
        let prepared = loaded
            .twice("Prepare", || loaded.prepare_once(queued))
            .await;
        let (description, scope_data) = match prepared {
            Ok(Some((description, scope_data))) => {
                if let Some(oversized) = oversized(&description, scope_data.as_deref()) {
                    tracing::warn!(
                        entry = %loaded.entry.entry_id,
                        field = oversized.field,
                        "{oversized}; refusing the message"
                    );
                    loaded.refuse(queued).await;
                    return Prepared::Skip;
                }
                (description, scope_data)
            }
            Ok(None) => return Prepared::Skip,
            Err(error) => {
                tracing::error!(
                    entry = %loaded.entry.entry_id,
                    %error,
                    "a grpc plugin's Prepare failed; refusing the message"
                );
                loaded.refuse(queued).await;
                return Prepared::Skip;
            }
        };
        let session = queued.session.clone();
        match loaded
            .with_scope(description, scope_data, session, queued.run_id)
            .await
        {
            Ok(description) => Prepared::Run(description),
            Err(error) => {
                tracing::warn!(
                    entry = %loaded.entry.entry_id,
                    %error,
                    "a grpc plugin's run scope did not begin; refusing the message"
                );
                loaded.refuse(queued).await;
                Prepared::Skip
            }
        }
    }

    async fn deliver(&self, queued: &Queued, delivery: Delivery) {
        let Some(loaded) = self.loaded.upgrade() else {
            return;
        };
        let handle = match delivery {
            Delivery::Started(handle) => handle,
            Delivery::Refused { .. } => return loaded.refuse(queued).await,
        };
        let delivered = loaded.entry.followers.follow(handle);
        let follower = Arc::clone(delivered.follower());
        let Err(error) = loaded.deliver_call(queued, Some(&follower)).await else {
            return;
        };
        tracing::error!(
            entry = %loaded.entry.entry_id,
            run.id = %follower.run_id(),
            %error,
            "a grpc plugin's Deliver failed; cancelling the run"
        );
        if let Some(host) = loaded.entry.host() {
            host.cancel_run(
                follower.run_id(),
                Some("the grpc plugin failed while delivering the run".to_owned()),
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use aura_plugin::RunId;

    use super::*;
    use crate::entry::Link;
    use crate::entry::tests::entry;

    #[tokio::test]
    async fn a_call_that_finds_no_process_never_reaches_the_plugin() {
        let entry = entry();
        let loaded = crate::testing::loaded(&entry, "k");
        entry
            .link
            .send_replace(Link::Failed("the process is down".to_owned()));
        let queued = Queued {
            message: b"hi".to_vec(),
            session: "acme.bot:k:c".to_owned(),
            run_id: RunId::mint(),
        };

        let prepared = loaded.prepare_once(&queued).await;
        let delivered = loaded.deliver_call(&queued, None).await;

        assert!(matches!(prepared, Err(CallError::Unreached(_))));
        assert!(matches!(delivered, Err(CallError::Unreached(_))));
    }

    #[test]
    fn the_instance_key_is_the_entry_id_and_the_agents_v5_uuid() {
        assert_eq!(
            instance_key("e", "a"),
            format!(
                "e-{}",
                uuid::Uuid::new_v5(&uuid::Uuid::NAMESPACE_OID, b"a").hyphenated()
            )
        );
        assert_ne!(instance_key("e", "a"), instance_key("e", "b"));
    }
}
