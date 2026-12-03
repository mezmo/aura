//! One entry's process across its starts: its directory and sockets, its setup
//! calls, restarts and stop. The host starts a launched process itself, and
//! reaches a connected one that runs beside it, which it knows only by its
//! connection.

use std::ffi::OsString;
use std::num::NonZeroUsize;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use aura_plugin::inbox::InboxLimits;
use aura_plugin::{InstanceName, PluginError, ToolSpec};
use aura_plugin_proto::v1::{
    self, PluginServiceConfigureRequest, PluginServiceNameRequest, PluginServiceStartRequest,
    ToolsServiceCatalogRequest, answerer_service_server, plugin_service_configure_response,
    plugin_service_start_response, tools_service_server,
};
use aura_plugin_proto::{HOST_SOCKET_ENV, LIFELINE_ENV, LIFELINE_STDIN, PLUGIN_SOCKET_ENV};
use backon::BackoffBuilder;
use tokio::net::UnixListener;
use tokio::task::JoinHandle;
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;

use crate::backoff::backoff;
use crate::calls::{CallError, CallSpec, Export};
use crate::client::{self, Channel, SOCKET_WAIT, connect};
use crate::convert;
use crate::entry::{EntryShared, Link, ProcessRef};
use crate::handshake::Declared;
use crate::host::HostServices;
use crate::process::{self, Launch, Launcher, Process};
use crate::settings::{HOST_SOCKET, MAX_SOCKET_PATH, PLUGIN_SOCKET};

pub(crate) const SETUP_CALL_TIMEOUT: Duration = Duration::from_secs(10);

/// The wait between SIGTERM and SIGKILL.
pub(crate) const STOP_GRACE: Duration = Duration::from_secs(10);

const RESTART_BACKOFF: Duration = Duration::from_secs(1);

const MAX_RESTART_BACKOFF: Duration = Duration::from_secs(60);

/// The first wait before a restarted process's `Start` is tried again, and
/// the least wait after any transient error.
const START_RETRY: Duration = Duration::from_millis(500);

const MAX_START_RETRY: Duration = Duration::from_secs(8);

/// The most inbox slots the host honours, whatever a plugin asks for.
const MAX_ANSWER_SLOTS: NonZeroUsize = NonZeroUsize::new(64).unwrap();

/// The messages one session holds in line, and the sessions waiting for a
/// slot, for each of the inbox's slots.
const PER_SLOT: NonZeroUsize = NonZeroUsize::new(8).unwrap();

/// A process that ran this long before exiting restarts at the first backoff
/// step.
const STABLE: Duration = Duration::from_secs(60);

const KILL_WAIT: Duration = Duration::from_secs(5);

/// How long the host waits for a connected plugin to close its connection
/// once the host ends its `HostService.Shutdown` stream.
const CONNECT_STOP_WAIT: Duration = Duration::from_secs(5);

/// How long a bind waits for another host to let go of the directory's lock,
/// such as the entry's previous connection.
const SHARED_BIND_WAIT: Duration = Duration::from_secs(2);

/// How long a launched process whose connection broke has to exit on its own
/// before the host stops it.
const EXIT_AFTER_SEVER: Duration = Duration::from_secs(1);

/// The file a host holds locked while it serves `host.sock` in a shared
/// directory.
const HOST_LOCK: &str = "host.sock.lock";

pub(crate) fn redeclared(what: &str) -> String {
    format!(
        "the plugin's restarted process declared another {what} than its first; restart the \
         server to run it"
    )
}

pub(crate) fn replaced() -> String {
    "the plugin's executable changed since its first process started; restart the server to \
     run it"
        .to_owned()
}

pub(crate) enum Plan {
    Launch(LaunchPlan),
    /// The directory holding both sockets.
    Connect(PathBuf),
}

pub(crate) struct LaunchPlan {
    pub(crate) program: PathBuf,
    pub(crate) env: Vec<(OsString, OsString)>,
    /// The executable's digest at the first start.
    pub(crate) code: String,
    pub(crate) stop_grace: Duration,
}

impl Plan {
    /// How long the host waits for a process it stops to go.
    fn stop_grace(&self) -> Duration {
        match self {
            Self::Launch(launch) => launch.stop_grace,
            Self::Connect(_) => CONNECT_STOP_WAIT,
        }
    }

    /// The longest a stop takes: for a launched process, from SIGTERM until
    /// the host gives up waiting after SIGKILL.
    pub(crate) fn stop_wait(&self) -> Duration {
        match self {
            Self::Launch(launch) => launch.stop_grace + KILL_WAIT,
            Self::Connect(_) => CONNECT_STOP_WAIT,
        }
    }

    /// A launched process's code is its executable's digest. A connected one
    /// has no executable the host can read, so its declared version stands
    /// for its code.
    fn code(&self, version: &str) -> String {
        match self {
            Self::Launch(launch) => launch.code.clone(),
            Self::Connect(_) => format!("version:{version}"),
        }
    }
}

pub(crate) enum First {
    Ready {
        declared: Declared,
        limits: Option<InboxLimits>,
        catalog: Vec<ToolSpec>,
    },
    Failed(PluginError),
}

impl First {
    pub(crate) fn declared(&self) -> Option<&Declared> {
        match self {
            Self::Ready { declared, .. } => Some(declared),
            Self::Failed(_) => None,
        }
    }
}

/// A changed build is final, and a failure is retried after the backoff.
enum Restart {
    Failed(PluginError),
    Changed(String),
    Stopped,
}

impl From<PluginError> for Restart {
    fn from(error: PluginError) -> Self {
        Self::Failed(error)
    }
}

struct SetUp {
    declared: Declared,
    limits: Option<InboxLimits>,
    catalog: Vec<ToolSpec>,
}

pub(crate) struct Supervisor {
    entry: Arc<EntryShared>,
    launcher: Arc<dyn Launcher>,
    plan: Plan,
    generations: AtomicU64,
}

/// One start of the process, or one connection to a connected one. Its
/// directory and host services go when it drops.
struct Running {
    life: Life,
    serving: Serving,
    channel: Channel,
    began: Instant,
    _dir: Option<tempfile::TempDir>,
    _lock: Option<std::fs::File>,
}

/// The host services one process reaches. Dropping it marks the process gone
/// and stops serving it, on every path that ends the process, a start that
/// fails included.
struct Serving {
    process_ref: ProcessRef,
    server: JoinHandle<()>,
}

impl Serving {
    /// Marks the process gone before it has stopped, so calls wait for the
    /// next process rather than reach this one.
    fn let_go(&self) {
        self.process_ref.exited.cancel();
    }
}

impl Drop for Serving {
    fn drop(&mut self) {
        self.let_go();
        self.server.abort();
    }
}

/// What tells the host the plugin has gone. Each holds the `severed` token of
/// the connection to `plugin.sock`.
enum Life {
    Process(Box<dyn Process>, CancellationToken),
    Connection(CancellationToken),
}

impl Running {
    fn process_ref(&self) -> &ProcessRef {
        &self.serving.process_ref
    }

    /// Says how the plugin went. The channel never makes a second connection,
    /// so a launched process whose connection broke is stopped unless it
    /// exits on its own within `EXIT_AFTER_SEVER`. `severed` runs as soon as
    /// the connection breaks, before the process has stopped, and the process
    /// then counts as gone.
    async fn ended(&mut self, grace: Duration, entry: &str, severed: impl FnOnce()) -> String {
        match &mut self.life {
            Life::Process(process, broken) => {
                tokio::select! {
                    biased;
                    status = process.wait() => {
                        return format!("the plugin's process exited ({status})");
                    }
                    () = broken.cancelled() => {}
                }
                severed();
                self.serving.let_go();
                if let Ok(status) = tokio::time::timeout(EXIT_AFTER_SEVER, process.wait()).await {
                    return format!("the plugin's process exited ({status})");
                }
                tracing::warn!(
                    %entry,
                    "a grpc plugin's connection broke while its process ran; stopping it"
                );
                terminate(&mut **process, grace, entry).await;
                "the plugin's connection broke while its process ran".to_owned()
            }
            Life::Connection(severed) => {
                severed.cancelled().await;
                "the plugin closed its connection".to_owned()
            }
        }
    }

    /// The host cannot signal a connected plugin, so it ends the plugin's
    /// `HostService.Shutdown` stream through `stopping` and waits for the
    /// plugin to close its connection.
    async fn stop(mut self, grace: Duration, entry: &str) {
        match &mut self.life {
            Life::Process(process, _) => terminate(&mut **process, grace, entry).await,
            Life::Connection(severed) => {
                self.serving.process_ref.stopping.cancel();
                if tokio::time::timeout(grace, severed.cancelled())
                    .await
                    .is_err()
                {
                    tracing::warn!(
                        %entry,
                        grace_secs = grace.as_secs(),
                        "a connected grpc plugin kept its connection open after its host let go \
                         of it; closing the host's side"
                    );
                }
            }
        }
    }
}

/// Sends SIGTERM, then SIGKILL once `grace` has passed.
async fn terminate(process: &mut dyn Process, grace: Duration, entry: &str) {
    process.terminate();
    if tokio::time::timeout(grace, process.wait()).await.is_err() {
        tracing::warn!(
            %entry,
            grace_secs = grace.as_secs(),
            "a grpc plugin's process did not exit after SIGTERM; killing it"
        );
        process.kill();
        let _ = tokio::time::timeout(KILL_WAIT, process.wait()).await;
    }
}

/// A private 0700 directory whose sockets' paths fit `MAX_SOCKET_PATH`.
fn socket_dir() -> std::io::Result<tempfile::TempDir> {
    use std::os::unix::fs::PermissionsExt;

    let base = std::env::temp_dir();
    let fits = |base: &Path| {
        base.join("aura-XXXXXX")
            .join(PLUGIN_SOCKET)
            .as_os_str()
            .len()
            <= MAX_SOCKET_PATH
    };
    let base = if fits(&base) {
        base
    } else {
        PathBuf::from("/tmp")
    };
    let dir = tempfile::Builder::new().prefix("aura-").tempdir_in(base)?;
    std::fs::set_permissions(dir.path(), std::fs::Permissions::from_mode(0o700))?;
    Ok(dir)
}

/// Binds `host.sock` in a directory the host shares with a plugin it does not
/// start, holding the directory's lock file so no other host binds there. A
/// socket file the host finds under the lock is a dead host's when it refuses
/// a connection, and is replaced; any other answer fails the bind. The socket
/// is group-writable, so a plugin running as another user in the directory's
/// group can connect.
async fn bind_shared(dir: &Path) -> Result<(UnixListener, std::fs::File), String> {
    use std::os::unix::fs::{FileTypeExt, PermissionsExt};

    let path = dir.join(HOST_SOCKET);
    let lock = lock_shared(dir).await?;
    match std::fs::symlink_metadata(&path) {
        Ok(metadata) if !metadata.file_type().is_socket() => {
            return Err(format!(
                "could not bind {}, which holds a file that is not a socket",
                path.display()
            ));
        }
        Ok(_) => match tokio::net::UnixStream::connect(&path).await {
            Ok(_) => return Err(serves(&path)),
            Err(error) if error.kind() == std::io::ErrorKind::ConnectionRefused => {
                match std::fs::remove_file(&path) {
                    Ok(()) => {}
                    Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                    Err(error) => {
                        return Err(format!(
                            "could not replace the stale {}: {error}",
                            path.display()
                        ));
                    }
                }
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => {
                return Err(format!(
                    "could not tell whether a process serves {}: {error}",
                    path.display()
                ));
            }
        },
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => return Err(format!("could not read {}: {error}", path.display())),
    }
    let listener = UnixListener::bind(&path)
        .map_err(|error| format!("could not bind {}: {error}", path.display()))?;
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o660))
        .map_err(|error| format!("could not open {} to its group: {error}", path.display()))?;
    Ok((listener, lock))
}

/// Takes the directory's lock file, waiting up to `SHARED_BIND_WAIT` for a
/// host that holds it to let go.
async fn lock_shared(dir: &Path) -> Result<std::fs::File, String> {
    let path = dir.join(HOST_LOCK);
    let file = std::fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(&path)
        .map_err(|error| format!("could not open {}: {error}", path.display()))?;
    let deadline = Instant::now() + SHARED_BIND_WAIT;
    loop {
        match file.try_lock() {
            Ok(()) => return Ok(file),
            Err(std::fs::TryLockError::WouldBlock) if Instant::now() < deadline => {
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
            Err(std::fs::TryLockError::WouldBlock) => {
                return Err(serves(&dir.join(HOST_SOCKET)));
            }
            Err(std::fs::TryLockError::Error(error)) => {
                return Err(format!("could not lock {}: {error}", path.display()));
            }
        }
    }
}

fn serves(path: &Path) -> String {
    format!(
        "another process serves {}; give each grpc entry a directory of its own",
        path.display()
    )
}

fn failed(error: impl std::fmt::Display) -> PluginError {
    PluginError::new(error.to_string())
}

/// A plugin that does not implement the RPC is logged.
pub(crate) fn setup_failed(entry: &str, error: CallError) -> PluginError {
    if let CallError::Unsupported(message) = &error {
        tracing::warn!(%entry, "{message}");
    }
    failed(error)
}

/// One `PluginService.Start` call, which no failure of the call itself makes
/// transient.
pub(crate) async fn start(
    entry: &Arc<EntryShared>,
    channel: Channel,
    until: Instant,
) -> Result<(), PluginError> {
    let answered = client::on(
        channel,
        entry,
        CallSpec::new(Export::Start).until(until),
        PluginServiceStartRequest {},
        |channel, request| async move { client::plugin(channel).start(request).await },
    )
    .await
    .map_err(|error| setup_failed(&entry.entry_id, error))?;
    match answered.reply {
        Some(plugin_service_start_response::Reply::Started(())) => Ok(()),
        Some(plugin_service_start_response::Reply::Error(error)) => {
            Err(convert::plugin_error(Some(error)))
        }
        None => Err(failed(CallError::shape(Export::Start, "no case"))),
    }
}

impl Supervisor {
    pub(crate) fn new(entry: Arc<EntryShared>, launcher: Arc<dyn Launcher>, plan: Plan) -> Self {
        Self {
            entry,
            launcher,
            plan,
            generations: AtomicU64::new(0),
        }
    }

    /// Starts the first process and makes the setup calls before
    /// `PluginService.Start`. A process the host does not keep stops on a task
    /// of its own, with SIGTERM and its grace, and `stopped` holds until it
    /// has, so dropping the instance waits for it.
    pub(crate) async fn first(self: &Arc<Self>) -> Result<First, PluginError> {
        let running = match self.begin().await {
            Ok(running) => running,
            Err(error) => {
                self.entry.stopped.cancel();
                return Err(error);
            }
        };
        let error = match self.set_up_first(&running.channel).await {
            Ok(SetUp {
                declared,
                limits,
                catalog,
            }) => {
                self.entry.link.send_replace(Link::Up(
                    running.channel.clone(),
                    running.process_ref().clone(),
                ));
                tokio::spawn(Arc::clone(self).watch(running));
                return Ok(First::Ready {
                    declared,
                    limits,
                    catalog,
                });
            }
            Err(error) => error,
        };
        self.entry.link.send_replace(Link::Stopped);
        let entry = self.entry.entry_id.clone();
        let grace = self.plan.stop_grace();
        let stopped = self.entry.stopped.clone().drop_guard();
        tokio::spawn(async move {
            running.stop(grace, &entry).await;
            drop(stopped);
        });
        Err(error)
    }

    async fn set_up_first(&self, channel: &Channel) -> Result<SetUp, PluginError> {
        let declared = self.name(channel).await?;
        self.entry.set_declared(declared.clone());
        self.apply(channel).await?;
        let inbox = self.configure(channel).await?;
        let limits = match inbox {
            Some(_) if !declared.serves(answerer_service_server::SERVICE_NAME) => {
                return Err(PluginError::new(
                    "the plugin's Configure returned inbox limits, but it serves no \
                     AnswererService",
                ));
            }
            Some(limits) => Some(self.inbox_limits(convert::inbox_slots(&limits)?)),
            None => None,
        };
        let catalog = if declared.serves(tools_service_server::SERVICE_NAME) {
            self.catalog(channel).await?
        } else {
            Vec::new()
        };
        Ok(SetUp {
            declared,
            limits,
            catalog,
        })
    }

    /// Caps the slots at `MAX_ANSWER_SLOTS`, logging the cap.
    fn inbox_limits(&self, asked: NonZeroUsize) -> InboxLimits {
        if asked > MAX_ANSWER_SLOTS {
            tracing::info!(
                entry = %self.entry.entry_id,
                asked,
                most = MAX_ANSWER_SLOTS,
                "a grpc plugin asked for more inbox slots than the host honours"
            );
        }
        let slots = asked.min(MAX_ANSWER_SLOTS);
        InboxLimits {
            slots,
            per_session: slots.saturating_mul(PER_SLOT),
            waiting_sessions: slots.saturating_mul(PER_SLOT),
        }
    }

    async fn begin(&self) -> Result<Running, PluginError> {
        match &self.plan {
            Plan::Launch(launch) => self.launch(launch).await,
            Plan::Connect(dir) => self.connect(dir).await,
        }
    }

    /// Serves the host services for the next process on `listener`.
    fn serve_host(&self, listener: UnixListener) -> Serving {
        let generation = self.generations.fetch_add(1, Ordering::Relaxed) + 1;
        let process_ref = ProcessRef::new(generation);
        let services = HostServices::new(Arc::clone(&self.entry), process_ref.clone());
        Serving {
            process_ref,
            server: tokio::spawn(services.serve(listener)),
        }
    }

    async fn launch(&self, plan: &LaunchPlan) -> Result<Running, PluginError> {
        let dir = socket_dir().map_err(|error| {
            failed(format!(
                "could not make the plugin's socket directory: {error}"
            ))
        })?;
        let host_socket = dir.path().join(HOST_SOCKET);
        let plugin_socket = dir.path().join(PLUGIN_SOCKET);
        let listener = UnixListener::bind(&host_socket)
            .map_err(|error| failed(format!("could not bind host.sock: {error}")))?;
        let serving = self.serve_host(listener);
        let mut env = plan.env.clone();
        env.push((HOST_SOCKET_ENV.into(), host_socket.clone().into()));
        env.push((PLUGIN_SOCKET_ENV.into(), plugin_socket.clone().into()));
        env.push((LIFELINE_ENV.into(), LIFELINE_STDIN.into()));
        let launch = Launch {
            entry: self.entry.entry_id.clone(),
            program: plan.program.clone(),
            env,
        };
        let mut process = self.launcher.launch(&launch).map_err(|error| {
            failed(format!(
                "could not start the plugin {}: {error}",
                plan.program.display()
            ))
        })?;
        let connected = tokio::select! {
            connected = connect(&plugin_socket, SOCKET_WAIT) => connected,
            status = process.wait() => Err(format!(
                "the plugin's process exited before it served plugin.sock: {status}"
            )),
            () = self.entry.stop.cancelled() => {
                Err("the entry stopped before the plugin served plugin.sock".to_owned())
            }
        };
        let connected = match connected {
            Ok(connected) => connected,
            Err(error) => {
                drop(serving);
                terminate(&mut *process, plan.stop_grace, &self.entry.entry_id).await;
                return Err(failed(error));
            }
        };
        Ok(Running {
            life: Life::Process(process, connected.severed),
            serving,
            channel: connected.channel,
            began: Instant::now(),
            _dir: Some(dir),
            _lock: None,
        })
    }

    /// Serves `host.sock` in `dir` and waits for the plugin's `plugin.sock`
    /// within the entry's start budget, since its container may still be
    /// starting.
    async fn connect(&self, dir: &Path) -> Result<Running, PluginError> {
        let plugin_socket = dir.join(PLUGIN_SOCKET);
        let (listener, lock) = bind_shared(dir).await.map_err(failed)?;
        let serving = self.serve_host(listener);
        let within = aura_plugin::START_TIMEOUT;
        let connected = tokio::select! {
            connected = connect(&plugin_socket, within) => connected.map_err(|error| {
                format!(
                    "{error}; the plugin runs beside the server, so check that it is running \
                     and serves {}",
                    plugin_socket.display()
                )
            }),
            () = self.entry.stop.cancelled() => {
                Err("the entry stopped before the plugin served plugin.sock".to_owned())
            }
        };
        let connected = connected.map_err(failed)?;
        Ok(Running {
            life: Life::Connection(connected.severed),
            serving,
            channel: connected.channel,
            began: Instant::now(),
            _dir: None,
            _lock: Some(lock),
        })
    }

    async fn name(&self, channel: &Channel) -> Result<Declared, PluginError> {
        let spec = CallSpec::new(Export::Name).within(SETUP_CALL_TIMEOUT);
        let request = PluginServiceNameRequest {
            host: Some(self.entry.host_info.clone()),
        };
        let entry = &self.entry;
        let named = client::on(
            channel.clone(),
            entry,
            spec,
            request,
            |channel, request| async move { client::plugin(channel).name(request).await },
        )
        .await
        .map_err(|error| setup_failed(&entry.entry_id, error))?;
        let code = self.plan.code(&named.version);
        let name = InstanceName::new(named.name.as_str(), code).map_err(|error| {
            PluginError::new(format!(
                "the grpc plugin's declared name is invalid: {error}"
            ))
        })?;
        Declared::read(named, name)
            .map_err(|error| PluginError::new(format!("the grpc plugin's Name: {error}")))
    }

    /// A plugin that cannot take the overrides fails the start, so a test never
    /// runs a plugin whose traffic is loose. `UNIMPLEMENTED` means the plugin
    /// was built without its SDK's test support.
    #[cfg(feature = "test-support")]
    async fn apply(&self, channel: &Channel) -> Result<(), PluginError> {
        use aura_plugin_proto::testing::v1::{
            OverridesServiceApplyRequest, overrides_service_apply_response,
        };

        let Some(overrides) = self.entry.test_overrides().cloned() else {
            return Ok(());
        };
        let spec = CallSpec::new(Export::Apply).within(SETUP_CALL_TIMEOUT);
        let entry = &self.entry;
        let applied = client::on(
            channel.clone(),
            entry,
            spec,
            OverridesServiceApplyRequest {
                overrides: Some(overrides),
            },
            |channel, request| async move { client::overrides(channel).apply(request).await },
        )
        .await
        .map_err(|error| match error {
            CallError::Unsupported(_) => PluginError::new(
                "the test hands the plugin overrides, but it serves no \
                 aura.plugin.testing.v1.OverridesService; build it with its SDK's test-support \
                 feature",
            ),
            error => setup_failed(&entry.entry_id, error),
        })?;
        match applied.reply {
            Some(overrides_service_apply_response::Reply::Applied(_)) => Ok(()),
            Some(overrides_service_apply_response::Reply::Refused(refused)) => {
                Err(PluginError::new(format!(
                    "the plugin refused the test's overrides: {}",
                    refused.message
                )))
            }
            None => Err(PluginError::new(
                "the plugin's OverridesService.Apply answered with no case, which reads as \
                 refused",
            )),
        }
    }

    #[cfg(not(feature = "test-support"))]
    #[allow(clippy::unused_async)]
    async fn apply(&self, _channel: &Channel) -> Result<(), PluginError> {
        Ok(())
    }

    fn facts(&self) -> v1::Facts {
        let entry = &self.entry;
        v1::Facts {
            agent: Some(convert::agent(&entry.agent)),
            entry_id: entry.entry_id.clone(),
            config_json: entry.config_json.clone(),
        }
    }

    async fn configure(&self, channel: &Channel) -> Result<Option<v1::InboxLimits>, PluginError> {
        let request = PluginServiceConfigureRequest {
            facts: Some(self.facts()),
        };
        let spec = CallSpec::new(Export::Configure).within(SETUP_CALL_TIMEOUT);
        let configured = client::on(
            channel.clone(),
            &self.entry,
            spec,
            request,
            |channel, request| async move { client::plugin(channel).configure(request).await },
        )
        .await
        .map_err(|error| setup_failed(&self.entry.entry_id, error))?;
        match configured.reply {
            Some(plugin_service_configure_response::Reply::Configured(configured)) => {
                Ok(configured.inbox)
            }
            Some(plugin_service_configure_response::Reply::Error(error)) => {
                Err(convert::plugin_error(Some(error)))
            }
            None => Err(failed(CallError::shape(Export::Configure, "no case"))),
        }
    }

    /// A tool the host refuses is left out and reported as `degraded`.
    async fn catalog(&self, channel: &Channel) -> Result<Vec<ToolSpec>, PluginError> {
        let spec = CallSpec::new(Export::Catalog).within(SETUP_CALL_TIMEOUT);
        let catalog = client::on(
            channel.clone(),
            &self.entry,
            spec,
            ToolsServiceCatalogRequest {},
            |channel, request| async move { client::tools(channel).catalog(request).await },
        )
        .await
        .map_err(|error| setup_failed(&self.entry.entry_id, error))?;
        let mut refused = Vec::new();
        let mut tools = Vec::new();
        for tool in catalog.tools {
            let name = tool.name.clone();
            match convert::tool_spec(tool) {
                Ok(tool) => tools.push(tool),
                Err(why) => refused.push(format!("tool `{name}`: {why}")),
            }
        }
        self.entry.refuse(refused);
        Ok(tools)
    }

    /// Starts a process again, or reaches a connected one again, and sets it
    /// up through `Start`, keeping the first process's catalog and routes. A
    /// replaced executable, or a process that declares differently, is a
    /// changed build, which is final. The entry keeps the first process's
    /// inbox, whatever a later `Configure` returns. A process whose setup fails
    /// or whose entry stops is stopped as any other.
    async fn restart(&self) -> Result<Running, Restart> {
        if let Plan::Launch(launch) = &self.plan {
            Self::same_executable(launch).await?;
        }
        let running = match self.begin().await {
            Ok(running) => running,
            Err(_) if self.entry.stop.is_cancelled() => return Err(Restart::Stopped),
            Err(error) => return Err(error.into()),
        };
        let set_up = tokio::select! {
            set_up = self.set_up(&running.channel) => set_up,
            () = self.entry.stop.cancelled() => Err(Restart::Stopped),
        };
        if let Err(error) = set_up {
            running
                .stop(self.plan.stop_grace(), &self.entry.entry_id)
                .await;
            return Err(error);
        }
        Ok(running)
    }

    async fn same_executable(launch: &LaunchPlan) -> Result<(), Restart> {
        let program = launch.program.clone();
        let code = tokio::task::spawn_blocking(move || process::digest(&program))
            .await
            .map_err(|error| failed(format!("hashing the plugin's executable failed: {error}")))?
            .map_err(|error| {
                failed(format!(
                    "could not read the plugin's executable {}: {error}",
                    launch.program.display()
                ))
            })?;
        if code == launch.code {
            Ok(())
        } else {
            Err(Restart::Changed(replaced()))
        }
    }

    async fn set_up(&self, channel: &Channel) -> Result<(), Restart> {
        let declared = self.name(channel).await?;
        let first = self.entry.declared();
        let changed = match &self.plan {
            Plan::Launch(_) => first.and_then(|first| first.differs(&declared)),
            Plan::Connect(_) => first.and_then(|first| first.differs_in_version(&declared)),
        };
        if let Some(changed) = changed.map(redeclared) {
            return Err(Restart::Changed(changed));
        }
        self.apply(channel).await?;
        self.configure(channel).await?;
        self.start_again(channel).await
    }

    /// Retries a transient error within `START_TIMEOUT`, after its
    /// `retry_after` or the backoff, and never sooner than `START_RETRY`.
    async fn start_again(&self, channel: &Channel) -> Result<(), Restart> {
        let until = Instant::now() + aura_plugin::START_TIMEOUT;
        let mut delays = backoff(START_RETRY, MAX_START_RETRY).build();
        loop {
            let error = match start(&self.entry, channel.clone(), until).await {
                Ok(()) => return Ok(()),
                Err(error) => error,
            };
            if !error.is_transient() {
                return Err(error.into());
            }
            let wait = error
                .retry_after()
                .unwrap_or_else(|| delays.next().unwrap_or(MAX_START_RETRY))
                .max(START_RETRY);
            if Instant::now() + wait >= until {
                return Err(error.into());
            }
            tokio::time::sleep(wait).await;
        }
    }

    /// Watches the process until the host lets go of the entry, and restarts it,
    /// or waits to reach it again, each time it goes once `Start` has returned.
    /// An earlier end or a changed build fails the entry.
    async fn watch(self: Arc<Self>, mut running: Running) {
        let entry = &self.entry;
        let _stopped = entry.stopped.clone().drop_guard();
        let restarts = backoff(RESTART_BACKOFF, MAX_RESTART_BACKOFF);
        let mut delays = restarts.build();
        loop {
            let severed = || {
                entry.link.send_replace(Link::Restarting);
                entry.set_down(Some("the plugin's connection broke".to_owned()));
            };
            let ended = tokio::select! {
                ended = running.ended(self.plan.stop_grace(), &entry.entry_id, severed) => ended,
                () = entry.stop.cancelled() => {
                    entry.link.send_replace(Link::Stopped);
                    running.stop(self.plan.stop_grace(), &entry.entry_id).await;
                    return;
                }
            };
            let ran = running.began.elapsed();
            drop(running);
            if entry.stop.is_cancelled() {
                entry.link.send_replace(Link::Stopped);
                return;
            }
            if !entry.exited() {
                let reason = format!("{ended} before its entry started");
                tracing::warn!(entry = %entry.entry_id, "{reason}");
                entry.link.send_replace(Link::Failed(reason));
                return;
            }
            tracing::warn!(entry = %entry.entry_id, "{ended}; starting it again");
            entry.link.send_replace(Link::Restarting);
            entry.set_down(Some(ended));
            if ran >= STABLE {
                delays = restarts.build();
            }
            running = loop {
                let delay = delays.next().unwrap_or(MAX_RESTART_BACKOFF);
                tokio::select! {
                    () = tokio::time::sleep(delay) => {}
                    () = entry.stop.cancelled() => {
                        entry.link.send_replace(Link::Stopped);
                        return;
                    }
                }
                match self.restart().await {
                    Ok(running) => break running,
                    Err(Restart::Stopped) => {
                        entry.link.send_replace(Link::Stopped);
                        return;
                    }
                    Err(Restart::Changed(reason)) => {
                        tracing::error!(entry = %entry.entry_id, "{reason}");
                        entry.link.send_replace(Link::Failed(reason.clone()));
                        entry.restart_failed(reason);
                        return;
                    }
                    Err(Restart::Failed(error)) => {
                        tracing::warn!(
                            entry = %entry.entry_id,
                            %error,
                            "a grpc plugin's process could not start again"
                        );
                        entry.restart_failed(format!(
                            "the plugin's process could not start again: {error}"
                        ));
                    }
                }
            };
            entry.link.send_replace(Link::Up(
                running.channel.clone(),
                running.process_ref().clone(),
            ));
            entry.set_down(None);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_socket_directory_is_private_and_its_sockets_fit_the_path_limit() {
        use std::os::unix::fs::PermissionsExt;

        let dir = socket_dir().unwrap();

        let mode = std::fs::metadata(dir.path()).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o700);
        assert!(dir.path().join(PLUGIN_SOCKET).as_os_str().len() <= MAX_SOCKET_PATH);
    }

    #[tokio::test]
    async fn a_shared_bind_replaces_a_dead_socket_and_refuses_a_live_one() {
        use std::os::unix::fs::PermissionsExt;

        let dir = socket_dir().unwrap();
        let path = dir.path().join(HOST_SOCKET);
        drop(std::os::unix::net::UnixListener::bind(&path).unwrap());

        let held = bind_shared(dir.path()).await.unwrap();
        let mode = std::fs::metadata(&path).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o660);

        let refused = bind_shared(dir.path()).await.unwrap_err();
        assert!(refused.contains("another process serves"), "{refused}");
        drop(held);

        std::fs::remove_file(&path).unwrap();
        let live = std::os::unix::net::UnixListener::bind(&path).unwrap();
        let refused = bind_shared(dir.path()).await.unwrap_err();
        assert!(refused.contains("another process serves"), "{refused}");
        assert!(path.exists(), "a live socket stays");
        drop(live);

        let other = socket_dir().unwrap();
        std::fs::write(other.path().join(HOST_SOCKET), "x").unwrap();
        let refused = bind_shared(other.path()).await.unwrap_err();
        assert!(refused.contains("not a socket"), "{refused}");
    }

    #[tokio::test]
    async fn two_shared_binds_on_one_directory_leave_one_listener_reachable() {
        let dir = socket_dir().unwrap();
        drop(std::os::unix::net::UnixListener::bind(dir.path().join(HOST_SOCKET)).unwrap());

        let (first, second) = tokio::join!(bind_shared(dir.path()), bind_shared(dir.path()));

        let (listener, _lock) = match (first, second) {
            (Ok(bound), Err(refused)) | (Err(refused), Ok(bound)) => {
                assert!(refused.contains("another process serves"), "{refused}");
                bound
            }
            (first, second) => panic!("one bind wins: {:?} {:?}", first.err(), second.err()),
        };
        let connecting = tokio::net::UnixStream::connect(dir.path().join(HOST_SOCKET));
        let (accepted, connected) = tokio::join!(listener.accept(), connecting);
        accepted.unwrap();
        connected.unwrap();
    }
}
