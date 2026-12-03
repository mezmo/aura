use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use aura_plugin::{HostHandle, HttpRequest, HttpResponse, PluginError};
use aura_plugin_proto::v1::{
    self, HttpHandlerServiceHandleRequest, HttpHandlerServiceHandleResponse,
    http_handler_service_handle_request::Part as Sent,
    http_handler_service_handle_response::Part as Received,
};
use futures_util::StreamExt;
use tokio::sync::{mpsc, oneshot};
use tokio::task::JoinHandle;
use tokio::time::Instant;
use tokio_stream::wrappers::ReceiverStream;

use crate::calls::{CallGuard, CallSpec, Export};
use crate::client;
use crate::convert;
use crate::limits::MAX_RESPONSE_BODY_LEN;
use crate::plugin::Loaded;

/// How long a route waits for a process before it answers 503.
const ROUTE_WAIT: Duration = Duration::from_secs(2);

const HANDLE_TIMEOUT: Duration = Duration::from_secs(10);

/// Below the host's 12 s bound on a route's response, so the plugin gives up
/// first.
const RESPONSE_DEADLINE: Duration = Duration::from_millis(11_500);

const RESPONDED_CALL_TIMEOUT: Duration = Duration::from_secs(60 * 60);

/// The most bytes one request body part holds.
const BODY_CHUNK: usize = 256 * 1024;

struct Driver {
    call: CallGuard,
    stream: tonic::Streaming<HttpHandlerServiceHandleResponse>,
    /// Keeps the host's side of the stream open until the call ends.
    _open: mpsc::Sender<HttpHandlerServiceHandleRequest>,
    responded: Arc<AtomicBool>,
}

/// The response's head and its whole body.
type Answer = Result<(v1::ResponseHead, Vec<u8>), String>;

pub(crate) async fn handle(
    loaded: &Arc<Loaded>,
    host: &HostHandle,
    request: HttpRequest,
) -> Result<HttpResponse, PluginError> {
    let entry = &loaded.entry;
    let began = Instant::now();
    let deadline = began + RESPONSE_DEADLINE;
    let channel = match entry.channel(Some(began + ROUTE_WAIT)).await {
        Ok(channel) => channel,
        Err(error) => {
            tracing::debug!(entry = %entry.entry_id, %error, "a grpc plugin's route found no process");
            return Ok(HttpResponse::status(503));
        }
    };
    let response_deadline = deadline.min(Instant::now() + HANDLE_TIMEOUT);
    let target = loaded.target(&request);
    let responded = Arc::new(AtomicBool::new(false));
    let call = entry.begin(
        CallSpec::new(Export::Handle)
            .path(request.path.clone())
            .until(response_deadline)
            .responded(Arc::clone(&responded)),
    );
    let (open, later) = mpsc::channel(1);
    let first = sent(
        &request,
        &target,
        response_deadline.saturating_duration_since(Instant::now()),
    );
    if let Some(error) = first.iter().find_map(|part| call.fits(part).err()) {
        return Err(PluginError::new(error.to_string()));
    }
    let outbound = futures_util::stream::iter(first).chain(ReceiverStream::new(later));
    let outbound = call.streaming_request(outbound);
    let (answer_sent, answer) = oneshot::channel();
    let entry_id = entry.entry_id.clone();
    let task = tokio::spawn(async move {
        let mut handler = client::http_handler(channel);
        let stream = match handler.handle(outbound).await {
            Ok(stream) => stream.into_inner(),
            Err(status) => {
                let _ = answer_sent.send(Err(format!(
                    "the plugin's HttpHandlerService.Handle broke: {}",
                    status.message()
                )));
                return Ok(());
            }
        };
        let driver = Driver {
            call,
            stream,
            _open: open,
            responded,
        };
        drive(driver, answer_sent).await
    });
    let mut task = AbortOnDrop(Some(task));
    let answer = tokio::select! {
        biased;
        answer = answer => answer,
        () = tokio::time::sleep_until(response_deadline) => {
            return Err(PluginError::new("the grpc plugin did not respond in time"));
        }
    };
    let (head, body) = match answer {
        Ok(Ok(answer)) => answer,
        Ok(Err(error)) => {
            responded_call(host, entry_id, task.take());
            return Err(PluginError::new(error));
        }
        Err(_) => {
            return Err(PluginError::new(
                "the grpc plugin's call ended without a response",
            ));
        }
    };
    responded_call(host, entry_id, task.take());
    let status = status(&head)?;
    let headers = head
        .headers
        .into_iter()
        .map(|header| (header.name, header.value))
        .collect();
    Ok(HttpResponse {
        status,
        headers,
        body,
    })
}

fn sent(
    request: &HttpRequest,
    target: &str,
    respond_within: Duration,
) -> Vec<HttpHandlerServiceHandleRequest> {
    let head = v1::RequestHead {
        method: convert::to_method(request.method) as i32,
        path_with_query: target.to_owned(),
        headers: request
            .headers
            .iter()
            .map(|(name, value)| v1::HttpHeader {
                name: name.to_ascii_lowercase(),
                value: value.clone(),
            })
            .collect(),
        respond_within: Some(convert::duration(respond_within)),
        after_head: Some(convert::duration(RESPONDED_CALL_TIMEOUT)),
    };
    let part = |part| HttpHandlerServiceHandleRequest { part: Some(part) };
    std::iter::once(part(Sent::Head(head)))
        .chain(
            request
                .body
                .chunks(BODY_CHUNK)
                .map(|chunk| part(Sent::Body(chunk.to_vec()))),
        )
        .chain(std::iter::once(part(Sent::End(()))))
        .collect()
}

/// Reads the plugin's response head and its body to `end` into `answer`, then
/// the rest of its stream. A call goes on for up to `RESPONDED_CALL_TIMEOUT`
/// after its head. A stream that ends or breaks before `end` fails the
/// response.
async fn drive(mut driver: Driver, answer: oneshot::Sender<Answer>) -> Result<(), String> {
    let export = driver.call.export;
    let broke = |status: tonic::Status| {
        format!(
            "the grpc plugin's {} broke: {}",
            export.as_str(),
            status.message()
        )
    };
    let head = match driver.stream.message().await {
        Ok(Some(HttpHandlerServiceHandleResponse {
            part: Some(Received::Head(head)),
        })) => head,
        first => {
            let error = match first {
                Ok(Some(HttpHandlerServiceHandleResponse { part: None })) => {
                    "the grpc plugin's first part has no case this host knows".to_owned()
                }
                Ok(Some(_)) => "the grpc plugin sent a body before its head".to_owned(),
                Ok(None) => "the grpc plugin ended its stream without a head".to_owned(),
                Err(status) => broke(status),
            };
            let _ = answer.send(Err(error));
            return Ok(());
        }
    };
    let rest = async {
        let mut body = Vec::new();
        let mut answer = Some(answer);
        loop {
            let part = match driver.stream.message().await {
                Ok(Some(HttpHandlerServiceHandleResponse { part })) => part,
                Ok(None) => {
                    if let Some(answer) = answer.take() {
                        let cut = "the grpc plugin ended its stream before it finished the body";
                        let _ = answer.send(Err(cut.to_owned()));
                    }
                    return Ok(());
                }
                Err(status) => {
                    let error = broke(status);
                    if let Some(answer) = answer.take() {
                        let _ = answer.send(Err(error.clone()));
                    }
                    return Err(error);
                }
            };
            if answer.is_none() {
                continue;
            }
            match part {
                Some(Received::Body(chunk)) => {
                    if body.len() + chunk.len() > MAX_RESPONSE_BODY_LEN {
                        let error = format!(
                            "the grpc plugin's response body is past the limit of \
                             {MAX_RESPONSE_BODY_LEN} bytes"
                        );
                        if let Some(answer) = answer.take() {
                            let _ = answer.send(Err(error.clone()));
                        }
                        return Err(error);
                    }
                    body.extend_from_slice(&chunk);
                }
                None => {}
                Some(Received::End(())) => {
                    driver.responded.store(true, Ordering::Release);
                    if let Some(answer) = answer.take() {
                        let _ = answer.send(Ok((head.clone(), std::mem::take(&mut body))));
                    }
                }
                Some(Received::Head(_)) => {
                    let error = "the grpc plugin sent a second head".to_owned();
                    if let Some(answer) = answer.take() {
                        let _ = answer.send(Err(error.clone()));
                    }
                    return Err(error);
                }
            }
        }
    };
    tokio::time::timeout(RESPONDED_CALL_TIMEOUT, rest)
        .await
        .unwrap_or_else(|_| Err("the call ran past its hour after responding".to_owned()))
}

/// Work after the response counts in the first shutdown phase's wait.
fn responded_call(host: &HostHandle, entry: String, call: JoinHandle<Result<(), String>>) {
    host.spawn(Box::pin(async move {
        let error = match call.await {
            Ok(Ok(())) => return,
            Ok(Err(error)) => error,
            Err(error) => format!("the call's task ended: {error}"),
        };
        tracing::warn!(%entry, %error, "a grpc plugin's HttpHandlerService.Handle failed after it responded");
    }));
}

/// Aborts the call when the host drops the request before the response is
/// ready.
struct AbortOnDrop(Option<JoinHandle<Result<(), String>>>);

impl AbortOnDrop {
    fn take(&mut self) -> JoinHandle<Result<(), String>> {
        self.0.take().expect("the call is taken once")
    }
}

impl Drop for AbortOnDrop {
    fn drop(&mut self) {
        if let Some(call) = self.0.take() {
            call.abort();
        }
    }
}

fn status(head: &v1::ResponseHead) -> Result<u16, PluginError> {
    u16::try_from(head.status)
        .ok()
        .filter(|status| (100..=999).contains(status))
        .ok_or_else(|| {
            PluginError::new(format!(
                "the grpc plugin answered with the status {}, which is not 100 to 999",
                head.status
            ))
        })
}

impl Loaded {
    /// The path the client sent, under the entry's prefix.
    pub(crate) fn target(&self, request: &HttpRequest) -> String {
        format!(
            "/plugins/{}/{}/{}",
            self.name,
            self.instance_key.as_deref().unwrap_or_default(),
            request.path
        )
    }
}

#[cfg(test)]
mod tests {
    use aura_plugin::HttpMethod;

    use super::*;

    fn request(body: Vec<u8>) -> HttpRequest {
        HttpRequest {
            method: HttpMethod::Post,
            path: "messages".to_owned(),
            headers: vec![
                ("X-Request-Id".to_owned(), b"r-1".to_vec()),
                ("aura-trace".to_owned(), b"t-1".to_vec()),
            ],
            body,
        }
    }

    const TARGET: &str = "/plugins/acme.bot/k/messages";

    #[test]
    fn a_request_arrives_as_its_head_its_body_in_chunks_and_its_end() {
        let body = vec![7; BODY_CHUNK + 10];

        let parts = sent(&request(body), TARGET, Duration::from_secs(10));

        assert_eq!(parts.len(), 4);
        let Some(Sent::Head(head)) = &parts[0].part else {
            panic!("the head comes first");
        };
        assert_eq!(head.method, v1::Method::Post as i32);
        assert_eq!(head.path_with_query, TARGET);
        assert_eq!(head.headers[0].name, "x-request-id");
        assert_eq!(head.headers[1].value, b"t-1");
        assert_eq!(
            head.respond_within,
            Some(convert::duration(Duration::from_secs(10)))
        );
        assert_eq!(
            head.after_head,
            Some(convert::duration(RESPONDED_CALL_TIMEOUT))
        );
        assert!(matches!(&parts[1].part, Some(Sent::Body(chunk)) if chunk.len() == BODY_CHUNK));
        assert!(matches!(&parts[2].part, Some(Sent::Body(chunk)) if chunk.len() == 10));
        assert_eq!(parts[3].part, Some(Sent::End(())));

        let empty = sent(&request(Vec::new()), TARGET, Duration::from_secs(10));
        assert_eq!(empty.len(), 2);
    }

    #[test]
    fn a_status_outside_the_contract_fails_the_response() {
        let head = v1::ResponseHead {
            status: 70_000,
            headers: Vec::new(),
        };

        assert!(status(&head).is_err());
    }
}
