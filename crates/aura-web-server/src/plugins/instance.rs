//! One plugin instance as the host holds it, and the host's calls into it,
//! each under its timeout and span.

use std::collections::HashSet;
use std::panic::AssertUnwindSafe;
use std::sync::{Arc, Mutex, MutexGuard, OnceLock, PoisonError};
use std::time::Duration;

use aura_events::PluginStatus;
use aura_plugin::{
    AgentView, Audience, HostHandle, HttpRequest, HttpResponse, PluginError, PluginInstance, RunId,
    RunInfo, RunOrigin, RunScope, Started, ToolSpec,
};
use futures_util::FutureExt;
use tracing::Instrument;

use super::InstanceKey;

pub(crate) const BEGIN_RUN_TIMEOUT: Duration = Duration::from_secs(10);
pub(crate) const CALL_TOOL_TIMEOUT: Duration = Duration::from_secs(120);
/// The first wait between start attempts, which doubles up to
/// [`MAX_START_BACKOFF`].
pub(crate) const START_BACKOFF: Duration = Duration::from_millis(500);
pub(crate) const MAX_START_BACKOFF: Duration = Duration::from_secs(8);
pub(crate) const HANDLE_HTTP_TIMEOUT: Duration = Duration::from_secs(12);

pub(crate) struct Instance {
    /// The entry id.
    pub(crate) id: aura_config::PluginId,
    /// The name the instance serves under.
    pub(crate) name: String,
    /// What the instance runs under a name of its own.
    pub(crate) code: Option<String>,
    pub(crate) agent: AgentView,
    pub(crate) inner: Box<dyn PluginInstance>,
    /// Every tool the instance can give.
    catalog: Vec<Arc<ToolSpec>>,
    status: Mutex<Shown>,
    pub(crate) instance_key: OnceLock<Option<InstanceKey>>,
    /// The handle the instance calls its host through.
    host: OnceLock<HostHandle>,
    /// The runs this instance started that the host still follows.
    runs: Mutex<HashSet<RunId>>,
}

/// The status an instance shows, with its reason.
struct Shown {
    status: PluginStatus,
    reason: Option<String>,
}

/// Keeps a run among its instance's runs.
pub(crate) struct HeldRun {
    instance: Arc<Instance>,
    run_id: RunId,
}

impl Drop for HeldRun {
    fn drop(&mut self) {
        self.instance.runs().remove(&self.run_id);
    }
}

impl Instance {
    /// Reads the instance's catalog and its own name, once each. The
    /// instance serves under `plugin`, its plugin's name, unless it gives one
    /// of its own. A panic in either is the error.
    pub(crate) fn new(
        id: aura_config::PluginId,
        plugin: &'static str,
        agent: AgentView,
        inner: Box<dyn PluginInstance>,
    ) -> Result<Self, PluginError> {
        let catalog = guarded_sync("tool_catalog", || inner.tool_catalog())?
            .into_iter()
            .map(Arc::new)
            .collect();
        let (name, code) = match guarded_sync("name", || inner.name())? {
            Some(own) => (own.name().to_owned(), Some(own.code().to_owned())),
            None => (plugin.to_owned(), None),
        };
        Ok(Self {
            id,
            name,
            code,
            agent,
            inner,
            catalog,
            status: Mutex::new(Shown {
                status: PluginStatus::Starting,
                reason: None,
            }),
            instance_key: OnceLock::new(),
            host: OnceLock::new(),
            runs: Mutex::default(),
        })
    }

    fn runs(&self) -> MutexGuard<'_, HashSet<RunId>> {
        self.runs.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Holds `run_id` as a run this instance started, until the returned
    /// guard drops.
    pub(crate) fn hold_run(self: &Arc<Self>, run_id: RunId) -> HeldRun {
        self.runs().insert(run_id);
        HeldRun {
            instance: Arc::clone(self),
            run_id,
        }
    }

    /// Whether this instance started `run_id` and the host still follows it.
    pub(crate) fn holds_run(&self, run_id: &RunId) -> bool {
        self.runs().contains(run_id)
    }

    pub(crate) fn host(&self) -> Option<HostHandle> {
        self.host.get().cloned()
    }

    pub(crate) fn set_host(&self, host: HostHandle) {
        let _ = self.host.set(host);
    }

    /// The instance key, or `{entry id}.{agent uuid}` for an instance
    /// without one.
    pub(crate) fn identity(&self) -> String {
        match self.instance_key.get().cloned().flatten() {
            Some(key) => key.as_str().to_owned(),
            None => format!("{}.{}", self.id, super::state::agent_uuid(&self.agent.id)),
        }
    }

    /// `{name}:{identity}:`, which every session of the instance starts
    /// with.
    pub(crate) fn session_prefix(&self) -> String {
        format!("{}:{}:", self.name, self.identity())
    }

    fn shown(&self) -> MutexGuard<'_, Shown> {
        self.status.lock().unwrap_or_else(PoisonError::into_inner)
    }

    pub(crate) fn status(&self) -> (PluginStatus, Option<String>) {
        let shown = self.shown();
        (shown.status, shown.reason.clone())
    }

    pub(crate) fn set_status(&self, status: PluginStatus, reason: Option<String>) {
        let mut shown = self.shown();
        if shown.status != status || shown.reason != reason {
            match status {
                PluginStatus::Degraded => tracing::warn!(
                    plugin = %self.id,
                    agent = %self.agent.id,
                    ?status,
                    reason = reason.as_deref().unwrap_or(""),
                    "plugin status changed"
                ),
                _ => tracing::info!(
                    plugin = %self.id,
                    agent = %self.agent.id,
                    ?status,
                    reason = reason.as_deref().unwrap_or(""),
                    "plugin status changed"
                ),
            }
        }
        *shown = Shown { status, reason };
    }

    pub(crate) fn catalog(&self) -> &[Arc<ToolSpec>] {
        &self.catalog
    }

    /// The catalog's tools whose audience takes in a run from `origin`. A run
    /// is the instance's own when its entry started it.
    pub(crate) fn tools(&self, origin: &RunOrigin) -> Vec<Arc<ToolSpec>> {
        let own = matches!(origin, RunOrigin::Plugin { id } if *id == self.id);
        self.catalog
            .iter()
            .filter(|spec| match spec.audience {
                Audience::Own => own,
                Audience::Others => !own,
            })
            .cloned()
            .collect()
    }

    pub(crate) fn span(&self, op: &'static str) -> tracing::Span {
        tracing::info_span!(
            "plugin.call",
            plugin = %self.id,
            agent = %self.agent.id,
            op,
        )
    }

    /// Starts the instance within `timeout`. A transient failure is tried
    /// again after its `retry_after`, never under
    /// [`START_BACKOFF`], or after a backoff from [`START_BACKOFF`] doubling
    /// up to [`MAX_START_BACKOFF`], while the next attempt can begin before
    /// the deadline. A wait past the deadline, however long, fails the start.
    /// Each attempt gets the time left, and the last failure is the result.
    pub(crate) async fn start(&self, timeout: Duration) -> Result<Started, PluginError> {
        let began = tokio::time::Instant::now();
        let deadline = began.checked_add(timeout);
        let attempts = async {
            let mut backoff = START_BACKOFF;
            loop {
                let left = deadline.map_or(timeout, |deadline| {
                    deadline.saturating_duration_since(tokio::time::Instant::now())
                });
                let error = match guarded(left, "start", self.inner.start()).await {
                    Ok(started) => return Ok(started),
                    Err(error) => error,
                };
                let wait = error
                    .retry_after()
                    .map_or(backoff, |wait| wait.max(START_BACKOFF));
                let next = tokio::time::Instant::now().checked_add(wait);
                let fits = match (next, deadline) {
                    (Some(next), Some(deadline)) => next < deadline,
                    (Some(_), None) => true,
                    (None, _) => false,
                };
                if !error.is_transient() || !fits {
                    return Err(error);
                }
                tracing::warn!(
                    plugin = %self.id,
                    agent = %self.agent.id,
                    %error,
                    retry_in = ?wait,
                    "plugin start failed; retrying"
                );
                tokio::time::sleep(wait).await;
                if error.retry_after().is_none() {
                    backoff = (backoff * 2).min(MAX_START_BACKOFF);
                }
            }
        };
        attempts.instrument(self.span("start")).await
    }

    pub(crate) async fn begin_run(&self, run: RunInfo) -> Result<Arc<dyn RunScope>, PluginError> {
        let Some(host) = self.host() else {
            return Err(PluginError::new("the plugin did not start"));
        };
        let span = self.span("begin_run");
        guarded(
            BEGIN_RUN_TIMEOUT,
            "begin_run",
            self.inner.begin_run(host, run),
        )
        .instrument(span)
        .await
    }

    /// The instance's answer to `request`, which must arrive within
    /// `HANDLE_HTTP_TIMEOUT`. The span records no bodies.
    pub(crate) async fn handle_http(
        &self,
        request: HttpRequest,
    ) -> Result<HttpResponse, PluginError> {
        let Some(host) = self.host() else {
            return Err(PluginError::new("the plugin did not start"));
        };
        let span = self.span("handle_http");
        guarded(
            HANDLE_HTTP_TIMEOUT,
            "handle_http",
            self.inner.handle_http(host, request),
        )
        .instrument(span)
        .await
    }

    /// `scope`'s guidance for `run_id`, one of this instance's scopes. A
    /// panic is logged and gives none.
    pub(crate) fn guidance(&self, scope: &dyn RunScope, run_id: RunId) -> Option<String> {
        guarded_sync("guidance", || scope.guidance()).unwrap_or_else(|error| {
            tracing::error!(
                plugin = %self.id,
                agent = %self.agent.id,
                run_id = %run_id,
                %error,
                "plugin guidance failed; the run gets none from this scope"
            );
            None
        })
    }
}

/// `call` bounded by `timeout`, with a panic or a timeout as its error. A
/// timeout is transient.
async fn guarded<T>(
    timeout: Duration,
    op: &str,
    call: impl Future<Output = Result<T, PluginError>>,
) -> Result<T, PluginError> {
    match tokio::time::timeout(timeout, AssertUnwindSafe(call).catch_unwind()).await {
        Ok(Ok(result)) => result,
        Ok(Err(panic)) => Err(panicked(op, &*panic)),
        Err(_) => Err(PluginError::transient(format!(
            "{op} timed out after {} s",
            timeout.as_secs()
        ))),
    }
}

/// `call`, with a panic as its error.
pub(crate) fn guarded_sync<T>(op: &str, call: impl FnOnce() -> T) -> Result<T, PluginError> {
    std::panic::catch_unwind(AssertUnwindSafe(call)).map_err(|panic| panicked(op, &*panic))
}

fn panicked(op: &str, panic: &(dyn std::any::Any + Send)) -> PluginError {
    PluginError::new(format!(
        "{op} panicked: {}",
        aura::runtime::panic_message(panic)
    ))
}
