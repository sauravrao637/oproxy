//! WebSockets through the proxy: rules, relaying, and what sessions keep of them.

use std::net::SocketAddr;
use std::time::{Duration, Instant};

use axum::body::Body;
use axum::http::StatusCode;
use bytes::Bytes;
use futures_util::{SinkExt, StreamExt};
use hyper::body::Incoming;
use hyper::{Request, Response};
use tokio::io::{AsyncRead, AsyncWrite};
use tokio::sync::watch;
use tokio_tungstenite::{
    WebSocketStream,
    tungstenite::{
        handshake::derive_accept_key,
        protocol::{CloseFrame, Message, Role},
    },
};

use crate::core::engine::{NotOpened, UpstreamWebSocket, new_websocket, protocol_label};
use crate::core::forward::ProtocolContext;
use crate::middleware::matcher::MatchTarget;
use crate::middleware::plugins::access_control::is_blocked;
use crate::middleware::plugins::breakpoints::BreakpointTier;
use crate::middleware::plugins::mock::{MockBehavior, WsFrameAction, serve_first};
use crate::middleware::{HeaderMap, RequestContext, ResponseContext};
use crate::session::{InspectionMetrics, SessionEvent};
use crate::transport::TransportContext;
use crate::transport::http::{ArrivedThrough, DownstreamConn};
use crate::transport::lifecycle::{wait_for_shutdown, within};

/// A client's connection after the upgrade.
type ClientWebSocket = WebSocketStream<hyper_util::rt::TokioIo<hyper::upgrade::Upgraded>>;

/// The server that a WebSocket goes to, as `ws://host:port`. Requests from a tunnel
/// do not say; `tunnel_origin` does.
fn websocket_origin(uri: &hyper::Uri, host: &str, tunnel_origin: Option<&str>) -> String {
    if let Some(origin) = tunnel_origin {
        return origin.replacen("http", "ws", 1);
    }
    let authority = uri.authority().map_or(host, |authority| authority.as_str());
    let secure = matches!(uri.scheme_str(), Some("wss" | "https")) || authority.ends_with(":443");
    let scheme = if secure { "wss" } else { "ws" };
    format!("{scheme}://{authority}")
}

/// The session of one WebSocket, up to its handshake.
struct Handshake {
    context: TransportContext,
    session_id: String,
    request: RequestContext,
    /// The client sent a path without saying which server it is for.
    is_bare: bool,
    recorded: bool,
    started_at: Instant,
}

impl Handshake {
    async fn begin(
        req: &Request<Incoming>,
        context: TransportContext,
        peer: Option<SocketAddr>,
        tunnel_origin: Option<&str>,
    ) -> Self {
        let headers = HeaderMap::from(req.headers());
        let host = headers.get("host").cloned().unwrap_or_default();
        let origin = websocket_origin(req.uri(), &host, tunnel_origin);
        let (scheme, authority) = origin.split_once("://").unwrap_or(("ws", &origin));
        let path = req.uri().path_and_query().map_or("/", |path| path.as_str());
        let connection = req.extensions().get::<DownstreamConn>();
        let connection_id = connection.map(|connection| connection.id.clone());
        // Counts up, so it must be read once per request.
        let stream_id = connection.map(DownstreamConn::next_stream);
        let arrived_through = req.extensions().get::<ArrivedThrough>();
        let request = RequestContext {
            method: "WS".to_string(),
            tags: arrived_through.map_or_else(Vec::new, |through| through.tags()),
            uri: format!("{origin}{path}"),
            host: authority.to_string(),
            headers,
            connection_id: connection_id.clone(),
            stream_id,
            downstream_protocol: Some(protocol_label(req.version()).to_string()),
            remote_addr: peer.map(|peer| peer.to_string()),
            protocol_context: Some(
                ProtocolContext::websocket(scheme).with_identity(connection_id, stream_id),
            ),
            ..Default::default()
        };
        let session_id = uuid::Uuid::new_v4().to_string();
        let recorded = context.records(&request.host).await;
        if recorded {
            let sessions = &context.session_manager;
            sessions.record_request(session_id.clone(), request.clone());
        }
        Self {
            context,
            session_id,
            request,
            is_bare: tunnel_origin.is_none() && req.uri().authority().is_none(),
            recorded,
            started_at: Instant::now(),
        }
    }

    /// Records the reply, and makes it.
    fn answer(&self, status: StatusCode, headers: HeaderMap, body: Bytes) -> Response<Body> {
        let mut response = Response::new(Body::from(body.clone()));
        *response.status_mut() = status;
        *response.headers_mut() = headers.to_http();
        if !self.recorded {
            return response;
        }
        let latency_ms = self.started_at.elapsed().as_millis() as u64;
        let metrics = InspectionMetrics {
            latency_ms,
            ttfb_ms: latency_ms,
            response_size_bytes: body.len(),
            status_code: status.as_u16(),
            protocol: Some("WebSocket".to_string()),
            ..Default::default()
        };
        let recorded = ResponseContext {
            status: status.as_u16(),
            headers,
            body,
            request_uri: self.request.uri.clone(),
            request_host: self.request.host.clone(),
            request_method: self.request.method.clone(),
            session_id: Some(self.session_id.clone()),
            ttfb_ms: latency_ms,
            tags: vec!["ws".to_string()],
            protocol: Some("WebSocket".to_string()),
            protocol_context: self.request.protocol_context.clone(),
            ..Default::default()
        };
        let sessions = &self.context.session_manager;
        sessions.record_response(self.session_id.clone(), recorded, metrics);
        response
    }

    fn refuse(&self, status: StatusCode, message: &str) -> Response<Body> {
        let mut headers = HeaderMap::new();
        headers.insert("content-type", "text/plain; charset=utf-8");
        self.answer(status, headers, Bytes::copy_from_slice(message.as_bytes()))
    }

    /// Completes the client's handshake, with what the server's reply added to it.
    fn accept(&self, mut headers: HeaderMap) -> Response<Body> {
        headers.insert("upgrade", "websocket");
        headers.insert("connection", "Upgrade");
        headers.remove("sec-websocket-accept");
        if let Some(key) = self.request.headers.get("sec-websocket-key") {
            headers.insert("sec-websocket-accept", derive_accept_key(key.as_bytes()));
        }
        self.answer(StatusCode::SWITCHING_PROTOCOLS, headers, Bytes::new())
    }

    async fn is_blocked(&self) -> bool {
        let rules = self.context.access_rules.read().await;
        is_blocked(&rules, &MatchTarget::from_request(&self.request))
    }

    async fn connect(&self) -> Result<(UpstreamWebSocket, HeaderMap), Box<Response<Body>>> {
        let RequestContext { uri, headers, .. } = &self.request;
        let opening = self
            .context
            .engine
            .open_websocket(uri, headers, self.is_bare);
        // The HTTP client does both in one step.
        let limits = (self.context.connect_timeout).zip(self.context.handshake_timeout);
        match within(limits.map(|(connect, reply)| connect + reply), opening).await {
            Some(Ok(opened)) => Ok(opened),
            Some(Err(NotOpened::Declined(status, headers, body))) => {
                Err(self.answer(status, headers, body).into())
            }
            Some(Err(NotOpened::Failed(reason))) => {
                let message = format!("The WebSocket could not be opened: {reason}");
                Err(self.refuse(StatusCode::BAD_GATEWAY, &message).into())
            }
            None => {
                let message = "The server did not open the WebSocket in time";
                Err(self.refuse(StatusCode::GATEWAY_TIMEOUT, message).into())
            }
        }
    }
}

pub fn is_websocket_upgrade<B>(req: &Request<B>) -> bool {
    req.headers()
        .get("upgrade")
        .and_then(|v| v.to_str().ok())
        .map(|v| v.eq_ignore_ascii_case("websocket"))
        .unwrap_or(false)
}

/// What a session keeps of a message: opcode, length, and the start of its text or
/// of its bytes in hex.
pub fn map_tungstenite_message_to_record(
    msg: &Message,
) -> Option<(u8, usize, Option<String>, Option<String>)> {
    match msg {
        Message::Text(text) => {
            let preview = text.chars().take(512).collect::<String>();
            Some((0x1, text.len(), Some(preview), None))
        }
        Message::Binary(data) => {
            let chunk = &data[..data.len().min(64)];
            let hex: String = chunk.iter().map(|b| format!("{:02x}", b)).collect();
            Some((
                0x2,
                data.len(),
                None,
                if hex.is_empty() { None } else { Some(hex) },
            ))
        }
        Message::Ping(_) => Some((0x9, 0, None, None)),
        Message::Pong(_) => Some((0xA, 0, None, None)),
        Message::Close(_) => Some((0x8, 0, None, None)),
        Message::Frame(_) => None,
    }
}

pub async fn handle_websocket(
    req: Request<Incoming>,
    context: TransportContext,
    peer: Option<SocketAddr>,
    shutdown: watch::Receiver<bool>,
    tunnel_origin: Option<String>,
) -> Response<Body> {
    let handshake = Handshake::begin(&req, context, peer, tunnel_origin.as_deref()).await;
    if handshake.is_blocked().await {
        let message = "Blocked by access control rule";
        return handshake.refuse(StatusCode::FORBIDDEN, message);
    }

    let context = handshake.context.clone();
    let sessions = context.session_manager.clone();
    let session_id = handshake.session_id.clone();

    let script = serve_first(
        &context.mock_rules,
        &handshake.request,
        |behavior| match behavior {
            MockBehavior::WebSocketScript { frames } => Some(frames.clone()),
            _ => None,
        },
    );
    if let Some((rule_id, frames)) = script.await {
        let response = handshake.accept(first_offered_subprotocol(&handshake.request.headers));
        let behavior = "websocket_script".to_string();
        let event = SessionEvent::MockServed { rule_id, behavior };
        sessions.append_event(&session_id, event);
        upgrade(
            req,
            &context,
            peer,
            shutdown,
            move |client, mut shutdown| async move {
                run_ws_mock_script(client, sessions, session_id, frames, &mut shutdown).await;
            },
        );
        return response;
    }

    let (upstream, reply_headers) = match handshake.connect().await {
        Ok(opened) => opened,
        Err(response) => return *response,
    };
    let response = handshake.accept(reply_headers);
    let relay = WsRelayContext {
        session_manager: sessions,
        breakpoint_manager: context.breakpoint_manager.clone(),
        session_id,
        frame_uri: handshake.request.uri,
        frame_host: handshake.request.host,
        inspect_frames: context.inspect_ws_frames,
    };
    upgrade(
        req,
        &context,
        peer,
        shutdown,
        move |client, mut shutdown| async move {
            relay_ws(client, upstream, relay, &mut shutdown).await;
        },
    );
    response
}

/// Hands the client's connection to `serve` once the client has the reply.
fn upgrade<S: Future<Output = ()> + Send>(
    req: Request<Incoming>,
    context: &TransportContext,
    peer: Option<SocketAddr>,
    mut shutdown: watch::Receiver<bool>,
    serve: impl FnOnce(ClientWebSocket, watch::Receiver<bool>) -> S + Send + 'static,
) {
    let on_upgrade = hyper::upgrade::on(req);
    let connections = context.connections.clone();
    connections.spawn_tracked("websocket", peer, async move {
        let upgraded = tokio::select! {
            upgraded = on_upgrade => upgraded,
            _ = wait_for_shutdown(&mut shutdown) => return,
        };
        match upgraded {
            Ok(upgraded) => {
                let io = hyper_util::rt::TokioIo::new(upgraded);
                let client = new_websocket(io, Role::Server).await;
                serve(client, shutdown).await;
            }
            Err(error) => tracing::debug!(%error, "WebSocket upgrade failed"),
        }
    });
}

/// The first subprotocol that the client offers. A mock must accept one of them.
fn first_offered_subprotocol(headers: &HeaderMap) -> HeaderMap {
    let offered = headers.get("sec-websocket-protocol");
    let first = offered.and_then(|offered| offered.split(',').next());
    first
        .map(str::trim)
        .filter(|protocol| !protocol.is_empty())
        .map(|protocol| ("sec-websocket-protocol".to_string(), protocol.to_string()))
        .into_iter()
        .collect()
}

async fn run_ws_mock_script(
    mut client: ClientWebSocket,
    sm: crate::session::SharedSessionManager,
    session_id: String,
    frames: Vec<WsFrameAction>,
    shutdown: &mut watch::Receiver<bool>,
) {
    for action in frames {
        if action.delay_ms > 0 {
            tokio::select! {
                _ = tokio::time::sleep(std::time::Duration::from_millis(action.delay_ms)) => {}
                _ = wait_for_shutdown(shutdown) => return,
            }
        }
        let msg = ws_action_to_message(&action);
        record_frame(
            &sm,
            &session_id,
            &msg,
            crate::session::WsDirection::ServerToClient,
        );
        let is_close = msg.is_close();
        if client.send(msg).await.is_err() || is_close {
            break;
        }
    }
    end(client).await;
}

fn ws_action_to_message(action: &WsFrameAction) -> Message {
    match action.opcode {
        0x1 => Message::Text(action.payload.clone().into()),
        0x2 => Message::Binary(action.payload.as_bytes().to_vec().into()),
        0x8 => Message::Close(Some(CloseFrame {
            code: tokio_tungstenite::tungstenite::protocol::frame::coding::CloseCode::Normal,
            reason: action.payload.clone().into(),
        })),
        0x9 => Message::Ping(action.payload.as_bytes().to_vec().into()),
        0xA => Message::Pong(action.payload.as_bytes().to_vec().into()),
        _ => Message::Text(action.payload.clone().into()),
    }
}

struct WsRelayContext {
    session_manager: crate::session::SharedSessionManager,
    breakpoint_manager: std::sync::Arc<crate::middleware::plugins::breakpoints::BreakpointManager>,
    session_id: String,
    frame_uri: String,
    frame_host: String,
    inspect_frames: bool,
}

async fn relay_ws(
    mut client: ClientWebSocket,
    mut upstream: UpstreamWebSocket,
    relay: WsRelayContext,
    shutdown: &mut watch::Receiver<bool>,
) {
    loop {
        tokio::select! {
            msg = client.next() => {
                match msg {
                    Some(Ok(m)) => {
                        let Some(m) = maybe_pause_frame(
                            &relay.breakpoint_manager,
                            &relay.session_manager,
                            &relay.session_id,
                            &relay.frame_uri,
                            &relay.frame_host,
                            crate::session::WsDirection::ClientToServer,
                            m,
                        ).await else {
                            continue;
                        };
                        if relay.inspect_frames {
                            record_frame(&relay.session_manager, &relay.session_id, &m, crate::session::WsDirection::ClientToServer);
                        }
                        let is_close = m.is_close();
                        if upstream.send(m).await.is_err() || is_close {
                            break;
                        }
                    }
                    _ => break,
                }
            }
            msg = upstream.next() => {
                match msg {
                    Some(Ok(m)) => {
                        let Some(m) = maybe_pause_frame(
                            &relay.breakpoint_manager,
                            &relay.session_manager,
                            &relay.session_id,
                            &relay.frame_uri,
                            &relay.frame_host,
                            crate::session::WsDirection::ServerToClient,
                            m,
                        ).await else {
                            continue;
                        };
                        if relay.inspect_frames {
                            record_frame(&relay.session_manager, &relay.session_id, &m, crate::session::WsDirection::ServerToClient);
                        }
                        let is_close = m.is_close();
                        if client.send(m).await.is_err() || is_close {
                            break;
                        }
                    }
                    _ => break,
                }
            }
            _ = wait_for_shutdown(shutdown) => {
                tracing::debug!("WS relay stopped by shutdown");
                break;
            }
        }
    }
    tokio::join!(end(client), end(upstream));
}

/// How long a peer may take to answer that a WebSocket closes.
const GOODBYE: Duration = Duration::from_secs(2);

/// Closes a WebSocket, or answers its peer, which may have closed it first. Peers report
/// a failure if the connection ends before they could answer.
async fn end<S: AsyncRead + AsyncWrite + Unpin>(mut socket: WebSocketStream<S>) {
    if socket.close(None).await.is_err() {
        let _ = socket.flush().await;
    }
    let answer = async { while let Some(Ok(_)) = socket.next().await {} };
    let _ = tokio::time::timeout(GOODBYE, answer).await;
}

async fn maybe_pause_frame(
    breakpoint_manager: &crate::middleware::plugins::breakpoints::BreakpointManager,
    sm: &crate::session::SharedSessionManager,
    session_id: &str,
    uri: &str,
    host: &str,
    direction: crate::session::WsDirection,
    msg: Message,
) -> Option<Message> {
    // Fast path: no Frame-tier rules configured → skip the per-frame
    // MatchTarget/context construction entirely.
    if !breakpoint_manager.has_frame_rules().await {
        return Some(msg);
    }
    let context = match direction {
        crate::session::WsDirection::ClientToServer => {
            crate::middleware::plugins::breakpoints::BreakpointContext::Request(Box::new(
                frame_request_context(session_id, uri, host, &direction, &msg),
            ))
        }
        crate::session::WsDirection::ServerToClient => {
            crate::middleware::plugins::breakpoints::BreakpointContext::Response(Box::new(
                frame_response_context(session_id, uri, host, &direction, &msg),
            ))
        }
    };
    match breakpoint_manager
        .pause(sm, session_id, BreakpointTier::Frame, context)
        .await
    {
        crate::middleware::plugins::breakpoints::BreakpointResolution::Continue => Some(msg),
        crate::middleware::plugins::breakpoints::BreakpointResolution::Drop => None,
        crate::middleware::plugins::breakpoints::BreakpointResolution::Modify(ctx) => match *ctx {
            crate::middleware::plugins::breakpoints::BreakpointContext::Request(req) => {
                Some(message_with_body(msg, req.body))
            }
            crate::middleware::plugins::breakpoints::BreakpointContext::Response(res) => {
                Some(message_with_body(msg, res.body))
            }
        },
    }
}

fn frame_request_context(
    session_id: &str,
    uri: &str,
    host: &str,
    direction: &crate::session::WsDirection,
    msg: &Message,
) -> crate::middleware::RequestContext {
    crate::middleware::RequestContext {
        method: "WS".to_string(),
        uri: uri.to_string(),
        headers: frame_headers(direction, msg),
        body: message_body(msg),
        host: host.to_string(),
        session_id: Some(session_id.to_string()),
        protocol_context: Some(crate::core::forward::ProtocolContext::websocket(
            if uri.starts_with("wss://") {
                "wss"
            } else {
                "ws"
            },
        )),
        ..Default::default()
    }
}

fn frame_response_context(
    session_id: &str,
    uri: &str,
    host: &str,
    direction: &crate::session::WsDirection,
    msg: &Message,
) -> crate::middleware::ResponseContext {
    crate::middleware::ResponseContext {
        status: 101,
        headers: frame_headers(direction, msg),
        body: message_body(msg),
        request_uri: uri.to_string(),
        session_id: Some(session_id.to_string()),
        request_host: host.to_string(),
        request_method: "WS".to_string(),
        protocol_context: Some(crate::core::forward::ProtocolContext::websocket(
            if uri.starts_with("wss://") {
                "wss"
            } else {
                "ws"
            },
        )),
        ..Default::default()
    }
}

fn frame_headers(
    direction: &crate::session::WsDirection,
    msg: &Message,
) -> crate::middleware::HeaderMap {
    let mut headers = crate::middleware::HeaderMap::new();
    headers.insert(
        "x-oproxy-frame-direction".to_string(),
        match direction {
            crate::session::WsDirection::ClientToServer => "client_to_server",
            crate::session::WsDirection::ServerToClient => "server_to_client",
        }
        .to_string(),
    );
    headers.insert(
        "x-oproxy-frame-opcode".to_string(),
        map_tungstenite_message_to_record(msg)
            .map(|(opcode, _, _, _)| opcode.to_string())
            .unwrap_or_else(|| "unknown".to_string()),
    );
    headers
}

fn message_body(msg: &Message) -> bytes::Bytes {
    match msg {
        Message::Text(text) => bytes::Bytes::from(text.clone()),
        Message::Binary(data) => bytes::Bytes::copy_from_slice(data),
        _ => bytes::Bytes::new(),
    }
}

fn message_with_body(original: Message, body: bytes::Bytes) -> Message {
    match original {
        Message::Text(_) => Message::Text(String::from_utf8_lossy(&body).into_owned().into()),
        Message::Binary(_) => Message::Binary(body),
        other => other,
    }
}

fn record_frame(
    sm: &crate::session::SharedSessionManager,
    session_id: &str,
    msg: &Message,
    direction: crate::session::WsDirection,
) {
    if let Some((opcode, payload_len, payload_text, payload_hex)) =
        map_tungstenite_message_to_record(msg)
    {
        sm.append_ws_frame(
            session_id,
            crate::session::WsFrame {
                timestamp: chrono::Utc::now(),
                direction,
                opcode,
                payload_len,
                payload_text,
                payload_hex,
            },
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn websocket_upgrade_header_is_case_insensitive() {
        let req = Request::builder()
            .header("upgrade", "WebSocket")
            .body(())
            .unwrap();

        assert!(is_websocket_upgrade(&req));
    }

    #[test]
    fn non_websocket_upgrade_not_detected() {
        let req = Request::builder()
            .header("upgrade", "h2c")
            .body(())
            .unwrap();
        assert!(!is_websocket_upgrade(&req));
    }

    #[test]
    fn origins_come_from_the_tunnel_or_the_request() {
        for (uri, host, tunnel, origin) in [
            (
                "/s",
                "a.test",
                Some("https://a.test:8443"),
                "wss://a.test:8443",
            ),
            ("/s", "a.test", Some("http://a.test:80"), "ws://a.test:80"),
            ("ws://a.test:9000/s", "b.test", None, "ws://a.test:9000"),
            ("/s", "a.test:9000", None, "ws://a.test:9000"),
            ("http://[::1]:9/s", "", None, "ws://[::1]:9"),
            ("/s", "a.test:443", None, "wss://a.test:443"),
        ] {
            let uri = uri.parse().unwrap();
            assert_eq!(websocket_origin(&uri, host, tunnel), origin);
        }
    }

    #[test]
    fn text_message_maps_to_opcode_1() {
        let msg = Message::Text("hello".to_string().into());
        let (opcode, len, text, hex) = map_tungstenite_message_to_record(&msg).unwrap();
        assert_eq!(opcode, 0x1);
        assert_eq!(len, 5);
        assert_eq!(text.as_deref(), Some("hello"));
        assert!(hex.is_none());
    }

    #[test]
    fn binary_message_maps_to_opcode_2_with_hex() {
        let msg = Message::Binary(vec![0xDE, 0xAD, 0xBE, 0xEF].into());
        let (opcode, len, text, hex) = map_tungstenite_message_to_record(&msg).unwrap();
        assert_eq!(opcode, 0x2);
        assert_eq!(len, 4);
        assert!(text.is_none());
        assert_eq!(hex.as_deref(), Some("deadbeef"));
    }

    #[test]
    fn close_message_maps_to_opcode_8() {
        let msg = Message::Close(None);
        let (opcode, _, _, _) = map_tungstenite_message_to_record(&msg).unwrap();
        assert_eq!(opcode, 0x8);
    }

    #[test]
    fn large_text_preview_truncated_to_512_chars() {
        let big = "x".repeat(1000);
        let msg = Message::Text(big.into());
        let (_, len, text, _) = map_tungstenite_message_to_record(&msg).unwrap();
        assert_eq!(len, 1000);
        assert_eq!(text.unwrap().len(), 512);
    }

    #[test]
    fn first_offered_subprotocol_picks_first_token() {
        let mut headers = HeaderMap::new();
        assert!(first_offered_subprotocol(&headers).is_empty());
        headers.insert("sec-websocket-protocol", "graphql-ws, mqtt");
        let accepted = first_offered_subprotocol(&headers);
        assert_eq!(
            accepted.get("sec-websocket-protocol").unwrap(),
            "graphql-ws"
        );
    }

    #[test]
    fn websocket_script_action_maps_to_message() {
        let text = ws_action_to_message(&WsFrameAction {
            opcode: 0x1,
            payload: "hello".to_string(),
            delay_ms: 0,
        });
        assert!(matches!(text, Message::Text(t) if t == "hello"));

        let binary = ws_action_to_message(&WsFrameAction {
            opcode: 0x2,
            payload: "bin".to_string(),
            delay_ms: 0,
        });
        assert!(matches!(binary, Message::Binary(bytes) if bytes.as_ref() == b"bin"));
    }
}
