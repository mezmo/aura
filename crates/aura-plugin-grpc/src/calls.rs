//! Export calls in flight, which host-service calls name by their
//! `aura-call-id`.

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use aura_plugin::RunId;
use aura_plugin_proto::{CALL_ID, LOG_LEVEL};
use prost::Message;
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;

use crate::entry::{EntryShared, MessageCheckpoint};
use crate::limits::MAX_MESSAGE_LEN;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Export {
    Name,
    #[cfg(feature = "test-support")]
    Apply,
    Configure,
    Start,
    Routes,
    Catalog,
    Handle,
    Prepare,
    Deliver,
    Dropped,
    Background,
    BeginRun,
    CallTool,
}

impl Export {
    pub(crate) fn as_str(self) -> &'static str {
        match self {
            Self::Name => "PluginService.Name",
            #[cfg(feature = "test-support")]
            Self::Apply => "OverridesService.Apply",
            Self::Configure => "PluginService.Configure",
            Self::Start => "PluginService.Start",
            Self::Routes => "HttpHandlerService.Routes",
            Self::Catalog => "ToolsService.Catalog",
            Self::Handle => "HttpHandlerService.Handle",
            Self::Prepare => "AnswererService.Prepare",
            Self::Deliver => "AnswererService.Deliver",
            Self::Dropped => "AnswererService.Dropped",
            Self::Background => "BackgroundService.Run",
            Self::BeginRun => "ToolsService.BeginRun",
            Self::CallTool => "ToolsService.CallTool",
        }
    }

    /// The calls that set an entry up, which never have the host's handle.
    pub(crate) fn is_setup(self) -> bool {
        match self {
            Self::Name | Self::Configure | Self::Start | Self::Routes | Self::Catalog => true,
            #[cfg(feature = "test-support")]
            Self::Apply => true,
            _ => false,
        }
    }
}

pub(crate) struct CallSpec {
    export: Export,
    session: Option<String>,
    run_id: Option<String>,
    path: Option<String>,
    bound: Option<Bound>,
    responded: Option<Arc<AtomicBool>>,
    parent: Option<tracing::Span>,
    message: Option<(MessageCheckpoint, RunId)>,
}

enum Bound {
    Within(Duration),
    Until(Instant),
}

impl CallSpec {
    pub(crate) fn new(export: Export) -> Self {
        Self {
            export,
            session: None,
            run_id: None,
            path: None,
            bound: None,
            responded: None,
            parent: Some(tracing::Span::current()),
            message: None,
        }
    }

    /// Opens the plugin's spans as roots of their own traces.
    pub(crate) fn root(self) -> Self {
        Self {
            parent: None,
            ..self
        }
    }

    pub(crate) fn within(self, bound: Duration) -> Self {
        Self {
            bound: Some(Bound::Within(bound)),
            ..self
        }
    }

    pub(crate) fn until(self, deadline: Instant) -> Self {
        Self {
            bound: Some(Bound::Until(deadline)),
            ..self
        }
    }

    pub(crate) fn session(self, session: Option<impl Into<String>>) -> Self {
        Self {
            session: session.map(Into::into),
            ..self
        }
    }

    pub(crate) fn run(self, run_id: Option<impl ToString>) -> Self {
        Self {
            run_id: run_id.map(|run_id| run_id.to_string()),
            ..self
        }
    }

    pub(crate) fn path(self, path: impl Into<String>) -> Self {
        Self {
            path: Some(path.into()),
            ..self
        }
    }

    /// A route call, whose deadline ends once `responded` is set.
    pub(crate) fn responded(self, responded: Arc<AtomicBool>) -> Self {
        Self {
            responded: Some(responded),
            ..self
        }
    }

    pub(crate) fn message(self, checkpoint: MessageCheckpoint, run_id: RunId) -> Self {
        Self {
            message: Some((checkpoint, run_id)),
            ..self
        }
    }
}

pub(crate) struct Call {
    pub(crate) id: String,
    pub(crate) export: Export,
    pub(crate) session: Option<String>,
    pub(crate) run_id: Option<String>,
    pub(crate) path: Option<String>,
    deadline: Option<Instant>,
    responded: Option<Arc<AtomicBool>>,
    /// `None` for a root.
    pub(crate) parent: Option<tracing::Span>,
    pub(crate) message: Option<(MessageCheckpoint, RunId)>,
    pub(crate) ended: CancellationToken,
    spans_opened: AtomicUsize,
    held: Mutex<Vec<Held>>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Held {
    Place(u64),
    Span(u64, u64),
}

impl Call {
    /// A route call that has responded has none.
    pub(crate) fn deadline(&self) -> Option<Instant> {
        let responded = self
            .responded
            .as_ref()
            .is_some_and(|responded| responded.load(Ordering::Acquire));
        if responded {
            return None;
        }
        self.deadline
    }

    pub(crate) fn time_left(&self) -> Option<Duration> {
        self.deadline()
            .map(|deadline| deadline.saturating_duration_since(Instant::now()))
    }

    pub(crate) fn open_span(&self, max: usize) -> bool {
        self.spans_opened.fetch_add(1, Ordering::Relaxed) < max
    }

    fn held(&self) -> MutexGuard<'_, Vec<Held>> {
        self.held.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// A call that has ended holds nothing, so on `false` the caller lets go of
    /// `held` itself.
    pub(crate) fn hold(&self, held: Held) -> bool {
        self.held().push(held);
        !self.ended.is_cancelled()
    }

    #[cfg(test)]
    pub(crate) fn held_len(&self) -> usize {
        self.held().len()
    }

    /// Drops the record of a handle the host let go of before the call ended.
    pub(crate) fn forget(&self, held: Held) {
        self.held().retain(|kept| *kept != held);
    }
}

pub(crate) struct Calls {
    /// Begins every call id, so no id repeats across the host's restarts.
    pod: String,
    next: AtomicU64,
    live: Mutex<HashMap<String, Arc<Call>>>,
}

impl Calls {
    pub(crate) fn new(pod: String) -> Self {
        Self {
            pod,
            next: AtomicU64::new(0),
            live: Mutex::default(),
        }
    }

    fn live(&self) -> MutexGuard<'_, HashMap<String, Arc<Call>>> {
        self.live.lock().unwrap_or_else(PoisonError::into_inner)
    }

    pub(crate) fn find(&self, id: &str) -> Option<Arc<Call>> {
        self.live().get(id).cloned()
    }

    fn begin(&self, spec: CallSpec) -> Arc<Call> {
        let id = format!(
            "{}-c{}",
            self.pod,
            self.next.fetch_add(1, Ordering::Relaxed) + 1
        );
        let call = Arc::new(Call {
            id: id.clone(),
            export: spec.export,
            session: spec.session,
            run_id: spec.run_id,
            path: spec.path,
            deadline: spec.bound.map(|bound| match bound {
                Bound::Within(bound) => Instant::now() + bound,
                Bound::Until(deadline) => deadline,
            }),
            responded: spec.responded,
            parent: spec.parent,
            message: spec.message,
            ended: CancellationToken::new(),
            spans_opened: AtomicUsize::new(0),
            held: Mutex::default(),
        });
        self.live().insert(id, Arc::clone(&call));
        call
    }

    fn end(&self, call: &Call) -> Vec<Held> {
        self.live().remove(&call.id);
        call.ended.cancel();
        std::mem::take(&mut *call.held())
    }
}

/// Dropping it ends the call and lets go of the handles, streams and spans the
/// call holds.
pub(crate) struct CallGuard {
    entry: Arc<EntryShared>,
    call: Arc<Call>,
}

impl EntryShared {
    pub(crate) fn begin(self: &Arc<Self>, spec: CallSpec) -> CallGuard {
        CallGuard {
            entry: Arc::clone(self),
            call: self.calls.begin(spec),
        }
    }
}

impl CallGuard {
    #[cfg(test)]
    pub(crate) fn call(&self) -> &Arc<Call> {
        &self.call
    }

    pub(crate) fn request<T>(&self, message: T) -> tonic::Request<T> {
        let mut request = self.streaming_request(message);
        if let Some(left) = self.call.time_left() {
            request.set_timeout(left);
        }
        request
    }

    /// For a call whose deadline bounds only part of it, so it carries no
    /// deadline.
    pub(crate) fn streaming_request<T>(&self, message: T) -> tonic::Request<T> {
        let mut request = tonic::Request::new(message);
        let metadata = request.metadata_mut();
        metadata.insert(
            CALL_ID,
            self.call
                .id
                .parse()
                .expect("a call id is the pod's hex id, a dash, and digits after a letter"),
        );
        if let Some(level) = crate::log::max_level().metadata_value() {
            metadata.insert(
                LOG_LEVEL,
                tonic::metadata::MetadataValue::from_static(level),
            );
        }
        request
    }

    /// Fails a message past the message limit here, rather than through
    /// tonic's encoder, which the host would read as a broken call.
    pub(crate) fn fits(&self, message: &impl Message) -> Result<(), CallError> {
        let len = message.encoded_len();
        if len > MAX_MESSAGE_LEN {
            return Err(CallError::TooLarge(format!(
                "the plugin's {} would carry {len} bytes, over the limit of {MAX_MESSAGE_LEN}",
                self.call.export.as_str()
            )));
        }
        Ok(())
    }
}

impl std::ops::Deref for CallGuard {
    type Target = Call;

    fn deref(&self) -> &Call {
        &self.call
    }
}

impl Drop for CallGuard {
    fn drop(&mut self) {
        let held = self.entry.calls.end(&self.call);
        self.entry.let_go(held);
    }
}

#[derive(Debug)]
pub(crate) enum CallError {
    /// No process took the call, so it never reached the plugin.
    Unreached(String),
    Broken(String),
    /// The connection broke, as on a process exit, so the call may have reached
    /// the plugin.
    Severed(String),
    Unsupported(String),
    TooLarge(String),
}

impl CallError {
    pub(crate) fn reached_plugin(&self) -> bool {
        matches!(self, Self::Broken(_) | Self::Severed(_))
    }

    pub(crate) fn is_final(&self) -> bool {
        matches!(self, Self::Unsupported(_) | Self::TooLarge(_))
    }

    /// The client's `grpc-timeout` running out times the call out, as the
    /// call's own bound does. Any other transport status severs the call
    /// whatever its code. Of the plugin's statuses, `UNIMPLEMENTED` and
    /// `OUT_OF_RANGE` are final and any other breaks the call.
    pub(crate) fn status(export: Export, status: &tonic::Status) -> Self {
        let message = format!(
            "the plugin's {} broke: {} ({:?})",
            export.as_str(),
            status.message(),
            status.code()
        );
        let mut source = std::error::Error::source(status);
        if source.is_some() {
            while let Some(error) = source {
                if error.is::<tonic::TimeoutExpired>() {
                    return Self::timed_out(export);
                }
                source = error.source();
            }
            return Self::Severed(message);
        }
        match status.code() {
            tonic::Code::Unimplemented => {
                Self::Unsupported(format!("the plugin does not implement {}", export.as_str()))
            }
            tonic::Code::OutOfRange => Self::TooLarge(format!(
                "the plugin's {} carried a message past its receiver's limit: {}",
                export.as_str(),
                status.message()
            )),
            _ => Self::Broken(message),
        }
    }

    pub(crate) fn timed_out(export: Export) -> Self {
        Self::Broken(format!("the plugin's {} timed out", export.as_str()))
    }

    pub(crate) fn shape(export: Export, what: &str) -> Self {
        Self::Broken(format!(
            "the plugin's {} answered outside the contract: {what}",
            export.as_str()
        ))
    }
}

impl std::fmt::Display for CallError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Unreached(message)
            | Self::Broken(message)
            | Self::Severed(message)
            | Self::Unsupported(message)
            | Self::TooLarge(message) => f.write_str(message),
        }
    }
}

pub(crate) async fn bounded<T>(
    export: Export,
    bound: Option<Duration>,
    call: impl Future<Output = Result<tonic::Response<T>, tonic::Status>>,
) -> Result<T, CallError> {
    let called = match bound {
        Some(bound) => tokio::time::timeout(bound, call)
            .await
            .map_err(|_| CallError::timed_out(export))?,
        None => call.await,
    };
    called
        .map(tonic::Response::into_inner)
        .map_err(|status| CallError::status(export, &status))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::entry::tests::entry;

    #[tokio::test]
    async fn a_call_is_found_by_its_id_until_it_ends() {
        let entry = entry();
        let call = entry.begin(CallSpec::new(Export::Prepare).within(Duration::from_secs(60)));
        let id = call.id.clone();

        assert!(entry.calls.find(&id).is_some());
        let ended = call.ended.clone();
        drop(call);

        assert!(entry.calls.find(&id).is_none());
        assert!(ended.is_cancelled());
    }

    #[tokio::test]
    async fn every_call_takes_a_fresh_id_that_names_its_pod() {
        let entry = entry();
        let first = entry.begin(CallSpec::new(Export::Prepare)).id.clone();
        let second = entry.begin(CallSpec::new(Export::Prepare)).id.clone();

        assert_ne!(first, second);
        assert!(first.starts_with(&format!("{}-c", entry.pod())), "{first}");
        let other = crate::entry::tests::entry();
        let elsewhere = other.begin(CallSpec::new(Export::Prepare)).id.clone();
        assert_ne!(first, elsewhere, "a restarted host mints ids of its own");
    }

    #[tokio::test]
    async fn a_request_carries_the_call_id_log_level_and_deadline() {
        let entry = entry();
        let call = entry.begin(CallSpec::new(Export::Dropped).within(Duration::from_secs(30)));

        let request = call.request(());

        assert_eq!(
            request.metadata().get(CALL_ID).unwrap().to_str().unwrap(),
            call.id
        );
        let level = request
            .metadata()
            .get(LOG_LEVEL)
            .map(|level| level.to_str().unwrap());
        assert_eq!(level, crate::log::max_level().metadata_value());
        let timeout = request.metadata().get("grpc-timeout").unwrap();
        assert!(!timeout.is_empty());
    }

    #[test]
    fn a_status_the_transport_made_severs_the_call_and_one_the_plugin_sent_breaks_it() {
        let sent = tonic::Status::internal("the plugin panicked");
        let broken_pipe = std::io::Error::from(std::io::ErrorKind::BrokenPipe);
        let made = tonic::Status::from_error(Box::new(broken_pipe));

        assert!(matches!(
            CallError::status(Export::Deliver, &sent),
            CallError::Broken(_)
        ));
        let severed = CallError::status(Export::Deliver, &made);
        assert!(matches!(severed, CallError::Severed(_)), "{severed}");
        assert!(severed.reached_plugin());
    }

    #[test]
    fn the_clients_deadline_times_the_call_out() {
        let expired = tonic::Status::from_error(Box::new(tonic::TimeoutExpired(())));

        let timed_out = CallError::status(Export::Prepare, &expired);

        assert!(matches!(timed_out, CallError::Broken(_)), "{timed_out}");
        assert_eq!(
            timed_out.to_string(),
            CallError::timed_out(Export::Prepare).to_string()
        );
    }

    #[test]
    fn unimplemented_and_out_of_range_are_final_and_no_crash() {
        let unimplemented = CallError::status(Export::Dropped, &tonic::Status::unimplemented(""));
        assert!(matches!(unimplemented, CallError::Unsupported(_)));
        assert!(unimplemented.is_final() && !unimplemented.reached_plugin());
        assert_eq!(
            unimplemented.to_string(),
            "the plugin does not implement AnswererService.Dropped"
        );
        let refused = CallError::status(Export::Deliver, &tonic::Status::out_of_range("big"));
        assert!(matches!(refused, CallError::TooLarge(_)));
        assert!(refused.is_final());
        for code in [
            tonic::Code::ResourceExhausted,
            tonic::Code::Internal,
            tonic::Code::Unknown,
            tonic::Code::NotFound,
        ] {
            let crashed = CallError::status(Export::Deliver, &tonic::Status::new(code, ""));
            assert!(matches!(crashed, CallError::Broken(_)), "{code:?}");
            assert!(!crashed.is_final());
        }
    }

    #[test]
    fn a_status_the_transport_made_severs_the_call_whatever_its_code() {
        for code in [
            tonic::Code::ResourceExhausted,
            tonic::Code::OutOfRange,
            tonic::Code::Unimplemented,
        ] {
            let reset = std::io::Error::from(std::io::ErrorKind::ConnectionReset);
            let mut made = tonic::Status::new(code, "the connection was reset");
            made.set_source(Arc::new(reset));
            let severed = CallError::status(Export::Deliver, &made);
            assert!(
                matches!(severed, CallError::Severed(_)),
                "{code:?}: {severed}"
            );
        }
    }

    #[tokio::test]
    async fn a_message_past_the_limit_fails_before_it_is_sent() {
        let entry = entry();
        let call = entry.begin(CallSpec::new(Export::Deliver));
        let big = aura_plugin_proto::v1::InboxMessage {
            body: vec![0; MAX_MESSAGE_LEN + 1],
            ..Default::default()
        };

        assert!(matches!(call.fits(&big), Err(CallError::TooLarge(_))));
        assert!(
            call.fits(&aura_plugin_proto::v1::InboxMessage::default())
                .is_ok()
        );
    }

    #[tokio::test]
    async fn a_route_call_has_no_deadline_once_it_has_responded() {
        let entry = entry();
        let responded = Arc::new(AtomicBool::new(false));
        let call = entry.begin(
            CallSpec::new(Export::Handle)
                .within(Duration::from_secs(10))
                .responded(Arc::clone(&responded)),
        );

        assert!(call.deadline().is_some());
        responded.store(true, Ordering::Release);
        assert!(call.deadline().is_none());
        assert!(call.request(()).metadata().get("grpc-timeout").is_none());
    }

    #[test]
    fn only_the_setup_exports_are_setup_calls() {
        let setup = [
            Export::Name,
            #[cfg(feature = "test-support")]
            Export::Apply,
            Export::Configure,
            Export::Start,
            Export::Routes,
            Export::Catalog,
        ];
        for export in setup {
            assert!(export.is_setup(), "{}", export.as_str());
        }
        for export in [
            Export::Handle,
            Export::Prepare,
            Export::Deliver,
            Export::Dropped,
            Export::Background,
            Export::BeginRun,
            Export::CallTool,
        ] {
            assert!(!export.is_setup(), "{}", export.as_str());
        }
    }
}
