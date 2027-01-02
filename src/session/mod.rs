use crate::core::forward::ApplicationProtocol;
use crate::middleware::{
    RequestContext, ResponseContext, header_value,
    plugins::graphql_inspector::GraphQLInspectorMiddleware,
};
use crate::security::ADMIN_TOKEN_HEADER;
use async_trait::async_trait;
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use std::collections::BTreeSet;
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, RwLock, RwLockReadGuard, RwLockWriteGuard};
use tokio::sync::{broadcast, mpsc, oneshot};

use exchanges::{Exchanges, Position};

/// Bound on the in-flight session write queue. Generous enough that normal
/// operation never blocks or drops; only pathological overload (writer task
/// starved) hits the limit, where dropping a record is preferable to unbounded
/// memory growth.
const WRITE_QUEUE_CAPACITY: usize = 8192;

/// How many changes a listener may be behind. One that misses some has to load the
/// whole list again, which is slow while there is a lot of traffic.
const CHANGE_QUEUE_CAPACITY: usize = 4096;

fn read_lock<T>(lock: &RwLock<T>) -> RwLockReadGuard<'_, T> {
    lock.read().unwrap_or_else(|poisoned| {
        tracing::error!("session store read lock was poisoned; recovering protected state");
        poisoned.into_inner()
    })
}

fn write_lock<T>(lock: &RwLock<T>) -> RwLockWriteGuard<'_, T> {
    lock.write().unwrap_or_else(|poisoned| {
        tracing::error!("session store write lock was poisoned; recovering protected state");
        poisoned.into_inner()
    })
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub enum WsDirection {
    ClientToServer,
    ServerToClient,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WsFrame {
    pub timestamp: DateTime<Utc>,
    pub direction: WsDirection,
    pub opcode: u8,
    pub payload_len: usize,
    pub payload_text: Option<String>,
    pub payload_hex: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct InspectionMetrics {
    pub latency_ms: u64,
    pub request_size_bytes: usize,
    pub response_size_bytes: usize,
    pub status_code: u16,
    #[serde(default)]
    pub ttfb_ms: u64,
    #[serde(default)]
    pub body_ms: u64,
    /// DNS resolution time in milliseconds (None when already resolved / not measured).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub dns_ms: Option<u64>,
    /// TCP connect handshake time in milliseconds.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tcp_connect_ms: Option<u64>,
    /// TLS handshake time in milliseconds (None for plain HTTP connections).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tls_ms: Option<u64>,
    /// Negotiated upstream HTTP protocol (e.g. "HTTP/1.1", "HTTP/2", "HTTP/3").
    /// None when not captured (e.g. CONNECT tunnels, synthetic error responses).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub protocol: Option<String>,
    /// How the recorded body was compressed on its way, such as `br`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub content_encoding: Option<String>,
    /// The size of the body while it was compressed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub encoded_size_bytes: Option<usize>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum SessionSource {
    #[default]
    Proxy,
    AdminForward,
    Playback,
    Imported,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct GraphQLInfo {
    pub operation_type: String,
    pub operation_name: Option<String>,
    pub variables: Option<serde_json::Value>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct JwtInfo {
    pub header: serde_json::Value,
    pub claims: serde_json::Value,
    pub expired: bool,
    pub alg_none_warning: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct GrpcField {
    pub field_number: u32,
    pub wire_type: u8,
    pub value: serde_json::Value,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct GrpcMessage {
    pub direction: String,
    pub compressed: bool,
    pub length: u32,
    pub fields: Vec<GrpcField>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum SessionEvent {
    RequestBodyChunk {
        bytes: usize,
        at_ms: u64,
    },
    ResponseBodyChunk {
        bytes: usize,
        at_ms: u64,
    },
    GrpcMessage {
        direction: String,
        message: GrpcMessage,
    },
    WsFrame {
        frame: WsFrame,
    },
    Trailers {
        headers: crate::middleware::HeaderMap,
    },
    BreakpointPaused {
        breakpoint_id: String,
    },
    MockServed {
        rule_id: String,
        behavior: String,
    },
    TunnelOpened,
    TunnelClosed {
        bytes_up: u64,
        bytes_down: u64,
    },
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum FlowRuleKind {
    MapRemote,
    MapLocal,
    Rewrite,
    Mock,
    Breakpoint,
    AccessControl,
    DnsOverride,
    Lua,
    CaptureFilter,
    Throttle,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum FlowTargetSource {
    OriginalHost,
    MapRemote,
    DnsOverride,
    UpstreamProxy,
    MitmConnect,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum FlowShortCircuitReason {
    MockResponse,
    MapLocalFile,
    MapLocalError,
    RewriteRedirect,
    RewriteBlock,
    AccessDenied,
    BreakpointTimeout,
    LuaAbort,
    MiddlewareStop,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum FlowStage {
    RequestMiddleware,
    TargetResolution,
    Forwarding,
    ResponseMiddleware,
    Recording,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum RequestFlowEvent {
    RequestReceived {
        method: String,
        host: String,
        path: String,
    },
    RuleMatched {
        rule_kind: FlowRuleKind,
        rule_id: String,
        rule_name: String,
    },
    RuleApplied {
        rule_kind: FlowRuleKind,
        rule_id: String,
        rule_name: String,
        summary: String,
    },
    TargetSelected {
        source: FlowTargetSource,
        target: String,
        rule_id: Option<String>,
        rule_name: Option<String>,
    },
    ShortCircuited {
        reason: FlowShortCircuitReason,
        status: u16,
        rule_id: Option<String>,
        rule_name: Option<String>,
    },
    Forwarded {
        target: String,
    },
    ResponseReceived {
        status: u16,
        ttfb_ms: u64,
    },
    ResponseModified {
        rule_kind: FlowRuleKind,
        rule_id: String,
        rule_name: String,
        summary: String,
    },
    Completed {
        status: u16,
        latency_ms: u64,
    },
    Failed {
        stage: FlowStage,
        message: String,
    },
}

/// What a breakpoint did if somebody edited what it held.
pub(crate) const EDITED: &str = "modified request and continued";

impl RequestFlowEvent {
    /// Marks the session in lists, so that nobody takes what a rule did for what the
    /// client or the server sent. Other rules tag their sessions themselves.
    pub(crate) fn tag(&self) -> Option<&'static str> {
        use FlowRuleKind::{Breakpoint, Lua};
        match self {
            Self::TargetSelected { source, .. } => match source {
                FlowTargetSource::MapRemote => Some("map-remote"),
                FlowTargetSource::DnsOverride => Some("dns-override"),
                _ => None,
            },
            Self::RuleApplied { rule_kind: Lua, .. }
            | Self::ResponseModified { rule_kind: Lua, .. }
            | Self::ShortCircuited {
                reason: FlowShortCircuitReason::LuaAbort,
                ..
            } => Some("lua"),
            Self::RuleApplied {
                rule_kind: Breakpoint,
                summary,
                ..
            } if summary == EDITED => Some("edited"),
            Self::ResponseModified {
                rule_kind: Breakpoint,
                ..
            } => Some("edited"),
            _ => None,
        }
    }
}

impl SessionEvent {
    fn retained_body_size(&self) -> usize {
        match self {
            SessionEvent::WsFrame { frame } => {
                frame.payload_text.as_ref().map_or(0, String::len)
                    + frame.payload_hex.as_ref().map_or(0, String::len)
            }
            // Kept here and in the inspector data.
            SessionEvent::GrpcMessage { message, .. } => message.length as usize * 2,
            _ => 0,
        }
    }

    fn clear_retained_body(&mut self) {
        match self {
            SessionEvent::WsFrame { frame } => {
                frame.payload_text = None;
                frame.payload_hex = None;
            }
            SessionEvent::GrpcMessage { message, .. } => message.fields.clear(),
            _ => {}
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct GrpcInfo {
    pub service: Option<String>,
    pub method: Option<String>,
    pub messages: Vec<GrpcMessage>,
    /// gRPC status code string from `grpc-status` (best-effort; present when the
    /// server sends it in response headers or the streaming path captures it).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub grpc_status: Option<String>,
    /// Human-readable status detail from `grpc-message`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub grpc_status_message: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct InspectorData {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub graphql: Option<GraphQLInfo>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub jwt: Option<JwtInfo>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub grpc: Option<GrpcInfo>,
}

impl InspectorData {
    pub fn is_empty(&self) -> bool {
        self.graphql.is_none() && self.jwt.is_none() && self.grpc.is_none()
    }
}

impl From<GrpcInfo> for InspectorData {
    fn from(call: GrpcInfo) -> Self {
        Self {
            grpc: Some(call),
            ..Default::default()
        }
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct Exchange {
    pub id: String,
    pub timestamp: DateTime<Utc>,
    #[serde(default)]
    pub updated_at: Option<DateTime<Utc>>,
    pub request: RequestContext,
    pub response: Option<ResponseContext>,
    pub metrics: Option<InspectionMetrics>,
    #[serde(default)]
    pub source: SessionSource,
    #[serde(default)]
    pub ws_frames: Vec<WsFrame>,
    /// Append-only protocol event stream. Compatibility fields above remain as
    /// read models while UI/API consumers migrate to this unified path.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub events: Vec<SessionEvent>,
    /// Concise, user-facing decision trace for the request overview.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub flow: Vec<RequestFlowEvent>,
    #[serde(default)]
    pub note: Option<String>,
    #[serde(default)]
    pub tags: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub inspector_data: Option<InspectorData>,
    /// Timestamp when the request was paused at a breakpoint; None if not paused.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub paused_at: Option<DateTime<Utc>>,
    /// Identity of the downstream connection this exchange arrived on. All
    /// exchanges multiplexed over one HTTP/2 or HTTP/3 connection share this id;
    /// for HTTP/1.1 it is one connection per (reused) socket.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub connection_id: Option<String>,
    /// Monotonic stream index within `connection_id`. For HTTP/1.1 this counts
    /// sequential requests on the socket; for h2/h3 it orders the multiplexed
    /// streams. None when not captured.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stream_id: Option<u64>,
    /// Protocol negotiated on the downstream (client→proxy) side, e.g. "HTTP/2".
    /// Distinct from `metrics.protocol`, which is the upstream (proxy→origin) leg.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub downstream_protocol: Option<String>,
    /// Typed protocol identity for protocol-aware rules and UI read models. Kept
    /// optional so old saved sessions/imports remain valid.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub protocol_context: Option<crate::core::forward::ProtocolContext>,
}

/// Tag sessions that keep only the beginning of a body, because it is larger than
/// `max_body_bytes`. The other side still got all of it.
pub const REQUEST_CUT: &str = "request-cut";
pub const RESPONSE_CUT: &str = "response-cut";
/// Tags sessions whose bodies made room for newer ones, as
/// `max_retained_body_bytes` asks for.
pub const BODIES_DROPPED: &str = "bodies-dropped";
/// They tell which bodies are incomplete, so replacing the tags of a session keeps them.
const BODY_TAGS: [&str; 3] = [REQUEST_CUT, RESPONSE_CUT, BODIES_DROPPED];

impl Exchange {
    /// Whether it has ended. Until then, `response` holds what has arrived so far.
    pub fn is_finished(&self) -> bool {
        self.metrics.is_some()
    }

    /// Adds to the flow, and to the tags if a rule changed something.
    fn extend_flow(&mut self, events: Vec<RequestFlowEvent>) {
        for event in events {
            if let Some(tag) = event.tag() {
                self.add_tag(tag);
            }
            self.flow.push(event);
        }
    }

    fn add_tag(&mut self, tag: &str) {
        if !self.tags.iter().any(|known| known == tag) {
            self.tags.push(tag.to_string());
        }
    }

    /// Most GraphQL calls look like any other JSON until their body is known.
    fn recognise_graphql(&mut self, body: &[u8]) {
        let Some(call) = GraphQLInspectorMiddleware::inspect(&self.request.headers, body) else {
            return;
        };
        self.inspector_data
            .get_or_insert_with(InspectorData::default)
            .graphql = Some(call);
        let protocols = [
            &mut self.protocol_context,
            &mut self.request.protocol_context,
        ];
        for protocol in protocols.into_iter().flatten() {
            protocol.application = ApplicationProtocol::Graphql;
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum SessionChangeKind {
    RequestCaptured,
    ResponseCaptured,
    SessionUpdated,
    SessionsImported,
    SessionsCleared,
    WsFrameCaptured,
    SessionPaused,
}

#[derive(Debug, Clone, Serialize)]
pub struct SessionChange {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub session_id: Option<String>,
    pub kind: SessionChangeKind,
}

// ── Write operations routed through the single writer task ────────────────────

enum WriteOp {
    RecordRequest {
        id: String,
        request: Box<RequestContext>,
        source: SessionSource,
    },
    BeginResponse {
        id: String,
        response: Box<ResponseContext>,
    },
    AppendResponseBody {
        id: String,
        chunk: bytes::Bytes,
    },
    RecordResponse {
        id: String,
        response: ResponseContext,
        metrics: InspectionMetrics,
    },
    RecordFailure {
        id: String,
        response: ResponseContext,
        metrics: InspectionMetrics,
    },
    AppendWsFrame {
        id: String,
        frame: WsFrame,
    },
    AppendEvent {
        id: String,
        event: SessionEvent,
    },
    AppendGrpcMessage {
        id: String,
        message: GrpcMessage,
    },
    RecordGrpcStatus {
        id: String,
        status: Option<String>,
        message: Option<String>,
    },
    RecordRequestBody {
        id: String,
        body: bytes::Bytes,
        size: usize,
    },
    RecordArrivedSize {
        id: String,
        size: usize,
        is_cut: bool,
    },
    RecordChangedRequest {
        id: String,
        request: Box<RequestContext>,
    },
    Annotate {
        id: String,
        note: Option<String>,
        tags: Option<Vec<String>>,
        reply: oneshot::Sender<bool>,
    },
    ImportSessions {
        exchanges: Vec<Exchange>,
    },
    ClearSessions,
    UpdateInspectorData {
        id: String,
        data: InspectorData,
    },
    MarkPaused {
        id: String,
    },
    ClearPaused {
        id: String,
    },
    /// Replace the entire store with a pre-parsed map (used by load_from_file).
    LoadData {
        map: Exchanges,
        reply: oneshot::Sender<()>,
    },
    /// Drain all preceding ops; reply signals completion.
    Flush(oneshot::Sender<()>),
}

// ── SessionManager ────────────────────────────────────────────────────────────

pub struct SessionManager {
    /// Shared with the writer task; only the writer task acquires write locks.
    exchanges: Arc<RwLock<Exchanges>>,
    change_tx: broadcast::Sender<SessionChange>,
    write_tx: mpsc::Sender<WriteOp>,
    dropped_writes: Arc<AtomicU64>,
}

impl SessionManager {
    #[cfg(test)]
    pub fn new(max_sessions: usize) -> Self {
        Self::with_body_budget(max_sessions, usize::MAX)
    }

    pub fn with_body_budget(max_sessions: usize, max_retained_body_bytes: usize) -> Self {
        let (change_tx, _) = broadcast::channel(CHANGE_QUEUE_CAPACITY);
        let exchanges = Arc::new(RwLock::default());
        let (write_tx, write_rx) = mpsc::channel(WRITE_QUEUE_CAPACITY);

        tokio::spawn(writer_task(
            write_rx,
            Arc::clone(&exchanges),
            max_sessions,
            max_retained_body_bytes,
            change_tx.clone(),
        ));

        Self {
            exchanges,
            change_tx,
            write_tx,
            dropped_writes: Arc::new(AtomicU64::new(0)),
        }
    }

    /// Fire-and-forget enqueue. Drops (and counts) the op if the writer queue is
    /// saturated, trading record loss for bounded memory under overload.
    fn enqueue(&self, op: WriteOp) {
        if let Err(e) = self.write_tx.try_send(op) {
            let kind = match e {
                mpsc::error::TrySendError::Full(_) => "queue full",
                mpsc::error::TrySendError::Closed(_) => "writer closed",
            };
            let total = self.dropped_writes.fetch_add(1, Ordering::Relaxed) + 1;
            if total.is_power_of_two() {
                tracing::warn!(
                    reason = kind,
                    dropped_total = total,
                    "dropping session write op; writer task is not keeping up"
                );
            }
        }
    }

    /// Returns a broadcast receiver that fires on every session change.
    pub fn subscribe(&self) -> broadcast::Receiver<SessionChange> {
        self.change_tx.subscribe()
    }

    /// Wait until all previously sent write ops have been processed.
    pub async fn flush(&self) {
        let (tx, rx) = oneshot::channel();
        let _ = self.write_tx.send(WriteOp::Flush(tx)).await;
        let _ = rx.await;
    }

    // ── Fire-and-forget write operations ──────────────────────────────────────

    pub fn record_request(&self, id: String, request: RequestContext) {
        self.record_request_with_source(id, request, SessionSource::Proxy);
    }

    pub fn record_request_with_source(
        &self,
        id: String,
        request: RequestContext,
        source: SessionSource,
    ) {
        self.enqueue(WriteOp::RecordRequest {
            id,
            request: Box::new(request),
            source,
        });
    }

    /// Shows the head of a reply whose body is still arriving.
    pub fn begin_response(&self, id: &str, response: ResponseContext) {
        self.enqueue(WriteOp::BeginResponse {
            id: id.to_string(),
            response: Box::new(response),
        });
    }

    /// Adds to the body of a reply that has begun.
    pub fn append_response_body(&self, id: &str, chunk: bytes::Bytes) {
        self.enqueue(WriteOp::AppendResponseBody {
            id: id.to_string(),
            chunk,
        });
    }

    pub fn record_response(
        &self,
        id: String,
        response: ResponseContext,
        metrics: InspectionMetrics,
    ) {
        self.enqueue(WriteOp::RecordResponse {
            id,
            response,
            metrics,
        });
    }

    /// Records that an exchange broke off. What arrived of the reply is kept, and
    /// `response` tells the rest.
    pub fn record_failure(
        &self,
        id: String,
        response: ResponseContext,
        metrics: InspectionMetrics,
    ) {
        self.enqueue(WriteOp::RecordFailure {
            id,
            response,
            metrics,
        });
    }

    pub fn import_sessions(&self, exchanges: Vec<Exchange>) {
        self.enqueue(WriteOp::ImportSessions { exchanges });
    }

    pub fn append_ws_frame(&self, id: &str, frame: WsFrame) {
        self.enqueue(WriteOp::AppendWsFrame {
            id: id.to_string(),
            frame,
        });
    }

    pub fn append_event(&self, id: &str, event: SessionEvent) {
        self.enqueue(WriteOp::AppendEvent {
            id: id.to_string(),
            event,
        });
    }

    /// Adds a message to a recorded gRPC call. Other sessions stay as they are.
    pub fn append_grpc_message(&self, id: &str, message: GrpcMessage) {
        self.enqueue(WriteOp::AppendGrpcMessage {
            id: id.to_string(),
            message,
        });
    }

    /// Records how a gRPC call ended, as its trailers or headers say.
    pub fn record_grpc_status(&self, id: &str, headers: &crate::middleware::HeaderMap) {
        self.enqueue(WriteOp::RecordGrpcStatus {
            id: id.to_string(),
            status: headers.get("grpc-status").cloned(),
            message: headers.get("grpc-message").cloned(),
        });
    }

    /// Fills in the body of a request that was recorded before it arrived. `size`
    /// is larger than what is recorded if the body was too large to keep.
    pub fn record_request_body(&self, id: &str, body: bytes::Bytes, size: usize) {
        self.enqueue(WriteOp::RecordRequestBody {
            id: id.to_string(),
            body,
            size,
        });
    }

    /// Says how much of a reply arrived before its exchange broke off, and whether
    /// that was more than oproxy keeps.
    pub fn record_arrived_size(&self, id: &str, size: usize, is_cut: bool) {
        self.enqueue(WriteOp::RecordArrivedSize {
            id: id.to_string(),
            size,
            is_cut,
        });
    }

    /// Replaces a recorded request with the version that a rule, script or user
    /// changed it to.
    pub fn record_changed_request(&self, id: &str, request: RequestContext) {
        self.enqueue(WriteOp::RecordChangedRequest {
            id: id.to_string(),
            request: Box::new(request),
        });
    }

    pub fn clear_sessions(&self) {
        self.enqueue(WriteOp::ClearSessions);
    }

    pub fn update_inspector_data(&self, id: &str, data: InspectorData) {
        self.enqueue(WriteOp::UpdateInspectorData {
            id: id.to_string(),
            data,
        });
    }

    /// Mark a session as paused at a breakpoint. Records the pause timestamp.
    pub fn mark_paused(&self, id: &str) {
        self.enqueue(WriteOp::MarkPaused { id: id.to_string() });
    }

    /// Clear the paused state from a session (called when breakpoint is resolved).
    pub fn clear_paused(&self, id: &str) {
        self.enqueue(WriteOp::ClearPaused { id: id.to_string() });
    }

    // ── Write operations that need a reply ────────────────────────────────────

    /// Update the note and/or tags on an existing session.
    /// `note: Some(x)` replaces the note; `None` leaves it unchanged.
    /// `tags: Some(v)` replaces the tag list; `None` leaves it unchanged.
    /// Returns `false` if no session with `id` exists.
    pub async fn annotate(
        &self,
        id: &str,
        note: Option<String>,
        tags: Option<Vec<String>>,
    ) -> bool {
        let (tx, rx) = oneshot::channel();
        let _ = self
            .write_tx
            .send(WriteOp::Annotate {
                id: id.to_string(),
                note,
                tags,
                reply: tx,
            })
            .await;
        rx.await.unwrap_or(false)
    }

    // ── Async file I/O ────────────────────────────────────────────────────────

    pub async fn save_to_file(&self, path: &Path) -> Result<(), std::io::Error> {
        // Flush pending writes before taking the read snapshot.
        self.flush().await;
        let json = {
            let guard = read_lock(&self.exchanges);
            serde_json::to_string_pretty(&*guard)
                .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e))?
        };
        crate::storage::write_atomic(path, json).await
    }

    pub async fn load_from_file(&self, path: &Path) -> Result<(), std::io::Error> {
        let data = tokio::fs::read(path).await?;
        let map: Exchanges = serde_json::from_slice(&data)
            .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e))?;
        let (tx, rx) = oneshot::channel();
        let _ = self
            .write_tx
            .send(WriteOp::LoadData { map, reply: tx })
            .await;
        rx.await
            .map_err(|_| std::io::Error::new(std::io::ErrorKind::BrokenPipe, "writer task closed"))
    }

    // ── Read operations (acquire read lock directly) ───────────────────────────

    pub fn get_all_sessions(&self) -> Vec<Arc<Exchange>> {
        let exchanges = read_lock(&self.exchanges);
        exchanges.iter().map(|(_, ex)| ex.clone()).collect()
    }

    /// The ids of sessions that made room for newer ones after `since`.
    pub fn dropped_since(&self, since: DateTime<Utc>) -> Vec<String> {
        read_lock(&self.exchanges).dropped_since(since)
    }

    pub fn get_session(&self, id: &str) -> Option<Exchange> {
        let exchanges = read_lock(&self.exchanges);
        exchanges.get(id).map(|exchange| Exchange::clone(exchange))
    }

    fn exchange_body_size(exchange: &Exchange) -> usize {
        let request_bytes = exchange.request.body.len();
        let response_bytes = exchange.response.as_ref().map_or(0, |r| r.body.len());
        let ws_bytes = exchange
            .ws_frames
            .iter()
            .map(|f| {
                f.payload_text.as_ref().map_or(0, String::len)
                    + f.payload_hex.as_ref().map_or(0, String::len)
            })
            .sum::<usize>();
        let event_bytes = exchange
            .events
            .iter()
            .map(SessionEvent::retained_body_size)
            .sum::<usize>();
        request_bytes + response_bytes + ws_bytes + event_bytes
    }

    fn drop_exchange_bodies(exchange: &mut Exchange) {
        exchange.add_tag(BODIES_DROPPED);
        exchange.updated_at = Some(Utc::now());
        let request = &mut exchange.request;
        if !request.body.is_empty() {
            request.full_size.get_or_insert(request.body.len());
            request.body = bytes::Bytes::new();
        }
        if let Some(response) = &mut exchange.response {
            response.body = bytes::Bytes::new();
        }
        for frame in &mut exchange.ws_frames {
            frame.payload_text = None;
            frame.payload_hex = None;
        }
        for event in &mut exchange.events {
            event.clear_retained_body();
        }
        if let Some(grpc) = exchange
            .inspector_data
            .as_mut()
            .and_then(|d| d.grpc.as_mut())
        {
            grpc.messages.iter_mut().for_each(|m| m.fields.clear());
        }
    }
}

/// How large the bodies of an exchange were. `None` stands for the recorded
/// ones, which differ if a body was cut or not recorded at all.
#[derive(Debug, Clone, Copy, Default)]
pub struct BodySizes {
    pub request: Option<usize>,
    pub response: Option<usize>,
}

/// The size of a body, or the announced one if the body was not held.
fn body_size(headers: &crate::middleware::HeaderMap, body: &[u8]) -> usize {
    if !body.is_empty() {
        return body.len();
    }
    header_value(headers, "content-length")
        .and_then(|length| length.trim().parse().ok())
        .unwrap_or(0)
}

#[async_trait]
pub trait ExchangeRecorder: Send + Sync {
    fn subscribe(&self) -> broadcast::Receiver<SessionChange>;
    async fn flush(&self);
    fn record_request(&self, id: String, request: RequestContext);
    fn record_request_with_source(
        &self,
        id: String,
        request: RequestContext,
        source: SessionSource,
    );
    fn begin_response(&self, id: &str, response: ResponseContext);
    fn append_response_body(&self, id: &str, chunk: bytes::Bytes);
    fn record_response(&self, id: String, response: ResponseContext, metrics: InspectionMetrics);
    fn record_failure(&self, id: String, response: ResponseContext, metrics: InspectionMetrics);
    fn import_sessions(&self, exchanges: Vec<Exchange>);
    fn append_ws_frame(&self, id: &str, frame: WsFrame);
    fn append_event(&self, id: &str, event: SessionEvent);
    fn append_grpc_message(&self, id: &str, message: GrpcMessage);
    fn record_grpc_status(&self, id: &str, headers: &crate::middleware::HeaderMap);
    fn record_request_body(&self, id: &str, body: bytes::Bytes, size: usize);
    fn record_arrived_size(&self, id: &str, size: usize, is_cut: bool);
    fn record_changed_request(&self, id: &str, request: RequestContext);
    fn clear_sessions(&self);
    fn update_inspector_data(&self, id: &str, data: InspectorData);
    fn mark_paused(&self, id: &str);
    fn clear_paused(&self, id: &str);
    async fn annotate(&self, id: &str, note: Option<String>, tags: Option<Vec<String>>) -> bool;
    async fn save_to_file(&self, path: &Path) -> Result<(), std::io::Error>;
    async fn load_from_file(&self, path: &Path) -> Result<(), std::io::Error>;
    fn get_all_sessions(&self) -> Vec<Arc<Exchange>>;
    fn dropped_since(&self, since: DateTime<Utc>) -> Vec<String>;
    fn get_session(&self, id: &str) -> Option<Exchange>;

    /// Look up a session whose request was already handed to the recorder.
    ///
    /// Recording is queued to a background writer, so a fast response can get
    /// here before its request is visible to `get_session`. Only that case
    /// waits for the queue to drain; the common case is a plain read.
    async fn get_recorded_session(&self, id: &str) -> Option<Exchange> {
        if let Some(session) = self.get_session(id) {
            return Some(session);
        }
        self.flush().await;
        self.get_session(id)
    }

    /// Records a request of a client, unless it has a session or is not to get one.
    fn begin_exchange(&self, request: &mut RequestContext) {
        if request.skip_recording || request.session_id.is_some() {
            return;
        }
        let id = uuid::Uuid::new_v4().to_string();
        request.session_id = Some(id.clone());
        let mut recorded = request.clone();
        recorded.headers.remove(ADMIN_TOKEN_HEADER);
        recorded.mock_response = None;
        self.record_request(id, recorded);
        // The reply is recorded with what happens from here on.
        let _ = request.take_flow();
    }

    /// Records the reply that ended an exchange, unless it has one already.
    async fn finish_exchange(&self, response: ResponseContext, sizes: BodySizes) {
        let Some(id) = response.session_id.clone() else {
            return;
        };
        let session = self.get_recorded_session(&id).await;
        let Some(session) = session.filter(|session| !session.is_finished()) else {
            return;
        };
        let (content_encoding, encoded_size_bytes) = response.decoded_from.clone().unzip();
        // These describe a body that they do not carry.
        let bodiless = response.request_method == "HEAD" || response.status == 304;
        let metrics = InspectionMetrics {
            latency_ms: (Utc::now() - session.timestamp).num_milliseconds().max(0) as u64,
            request_size_bytes: sizes
                .request
                .or(session.request.full_size)
                .unwrap_or_else(|| body_size(&session.request.headers, &session.request.body)),
            response_size_bytes: sizes.response.unwrap_or_else(|| match bodiless {
                true => 0,
                false => body_size(&response.headers, &response.body),
            }),
            status_code: response.status,
            ttfb_ms: response.ttfb_ms,
            body_ms: response.body_ms,
            protocol: response.protocol.clone(),
            content_encoding,
            encoded_size_bytes,
            ..Default::default()
        };
        self.record_response(id, response, metrics);
    }
}

#[async_trait]
impl ExchangeRecorder for SessionManager {
    fn subscribe(&self) -> broadcast::Receiver<SessionChange> {
        self.subscribe()
    }
    async fn flush(&self) {
        self.flush().await
    }
    fn record_request(&self, id: String, request: RequestContext) {
        self.record_request(id, request)
    }
    fn record_request_with_source(
        &self,
        id: String,
        request: RequestContext,
        source: SessionSource,
    ) {
        self.record_request_with_source(id, request, source)
    }
    fn begin_response(&self, id: &str, response: ResponseContext) {
        self.begin_response(id, response)
    }
    fn append_response_body(&self, id: &str, chunk: bytes::Bytes) {
        self.append_response_body(id, chunk)
    }
    fn record_response(&self, id: String, response: ResponseContext, metrics: InspectionMetrics) {
        self.record_response(id, response, metrics)
    }
    fn record_failure(&self, id: String, response: ResponseContext, metrics: InspectionMetrics) {
        self.record_failure(id, response, metrics)
    }
    fn import_sessions(&self, exchanges: Vec<Exchange>) {
        self.import_sessions(exchanges)
    }
    fn append_ws_frame(&self, id: &str, frame: WsFrame) {
        self.append_ws_frame(id, frame)
    }
    fn append_event(&self, id: &str, event: SessionEvent) {
        self.append_event(id, event)
    }
    fn append_grpc_message(&self, id: &str, message: GrpcMessage) {
        self.append_grpc_message(id, message)
    }
    fn record_grpc_status(&self, id: &str, headers: &crate::middleware::HeaderMap) {
        self.record_grpc_status(id, headers)
    }
    fn record_request_body(&self, id: &str, body: bytes::Bytes, size: usize) {
        self.record_request_body(id, body, size)
    }
    fn record_arrived_size(&self, id: &str, size: usize, is_cut: bool) {
        self.record_arrived_size(id, size, is_cut)
    }
    fn record_changed_request(&self, id: &str, request: RequestContext) {
        self.record_changed_request(id, request)
    }
    fn clear_sessions(&self) {
        self.clear_sessions()
    }
    fn update_inspector_data(&self, id: &str, data: InspectorData) {
        self.update_inspector_data(id, data)
    }
    fn mark_paused(&self, id: &str) {
        self.mark_paused(id)
    }
    fn clear_paused(&self, id: &str) {
        self.clear_paused(id)
    }
    async fn annotate(&self, id: &str, note: Option<String>, tags: Option<Vec<String>>) -> bool {
        self.annotate(id, note, tags).await
    }
    async fn save_to_file(&self, path: &Path) -> Result<(), std::io::Error> {
        self.save_to_file(path).await
    }
    async fn load_from_file(&self, path: &Path) -> Result<(), std::io::Error> {
        self.load_from_file(path).await
    }
    fn get_all_sessions(&self) -> Vec<Arc<Exchange>> {
        self.get_all_sessions()
    }
    fn dropped_since(&self, since: DateTime<Utc>) -> Vec<String> {
        self.dropped_since(since)
    }
    fn get_session(&self, id: &str) -> Option<Exchange> {
        self.get_session(id)
    }
}

pub type SharedSessionManager = Arc<dyn ExchangeRecorder>;

// ── Writer task ───────────────────────────────────────────────────────────────

async fn writer_task(
    mut rx: mpsc::Receiver<WriteOp>,
    exchanges: Arc<RwLock<Exchanges>>,
    max_sessions: usize,
    max_retained_body_bytes: usize,
    change_tx: broadcast::Sender<SessionChange>,
) {
    let mut store = SessionStore {
        exchanges: &exchanges,
        max_sessions,
        max_retained_body_bytes,
        body_bytes: 0,
        with_bodies: BTreeSet::new(),
    };
    while let Some(op) = rx.recv().await {
        process_write_op(op, &mut store, &change_tx);
    }
}

struct SessionStore<'a> {
    exchanges: &'a RwLock<Exchanges>,
    max_sessions: usize,
    max_retained_body_bytes: usize,
    body_bytes: usize,
    /// Which exchanges may hold bodies. The budget would otherwise walk past all the
    /// emptied ones on every request.
    with_bodies: BTreeSet<Position>,
}

impl SessionStore<'_> {
    /// A session that is about to change. Lists ask for what changed since they last did.
    fn changed<'a>(&mut self, exchanges: &'a mut Exchanges, id: &str) -> Option<&'a mut Exchange> {
        let position = exchanges.position(id)?;
        self.with_bodies.insert(position);
        let exchange = exchanges.at_mut(position)?;
        exchange.updated_at = Some(Utc::now());
        Some(exchange)
    }

    fn insert(&mut self, exchanges: &mut Exchanges, exchange: Exchange) {
        self.evict_session_if_full(exchanges, &exchange.id);
        self.body_bytes += SessionManager::exchange_body_size(&exchange);
        let (position, replaced) = exchanges.insert(Arc::new(exchange));
        self.with_bodies.insert(position);
        if let Some(replaced) = replaced {
            self.body_bytes -= SessionManager::exchange_body_size(&replaced);
        }
    }

    fn record_request(&mut self, id: String, request: Box<RequestContext>, source: SessionSource) {
        let mut exchanges = write_lock(self.exchanges);
        let flow = request.flow.clone();
        let tags = request.tags.clone();
        let mut exchange = Exchange {
            id,
            timestamp: request.received_at.unwrap_or_else(Utc::now),
            updated_at: None,
            connection_id: request.connection_id.clone(),
            stream_id: request.stream_id,
            downstream_protocol: request.downstream_protocol.clone(),
            protocol_context: request.protocol_context.clone(),
            request: *request,
            response: None,
            metrics: None,
            source,
            ws_frames: Vec::new(),
            events: Vec::new(),
            flow: Vec::new(),
            note: None,
            tags,
            inspector_data: None,
            paused_at: None,
        };
        exchange.extend_flow(flow);
        self.insert(&mut exchanges, exchange);
        self.enforce_body_budget(&mut exchanges);
    }

    fn begin_response(&mut self, id: &str, response: ResponseContext) {
        let mut exchanges = write_lock(self.exchanges);
        if let Some(exchange) = self.changed(&mut exchanges, id)
            && exchange.response.is_none()
        {
            exchange.response = Some(ResponseContext {
                body: bytes::Bytes::new(),
                ..response
            });
        }
    }

    fn append_response_body(&mut self, id: &str, chunk: &[u8]) {
        let mut exchanges = write_lock(self.exchanges);
        if let Some(exchange) = self.changed(&mut exchanges, id)
            && !exchange.is_finished()
            // The rest of a body would look like all of it.
            && !exchange.tags.iter().any(|tag| tag == BODIES_DROPPED)
            && let Some(response) = &mut exchange.response
        {
            // This copies only if somebody is reading the session right now.
            let mut body = bytes::BytesMut::from(std::mem::take(&mut response.body));
            body.extend_from_slice(chunk);
            response.body = body.freeze();
            self.body_bytes += chunk.len();
        }
        self.enforce_body_budget(&mut exchanges);
    }

    fn record_response(
        &mut self,
        id: &str,
        mut response: ResponseContext,
        mut metrics: InspectionMetrics,
    ) {
        let mut exchanges = write_lock(self.exchanges);
        if let Some(exchange) = self.changed(&mut exchanges, id) {
            if exchange.is_finished() {
                return;
            }
            let begun = exchange.response.as_ref().map_or(0, |r| r.body.len());
            self.body_bytes += response.body.len();
            self.body_bytes -= begun;
            for tag in std::mem::take(&mut response.tags) {
                exchange.add_tag(&tag);
            }
            exchange.extend_flow(response.flow.clone());
            if let Some(size) = exchange.request.full_size {
                metrics.request_size_bytes = size;
            }
            exchange.response = Some(response);
            exchange.metrics = Some(metrics);
        }
        self.enforce_body_budget(&mut exchanges);
    }

    fn record_failure(
        &mut self,
        id: &str,
        mut response: ResponseContext,
        mut metrics: InspectionMetrics,
    ) {
        if let Some(exchange) = write_lock(self.exchanges).get(id) {
            metrics.request_size_bytes = exchange.request.body.len();
            if let Some(arrived) = &exchange.response {
                response.headers = arrived.headers.clone();
                response.body = arrived.body.clone();
            }
        }
        metrics.response_size_bytes = response.body.len();
        self.record_response(id, response, metrics);
    }

    fn append_ws_frame(&mut self, id: &str, frame: WsFrame) {
        let added = (frame.payload_text.as_ref().map_or(0, String::len)
            + frame.payload_hex.as_ref().map_or(0, String::len))
        .saturating_mul(2);
        let mut exchanges = write_lock(self.exchanges);
        if let Some(exchange) = self.changed(&mut exchanges, id) {
            exchange.events.push(SessionEvent::WsFrame {
                frame: frame.clone(),
            });
            exchange.ws_frames.push(frame);
            self.body_bytes += added;
        }
        self.enforce_body_budget(&mut exchanges);
    }

    fn with_grpc(&mut self, id: &str, update: impl FnOnce(&mut GrpcInfo)) -> bool {
        let mut exchanges = write_lock(self.exchanges);
        let grpc = self
            .changed(&mut exchanges, id)
            .and_then(|exchange| exchange.inspector_data.as_mut()?.grpc.as_mut());
        grpc.map(update).is_some()
    }

    fn append_grpc_message(&mut self, id: &str, message: GrpcMessage) {
        if self.with_grpc(id, |grpc| grpc.messages.push(message.clone())) {
            let direction = message.direction.clone();
            self.append_event(id, SessionEvent::GrpcMessage { direction, message });
        }
    }

    fn record_request_body(&mut self, id: &str, body: bytes::Bytes, size: usize) {
        let mut exchanges = write_lock(self.exchanges);
        if let Some(exchange) = self.changed(&mut exchanges, id) {
            self.body_bytes += body.len();
            self.body_bytes -= exchange.request.body.len();
            if let Some(metrics) = &mut exchange.metrics {
                metrics.request_size_bytes = size;
            }
            let is_cut = size > body.len();
            exchange.request.full_size = is_cut.then_some(size);
            if is_cut {
                exchange.add_tag(REQUEST_CUT);
            } else {
                exchange.recognise_graphql(&body);
            }
            exchange.request.body = body;
        }
        self.enforce_body_budget(&mut exchanges);
    }

    fn record_arrived_size(&mut self, id: &str, size: usize, is_cut: bool) {
        let mut exchanges = write_lock(self.exchanges);
        if let Some(exchange) = self.changed(&mut exchanges, id)
            && let Some(metrics) = &mut exchange.metrics
        {
            metrics.response_size_bytes = size;
            if is_cut {
                exchange.add_tag(RESPONSE_CUT);
            }
        }
    }

    fn record_changed_request(&mut self, id: &str, request: RequestContext) {
        if let Some(exchange) = self.changed(&mut write_lock(self.exchanges), id) {
            exchange.request.method = request.method;
            exchange.request.uri = request.uri;
            exchange.request.host = request.host;
            exchange.request.headers = request.headers;
        }
        let size = request.body.len();
        self.record_request_body(id, request.body, size);
    }

    fn append_event(&mut self, id: &str, event: SessionEvent) {
        let added = event.retained_body_size();
        let mut exchanges = write_lock(self.exchanges);
        if let Some(exchange) = self.changed(&mut exchanges, id) {
            exchange.events.push(event);
            self.body_bytes += added;
        }
        self.enforce_body_budget(&mut exchanges);
    }

    fn annotate(&mut self, id: &str, note: Option<String>, tags: Option<Vec<String>>) -> bool {
        let mut exchanges = write_lock(self.exchanges);
        let Some(exchange) = self.changed(&mut exchanges, id) else {
            return false;
        };
        if let Some(note) = note {
            exchange.note = (!note.is_empty()).then_some(note);
        }
        if let Some(tags) = tags {
            let replaced = std::mem::replace(&mut exchange.tags, tags);
            for tag in BODY_TAGS {
                if replaced.iter().any(|old| old == tag) {
                    exchange.add_tag(tag);
                }
            }
        }
        true
    }

    fn import(&mut self, new_exchanges: Vec<Exchange>) {
        let mut exchanges = write_lock(self.exchanges);
        for exchange in new_exchanges {
            self.insert(&mut exchanges, exchange);
        }
        self.enforce_body_budget(&mut exchanges);
    }

    fn clear(&mut self) {
        self.replace(Exchanges::default());
    }

    fn update_inspector_data(&mut self, id: &str, data: InspectorData) {
        if let Some(exchange) = self.changed(&mut write_lock(self.exchanges), id) {
            exchange.inspector_data = Some(data);
        }
    }

    fn set_paused(&mut self, id: &str, paused: bool) {
        if let Some(exchange) = self.changed(&mut write_lock(self.exchanges), id) {
            exchange.paused_at = paused.then(Utc::now);
        }
    }

    fn replace(&mut self, map: Exchanges) {
        let sizes = map
            .iter()
            .map(|(_, ex)| SessionManager::exchange_body_size(ex));
        self.body_bytes = sizes.sum();
        self.with_bodies = map.iter().map(|(position, _)| position).collect();
        let mut exchanges = write_lock(self.exchanges);
        *exchanges = map;
        self.enforce_body_budget(&mut exchanges);
    }

    fn evict_session_if_full(&mut self, exchanges: &mut Exchanges, incoming_id: &str) {
        if exchanges.len() >= self.max_sessions
            && exchanges.position(incoming_id).is_none()
            && let Some((position, evicted)) = exchanges.pop_oldest()
        {
            self.with_bodies.remove(&position);
            self.body_bytes = self
                .body_bytes
                .saturating_sub(SessionManager::exchange_body_size(&evicted));
        }
    }

    /// Drops the oldest bodies until the rest fits the budget.
    fn enforce_body_budget(&mut self, exchanges: &mut Exchanges) {
        while self.body_bytes > self.max_retained_body_bytes
            && let Some(position) = self.with_bodies.pop_first()
        {
            if let Some(exchange) = exchanges.at_mut(position) {
                let freed = SessionManager::exchange_body_size(exchange);
                if freed > 0 {
                    SessionManager::drop_exchange_bodies(exchange);
                    self.body_bytes = self.body_bytes.saturating_sub(freed);
                }
            }
        }
    }
}

fn process_write_op(
    op: WriteOp,
    store: &mut SessionStore<'_>,
    change_tx: &broadcast::Sender<SessionChange>,
) {
    match op {
        WriteOp::RecordRequest {
            id,
            request,
            source,
        } => {
            store.record_request(id.clone(), request, source);
            publish_change(change_tx, Some(id), SessionChangeKind::RequestCaptured);
        }

        WriteOp::BeginResponse { id, response } => {
            store.begin_response(&id, *response);
            publish_change(change_tx, Some(id), SessionChangeKind::SessionUpdated);
        }

        WriteOp::AppendResponseBody { id, chunk } => {
            store.append_response_body(&id, &chunk);
            publish_change(change_tx, Some(id), SessionChangeKind::SessionUpdated);
        }

        WriteOp::RecordResponse {
            id,
            response,
            metrics,
        } => {
            store.record_response(&id, response, metrics);
            publish_change(change_tx, Some(id), SessionChangeKind::ResponseCaptured);
        }

        WriteOp::RecordFailure {
            id,
            response,
            metrics,
        } => {
            store.record_failure(&id, response, metrics);
            publish_change(change_tx, Some(id), SessionChangeKind::ResponseCaptured);
        }

        WriteOp::AppendWsFrame { id, frame } => {
            store.append_ws_frame(&id, frame);
            publish_change(change_tx, Some(id), SessionChangeKind::WsFrameCaptured);
        }

        WriteOp::AppendEvent { id, event } => {
            store.append_event(&id, event);
            publish_change(change_tx, Some(id), SessionChangeKind::SessionUpdated);
        }

        WriteOp::Annotate {
            id,
            note,
            tags,
            reply,
        } => {
            let found = store.annotate(&id, note, tags);
            if found {
                publish_change(change_tx, Some(id), SessionChangeKind::SessionUpdated);
            }
            let _ = reply.send(found);
        }

        WriteOp::ImportSessions {
            exchanges: new_exchanges,
        } => {
            store.import(new_exchanges);
            publish_change(change_tx, None, SessionChangeKind::SessionsImported);
        }

        WriteOp::ClearSessions => {
            store.clear();
            publish_change(change_tx, None, SessionChangeKind::SessionsCleared);
        }

        WriteOp::AppendGrpcMessage { id, message } => {
            store.append_grpc_message(&id, message);
            publish_change(change_tx, Some(id), SessionChangeKind::SessionUpdated);
        }

        WriteOp::RecordGrpcStatus {
            id,
            status,
            message,
        } => {
            store.with_grpc(&id, |grpc| {
                grpc.grpc_status = status;
                grpc.grpc_status_message = message;
            });
            publish_change(change_tx, Some(id), SessionChangeKind::SessionUpdated);
        }

        WriteOp::RecordRequestBody { id, body, size } => {
            store.record_request_body(&id, body, size);
            publish_change(change_tx, Some(id), SessionChangeKind::SessionUpdated);
        }

        WriteOp::RecordArrivedSize { id, size, is_cut } => {
            store.record_arrived_size(&id, size, is_cut);
            publish_change(change_tx, Some(id), SessionChangeKind::SessionUpdated);
        }

        WriteOp::RecordChangedRequest { id, request } => {
            store.record_changed_request(&id, *request);
            publish_change(change_tx, Some(id), SessionChangeKind::SessionUpdated);
        }

        WriteOp::UpdateInspectorData { id, data } => {
            store.update_inspector_data(&id, data);
        }

        WriteOp::MarkPaused { id } => {
            store.set_paused(&id, true);
            publish_change(change_tx, Some(id), SessionChangeKind::SessionPaused);
        }

        WriteOp::ClearPaused { id } => {
            store.set_paused(&id, false);
            publish_change(change_tx, Some(id), SessionChangeKind::SessionUpdated);
        }

        WriteOp::LoadData { map, reply } => {
            store.replace(map);
            publish_change(change_tx, None, SessionChangeKind::SessionsImported);
            let _ = reply.send(());
        }

        WriteOp::Flush(reply) => {
            let _ = reply.send(());
        }
    }
}

fn publish_change(
    change_tx: &broadcast::Sender<SessionChange>,
    session_id: Option<String>,
    kind: SessionChangeKind,
) {
    let _ = change_tx.send(SessionChange { session_id, kind });
}

impl Exchange {
    /// WebSockets open with a GET, and are shown as one.
    pub fn shown_method(&self) -> &str {
        match self.request.method.as_str() {
            "WS" => "GET",
            method => method,
        }
    }

    /// How the client reached oproxy, such as `HTTP/2`.
    pub fn wire_label(&self) -> String {
        if let Some(context) = &self.protocol_context {
            // The context does not tell the two versions of HTTP/1 apart.
            let version = self.downstream_protocol.as_deref();
            let label = version.filter(|version| *version == "HTTP/1.0");
            return label.unwrap_or(context.downstream.label()).to_string();
        }
        let recorded = self.downstream_protocol.clone().filter(|p| p != "admin");
        let sent = || self.metrics.as_ref().and_then(|m| m.protocol.clone());
        recorded
            .or_else(sent)
            .unwrap_or_else(|| "HTTP/1.1".to_string())
    }

    /// What was sent, by the names of the Content column. Nothing if there is no content.
    pub fn content_label(&self) -> String {
        let shown = match self.app_label() {
            "WebSocket" => "FRAMES",
            "Tunnel" => "BYTES",
            "gRPC" => "PROTO",
            _ => match &self.inspector_data {
                Some(data) if data.graphql.is_some() => "GRAPHQL",
                _ => {
                    let headers = match &self.response {
                        Some(response) => &response.headers,
                        None => &self.request.headers,
                    };
                    return media_label(headers.get("content-type").map_or("", |value| value));
                }
            },
        };
        shown.into()
    }

    /// What was spoken on top of it.
    pub fn app_label(&self) -> &'static str {
        use crate::core::forward::{ApplicationProtocol, BodyMode, WireProtocol};
        if let Some(context) = &self.protocol_context {
            return match (
                &context.application,
                &context.downstream,
                &context.body_mode,
            ) {
                (ApplicationProtocol::Grpc, ..) => "gRPC",
                (_, WireProtocol::WebSocket, _) => "WebSocket",
                (_, _, BodyMode::Tunnel) => "Tunnel",
                _ => "HTTP",
            };
        }
        let is_grpc = |data: &InspectorData| data.grpc.is_some();
        if self.request.method.eq_ignore_ascii_case("WS") {
            "WebSocket"
        } else if self.inspector_data.as_ref().is_some_and(is_grpc) {
            "gRPC"
        } else if self.downstream_protocol.as_deref() == Some("SOCKS5") {
            "Tunnel"
        } else {
            "HTTP"
        }
    }
}

/// What the Content column calls a media type.
fn media_label(content_type: &str) -> String {
    /// The first match counts, as in the UI.
    const LABELS: [(&str, &str); 18] = [
        ("json", "JSON"),
        ("html", "HTML"),
        ("javascript", "JS"),
        ("ecmascript", "JS"),
        ("css", "CSS"),
        ("image/", "IMAGE"),
        ("font", "FONT"),
        ("video/", "VIDEO"),
        ("audio/", "AUDIO"),
        ("event-stream", "SSE"),
        ("xml", "XML"),
        ("protobuf", "PROTOBUF"),
        ("form", "FORM"),
        ("zip", "ARCHIVE"),
        ("x-tar", "ARCHIVE"),
        ("compressed", "ARCHIVE"),
        ("octet-stream", "BINARY"),
        ("text/", "TEXT"),
    ];
    let media = content_type.split(';').next().unwrap_or_default().trim();
    let media = media.to_ascii_lowercase();
    match LABELS.iter().find(|(part, _)| media.contains(part)) {
        Some((_, label)) => label.to_string(),
        None => {
            let subtype = media.rsplit('/').next().unwrap_or_default();
            subtype.trim_start_matches("x-").to_ascii_uppercase()
        }
    }
}

// ── Search ────────────────────────────────────────────────────────────────────
mod exchanges;
pub mod search;
pub use search::Search;

#[cfg(test)]
mod tests {
    use super::*;
    use crate::middleware::{RequestContext, ResponseContext};

    fn req(uri: &str) -> RequestContext {
        RequestContext {
            method: "GET".to_string(),
            uri: uri.to_string(),
            headers: crate::middleware::HeaderMap::new(),
            body: bytes::Bytes::from_static(b"body"),
            host: "localhost".to_string(),
            ..Default::default()
        }
    }

    fn res(uri: &str, status: u16) -> ResponseContext {
        ResponseContext {
            status,
            headers: crate::middleware::HeaderMap::new(),
            body: bytes::Bytes::from_static(b"response"),
            request_uri: uri.to_string(),
            session_id: None,
            ttfb_ms: 0,
            body_ms: 0,
            ..Default::default()
        }
    }

    #[tokio::test]
    async fn record_request_creates_exchange() {
        let sm = SessionManager::new(10_000);
        sm.record_request("id1".to_string(), req("/test"));
        sm.flush().await;
        let all = sm.get_all_sessions();
        assert_eq!(all.len(), 1);
        assert_eq!(all[0].id, "id1");
        assert_eq!(all[0].request.uri, "/test");
        assert!(all[0].response.is_none());
        assert!(all[0].metrics.is_none());
    }

    #[tokio::test]
    async fn record_response_attaches_to_existing_exchange() {
        let sm = SessionManager::new(10_000);
        sm.record_request("id1".to_string(), req("/test"));
        sm.record_response("id1".to_string(), res("/test", 200), Default::default());
        sm.flush().await;
        let session = sm.get_session("id1").unwrap();
        assert_eq!(session.response.unwrap().status, 200);
    }

    #[tokio::test]
    async fn record_request_persists_request_flow() {
        let sm = SessionManager::new(10_000);
        let mut request = req("/test");
        request.push_flow(RequestFlowEvent::RequestReceived {
            method: "GET".to_string(),
            host: "example.com".to_string(),
            path: "/test".to_string(),
        });
        sm.record_request("id1".to_string(), request);
        sm.flush().await;

        let session = sm.get_session("id1").unwrap();
        assert_eq!(
            session.flow,
            vec![RequestFlowEvent::RequestReceived {
                method: "GET".to_string(),
                host: "example.com".to_string(),
                path: "/test".to_string(),
            }]
        );
    }

    #[tokio::test]
    async fn record_response_merges_response_flow() {
        let sm = SessionManager::new(10_000);
        sm.record_request("id1".to_string(), req("/test"));
        let mut response = res("/test", 200);
        response.push_flow(RequestFlowEvent::Completed {
            status: 200,
            latency_ms: 12,
        });
        sm.record_response("id1".to_string(), response, Default::default());
        sm.flush().await;

        let session = sm.get_session("id1").unwrap();
        assert_eq!(
            session.flow,
            vec![RequestFlowEvent::Completed {
                status: 200,
                latency_ms: 12,
            }]
        );
    }

    #[tokio::test]
    async fn record_response_ignores_duplicate_response_writes() {
        let sm = SessionManager::new(10_000);
        sm.record_request("id1".to_string(), req("/test"));

        let mut first = res("/test", 200);
        first.push_flow(RequestFlowEvent::ResponseReceived {
            status: 200,
            ttfb_ms: 1,
        });
        let mut duplicate = res("/test", 500);
        duplicate.push_flow(RequestFlowEvent::ResponseReceived {
            status: 500,
            ttfb_ms: 2,
        });

        sm.record_response("id1".to_string(), first, Default::default());
        sm.record_response("id1".to_string(), duplicate, Default::default());
        sm.flush().await;

        let session = sm.get_session("id1").unwrap();
        assert_eq!(session.response.unwrap().status, 200);
        assert_eq!(
            session.flow,
            vec![RequestFlowEvent::ResponseReceived {
                status: 200,
                ttfb_ms: 1,
            }]
        );
    }

    #[tokio::test]
    async fn record_response_for_unknown_id_is_noop() {
        let sm = SessionManager::new(10_000);
        sm.record_response("ghost".to_string(), res("/test", 200), Default::default());
        sm.flush().await;
        assert!(sm.get_all_sessions().is_empty());
    }

    #[tokio::test]
    async fn append_ws_frame_populates_compat_and_event_paths() {
        let sm = SessionManager::new(10_000);
        sm.record_request("id1".to_string(), req("/ws"));
        sm.append_ws_frame(
            "id1",
            WsFrame {
                timestamp: Utc::now(),
                direction: WsDirection::ClientToServer,
                opcode: 1,
                payload_len: 5,
                payload_text: Some("hello".to_string()),
                payload_hex: None,
            },
        );
        sm.flush().await;

        let session = sm.get_session("id1").unwrap();
        assert_eq!(session.ws_frames.len(), 1);
        assert_eq!(session.events.len(), 1);
        assert!(matches!(
            &session.events[0],
            SessionEvent::WsFrame { frame } if frame.payload_text.as_deref() == Some("hello")
        ));
    }

    #[tokio::test]
    async fn append_event_records_protocol_event() {
        let sm = SessionManager::new(10_000);
        sm.record_request("id1".to_string(), req("/break"));
        sm.append_event(
            "id1",
            SessionEvent::BreakpointPaused {
                breakpoint_id: "bp-1".to_string(),
            },
        );
        sm.flush().await;

        let session = sm.get_session("id1").unwrap();
        assert!(matches!(
            &session.events[0],
            SessionEvent::BreakpointPaused { breakpoint_id } if breakpoint_id == "bp-1"
        ));
    }

    #[tokio::test]
    async fn record_response_stores_all_fields() {
        let sm = SessionManager::new(10_000);
        sm.record_request("id1".to_string(), req("/x"));
        let metrics = InspectionMetrics {
            latency_ms: 42,
            request_size_bytes: 10,
            response_size_bytes: 20,
            status_code: 404,
            ttfb_ms: 0,
            body_ms: 0,
            ..Default::default()
        };
        sm.record_response("id1".to_string(), res("/x", 404), metrics);
        sm.flush().await;
        let session = sm.get_session("id1").unwrap();
        let m = session.metrics.unwrap();
        assert_eq!(m.latency_ms, 42);
        assert_eq!(m.status_code, 404);
        assert_eq!(m.request_size_bytes, 10);
        assert_eq!(m.response_size_bytes, 20);
    }

    /// Lists ask only for what changed, so anything else would stay as it was.
    #[tokio::test]
    async fn every_change_is_dated() {
        let sm = SessionManager::new(10_000);
        let request = RequestContext {
            method: "WS".to_string(),
            ..req("/live")
        };
        sm.record_request("id1".to_string(), request);
        let frame = WsFrame {
            direction: WsDirection::ClientToServer,
            opcode: 1,
            payload_len: 2,
            payload_text: Some("hi".to_string()),
            payload_hex: None,
            timestamp: Utc::now(),
        };
        let changes: [&dyn Fn(); 7] = [
            &|| sm.append_ws_frame("id1", frame.clone()),
            &|| sm.append_event("id1", SessionEvent::TunnelOpened),
            &|| sm.record_request_body("id1", "body".into(), 4),
            &|| sm.update_inspector_data("id1", InspectorData::default()),
            &|| sm.begin_response("id1", res("/live", 200)),
            &|| sm.append_response_body("id1", "chunk".into()),
            &|| sm.record_response("id1".to_string(), res("/live", 200), Default::default()),
        ];
        let mut last = None;
        for (index, change) in changes.iter().enumerate() {
            tokio::time::sleep(std::time::Duration::from_millis(2)).await;
            change();
            sm.flush().await;
            let updated_at = sm.get_session("id1").unwrap().updated_at;
            assert!(updated_at > last, "change {index}");
            last = updated_at;
        }
    }

    #[tokio::test]
    async fn get_session_returns_none_for_missing_id() {
        let sm = SessionManager::new(10_000);
        assert!(sm.get_session("does-not-exist").is_none());
    }

    #[tokio::test]
    async fn clear_sessions_empties_store() {
        let sm = SessionManager::new(10_000);
        sm.record_request("a".to_string(), req("/a"));
        sm.record_request("b".to_string(), req("/b"));
        sm.flush().await;
        assert_eq!(sm.get_all_sessions().len(), 2);
        sm.clear_sessions();
        sm.flush().await;
        assert!(sm.get_all_sessions().is_empty());
    }

    #[tokio::test]
    async fn save_and_load_roundtrip() {
        let sm = SessionManager::new(10_000);
        let request = RequestContext {
            full_size: Some(9),
            ..req("/save-test")
        };
        sm.record_request("id1".to_string(), request);

        let path = std::env::temp_dir().join("oproxy_session_roundtrip_test.json");
        sm.save_to_file(&path).await.expect("save failed");

        let sm2 = SessionManager::new(10_000);
        sm2.load_from_file(&path).await.expect("load failed");
        let sessions = sm2.get_all_sessions();
        assert_eq!(sessions.len(), 1);
        assert_eq!(sessions[0].id, "id1");
        assert_eq!(sessions[0].request.uri, "/save-test");
        assert_eq!(sessions[0].request.full_size, Some(9));

        let _ = tokio::fs::remove_file(&path).await;
    }

    #[tokio::test]
    async fn load_from_nonexistent_file_returns_error() {
        let sm = SessionManager::new(10_000);
        let result = sm
            .load_from_file(Path::new("/nonexistent/path/sessions.json"))
            .await;
        assert!(result.is_err());
    }

    #[tokio::test]
    async fn duplicate_id_overwrites_previous_exchange() {
        let sm = SessionManager::new(10_000);
        sm.record_request("id1".to_string(), req("/first"));
        sm.record_request("id1".to_string(), req("/second"));
        sm.flush().await;
        let all = sm.get_all_sessions();
        assert_eq!(all.len(), 1);
        assert_eq!(all[0].request.uri, "/second");
    }

    #[tokio::test]
    async fn session_cap_evicts_oldest_when_full() {
        let cap = 5;
        let sm = SessionManager::new(cap);
        for i in 0..cap {
            sm.record_request(format!("id-{}", i), req(&format!("/{}", i)));
        }
        sm.flush().await;
        assert_eq!(sm.get_all_sessions().len(), cap);
        sm.record_request("id-new".to_string(), req("/new"));
        sm.flush().await;
        let all = sm.get_all_sessions();
        assert_eq!(all.len(), cap, "must not grow past cap");
        let ids: Vec<_> = all.iter().map(|e| e.id.as_str()).collect();
        assert_eq!(ids, ["id-1", "id-2", "id-3", "id-4", "id-new"]);
        assert!(sm.get_session("id-0").is_none());
    }

    /// Without a tag, what a rule did looks like what the client or the server sent.
    #[tokio::test]
    async fn rules_that_changed_something_are_in_the_tags() {
        let target = |source| RequestFlowEvent::TargetSelected {
            source,
            target: "http://b.test".into(),
            rule_id: None,
            rule_name: None,
        };
        let applied = |rule_kind, summary: &str| RequestFlowEvent::RuleApplied {
            rule_kind,
            rule_id: "1".into(),
            rule_name: "a".into(),
            summary: summary.into(),
        };
        let modified = |rule_kind| RequestFlowEvent::ResponseModified {
            rule_kind,
            rule_id: "1".into(),
            rule_name: "a".into(),
            summary: "changed".into(),
        };
        let aborted = RequestFlowEvent::ShortCircuited {
            reason: FlowShortCircuitReason::LuaAbort,
            status: 418,
            rule_id: None,
            rule_name: None,
        };
        for (events, tags) in [
            (
                vec![target(FlowTargetSource::MapRemote)],
                vec!["map-remote"],
            ),
            (
                vec![target(FlowTargetSource::DnsOverride)],
                vec!["dns-override"],
            ),
            (vec![applied(FlowRuleKind::Lua, "ran")], vec!["lua"]),
            (vec![modified(FlowRuleKind::Lua), aborted], vec!["lua"]),
            (
                vec![applied(FlowRuleKind::Breakpoint, EDITED)],
                vec!["edited"],
            ),
            (vec![modified(FlowRuleKind::Breakpoint)], vec!["edited"]),
            (
                vec![
                    applied(FlowRuleKind::Breakpoint, "continued request"),
                    target(FlowTargetSource::OriginalHost),
                ],
                vec![],
            ),
        ] {
            let sm = SessionManager::new(10);
            let mut request = req("/");
            request.flow = events.clone();
            sm.record_request("asked".into(), request);
            sm.record_request("answered".into(), req("/"));
            let reply = ResponseContext {
                flow: events.clone(),
                ..res("/", 200)
            };
            sm.record_response("answered".into(), reply, InspectionMetrics::default());
            sm.flush().await;
            for id in ["asked", "answered"] {
                let session = sm.get_session(id).unwrap();
                assert_eq!(session.tags, tags, "{id}: {events:?}");
                assert!(session.flow.ends_with(&events), "{id}: {events:?}");
            }
        }
    }

    /// Every request would otherwise wait longer once the list is full.
    #[tokio::test]
    async fn recording_is_as_fast_with_a_full_list() {
        const CAP: usize = 20_000;
        const BATCH: usize = 1_000;
        // Everything is over the budget, so that the emptied ones must be skipped as well.
        let sm = SessionManager::with_body_budget(CAP, 1);
        let record = async |from: usize| {
            let started = std::time::Instant::now();
            for i in from..from + BATCH {
                sm.record_request(i.to_string(), req("/"));
            }
            sm.flush().await;
            started.elapsed()
        };
        let mut batches = Vec::new();
        for from in (0..CAP + 5 * BATCH).step_by(BATCH) {
            batches.push(record(from).await);
        }

        let (filling, full) = batches.split_at(CAP / BATCH);
        let (empty, full) = (filling[..5].iter().min(), full.iter().min());
        assert!(
            full.unwrap() < &(*empty.unwrap() * 5),
            "{empty:?} at first, {full:?} when full"
        );
    }

    /// Copying the whole list holds up everything that is being recorded.
    #[tokio::test]
    async fn readers_share_sessions_and_keep_what_they_read() {
        let sm = SessionManager::new(10);
        sm.record_request("id".to_string(), req("/a"));
        sm.flush().await;
        let (first, second) = (sm.get_all_sessions(), sm.get_all_sessions());
        assert!(Arc::ptr_eq(&first[0], &second[0]));

        assert!(sm.annotate("id", Some("later".into()), None).await);

        assert_eq!(first[0].note, None);
        assert_eq!(sm.get_all_sessions()[0].note.as_deref(), Some("later"));
    }

    #[tokio::test]
    async fn the_body_budget_follows_evictions_replacements_and_late_bodies() {
        let sm = SessionManager::with_body_budget(3, 10);
        let record = |id: &str, body: &'static [u8]| {
            let body = bytes::Bytes::from_static(body);
            sm.record_request(id.to_string(), RequestContext { body, ..req("/") });
        };
        let kept = async || {
            sm.flush().await;
            let all = sm.get_all_sessions();
            let size = |e: &Arc<Exchange>| (e.id.clone(), e.request.body.len());
            all.iter().map(size).collect::<Vec<_>>()
        };
        for id in ["a", "b", "c", "d"] {
            record(id, b"1234");
        }
        let expect = |sizes: [(&str, usize); 3]| sizes.map(|(id, n)| (id.to_string(), n));
        assert_eq!(kept().await, expect([("b", 0), ("c", 4), ("d", 4)]));

        // One that was emptied gets a body again, and is then the oldest with one.
        sm.record_request_body("b", bytes::Bytes::from_static(b"12"), 2);
        assert_eq!(kept().await, expect([("b", 2), ("c", 4), ("d", 4)]));
        sm.record_request_body("d", bytes::Bytes::from_static(b"12345"), 5);
        assert_eq!(kept().await, expect([("b", 0), ("c", 4), ("d", 5)]));

        // Replacing one frees what it held.
        record("c", b"12345");
        assert_eq!(kept().await, expect([("b", 0), ("c", 5), ("d", 5)]));
        record("e", b"");
        record("f", b"");
        record("g", b"1234567890");
        assert_eq!(kept().await, expect([("e", 0), ("f", 0), ("g", 10)]));
    }

    #[tokio::test]
    async fn body_budget_drops_oldest_bodies_but_keeps_metadata() {
        let sm = SessionManager::with_body_budget(10, 24);
        sm.record_request(
            "old".to_string(),
            RequestContext {
                body: bytes::Bytes::from_static(b"old-request-body"),
                ..req("/old")
            },
        );
        sm.record_response(
            "old".to_string(),
            ResponseContext {
                body: bytes::Bytes::from_static(b"old-response-body"),
                ..res("/old", 200)
            },
            Default::default(),
        );
        sm.record_request("new".to_string(), req("/new"));
        sm.flush().await;

        let old = sm.get_session("old").unwrap();
        let new = sm.get_session("new").unwrap();

        assert_eq!(old.request.uri, "/old");
        assert_eq!(old.response.as_ref().unwrap().status, 200);
        assert!(old.request.body.is_empty());
        assert!(old.response.as_ref().unwrap().body.is_empty());
        // Otherwise it would look as if there had been none.
        assert_eq!(old.tags, [BODIES_DROPPED]);
        assert_eq!(old.request.full_size, Some(16));
        assert!(new.tags.is_empty());
        assert_eq!(new.request.body_text(), "body");
    }

    /// Replies that never end would otherwise fill the memory.
    #[tokio::test]
    async fn arriving_replies_count_towards_the_body_budget() {
        let sm = SessionManager::with_body_budget(10, 20);
        for id in ["old", "new"] {
            sm.record_request(id.to_string(), RequestContext::default());
            sm.begin_response(id, res("/live", 200));
        }
        let kept = async |id| {
            sm.flush().await;
            sm.get_session(id).unwrap().response.unwrap().body.len()
        };
        sm.append_response_body("old", bytes::Bytes::from_static(b"ten bytes!"));
        sm.append_response_body("new", bytes::Bytes::from_static(b"ten bytes!"));
        assert_eq!((kept("old").await, kept("new").await), (10, 10));
        // The end of a reply brings the whole body again.
        let mut whole = res("/live", 200);
        whole.body = bytes::Bytes::from_static(b"ten bytes!");
        sm.record_response("old".to_string(), whole, InspectionMetrics::default());
        assert_eq!((kept("old").await, kept("new").await), (10, 10));
        sm.append_response_body("new", bytes::Bytes::from_static(b"!"));
        assert_eq!((kept("old").await, kept("new").await), (0, 11));
    }

    /// They count twice: once as a frame and once as an event.
    #[tokio::test]
    async fn web_socket_messages_count_towards_the_body_budget() {
        let sm = SessionManager::with_body_budget(10, 30);
        for id in ["old", "new"] {
            sm.record_request(id.to_string(), RequestContext::default());
        }
        let text = |id| {
            let frames = sm.get_session(id).unwrap().ws_frames;
            frames.into_iter().map(|frame| frame.payload_text).collect()
        };
        let frame = WsFrame {
            timestamp: Utc::now(),
            direction: WsDirection::ClientToServer,
            opcode: 1,
            payload_len: 10,
            payload_text: Some("ten bytes!".into()),
            payload_hex: None,
        };
        sm.append_ws_frame("old", frame.clone());
        sm.append_ws_frame("old", frame.clone());
        sm.append_ws_frame("new", frame);
        sm.flush().await;
        let (old, new): (Vec<_>, Vec<_>) = (text("old"), text("new"));
        assert_eq!(old, [None, None]);
        assert_eq!(new, [Some("ten bytes!".into())]);
    }

    #[tokio::test]
    async fn subscribe_fires_on_record_request() {
        let sm = SessionManager::new(10_000);
        let mut rx = sm.subscribe();
        sm.record_request("id1".to_string(), req("/ping"));
        sm.flush().await;
        let change = rx
            .try_recv()
            .expect("subscriber should receive notification");
        assert_eq!(change.kind, SessionChangeKind::RequestCaptured);
        assert_eq!(change.session_id.as_deref(), Some("id1"));
    }

    #[tokio::test]
    async fn get_all_sessions_returns_insertion_order() {
        let sm = SessionManager::new(10_000);
        for i in 0..5u32 {
            sm.record_request(format!("id-{}", i), req(&format!("/{}", i)));
        }
        sm.flush().await;
        let all = sm.get_all_sessions();
        for (i, e) in all.iter().enumerate() {
            assert_eq!(e.id, format!("id-{}", i));
        }
    }

    #[tokio::test]
    async fn record_request_has_no_updated_at() {
        let sm = SessionManager::new(10_000);
        sm.record_request("id1".to_string(), req("/test"));
        sm.flush().await;
        let session = sm.get_session("id1").unwrap();
        assert!(
            session.updated_at.is_none(),
            "updated_at must be None until a response arrives"
        );
    }

    #[tokio::test]
    async fn record_response_sets_updated_at() {
        let sm = SessionManager::new(10_000);
        sm.record_request("id1".to_string(), req("/test"));
        let before = Utc::now();
        sm.record_response("id1".to_string(), res("/test", 200), Default::default());
        sm.flush().await;
        let after = Utc::now();
        let session = sm.get_session("id1").unwrap();
        let updated_at = session
            .updated_at
            .expect("updated_at must be set after record_response");
        assert!(
            updated_at >= before && updated_at <= after,
            "updated_at must be recent"
        );
    }

    // ── annotations ──────────────────────────────────────────────────────────

    #[tokio::test]
    async fn annotate_stores_note_and_tags() {
        let sm = SessionManager::new(10_000);
        sm.record_request("id1".to_string(), req("/test"));
        let ok = sm
            .annotate(
                "id1",
                Some("auth bug".to_string()),
                Some(vec!["auth".to_string(), "bug".to_string()]),
            )
            .await;
        assert!(ok);
        let ex = sm.get_session("id1").unwrap();
        assert_eq!(ex.note.as_deref(), Some("auth bug"));
        assert_eq!(ex.tags, vec!["auth", "bug"]);
    }

    #[tokio::test]
    async fn annotate_partial_note_only_leaves_tags_unchanged() {
        let sm = SessionManager::new(10_000);
        sm.record_request("id1".to_string(), req("/test"));
        sm.annotate("id1", None, Some(vec!["existing".to_string()]))
            .await;
        sm.annotate("id1", Some("new note".to_string()), None).await;
        let ex = sm.get_session("id1").unwrap();
        assert_eq!(ex.note.as_deref(), Some("new note"));
        assert_eq!(ex.tags, vec!["existing"]);
    }

    #[tokio::test]
    async fn annotate_partial_tags_only_leaves_note_unchanged() {
        let sm = SessionManager::new(10_000);
        sm.record_request("id1".to_string(), req("/test"));
        sm.annotate("id1", Some("original".to_string()), None).await;
        sm.annotate("id1", None, Some(vec!["new-tag".to_string()]))
            .await;
        let ex = sm.get_session("id1").unwrap();
        assert_eq!(ex.note.as_deref(), Some("original"));
        assert_eq!(ex.tags, vec!["new-tag"]);
    }

    #[tokio::test]
    async fn annotate_empty_string_clears_note() {
        let sm = SessionManager::new(10_000);
        sm.record_request("id1".to_string(), req("/test"));
        sm.annotate("id1", Some("note".to_string()), None).await;
        sm.annotate("id1", Some(String::new()), None).await;
        let ex = sm.get_session("id1").unwrap();
        assert!(ex.note.is_none());
    }

    #[tokio::test]
    async fn annotate_empty_tags_clears_tags() {
        let sm = SessionManager::new(10_000);
        sm.record_request("id1".to_string(), req("/test"));
        sm.annotate("id1", None, Some(vec!["tag".to_string()]))
            .await;
        sm.annotate("id1", None, Some(vec![])).await;
        let ex = sm.get_session("id1").unwrap();
        assert!(ex.tags.is_empty());
    }

    #[tokio::test]
    async fn annotate_keeps_the_tags_of_incomplete_bodies() {
        for mark in BODY_TAGS {
            let sm = SessionManager::new(10);
            sm.record_request("id1".to_string(), req("/test"));
            for (tags, expected) in [
                (vec!["old", mark], vec!["old", mark]),
                (vec!["new"], vec!["new", mark]),
                (vec![mark], vec![mark]),
                (vec![], vec![mark]),
            ] {
                let tags = tags.into_iter().map(String::from).collect();
                sm.annotate("id1", None, Some(tags)).await;
                assert_eq!(sm.get_session("id1").unwrap().tags, expected);
            }
        }
    }

    #[tokio::test]
    async fn annotate_missing_session_returns_false() {
        let sm = SessionManager::new(10_000);
        let ok = sm
            .annotate("nonexistent", Some("note".to_string()), None)
            .await;
        assert!(!ok);
    }

    #[tokio::test]
    async fn annotate_sets_updated_at() {
        let sm = SessionManager::new(10_000);
        sm.record_request("id1".to_string(), req("/test"));
        let before = Utc::now();
        sm.annotate("id1", Some("note".to_string()), None).await;
        let after = Utc::now();
        let ex = sm.get_session("id1").unwrap();
        let ua = ex.updated_at.unwrap();
        assert!(ua >= before && ua <= after);
    }

    #[tokio::test]
    async fn annotate_triggers_sse_notification() {
        let sm = SessionManager::new(10_000);
        let mut rx = sm.subscribe();
        sm.record_request("id1".to_string(), req("/test"));
        // Flush so the record_request notification is in the broadcast buffer.
        sm.flush().await;
        let _ = rx.try_recv(); // drain record_request notification
        sm.annotate("id1", Some("note".to_string()), None).await;
        let change = rx.try_recv().expect("annotate must fire SSE notification");
        assert_eq!(change.kind, SessionChangeKind::SessionUpdated);
        assert_eq!(change.session_id.as_deref(), Some("id1"));
    }

    #[tokio::test]
    async fn annotation_roundtrip_through_save_load() {
        let sm = SessionManager::new(10_000);
        sm.record_request("id1".to_string(), req("/save-annot-test"));
        sm.annotate(
            "id1",
            Some("important".to_string()),
            Some(vec!["prod".to_string()]),
        )
        .await;

        let path = std::env::temp_dir().join("oproxy_annot_roundtrip_test.json");
        sm.save_to_file(&path).await.expect("save failed");

        let sm2 = SessionManager::new(10_000);
        sm2.load_from_file(&path).await.expect("load failed");
        let ex = sm2.get_session("id1").unwrap();
        assert_eq!(ex.note.as_deref(), Some("important"));
        assert_eq!(ex.tags, vec!["prod"]);

        let _ = tokio::fs::remove_file(&path).await;
    }

    // ── InspectionMetrics waterfall fields ───────────────────────────────────

    #[test]
    fn inspection_metrics_optional_timing_fields_default_to_none() {
        let m: InspectionMetrics = Default::default();
        assert!(m.dns_ms.is_none());
        assert!(m.tcp_connect_ms.is_none());
        assert!(m.tls_ms.is_none());
    }

    #[test]
    fn inspection_metrics_timing_fields_roundtrip_via_serde() {
        let m = InspectionMetrics {
            latency_ms: 120,
            request_size_bytes: 256,
            response_size_bytes: 1024,
            status_code: 200,
            ttfb_ms: 80,
            body_ms: 40,
            dns_ms: Some(10),
            tcp_connect_ms: Some(15),
            tls_ms: Some(25),
            protocol: None,
            ..Default::default()
        };
        let json = serde_json::to_string(&m).unwrap();
        let m2: InspectionMetrics = serde_json::from_str(&json).unwrap();
        assert_eq!(m2.dns_ms, Some(10));
        assert_eq!(m2.tcp_connect_ms, Some(15));
        assert_eq!(m2.tls_ms, Some(25));
    }

    #[test]
    fn inspection_metrics_absent_timing_fields_omitted_from_json() {
        let m = InspectionMetrics {
            latency_ms: 10,
            ..Default::default()
        };
        let json = serde_json::to_string(&m).unwrap();
        assert!(
            !json.contains("dns_ms"),
            "absent optional fields must not appear in JSON"
        );
        assert!(!json.contains("tcp_connect_ms"));
        assert!(!json.contains("tls_ms"));
    }

    #[tokio::test]
    async fn record_response_with_timing_metrics_stores_optional_fields() {
        let sm = SessionManager::new(10_000);
        sm.record_request("id1".to_string(), req("/test"));
        let metrics = InspectionMetrics {
            latency_ms: 120,
            request_size_bytes: 0,
            response_size_bytes: 0,
            status_code: 200,
            ttfb_ms: 80,
            body_ms: 40,
            dns_ms: Some(5),
            tcp_connect_ms: Some(10),
            tls_ms: Some(20),
            protocol: None,
            ..Default::default()
        };
        sm.record_response("id1".to_string(), res("/test", 200), metrics);
        sm.flush().await;
        let ex = sm.get_session("id1").unwrap();
        let m = ex.metrics.unwrap();
        assert_eq!(m.dns_ms, Some(5));
        assert_eq!(m.tcp_connect_ms, Some(10));
        assert_eq!(m.tls_ms, Some(20));
    }

    #[tokio::test]
    async fn import_sessions_preserves_existing_updated_at() {
        let sm = SessionManager::new(10_000);
        let fixed_time = Utc::now() - chrono::Duration::hours(2);
        let exchange = Exchange {
            id: "imported".to_string(),
            timestamp: fixed_time,
            updated_at: Some(fixed_time),
            request: req("/imported"),
            response: None,
            metrics: None,
            source: SessionSource::Proxy,
            ws_frames: vec![],
            events: vec![],
            flow: vec![],
            note: None,
            tags: vec![],
            inspector_data: None,
            paused_at: None,
            connection_id: None,
            stream_id: None,
            downstream_protocol: None,
            protocol_context: None,
        };
        sm.import_sessions(vec![exchange]);
        sm.flush().await;
        let session = sm.get_session("imported").unwrap();
        assert_eq!(session.updated_at, Some(fixed_time));
    }
}
