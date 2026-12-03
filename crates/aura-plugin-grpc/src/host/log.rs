use aura_plugin_proto::v1::{
    LogServiceEmitRequest, LogServiceEmitResponse, log_service_server::LogService,
};
use tonic::{Request, Response, Status, Streaming};

use super::HostServices;

#[tonic::async_trait]
impl LogService for HostServices {
    /// The spans the stream opened end with it, also when the handler is
    /// dropped before the stream ends.
    async fn emit(
        &self,
        request: Request<Streaming<LogServiceEmitRequest>>,
    ) -> Result<Response<LogServiceEmitResponse>, Status> {
        let entry = &self.entry;
        let stream = entry.spans.open_stream();
        let mut records = request.into_inner();
        loop {
            match records.message().await {
                Ok(Some(record)) => entry.log_record(stream.id, record),
                Ok(None) => return Ok(Response::new(LogServiceEmitResponse {})),
                Err(status) => return Err(status),
            }
        }
    }
}
