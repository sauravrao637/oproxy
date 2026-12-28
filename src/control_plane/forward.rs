use axum::{extract::State, response::IntoResponse};
use base64::Engine as _;
use futures_util::{SinkExt, StreamExt};
use std::collections::HashMap;
use std::sync::Arc;
use tokio_tungstenite::tungstenite::{
    client::IntoClientRequest,
    protocol::{CloseFrame, Message},
};

use crate::AppState;
use crate::core::decompression::decoded_response_body;
use crate::core::engine::{
    MiddlewareOutcome, UpstreamBody, is_binary_content_type, protocol_label,
};
use crate::core::forward::{
    ApplicationProtocol, BodyMode, ProtocolContext, WireProtocol, encode_grpc_frame,
};
use crate::middleware::plugins::dns_override::overridden;
use crate::middleware::plugins::grpc_inspector::{
    GrpcFrameSplitter, GrpcInspectorMiddleware, grpc_result,
};
use crate::middleware::{RequestContext, ResponseContext, header_value};
use crate::security::{AdminEgressPolicy, enforce_admin_egress_policy};
use crate::session::{InspectionMetrics, SessionSource, WsDirection, WsFrame};
use crate::transport::websocket::open_websocket;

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
    pub(super) headers: HashMap<String, String>,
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
    headers: HashMap<String, String>,
    body: String,
    is_binary: bool,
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
    headers: HashMap<String, String>,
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
    request: tokio_tungstenite::tungstenite::http::Request<()>,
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

pub(super) async fn forward_http_exchange(
    state: &Arc<AppState>,
    req: ForwardReq,
) -> Result<ForwardResp, ForwardFailure> {
    let method = match reqwest::Method::from_bytes(req.method.as_bytes()) {
        Ok(m) => m,
        Err(_) => {
            return Err(ForwardFailure::BadRequest(format!(
                "Invalid HTTP method: {}",
                req.method
            )));
        }
    };
    let url_parsed = match reqwest::Url::parse(&req.url) {
        Ok(u) => u,
        Err(e) => {
            return Err(ForwardFailure::BadRequest(format!("Invalid URL: {e}")));
        }
    };
    if !matches!(url_parsed.scheme(), "http" | "https") {
        return Err(ForwardFailure::BadRequest(format!(
            "Unsupported URL scheme: {}",
            url_parsed.scheme()
        )));
    }
    if let Err(e) =
        enforce_admin_egress_policy(&url_parsed, AdminEgressPolicy::from_config(&state.config))
            .await
    {
        return Err(ForwardFailure::EgressBlocked(e));
    }

    let request_body = crate::middleware::body::decode(
        req.body.clone().unwrap_or_default(),
        req.body_encoding.as_deref(),
    )
    .map_err(ForwardFailure::BadRequest)?;

    let session_id = uuid::Uuid::new_v4().to_string();
    let is_grpc = req.kind == ForwardKind::Grpc;
    let body_bytes = if is_grpc && !is_grpc_framed(&request_body) {
        encode_grpc_frame(false, &request_body)
    } else {
        request_body.to_vec()
    };
    let host = match (url_parsed.host_str(), url_parsed.port()) {
        (Some(host), Some(port)) => format!("{host}:{port}"),
        (Some(host), None) => host.to_string(),
        (None, _) => String::new(),
    };
    let display_uri = req.url.clone();

    // Record request in session manager
    let protocol_context = protocol_context_for_kind(req.kind, url_parsed.scheme(), None);
    let mut req_ctx = RequestContext {
        method: if is_grpc {
            "POST".to_string()
        } else {
            req.method.clone()
        },
        uri: display_uri.clone(),
        host: host.clone(),
        headers: req.headers.clone().into(),
        body: bytes::Bytes::from(body_bytes.clone()),
        downstream_protocol: Some(protocol_context.downstream.label().to_string()),
        protocol_context: Some(protocol_context),
        // Pre-set so InspectionMiddleware's chain step (see CLAUDE.md's
        // middleware order) no-ops instead of creating a second, duplicate
        // session when apply_proxy_rules routes this through
        // execute_request_middleware below - Compose does its own recording
        // via record_request_with_source, same as before.
        session_id: Some(session_id.clone()),
        // Seed the real scheme+host the same way MITM'd HTTPS traffic does
        // for real proxy requests (destination: mitm_destination in
        // handle_request_with_destination). prepare_upstream()'s target_url()
        // falls back to a hardcoded `http://` when destination is None - correct
        // for real proxy traffic (destination is always populated by the time
        // it gets there), but would silently downgrade an `https://` Compose
        // request to plain HTTP if left unset. DNS override/Map Remote
        // middleware below still overrides this when a rule actually matches.
        destination: if req.apply_proxy_rules {
            Some(format!("{}://{host}", url_parsed.scheme()))
        } else {
            None
        },
        ..Default::default()
    };
    state
        .api_handler
        .session_manager
        .record_request_with_source(
            session_id.clone(),
            req_ctx.clone(),
            SessionSource::AdminForward,
        );
    if req.note.is_some() || req.tags.is_some() {
        state
            .api_handler
            .session_manager
            .annotate(&session_id, req.note.clone(), req.tags.clone())
            .await;
    }
    if is_grpc {
        let call = GrpcInspectorMiddleware::describe_call(&display_uri, &body_bytes);
        state
            .api_handler
            .session_manager
            .update_inspector_data(&session_id, call.into());
    }

    // Run request middleware before resolving the destination unless the caller
    // opts out. A short circuit here (Access Control block,
    // Map Local/Mock serving a canned response, Capture Filter, etc.) is
    // converted into a Compose response instead of continuing to a real
    // network call - scoped to request-side resolution only; Compose keeps
    // its own response handling/timing/session-recording as before.
    if req.apply_proxy_rules {
        let method_str = req_ctx.method.clone();
        if let crate::core::engine::MiddlewareOutcome::ShortCircuit(response) = state
            .proxy_engine
            .execute_request_middleware(
                &mut req_ctx,
                crate::core::engine::RequestMetadata {
                    uri: &display_uri,
                    host: &host,
                    method: &method_str,
                },
            )
            .await
        {
            return Ok(short_circuit_to_forward_resp(
                state,
                &session_id,
                display_uri,
                req_ctx.body.len(),
                *response,
            )
            .await);
        }
    }

    // Send what the chain above left in req_ctx: rules, scripts and breakpoints
    // may have changed any part of it. Without them, send the request as given.
    let request_size_bytes = req_ctx.body.len();
    let (client, method, send_url, send_headers) = if req.apply_proxy_rules {
        match state.proxy_engine.prepare_upstream(&mut req_ctx).await {
            Ok(upstream) => {
                // Re-check the admin egress policy against the *resolved*
                // destination, not just the original URL - otherwise a DNS
                // override/Map Remote rule could redirect this
                // admin-initiated request into a private network that the
                // check above already decided to block for the literal URL.
                // Only actually restrictive when allow_remote_admin is on
                // without allow_private_admin_egress (AdminEgressPolicy::
                // from_config) - a no-op otherwise, same as the check above.
                if let Ok(mut resolved) = reqwest::Url::parse(&upstream.url)
                    && upstream
                        .address
                        .is_none_or(|address| resolved.set_ip_host(address).is_ok())
                    && let Err(e) = enforce_admin_egress_policy(
                        &resolved,
                        AdminEgressPolicy::from_config(&state.config),
                    )
                    .await
                {
                    return Err(ForwardFailure::EgressBlocked(e));
                }
                let client = state.proxy_engine.clients_for(&upstream).await.timed;
                (
                    client,
                    upstream.method,
                    upstream.url,
                    Some(upstream.headers),
                )
            }
            Err(resp) => {
                return Ok(short_circuit_to_forward_resp(
                    state,
                    &session_id,
                    display_uri,
                    request_size_bytes,
                    *resp,
                )
                .await);
            }
        }
    } else {
        let method = if is_grpc {
            reqwest::Method::POST
        } else {
            method
        };
        let client = state.proxy_engine.http_client().await;
        (client, method, req.url.clone(), None)
    };

    let mut builder = client.request(method, &send_url);
    if let Some(headers) = send_headers {
        builder = builder.headers(headers);
    } else {
        for (k, v) in &req.headers {
            builder = builder.header(k, v);
        }
    }
    if is_grpc
        && !req
            .headers
            .keys()
            .any(|k| k.eq_ignore_ascii_case("content-type"))
    {
        builder = builder.header("content-type", "application/grpc+proto");
    }
    if is_grpc && !req.headers.keys().any(|k| k.eq_ignore_ascii_case("te")) {
        // Servers reject calls from clients that do not announce this.
        builder = builder.header("te", "trailers");
    }
    if is_grpc || !req_ctx.body.is_empty() {
        builder = builder.body(req_ctx.body.clone());
    }

    let t0 = std::time::Instant::now();
    let answer = async {
        let head = builder.send().await?;
        let ttfb_ms = t0.elapsed().as_millis() as u64;
        let head_only = (head.status(), head.version(), head.headers().clone());
        let (body, trailers) = UpstreamBody::new(head).collect().await?;
        Ok::<_, reqwest::Error>((head_only, ttfb_ms, body, trailers))
    };
    match answer.await {
        Ok(((status, version, headers), ttfb_ms, bytes, trailers)) => {
            let upstream_protocol = protocol_label(version).to_string();
            let final_protocol = protocol_context_for_kind(
                req.kind,
                url_parsed.scheme(),
                Some(protocol_from_label(&upstream_protocol)),
            );
            let mut res_ctx = ResponseContext {
                status: status.as_u16(),
                body: bytes,
                trailers,
                request_uri: display_uri,
                request_host: host,
                request_method: req.method.clone(),
                session_id: Some(session_id.clone()),
                ttfb_ms,
                body_ms: t0.elapsed().as_millis() as u64 - ttfb_ms,
                protocol: Some(upstream_protocol),
                protocol_context: Some(final_protocol.clone()),
                // Recorded below, once the rules have changed it.
                terminal_recording_pending: true,
                ..Default::default()
            };
            for (name, value) in &headers {
                let value = value.to_str().unwrap_or("");
                res_ctx.headers.append(name.as_str(), value);
            }
            let sessions = &state.api_handler.session_manager;
            if req.apply_proxy_rules {
                let engine = &state.proxy_engine;
                res_ctx.extend_flow(req_ctx.take_flow());
                res_ctx.body = decoded_response_body(
                    &mut res_ctx.headers,
                    &res_ctx.body,
                    state.proxy_engine.max_body_bytes(),
                );
                if let MiddlewareOutcome::ShortCircuit(response) =
                    engine.finish_response(&mut res_ctx, &req_ctx).await
                {
                    return Ok(short_circuit_to_forward_resp(
                        state,
                        &session_id,
                        res_ctx.request_uri,
                        request_size_bytes,
                        *response,
                    )
                    .await);
                }
            } else if is_grpc {
                for message in GrpcInspectorMiddleware::messages_in("response", &res_ctx.body) {
                    sessions.append_grpc_message(&session_id, message);
                }
                let result = grpc_result(&res_ctx.headers, &res_ctx.trailers);
                sessions.record_grpc_status(&session_id, result);
            }
            // Compose has no separate place for trailers.
            for (name, value) in std::mem::take(&mut res_ctx.trailers) {
                res_ctx.headers.insert(name, value);
            }

            let metrics = crate::session::InspectionMetrics {
                latency_ms: t0.elapsed().as_millis() as u64,
                request_size_bytes,
                response_size_bytes: res_ctx.body.len(),
                status_code: res_ctx.status,
                ttfb_ms,
                body_ms: res_ctx.body_ms,
                protocol: res_ctx.protocol.clone(),
                ..Default::default()
            };
            sessions.record_response_with_metrics(session_id.clone(), res_ctx.clone(), metrics);
            if !res_ctx.tags.is_empty() {
                let mut tags = req.tags.unwrap_or_default();
                tags.append(&mut res_ctx.tags);
                sessions.annotate(&session_id, None, Some(tags)).await;
            }

            let status = res_ctx.status;
            let content_type = header_value(&res_ctx.headers, "content-type").unwrap_or_default();
            let (body, is_binary) = if is_binary_content_type(&content_type) {
                let encoded = base64::engine::general_purpose::STANDARD.encode(&res_ctx.body);
                (encoded, true)
            } else {
                (String::from_utf8_lossy(&res_ctx.body).into_owned(), false)
            };
            let status_text = reqwest::StatusCode::from_u16(status)
                .ok()
                .and_then(|s| s.canonical_reason())
                .unwrap_or("")
                .to_string();
            Ok(ForwardResp {
                status,
                status_text,
                headers: res_ctx.headers.into(),
                body,
                is_binary,
                session_id,
                protocol: Some(protocol_response(final_protocol)),
            })
        }
        Err(e) => {
            let res_ctx = ResponseContext {
                status: 502,
                body: bytes::Bytes::from(e.to_string()),
                request_uri: display_uri,
                session_id: Some(session_id.clone()),
                protocol_context: Some(protocol_context_for_kind(
                    req.kind,
                    url_parsed.scheme(),
                    None,
                )),
                ..Default::default()
            };
            let metrics = crate::session::InspectionMetrics {
                latency_ms: t0.elapsed().as_millis() as u64,
                request_size_bytes,
                response_size_bytes: e.to_string().len(),
                status_code: 502,
                ttfb_ms: t0.elapsed().as_millis() as u64,
                body_ms: 0,
                ..Default::default()
            };
            state
                .api_handler
                .session_manager
                .record_response_with_metrics(session_id.clone(), res_ctx, metrics);
            Err(ForwardFailure::Upstream(e.to_string()))
        }
    }
}

/// Convert a request-middleware short-circuit `Response` from
/// `execute_request_middleware`/`prepare_upstream` (Access Control block,
/// Map Local/Mock serving a canned response, "proxy loop detected", etc.)
/// into a `ForwardResp`, recording it as the response side of the Compose
/// session exactly like a real network response would be - so a rule that
/// would block/mock real proxy traffic is visibly reflected in Compose too,
/// not silently skipped.
async fn short_circuit_to_forward_resp(
    state: &Arc<AppState>,
    session_id: &str,
    display_uri: String,
    request_size_bytes: usize,
    response: axum::response::Response,
) -> ForwardResp {
    let status = response.status().as_u16();
    let mut res_headers: HashMap<String, String> = HashMap::new();
    for (k, v) in response.headers() {
        res_headers.insert(k.to_string(), v.to_str().unwrap_or("").to_string());
    }
    let content_type = res_headers.get("content-type").cloned().unwrap_or_default();
    let bytes = axum::body::to_bytes(response.into_body(), state.proxy_engine.max_body_bytes())
        .await
        .unwrap_or_default();
    let (body, is_binary) = if is_binary_content_type(&content_type) {
        (
            base64::engine::general_purpose::STANDARD.encode(&bytes),
            true,
        )
    } else {
        (String::from_utf8_lossy(&bytes).to_string(), false)
    };

    let res_ctx = ResponseContext {
        status,
        headers: res_headers.clone().into(),
        body: bytes.clone(),
        request_uri: display_uri,
        session_id: Some(session_id.to_string()),
        ..Default::default()
    };
    let metrics = crate::session::InspectionMetrics {
        request_size_bytes,
        response_size_bytes: bytes.len(),
        status_code: status,
        ..Default::default()
    };
    state
        .api_handler
        .session_manager
        .record_response_with_metrics(session_id.to_string(), res_ctx, metrics);

    let status_text = reqwest::StatusCode::from_u16(status)
        .ok()
        .and_then(|s| s.canonical_reason())
        .unwrap_or("")
        .to_string();
    ForwardResp {
        status,
        status_text,
        headers: res_headers,
        body,
        is_binary,
        session_id: session_id.to_string(),
        protocol: None,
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
        request,
        session_id,
        url,
        frames,
        protocol,
    } = prepared;
    let started = std::time::Instant::now();
    let mut ws = open_websocket(request, &state.dns_overrides)
        .await
        .map_err(|error| {
            record_ws_failure(state, session_id.clone(), &url, started, error.to_string())
        })?
        .0;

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
        headers: headers.clone().into(),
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

    let mut request = match req.url.as_str().into_client_request() {
        Ok(r) => r,
        Err(e) => {
            return Err(ForwardWsFailure::BadRequest(e.to_string()));
        }
    };
    for (name, value) in req.headers {
        if is_ws_forward_header(&name)
            && let (Ok(name), Ok(value)) = (
                axum::http::HeaderName::from_bytes(name.as_bytes()),
                axum::http::HeaderValue::from_str(&value),
            )
        {
            request.headers_mut().insert(name, value);
        }
    }

    Ok(PreparedWebSocketForward {
        request,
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
    ws: &mut tokio_tungstenite::WebSocketStream<
        tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>,
    >,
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
    state
        .api_handler
        .session_manager
        .record_response_with_metrics(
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
    state
        .api_handler
        .session_manager
        .record_response_with_metrics(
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

fn protocol_context_for_kind(
    kind: ForwardKind,
    scheme: &str,
    upstream: Option<WireProtocol>,
) -> ProtocolContext {
    match kind {
        ForwardKind::Http => ProtocolContext {
            downstream: WireProtocol::Http1,
            upstream,
            application: ApplicationProtocol::Http,
            body_mode: BodyMode::Full,
            scheme: scheme.to_string(),
            connection_id: None,
            stream_id: None,
        },
        ForwardKind::Http2 => ProtocolContext {
            downstream: WireProtocol::Http2,
            upstream,
            application: ApplicationProtocol::Http,
            body_mode: BodyMode::Full,
            scheme: scheme.to_string(),
            connection_id: None,
            stream_id: None,
        },
        ForwardKind::Http3 => ProtocolContext {
            downstream: WireProtocol::Http3,
            upstream,
            application: ApplicationProtocol::Http,
            body_mode: BodyMode::Full,
            scheme: scheme.to_string(),
            connection_id: None,
            stream_id: None,
        },
        ForwardKind::Grpc => ProtocolContext {
            downstream: WireProtocol::Http2,
            upstream,
            application: ApplicationProtocol::Grpc,
            body_mode: BodyMode::StreamMessages,
            scheme: scheme.to_string(),
            connection_id: None,
            stream_id: None,
        },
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

fn is_ws_forward_header(name: &str) -> bool {
    !matches!(
        name.to_ascii_lowercase().as_str(),
        "host"
            | "connection"
            | "upgrade"
            | "sec-websocket-key"
            | "sec-websocket-version"
            | "sec-websocket-accept"
            | "content-length"
    )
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
    fn websocket_forward_header_filter_blocks_handshake_headers() {
        assert!(!is_ws_forward_header("Connection"));
        assert!(!is_ws_forward_header("sec-websocket-key"));
        assert!(!is_ws_forward_header("content-length"));
        assert!(is_ws_forward_header("authorization"));
        assert!(is_ws_forward_header("x-trace-id"));
    }

    #[test]
    fn grpc_protocol_response_uses_stream_message_body_mode() {
        let response = protocol_response(protocol_context_for_kind(
            ForwardKind::Grpc,
            "https",
            Some(WireProtocol::Http2),
        ));

        assert_eq!(response.downstream, "HTTP/2");
        assert_eq!(response.upstream.as_deref(), Some("HTTP/2"));
        assert_eq!(response.application, "grpc");
        assert_eq!(response.body_mode, "stream_messages");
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
