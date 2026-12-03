use aura_plugin_proto::v1::{
    HostServiceSetStatusRequest, HostServiceSetStatusResponse, HostServiceShutdownRequest,
    HostServiceShutdownResponse, host_service_server::HostService,
};
use tonic::{Request, Response, Status};

use super::{HostServices, Streamed};
use crate::convert;

#[tonic::async_trait]
impl HostService for HostServices {
    type ShutdownStream = Streamed<HostServiceShutdownResponse>;

    /// Sends one message once shutdown begins. The stream ends once the host
    /// lets go of the entry or of the process, or once the process's
    /// connection goes, whatever call it came in, which is how a process the
    /// host connects to learns to exit.
    async fn shutdown(
        &self,
        request: Request<HostServiceShutdownRequest>,
    ) -> Result<Response<Self::ShutdownStream>, Status> {
        let ctx = self.ctx(&request)?;
        let begun = ctx.entry.shutdown_begun();
        let exited = ctx.process.exited.clone();
        let stopping = ctx.process.stopping.clone();
        let entry = std::sync::Arc::clone(&ctx.entry);
        Ok(Response::new(ctx.stream(move |sender| async move {
            tokio::select! {
                biased;
                () = begun => {
                    if sender.send(Ok(HostServiceShutdownResponse {})).await.is_err() {
                        return;
                    }
                }
                () = exited.cancelled() => return,
                () = entry.stop.cancelled() => return,
                () = stopping.cancelled() => return,
                () = sender.closed() => return,
            }
            tokio::select! {
                () = entry.stop.cancelled() => {}
                () = exited.cancelled() => {}
                () = stopping.cancelled() => {}
                () = sender.closed() => {}
            }
        })))
    }

    async fn set_status(
        &self,
        request: Request<HostServiceSetStatusRequest>,
    ) -> Result<Response<HostServiceSetStatusResponse>, Status> {
        let ctx = self.ctx(&request)?;
        let request = request.into_inner();
        let status = convert::reported_status(request.status).map_err(Status::invalid_argument)?;
        ctx.entry.set_status(status, request.reason);
        Ok(Response::new(HostServiceSetStatusResponse {}))
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;
    use std::time::Duration;

    use aura_plugin::{HostHandle, ReportedStatus};
    use aura_plugin_proto::v1::ReportedStatus as WireStatus;
    use futures_util::StreamExt;

    use super::*;
    use crate::entry::tests::entry;
    use crate::handles::ProcessRef;
    use crate::host::tests::{services, within};
    use crate::testing::FakeHost;

    #[tokio::test]
    async fn the_shutdown_stream_sends_one_message_and_ends_with_the_entry() {
        let entry = entry();
        let services = services(&entry);
        let host = FakeHost::new();
        let mut stream = services
            .shutdown(within(HostServiceShutdownRequest {}, None))
            .await
            .unwrap()
            .into_inner();
        let handle: HostHandle = Arc::clone(&host) as _;
        entry.attach(&handle, true, None::<fn() -> _>);

        let early = tokio::time::timeout(Duration::from_millis(50), stream.next()).await;
        assert!(early.is_err(), "nothing before shutdown begins");
        host.begin_shutdown();

        let message = tokio::time::timeout(Duration::from_secs(5), stream.next())
            .await
            .unwrap()
            .unwrap();
        assert!(message.is_ok());
        let held = tokio::time::timeout(Duration::from_millis(50), stream.next()).await;
        assert!(
            held.is_err(),
            "the stream stays open while the host holds the entry"
        );
        entry.stop.cancel();
        let ended = tokio::time::timeout(Duration::from_secs(5), stream.next()).await;
        assert!(matches!(ended, Ok(None)));

        let mut late = services
            .shutdown(within(HostServiceShutdownRequest {}, None))
            .await
            .unwrap()
            .into_inner();
        assert!(matches!(late.next().await, Some(Ok(_))));
    }

    #[tokio::test]
    async fn a_shutdown_stream_outside_calls_ends_once_the_host_lets_go_of_the_process() {
        let entry = entry();
        let process = ProcessRef::new(1);
        let services = HostServices::new(Arc::clone(&entry), process.clone());
        let mut stream = services
            .shutdown(within(HostServiceShutdownRequest {}, None))
            .await
            .unwrap()
            .into_inner();

        let held = tokio::time::timeout(Duration::from_millis(50), stream.next()).await;
        assert!(
            held.is_err(),
            "the stream stays open while the host holds it"
        );
        process.stopping.cancel();

        let ended = tokio::time::timeout(Duration::from_secs(5), stream.next()).await;
        assert!(matches!(ended, Ok(None)), "{ended:?}");
    }

    #[tokio::test]
    async fn a_shutdown_stream_outside_calls_ends_once_its_process_is_gone() {
        let entry = entry();
        let process = ProcessRef::new(1);
        let services = HostServices::new(Arc::clone(&entry), process.clone());
        let mut stream = services
            .shutdown(within(HostServiceShutdownRequest {}, None))
            .await
            .unwrap()
            .into_inner();

        process.exited.cancel();

        let ended = tokio::time::timeout(Duration::from_secs(5), stream.next()).await;
        assert!(matches!(ended, Ok(None)), "{ended:?}");
    }

    #[tokio::test]
    async fn a_status_set_before_the_host_arrives_is_applied_once_it_does() {
        let entry = entry();
        let services = services(&entry);
        let request = HostServiceSetStatusRequest {
            status: WireStatus::Standby as i32,
            reason: Some("limit".to_owned()),
        };

        services.set_status(within(request, None)).await.unwrap();
        let host = FakeHost::new();
        let handle: HostHandle = Arc::clone(&host) as _;
        entry.attach(&handle, true, None::<fn() -> _>);

        assert_eq!(
            host.statuses(),
            [(ReportedStatus::Standby, Some("limit".to_owned()))]
        );

        let degraded = HostServiceSetStatusRequest {
            status: WireStatus::Degraded as i32,
            reason: None,
        };
        services.set_status(within(degraded, None)).await.unwrap();
        assert_eq!(host.statuses().last().unwrap().0, ReportedStatus::Degraded);
    }

    #[tokio::test]
    async fn an_unset_or_unnamed_status_breaks_the_contract() {
        let entry = entry();
        for status in [0, 42] {
            let error = services(&entry)
                .set_status(within(
                    HostServiceSetStatusRequest {
                        status,
                        reason: None,
                    },
                    None,
                ))
                .await
                .unwrap_err();
            assert_eq!(error.code(), tonic::Code::InvalidArgument);
            assert!(error.message().contains(&status.to_string()) || status == 0);
        }
    }
}
