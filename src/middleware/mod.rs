use async_trait::async_trait;
use bytes::Bytes;
use serde::{Deserialize, Serialize};
use std::borrow::Cow;
use std::collections::HashMap;

use crate::core::engine::is_binary_content_type;
use crate::session::RequestFlowEvent;

const MAX_FLOW_EVENTS: usize = 64;
const MAX_FLOW_SUMMARY_CHARS: usize = 200;

/// An ordered, duplicate-preserving, case-insensitive collection of HTTP headers.
///
/// HTTP allows several headers with the same field name (e.g. multiple
/// `Set-Cookie`), but a `HashMap<String, String>` silently collapses them to a
/// single value. `HeaderMap` keeps every entry in insertion order so that the
/// engine can forward all of them to the client/upstream intact.
///
/// Field names are normalised to lowercase on insert and all lookups are
/// case-insensitive, matching HTTP's case-insensitive header semantics. The
/// API mirrors the subset of `HashMap` used across the codebase
/// (`get`/`insert`/`remove`/`contains_key`/`iter`/…) so it is a near drop-in,
/// with [`append`](HeaderMap::append)/[`get_all`](HeaderMap::get_all) added for
/// the multi-value cases.
///
/// Backed by a `Vec`, so lookups are O(n) over the entries. That is the right
/// tradeoff here: header counts per message are small, insertion order must be
/// preserved, and a linear scan with `eq_ignore_ascii_case` avoids both hashing
/// and the per-lookup allocation a normalised-key `HashMap` would require.
///
/// # Examples
///
/// ```
/// use oproxy::middleware::HeaderMap;
///
/// let mut headers = HeaderMap::new();
/// headers.append("Set-Cookie", "a=1");
/// headers.append("set-cookie", "b=2"); // case-insensitive, both kept
///
/// assert_eq!(headers.get("SET-COOKIE"), Some(&"a=1".to_string()));
/// assert_eq!(headers.get_all("set-cookie").count(), 2);
///
/// // `insert` collapses to a single value, unlike `append`.
/// headers.insert("set-cookie", "c=3");
/// assert_eq!(headers.get_all("set-cookie").count(), 1);
/// ```
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct HeaderMap {
    entries: Vec<(String, String)>,
}

impl HeaderMap {
    pub fn new() -> Self {
        Self::default()
    }

    /// First value for `key` (case-insensitive), if any.
    pub fn get(&self, key: &str) -> Option<&String> {
        self.entries
            .iter()
            .find(|(n, _)| n.eq_ignore_ascii_case(key))
            .map(|(_, v)| v)
    }

    /// All values for `key` (case-insensitive), in insertion order.
    pub fn get_all<'a>(&'a self, key: &str) -> impl Iterator<Item = &'a String> + 'a {
        let k = key.to_ascii_lowercase();
        self.entries
            .iter()
            .filter(move |(n, _)| *n == k)
            .map(|(_, v)| v)
    }

    /// Replace every existing value for `key` with a single `value`
    /// (HashMap-like semantics). Returns the previous first value, if any.
    pub fn insert(&mut self, key: impl Into<String>, value: impl Into<String>) -> Option<String> {
        let k = key.into().to_ascii_lowercase();
        let prev = self.remove(&k);
        self.entries.push((k, value.into()));
        prev
    }

    /// Append a value for `key` without disturbing existing entries — this is
    /// what preserves multi-valued headers such as `Set-Cookie`.
    pub fn append(&mut self, key: impl Into<String>, value: impl Into<String>) {
        self.entries
            .push((key.into().to_ascii_lowercase(), value.into()));
    }

    /// Remove all entries for `key`, returning the first removed value.
    pub fn remove(&mut self, key: &str) -> Option<String> {
        let mut removed = None;
        self.entries.retain(|(n, v)| {
            if n.eq_ignore_ascii_case(key) {
                if removed.is_none() {
                    removed = Some(v.clone());
                }
                false
            } else {
                true
            }
        });
        removed
    }

    pub fn contains_key(&self, key: &str) -> bool {
        self.entries
            .iter()
            .any(|(n, _)| n.eq_ignore_ascii_case(key))
    }

    pub fn iter(&self) -> impl Iterator<Item = (&String, &String)> {
        self.entries.iter().map(|(n, v)| (n, v))
    }

    pub fn len(&self) -> usize {
        self.entries.len()
    }

    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    /// Retain only entries for which `f(name, value)` returns true.
    pub fn retain(&mut self, mut f: impl FnMut(&str, &str) -> bool) {
        self.entries.retain(|(n, v)| f(n, v));
    }
}

/// Applies an edited copy of a message to the original.
///
/// Scripts and breakpoints edit a flat copy in which repeated headers collapse
/// to one, so headers they left alone keep all their values, such as several
/// `Set-Cookie`. A new body corrects the declared length.
pub(crate) fn apply_message_edits(
    headers: &mut HeaderMap,
    body: &mut Bytes,
    edited_headers: HeaderMap,
    edited_body: Bytes,
) {
    let original: HashMap<String, String> = headers.clone().into();
    headers.retain(|name, _| edited_headers.contains_key(name));
    for (name, value) in edited_headers {
        if original.get(&name) != Some(&value) {
            headers.insert(name, value);
        }
    }
    if *body != edited_body {
        *body = edited_body;
        if headers.contains_key("content-length") {
            headers.insert("content-length", body.len().to_string());
        }
    }
}

impl<'a> IntoIterator for &'a HeaderMap {
    type Item = (&'a String, &'a String);
    type IntoIter = std::iter::Map<
        std::slice::Iter<'a, (String, String)>,
        fn(&'a (String, String)) -> (&'a String, &'a String),
    >;
    fn into_iter(self) -> Self::IntoIter {
        self.entries.iter().map(|(n, v)| (n, v))
    }
}

impl IntoIterator for HeaderMap {
    type Item = (String, String);
    type IntoIter = std::vec::IntoIter<(String, String)>;
    fn into_iter(self) -> Self::IntoIter {
        self.entries.into_iter()
    }
}

impl FromIterator<(String, String)> for HeaderMap {
    fn from_iter<T: IntoIterator<Item = (String, String)>>(iter: T) -> Self {
        let mut map = HeaderMap::new();
        for (k, v) in iter {
            map.append(k, v);
        }
        map
    }
}

impl Extend<(String, String)> for HeaderMap {
    fn extend<T: IntoIterator<Item = (String, String)>>(&mut self, iter: T) {
        for (k, v) in iter {
            self.append(k, v);
        }
    }
}

impl From<HashMap<String, String>> for HeaderMap {
    fn from(map: HashMap<String, String>) -> Self {
        map.into_iter().collect()
    }
}

impl From<HeaderMap> for HashMap<String, String> {
    /// Collapses duplicate field names (last value wins). Used at the
    /// serialization/export boundary where a JSON object cannot hold duplicates.
    fn from(headers: HeaderMap) -> Self {
        headers.entries.into_iter().collect()
    }
}

impl Serialize for HeaderMap {
    /// Serialized as a JSON object for backward compatibility with stored
    /// sessions/exports. A JSON object cannot hold duplicate keys, so duplicate
    /// field names collapse (last value wins) — multi-value preservation lives in
    /// the live proxy path, not the persisted representation.
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let map: HashMap<&str, &str> = self
            .entries
            .iter()
            .map(|(k, v)| (k.as_str(), v.as_str()))
            .collect();
        serializer.collect_map(map)
    }
}

impl<'de> Deserialize<'de> for HeaderMap {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        Ok(HashMap::<String, String>::deserialize(deserializer)?.into())
    }
}

/// Whether the body bytes are compressed or otherwise content-encoded.
pub(crate) fn is_content_encoded(headers: &HeaderMap) -> bool {
    headers.iter().any(|(name, value)| {
        name.eq_ignore_ascii_case("content-encoding")
            && value.split(',').any(|coding| {
                let coding = coding.trim();
                !coding.is_empty() && !coding.eq_ignore_ascii_case("identity")
            })
    })
}

fn content_type_of(headers: &HeaderMap) -> String {
    headers.get("content-type").cloned().unwrap_or_default()
}

/// A response a middleware wants the engine to return immediately instead of
/// forwarding upstream (mock, map-local, Lua `abort()`, breakpoint timeout, …).
///
/// This is the typed replacement for the old `x-oproxy-mock-response` header
/// protocol: the body is carried as raw [`Bytes`] so binary payloads survive
/// without a base64 round-trip, and nothing leaks into the forwarded headers.
#[derive(Debug, Clone)]
pub struct ServedMock {
    pub rule_id: String,
    pub behavior: String,
}

#[derive(Debug, Clone)]
pub struct InterceptedResponse {
    pub status: u16,
    pub headers: HeaderMap,
    pub body: Bytes,
    /// Session tags to attach when this response is recorded (e.g. "mock").
    pub tags: Vec<String>,
    /// Metadata for terminal mock behaviors. Kept separate from tags so the
    /// session event stream can record the exact rule and behavior type.
    pub served_mock: Option<ServedMock>,
}

/// A captured request.
///
/// `body` is the single source of truth, stored as raw [`Bytes`]. There is no
/// separate string copy to keep in sync — text-oriented middleware read a lossy
/// view via [`RequestContext::body_text`] and write through
/// [`RequestContext::set_body_text`], both of which operate on the same bytes.
///
/// In JSON, `body` is text, or base64 marked with `body_encoding` when text would
/// lose bytes. See [`body`].
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(into = "RequestContextWire", try_from = "RequestContextWire")]
pub struct RequestContext {
    pub method: String,
    pub uri: String,
    pub headers: HeaderMap,
    pub body: Bytes,
    pub host: String,
    // ── Internal middleware ↔ engine side-channel ───────────────────────────────
    // The fields below replace the former `x-oproxy-*` pseudo-header protocol.
    // They are in-memory only (never serialised) so they can never leak to the
    // upstream server or into recordings/exports.
    /// Upstream target override (Routing / DNS override / MITM). When set the
    /// engine forwards here instead of the request's original host.
    pub destination: Option<String>,
    /// Session id assigned by InspectionMiddleware, used to correlate the
    /// response back to the exact request even under concurrent same-URI traffic.
    pub session_id: Option<String>,
    /// Set by CaptureFilterMiddleware to suppress session recording for this host.
    pub skip_recording: bool,
    /// Short-circuit response set by Mock / map-local / Lua / breakpoint timeout.
    /// When present the engine returns it instead of forwarding upstream.
    pub mock_response: Option<InterceptedResponse>,
    /// Parsed inspector data (JWT / GraphQL / gRPC) populated by the inspector
    /// middlewares and consumed by InspectionMiddleware.
    pub inspector: crate::session::InspectorData,
    /// Downstream connection identity, set by the transport accept loop and
    /// recorded onto the `Exchange` by InspectionMiddleware. In-memory
    /// only — never serialised into recordings or sent upstream.
    pub connection_id: Option<String>,
    pub stream_id: Option<u64>,
    pub downstream_protocol: Option<String>,
    /// IP address and port of the downstream client (e.g. "127.0.0.1:54321").
    /// Populated from the TCP DownstreamPeer extension; serialised into recordings
    /// so the UI can show "Remote Address" in the session detail panel.
    pub remote_addr: Option<String>,
    /// Typed protocol identity for matching/planning. This is the canonical
    /// in-memory protocol side channel; the legacy flattened fields above remain
    /// for current UI/API compatibility.
    pub protocol_context: Option<crate::core::forward::ProtocolContext>,
    /// Set by `UnifiedRewriteMiddleware::on_request` when a matched rule
    /// actually mutated the request (headers, query, host, path, or body).
    /// The engine seeds the corresponding `ResponseContext.tags` with
    /// `"rewrite"` from this flag so the recorded exchange is tagged even
    /// when the rewrite only touched the request side. In-memory only.
    pub rewritten: bool,
    /// Concise decision trace accumulated during request handling and persisted
    /// by inspection/session recording. In-memory only until the session record
    /// is written.
    #[serde(skip)]
    pub flow: Vec<RequestFlowEvent>,
}

impl RequestContext {
    /// Lossy UTF-8 view of the body for text-oriented inspection/modification.
    pub fn body_text(&self) -> Cow<'_, str> {
        String::from_utf8_lossy(&self.body)
    }

    /// Replace the body from a text value (the single source of truth).
    pub fn set_body_text(&mut self, text: impl Into<String>) {
        self.body = Bytes::from(text.into());
    }

    /// Takes over the parts a user can edit. Session and connection details
    /// stay, because an edited copy does not carry them. So does the route,
    /// unless the edit names another host.
    pub(crate) fn apply_edits(&mut self, edited: RequestContext) {
        self.method = edited.method;
        apply_message_edits(
            &mut self.headers,
            &mut self.body,
            edited.headers,
            edited.body,
        );
        let (current, _) = split_origin(&self.uri);
        let (origin, target) = split_origin(&edited.uri);
        let new_host = match origin.split_once("://") {
            Some((_, host)) if origin != current => Some(host),
            _ => (edited.host != self.host).then_some(edited.host.as_str()),
        };
        // A path alone keeps the server.
        let origin = if origin.is_empty() { current } else { origin };
        self.uri = format!("{origin}{target}");
        if let Some(host) = new_host {
            self.set_host(host);
        }
    }

    /// Sends the request to another host, over the same scheme.
    pub(crate) fn set_host(&mut self, host: &str) {
        let (origin, target) = split_origin(&self.uri);
        let destination = origin
            .split_once("://")
            .map(|(scheme, _)| format!("{scheme}://{host}"));
        if let Some(destination) = &destination {
            self.uri = format!("{destination}{target}");
        }
        self.destination = destination;
        self.host = host.to_string();
        self.headers.insert("host", host);
    }

    /// Whether two versions of a request look the same to its server.
    pub(crate) fn same_message(&self, other: &RequestContext) -> bool {
        self.method == other.method
            && self.uri == other.uri
            && self.headers == other.headers
            && self.body == other.body
    }

    pub fn push_flow(&mut self, event: RequestFlowEvent) {
        push_flow_event(&mut self.flow, event);
    }

    pub fn take_flow(&mut self) -> Vec<RequestFlowEvent> {
        std::mem::take(&mut self.flow)
    }
}

/// A captured response. See [`RequestContext`] — `body` is the single source of
/// truth as raw [`Bytes`].
///
/// In JSON, valid unencoded text remains a string. Binary, content-encoded,
/// or non-UTF-8 retained bytes use base64 with `body_encoding: "base64"`.
/// Original HTTP headers are preserved. Unmarked historical records retain
/// their legacy content-type-based decoding behavior.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(into = "ResponseContextWire", try_from = "ResponseContextWire")]
pub struct ResponseContext {
    pub status: u16,
    pub headers: HeaderMap,
    pub body: Bytes,
    pub request_uri: String,
    // Injected by InspectionMiddleware during on_request; used in on_response for exact
    // session lookup so concurrent requests to the same URI don't overwrite each other.
    pub session_id: Option<String>,
    // Time from request send to response headers received (DNS+TCP+TLS+TTFB).
    pub ttfb_ms: u64,
    // Time to read response body after headers received.
    pub body_ms: u64,
    /// Session tags to attach when this exchange is recorded. Typed replacement
    /// for the former `x-oproxy-tags` response header. Not serialised.
    pub tags: Vec<String>,
    /// Host authority of the originating request (e.g. `api.example.com:8080`).
    /// Populated by the engine; not serialised. Used by rule-matching middleware
    /// so a Location's host/port conditions can be evaluated on responses.
    #[serde(skip)]
    pub request_host: String,
    /// HTTP method of the originating request. Populated by the engine; not serialised.
    #[serde(skip)]
    pub request_method: String,
    /// Negotiated upstream HTTP protocol (e.g. "HTTP/2"). Populated by the engine
    /// from the reqwest response version; carried to InspectionMiddleware which
    /// records it into `InspectionMetrics.protocol`. In-memory only.
    #[serde(skip)]
    pub protocol: Option<String>,
    /// Set by the engine on the streaming forward path so that the inspection
    /// middleware defers response recording to the [`BodyObserver`] instead of
    /// recording with an empty body in `on_response`. In-memory only.
    #[serde(skip)]
    pub response_body_observer_pending: bool,
    /// Set by the engine when it will record the response after all response
    /// middleware and terminal flow events have been applied. In-memory only.
    #[serde(skip)]
    pub terminal_recording_pending: bool,
    /// Typed protocol identity carried into response matching/recording. It is
    /// cloned from the originating request context by the engine.
    #[serde(skip)]
    pub protocol_context: Option<crate::core::forward::ProtocolContext>,
    /// Concise decision trace entries produced after the request has been
    /// recorded, usually by response middleware or the engine.
    #[serde(skip)]
    pub flow: Vec<RequestFlowEvent>,
    /// Headers that follow the body, such as the `grpc-status` of a call.
    #[serde(skip)]
    pub trailers: HeaderMap,
}

impl ResponseContext {
    /// Lossy UTF-8 view of the body for text-oriented inspection/modification.
    pub fn body_text(&self) -> Cow<'_, str> {
        String::from_utf8_lossy(&self.body)
    }

    /// Replace the body from a text value (the single source of truth).
    pub fn set_body_text(&mut self, text: impl Into<String>) {
        self.body = Bytes::from(text.into());
    }

    /// See [`RequestContext::apply_edits`].
    pub(crate) fn apply_edits(&mut self, edited: ResponseContext) {
        self.status = edited.status;
        apply_message_edits(
            &mut self.headers,
            &mut self.body,
            edited.headers,
            edited.body,
        );
    }

    pub fn push_flow(&mut self, event: RequestFlowEvent) {
        push_flow_event(&mut self.flow, event);
    }

    pub fn extend_flow(&mut self, events: Vec<RequestFlowEvent>) {
        for event in events {
            self.push_flow(event);
        }
    }
}

fn push_flow_event(events: &mut Vec<RequestFlowEvent>, event: RequestFlowEvent) {
    if events.len() >= MAX_FLOW_EVENTS {
        return;
    }
    events.push(truncate_flow_event(event));
}

fn truncate_summary(summary: String) -> String {
    if summary.chars().count() <= MAX_FLOW_SUMMARY_CHARS {
        return summary;
    }
    let mut truncated = summary
        .chars()
        .take(MAX_FLOW_SUMMARY_CHARS.saturating_sub(3))
        .collect::<String>();
    truncated.push_str("...");
    truncated
}

fn truncate_flow_event(event: RequestFlowEvent) -> RequestFlowEvent {
    match event {
        RequestFlowEvent::RuleApplied {
            rule_kind,
            rule_id,
            rule_name,
            summary,
        } => RequestFlowEvent::RuleApplied {
            rule_kind,
            rule_id,
            rule_name,
            summary: truncate_summary(summary),
        },
        RequestFlowEvent::ResponseModified {
            rule_kind,
            rule_id,
            rule_name,
            summary,
        } => RequestFlowEvent::ResponseModified {
            rule_kind,
            rule_id,
            rule_name,
            summary: truncate_summary(summary),
        },
        RequestFlowEvent::Failed { stage, message } => RequestFlowEvent::Failed {
            stage,
            message: truncate_summary(message),
        },
        other => other,
    }
}

// ── Wire representations ─────────────────────────────────────────────────────
// Only the persisted/observable fields appear here; the in-memory side-channel
// fields are reconstructed via `Default` on deserialize. The `body` field is a
// string on the wire (see the doc comments on the context types).

#[derive(Serialize, Deserialize)]
struct RequestContextWire {
    method: String,
    uri: String,
    headers: HashMap<String, String>,
    body: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    body_encoding: Option<String>,
    host: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    remote_addr: Option<String>,
}

impl From<RequestContext> for RequestContextWire {
    fn from(ctx: RequestContext) -> Self {
        let (body, body_encoding) = body::encode(&ctx.body, &ctx.headers);
        RequestContextWire {
            method: ctx.method,
            uri: ctx.uri,
            body,
            body_encoding,
            host: ctx.host,
            headers: ctx.headers.into(),
            remote_addr: ctx.remote_addr,
        }
    }
}

impl TryFrom<RequestContextWire> for RequestContext {
    type Error = String;

    fn try_from(wire: RequestContextWire) -> Result<Self, Self::Error> {
        Ok(RequestContext {
            method: wire.method,
            uri: wire.uri,
            headers: wire.headers.into(),
            body: body::decode(wire.body, wire.body_encoding.as_deref())?,
            host: wire.host,
            remote_addr: wire.remote_addr,
            ..Default::default()
        })
    }
}

#[derive(Serialize, Deserialize)]
struct ResponseContextWire {
    status: u16,
    headers: HashMap<String, String>,
    body: String,
    /// Encoding of retained bytes, independent of the original HTTP headers.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    body_encoding: Option<String>,
    request_uri: String,
    #[serde(default)]
    session_id: Option<String>,
    #[serde(default)]
    ttfb_ms: u64,
    #[serde(default)]
    body_ms: u64,
}

impl From<ResponseContext> for ResponseContextWire {
    fn from(ctx: ResponseContext) -> Self {
        let (body, body_encoding) = body::encode(&ctx.body, &ctx.headers);
        ResponseContextWire {
            status: ctx.status,
            headers: ctx.headers.into(),
            body,
            body_encoding,
            request_uri: ctx.request_uri,
            session_id: ctx.session_id,
            ttfb_ms: ctx.ttfb_ms,
            body_ms: ctx.body_ms,
        }
    }
}

impl TryFrom<ResponseContextWire> for ResponseContext {
    type Error = String;

    fn try_from(wire: ResponseContextWire) -> Result<Self, Self::Error> {
        let headers: HeaderMap = wire.headers.into();
        let body = match wire.body_encoding.as_deref() {
            // Records from before the marker existed hold binary types as base64.
            None if is_binary_content_type(&content_type_of(&headers)) => {
                body::decode(wire.body.clone(), Some(body::BASE64))
                    .unwrap_or_else(|_| wire.body.into())
            }
            encoding => body::decode(wire.body, encoding)?,
        };
        Ok(ResponseContext {
            status: wire.status,
            headers,
            body,
            request_uri: wire.request_uri,
            session_id: wire.session_id,
            ttfb_ms: wire.ttfb_ms,
            body_ms: wire.body_ms,
            ..Default::default()
        })
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MiddlewareAction {
    Continue,      // Proceed to next middleware
    StopAndReturn, // Stop chain and return current response (e.g., Map Local)
}

/// Per-stream observer created by a plugin to inspect a streamed exchange
/// without buffering. Created by [`Middleware::stream_observer`] and driven by
/// `forward_stream` in the engine in four stages:
///
/// 1. [`on_request_chunk`] — zero or more calls as request body bytes are
///    forwarded upstream (before the upstream response arrives). Observers may
///    pass through, replace, or drop a chunk.
/// 2. [`on_response_head`] — once, after the upstream response head arrives
///    and the response middleware chain has run.
/// 3. [`on_chunk`] — zero or more calls as response body bytes arrive.
///    Observers may pass through, replace, or drop a chunk.
/// 4. [`finish`] — once after the last response chunk.
///
/// The observer owns its own state — it must NOT reference the plugin's
/// `Arc<Self>`. Implementations may await bounded control-plane work such as a
/// frame breakpoint resolution, but must not perform unbounded buffering.
#[async_trait]
pub trait BodyObserver: Send + 'static {
    /// Called for each request body chunk before it is forwarded upstream.
    async fn on_request_chunk(&mut self, chunk: Bytes) -> Option<Bytes> {
        Some(chunk)
    }
    /// Called once after the upstream response head is received and the
    /// response middleware chain has run. Lets observers capture response
    /// metadata (status, headers, protocol, timing) before body chunks arrive.
    async fn on_response_head(&mut self, _res: &ResponseContext, _start: std::time::Instant) {}
    /// Called for each response body chunk as bytes arrive from the upstream.
    async fn on_chunk(&mut self, chunk: Bytes) -> Option<Bytes> {
        Some(chunk)
    }
    /// Called once after the last chunk. The observer is responsible for any
    /// deferred recording or side-effects (e.g. persisting metrics). A client
    /// that hangs up drops the observer without this call.
    async fn finish(self: Box<Self>, end: &StreamEnd<'_>);
}

/// How a streamed response ended.
pub struct StreamEnd<'a> {
    pub trailers: &'a HeaderMap,
    /// Set when the upstream broke off before the end.
    pub error: Option<String>,
}

/// The body hint of a plugin that can change bodies.
///
/// A gRPC call may be a conversation in which the server answers one message
/// before the client sends the next, so waiting for its whole body can hang it.
/// Do that only if a rule `needs` the body of this request.
pub(crate) fn full_body_if(
    head: &RequestContext,
    needs: impl FnOnce(&matcher::MatchTarget) -> bool,
) -> crate::core::forward::BodyHint {
    use crate::core::forward::{BodyHint, Granularity};
    if is_grpc(&head.headers) && !needs(&matcher::MatchTarget::from_request(head)) {
        BodyHint::StreamingInspect {
            granularity: Granularity::Messages,
        }
    } else {
        BodyHint::FullBody
    }
}

pub(crate) fn is_grpc(headers: &HeaderMap) -> bool {
    headers
        .get("content-type")
        .is_some_and(|mime| mime.starts_with("application/grpc"))
}

/// A single stage in the request/response pipeline. Every traffic feature
/// (rewrite, mock, throttle, inspect, …) is a `Middleware`: the engine runs
/// [`on_request`](Middleware::on_request) for each plugin in order, forwards
/// upstream, then runs [`on_response`](Middleware::on_response) in reverse.
///
/// Return [`MiddlewareAction::Continue`] to proceed, or
/// [`MiddlewareAction::StopAndReturn`] to short-circuit with the current
/// response (e.g. a mock).
///
/// # Examples
///
/// ```
/// use async_trait::async_trait;
/// use oproxy::middleware::{Middleware, MiddlewareAction, RequestContext};
///
/// struct AddHeader;
///
/// #[async_trait]
/// impl Middleware for AddHeader {
///     fn name(&self) -> &str {
///         "add-header"
///     }
///
///     async fn on_request(&self, ctx: &mut RequestContext) -> MiddlewareAction {
///         ctx.headers.insert("x-added-by", "add-header");
///         MiddlewareAction::Continue
///     }
/// }
/// ```
#[async_trait]
pub trait Middleware: Send + Sync {
    fn name(&self) -> &str;

    /// Process the request before it is sent to the target server.
    async fn on_request(&self, _ctx: &mut RequestContext) -> MiddlewareAction {
        MiddlewareAction::Continue
    }

    /// Process the response before it is sent back to the client.
    async fn on_response(&self, _ctx: &mut ResponseContext) -> MiddlewareAction {
        MiddlewareAction::Continue
    }

    /// Declares, from the request head alone, how this plugin needs to access the
    /// body. Called **before any body byte is forwarded** so the engine can pick
    /// the forwarding class (buffered vs streaming) up front — see
    /// [`crate::core::forward::plan_execution`].
    ///
    /// The default is [`BodyHint::FullBody`]. Plugins that can change bodies use
    /// [`full_body_if`]; inspectors that can work incrementally should return
    /// [`BodyHint::StreamingInspect`].
    fn body_hint(&self, _head: &RequestContext) -> crate::core::forward::BodyHint {
        crate::core::forward::BodyHint::FullBody
    }

    /// Whether [`on_response`](Self::on_response) wants to read or change the
    /// body of this reply, of which only the head has arrived.
    ///
    /// Replies that are large or of unknown length are passed on as they
    /// arrive, without a body to change, unless a plugin asks for it here.
    async fn wants_response_body(&self, _head: &ResponseContext) -> bool {
        false
    }

    /// Optionally return a per-stream observer for the streaming forward path.
    /// Called after the **request** middleware chain has run (so `req` has the
    /// final session ID and side-channel state), but *before* the upstream
    /// request is sent. Returns `None` by default.
    ///
    /// The engine then drives the observer through four lifecycle stages — see
    /// [`BodyObserver`]. The observer must own all state it needs; it must NOT
    /// borrow from `&self`.
    fn stream_observer(&self, _req: &RequestContext) -> Option<Box<dyn BodyObserver>> {
        None
    }
}

pub fn header_value(headers: &HeaderMap, name: &str) -> Option<String> {
    headers.get(name).cloned()
}

pub fn set_header(headers: &mut HeaderMap, name: &str, value: String) {
    headers.insert(name, value);
}

pub fn append_header(headers: &mut HeaderMap, name: &str, value: &str) {
    let joined = match headers.get(name) {
        Some(existing) if !existing.is_empty() => format!("{existing}, {value}"),
        _ => value.to_string(),
    };
    headers.insert(name, joined);
}

pub fn remove_header(headers: &mut HeaderMap, name: &str) {
    headers.remove(name);
}

/// Splits `scheme://host` from the rest of a URI. Without a scheme, the first
/// part is empty.
pub(crate) fn split_origin(uri: &str) -> (&str, &str) {
    let path = uri.find(['/', '?']).unwrap_or(uri.len());
    let Some(authority) = uri.find("://").filter(|colon| *colon < path) else {
        return ("", uri);
    };
    let authority = authority + 3;
    let end = uri[authority..]
        .find(['/', '?', '#'])
        .map_or(uri.len(), |length| authority + length);
    uri.split_at(end)
}

pub fn path_of(uri: &str) -> &str {
    let (_, target) = split_origin(uri);
    match target.split('?').next() {
        Some("") | None => "/",
        Some(path) => path,
    }
}

pub fn split_path_query(uri: &str) -> (String, String) {
    match uri.split_once('?') {
        Some((p, q)) => (p.to_string(), q.to_string()),
        None => (uri.to_string(), String::new()),
    }
}

/// The parts of a query string, exactly as written.
fn query_parts(query: &str) -> impl Iterator<Item = &str> {
    query.split('&').filter(|part| !part.is_empty())
}

fn is_param(part: &str, name: &str) -> bool {
    part.split('=').next() == Some(name)
}

fn with_query(path: &str, parts: &[&str]) -> String {
    if parts.is_empty() {
        path.to_string()
    } else {
        format!("{path}?{}", parts.join("&"))
    }
}

/// Changes one parameter and leaves the others exactly as they were.
pub fn set_query_param(uri: &str, name: &str, value: &str) -> String {
    let (path, query) = split_path_query(uri);
    let param = format!("{name}={value}");
    let mut parts: Vec<_> = query_parts(&query).collect();
    match parts.iter_mut().find(|part| is_param(part, name)) {
        Some(part) => *part = &param,
        None => parts.push(&param),
    }
    with_query(&path, &parts)
}

pub fn remove_query_param(uri: &str, name: &str) -> String {
    let (path, query) = split_path_query(uri);
    let parts: Vec<_> = query_parts(&query)
        .filter(|part| !is_param(part, name))
        .collect();
    with_query(&path, &parts)
}

pub(crate) mod body;
pub mod chain;
pub mod matcher;
pub mod plugins;
