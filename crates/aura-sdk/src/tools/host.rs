//! A toolbox served as an MCP server over streamable HTTP, for runs that
//! reach their tools there.

use std::fmt;
use std::future::{Future, IntoFuture};
use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context, Poll};
use std::time::Duration;

use axum::Router;
use axum::body::{Body, Bytes, HttpBody};
use axum::extract::Request;
use axum::middleware::{self, Next};
use axum::response::{IntoResponse, Response};
use http::request::Parts;
use http::{HeaderMap, Method, StatusCode, header};
use http_body::{Frame, SizeHint};
use rmcp::model::{
    CallToolRequestParam, CallToolResult, Content, ListToolsResult, PaginatedRequestParam,
    ServerCapabilities, ServerInfo,
};
use rmcp::service::RequestContext;
use rmcp::transport::streamable_http_server::session::local::LocalSessionManager;
use rmcp::transport::streamable_http_server::{StreamableHttpServerConfig, StreamableHttpService};
use rmcp::{ErrorData, RoleServer, ServerHandler};
use serde_json::Value;
use tokio::net::TcpListener;
use tokio_util::sync::{CancellationToken, WaitForCancellationFutureOwned};
use tokio_util::task::TaskTracker;
use tokio_util::task::task_tracker::TaskTrackerToken;

use super::{FailedCall, ToolContext, Toolbox};
use crate::error::{HeaderValueError, HostTokenError, HostedToolsError};
use crate::mcp::{McpServer, McpServerName, McpServerUrl, McpToolName, ToolNames};

/// The path the host answers MCP on.
const MCP_PATH: &str = "/mcp";

/// How long a stopped host waits for the answers to requests it took
/// before it ends its MCP sessions.
const LONGEST_WAIT_FOR_ANSWERS: Duration = Duration::from_secs(5);

/// A toolbox served as an MCP server, and the bearer token every request to
/// it carries.
pub struct ToolHost<C> {
    toolbox: Arc<Toolbox<C>>,
    url: McpServerUrl,
    token: HostToken,
    stop: CancellationToken,
}

impl<C: ToolContext + Send + Sync + 'static> ToolHost<C> {
    /// Serves the toolbox as an MCP server over streamable HTTP at `/mcp`
    /// on the given listener, until the host is dropped. Dropping it stops
    /// the server taking requests and ends a tool call still running with a
    /// tool error, without waiting for the call to finish. Within 5s it
    /// then ends its open MCP sessions, cutting any request or answer still
    /// open. The given URL is the one AURA reaches that path at,
    /// such as `http://tools.internal:8090/mcp`, which each run's entry for
    /// the server names.
    ///
    /// The server runs on the current tokio runtime, and a host made outside
    /// one panics, as `tokio::spawn` does.
    ///
    /// Every request carries the given token as a bearer token. A program
    /// that serves its host again after a restart with the token it kept
    /// answers the calls of runs started before the restart.
    ///
    /// Behaviour rule B36, one tool definition (`BEHAVIOUR.md`): a request
    /// without the token refused with 401 before its body is read.
    ///
    /// ```no_run
    /// # async fn example(aura: aura_sdk::Aura, toolbox: aura_sdk::Toolbox<()>) -> Result<(), Box<dyn std::error::Error>> {
    /// use aura_sdk::{Conversation, HostToken, StartRun, ToolHost, ToolsVia};
    ///
    /// let token = HostToken::try_from(std::env::var("TOOLS_TOKEN")?)?;
    /// let listener = tokio::net::TcpListener::bind("0.0.0.0:8090").await?;
    /// let url = "http://tools.internal:8090/mcp".parse()?;
    /// let host = ToolHost::serve(toolbox, listener, url, token);
    /// let offer = ToolsVia::HostedServer { tools: host.every_tool(), name: "tickets".parse()? };
    /// let start = offer.offer_to(StartRun::new(Conversation::new("is 42 open?".parse()?)), &())?;
    /// let reply = aura.start_run(start).await?.into_run().reply().await?;
    /// println!("{reply:?}");
    /// # Ok(())
    /// # }
    /// ```
    pub fn serve(
        toolbox: Toolbox<C>,
        listener: TcpListener,
        url: McpServerUrl,
        token: HostToken,
    ) -> Self {
        let toolbox = Arc::new(toolbox);
        let stop = CancellationToken::new();
        let server = ToolboxServer {
            toolbox: Arc::clone(&toolbox),
            host_stopped: stop.child_token(),
        };
        let sessions_ended = CancellationToken::new();
        let mcp = StreamableHttpService::new(
            move || Ok(server.clone()),
            Arc::new(LocalSessionManager::default()),
            StreamableHttpServerConfig {
                cancellation_token: sessions_ended.clone(),
                ..StreamableHttpServerConfig::default()
            },
        );
        let answers_being_sent = TaskTracker::new();
        let token_checked = token.clone();
        let host_shutdown = HostShutdown {
            host_stopped: stop.clone(),
            sessions_ended: sessions_ended.clone(),
            answers_being_sent: answers_being_sent.clone(),
        };
        let router = Router::new()
            .nest_service(MCP_PATH, mcp)
            .layer(middleware::from_fn(move |request, next| {
                answer_while_host_serves(host_shutdown.clone(), request, next)
            }))
            .layer(middleware::from_fn(move |request, next| {
                refuse_without_token(token_checked.clone(), request, next)
            }));
        let serving = axum::serve(listener, router)
            .with_graceful_shutdown(stop.clone().cancelled_owned())
            .into_future();
        tokio::spawn(serving);
        // A stop ends every tool call at once with a tool error. Each one's
        // answer goes out on its request's stream before the sessions end,
        // so the caller reads the error. Ending the sessions cuts every
        // request and answer still open.
        let host_stopped = stop.clone();
        tokio::spawn(async move {
            host_stopped.cancelled().await;
            answers_being_sent.close();
            // An answer a client never reads is given up after the wait.
            let _gave_up_waiting =
                tokio::time::timeout(LONGEST_WAIT_FOR_ANSWERS, answers_being_sent.wait()).await;
            sessions_ended.cancel();
        });
        Self {
            toolbox,
            url,
            token,
            stop,
        }
    }
}

impl<C: ToolContext> ToolHost<C> {
    /// One run's entry for this server, under the given name on the run,
    /// offering every tool the host serves: the entry
    /// [`HostedTools::mcp_server`] gives for [`ToolHost::every_tool`].
    ///
    /// Behaviour rule B36, one tool definition (`BEHAVIOUR.md`).
    pub fn mcp_server(
        &self,
        name: McpServerName,
        run_values: &C,
    ) -> Result<McpServer, HeaderValueError> {
        self.every_tool().mcp_server(name, run_values)
    }
}

impl<C> ToolHost<C> {
    /// Every tool the host serves, to offer a run.
    ///
    /// Behaviour rule B36, one tool definition (`BEHAVIOUR.md`).
    pub fn every_tool(&self) -> HostedTools<'_, C> {
        HostedTools {
            host: self,
            names: OfferedTools::EveryTool,
        }
    }

    /// Only the named tools of the host, to offer a run. A name the host
    /// does not serve refuses the whole set, naming the first such name in
    /// the set's order, so no offer names a tool the host would not call.
    ///
    /// Behaviour rule B36, one tool definition (`BEHAVIOUR.md`).
    pub fn only_tools(&self, names: ToolNames) -> Result<HostedTools<'_, C>, HostedToolsError> {
        if let Some(not_served) = names
            .iter()
            .find(|name| self.toolbox.call_of(name.as_ref()).is_none())
        {
            return Err(HostedToolsError::NotServed(not_served.clone()));
        }
        Ok(HostedTools {
            host: self,
            names: OfferedTools::Only(names),
        })
    }

    pub fn toolbox(&self) -> &Toolbox<C> {
        &self.toolbox
    }

    /// The URL AURA reaches the server at.
    pub fn url(&self) -> &McpServerUrl {
        &self.url
    }
}

impl<C> Drop for ToolHost<C> {
    fn drop(&mut self) {
        self.stop.cancel();
    }
}

impl<C> fmt::Debug for ToolHost<C> {
    /// Behaviour rules B19 and B36, secrets never print and one tool
    /// definition (`BEHAVIOUR.md`).
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ToolHost")
            .field("url", &self.url)
            .field("token", &self.token)
            .field("toolbox", &self.toolbox)
            .finish()
    }
}

/// Tools of one host that a run is offered: every tool the host serves, or
/// some of them, each one a tool it serves.
pub struct HostedTools<'a, C> {
    host: &'a ToolHost<C>,
    names: OfferedTools,
}

/// Which of a host's tools an offer names.
#[derive(Debug, Clone)]
enum OfferedTools {
    EveryTool,
    Only(ToolNames),
}

impl<'a, C> HostedTools<'a, C> {
    /// The host that serves the tools.
    pub fn host(&self) -> &'a ToolHost<C> {
        self.host
    }
}

impl<C: ToolContext> HostedTools<'_, C> {
    /// One run's entry for the host's server, under the given name on the
    /// run: the host's URL, its bearer token in `Authorization`, the run's
    /// values as headers, and the names of the tools offered. AURA sends
    /// the headers back on each of the run's calls. A value header named
    /// `authorization` gives way to the bearer token.
    ///
    /// Behaviour rule B36, one tool definition (`BEHAVIOUR.md`).
    pub fn mcp_server(
        &self,
        name: McpServerName,
        run_values: &C,
    ) -> Result<McpServer, HeaderValueError> {
        let mut headers = run_values.to_headers()?;
        headers.insert(header::AUTHORIZATION, &self.host.token.bearer())?;
        let server = McpServer::new(name, self.host.url.clone()).with_headers(headers);
        let tool_names = match &self.names {
            OfferedTools::EveryTool => {
                let mut every_name = self
                    .host
                    .toolbox
                    .definitions
                    .iter()
                    .map(|tool| McpToolName::from(tool.name().clone()));
                every_name
                    .next()
                    .map(|first| every_name.fold(ToolNames::new(first), ToolNames::with))
            }
            OfferedTools::Only(names) => Some(names.clone()),
        };
        Ok(match tool_names {
            Some(tool_names) => server.tools(tool_names),
            None => server,
        })
    }
}

impl<C> Clone for HostedTools<'_, C> {
    fn clone(&self) -> Self {
        Self {
            host: self.host,
            names: self.names.clone(),
        }
    }
}

impl<C> fmt::Debug for HostedTools<'_, C> {
    /// Behaviour rules B19 and B36, secrets never print and one tool
    /// definition (`BEHAVIOUR.md`).
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("HostedTools")
            .field("host", self.host)
            .field("names", &self.names)
            .finish()
    }
}

/// The secret every request to a host carries as a bearer token: visible
/// ASCII, not empty.
#[derive(Clone, PartialEq, Eq)]
pub struct HostToken(Arc<str>);

impl HostToken {
    /// A new random token: the 32 hex digits of a version 4 UUID.
    ///
    /// Behaviour rule B36, one tool definition (`BEHAVIOUR.md`).
    pub fn random() -> Self {
        Self(uuid::Uuid::new_v4().simple().to_string().into())
    }

    /// The token as text, the one way to write it out, for a program that
    /// keeps it to serve its host with again.
    pub fn secret_text(&self) -> &str {
        &self.0
    }

    /// The value of the `Authorization` header that carries it.
    fn bearer(&self) -> String {
        format!("Bearer {}", self.0)
    }

    /// Whether the headers carry this token, compared in time that does not
    /// depend on where the two first differ.
    fn is_carried_by(&self, headers: &HeaderMap) -> bool {
        let Some(given) = headers
            .get(header::AUTHORIZATION)
            .and_then(|value| value.to_str().ok())
            .and_then(|value| value.strip_prefix("Bearer "))
        else {
            return false;
        };
        let (given, wanted) = (given.as_bytes(), self.0.as_bytes());
        given.len() == wanted.len()
            && given
                .iter()
                .zip(wanted)
                .fold(0, |differs, (left, right)| differs | (left ^ right))
                == 0
    }
}

impl TryFrom<String> for HostToken {
    type Error = HostTokenError;

    /// Behaviour rule B36, one tool definition (`BEHAVIOUR.md`): a token
    /// the program keeps is visible ASCII, with no space, so it reads back
    /// whole after `Bearer `.
    fn try_from(secret: String) -> Result<Self, HostTokenError> {
        if secret.is_empty() {
            return Err(HostTokenError::Empty);
        }
        if !secret.bytes().all(|byte| byte.is_ascii_graphic()) {
            return Err(HostTokenError::NotVisibleAscii);
        }
        Ok(Self(secret.into()))
    }
}

impl TryFrom<&str> for HostToken {
    type Error = HostTokenError;

    fn try_from(secret: &str) -> Result<Self, HostTokenError> {
        Self::try_from(secret.to_owned())
    }
}

impl fmt::Debug for HostToken {
    /// Behaviour rules B19 and B36, secrets never print and one tool
    /// definition (`BEHAVIOUR.md`).
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("<redacted>")
    }
}

/// Answers 401 to a request without the host's token, before MCP reads it.
///
/// Behaviour rule B36, one tool definition (`BEHAVIOUR.md`).
async fn refuse_without_token(token: HostToken, request: Request, next: Next) -> Response {
    if token.is_carried_by(request.headers()) {
        next.run(request).await
    } else {
        StatusCode::UNAUTHORIZED.into_response()
    }
}

/// What a host's requests are answered under: whether the host has
/// stopped, whether its sessions have ended, and the `POST` answers it is
/// still sending.
#[derive(Clone)]
struct HostShutdown {
    host_stopped: CancellationToken,
    sessions_ended: CancellationToken,
    answers_being_sent: TaskTracker,
}

/// Answers a request while the host serves. Once the host has stopped, a
/// new request gets 503 and is not run. A request still open when the
/// host's sessions end gets 503, and an answer still being sent then ends
/// with an error, so the connection closes.
///
/// A `POST`'s answer counts as being sent until its body has been sent or
/// dropped. A `POST` carries one MCP message, and the answer to a request
/// ends once it holds the request's response.
///
/// Behaviour rule B36, one tool definition (`BEHAVIOUR.md`).
async fn answer_while_host_serves(
    host_shutdown: HostShutdown,
    request: Request,
    next: Next,
) -> Response {
    if host_shutdown.host_stopped.is_cancelled() {
        return StatusCode::SERVICE_UNAVAILABLE.into_response();
    }
    let answer_being_sent =
        (request.method() == Method::POST).then(|| host_shutdown.answers_being_sent.token());
    let sessions_ended = host_shutdown.sessions_ended;
    let Some(response) = sessions_ended.run_until_cancelled(next.run(request)).await else {
        return StatusCode::SERVICE_UNAVAILABLE.into_response();
    };
    response.map(|body| {
        Body::new(BodyOfAnswerBeingSent {
            body,
            sessions_ended: Box::pin(sessions_ended.cancelled_owned()),
            _answer_being_sent: answer_being_sent,
        })
    })
}

/// The body of an answer, the end of the host's sessions, and the answer's
/// place among the `POST` answers being sent.
struct BodyOfAnswerBeingSent {
    body: Body,
    sessions_ended: Pin<Box<WaitForCancellationFutureOwned>>,
    _answer_being_sent: Option<TaskTrackerToken>,
}

impl HttpBody for BodyOfAnswerBeingSent {
    type Data = Bytes;
    type Error = axum::Error;

    /// The body's next frame, or an error once the host's sessions have
    /// ended, which closes the connection.
    ///
    /// Behaviour rule B36, one tool definition (`BEHAVIOUR.md`).
    fn poll_frame(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
    ) -> Poll<Option<Result<Frame<Bytes>, axum::Error>>> {
        let this = self.get_mut();
        if this.sessions_ended.as_mut().poll(cx).is_ready() {
            return Poll::Ready(Some(Err(axum::Error::new(
                "the tools' host ended its sessions",
            ))));
        }
        Pin::new(&mut this.body).poll_frame(cx)
    }

    fn is_end_stream(&self) -> bool {
        self.body.is_end_stream()
    }

    fn size_hint(&self) -> SizeHint {
        self.body.size_hint()
    }
}

/// The toolbox as an MCP server answers it.
struct ToolboxServer<C> {
    toolbox: Arc<Toolbox<C>>,
    host_stopped: CancellationToken,
}

impl<C> Clone for ToolboxServer<C> {
    fn clone(&self) -> Self {
        Self {
            toolbox: Arc::clone(&self.toolbox),
            host_stopped: self.host_stopped.clone(),
        }
    }
}

impl<C: ToolContext + Send + Sync + 'static> ServerHandler for ToolboxServer<C> {
    fn get_info(&self) -> ServerInfo {
        ServerInfo {
            capabilities: ServerCapabilities::builder().enable_tools().build(),
            ..ServerInfo::default()
        }
    }

    /// Behaviour rule B36, one tool definition (`BEHAVIOUR.md`).
    async fn list_tools(
        &self,
        _request: Option<PaginatedRequestParam>,
        _context: RequestContext<RoleServer>,
    ) -> Result<ListToolsResult, ErrorData> {
        let tools = self
            .toolbox
            .definitions
            .iter()
            .map(|tool| {
                rmcp::model::Tool::new(
                    tool.name().to_string(),
                    tool.description().to_owned(),
                    Arc::new(tool.parameters().clone()),
                )
            })
            .collect();
        Ok(ListToolsResult {
            tools,
            ..ListToolsResult::default()
        })
    }

    /// Calls the tool with the run's values read from the request's
    /// headers. A call that gives no output is a tool error in the words of
    /// its failure, which AURA hands the model, never a protocol error. A
    /// call still running when the host is dropped is dropped with it and
    /// ends as such a tool error, so the host's shutdown waits on no call.
    ///
    /// Behaviour rule B36, one tool definition (`BEHAVIOUR.md`).
    async fn call_tool(
        &self,
        request: CallToolRequestParam,
        context: RequestContext<RoleServer>,
    ) -> Result<CallToolResult, ErrorData> {
        let tool = request.name.as_ref();
        let outcome = match self.toolbox.call_of(tool) {
            None => Err(FailedCall::NoSuchTool),
            Some(tool_function) => {
                let no_headers = HeaderMap::new();
                let headers = context
                    .extensions
                    .get::<Parts>()
                    .map_or(&no_headers, |parts| &parts.headers);
                match C::from_headers(headers) {
                    Ok(run_values) => {
                        let arguments = Value::Object(request.arguments.unwrap_or_default());
                        match self
                            .host_stopped
                            .run_until_cancelled(tool_function(&run_values, arguments))
                            .await
                        {
                            Some(output) => output.map_err(FailedCall::Failed),
                            None => Err(FailedCall::HostStopped),
                        }
                    }
                    Err(error) => Err(FailedCall::NoRunValues(error)),
                }
            }
        };
        Ok(match outcome {
            Ok(output) => CallToolResult::success(vec![Content::text(output.to_string())]),
            Err(failed) => CallToolResult::error(vec![Content::text(failed.words(tool))]),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::super::ToolsVia;
    use super::super::tests::{echo_toolbox, start};
    use super::*;

    #[tokio::test]
    async fn offered_on_the_host_the_start_names_the_runs_server() {
        let listener = TcpListener::bind("127.0.0.1:0")
            .await
            .expect("a local port");
        let url: McpServerUrl = "http://tools.internal:8090/mcp"
            .parse()
            .expect("the host's URL");
        let host = ToolHost::serve(echo_toolbox(), listener, url, HostToken::random());
        let offer = ToolsVia::HostedServer {
            tools: host.every_tool(),
            name: McpServerName::try_from("tools").expect("a server name"),
        };
        let (request, _, _) = offer
            .offer_to(start(), &())
            .expect("the server is offered")
            .into_request(None);
        assert!(request.client_tools.is_empty());
        let [server] = request.mcp_servers.as_slice() else {
            panic!("one server: {:?}", request.mcp_servers.len());
        };
        assert_eq!(server.name, "tools");
        assert_eq!(server.url, "http://tools.internal:8090/mcp");
        assert_eq!(
            server.headers.get("authorization"),
            Some(&host.token.bearer())
        );
        assert_eq!(server.tools, ["echo"]);
    }

    /// A server whose every request passes through the host's answering
    /// layer, as on a host, with a handler that counts the requests it
    /// runs. Its own serving never stops, so a connection stays open after
    /// the host's stop.
    async fn served_under(
        host_shutdown: &HostShutdown,
        handler_runs: &Arc<std::sync::atomic::AtomicUsize>,
        answer_body: fn() -> Body,
    ) -> String {
        let listener = TcpListener::bind("127.0.0.1:0")
            .await
            .expect("a local port");
        let address = listener.local_addr().expect("the port's address");
        let (host_shutdown, handler_runs) = (host_shutdown.clone(), Arc::clone(handler_runs));
        let router = Router::new()
            .route(
                MCP_PATH,
                axum::routing::any(move || {
                    handler_runs.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                    async move { answer_body() }
                }),
            )
            .layer(middleware::from_fn(move |request, next| {
                answer_while_host_serves(host_shutdown.clone(), request, next)
            }));
        tokio::spawn(axum::serve(listener, router).into_future());
        format!("http://{address}{MCP_PATH}")
    }

    fn host_shutdown() -> HostShutdown {
        HostShutdown {
            host_stopped: CancellationToken::new(),
            sessions_ended: CancellationToken::new(),
            answers_being_sent: TaskTracker::new(),
        }
    }

    /// Axum's graceful shutdown closes an idle connection at the drop and
    /// a busy one after its request, so on a real host a request reaches
    /// the layer after the stop only in a short race. This holds that
    /// window open: the host stops while its server goes on.
    #[tokio::test]
    async fn a_request_on_an_open_connection_after_the_stop_gets_503_and_runs_nothing() {
        let host_shutdown = host_shutdown();
        let handler_runs = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let url = served_under(&host_shutdown, &handler_runs, Body::empty).await;
        let http = reqwest::Client::new();
        let before = http.post(&url).body("{}").send().await.expect("an answer");
        assert_eq!(before.status(), reqwest::StatusCode::OK);
        before.bytes().await.expect("the answer's body");

        host_shutdown.host_stopped.cancel();
        let after = http.post(&url).body("{}").send().await.expect("an answer");
        assert_eq!(after.status(), reqwest::StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(
            handler_runs.load(std::sync::atomic::Ordering::SeqCst),
            1,
            "only the request before the stop ran"
        );
    }

    static ENDLESS_BODY_DROPPED: std::sync::atomic::AtomicBool =
        std::sync::atomic::AtomicBool::new(false);

    /// Sets its flag when the body holding it is dropped.
    struct FlagSetOnDrop;

    impl Drop for FlagSetOnDrop {
        fn drop(&mut self) {
            ENDLESS_BODY_DROPPED.store(true, std::sync::atomic::Ordering::SeqCst);
        }
    }

    /// An answer that never ends, 64 KiB at a time.
    fn endless_body() -> Body {
        let guard = FlagSetOnDrop;
        Body::from_stream(futures::stream::repeat_with(move || {
            let _held_by_the_body = &guard;
            Ok::<_, std::convert::Infallible>(Bytes::from(vec![b'x'; 64 * 1024]))
        }))
    }

    #[tokio::test]
    async fn an_answer_nobody_reads_is_cut_when_the_sessions_end() {
        use tokio::io::AsyncWriteExt;

        let host_shutdown = host_shutdown();
        let handler_runs = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let url = served_under(&host_shutdown, &handler_runs, endless_body).await;
        let address = url
            .trim_start_matches("http://")
            .trim_end_matches(MCP_PATH)
            .to_owned();
        let mut connection = tokio::net::TcpStream::connect(&address)
            .await
            .expect("a connection");
        connection
            .write_all(format!("GET {MCP_PATH} HTTP/1.1\r\nHost: {address}\r\n\r\n").as_bytes())
            .await
            .expect("the request is sent");
        tokio::time::sleep(std::time::Duration::from_millis(500)).await;
        assert!(!ENDLESS_BODY_DROPPED.load(std::sync::atomic::Ordering::SeqCst));

        host_shutdown.sessions_ended.cancel();
        let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(3);
        while !ENDLESS_BODY_DROPPED.load(std::sync::atomic::Ordering::SeqCst)
            && tokio::time::Instant::now() < deadline
        {
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
        assert!(
            ENDLESS_BODY_DROPPED.load(std::sync::atomic::Ordering::SeqCst),
            "the unread answer is dropped"
        );
        drop(connection);
    }
}
