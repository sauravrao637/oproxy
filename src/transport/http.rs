use std::convert::Infallible;
use std::net::SocketAddr;
use std::sync::Arc;

use axum::Router;
use axum::body::Body;
use hyper::body::Incoming;
use hyper::{Request, Response};
use hyper_util::rt::TokioExecutor;
use hyper_util::server::conn::auto;
use tokio::sync::watch;
use tower::ServiceExt as _;

use crate::core::forward::{MAX_HTTP1_HEADERS, MAX_HTTP2_HEADER_BYTES};
use crate::transport::TransportContext;
use crate::transport::connect::handle_connect;
use crate::transport::lifecycle::drive_connection;
use crate::transport::slots::ConnectionSlot;
use crate::transport::websocket::{handle_websocket, is_websocket_upgrade};

/// Lets replies that never end by themselves stop when the proxy does.
#[derive(Clone, Debug)]
pub struct ShutdownSignal(pub watch::Receiver<bool>);

#[derive(Clone, Copy, Debug)]
pub struct DownstreamPeer(pub SocketAddr);

/// What oproxy took a request out of. Requests from clients that use it as an HTTP
/// proxy or a server come through neither.
#[derive(Clone, Copy, Debug, Default)]
pub struct ArrivedThrough {
    pub mitm: bool,
    pub socks5: bool,
}

impl ArrivedThrough {
    /// The tags of its session.
    pub fn tags(self) -> Vec<String> {
        [("mitm", self.mitm), ("socks5", self.socks5)]
            .into_iter()
            .filter(|(_, applies)| *applies)
            .map(|(tag, _)| tag.to_string())
            .collect()
    }
}

/// Per-connection identity threaded into every request's extensions so the engine
/// can record which downstream connection (and which stream within it) an
/// exchange belongs to. The counter is shared across all requests on
/// the connection: HTTP/1.1 increments it per sequential request, h2/h3 per
/// multiplexed stream.
#[derive(Clone, Debug)]
pub struct DownstreamConn {
    pub id: String,
    pub stream_counter: std::sync::Arc<std::sync::atomic::AtomicU64>,
}

impl DownstreamConn {
    pub fn new() -> Self {
        Self {
            id: uuid::Uuid::new_v4().to_string(),
            stream_counter: std::sync::Arc::new(std::sync::atomic::AtomicU64::new(0)),
        }
    }

    /// Returns the next stream index on this connection (0-based, monotonic).
    pub fn next_stream(&self) -> u64 {
        self.stream_counter
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed)
    }
}

impl Default for DownstreamConn {
    fn default() -> Self {
        Self::new()
    }
}

#[derive(Clone)]
pub struct ProxyHttpService {
    app: Router,
    context: TransportContext,
}

impl ProxyHttpService {
    pub fn new(app: Router, context: TransportContext) -> Self {
        Self { app, context }
    }

    async fn handle(
        self,
        req: Request<Incoming>,
        shutdown: watch::Receiver<bool>,
    ) -> Result<Response<Body>, Infallible> {
        let peer: Option<SocketAddr> = req.extensions().get::<DownstreamPeer>().map(|p| p.0);
        if req.method() == hyper::Method::CONNECT {
            return Ok(handle_connect(req, self.context, peer, shutdown).await);
        }

        if is_websocket_upgrade(&req) {
            // Not MITM'd - the request's own URI/Host already reflect the
            // real upstream, so no destination override is needed here.
            return Ok(handle_websocket(req, self.context, peer, shutdown, None).await);
        }

        let req = req.map(Body::new);
        Ok(self.app.oneshot(req).await.unwrap_or_else(|e| match e {}))
    }
}

/// Serves HTTP/1 and HTTP/2.
pub(super) fn http_server() -> auto::Builder<TokioExecutor> {
    let mut server = auto::Builder::new(TokioExecutor::new());
    server.http1().max_headers(MAX_HTTP1_HEADERS);
    server.http2().max_header_list_size(MAX_HTTP2_HEADER_BYTES);
    server
}

/// Call this as soon as the client is accepted, so that its connection can make room.
pub fn serve_http_connection<IO>(
    io: IO,
    service: ProxyHttpService,
    shutdown: watch::Receiver<bool>,
    listener: &'static str,
    peer: Option<SocketAddr>,
    slot: ConnectionSlot,
) -> impl Future<Output = ()> + Send + use<IO>
where
    IO: hyper::rt::Read + hyper::rt::Write + Unpin + Send + 'static,
{
    let request_shutdown = shutdown.clone();
    // One identity per accepted connection; cloned into every request on it.
    let conn = DownstreamConn::new();
    let slot = Arc::new(slot);
    let request_slot = slot.clone();
    let svc = hyper::service::service_fn(move |mut req: Request<Incoming>| {
        if let Some(peer) = peer {
            req.extensions_mut().insert(DownstreamPeer(peer));
        }
        req.extensions_mut().insert(conn.clone());
        req.extensions_mut()
            .insert(ShutdownSignal(request_shutdown.clone()));
        let service = service.clone();
        let shutdown = request_shutdown.clone();
        request_slot.track(service.handle(req, shutdown))
    });

    let served = slot.serve(async move {
        let server = http_server();
        let connection = drive_connection(
            server.serve_connection_with_upgrades(io, svc),
            |connection| connection.graceful_shutdown(),
            shutdown,
        );
        if let Err(e) = connection.await {
            tracing::debug!(error=%e, listener, "HTTP connection closed");
        }
    });
    async move {
        served.await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::routing::get;
    use std::time::Duration;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::{TcpListener, TcpStream};

    use crate::transport::idle_timeout::IdleTimeout;
    use crate::transport::slots::ConnectionSlots;

    const IDLE_LIMIT: Duration = Duration::from_secs(60);

    #[tokio::test]
    async fn a_connection_can_make_room_before_its_task_runs() {
        let slots = ConnectionSlots::new(1);
        let slot = slots.take().await.unwrap();
        let (_client, server) = tokio::io::duplex(64);
        let (_shutdown, signal) = watch::channel(false);
        let io = hyper_util::rt::TokioIo::new(server);
        let connection = serve_http_connection(io, test_service(), signal, "http", None, slot);
        // Runs once this test waits, which is after the next client asked for a place.
        tokio::spawn(connection);
        assert!(slots.take().await.is_some());
    }

    fn test_service() -> ProxyHttpService {
        let app = Router::new().route("/ok", get(|| async { "transport-ok" }));
        let context = TransportContext::for_tests();
        ProxyHttpService::new(app, context)
    }

    async fn test_slot() -> ConnectionSlot {
        ConnectionSlots::new(1).take().await.unwrap()
    }

    async fn serve_once(service: ProxyHttpService) -> std::net::SocketAddr {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let (shutdown_tx, shutdown_rx) = watch::channel(false);
        tokio::spawn(async move {
            let _shutdown_tx = shutdown_tx;
            let (stream, _) = listener.accept().await.unwrap();
            let io = hyper_util::rt::TokioIo::new(stream);
            serve_http_connection(io, service, shutdown_rx, "test", None, test_slot().await).await;
        });
        addr
    }

    async fn raw_request(addr: std::net::SocketAddr, request: &str) -> String {
        let mut stream = TcpStream::connect(addr).await.unwrap();
        stream.write_all(request.as_bytes()).await.unwrap();
        let mut out = Vec::new();
        let mut buf = [0u8; 512];
        loop {
            match stream.read(&mut buf).await {
                Ok(0) => break,
                Ok(n) => out.extend_from_slice(&buf[..n]),
                Err(e) if e.kind() == std::io::ErrorKind::ConnectionReset && !out.is_empty() => {
                    break;
                }
                Err(e) => panic!("raw test client read failed: {e}"),
            }
        }
        String::from_utf8_lossy(&out).into_owned()
    }

    #[tokio::test]
    async fn proxy_http_service_forwards_regular_requests_to_axum_app() {
        let addr = serve_once(test_service()).await;
        let response = raw_request(
            addr,
            "GET /ok HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n",
        )
        .await;

        assert!(response.starts_with("HTTP/1.1 200 OK"), "{response}");
        assert!(response.contains("transport-ok"), "{response}");
    }

    #[tokio::test]
    async fn proxy_http_service_routes_connect_before_axum_fallback() {
        let unused_upstream = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let upstream_port = unused_upstream.local_addr().unwrap().port();
        drop(unused_upstream);

        let addr = serve_once(test_service()).await;
        let mut stream = TcpStream::connect(addr).await.unwrap();
        let request = format!(
            "CONNECT 127.0.0.1:{upstream_port} HTTP/1.1\r\nHost: 127.0.0.1:{upstream_port}\r\n\r\n"
        );
        stream.write_all(request.as_bytes()).await.unwrap();

        let mut response = Vec::new();
        let mut buf = [0u8; 128];
        loop {
            let n = match stream.read(&mut buf).await {
                Ok(n) => n,
                Err(e)
                    if e.kind() == std::io::ErrorKind::ConnectionReset && !response.is_empty() =>
                {
                    break;
                }
                Err(e) => panic!("CONNECT test client read failed: {e}"),
            };
            if n == 0 {
                break;
            }
            response.extend_from_slice(&buf[..n]);
            if response.windows(4).any(|w| w == b"\r\n\r\n") {
                break;
            }
        }
        let response = String::from_utf8_lossy(&response);
        assert!(response.starts_with("HTTP/1.1 502 "), "{response}");
    }

    /// Serves one connection over a pipe, so the paused clock can jump ahead.
    async fn serve_pipe(
        app: Router,
        idle_limit: Option<Duration>,
    ) -> (
        tokio::io::DuplexStream,
        watch::Sender<bool>,
        tokio::task::JoinHandle<()>,
    ) {
        let (client, server) = tokio::io::duplex(1024);
        let (shutdown, shutdown_rx) = watch::channel(false);
        let mut service = test_service();
        service.app = app;
        let io = hyper_util::rt::TokioIo::new(IdleTimeout::new(server, idle_limit));
        let task = tokio::spawn(serve_http_connection(
            io,
            service,
            shutdown_rx,
            "test",
            None,
            test_slot().await,
        ));
        (client, shutdown, task)
    }

    #[tokio::test(start_paused = true)]
    async fn only_an_idle_limit_disconnects_silent_clients() {
        let app = Router::new()
            .route("/", get(|| async { "ok" }).post(|_: String| async {}))
            .route("/held", get(std::future::pending::<()>));
        for sent in [
            "",
            "GET / HTTP/1.1\r\nHost: x\r\nX-Half: ",
            "GET / HTTP/1.1\r\nHost: x\r\n\r\n",
            "GET /held HTTP/1.1\r\nHost: x\r\n\r\n",
            "POST / HTTP/1.1\r\nHost: x\r\nContent-Length: 9\r\n\r\nabc",
        ] {
            for limit in [None, Some(IDLE_LIMIT)] {
                let (mut client, _shutdown, task) = serve_pipe(app.clone(), limit).await;
                client.write_all(sent.as_bytes()).await.unwrap();
                let ended = tokio::time::timeout(IDLE_LIMIT * 3, task).await.is_ok();
                assert_eq!(ended, limit.is_some(), "{sent:?} with {limit:?}");
            }
        }
    }

    #[tokio::test(start_paused = true)]
    async fn slow_but_steady_clients_stay_connected() {
        let app = Router::new().route("/", axum::routing::post(|body: String| async { body }));
        let (mut client, _shutdown, _task) = serve_pipe(app, Some(IDLE_LIMIT)).await;
        client
            .write_all(
                b"POST / HTTP/1.1\r\nHost: x\r\nConnection: close\r\nContent-Length: 5\r\n\r\n",
            )
            .await
            .unwrap();
        for byte in b"hello" {
            tokio::time::sleep(IDLE_LIMIT / 2).await;
            client.write_all(&[*byte]).await.unwrap();
        }
        let mut reply = String::new();
        client.read_to_string(&mut reply).await.unwrap();
        assert!(reply.ends_with("hello"), "{reply}");
    }

    #[tokio::test(start_paused = true)]
    async fn shutdown_finishes_the_request_in_progress_and_drops_idle_clients() {
        let slow = || async {
            tokio::time::sleep(Duration::from_secs(2)).await;
            "finished"
        };
        let app = Router::new().route("/", get(slow));

        let (mut client, shutdown, _task) = serve_pipe(app.clone(), None).await;
        client
            .write_all(b"GET / HTTP/1.1\r\nHost: x\r\n\r\n")
            .await
            .unwrap();
        tokio::time::sleep(Duration::from_secs(1)).await;
        shutdown.send(true).unwrap();
        let mut reply = String::new();
        client.read_to_string(&mut reply).await.unwrap();
        assert!(reply.ends_with("finished"), "{reply}");

        let (_client, shutdown, task) = serve_pipe(app, None).await;
        tokio::time::sleep(Duration::from_secs(1)).await;
        shutdown.send(true).unwrap();
        tokio::time::timeout(Duration::from_secs(1), task)
            .await
            .expect("an idle connection must not delay shutdown")
            .unwrap();
    }
}
