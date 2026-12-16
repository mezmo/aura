//! The test server: the contract's seven calls, each answering what the case
//! scripts for it, in order, and recording every call it is sent.

use std::collections::{BTreeMap, VecDeque};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use aura_runtime_proto::aura::runtime::v1 as pb;
use connectrpc::{
    ConnectError, ErrorCode, ErrorDetail, RequestContext, Response, ServiceRequest, ServiceResult,
    ServiceStream,
};
use serde::Serialize;
use serde::de::DeserializeOwned;
use serde_json::Value;

use crate::case::frames_file;

/// One call the server was sent.
#[derive(Debug, Clone)]
pub struct RecordedCall {
    pub call: &'static str,
    pub request: Value,
    pub headers: http::HeaderMap,
    pub http_version: http::Version,
    /// Since the case started, on the case's clock.
    pub at: Duration,
}

/// An answer to a call with one answer.
enum Unary<M> {
    Response(M),
    Refusal(Refusal),
    /// The call is recorded and the connection it came on is dropped with
    /// no answer, as when a connection fails after the request was sent.
    DroppedConnection,
    /// The call is recorded and never answered, as a server that took the
    /// call and went quiet.
    Held,
}

/// An answer to a streaming call.
enum Streamed<M> {
    /// A stream that answers with its headers, sends its steps, then ends
    /// as `end` says.
    Opened {
        headers: Vec<(String, String)>,
        steps: Vec<Step<M>>,
        end: StreamEnd,
    },
    /// A refusal before the stream sends anything.
    RefusedAtOpen(Refusal),
    /// No answer at all: no response headers, no message, no end.
    HeldAtOpen,
}

enum Step<M> {
    Send(M),
    Wait(Duration),
}

enum StreamEnd {
    Ok,
    Hold,
    Refusal(Refusal),
}

#[derive(Clone)]
struct Refusal {
    code: ErrorCode,
    detail_type: Option<String>,
    message: String,
}

impl Refusal {
    fn parse(value: &Value) -> Self {
        let code = value["code"]
            .as_str()
            .unwrap_or_else(|| panic!("a refusal needs a code: {value}"));
        Self {
            code: code
                .parse()
                .unwrap_or_else(|_| panic!("not a Connect code: {code}")),
            detail_type: value.get("type").and_then(Value::as_str).map(str::to_owned),
            message: value
                .get("message")
                .and_then(Value::as_str)
                .unwrap_or("refused by the conformance case")
                .to_owned(),
        }
    }

    fn to_error(&self) -> ConnectError {
        let error = ConnectError::new(self.code, self.message.clone());
        match &self.detail_type {
            Some(detail_type) => error.with_detail(ErrorDetail::from_message(
                "aura.runtime.v1.ErrorDetail",
                &pb::ErrorDetail {
                    r#type: detail_type.clone(),
                    ..Default::default()
                },
            )),
            None => error,
        }
    }
}

/// Reads a message the case scripts. The generated types drop a field they
/// do not know, so a message that does not write back the same holds one.
fn message<M: DeserializeOwned + Serialize>(value: &Value) -> M {
    let read: M = serde_json::from_value(value.clone())
        .unwrap_or_else(|error| panic!("not a {}: {error}: {value}", std::any::type_name::<M>()));
    let written = serde_json::to_value(&read).expect("a message writes as JSON");
    assert_eq!(
        value, &written,
        "a scripted message does not read back the same"
    );
    read
}

fn unary<M: DeserializeOwned + Serialize>(answer: &Value) -> Unary<M> {
    if let Some(response) = answer.get("response") {
        Unary::Response(message(response))
    } else if let Some(file) = answer.get("response_from").and_then(Value::as_str) {
        let frames = frames_file(file);
        Unary::Response(message(&frames[0]))
    } else if let Some(refusal) = answer.get("error") {
        Unary::Refusal(Refusal::parse(refusal))
    } else if answer.get("drop_connection") == Some(&Value::Bool(true)) {
        Unary::DroppedConnection
    } else if answer.get("hold") == Some(&Value::Bool(true)) {
        Unary::Held
    } else {
        panic!("not an answer to a call with one answer: {answer}")
    }
}

fn index(value: &Value, key: &str) -> Option<usize> {
    value
        .get(key)
        .and_then(Value::as_u64)
        .map(|number| usize::try_from(number).expect("a frame index fits a usize"))
}

fn streamed<M: DeserializeOwned + Serialize>(answer: &Value) -> Streamed<M> {
    if let Some(refusal) = answer.get("refuse") {
        return Streamed::RefusedAtOpen(Refusal::parse(refusal));
    }
    if let Some(open) = answer.get("open") {
        assert!(
            open == "hold" && answer.as_object().is_some_and(|answer| answer.len() == 1),
            "an answer that holds its open is {{\"open\": \"hold\"}} alone: {answer}"
        );
        return Streamed::HeldAtOpen;
    }
    let mut steps = Vec::new();
    for item in answer["frames"]
        .as_array()
        .unwrap_or_else(|| panic!("a streamed answer needs frames: {answer}"))
    {
        if let Some(file) = item.get("from").and_then(Value::as_str) {
            let frames = frames_file(file);
            let first = index(item, "first").unwrap_or(0);
            let last = index(item, "last").unwrap_or(frames.len() - 1);
            steps.extend(
                frames[first..=last]
                    .iter()
                    .map(|frame| Step::Send(message(frame))),
            );
        } else if let Some(millis) = item.get("wait_ms").and_then(Value::as_u64) {
            steps.push(Step::Wait(Duration::from_millis(millis)));
        } else {
            steps.push(Step::Send(message(item)));
        }
    }
    let end = match answer.get("end") {
        None => StreamEnd::Ok,
        Some(Value::String(word)) if word == "ok" => StreamEnd::Ok,
        Some(Value::String(word)) if word == "hold" => StreamEnd::Hold,
        Some(end) => StreamEnd::Refusal(Refusal::parse(&end["error"])),
    };
    let headers = answer
        .get("headers")
        .and_then(Value::as_object)
        .into_iter()
        .flatten()
        .map(|(name, value)| {
            let value = value
                .as_str()
                .unwrap_or_else(|| panic!("a response header's value is text: {answer}"));
            (name.clone(), value.to_owned())
        })
        .collect();
    Streamed::Opened {
        headers,
        steps,
        end,
    }
}

fn answers<T>(
    server: &BTreeMap<String, Vec<Value>>,
    call: &str,
    parse: impl Fn(&Value) -> T,
) -> Mutex<VecDeque<T>> {
    Mutex::new(server.get(call).into_iter().flatten().map(parse).collect())
}

struct Stub {
    start_run: Mutex<VecDeque<Unary<pb::StartRunResponse>>>,
    cancel_run: Mutex<VecDeque<Unary<pb::CancelRunResponse>>>,
    list_runs: Mutex<VecDeque<Unary<pb::ListRunsResponse>>>,
    answer_approval: Mutex<VecDeque<Unary<pb::AnswerApprovalResponse>>>,
    follow_run: Mutex<VecDeque<Streamed<pb::FollowRunResponse>>>,
    follow_session: Mutex<VecDeque<Streamed<pb::FollowSessionResponse>>>,
    watch_sessions: Mutex<VecDeque<Streamed<pb::WatchSessionsResponse>>>,
    watch_runs: Mutex<VecDeque<Streamed<pb::WatchRunsResponse>>>,
    watch_runtime: Mutex<VecDeque<Streamed<pb::WatchRuntimeResponse>>>,
    calls: Arc<Mutex<Vec<RecordedCall>>>,
    started: tokio::time::Instant,
}

const CALLS: [&str; 9] = [
    "StartRun",
    "FollowRun",
    "FollowSession",
    "CancelRun",
    "WatchSessions",
    "WatchRuns",
    "WatchRuntime",
    "ListRuns",
    "AnswerApproval",
];

fn not_scripted(call: &str) -> ConnectError {
    ConnectError::internal(format!("the case scripts no more answers to {call}"))
}

impl Stub {
    fn new(server: &BTreeMap<String, Vec<Value>>, started: tokio::time::Instant) -> Self {
        for call in server.keys() {
            assert!(
                CALLS.contains(&call.as_str()),
                "the server has no call {call}"
            );
        }
        Self {
            start_run: answers(server, "StartRun", unary),
            cancel_run: answers(server, "CancelRun", unary),
            list_runs: answers(server, "ListRuns", unary),
            answer_approval: answers(server, "AnswerApproval", unary),
            follow_run: answers(server, "FollowRun", streamed),
            follow_session: answers(server, "FollowSession", streamed),
            watch_sessions: answers(server, "WatchSessions", streamed),
            watch_runs: answers(server, "WatchRuns", streamed),
            watch_runtime: answers(server, "WatchRuntime", streamed),
            calls: Arc::new(Mutex::new(Vec::new())),
            started,
        }
    }

    fn record<M: Serialize>(&self, call: &'static str, ctx: &RequestContext, request: &M) {
        let recorded = RecordedCall {
            call,
            request: serde_json::to_value(request).expect("a request writes as JSON"),
            headers: ctx.headers().clone(),
            http_version: *ctx
                .extensions()
                .get::<http::Version>()
                .expect("the router notes each request's HTTP version"),
            at: self.started.elapsed(),
        };
        self.calls.lock().expect("calls lock").push(recorded);
    }

    async fn answer_once<M: Send + 'static>(
        queue: &Mutex<VecDeque<Unary<M>>>,
        call: &str,
    ) -> ServiceResult<M> {
        let answer = queue.lock().expect("answers lock").pop_front();
        match answer {
            Some(Unary::Response(response)) => Ok(Response::new(response)),
            Some(Unary::Refusal(refusal)) => Err(refusal.to_error()),
            // Unwinding out of the handler ends the task serving the
            // connection, which drops the connection unanswered. It skips
            // the panic hook, so nothing is printed.
            Some(Unary::DroppedConnection) => {
                std::panic::resume_unwind(Box::new("the case drops this call's connection"))
            }
            Some(Unary::Held) => std::future::pending().await,
            None => Err(not_scripted(call)),
        }
    }

    async fn answer_stream<M: Send + 'static>(
        queue: &Mutex<VecDeque<Streamed<M>>>,
        call: &str,
    ) -> ServiceResult<ServiceStream<M>> {
        let answer = queue.lock().expect("answers lock").pop_front();
        let (headers, steps, end) = match answer {
            Some(Streamed::Opened {
                headers,
                steps,
                end,
            }) => (headers, steps, end),
            Some(Streamed::RefusedAtOpen(refusal)) => return Err(refusal.to_error()),
            Some(Streamed::HeldAtOpen) => return std::future::pending().await,
            None => return Err(not_scripted(call)),
        };
        let steps: VecDeque<Step<M>> = steps.into();
        let stream = futures::stream::unfold((steps, Some(end)), |(mut steps, end)| async move {
            loop {
                match steps.pop_front() {
                    Some(Step::Send(message)) => return Some((Ok(message), (steps, end))),
                    Some(Step::Wait(wait)) => tokio::time::sleep(wait).await,
                    None => match end {
                        Some(StreamEnd::Ok) | None => return None,
                        Some(StreamEnd::Hold) => std::future::pending::<()>().await,
                        Some(StreamEnd::Refusal(refusal)) => {
                            return Some((Err(refusal.to_error()), (steps, None)));
                        }
                    },
                }
            }
        });
        Ok(headers
            .into_iter()
            .fold(Response::stream(stream), |response, (name, value)| {
                response.with_header(name, value)
            }))
    }
}

#[allow(
    refining_impl_trait,
    reason = "the generated trait's opaque return types, named"
)]
impl pb::RuntimeService for Stub {
    async fn start_run(
        &self,
        ctx: RequestContext,
        request: ServiceRequest<'_, pb::StartRunRequest>,
    ) -> ServiceResult<pb::StartRunResponse> {
        self.record("StartRun", &ctx, &request.to_owned_message());
        Stub::answer_once(&self.start_run, "StartRun").await
    }

    async fn follow_run(
        &self,
        ctx: RequestContext,
        request: ServiceRequest<'_, pb::FollowRunRequest>,
    ) -> ServiceResult<ServiceStream<pb::FollowRunResponse>> {
        self.record("FollowRun", &ctx, &request.to_owned_message());
        Stub::answer_stream(&self.follow_run, "FollowRun").await
    }

    async fn follow_session(
        &self,
        ctx: RequestContext,
        request: ServiceRequest<'_, pb::FollowSessionRequest>,
    ) -> ServiceResult<ServiceStream<pb::FollowSessionResponse>> {
        self.record("FollowSession", &ctx, &request.to_owned_message());
        Stub::answer_stream(&self.follow_session, "FollowSession").await
    }

    async fn cancel_run(
        &self,
        ctx: RequestContext,
        request: ServiceRequest<'_, pb::CancelRunRequest>,
    ) -> ServiceResult<pb::CancelRunResponse> {
        self.record("CancelRun", &ctx, &request.to_owned_message());
        Stub::answer_once(&self.cancel_run, "CancelRun").await
    }

    async fn watch_sessions(
        &self,
        ctx: RequestContext,
        request: ServiceRequest<'_, pb::WatchSessionsRequest>,
    ) -> ServiceResult<ServiceStream<pb::WatchSessionsResponse>> {
        self.record("WatchSessions", &ctx, &request.to_owned_message());
        Stub::answer_stream(&self.watch_sessions, "WatchSessions").await
    }

    async fn watch_runs(
        &self,
        ctx: RequestContext,
        request: ServiceRequest<'_, pb::WatchRunsRequest>,
    ) -> ServiceResult<ServiceStream<pb::WatchRunsResponse>> {
        self.record("WatchRuns", &ctx, &request.to_owned_message());
        Stub::answer_stream(&self.watch_runs, "WatchRuns").await
    }

    async fn watch_runtime(
        &self,
        ctx: RequestContext,
        request: ServiceRequest<'_, pb::WatchRuntimeRequest>,
    ) -> ServiceResult<ServiceStream<pb::WatchRuntimeResponse>> {
        self.record("WatchRuntime", &ctx, &request.to_owned_message());
        Stub::answer_stream(&self.watch_runtime, "WatchRuntime").await
    }

    async fn list_runs(
        &self,
        ctx: RequestContext,
        request: ServiceRequest<'_, pb::ListRunsRequest>,
    ) -> ServiceResult<pb::ListRunsResponse> {
        self.record("ListRuns", &ctx, &request.to_owned_message());
        Stub::answer_once(&self.list_runs, "ListRuns").await
    }

    async fn answer_approval(
        &self,
        ctx: RequestContext,
        request: ServiceRequest<'_, pb::AnswerApprovalRequest>,
    ) -> ServiceResult<pb::AnswerApprovalResponse> {
        self.record("AnswerApproval", &ctx, &request.to_owned_message());
        Stub::answer_once(&self.answer_approval, "AnswerApproval").await
    }
}

/// Puts the request's HTTP version where the handlers can read it, since
/// a handler sees only the request's headers and extensions.
async fn note_http_version(mut request: axum::extract::Request) -> axum::extract::Request {
    let version = request.version();
    request.extensions_mut().insert(version);
    request
}

/// The test server's port, and how many more of the connections it takes
/// are closed unread.
struct ClosingFirstConnections {
    listener: tokio::net::TcpListener,
    still_to_close: u64,
}

impl axum::serve::Listener for ClosingFirstConnections {
    type Io = tokio::net::TcpStream;
    type Addr = std::net::SocketAddr;

    /// Closes each connection taken while some are still to close, before
    /// reading anything on it, so a call made on one never reaches the
    /// server.
    async fn accept(&mut self) -> (Self::Io, Self::Addr) {
        loop {
            let connection = axum::serve::Listener::accept(&mut self.listener).await;
            if self.still_to_close == 0 {
                return connection;
            }
            self.still_to_close -= 1;
            drop(connection);
        }
    }

    fn local_addr(&self) -> std::io::Result<Self::Addr> {
        self.listener.local_addr()
    }
}

/// The test server's connections, each taken through a TLS handshake.
struct TlsConnections {
    connections: ClosingFirstConnections,
    acceptor: tokio_rustls::TlsAcceptor,
}

impl axum::serve::Listener for TlsConnections {
    type Io = tokio_rustls::server::TlsStream<tokio::net::TcpStream>;
    type Addr = std::net::SocketAddr;

    /// Drops a connection whose handshake fails, as one from a client that
    /// does not trust the server's certificate, and takes the next.
    async fn accept(&mut self) -> (Self::Io, Self::Addr) {
        loop {
            let (connection, address) = self.connections.accept().await;
            if let Ok(connection) = self.acceptor.accept(connection).await {
                return (connection, address);
            }
        }
    }

    fn local_addr(&self) -> std::io::Result<Self::Addr> {
        self.connections.local_addr()
    }
}

/// The test server, serving on a local port until it is dropped.
pub struct TestServer {
    pub url: String,
    calls: Arc<Mutex<Vec<RecordedCall>>>,
    task: tokio::task::JoinHandle<()>,
}

impl TestServer {
    /// Reads every answer the case scripts before it serves, so a case that
    /// scripts a message the contract does not have fails here.
    ///
    /// With a TLS config it serves https, and http without one.
    pub async fn start(
        server: &BTreeMap<String, Vec<Value>>,
        unanswered_connections: u64,
        tls_config: Option<Arc<tokio_rustls::rustls::ServerConfig>>,
        started: tokio::time::Instant,
    ) -> Self {
        let stub = Arc::new(Stub::new(server, started));
        let calls = Arc::clone(&stub.calls);
        let connect = connectrpc::Router::new().add_service(stub);
        let app = axum::Router::new()
            .fallback_service(connect.into_axum_service())
            .layer(axum::middleware::map_request(note_http_version));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("a local port");
        let address = listener.local_addr().expect("the port's address");
        let listener = ClosingFirstConnections {
            listener,
            still_to_close: unanswered_connections,
        };
        let (scheme, task) = match tls_config {
            None => (
                "http",
                tokio::spawn(async move {
                    axum::serve(listener, app)
                        .await
                        .expect("the test server serves");
                }),
            ),
            Some(tls_config) => {
                let listener = TlsConnections {
                    connections: listener,
                    acceptor: tokio_rustls::TlsAcceptor::from(tls_config),
                };
                (
                    "https",
                    tokio::spawn(async move {
                        axum::serve(listener, app)
                            .await
                            .expect("the test server serves");
                    }),
                )
            }
        };
        Self {
            url: format!("{scheme}://{address}"),
            calls,
            task,
        }
    }

    pub fn calls(&self) -> Vec<RecordedCall> {
        self.calls.lock().expect("calls lock").clone()
    }
}

impl Drop for TestServer {
    fn drop(&mut self) {
        self.task.abort();
    }
}
