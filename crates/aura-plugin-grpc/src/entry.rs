use std::hash::BuildHasher;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock, PoisonError, Weak};
use std::time::Duration;

use crate::client::Channel;
use aura_plugin::inbox::Inbox;
use aura_plugin::{AgentView, HostHandle, PluginEntry, ReportedStatus, RunId};
#[cfg(feature = "test-support")]
use aura_plugin_proto::testing::v1::Overrides;
use aura_plugin_proto::v1::HostInfo;
use tokio::sync::watch;
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;

use crate::backlog::EntryHeld;
use crate::calls::{CallError, Held};
use crate::follower::Followers;
use crate::handles::{Handles, ProcessRef};
use crate::handshake::{self, Declared};
use crate::plugin::Loaded;
use crate::span::Spans;

/// How long a call whose connection broke waits to hear whether its process
/// exited.
const EXIT_SETTLE: Duration = Duration::from_secs(1);

pub(crate) type MessageCheckpoint = Arc<Mutex<Option<Vec<u8>>>>;

pub(crate) struct Queued {
    pub(crate) message: Vec<u8>,
    pub(crate) session: String,
    pub(crate) checkpoint: MessageCheckpoint,
    pub(crate) run_id: RunId,
}

#[derive(Clone)]
pub(crate) enum Link {
    Starting,
    Up(Channel, ProcessRef),
    Restarting,
    Failed(String),
    Stopped,
}

pub(crate) struct EntryShared {
    pub(crate) entry_id: String,
    pub(crate) agent: AgentView,
    pub(crate) config_json: String,
    pub(crate) host_info: HostInfo,
    /// What the first process declared in `Name`.
    declared: OnceLock<Declared>,
    pub(crate) tokens: PlaceTokens,
    started: Mutex<Started>,
    host: OnceLock<HostHandle>,
    host_runtime: OnceLock<tokio::runtime::Handle>,
    inbox: OnceLock<Inbox<Queued>>,
    loaded: OnceLock<Weak<Loaded>>,
    shutdown: watch::Sender<Option<CancellationToken>>,
    statuses: Mutex<Statuses>,
    /// The overrides of a host's tests.
    #[cfg(feature = "test-support")]
    test: Option<Overrides>,
    pub(crate) followers: Arc<Followers>,
    pub(crate) subscriptions: Arc<EntryHeld>,
    pub(crate) calls: crate::calls::Calls,
    pub(crate) handles: Handles,
    pub(crate) spans: Spans,
    pub(crate) link: watch::Sender<Link>,
    pub(crate) stop: CancellationToken,
    pub(crate) stopped: CancellationToken,
}

/// The status the plugin last set, and the host's own reasons to show the entry
/// `degraded`.
#[derive(Default)]
struct Statuses {
    reported: Option<(ReportedStatus, Option<String>)>,
    refused: Vec<String>,
    down: Option<String>,
    unstarted: Option<String>,
    failed: Option<(u32, String)>,
    begun: u32,
}

impl Statuses {
    /// `degraded` for the first of the host's reasons that holds, in the order
    /// of `spec/services.md`'s Entry status, or else what the plugin last reported.
    fn effective(&self) -> Option<(ReportedStatus, Option<String>)> {
        let degraded = |reason: String| Some((ReportedStatus::Degraded, Some(reason)));
        if !self.refused.is_empty() {
            return degraded(format!("the host left out {}", self.refused.join("; ")));
        }
        if let Some(reason) = &self.unstarted {
            return degraded(reason.clone());
        }
        if let Some((_, reason)) = &self.failed {
            return degraded(reason.clone());
        }
        if let Some(reason) = &self.down {
            return degraded(reason.clone());
        }
        self.reported.clone()
    }
}

#[derive(Default)]
struct Started {
    state: Option<Vec<u8>>,
    /// The first process exited before `Start` returned.
    dead: bool,
}

impl EntryShared {
    pub(crate) fn new(entry: &PluginEntry, config_json: String) -> Self {
        let pod = {
            let nonce = std::collections::hash_map::RandomState::new()
                .hash_one((std::process::id(), std::time::SystemTime::now()));
            format!("{nonce:016x}")
        };
        Self {
            entry_id: entry.id.clone(),
            agent: entry.agent.clone(),
            config_json,
            host_info: handshake::host_info(),
            declared: OnceLock::new(),
            tokens: PlaceTokens::new(pod.clone()),
            started: Mutex::default(),
            host: OnceLock::new(),
            host_runtime: OnceLock::new(),
            inbox: OnceLock::new(),
            loaded: OnceLock::new(),
            shutdown: watch::Sender::new(None),
            statuses: Mutex::default(),
            #[cfg(feature = "test-support")]
            test: None,
            followers: Arc::default(),
            subscriptions: Arc::default(),
            calls: crate::calls::Calls::new(pod),
            handles: Handles::default(),
            spans: Spans::default(),
            link: watch::Sender::new(Link::Starting),
            stop: CancellationToken::new(),
            stopped: CancellationToken::new(),
        }
    }

    /// A restarted process keeps this id.
    pub(crate) fn pod(&self) -> &str {
        &self.tokens.pod
    }

    pub(crate) fn host(&self) -> Option<HostHandle> {
        self.host.get().cloned()
    }

    pub(crate) fn declared(&self) -> Option<&Declared> {
        self.declared.get()
    }

    pub(crate) fn set_declared(&self, declared: Declared) {
        let _ = self.declared.set(declared);
    }

    pub(crate) fn inbox(&self) -> Option<Inbox<Queued>> {
        self.inbox.get().cloned()
    }

    pub(crate) fn loaded(&self) -> Option<Arc<Loaded>> {
        self.loaded.get().and_then(Weak::upgrade)
    }

    pub(crate) fn set_loaded(&self, loaded: &Arc<Loaded>) {
        let _ = self.loaded.set(Arc::downgrade(loaded));
    }

    /// Takes the first host handle given, mirrors its shutdown and applies the
    /// status the plugin set before it. Builds the inbox with `inbox` once.
    pub(crate) fn attach(
        &self,
        host: &HostHandle,
        background: bool,
        inbox: Option<impl FnOnce() -> Inbox<Queued>>,
    ) {
        if self.host.set(Arc::clone(host)).is_ok() {
            if let Ok(runtime) = tokio::runtime::Handle::try_current() {
                let _ = self.host_runtime.set(runtime);
            }
            self.shutdown.send_replace(Some(host.shutdown()));
            let mut statuses = self.statuses();
            if statuses.reported.is_none() && !background {
                statuses.reported = Some((ReportedStatus::Running, None));
            }
            if let Some((status, reason)) = statuses.effective() {
                host.set_status(status, reason);
            }
        }
        if let Some(build) = inbox {
            self.inbox.get_or_init(build);
        }
    }

    /// Counts a host that attaches after the wait began.
    pub(crate) fn shutdown_begun(&self) -> impl Future<Output = ()> + Send + 'static {
        let mut attached = self.shutdown.subscribe();
        async move {
            let token = match attached.wait_for(Option::is_some).await {
                Ok(token) => token.clone(),
                Err(_) => None,
            };
            match token {
                Some(token) => token.cancelled_owned().await,
                None => std::future::pending().await,
            }
        }
    }

    #[cfg(feature = "test-support")]
    pub(crate) fn test_overrides(&self) -> Option<&Overrides> {
        self.test.as_ref()
    }

    #[cfg(feature = "test-support")]
    pub(crate) fn with_test_overrides(mut self, overrides: Option<Overrides>) -> Self {
        self.test = overrides;
        self
    }

    fn statuses(&self) -> MutexGuard<'_, Statuses> {
        self.statuses.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn report(&self, statuses: &Statuses) {
        if let (Some(host), Some((status, reason))) = (self.host.get(), statuses.effective()) {
            host.set_status(status, reason);
        }
    }

    /// While one of the host's reasons holds, the entry shows `degraded`
    /// whatever the plugin reports.
    pub(crate) fn set_status(&self, status: ReportedStatus, reason: Option<String>) {
        let mut statuses = self.statuses();
        statuses.reported = Some((status, reason));
        if statuses
            .failed
            .as_ref()
            .is_some_and(|(attempt, _)| statuses.begun > *attempt)
        {
            statuses.failed = None;
        }
        self.report(&statuses);
    }

    pub(crate) fn background_begun(&self, attempt: u32) {
        self.statuses().begun = attempt;
    }

    /// Shows `degraded` until the plugin sets a status after a later attempt
    /// begins, or a later attempt returns `done`.
    pub(crate) fn background_failed(&self, attempt: u32, reason: String) {
        let mut statuses = self.statuses();
        statuses.failed = Some((attempt, reason));
        self.report(&statuses);
    }

    pub(crate) fn background_done(&self) {
        let mut statuses = self.statuses();
        statuses.failed = None;
        statuses.reported = Some((ReportedStatus::Running, None));
        self.report(&statuses);
    }

    /// `None` clears it once a restarted process's `Configure` has returned.
    pub(crate) fn set_down(&self, down: Option<String>) {
        let mut statuses = self.statuses();
        if down.is_none() {
            statuses.unstarted = None;
        }
        statuses.down = down;
        self.report(&statuses);
    }

    /// Holds until [`set_down`](Self::set_down) clears it.
    pub(crate) fn restart_failed(&self, reason: String) {
        let mut statuses = self.statuses();
        statuses.unstarted = Some(reason);
        self.report(&statuses);
    }

    pub(crate) fn refuse(&self, refused: Vec<String>) {
        if refused.is_empty() {
            return;
        }
        for item in &refused {
            tracing::warn!(entry = %self.entry_id, "a grpc plugin's {item} is left out");
        }
        let mut statuses = self.statuses();
        statuses.refused.extend(refused);
        self.report(&statuses);
    }

    fn started_lock(&self) -> MutexGuard<'_, Started> {
        self.started.lock().unwrap_or_else(PoisonError::into_inner)
    }

    pub(crate) fn started(&self) -> Option<Vec<u8>> {
        self.started_lock().state.clone()
    }

    /// `false` when the first process exited before `Start` returned.
    pub(crate) fn set_started(&self, state: Vec<u8>) -> bool {
        let mut started = self.started_lock();
        if started.dead {
            return false;
        }
        started.state = Some(state);
        true
    }

    /// Says whether the entry had started, and so restarts the process.
    pub(crate) fn exited(&self) -> bool {
        let mut started = self.started_lock();
        if started.state.is_some() {
            return true;
        }
        started.dead = true;
        false
    }

    pub(crate) fn let_go(&self, held: Vec<Held>) {
        for held in held {
            match held {
                Held::Place(id) => self.handles.release(id),
                Held::Span(stream, id) => self.spans.close(stream, id),
            }
        }
    }

    pub(crate) fn on_host_runtime(&self) -> tokio::runtime::Handle {
        self.host_runtime
            .get()
            .cloned()
            .unwrap_or_else(tokio::runtime::Handle::current)
    }

    /// Runs `future` on the attached host's runtime, so the runs, tasks and
    /// timers it starts belong to the host.
    pub(crate) async fn on_host<F>(&self, future: F) -> Result<F::Output, tonic::Status>
    where
        F: Future + Send + 'static,
        F::Output: Send + 'static,
    {
        match self.host_runtime.get() {
            Some(runtime) => Aborting(runtime.spawn(future)).await.map_err(|error| {
                tonic::Status::internal(format!("the host's task ended: {error}"))
            }),
            None => Ok(future.await),
        }
    }

    /// [`on_host`](Self::on_host) for work that runs to its end even when the
    /// caller stops waiting.
    pub(crate) async fn on_host_to_end<F>(&self, future: F) -> Result<F::Output, tonic::Status>
    where
        F: Future + Send + 'static,
        F::Output: Send + 'static,
    {
        self.on_host_runtime()
            .spawn(future)
            .await
            .map_err(|error| tonic::Status::internal(format!("the host's task ended: {error}")))
    }

    pub(crate) async fn channel(&self, until: Option<Instant>) -> Result<Channel, CallError> {
        let mut link = self.link.subscribe();
        let waiting = async {
            loop {
                let current = link.borrow_and_update().clone();
                match current {
                    Link::Up(channel, _) => return Ok(channel),
                    Link::Failed(reason) => return Err(CallError::Unreached(reason)),
                    Link::Stopped => {
                        return Err(CallError::Unreached(
                            "the plugin's process has stopped".to_owned(),
                        ));
                    }
                    Link::Starting | Link::Restarting => {}
                }
                if link.changed().await.is_err() {
                    return Err(CallError::Unreached(
                        "the plugin's process has stopped".to_owned(),
                    ));
                }
            }
        };
        let unreached =
            || CallError::Unreached("the plugin's process did not come up in time".to_owned());
        match until {
            Some(until) => tokio::time::timeout_at(until, waiting)
                .await
                .unwrap_or_else(|_| Err(unreached())),
            None => waiting.await,
        }
    }

    /// After a broken connection, waits until the process has stayed up for
    /// `EXIT_SETTLE` or has exited, so the next call does not reach a process
    /// that has gone.
    pub(crate) async fn settle_after_break(&self) {
        let Link::Up(_, process) = self.link.borrow().clone() else {
            return;
        };
        if tokio::time::timeout(EXIT_SETTLE, process.exited.cancelled())
            .await
            .is_err()
        {
            return;
        }
        let mut link = self.link.subscribe();
        let left = link.wait_for(
            |link| !matches!(link, Link::Up(_, up) if up.generation == process.generation),
        );
        let _ = tokio::time::timeout(EXIT_SETTLE, left).await;
    }
}

/// Aborts the task once dropped, so a host-service call the plugin gives up
/// stops on the host too.
struct Aborting<T>(tokio::task::JoinHandle<T>);

impl<T> Future for Aborting<T> {
    type Output = Result<T, tokio::task::JoinError>;

    fn poll(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<Self::Output> {
        std::pin::Pin::new(&mut self.0).poll(cx)
    }
}

impl<T> Drop for Aborting<T> {
    fn drop(&mut self) {
        self.0.abort();
    }
}

/// The tokens that tell one place in line from every other, which a
/// `SubmitOnce` stores as its claim.
pub(crate) struct PlaceTokens {
    pod: String,
    next: AtomicU64,
}

impl PlaceTokens {
    fn new(pod: String) -> Self {
        Self {
            pod,
            next: AtomicU64::new(0),
        }
    }

    /// Starts with this pod's id for the entry, so no other pod or process
    /// issues it.
    pub(crate) fn mint(&self) -> String {
        format!("{}-{}", self.pod, self.next.fetch_add(1, Ordering::Relaxed))
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use std::time::Duration;

    use super::*;
    use crate::testing::FakeHost;

    pub(crate) fn plugin_entry_on(command: &str) -> PluginEntry {
        PluginEntry {
            settings: serde_json::json!({ "command": command }),
            ..plugin_entry()
        }
    }

    pub(crate) fn plugin_entry() -> PluginEntry {
        PluginEntry {
            id: "e".to_owned(),
            agent: AgentView {
                id: "a".to_owned(),
                has_hitl: false,
            },
            settings: serde_json::json!({"command": "/bin/true"}),
        }
    }

    pub(crate) fn entry() -> Arc<EntryShared> {
        Arc::new(EntryShared::new(
            &plugin_entry(),
            r#"{"key":"k"}"#.to_owned(),
        ))
    }

    #[test]
    fn an_exit_before_start_returned_keeps_the_entry_from_starting() {
        let entry = entry();

        assert!(!entry.exited());
        assert!(!entry.set_started(b"s".to_vec()));
        assert_eq!(entry.started(), None);
    }

    #[test]
    fn an_exit_after_start_returned_starts_the_process_again() {
        let entry = entry();

        assert!(entry.set_started(b"s".to_vec()));
        assert!(entry.exited());
        assert_eq!(entry.started().as_deref(), Some(&b"s"[..]));
    }

    #[tokio::test]
    async fn a_call_waits_for_a_process_until_its_bound() {
        let entry = entry();
        let until = Instant::now() + Duration::from_millis(50);

        let waited = entry.channel(Some(until)).await;

        assert!(matches!(waited, Err(CallError::Unreached(_))));
    }

    #[tokio::test]
    async fn a_call_fails_at_once_on_an_entry_that_failed_or_stopped() {
        let entry = entry();
        entry.link.send_replace(Link::Failed("exited".to_owned()));
        let Err(CallError::Unreached(reason)) = entry.channel(None).await else {
            panic!("a failed entry takes no calls");
        };
        assert_eq!(reason, "exited");

        entry.link.send_replace(Link::Stopped);
        assert!(entry.channel(None).await.is_err());
    }

    /// Neither a process coming back nor a status set during the backoff
    /// writes past a background failure.
    #[tokio::test]
    async fn a_background_failure_holds_until_the_plugin_reports_after_the_next_attempt_begins() {
        let entry = entry();
        let host = FakeHost::new();
        let handle: HostHandle = Arc::clone(&host) as _;
        entry.attach(&handle, true, None::<fn() -> _>);
        let last = || host.statuses().last().cloned().unwrap();
        let failed = (
            ReportedStatus::Degraded,
            Some("the socket closed".to_owned()),
        );

        entry.background_begun(1);
        entry.set_status(ReportedStatus::Running, None);
        entry.background_failed(1, "the socket closed".to_owned());
        assert_eq!(last(), failed);
        entry.set_status(ReportedStatus::Running, None);
        assert_eq!(last(), failed, "a status set in the backoff waits");
        entry.set_down(Some("the plugin's process exited".to_owned()));
        entry.set_down(None);
        assert_eq!(last(), failed, "the process coming back keeps the failure");

        entry.background_begun(2);
        entry.set_status(ReportedStatus::Standby, Some("rate limited".to_owned()));
        assert_eq!(
            last(),
            (ReportedStatus::Standby, Some("rate limited".to_owned()))
        );
        entry.background_failed(2, "again".to_owned());
        entry.background_begun(3);
        entry.background_done();
        assert_eq!(last(), (ReportedStatus::Running, None));
    }

    #[tokio::test]
    async fn the_hosts_reasons_hold_over_the_plugins_status() {
        let entry = entry();
        let host = FakeHost::new();
        let handle: HostHandle = Arc::clone(&host) as _;
        entry.attach(&handle, true, None::<fn() -> _>);
        let last = || host.statuses().last().cloned().unwrap();

        entry.set_status(ReportedStatus::Standby, None);
        entry.set_down(Some("the plugin's process exited".to_owned()));
        assert_eq!(last().0, ReportedStatus::Degraded);
        entry.set_down(None);
        assert_eq!(
            last(),
            (ReportedStatus::Standby, None),
            "the plugin's own status"
        );

        entry.refuse(vec!["route `x`: no listener".to_owned()]);
        entry.background_done();
        let (status, reason) = last();
        assert_eq!(status, ReportedStatus::Degraded);
        assert!(reason.unwrap().contains("route `x`"));
    }

    #[tokio::test]
    async fn a_background_failure_shows_over_the_process_exit_that_caused_it() {
        let entry = entry();
        let host = FakeHost::new();
        let handle: HostHandle = Arc::clone(&host) as _;
        entry.attach(&handle, true, None::<fn() -> _>);

        entry.background_begun(1);
        entry.background_failed(1, "the stream broke".to_owned());
        entry.set_down(Some("the plugin's process exited".to_owned()));

        assert_eq!(
            host.statuses().last(),
            Some(&(
                ReportedStatus::Degraded,
                Some("the stream broke".to_owned())
            ))
        );
    }

    #[tokio::test]
    async fn a_failed_restart_shows_over_the_background_failure_until_one_comes_up() {
        let entry = entry();
        let host = FakeHost::new();
        let handle: HostHandle = Arc::clone(&host) as _;
        entry.attach(&handle, true, None::<fn() -> _>);
        let last = || host.statuses().last().cloned().unwrap();

        entry.background_begun(1);
        entry.background_failed(1, "the stream broke".to_owned());
        entry.set_down(Some("the plugin's process exited".to_owned()));
        entry.restart_failed("the plugin's process could not start again".to_owned());
        assert_eq!(
            last(),
            (
                ReportedStatus::Degraded,
                Some("the plugin's process could not start again".to_owned())
            )
        );

        entry.set_down(None);
        assert_eq!(
            last(),
            (
                ReportedStatus::Degraded,
                Some("the stream broke".to_owned())
            )
        );
    }

    #[tokio::test]
    async fn the_first_host_reports_running_for_a_plugin_without_background_work() {
        let entry = entry();
        let host = FakeHost::new();
        let handle: HostHandle = Arc::clone(&host) as _;

        entry.attach(&handle, false, None::<fn() -> _>);
        entry.attach(&handle, false, None::<fn() -> _>);

        assert_eq!(host.statuses(), [(ReportedStatus::Running, None)]);
    }

    #[tokio::test]
    async fn work_runs_here_until_a_host_attaches() {
        let entry = entry();

        assert_eq!(entry.on_host(async { 7 }).await.unwrap(), 7);
    }
}
