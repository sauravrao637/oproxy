use axum::http::{HeaderName, HeaderValue};
use axum::{extract::State, response::IntoResponse};
use base64::Engine as _;
use futures_util::{SinkExt, StreamExt};
use std::collections::HashMap;
use std::sync::Arc;
use tokio_tungstenite::tungstenite::protocol::{CloseFrame, Message};

use crate::AppState;
use crate::core::engine::{
    Ended, InFlight, NotOpened, PreparedUpstream, RequestBody, UpstreamWebSocket,
};
use crate::core::forward::{
    ApplicationProtocol, BodyMode, ProtocolContext, WireProtocol, encode_grpc_frame,
};
use crate::middleware::plugins::dns_override::overridden;
use crate::middleware::plugins::grpc_inspector::{
    GrpcFrameSplitter, GrpcInspectorMiddleware, grpc_result,
};
use crate::middleware::{HeaderMap, RequestContext, ResponseContext, body, is_grpc};
use crate::redaction::loggable_url;
use crate::security::{AdminEgressPolicy, enforce_admin_egress_policy};
use crate::session::{InspectionMetrics, SessionSource, WsDirection, WsFrame};

use super::admin_egress_policy_response;

/// How long the Compose WebSocket forwarder waits for the next server frame
/// before considering the exchange complete.
const WS_FORWARD_REPLY_TIMEOUT: std::time::Duration = std::time::Duration::from_millis(1500);
/// Cap on server frames collected by the Compose WebSocket forwarder; keeps a
/// chatty upstream from holding the admin request open indefinitely.
const WS_FORWARD_MAX_SERVER_FRAMES: usize = 10;

#[derive(serde::Deserialize)]
pub(super) struct ForwardReq {
    #[serde(default)]
    pub(super) kind: ForwardKind,
    pub(super) method: String,
    pub(super) url: String,
    #[serde(default)]
    pub(super) headers: HeaderMap,
    #[serde(default)]
    pub(super) body: Option<String>,
    /// `base64` when `body` holds binary data, as in recorded sessions.
    #[serde(default)]
    pub(super) body_encoding: Option<String>,
    #[serde(default)]
    pub(super) note: Option<String>,
    #[serde(default)]
    pub(super) tags: Option<Vec<String>>,
    /// When true, route the send through the same request middleware chain
    /// (DNS override, Map Remote, Map Local, Mock, Access Control,
    /// Capture Filter, Rewrite, Breakpoint), so a rule that works for
    /// proxied traffic also works when replaying/testing via Compose. Set to
    /// false to send exactly to the literal URL, bypassing all of that -
    /// e.g. to deliberately check what the real upstream returns without a
    /// Map Local/Mock rule intercepting it.
    #[serde(default = "default_true")]
    pub(super) apply_proxy_rules: bool,
}

fn default_true() -> bool {
    true
}

#[derive(Debug, Clone, Copy, Default, serde::Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub(super) enum ForwardKind {
    #[default]
    Http,
    Http2,
    Http3,
    Grpc,
}

#[derive(serde::Serialize)]
pub(super) struct ForwardResp {
    status: u16,
    status_text: String,
    headers: HeaderMap,
    body: String,
    /// `base64` when text would not hold every byte of `body`.
    #[serde(skip_serializing_if = "Option::is_none")]
    body_encoding: Option<String>,
    /// Bytes in the body.
    size: usize,
    session_id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    protocol: Option<ForwardProtocolResp>,
}

#[derive(Debug)]
pub(super) enum ForwardFailure {
    BadRequest(String),
    EgressBlocked(String),
    Upstream(String),
}

#[derive(serde::Serialize)]
struct ForwardProtocolResp {
    downstream: String,
    upstream: Option<String>,
    application: String,
    body_mode: String,
}

#[derive(serde::Deserialize)]
pub(super) struct ForwardWsReq {
    url: String,
    #[serde(default)]
    headers: HeaderMap,
    #[serde(default)]
    frames: Vec<ForwardWsFrameReq>,
    #[serde(default)]
    note: Option<String>,
    #[serde(default)]
    tags: Option<Vec<String>>,
}

#[derive(serde::Deserialize)]
struct ForwardWsFrameReq {
    #[serde(default = "default_ws_opcode")]
    opcode: String,
    #[serde(default)]
    payload: String,
}

fn default_ws_opcode() -> String {
    "text".to_string()
}

#[derive(serde::Serialize)]
pub(super) struct ForwardWsResp {
    status: u16,
    status_text: String,
    session_id: String,
    frames: Vec<ForwardWsFrameResp>,
    #[serde(skip_serializing_if = "Option::is_none")]
    protocol: Option<ForwardProtocolResp>,
}

/// Why a WebSocket forward failed, so each caller (axum handler, assistant
/// executor) can map it to its own response shape.
#[derive(Debug)]
pub(super) enum ForwardWsFailure {
    /// Malformed request (bad URL/scheme). No session was recorded.
    BadRequest(String),
    /// Blocked by the admin egress policy. No session was recorded.
    EgressBlocked(String),
    /// Connection/upstream failure; a 502 response has already been recorded
    /// onto the session.
    Upstream { session_id: String, error: String },
}

#[derive(serde::Serialize)]
struct ForwardWsFrameResp {
    direction: String,
    opcode: String,
    payload: Option<String>,
    payload_len: usize,
}

struct ForwardFrameCollector<'a> {
    state: &'a Arc<AppState>,
    session_id: &'a str,
    frames: Vec<ForwardWsFrameResp>,
    server_frames: usize,
}

struct PreparedWebSocketForward {
    headers: HeaderMap,
    session_id: String,
    url: String,
    frames: Vec<ForwardWsFrameReq>,
    protocol: ProtocolContext,
}

impl<'a> ForwardFrameCollector<'a> {
    fn new(state: &'a Arc<AppState>, session_id: &'a str) -> Self {
        Self {
            state,
            session_id,
            frames: Vec::new(),
            server_frames: 0,
        }
    }

    fn record(&mut self, direction: WsDirection, message: &Message) {
        if direction == WsDirection::ServerToClient {
            self.server_frames += 1;
        }
        record_ws_message(
            self.state,
            self.session_id,
            direction,
            message,
            &mut self.frames,
        );
    }

    fn reached_server_limit(&self) -> bool {
        self.server_frames >= WS_FORWARD_MAX_SERVER_FRAMES
    }
}

pub(super) async fn forward_request(
    State(state): State<Arc<AppState>>,
    axum::Json(req): axum::Json<ForwardReq>,
) -> impl IntoResponse {
    match forward_http_exchange(&state, req).await {
        Ok(response) => axum::Json(response).into_response(),
        Err(ForwardFailure::BadRequest(error)) => (
            axum::http::StatusCode::BAD_REQUEST,
            axum::Json(serde_json::json!({ "error": error })),
        )
            .into_response(),
        Err(ForwardFailure::EgressBlocked(error)) => admin_egress_policy_response(error),
        Err(ForwardFailure::Upstream(error)) => {
            (axum::http::StatusCode::BAD_GATEWAY, error).into_response()
        }
    }
}

/// Sends a request for the user and waits for the whole reply.
pub(super) async fn forward_http_exchange(
    state: &Arc<AppState>,
    req: ForwardReq,
) -> Result<ForwardResp, ForwardFailure> {
    check_headers(&req.headers).map_err(ForwardFailure::BadRequest)?;
    let body = body::decode(
        req.body.clone().unwrap_or_default(),
        req.body_encoding.as_deref(),
    )
    .map_err(ForwardFailure::BadRequest)?;
    send_for_user(state, req, body, SessionSource::AdminForward).await
}

/// Refuses headers that cannot be sent, rather than leaving them out.
fn check_headers(headers: &HeaderMap) -> Result<(), String> {
    for (name, value) in headers {
        if HeaderName::from_bytes(name.as_bytes()).is_err() {
            return Err(format!("“{name}” is not a valid header name"));
        }
        if HeaderValue::from_bytes(value.as_bytes()).is_err() {
            return Err(format!("The value of the header {name} is not valid"));
        }
    }
    Ok(())
}

/// Sends every recorded request again, to where it went and as it was sent.
pub(super) async fn replay_sessions(state: &Arc<AppState>) {
    let sessions = state.api_handler.session_manager.get_all_sessions();
    let recorded = sessions
        .into_iter()
        .filter(|session| session.source != SessionSource::Playback);
    for session in recorded {
        let request = session.request;
        let url = request.uri.clone();
        let kind = if is_grpc(&request.headers) {
            ForwardKind::Grpc
        } else {
            ForwardKind::Http
        };
        let again = ForwardReq {
            kind,
            method: request.method,
            url: request.uri,
            headers: request.headers,
            body: None,
            body_encoding: None,
            note: None,
            tags: Some(vec!["replay".to_string()]),
            // They have changed this request already.
            apply_proxy_rules: false,
        };
        let sent = send_for_user(state, again, request.body, SessionSource::Playback).await;
        if let Err(error) = sent {
            tracing::warn!(url = %loggable_url(&url), ?error, "Replay failed");
        }
    }
}

async fn send_for_user(
    state: &Arc<AppState>,
    req: ForwardReq,
    body: bytes::Bytes,
    source: SessionSource,
) -> Result<ForwardResp, ForwardFailure> {
    if let Err(error) = reqwest::Method::from_bytes(req.method.as_bytes()) {
        let message = format!("Invalid HTTP method: {} ({error})", req.method);
        return Err(ForwardFailure::BadRequest(message));
    }
    let url = reqwest::Url::parse(&req.url)
        .map_err(|error| ForwardFailure::BadRequest(format!("Invalid URL: {error}")))?;
    if !matches!(url.scheme(), "http" | "https") {
        let message = format!("Unsupported URL scheme: {}", url.scheme());
        return Err(ForwardFailure::BadRequest(message));
    }
    enforce_admin_egress_policy(&url, AdminEgressPolicy::from_config(&state.config))
        .await
        .map_err(ForwardFailure::EgressBlocked)?;

    let applies_rules = req.apply_proxy_rules;
    let session_id = uuid::Uuid::new_v4().to_string();
    let mut request = request_to_send(&req, &url, body);
    let protocol = protocol_of(req.kind, url.scheme(), &request);
    request.session_id = Some(session_id.clone());
    request.downstream_protocol = Some(protocol.downstream.label().to_string());
    request.protocol_context = Some(protocol.clone());

    let sessions = &state.api_handler.session_manager;
    sessions.record_request_with_source(session_id.clone(), request.clone(), source);
    if req.note.is_some() || req.tags.is_some() {
        sessions.annotate(&session_id, req.note, req.tags).await;
    }
    let shows_call = req.kind == ForwardKind::Grpc && !applies_rules;
    if shows_call {
        // Otherwise the inspector among the rules does this.
        let call = GrpcInspectorMiddleware::describe_call(&request.uri, &request.body);
        sessions.update_inspector_data(&session_id, call.into());
    }

    let mut exchange = InFlight::new(request, std::time::Instant::now());
    if !applies_rules {
        exchange = exchange.without_rules();
    }
    let mut response = match whole_reply(state, &mut exchange).await {
        Ok(response) => response,
        Err(NoReply::Blocked(reason)) => return Err(ForwardFailure::EgressBlocked(reason)),
        Err(NoReply::Ended(Ended::Failed(error))) => return Err(ForwardFailure::Upstream(error)),
        Err(NoReply::Ended(Ended::Answered(response))) => {
            let (head, body) = response.into_parts();
            let limit = state.proxy_engine.max_body_bytes();
            let body = axum::body::to_bytes(body, limit).await.unwrap_or_default();
            let headers = HeaderMap::from(&head.headers);
            let status = head.status.as_u16();
            return Ok(ForwardResp::new(session_id, status, headers, body, None));
        }
    };

    if shows_call {
        for message in GrpcInspectorMiddleware::messages_in("response", &response.body) {
            sessions.append_grpc_message(&session_id, message);
        }
        let result = grpc_result(&response.headers, &response.trailers);
        sessions.record_grpc_status(&session_id, result);
    }
    // Compose has no separate place for trailers.
    for (name, value) in std::mem::take(&mut response.trailers) {
        response.headers.insert(name, value);
    }
    let protocol = ProtocolContext {
        upstream: response.protocol.as_deref().map(protocol_from_label),
        ..protocol
    };
    response.protocol_context = Some(protocol.clone());
    let engine = &state.proxy_engine;
    engine.record_reply(&mut exchange, &mut response).await;
    Ok(ForwardResp::new(
        session_id,
        response.status,
        response.headers,
        response.body,
        Some(protocol_response(protocol)),
    ))
}

fn request_to_send(req: &ForwardReq, url: &reqwest::Url, body: bytes::Bytes) -> RequestContext {
    let host = match (url.host_str(), url.port()) {
        (Some(host), Some(port)) => format!("{host}:{port}"),
        (Some(host), None) => host.to_string(),
        (None, _) => String::new(),
    };
    let mut request = RequestContext {
        method: req.method.clone(),
        uri: req.url.clone(),
        headers: req.headers.clone(),
        // Keeps the scheme, which the host alone does not tell.
        destination: Some(format!("{}://{host}", url.scheme())),
        host,
        body,
        ..Default::default()
    };
    if req.kind == ForwardKind::Grpc {
        request.method = "POST".to_string();
        if !is_grpc_framed(&request.body) {
            request.body = encode_grpc_frame(false, &request.body).into();
        }
        // Servers reject calls from clients that do not announce these.
        for (name, value) in [
            ("content-type", "application/grpc+proto"),
            ("te", "trailers"),
        ] {
            if !request.headers.contains_key(name) {
                request.headers.insert(name, value);
            }
        }
    }
    request
}

/// Why a request for the user got no reply from its server.
enum NoReply {
    /// The egress policy does not allow the server.
    Blocked(String),
    Ended(Ended),
}

impl From<Ended> for NoReply {
    fn from(ended: Ended) -> Self {
        Self::Ended(ended)
    }
}

/// Takes the request through the same steps as proxied traffic.
async fn whole_reply(
    state: &Arc<AppState>,
    exchange: &mut InFlight,
) -> Result<ResponseContext, NoReply> {
    let engine = &state.proxy_engine;
    engine.apply_request_rules(exchange).await?;
    let patience = engine.limited_patience().await;
    let upstream = if exchange.applies_rules {
        let upstream = engine.prepare_upstream(exchange, patience).await?;
        // Rules and DNS overrides may have led somewhere that is not allowed.
        if let Ok(mut url) = reqwest::Url::parse(&upstream.url)
            && upstream
                .instead
                .as_ref()
                .is_none_or(|instead| url.set_ip_host(instead.address).is_ok())
        {
            let policy = AdminEgressPolicy::from_config(&state.config);
            if let Err(reason) = enforce_admin_egress_policy(&url, policy).await {
                exchange.refuse(&reason);
                return Err(NoReply::Blocked(reason));
            }
        }
        upstream
    } else {
        PreparedUpstream::as_given(&exchange.request)?
    };
    let nobody = Default::default();
    let reply = engine
        .send(exchange, upstream, RequestBody::Held, &nobody, patience)
        .await?;
    let (response, _) = engine.receive_whole(exchange, reply).await?;
    Ok(response)
}

impl ForwardResp {
    fn new(
        session_id: String,
        status: u16,
        headers: HeaderMap,
        body: bytes::Bytes,
        protocol: Option<ForwardProtocolResp>,
    ) -> Self {
        let size = body.len();
        let (body, body_encoding) = body::encode(&body, &headers);
        let known = axum::http::StatusCode::from_u16(status).ok();
        let status_text = known.and_then(|status| status.canonical_reason());
        Self {
            status,
            status_text: status_text.unwrap_or_default().to_string(),
            headers,
            body,
            body_encoding,
            size,
            session_id,
            protocol,
        }
    }
}

pub(super) async fn forward_websocket(
    State(state): State<Arc<AppState>>,
    axum::Json(req): axum::Json<ForwardWsReq>,
) -> impl IntoResponse {
    match forward_websocket_exchange(&state, req).await {
        Ok(resp) => axum::Json(resp).into_response(),
        Err(ForwardWsFailure::BadRequest(error)) => (
            axum::http::StatusCode::BAD_REQUEST,
            axum::Json(serde_json::json!({ "error": error })),
        )
            .into_response(),
        Err(ForwardWsFailure::EgressBlocked(error)) => admin_egress_policy_response(error),
        Err(ForwardWsFailure::Upstream { session_id, error }) => (
            axum::http::StatusCode::BAD_GATEWAY,
            axum::Json(serde_json::json!({ "error": error, "session_id": session_id })),
        )
            .into_response(),
    }
}

/// Connects to an upstream WebSocket, sends the scripted frames, collects up to
/// [`WS_FORWARD_MAX_SERVER_FRAMES`] replies, and records everything as an
/// admin-forward session. Shared by the `/admin/forward/websocket` handler and
/// the assistant action executor so both paths behave identically.
pub(super) async fn forward_websocket_exchange(
    state: &Arc<AppState>,
    req: ForwardWsReq,
) -> Result<ForwardWsResp, ForwardWsFailure> {
    let prepared = prepare_websocket_forward(state, req).await?;
    let PreparedWebSocketForward {
        headers,
        session_id,
        url,
        frames,
        protocol,
    } = prepared;
    let started = std::time::Instant::now();
    let opened = state.proxy_engine.open_websocket(&url, &headers).await;
    let (mut ws, _) = opened.map_err(|error| {
        let error = match error {
            NotOpened::Declined(status, ..) => {
                format!("The server answered {status} and did not open a WebSocket")
            }
            NotOpened::Failed(error) => error,
        };
        record_ws_failure(state, session_id.clone(), &url, started, error)
    })?;

    let mut collector = ForwardFrameCollector::new(state, &session_id);
    for frame in frames {
        let message = websocket_message(frame);
        collector.record(WsDirection::ClientToServer, &message);
        if let Err(error) = ws.send(message).await {
            return Err(record_ws_failure(
                state,
                session_id,
                &url,
                started,
                error.to_string(),
            ));
        }
    }

    collect_websocket_replies(state, &session_id, &url, started, &mut ws, &mut collector).await?;
    let _ = ws.close(None).await;
    record_websocket_success(state, &session_id, &url, started, &protocol);
    let collected_frames = std::mem::take(&mut collector.frames);
    drop(collector);

    Ok(ForwardWsResp {
        status: 101,
        status_text: "Switching Protocols".to_string(),
        session_id,
        frames: collected_frames,
        protocol: Some(protocol_response(protocol)),
    })
}

async fn prepare_websocket_forward(
    state: &Arc<AppState>,
    req: ForwardWsReq,
) -> Result<PreparedWebSocketForward, ForwardWsFailure> {
    let url = reqwest::Url::parse(&req.url)
        .map_err(|e| ForwardWsFailure::BadRequest(format!("Invalid URL: {e}")))?;
    if !matches!(url.scheme(), "ws" | "wss") {
        return Err(ForwardWsFailure::BadRequest(format!(
            "Unsupported WebSocket URL scheme: {}",
            url.scheme()
        )));
    }
    check_headers(&req.headers).map_err(ForwardWsFailure::BadRequest)?;
    let mut policy_url = ws_url_to_http(&url).map_err(ForwardWsFailure::BadRequest)?;
    let host = url.host_str().unwrap_or_default();
    if let Some(address) = overridden(&state.dns_overrides, host).await {
        // Check where the connection really goes.
        let _ = policy_url.set_host(Some(&address));
    }
    enforce_admin_egress_policy(&policy_url, AdminEgressPolicy::from_config(&state.config))
        .await
        .map_err(ForwardWsFailure::EgressBlocked)?;

    let session_id = uuid::Uuid::new_v4().to_string();
    let host = match (url.host_str(), url.port()) {
        (Some(host), Some(port)) => format!("{host}:{port}"),
        (Some(host), None) => host.to_string(),
        (None, _) => String::new(),
    };
    let mut headers = req.headers.clone();
    headers.insert("upgrade".to_string(), "websocket".to_string());
    let proto = ProtocolContext {
        upstream: Some(WireProtocol::WebSocket),
        ..ProtocolContext::websocket(url.scheme()).with_identity(Some(session_id.clone()), Some(1))
    };
    let req_ctx = RequestContext {
        method: "WS".to_string(),
        uri: req.url.clone(),
        host,
        headers: headers.clone(),
        body: bytes::Bytes::new(),
        connection_id: Some(session_id.clone()),
        stream_id: Some(1),
        downstream_protocol: Some("WebSocket".to_string()),
        protocol_context: Some(proto.clone()),
        ..Default::default()
    };
    state
        .api_handler
        .session_manager
        .record_request_with_source(session_id.clone(), req_ctx, SessionSource::AdminForward);
    if req.note.is_some() || req.tags.is_some() {
        state
            .api_handler
            .session_manager
            .annotate(&session_id, req.note.clone(), req.tags.clone())
            .await;
    }

    Ok(PreparedWebSocketForward {
        headers: req.headers,
        session_id,
        url: req.url,
        frames: req.frames,
        protocol: proto,
    })
}

fn websocket_message(frame: ForwardWsFrameReq) -> Message {
    match frame.opcode.as_str() {
        "binary" => Message::Binary(
            base64::engine::general_purpose::STANDARD
                .decode(frame.payload.as_bytes())
                .unwrap_or_else(|_| frame.payload.into_bytes())
                .into(),
        ),
        "ping" => Message::Ping(frame.payload.into_bytes().into()),
        "pong" => Message::Pong(frame.payload.into_bytes().into()),
        "close" => Message::Close(Some(CloseFrame {
            code: tokio_tungstenite::tungstenite::protocol::frame::coding::CloseCode::Normal,
            reason: frame.payload.into(),
        })),
        _ => Message::Text(frame.payload.into()),
    }
}

async fn collect_websocket_replies(
    state: &Arc<AppState>,
    session_id: &str,
    url: &str,
    started: std::time::Instant,
    ws: &mut UpstreamWebSocket,
    collector: &mut ForwardFrameCollector<'_>,
) -> Result<(), ForwardWsFailure> {
    while let Ok(Some(next)) = tokio::time::timeout(WS_FORWARD_REPLY_TIMEOUT, ws.next()).await {
        match next {
            Ok(message) => {
                collector.record(WsDirection::ServerToClient, &message);
                if matches!(message, Message::Close(_)) {
                    break;
                }
            }
            Err(e) => {
                return Err(record_ws_failure(
                    state,
                    session_id.to_string(),
                    url,
                    started,
                    e.to_string(),
                ));
            }
        }
        if collector.reached_server_limit() {
            break;
        }
    }
    Ok(())
}

fn record_websocket_success(
    state: &Arc<AppState>,
    session_id: &str,
    url: &str,
    started: std::time::Instant,
    protocol: &ProtocolContext,
) {
    let response = ResponseContext {
        status: 101,
        headers: HashMap::from([("upgrade".to_string(), "websocket".to_string())]).into(),
        request_uri: url.to_string(),
        session_id: Some(session_id.to_string()),
        protocol: Some("WebSocket".to_string()),
        protocol_context: Some(protocol.clone()),
        ..Default::default()
    };
    state.api_handler.session_manager.record_response(
        session_id.to_string(),
        response,
        InspectionMetrics {
            latency_ms: started.elapsed().as_millis() as u64,
            status_code: 101,
            protocol: Some("WebSocket".to_string()),
            ..Default::default()
        },
    );
}

fn record_ws_failure(
    state: &Arc<AppState>,
    session_id: String,
    request_uri: &str,
    started: std::time::Instant,
    error: String,
) -> ForwardWsFailure {
    let response = ResponseContext {
        status: 502,
        body: bytes::Bytes::from(error.clone()),
        request_uri: request_uri.to_string(),
        session_id: Some(session_id.clone()),
        ..Default::default()
    };
    state.api_handler.session_manager.record_response(
        session_id.clone(),
        response,
        InspectionMetrics {
            latency_ms: started.elapsed().as_millis() as u64,
            status_code: 502,
            response_size_bytes: error.len(),
            ..Default::default()
        },
    );
    ForwardWsFailure::Upstream { session_id, error }
}

/// What rules see of a request, the same as if a client had sent it through the proxy.
fn protocol_of(kind: ForwardKind, scheme: &str, request: &RequestContext) -> ProtocolContext {
    let (application, body_mode) = if kind == ForwardKind::Grpc {
        (ApplicationProtocol::Grpc, BodyMode::StreamMessages)
    } else if request.body.is_empty() {
        (ApplicationProtocol::of(&request.headers), BodyMode::Empty)
    } else {
        let application = ApplicationProtocol::of_request(&request.headers, &request.body);
        (application, BodyMode::Full)
    };
    ProtocolContext {
        downstream: match kind {
            ForwardKind::Http => WireProtocol::Http1,
            ForwardKind::Http2 | ForwardKind::Grpc => WireProtocol::Http2,
            ForwardKind::Http3 => WireProtocol::Http3,
        },
        upstream: None,
        application,
        body_mode,
        scheme: scheme.to_string(),
        connection_id: None,
        stream_id: None,
    }
}

fn protocol_from_label(label: &str) -> WireProtocol {
    match label {
        "HTTP/2" => WireProtocol::Http2,
        "HTTP/3" => WireProtocol::Http3,
        _ => WireProtocol::Http1,
    }
}

fn protocol_response(ctx: ProtocolContext) -> ForwardProtocolResp {
    ForwardProtocolResp {
        downstream: ctx.downstream.label().to_string(),
        upstream: ctx.upstream.map(|p| p.label().to_string()),
        application: ctx.application.match_value().to_string(),
        body_mode: ctx.body_mode.match_value().to_string(),
    }
}

/// Whether the body already consists of whole gRPC frames, as a replayed capture
/// does. A bare protobuf message never starts with 0 or 1, so typed payloads are
/// not mistaken for frames.
fn is_grpc_framed(bytes: &[u8]) -> bool {
    let mut splitter = GrpcFrameSplitter::new();
    !splitter.push(bytes).is_empty() && splitter.is_between_messages()
}

fn ws_url_to_http(url: &reqwest::Url) -> Result<reqwest::Url, String> {
    let mut out = url.clone();
    let scheme = match url.scheme() {
        "ws" => "http",
        "wss" => "https",
        other => return Err(format!("Unsupported WebSocket URL scheme: {other}")),
    };
    out.set_scheme(scheme)
        .map_err(|_| format!("Unable to translate {} URL for egress policy", url.scheme()))?;
    Ok(out)
}

fn record_ws_message(
    state: &Arc<AppState>,
    session_id: &str,
    direction: WsDirection,
    message: &Message,
    frames: &mut Vec<ForwardWsFrameResp>,
) {
    let (opcode, payload_len, payload_text, payload_hex, opcode_label) = match message {
        Message::Text(text) => (
            0x1,
            text.len(),
            Some(text.chars().take(512).collect::<String>()),
            None,
            "text",
        ),
        Message::Binary(data) => {
            let hex = data
                .iter()
                .take(64)
                .map(|b| format!("{b:02x}"))
                .collect::<String>();
            (
                0x2,
                data.len(),
                None,
                if hex.is_empty() { None } else { Some(hex) },
                "binary",
            )
        }
        Message::Ping(data) => (0x9, data.len(), None, None, "ping"),
        Message::Pong(data) => (0xA, data.len(), None, None, "pong"),
        Message::Close(_) => (0x8, 0, None, None, "close"),
        Message::Frame(_) => return,
    };
    let frame = WsFrame {
        timestamp: chrono::Utc::now(),
        direction: direction.clone(),
        opcode,
        payload_len,
        payload_text: payload_text.clone(),
        payload_hex: payload_hex.clone(),
    };
    state
        .api_handler
        .session_manager
        .append_ws_frame(session_id, frame);
    frames.push(ForwardWsFrameResp {
        direction: match direction {
            WsDirection::ClientToServer => "client".to_string(),
            WsDirection::ServerToClient => "server".to_string(),
        },
        opcode: opcode_label.to_string(),
        payload: payload_text.or(payload_hex),
        payload_len,
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn websocket_policy_url_translates_ws_schemes() {
        let ws = reqwest::Url::parse("ws://example.test/socket").unwrap();
        let wss = reqwest::Url::parse("wss://example.test/socket").unwrap();

        assert_eq!(
            ws_url_to_http(&ws).unwrap().as_str(),
            "http://example.test/socket"
        );
        assert_eq!(
            ws_url_to_http(&wss).unwrap().as_str(),
            "https://example.test/socket"
        );
    }

    #[test]
    fn web_socket_messages_are_sent_as_their_kind() {
        let message = |opcode: &str, payload: &str| {
            let frame = serde_json::json!({"opcode": opcode, "payload": payload});
            websocket_message(serde_json::from_value(frame).unwrap())
        };
        assert_eq!(message("text", "hi"), Message::text("hi"));
        assert_eq!(message("binary", "AAH/"), Message::binary(vec![0, 1, 255]));
        assert_eq!(message("ping", "a"), Message::Ping("a".into()));
        assert_eq!(message("pong", "b"), Message::Pong("b".into()));
        let Message::Close(Some(close)) = message("close", "bye") else {
            panic!("not a close message");
        };
        assert_eq!((u16::from(close.code), &close.reason[..]), (1000, "bye"));
    }

    #[test]
    fn grpc_protocol_response_uses_stream_message_body_mode() {
        let response = protocol_response(ProtocolContext {
            upstream: Some(WireProtocol::Http2),
            ..protocol_of(ForwardKind::Grpc, "https", &RequestContext::default())
        });

        assert_eq!(response.downstream, "HTTP/2");
        assert_eq!(response.upstream.as_deref(), Some("HTTP/2"));
        assert_eq!(response.application, "grpc");
        assert_eq!(response.body_mode, "stream_messages");
    }

    #[test]
    fn composed_requests_are_recognised_like_proxied_ones() {
        let seen = |content_type: &str, body: &'static str| {
            let request = RequestContext {
                headers: [("content-type".to_string(), content_type.to_string())]
                    .into_iter()
                    .collect(),
                body: body.into(),
                ..Default::default()
            };
            let protocol = protocol_of(ForwardKind::Http, "http", &request);
            (protocol.application, protocol.body_mode)
        };
        let json = "application/json";
        for (sent, expected) in [
            (
                seen(json, r#"{"a":1}"#),
                (ApplicationProtocol::Json, BodyMode::Full),
            ),
            (
                seen(json, r#"{"query":"{ shop { name } }"}"#),
                (ApplicationProtocol::Graphql, BodyMode::Full),
            ),
            (
                seen("text/plain", ""),
                (ApplicationProtocol::Http, BodyMode::Empty),
            ),
        ] {
            assert_eq!(sent, expected);
        }
    }

    #[test]
    fn replies_keep_every_byte_and_their_size() {
        let reply = |content_type: &str, body: &'static [u8]| {
            let headers = [("content-type".to_string(), content_type.to_string())];
            ForwardResp::new(
                String::new(),
                200,
                headers.into_iter().collect(),
                bytes::Bytes::from_static(body),
                None,
            )
        };
        let text = reply("text/plain", "gr\u{fc}n".as_bytes());
        assert_eq!((text.body.as_str(), text.size), ("gr\u{fc}n", 5));
        assert_eq!(text.body_encoding, None);
        let latin1 = reply("text/plain; charset=iso-8859-1", b"gr\xfcn");
        assert_eq!((latin1.body.as_str(), latin1.size), ("Z3L8bg==", 4));
        assert_eq!(latin1.body_encoding.as_deref(), Some("base64"));
    }

    #[test]
    fn headers_that_cannot_be_sent_are_refused() {
        let check = |name: &str, value: &str| {
            check_headers(
                &[(name.to_string(), value.to_string())]
                    .into_iter()
                    .collect(),
            )
        };
        assert!(check("x-name", "\u{fc}").is_ok());
        assert!(check("bad name", "v").unwrap_err().contains("bad name"));
        assert!(check("x-name", "a\nb").unwrap_err().contains("x-name"));
    }

    #[test]
    fn captured_grpc_bodies_are_not_framed_twice() {
        let message = [0x0a, 0x02, b'h', b'i'];
        let framed = encode_grpc_frame(false, &message);
        assert!(!is_grpc_framed(&message));
        assert!(is_grpc_framed(&framed));
        assert!(is_grpc_framed(&[framed.clone(), framed].concat()));
        assert!(!is_grpc_framed(b""));
    }
}
