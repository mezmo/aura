use std::path::Path;
use std::pin::Pin;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::task::{Context, Poll};
use std::time::Duration;

#[cfg(feature = "test-support")]
use aura_plugin_proto::testing::v1::overrides_service_client::OverridesServiceClient;
use aura_plugin_proto::v1::{
    answerer_service_client::AnswererServiceClient,
    background_service_client::BackgroundServiceClient,
    http_handler_service_client::HttpHandlerServiceClient,
    plugin_service_client::PluginServiceClient, tools_service_client::ToolsServiceClient,
};
use futures_util::future::BoxFuture;
use prost::Message;
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;
use tonic::body::Body;
use tonic::transport::Endpoint;

use crate::calls::{CallError, CallGuard, CallSpec, bounded};
use crate::entry::EntryShared;
use crate::limits::MAX_MESSAGE_LEN;

pub(crate) const SOCKET_WAIT: Duration = Duration::from_secs(10);

const SOCKET_RETRY: Duration = Duration::from_millis(20);

#[derive(Clone)]
pub(crate) struct Channel {
    inner: tonic::transport::Channel,
}

impl tower::Service<http::Request<Body>> for Channel {
    type Response = http::Response<Body>;
    type Error = tonic::transport::Error;
    type Future = BoxFuture<'static, Result<http::Response<Body>, tonic::transport::Error>>;

    fn poll_ready(&mut self, cx: &mut Context<'_>) -> Poll<Result<(), Self::Error>> {
        tower::Service::poll_ready(&mut self.inner, cx)
    }

    fn call(&mut self, request: http::Request<Body>) -> Self::Future {
        let called = tower::Service::call(&mut self.inner, request);
        Box::pin(async move { Ok(answer(called.await?)) })
    }
}

/// Reads a compressed answer as a broken call, since tonic reads one it cannot
/// decompress as `UNIMPLEMENTED`.
fn answer(response: http::Response<Body>) -> http::Response<Body> {
    if let Some(encoding) = compressed(response.headers()) {
        return tonic::Status::internal(format!(
            "the plugin answered compressed with `{encoding}`, which the contract forbids"
        ))
        .into_http();
    }
    response
}

fn compressed(headers: &http::HeaderMap) -> Option<String> {
    let encoding = headers.get("grpc-encoding")?;
    (encoding != "identity").then(|| String::from_utf8_lossy(encoding.as_bytes()).into_owned())
}

macro_rules! clients {
    ($($name:ident => $client:ident),* $(,)?) => {
        $(
            pub(crate) fn $name(channel: Channel) -> $client<Channel> {
                $client::new(channel)
                    .max_decoding_message_size(MAX_MESSAGE_LEN)
                    .max_encoding_message_size(MAX_MESSAGE_LEN)
            }
        )*
    };
}

clients! {
    plugin => PluginServiceClient,
    http_handler => HttpHandlerServiceClient,
    answerer => AnswererServiceClient,
    background => BackgroundServiceClient,
    tools => ToolsServiceClient,
}

#[cfg(feature = "test-support")]
clients! {
    overrides => OverridesServiceClient,
}

/// Both sides ignore the authority, so the channel names none. The channel
/// makes one connection and never another, so a call after it breaks fails
/// rather than reach a process that took the socket's path since. `severed`
/// is cancelled once that connection breaks.
pub(crate) async fn connect(socket: &Path, within: Duration) -> Result<Connected, String> {
    let deadline = Instant::now() + within;
    loop {
        let severed = CancellationToken::new();
        let connector = Once::new(socket.to_owned(), severed.clone());
        let connected = Endpoint::from_static("http://plugin")
            .connect_with_connector(connector)
            .await;
        match connected {
            Ok(inner) => {
                return Ok(Connected {
                    channel: Channel { inner },
                    severed,
                });
            }
            Err(error) if Instant::now() >= deadline => {
                return Err(format!(
                    "the plugin did not serve plugin.sock within {} s: {error}",
                    within.as_secs()
                ));
            }
            Err(_) => tokio::time::sleep(SOCKET_RETRY).await,
        }
    }
}

pub(crate) struct Connected {
    pub(crate) channel: Channel,
    pub(crate) severed: CancellationToken,
}

#[derive(Clone)]
struct Once {
    socket: Arc<std::path::PathBuf>,
    used: Arc<AtomicBool>,
    severed: CancellationToken,
}

impl Once {
    fn new(socket: std::path::PathBuf, severed: CancellationToken) -> Self {
        Self {
            socket: Arc::new(socket),
            used: Arc::default(),
            severed,
        }
    }
}

impl tower::Service<http::Uri> for Once {
    type Response = hyper_util::rt::TokioIo<Watched>;
    type Error = std::io::Error;
    type Future = BoxFuture<'static, std::io::Result<Self::Response>>;

    fn poll_ready(&mut self, _: &mut Context<'_>) -> Poll<Result<(), Self::Error>> {
        Poll::Ready(Ok(()))
    }

    fn call(&mut self, _: http::Uri) -> Self::Future {
        let first = !self.used.swap(true, Ordering::SeqCst);
        let socket = Arc::clone(&self.socket);
        let severed = self.severed.clone();
        Box::pin(async move {
            if !first {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::ConnectionAborted,
                    "the connection to the plugin broke",
                ));
            }
            let stream = tokio::net::UnixStream::connect(socket.as_path()).await?;
            Ok(hyper_util::rt::TokioIo::new(Watched { stream, severed }))
        })
    }
}

/// Cancels `severed` once the stream reads its end, fails, or drops.
struct Watched {
    stream: tokio::net::UnixStream,
    severed: CancellationToken,
}

impl Drop for Watched {
    fn drop(&mut self) {
        self.severed.cancel();
    }
}

impl tokio::io::AsyncRead for Watched {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut tokio::io::ReadBuf<'_>,
    ) -> Poll<std::io::Result<()>> {
        let before = buf.filled().len();
        let read = Pin::new(&mut self.stream).poll_read(cx, buf);
        let ended = match &read {
            Poll::Ready(Ok(())) => buf.filled().len() == before && buf.remaining() > 0,
            Poll::Ready(Err(_)) => true,
            Poll::Pending => false,
        };
        if ended {
            self.severed.cancel();
        }
        read
    }
}

impl tokio::io::AsyncWrite for Watched {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<std::io::Result<usize>> {
        let written = Pin::new(&mut self.stream).poll_write(cx, buf);
        if matches!(written, Poll::Ready(Err(_))) {
            self.severed.cancel();
        }
        written
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        Pin::new(&mut self.stream).poll_flush(cx)
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        Pin::new(&mut self.stream).poll_shutdown(cx)
    }
}

/// `build` makes the request once the call has its id, so the request can name
/// handles the call holds.
pub(crate) async fn unary<Req, Resp, Fut>(
    entry: &Arc<EntryShared>,
    spec: CallSpec,
    wait: Option<Instant>,
    build: impl FnOnce(&CallGuard) -> Result<Req, CallError>,
    send: impl FnOnce(Channel, tonic::Request<Req>) -> Fut,
) -> Result<Resp, CallError>
where
    Req: Message,
    Fut: Future<Output = Result<tonic::Response<Resp>, tonic::Status>>,
{
    let channel = entry.channel(wait).await?;
    on(channel, entry, spec, build, send).await
}

pub(crate) async fn on<Req, Resp, Fut>(
    channel: Channel,
    entry: &Arc<EntryShared>,
    spec: CallSpec,
    build: impl FnOnce(&CallGuard) -> Result<Req, CallError>,
    send: impl FnOnce(Channel, tonic::Request<Req>) -> Fut,
) -> Result<Resp, CallError>
where
    Req: Message,
    Fut: Future<Output = Result<tonic::Response<Resp>, tonic::Status>>,
{
    let call = entry.begin(spec);
    let message = build(&call)?;
    call.fits(&message)?;
    let request = call.request(message);
    bounded(call.export, call.time_left(), send(channel, request)).await
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::calls::Export;

    fn answered(headers: &[(&'static str, &str)]) -> http::Response<Body> {
        let mut response = http::Response::new(Body::empty());
        for (name, value) in headers {
            response.headers_mut().append(*name, value.parse().unwrap());
        }
        response
    }

    #[test]
    fn a_compressed_answer_reads_as_a_broken_call_naming_compression() {
        for encoding in ["gzip", "zstd"] {
            let read = answer(answered(&[("grpc-encoding", encoding)]));
            let status = tonic::Status::from_header_map(read.headers()).unwrap();
            assert_eq!(status.code(), tonic::Code::Internal);
            assert!(status.message().contains(encoding), "{status:?}");
            let read = CallError::status(Export::Deliver, &status);
            assert!(matches!(read, CallError::Broken(_)), "{read}");
        }
        let plain = answer(answered(&[("grpc-encoding", "identity")]));
        assert!(tonic::Status::from_header_map(plain.headers()).is_none());
    }
}
