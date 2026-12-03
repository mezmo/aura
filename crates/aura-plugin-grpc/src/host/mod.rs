//! The host services one entry's process reaches on its `host.sock`.

pub(crate) mod inbox;
mod log;
mod runs;
mod service;
mod store;

use std::pin::Pin;
use std::sync::Arc;
use std::time::Duration;

use aura_plugin::HostHandle;
use aura_plugin_proto::CALL_ID;
use aura_plugin_proto::v1::{
    StoreError, bus_service_server::BusServiceServer, host_service_server::HostServiceServer,
    inbox_service_server::InboxServiceServer, kv_service_server::KvServiceServer,
    log_service_server::LogServiceServer, records_service_server::RecordsServiceServer,
    runs_service_server::RunsServiceServer,
};
use futures_util::Stream;
use tokio::net::UnixListener;
use tokio::sync::mpsc;
use tokio::time::Instant;
use tokio_stream::wrappers::{ReceiverStream, UnixListenerStream};
use tokio_util::sync::CancellationToken;
use tonic::Status;

use crate::calls::{Call, Export};
use crate::convert;
use crate::entry::EntryShared;
use crate::handles::ProcessRef;
use crate::limits::{MAX_HOST_STREAMS, MAX_MESSAGE_LEN};

const STORE_TIMEOUT: Duration = Duration::from_secs(5);

/// How long before its export call ends a store call gives up, so a slow store
/// never runs the call out of time.
const STORE_MARGIN: Duration = Duration::from_secs(1);

const OUT_OF_TIME: &str = "the export call's time ran out";

pub(crate) const NOT_READY: &str = "the host is not ready; call this from a call other than \
     PluginService.Configure or PluginService.Start, or once the entry has started";

/// A batching target for one stream message, which always carries at least one
/// item.
pub(crate) const MAX_BATCH_BYTES: usize = 4 * 1024 * 1024;

pub(crate) type Streamed<T> = Pin<Box<dyn Stream<Item = Result<T, Status>> + Send>>;

#[derive(Clone)]
pub(crate) struct HostServices {
    entry: Arc<EntryShared>,
    process: ProcessRef,
}

pub(crate) struct Ctx {
    pub(crate) entry: Arc<EntryShared>,
    pub(crate) call: Option<Arc<Call>>,
    process: ProcessRef,
}

macro_rules! limited {
    ($server:ident, $services:expr) => {
        $server::new($services.clone())
            .max_decoding_message_size(MAX_MESSAGE_LEN)
            .max_encoding_message_size(MAX_MESSAGE_LEN)
    };
}

impl HostServices {
    pub(crate) fn new(entry: Arc<EntryShared>, process: ProcessRef) -> Self {
        Self { entry, process }
    }

    /// Serves the host services on `listener` until the process exits.
    pub(crate) async fn serve(self, listener: UnixListener) {
        let exited = self.process.exited.clone();
        let router = tonic::transport::Server::builder()
            .max_concurrent_streams(MAX_HOST_STREAMS)
            .add_service(limited!(HostServiceServer, self))
            .add_service(limited!(LogServiceServer, self))
            .add_service(limited!(KvServiceServer, self))
            .add_service(limited!(RecordsServiceServer, self))
            .add_service(limited!(BusServiceServer, self))
            .add_service(limited!(RunsServiceServer, self))
            .add_service(limited!(InboxServiceServer, self));
        let served = router
            .serve_with_incoming_shutdown(
                UnixListenerStream::new(listener),
                exited.cancelled_owned(),
            )
            .await;
        if let Err(error) = served {
            tracing::warn!(
                entry = %self.entry.entry_id,
                %error,
                "a grpc plugin's host services stopped"
            );
        }
    }

    /// Fails with `FAILED_PRECONDITION` for a call id that names no export call
    /// in flight.
    pub(crate) fn ctx<T>(&self, request: &tonic::Request<T>) -> Result<Ctx, Status> {
        let call = match request.metadata().get(CALL_ID) {
            None => None,
            Some(value) => {
                let id = value
                    .to_str()
                    .map_err(|_| Status::invalid_argument("aura-call-id is not ASCII"))?;
                let call = self.entry.calls.find(id).ok_or_else(|| {
                    Status::failed_precondition(format!(
                        "the call id `{id}` names no export call in flight"
                    ))
                })?;
                Some(call)
            }
        };
        Ok(Ctx {
            entry: Arc::clone(&self.entry),
            call,
            process: self.process.clone(),
        })
    }
}

impl Ctx {
    pub(crate) fn setup(&self) -> Option<Export> {
        self.call
            .as_ref()
            .map(|call| call.export)
            .filter(|export| export.is_setup())
    }

    pub(crate) fn host(&self) -> Option<HostHandle> {
        if self.setup().is_some() {
            return None;
        }
        self.entry.host()
    }

    /// A setup call's store call is refused rather than left to read as
    /// transient, which would retry `Start` until its timeout.
    pub(crate) fn no_handle(&self) -> StoreError {
        match self.setup() {
            Some(export) => convert::invalid(format!(
                "a store call cannot run during {}, since setup calls never have the host's \
                 handle",
                export.as_str()
            )),
            None => convert::unavailable(NOT_READY),
        }
    }

    pub(crate) fn store_bound(&self) -> Option<Duration> {
        bound_before(self.call.as_ref().and_then(|call| call.deadline()))
    }

    /// Cancelled once a stream this call opens must end.
    pub(crate) fn stream_end(&self) -> CancellationToken {
        match &self.call {
            Some(call) => call.ended.clone(),
            None => self.process.exited.clone(),
        }
    }

    pub(crate) async fn on_host<F>(&self, future: F) -> Result<F::Output, Status>
    where
        F: Future + Send + 'static,
        F::Output: Send + 'static,
    {
        self.entry.on_host(future).await
    }

    /// A server stream fed by `produce` on the host's runtime.
    pub(crate) fn stream<T, F>(
        &self,
        produce: impl FnOnce(mpsc::Sender<Result<T, Status>>) -> F,
    ) -> Streamed<T>
    where
        T: Send + 'static,
        F: Future<Output = ()> + Send + 'static,
    {
        let (sender, receiver) = mpsc::channel(1);
        self.entry.spawn(produce(sender));
        Box::pin(ReceiverStream::new(receiver))
    }
}

impl EntryShared {
    pub(crate) fn spawn(&self, future: impl Future<Output = ()> + Send + 'static) {
        drop(self.on_host_runtime().spawn(future));
    }
}

/// Answers `unavailable` with `OUT_OF_TIME` past `bound`.
pub(crate) async fn bounded<T>(
    bound: Option<Duration>,
    call: impl Future<Output = Result<T, aura_plugin::StoreError>>,
) -> Result<T, StoreError> {
    let out_of_time = || convert::unavailable(OUT_OF_TIME);
    match bound {
        None => call.await.map_err(convert::store_error),
        Some(bound) if bound.is_zero() => Err(out_of_time()),
        Some(bound) => match tokio::time::timeout(bound, call).await {
            Ok(called) => called.map_err(convert::store_error),
            Err(_) => Err(out_of_time()),
        },
    }
}

pub(crate) fn bound_before(deadline: Option<Instant>) -> Option<Duration> {
    let left = deadline?
        .saturating_duration_since(Instant::now())
        .saturating_sub(STORE_MARGIN);
    (left < STORE_TIMEOUT).then_some(left)
}

pub(crate) fn required<T>(field: Option<T>, name: &str) -> Result<T, Status> {
    field.ok_or_else(|| Status::invalid_argument(format!("`{name}` is unset")))
}

pub(crate) fn stale(what: &str) -> Status {
    Status::failed_precondition(format!("the host no longer holds that {what}"))
}

/// The `rest` of a session a plugin names, within `MAX_SESSION_REST_LEN`.
pub(crate) struct SessionRest(String);

impl SessionRest {
    pub(crate) fn parse(rest: String) -> Result<Self, Status> {
        if rest.len() > crate::limits::MAX_SESSION_REST_LEN {
            return Err(Status::invalid_argument(format!(
                "`rest` is {} bytes, over the limit of {}",
                rest.len(),
                crate::limits::MAX_SESSION_REST_LEN
            )));
        }
        Ok(Self(rest))
    }

    pub(crate) fn as_str(&self) -> &str {
        &self.0
    }
}

pub(crate) fn call_ended() -> Status {
    Status::failed_precondition("the export call that opened the stream has ended")
}

/// The producer returns at once, and `FAILED_PRECONDITION` goes out once the
/// stream has room.
pub(crate) fn end_with_call<T: Send + 'static>(sender: &mpsc::Sender<Result<T, Status>>) {
    let sender = sender.clone();
    tokio::spawn(async move {
        tokio::select! {
            _ = sender.send(Err(call_ended())) => {}
            () = sender.closed() => {}
        }
    });
}

#[cfg(test)]
pub(crate) mod tests {
    use aura_plugin_proto::v1::store_error;

    use super::*;
    use crate::calls::CallSpec;
    use crate::entry::tests::entry;

    pub(crate) fn services(entry: &Arc<EntryShared>) -> HostServices {
        HostServices::new(Arc::clone(entry), ProcessRef::new(1))
    }

    pub(crate) fn within<T>(message: T, call_id: Option<&str>) -> tonic::Request<T> {
        let mut request = tonic::Request::new(message);
        if let Some(id) = call_id {
            request.metadata_mut().insert(CALL_ID, id.parse().unwrap());
        }
        request
    }

    #[derive(Debug, PartialEq, Eq)]
    pub(crate) enum Class {
        Invalid,
        /// With its message.
        Unavailable(String),
    }

    pub(crate) fn class(error: &StoreError) -> Option<Class> {
        match &error.kind {
            Some(store_error::Kind::Invalid(_)) => Some(Class::Invalid),
            Some(store_error::Kind::Unavailable(unavailable)) => {
                Some(Class::Unavailable(unavailable.message.clone()))
            }
            None => None,
        }
    }

    pub(crate) fn out_of_time() -> Option<Class> {
        Some(Class::Unavailable(OUT_OF_TIME.to_owned()))
    }

    #[tokio::test]
    async fn a_call_id_that_names_no_call_fails_and_a_live_one_ties_the_call() {
        let entry = entry();
        let services = services(&entry);
        let call = entry.begin(CallSpec::new(Export::Prepare));

        let error = services.ctx(&within((), Some("p-c404"))).err().unwrap();
        assert_eq!(error.code(), tonic::Code::FailedPrecondition);

        let ctx = services.ctx(&within((), Some(&call.id))).unwrap();
        assert_eq!(ctx.call.unwrap().id, call.id);
        assert!(services.ctx(&within((), None)).unwrap().call.is_none());
    }

    #[test]
    fn a_store_call_gives_up_a_second_before_its_call_ends() {
        assert_eq!(bound_before(None), None);
        let far = Instant::now() + Duration::from_secs(60);
        assert_eq!(bound_before(Some(far)), None);
        let near = Instant::now() + Duration::from_secs(3);
        let bound = bound_before(Some(near)).unwrap();
        assert!(bound <= Duration::from_secs(2), "{bound:?}");
        assert_eq!(bound_before(Some(Instant::now())), Some(Duration::ZERO));
    }

    #[tokio::test]
    async fn a_store_call_past_its_bound_answers_unavailable_out_of_time() {
        let slow = bounded(Some(Duration::from_millis(10)), async {
            tokio::time::sleep(Duration::from_secs(5)).await;
            Ok(())
        });
        let error = slow.await.unwrap_err();
        assert_eq!(class(&error), out_of_time());
        let none_left = bounded(Some(Duration::ZERO), async { Ok(()) });
        assert!(none_left.await.is_err());
    }
}
