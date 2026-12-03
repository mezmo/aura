use aura_plugin_proto::v1::{
    LogServiceEmitRequest, LogServiceEmitResponse, log_service_server::LogService,
};
use tonic::{Request, Response, Status, Streaming};

use super::HostServices;

#[tonic::async_trait]
impl LogService for HostServices {
    async fn emit(
        &self,
        request: Request<Streaming<LogServiceEmitRequest>>,
    ) -> Result<Response<LogServiceEmitResponse>, Status> {
        let mut records = request.into_inner();
        loop {
            match records.message().await {
                Ok(Some(record)) => self.entry.log_record(record),
                Ok(None) => return Ok(Response::new(LogServiceEmitResponse {})),
                Err(status) => return Err(status),
            }
        }
    }
}
