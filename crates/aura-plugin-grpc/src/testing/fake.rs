//! A plugin process served in-process, on a thread and runtime of its own,
//! whose calls the test scripts.

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use aura_plugin_proto::limits::MAX_MESSAGE_LEN;
use aura_plugin_proto::testing::v1::{self as testing, overrides_service_server};
use aura_plugin_proto::v1::{
    self, answerer_service_server, background_service_server, http_handler_service_server,
    plugin_service_server, tools_service_server,
};
use aura_plugin_proto::{CALL_ID, HOST_SOCKET_ENV, PLUGIN_SOCKET_ENV};
use futures_util::future::BoxFuture;
use tokio::sync::watch;
use tokio_stream::wrappers::UnixListenerStream;
use tokio_util::sync::CancellationToken;
use tonic::transport::{Channel, Endpoint};
use tonic::{Request, Response, Status, Streaming};

use crate::host::Streamed;
use crate::process::{Launch, Launcher, Process};

pub(crate) type Reply<T> = BoxFuture<'static, Result<T, Status>>;

type Unary<Req, Resp> = Arc<dyn Fn(Ctx, Req) -> Reply<Resp> + Send + Sync>;

type Handle = Arc<
    dyn Fn(
            Ctx,
            Streaming<v1::HttpHandlerServiceHandleRequest>,
        ) -> Streamed<v1::HttpHandlerServiceHandleResponse>
        + Send
        + Sync,
>;

type Background = Arc<
    dyn Fn(
            Ctx,
            Streaming<v1::BackgroundServiceRunRequest>,
        ) -> Reply<v1::BackgroundServiceRunResponse>
        + Send
        + Sync,
>;

#[derive(Clone)]
pub(crate) struct Ctx {
    pub(crate) call_id: Option<String>,
    pub(crate) host: Channel,
    pub(crate) metadata: tonic::metadata::MetadataMap,
}

impl Ctx {
    pub(crate) fn request<T>(&self, message: T) -> Request<T> {
        let mut request = Request::new(message);
        if let Some(id) = &self.call_id {
            request.metadata_mut().insert(CALL_ID, id.parse().unwrap());
        }
        request
    }
}

#[derive(Default)]
struct Handlers {
    name: Option<Unary<v1::PluginServiceNameRequest, v1::PluginServiceNameResponse>>,
    configure: Option<Unary<v1::PluginServiceConfigureRequest, v1::PluginServiceConfigureResponse>>,
    start: Option<Unary<v1::PluginServiceStartRequest, v1::PluginServiceStartResponse>>,
    routes:
        Option<Unary<v1::HttpHandlerServiceRoutesRequest, v1::HttpHandlerServiceRoutesResponse>>,
    catalog: Option<Unary<v1::ToolsServiceCatalogRequest, v1::ToolsServiceCatalogResponse>>,
    handle: Option<Handle>,
    prepare: Option<Unary<v1::AnswererServicePrepareRequest, v1::AnswererServicePrepareResponse>>,
    deliver: Option<Unary<v1::AnswererServiceDeliverRequest, v1::AnswererServiceDeliverResponse>>,
    dropped: Option<Unary<v1::AnswererServiceDroppedRequest, v1::AnswererServiceDroppedResponse>>,
    background: Option<Background>,
    begin_run: Option<Unary<v1::ToolsServiceBeginRunRequest, v1::ToolsServiceBeginRunResponse>>,
    call_tool: Option<Unary<v1::ToolsServiceCallToolRequest, v1::ToolsServiceCallToolResponse>>,
    apply: Option<
        Unary<testing::OverridesServiceApplyRequest, testing::OverridesServiceApplyResponse>,
    >,
}

#[derive(Clone)]
pub(crate) struct Launched {
    pub(crate) env: HashMap<String, String>,
}

pub(crate) struct Fake {
    name: String,
    serves: Vec<&'static str>,
    inbox: Mutex<Option<v1::InboxLimits>>,
    handlers: Mutex<Handlers>,
    calls: Mutex<Vec<&'static str>>,
    names: Mutex<Vec<v1::PluginServiceNameRequest>>,
    configures: Mutex<Vec<v1::PluginServiceConfigureRequest>>,
    applies: Mutex<Vec<testing::OverridesServiceApplyRequest>>,
    launches: Mutex<Vec<Launched>>,
    signals: Mutex<Vec<&'static str>>,
    ignore_term: AtomicBool,
    compressing: Arc<AtomicBool>,
    current: Mutex<Option<CancellationToken>>,
    severing: Mutex<Option<CancellationToken>>,
    host: Mutex<Option<Channel>>,
}

macro_rules! handler {
    ($($method:ident => $field:ident: $req:ty => $resp:ty),* $(,)?) => {
        impl Fake {
            $(
                pub(crate) fn $method<F, Fut>(&self, handler: F)
                where
                    F: Fn(Ctx, $req) -> Fut + Send + Sync + 'static,
                    Fut: Future<Output = Result<$resp, Status>> + Send + 'static,
                {
                    let handler: Unary<$req, $resp> =
                        Arc::new(move |ctx, request| Box::pin(handler(ctx, request)));
                    self.handlers.lock().unwrap().$field = Some(handler);
                }
            )*
        }
    };
}

handler! {
    on_name => name: v1::PluginServiceNameRequest => v1::PluginServiceNameResponse,
    on_configure => configure: v1::PluginServiceConfigureRequest => v1::PluginServiceConfigureResponse,
    on_start => start: v1::PluginServiceStartRequest => v1::PluginServiceStartResponse,
    on_routes => routes: v1::HttpHandlerServiceRoutesRequest => v1::HttpHandlerServiceRoutesResponse,
    on_catalog => catalog: v1::ToolsServiceCatalogRequest => v1::ToolsServiceCatalogResponse,
    on_prepare => prepare: v1::AnswererServicePrepareRequest => v1::AnswererServicePrepareResponse,
    on_deliver => deliver: v1::AnswererServiceDeliverRequest => v1::AnswererServiceDeliverResponse,
    on_dropped => dropped: v1::AnswererServiceDroppedRequest => v1::AnswererServiceDroppedResponse,
    on_begin_run => begin_run: v1::ToolsServiceBeginRunRequest => v1::ToolsServiceBeginRunResponse,
    on_call_tool => call_tool: v1::ToolsServiceCallToolRequest => v1::ToolsServiceCallToolResponse,
}

#[cfg(feature = "test-support")]
handler! {
    on_apply => apply: testing::OverridesServiceApplyRequest => testing::OverridesServiceApplyResponse,
}

impl Fake {
    pub(crate) fn new(name: &str, serves: &[&'static str]) -> Arc<Self> {
        Arc::new(Self {
            name: name.to_owned(),
            serves: serves.to_vec(),
            inbox: Mutex::new(None),
            handlers: Mutex::default(),
            calls: Mutex::default(),
            names: Mutex::default(),
            configures: Mutex::default(),
            applies: Mutex::default(),
            launches: Mutex::default(),
            signals: Mutex::default(),
            ignore_term: AtomicBool::new(false),
            compressing: Arc::default(),
            current: Mutex::new(None),
            severing: Mutex::new(None),
            host: Mutex::new(None),
        })
    }

    pub(crate) fn launcher(self: &Arc<Self>) -> Arc<dyn Launcher> {
        Arc::new(FakeLauncher(Arc::clone(self)))
    }

    pub(crate) fn named(&self) -> v1::PluginServiceNameResponse {
        let mut named = crate::handshake::tests::named(&self.serves);
        named.name.clone_from(&self.name);
        named
    }

    pub(crate) fn with_inbox(&self, limits: v1::InboxLimits) {
        *self.inbox.lock().unwrap() = Some(limits);
    }

    pub(crate) fn on_handle<F>(&self, handler: F)
    where
        F: Fn(
                Ctx,
                Streaming<v1::HttpHandlerServiceHandleRequest>,
            ) -> Streamed<v1::HttpHandlerServiceHandleResponse>
            + Send
            + Sync
            + 'static,
    {
        self.handlers.lock().unwrap().handle = Some(Arc::new(handler));
    }

    pub(crate) fn on_background<F, Fut>(&self, handler: F)
    where
        F: Fn(Ctx, Streaming<v1::BackgroundServiceRunRequest>) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = Result<v1::BackgroundServiceRunResponse, Status>> + Send + 'static,
    {
        self.handlers.lock().unwrap().background = Some(Arc::new(move |ctx, signals| {
            Box::pin(handler(ctx, signals))
        }));
    }

    pub(crate) fn compress_answers(&self) {
        self.compressing.store(true, Ordering::Relaxed);
    }

    pub(crate) fn ignore_sigterm(&self) {
        self.ignore_term.store(true, Ordering::Relaxed);
    }

    pub(crate) fn crash(&self) {
        if let Some(stop) = self.current.lock().unwrap().take() {
            stop.cancel();
        }
    }

    /// Closes the current process's connections and `plugin.sock` while the
    /// process runs on until a signal stops it.
    pub(crate) fn sever(&self) {
        if let Some(sever) = self.severing.lock().unwrap().take() {
            sever.cancel();
        }
    }

    pub(crate) fn host(&self) -> Channel {
        let wait = std::time::Instant::now() + Duration::from_secs(10);
        loop {
            if let Some(host) = self.host.lock().unwrap().clone() {
                return host;
            }
            assert!(std::time::Instant::now() < wait, "the fake never started");
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    pub(crate) fn calls(&self) -> Vec<&'static str> {
        self.calls.lock().unwrap().clone()
    }

    pub(crate) fn names(&self) -> Vec<v1::PluginServiceNameRequest> {
        self.names.lock().unwrap().clone()
    }

    pub(crate) fn configures(&self) -> Vec<v1::PluginServiceConfigureRequest> {
        self.configures.lock().unwrap().clone()
    }

    #[cfg(feature = "test-support")]
    pub(crate) fn applies(&self) -> Vec<testing::OverridesServiceApplyRequest> {
        self.applies.lock().unwrap().clone()
    }

    pub(crate) fn launches(&self) -> Vec<Launched> {
        self.launches.lock().unwrap().clone()
    }

    pub(crate) fn signals(&self) -> Vec<&'static str> {
        self.signals.lock().unwrap().clone()
    }

    pub(crate) async fn served(&self, rpc: &str, count: usize) {
        let served = async {
            while self.calls().iter().filter(|call| **call == rpc).count() < count {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        };
        tokio::time::timeout(Duration::from_secs(10), served)
            .await
            .unwrap_or_else(|_| panic!("{rpc} was served {count} times: {:?}", self.calls()));
    }

    fn record(&self, rpc: &'static str) {
        self.calls.lock().unwrap().push(rpc);
    }
}

struct FakeLauncher(Arc<Fake>);

impl Launcher for FakeLauncher {
    fn launch(&self, launch: &Launch) -> std::io::Result<Box<dyn Process>> {
        let env: HashMap<String, String> = launch
            .env
            .iter()
            .map(|(name, value)| {
                (
                    name.to_string_lossy().into_owned(),
                    value.to_string_lossy().into_owned(),
                )
            })
            .collect();
        let plugin_socket = env[PLUGIN_SOCKET_ENV].clone();
        let host_socket = env[HOST_SOCKET_ENV].clone();
        let fake = Arc::clone(&self.0);
        fake.launches.lock().unwrap().push(Launched { env });
        let stop = CancellationToken::new();
        *fake.current.lock().unwrap() = Some(stop.clone());
        let sever = CancellationToken::new();
        *fake.severing.lock().unwrap() = Some(sever.clone());
        let (exited, exit) = watch::channel(false);
        let serving = stop.clone();
        let served = Arc::clone(&fake);
        std::thread::spawn(move || {
            let runtime = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap();
            runtime.block_on(serve(served, plugin_socket, host_socket, serving, sever));
            drop(runtime);
            exited.send_replace(true);
        });
        Ok(Box::new(FakeProcess { fake, stop, exit }))
    }
}

async fn serve(
    fake: Arc<Fake>,
    plugin_socket: String,
    host_socket: String,
    stop: CancellationToken,
    sever: CancellationToken,
) {
    let listener = tokio::net::UnixListener::bind(&plugin_socket).unwrap();
    let connector = tower::service_fn(move |_: ::http::Uri| {
        let path = host_socket.clone();
        async move {
            let stream = tokio::net::UnixStream::connect(path).await?;
            Ok::<_, std::io::Error>(hyper_util::rt::TokioIo::new(stream))
        }
    });
    let host = Endpoint::from_static("http://host").connect_with_connector_lazy(connector);
    *fake.host.lock().unwrap() = Some(host.clone());
    let compressing = Arc::clone(&fake.compressing);
    let services = Services { fake, host };
    let compressed = tower::util::MapResponseLayer::new(
        move |mut response: ::http::Response<tonic::body::Body>| {
            if compressing.load(Ordering::Relaxed) {
                response
                    .headers_mut()
                    .insert("grpc-encoding", ::http::HeaderValue::from_static("gzip"));
            }
            response
        },
    );
    let router = tonic::transport::Server::builder()
        .layer(compressed)
        .add_service(
            plugin_service_server::PluginServiceServer::new(services.clone())
                .max_decoding_message_size(MAX_MESSAGE_LEN)
                .max_encoding_message_size(MAX_MESSAGE_LEN),
        )
        .add_service(http_handler_service_server::HttpHandlerServiceServer::new(
            services.clone(),
        ))
        .add_service(answerer_service_server::AnswererServiceServer::new(
            services.clone(),
        ))
        .add_service(background_service_server::BackgroundServiceServer::new(
            services.clone(),
        ))
        .add_service(overrides_service_server::OverridesServiceServer::new(
            services.clone(),
        ))
        .add_service(tools_service_server::ToolsServiceServer::new(services));
    let severed = sever.clone().cancelled_owned();
    tokio::select! {
        _ = router.serve_with_incoming_shutdown(UnixListenerStream::new(listener), severed) => {}
        () = stop.cancelled() => return,
    }
    if sever.is_cancelled() {
        stop.cancelled().await;
    }
}

struct FakeProcess {
    fake: Arc<Fake>,
    stop: CancellationToken,
    exit: watch::Receiver<bool>,
}

#[async_trait]
impl Process for FakeProcess {
    async fn wait(&mut self) -> String {
        let _ = self.exit.wait_for(|exited| *exited).await;
        "exit status: 0".to_owned()
    }

    fn terminate(&mut self) {
        self.fake.signals.lock().unwrap().push("SIGTERM");
        if !self.fake.ignore_term.load(Ordering::Relaxed) {
            self.stop.cancel();
        }
    }

    fn kill(&mut self) {
        self.fake.signals.lock().unwrap().push("SIGKILL");
        self.stop.cancel();
    }
}

impl Drop for FakeProcess {
    fn drop(&mut self) {
        self.stop.cancel();
    }
}

#[derive(Clone)]
struct Services {
    fake: Arc<Fake>,
    host: Channel,
}

impl Services {
    fn ctx<T>(&self, request: &Request<T>) -> Ctx {
        Ctx {
            call_id: request
                .metadata()
                .get(CALL_ID)
                .map(|id| id.to_str().unwrap().to_owned()),
            host: self.host.clone(),
            metadata: request.metadata().clone(),
        }
    }
}

macro_rules! serve_unary {
    ($self:ident, $request:ident, $rpc:literal, $field:ident) => {{
        $self.fake.record($rpc);
        let ctx = $self.ctx(&$request);
        let handler = $self.fake.handlers.lock().unwrap().$field.clone();
        match handler {
            Some(handler) => handler(ctx, $request.into_inner()).await.map(Response::new),
            None => Err(Status::unimplemented($rpc)),
        }
    }};
}

#[async_trait]
impl plugin_service_server::PluginService for Services {
    async fn name(
        &self,
        request: Request<v1::PluginServiceNameRequest>,
    ) -> Result<Response<v1::PluginServiceNameResponse>, Status> {
        self.fake.record("Name");
        self.fake
            .names
            .lock()
            .unwrap()
            .push(request.get_ref().clone());
        let ctx = self.ctx(&request);
        let handler = self.fake.handlers.lock().unwrap().name.clone();
        match handler {
            Some(handler) => handler(ctx, request.into_inner()).await.map(Response::new),
            None => Ok(Response::new(self.fake.named())),
        }
    }

    async fn configure(
        &self,
        request: Request<v1::PluginServiceConfigureRequest>,
    ) -> Result<Response<v1::PluginServiceConfigureResponse>, Status> {
        self.fake.record("Configure");
        self.fake
            .configures
            .lock()
            .unwrap()
            .push(request.get_ref().clone());
        let ctx = self.ctx(&request);
        let handler = self.fake.handlers.lock().unwrap().configure.clone();
        match handler {
            Some(handler) => handler(ctx, request.into_inner()).await.map(Response::new),
            None => Ok(Response::new(v1::PluginServiceConfigureResponse {
                reply: Some(v1::plugin_service_configure_response::Reply::Configured(
                    v1::Configured {
                        inbox: *self.fake.inbox.lock().unwrap(),
                    },
                )),
            })),
        }
    }

    async fn start(
        &self,
        request: Request<v1::PluginServiceStartRequest>,
    ) -> Result<Response<v1::PluginServiceStartResponse>, Status> {
        self.fake.record("Start");
        let ctx = self.ctx(&request);
        let handler = self.fake.handlers.lock().unwrap().start.clone();
        match handler {
            Some(handler) => handler(ctx, request.into_inner()).await.map(Response::new),
            None => Ok(Response::new(v1::PluginServiceStartResponse {
                reply: Some(v1::plugin_service_start_response::Reply::Started(
                    v1::Started {
                        instance_key: Some("k".to_owned()),
                        state: b"state".to_vec(),
                    },
                )),
            })),
        }
    }
}

#[async_trait]
impl http_handler_service_server::HttpHandlerService for Services {
    async fn routes(
        &self,
        request: Request<v1::HttpHandlerServiceRoutesRequest>,
    ) -> Result<Response<v1::HttpHandlerServiceRoutesResponse>, Status> {
        self.fake.record("Routes");
        let ctx = self.ctx(&request);
        let handler = self.fake.handlers.lock().unwrap().routes.clone();
        match handler {
            Some(handler) => handler(ctx, request.into_inner()).await.map(Response::new),
            None => Ok(Response::new(v1::HttpHandlerServiceRoutesResponse {
                routes: Vec::new(),
            })),
        }
    }

    type HandleStream = Streamed<v1::HttpHandlerServiceHandleResponse>;

    async fn handle(
        &self,
        request: Request<Streaming<v1::HttpHandlerServiceHandleRequest>>,
    ) -> Result<Response<Self::HandleStream>, Status> {
        self.fake.record("Handle");
        let ctx = self.ctx(&request);
        let handler = self.fake.handlers.lock().unwrap().handle.clone();
        let handler = handler.ok_or_else(|| Status::unimplemented("Handle"))?;
        Ok(Response::new(handler(ctx, request.into_inner())))
    }
}

#[async_trait]
impl answerer_service_server::AnswererService for Services {
    async fn prepare(
        &self,
        request: Request<v1::AnswererServicePrepareRequest>,
    ) -> Result<Response<v1::AnswererServicePrepareResponse>, Status> {
        serve_unary!(self, request, "Prepare", prepare)
    }

    async fn deliver(
        &self,
        request: Request<v1::AnswererServiceDeliverRequest>,
    ) -> Result<Response<v1::AnswererServiceDeliverResponse>, Status> {
        serve_unary!(self, request, "Deliver", deliver)
    }

    async fn dropped(
        &self,
        request: Request<v1::AnswererServiceDroppedRequest>,
    ) -> Result<Response<v1::AnswererServiceDroppedResponse>, Status> {
        serve_unary!(self, request, "Dropped", dropped)
    }
}

#[async_trait]
impl background_service_server::BackgroundService for Services {
    async fn run(
        &self,
        request: Request<Streaming<v1::BackgroundServiceRunRequest>>,
    ) -> Result<Response<v1::BackgroundServiceRunResponse>, Status> {
        self.fake.record("Run");
        let ctx = self.ctx(&request);
        let handler = self.fake.handlers.lock().unwrap().background.clone();
        match handler {
            Some(handler) => handler(ctx, request.into_inner()).await.map(Response::new),
            None => Err(Status::unimplemented("Run")),
        }
    }
}

#[async_trait]
impl tools_service_server::ToolsService for Services {
    async fn catalog(
        &self,
        request: Request<v1::ToolsServiceCatalogRequest>,
    ) -> Result<Response<v1::ToolsServiceCatalogResponse>, Status> {
        self.fake.record("Catalog");
        let ctx = self.ctx(&request);
        let handler = self.fake.handlers.lock().unwrap().catalog.clone();
        match handler {
            Some(handler) => handler(ctx, request.into_inner()).await.map(Response::new),
            None => Ok(Response::new(v1::ToolsServiceCatalogResponse {
                tools: Vec::new(),
            })),
        }
    }

    async fn begin_run(
        &self,
        request: Request<v1::ToolsServiceBeginRunRequest>,
    ) -> Result<Response<v1::ToolsServiceBeginRunResponse>, Status> {
        serve_unary!(self, request, "BeginRun", begin_run)
    }

    async fn call_tool(
        &self,
        request: Request<v1::ToolsServiceCallToolRequest>,
    ) -> Result<Response<v1::ToolsServiceCallToolResponse>, Status> {
        serve_unary!(self, request, "CallTool", call_tool)
    }
}

#[async_trait]
impl overrides_service_server::OverridesService for Services {
    async fn apply(
        &self,
        request: Request<testing::OverridesServiceApplyRequest>,
    ) -> Result<Response<testing::OverridesServiceApplyResponse>, Status> {
        self.fake.record("Apply");
        self.fake
            .applies
            .lock()
            .unwrap()
            .push(request.get_ref().clone());
        let ctx = self.ctx(&request);
        let handler = self.fake.handlers.lock().unwrap().apply.clone();
        match handler {
            Some(handler) => handler(ctx, request.into_inner()).await.map(Response::new),
            None => Ok(Response::new(testing::OverridesServiceApplyResponse {
                reply: Some(testing::overrides_service_apply_response::Reply::Applied(())),
            })),
        }
    }
}
