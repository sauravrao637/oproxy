mod clients;
#[cfg(test)]
mod dependency_tests;

use crate::core::forward::{ProtocolContext, WireProtocol};
use crate::middleware::chain::MiddlewareChain;
use crate::middleware::plugins::dns_override::{SharedDnsOverrides, overridden};
use crate::middleware::plugins::inspection::strip_internal_headers;
use crate::middleware::{
    MiddlewareAction, RequestContext, ResponseContext, StreamEnd, header_value, remove_header,
};
use crate::session::{FlowStage, FlowTargetSource, InspectionMetrics, RequestFlowEvent};
use bytes::Bytes;
pub(crate) use clients::ClientPair;
use clients::{ClientSettings, UpstreamClients};
use futures_util::StreamExt;
use reqwest::Client;
use std::net::IpAddr;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use tokio::sync::RwLock;

/// Default for `Config.stream_threshold_bytes` / `ProxyEngineConfig.stream_threshold_bytes`:
/// responses larger than this (or chunked, regardless of size) are streamed
/// rather than fully buffered. Kept as the fallback for tests and the config
/// default function rather than a hardcoded engine-level constant. Configure it
/// with `OPROXY_STREAM_THRESHOLD_BYTES`; see
/// `docs/configuration.md`.
pub const DEFAULT_STREAM_THRESHOLD_BYTES: u64 = 512 * 1024; // 512 KB

/// Whether `OPROXY_INSECURE_UPSTREAM` is set, disabling upstream TLS
/// certificate verification (mitmproxy's `--ssl-insecure` equivalent). Off by
/// default. Exposed as a free function (rather than inlined only in
/// `build_clients`) so the startup security banner can
/// report the same value it actually acted on, instead of re-deriving it or
/// going silent about it.
pub fn insecure_upstream_enabled() -> bool {
    std::env::var("OPROXY_INSECURE_UPSTREAM")
        .map(|v| matches!(v.trim().to_ascii_lowercase().as_str(), "1" | "true" | "yes"))
        .unwrap_or(false)
}

/// Tags a session whose body rules could not run, because the body was too large
/// to hold or never ends.
const BODY_RULES_SKIPPED: &str = "body-rules-skipped";

/// The host in a URL, as an override would name it.
fn host_of(url: &str) -> Option<String> {
    let url = reqwest::Url::parse(url).ok()?;
    Some(url.host_str()?.trim_matches(['[', ']']).to_string())
}

use axum::{
    body::Body,
    http::{Request, StatusCode},
    response::{IntoResponse, Response},
};
use std::time::Instant;
use tracing::{debug, info, instrument};

use crate::core::decompression::decoded_response_body;
use http_body::Frame;
use http_body_util::StreamBody;
pub(crate) use upstream_body::UpstreamBody;
use upstream_body::{body_with_trailers, to_http_trailers};

/// Downstream connection/stream identity captured at request entry,
/// bundled so it can be threaded through the streaming path in one argument.
struct StreamIdentity {
    connection_id: Option<String>,
    stream_id: Option<u64>,
    downstream_protocol: Option<String>,
    remote_addr: Option<String>,
}

struct StreamRequest {
    method: String,
    uri: axum::http::Uri,
    display_uri: String,
    headers: crate::middleware::HeaderMap,
    host: String,
    destination: Option<String>,
    started_at: Instant,
    identity: StreamIdentity,
    protocol_context: ProtocolContext,
}

// pub(crate) so Compose (`control_plane/forward.rs`) can reuse
// execute_request_middleware/prepare_upstream below, resolving DNS
// override/Map Remote/Map Local/Mock/Access Control the same way real
// proxy traffic does instead of sending straight to the literal request URL.
pub(crate) struct RequestMetadata<'a> {
    pub(crate) uri: &'a str,
    pub(crate) host: &'a str,
    pub(crate) method: &'a str,
}

/// Result of running a middleware phase.
///
/// Short-circuiting is normal proxy control flow: mocks, access-control rules,
/// capture filters, and response middleware can intentionally produce the final
/// downstream response without forwarding any further.
pub(crate) enum MiddlewareOutcome {
    Continue,
    ShortCircuit(Box<Response>),
}

/// Records a terminal response if a captured request future/body is dropped
/// before normal response or failure recording runs.
pub(crate) struct TerminalSessionGuard {
    session_manager: Option<crate::session::SharedSessionManager>,
    session_id: String,
    request_uri: String,
    request_host: String,
    request_method: String,
    protocol_context: Option<ProtocolContext>,
    protocol: Option<String>,
    flow: Vec<RequestFlowEvent>,
    started_at: Instant,
    ttfb_ms: u64,
    message: &'static str,
}

impl TerminalSessionGuard {
    #[allow(clippy::too_many_arguments)]
    fn new(
        session_manager: crate::session::SharedSessionManager,
        session_id: String,
        request_uri: String,
        request_host: String,
        request_method: String,
        protocol_context: Option<ProtocolContext>,
        flow: Vec<RequestFlowEvent>,
        started_at: Instant,
        message: &'static str,
    ) -> Self {
        Self {
            session_manager: Some(session_manager),
            session_id,
            request_uri,
            request_host,
            request_method,
            protocol_context,
            protocol: None,
            flow,
            started_at,
            ttfb_ms: 0,
            message,
        }
    }

    fn update_flow(&mut self, flow: &[RequestFlowEvent]) {
        self.flow = flow.to_vec();
    }

    fn update_from_response(&mut self, response: &ResponseContext) {
        self.request_uri = response.request_uri.clone();
        self.request_host = response.request_host.clone();
        self.request_method = response.request_method.clone();
        self.protocol_context = response.protocol_context.clone();
        self.protocol = response.protocol.clone();
        self.ttfb_ms = response.ttfb_ms;
        self.flow = response.flow.clone();
    }

    pub(crate) fn disarm(&mut self) {
        self.session_manager = None;
    }

    fn record_failure(&mut self, status: u16, stage: FlowStage, message: &'static str) {
        let Some(session_manager) = self.session_manager.take() else {
            return;
        };
        if session_manager
            .get_session(&self.session_id)
            .and_then(|session| session.response)
            .is_some()
        {
            return;
        }

        let body = Bytes::from(message.as_bytes().to_vec());
        let mut response = ResponseContext {
            status,
            body: body.clone(),
            request_uri: self.request_uri.clone(),
            session_id: Some(self.session_id.clone()),
            ttfb_ms: self.ttfb_ms,
            request_host: self.request_host.clone(),
            request_method: self.request_method.clone(),
            protocol: self.protocol.clone(),
            protocol_context: self.protocol_context.clone(),
            ..Default::default()
        };
        response.extend_flow(self.flow.clone());
        response.push_flow(RequestFlowEvent::Failed {
            stage,
            message: message.to_string(),
        });

        let request_size_bytes = session_manager
            .get_session(&self.session_id)
            .map(|session| session.request.body.len())
            .unwrap_or(0);
        let metrics = InspectionMetrics {
            latency_ms: self.started_at.elapsed().as_millis() as u64,
            request_size_bytes,
            response_size_bytes: body.len(),
            status_code: status,
            ttfb_ms: self.ttfb_ms,
            body_ms: 0,
            protocol: self.protocol.clone(),
            ..Default::default()
        };
        session_manager.record_response_with_metrics(self.session_id.clone(), response, metrics);
    }
}

impl Drop for TerminalSessionGuard {
    fn drop(&mut self) {
        self.record_failure(499, FlowStage::Forwarding, self.message);
    }
}

pub(crate) struct PreparedUpstream {
    pub(crate) url: String,
    pub(crate) headers: reqwest::header::HeaderMap,
    pub(crate) method: reqwest::Method,
    /// Where to connect for the URL's host, if a DNS override says so.
    pub(crate) address: Option<IpAddr>,
    pub(crate) session_id: Option<String>,
    pub(crate) protocol_context: Option<ProtocolContext>,
}

/// Derived, owned view of an incoming request's head: method, target, headers,
/// downstream connection identity, and protocol. Built once by
/// [`ProxyEngine::build_request_head`] before the body is touched, then consumed
/// by either the streaming or the buffered forward path.
struct RequestHead {
    method: axum::http::Method,
    uri: axum::http::Uri,
    host: String,
    remote_addr: Option<String>,
    connection_id: Option<String>,
    stream_id: Option<u64>,
    downstream_protocol: Option<String>,
    req_method: String,
    req_headers: crate::middleware::HeaderMap,
    display_uri: String,
    protocol_context: ProtocolContext,
}

mod upstream_body;
mod wire;
use wire::{
    display_request_uri, infer_application_protocol, infer_body_mode, is_live_stream,
    request_scheme, sanitize_forwarded_request_headers, strip_hop_by_hop_response_headers,
    target_url, upstream_headers, upstream_path,
};
pub use wire::{is_binary_content_type, protocol_label};

pub struct ProxyEngine {
    clients: RwLock<UpstreamClients>,
    dns_overrides: SharedDnsOverrides,
    pub middleware_chain: Arc<RwLock<MiddlewareChain>>,
    pub ca: Option<Arc<crate::certs::CertificateAuthority>>,
    pub mitm_enabled: bool,
    short_circuit_session_manager: Arc<RwLock<Option<crate::session::SharedSessionManager>>>,
    max_body_bytes: Arc<AtomicUsize>,
    /// Responses at or below this size (and not chunked/SSE) are buffered;
    /// larger ones are streamed straight through instead. Not currently
    /// hot-reloadable (config/env-only), unlike `max_body_bytes`.
    stream_threshold_bytes: u64,
    pub(crate) bind_port: u16,
    pub(crate) bind_host: String,
    /// LAN/host IPs of this proxy, resolved once at construction. Used for
    /// self-proxy loop detection when bound to a wildcard address.
    self_lan_hosts: Vec<String>,
    /// If set, injected as `alt-svc` on every forwarded response to advertise
    /// the HTTP/3 listener. Built once from `Config.http3_port` at startup.
    /// Set once during startup via [`ProxyEngine::set_alt_svc_header`]; a
    /// `OnceLock` so it can be set through the `Arc` without the fragile
    /// `Arc::get_mut` pattern (which silently no-ops if any clone exists).
    alt_svc_header: std::sync::OnceLock<String>,
}

/// Construction parameters for [`ProxyEngine::new`]. Grouping these into a
/// struct keeps call sites self-documenting (named fields rather than a long
/// positional argument list).
///
/// # Examples
///
/// ```no_run
/// use std::sync::Arc;
/// use tokio::sync::RwLock;
///
/// use oproxy::core::engine::{ProxyEngine, ProxyEngineConfig};
/// use oproxy::middleware::chain::MiddlewareChain;
///
/// let engine = ProxyEngine::new(ProxyEngineConfig {
///     middleware_chain: Arc::new(RwLock::new(MiddlewareChain::new())),
///     ca: None,
///     mitm_enabled: false,
///     bind_port: 8080,
///     bind_host: "127.0.0.1".to_string(),
///     timeout_secs: 30,
///     max_body_bytes: 10 * 1024 * 1024,
///     stream_threshold_bytes: 512 * 1024,
///     pool_max_idle_per_host: 10,
///     pool_idle_timeout_secs: 30,
///     upstream_proxy: None,
///     dns_overrides: Default::default(),
/// });
/// assert_eq!(engine.max_body_bytes(), 10 * 1024 * 1024);
/// ```
pub struct ProxyEngineConfig {
    pub middleware_chain: Arc<RwLock<MiddlewareChain>>,
    pub ca: Option<Arc<crate::certs::CertificateAuthority>>,
    pub mitm_enabled: bool,
    pub bind_port: u16,
    pub bind_host: String,
    pub timeout_secs: u64,
    pub max_body_bytes: usize,
    /// Configured streaming threshold; responses above this size are relayed
    /// without full buffering.
    pub stream_threshold_bytes: u64,
    pub pool_max_idle_per_host: usize,
    pub pool_idle_timeout_secs: u64,
    pub upstream_proxy: Option<String>,
    pub dns_overrides: SharedDnsOverrides,
}

#[cfg(test)]
impl Default for ProxyEngineConfig {
    /// Lightweight defaults for tests: an empty middleware chain, MITM off, and
    /// a localhost bind. Production constructs every field explicitly.
    fn default() -> Self {
        Self {
            middleware_chain: Arc::new(RwLock::new(MiddlewareChain::new())),
            ca: None,
            mitm_enabled: false,
            bind_port: 8080,
            bind_host: "127.0.0.1".to_string(),
            timeout_secs: 30,
            max_body_bytes: 10 * 1024 * 1024,
            stream_threshold_bytes: DEFAULT_STREAM_THRESHOLD_BYTES,
            pool_max_idle_per_host: 10,
            pool_idle_timeout_secs: 30,
            upstream_proxy: None,
            dns_overrides: Default::default(),
        }
    }
}

impl ProxyEngine {
    pub fn new(config: ProxyEngineConfig) -> Self {
        let ProxyEngineConfig {
            middleware_chain,
            ca,
            mitm_enabled,
            bind_port,
            bind_host,
            timeout_secs,
            max_body_bytes,
            stream_threshold_bytes,
            pool_max_idle_per_host,
            pool_idle_timeout_secs,
            upstream_proxy,
            dns_overrides,
        } = config;
        let settings = ClientSettings {
            timeout: std::time::Duration::from_secs(timeout_secs),
            max_idle_per_host: pool_max_idle_per_host,
            idle_timeout: std::time::Duration::from_secs(pool_idle_timeout_secs),
        };
        Self {
            clients: RwLock::new(UpstreamClients::new(settings, upstream_proxy)),
            dns_overrides,
            middleware_chain,
            ca,
            mitm_enabled,
            short_circuit_session_manager: Arc::new(RwLock::new(None)),
            max_body_bytes: Arc::new(AtomicUsize::new(max_body_bytes)),
            stream_threshold_bytes,
            bind_port,
            bind_host,
            self_lan_hosts: crate::setup::public_lan_ip_for_setup()
                .map(|h| vec![h.to_ascii_lowercase()])
                .unwrap_or_default(),
            alt_svc_header: std::sync::OnceLock::new(),
        }
    }

    pub async fn set_short_circuit_session_manager(
        &self,
        session_manager: crate::session::SharedSessionManager,
    ) {
        *self.short_circuit_session_manager.write().await = Some(session_manager);
    }

    async fn owns_terminal_response_recording(&self) -> bool {
        self.short_circuit_session_manager.read().await.is_some()
    }

    /// Returns a clone of the HTTP client (cheap — reqwest::Client is Arc-wrapped internally).
    pub async fn http_client(&self) -> Client {
        self.clients.read().await.default.timed.clone()
    }

    /// The clients to send a prepared request with.
    pub(crate) async fn clients_for(&self, upstream: &PreparedUpstream) -> ClientPair {
        let host = host_of(&upstream.url);
        let (Some(address), Some(host)) = (upstream.address, host) else {
            return self.clients.read().await.default.clone();
        };
        let known = self.clients.read().await.known(&host, address);
        match known {
            Some(pair) => pair,
            None => self.clients.write().await.connecting_to(&host, address),
        }
    }

    /// The address that a DNS override gives for `host`.
    async fn overridden_address(&self, host: &str) -> Result<Option<IpAddr>, String> {
        let Some(value) = overridden(&self.dns_overrides, host).await else {
            return Ok(None);
        };
        if let Ok(address) = value.parse() {
            return Ok(Some(address));
        }
        let mut found = tokio::net::lookup_host((value.as_str(), 0)).await.ok();
        match found.as_mut().and_then(Iterator::next) {
            Some(found) => Ok(Some(found.ip())),
            None => Err(format!(
                "Proxy error: the DNS override for {host} is '{value}', which is not an address"
            )),
        }
    }

    /// Rebuilds both clients with a new upstream proxy URL. Pass None to disable proxy.
    pub async fn set_upstream_proxy(&self, proxy_url: Option<&str>) {
        let proxy_url = proxy_url.map(str::to_string);
        self.clients.write().await.set_upstream_proxy(proxy_url);
    }

    /// Returns the current max body buffer size.
    pub fn max_body_bytes(&self) -> usize {
        self.max_body_bytes.load(Ordering::Relaxed)
    }

    /// Hot-updates the max body buffer size without restarting.
    pub fn set_max_body_bytes(&self, v: usize) {
        self.max_body_bytes.store(v, Ordering::Relaxed);
    }

    /// Returns the response-size threshold above which (or when chunked/SSE,
    /// regardless of size) a response is streamed rather than buffered.
    /// See `Config.stream_threshold_bytes`.
    pub fn stream_threshold_bytes(&self) -> u64 {
        self.stream_threshold_bytes
    }

    /// Sets the `alt-svc` header value advertised on forwarded responses
    /// (HTTP/3 discovery). Callable through the `Arc` during startup; setting it
    /// more than once logs and keeps the first value.
    pub fn set_alt_svc_header(&self, value: String) {
        if self.alt_svc_header.set(value).is_err() {
            tracing::warn!("alt_svc_header was already set; keeping the first value");
        }
    }

    fn is_self_proxy(&self, target_url: &str, address: Option<IpAddr>) -> bool {
        let Ok(url) = reqwest::Url::parse(target_url) else {
            return false;
        };
        let Some(host) = url.host_str() else {
            return false;
        };
        let host_clean = address.map_or_else(|| host.to_ascii_lowercase(), |ip| ip.to_string());

        let target_port = url
            .port()
            .unwrap_or_else(|| if url.scheme() == "https" { 443 } else { 80 });

        if target_port != self.bind_port {
            return false;
        }

        // 1. Loopback and wildcard hosts
        if matches!(
            host_clean.as_str(),
            "localhost" | "127.0.0.1" | "::1" | "0.0.0.0" | "[::]"
        ) {
            return true;
        }

        // 2. Direct match with configured bind_host
        let bind_host_clean = self
            .bind_host
            .split(':')
            .next()
            .unwrap_or(&self.bind_host)
            .trim()
            .to_ascii_lowercase();
        if host_clean == bind_host_clean {
            return true;
        }
        // 3. If bound to wildcard, check matching LAN hosts
        if matches!(bind_host_clean.as_str(), "0.0.0.0" | "::" | "[::]")
            && self.self_lan_hosts.contains(&host_clean)
        {
            return true;
        }

        false
    }

    async fn record_short_circuit_response(&self, res_ctx: &ResponseContext) {
        self.record_response_with_optional_size(res_ctx, None).await;
    }

    /// Records a response whose body was streamed straight to the client and
    /// teed into a capped in-memory buffer as it went (see the streaming
    /// branch in `handle_request_with_destination`). `res_ctx.body`
    /// holds that (possibly truncated) retained copy, but `response_size_bytes`
    /// must reflect the *real* transfer size, not the capped retained length -
    /// hence the explicit `total_bytes` override.
    async fn record_streamed_response(&self, res_ctx: ResponseContext, total_bytes: usize) {
        self.record_response_with_optional_size(&res_ctx, Some(total_bytes))
            .await;
    }

    async fn record_response_with_optional_size(
        &self,
        res_ctx: &ResponseContext,
        size_override: Option<usize>,
    ) {
        let Some(session_id) = res_ctx.session_id.clone() else {
            return;
        };
        let Some(session_manager) = self.short_circuit_session_manager.read().await.clone() else {
            return;
        };
        let Some(session) = session_manager.get_recorded_session(&session_id).await else {
            session_manager.record_response(session_id, res_ctx.clone());
            return;
        };
        if session.response.is_some() {
            return;
        }

        let latency_ms = (chrono::Utc::now() - session.timestamp).num_milliseconds() as u64;
        let response_size_bytes = size_override.unwrap_or_else(|| {
            if res_ctx.body.is_empty() {
                header_value(&res_ctx.headers, "content-length")
                    .and_then(|value| value.parse().ok())
                    .unwrap_or(0)
            } else {
                res_ctx.body.len()
            }
        });
        let metrics = crate::session::InspectionMetrics {
            latency_ms,
            request_size_bytes: session.request.body.len(),
            response_size_bytes,
            status_code: res_ctx.status,
            ttfb_ms: res_ctx.ttfb_ms,
            body_ms: res_ctx.body_ms,
            ..Default::default()
        };
        let tags = res_ctx.tags.clone();
        session_manager.record_response_with_metrics(session_id.clone(), res_ctx.clone(), metrics);
        if !tags.is_empty() {
            let mut merged = session.tags.clone();
            for tag in tags {
                if !merged.iter().any(|existing| existing == &tag) {
                    merged.push(tag);
                }
            }
            session_manager
                .annotate(&session_id, None, Some(merged))
                .await;
        }
    }

    async fn terminal_guard_for_request(
        &self,
        req_ctx: &RequestContext,
        started_at: Instant,
        message: &'static str,
    ) -> Option<TerminalSessionGuard> {
        let session_id = req_ctx.session_id.clone()?;
        let session_manager = self.short_circuit_session_manager.read().await.clone()?;
        Some(TerminalSessionGuard::new(
            session_manager,
            session_id,
            req_ctx.uri.clone(),
            req_ctx.host.clone(),
            req_ctx.method.clone(),
            req_ctx.protocol_context.clone(),
            req_ctx.flow.clone(),
            started_at,
            message,
        ))
    }

    #[allow(clippy::too_many_arguments)]
    async fn respond_to_intercepted(
        &self,
        intercepted: crate::middleware::InterceptedResponse,
        request_uri: &str,
        session_id: Option<String>,
        request_host: &str,
        request_method: &str,
        protocol_context: Option<ProtocolContext>,
        flow: Vec<RequestFlowEvent>,
    ) -> Response {
        let crate::middleware::InterceptedResponse {
            status,
            headers,
            body,
            tags,
            served_mock,
        } = intercepted;
        let mut response = ResponseContext {
            status,
            headers,
            body,
            request_uri: request_uri.to_string(),
            session_id,
            tags,
            request_host: request_host.to_string(),
            request_method: request_method.to_string(),
            protocol_context,
            terminal_recording_pending: self.owns_terminal_response_recording().await,
            ..Default::default()
        };
        response.extend_flow(flow);

        let chain = self.middleware_chain.read().await.clone();
        if chain.execute_response(&mut response).await != MiddlewareAction::Continue {
            return (StatusCode::FORBIDDEN, "Response stopped by middleware").into_response();
        }

        self.record_short_circuit_response(&response).await;
        if let (Some(session_id), Some(served_mock)) = (response.session_id.as_deref(), served_mock)
        {
            self.append_session_event(
                session_id,
                crate::session::SessionEvent::MockServed {
                    rule_id: served_mock.rule_id,
                    behavior: served_mock.behavior,
                },
            )
            .await;
        }

        let status = StatusCode::from_u16(response.status).unwrap_or(StatusCode::OK);
        let mut builder = Response::builder().status(status);
        for (name, value) in &response.headers {
            builder = builder.header(name, value);
        }
        builder
            .body(Body::from(response.body))
            .unwrap_or_else(|_| (StatusCode::INTERNAL_SERVER_ERROR, "mock error").into_response())
    }

    pub(crate) async fn execute_request_middleware(
        &self,
        request: &mut RequestContext,
        metadata: RequestMetadata<'_>,
    ) -> MiddlewareOutcome {
        let chain = self.middleware_chain.read().await.clone();
        let received = request.clone();
        let action = chain.execute_request(request).await;
        if !request.same_message(&received) {
            self.record_changed_request(request).await;
        }
        match action {
            MiddlewareAction::Continue => MiddlewareOutcome::Continue,
            MiddlewareAction::StopAndReturn => {
                if let Some(intercepted) = request.mock_response.take() {
                    return MiddlewareOutcome::ShortCircuit(Box::new(
                        self.respond_to_intercepted(
                            intercepted,
                            metadata.uri,
                            request.session_id.clone(),
                            metadata.host,
                            metadata.method,
                            request.protocol_context.clone(),
                            request.take_flow(),
                        )
                        .await,
                    ));
                }
                info!("Request stopped by middleware");
                MiddlewareOutcome::ShortCircuit(Box::new(
                    (StatusCode::FORBIDDEN, "Request stopped by middleware").into_response(),
                ))
            }
        }
    }

    /// Makes the session show the request as it is sent, whatever changed it and
    /// whenever it was first recorded.
    async fn record_changed_request(&self, request: &RequestContext) {
        let sessions = self.short_circuit_session_manager.read().await.clone();
        if let (Some(sessions), Some(id)) = (sessions, &request.session_id) {
            let mut request = request.clone();
            strip_internal_headers(&mut request.headers);
            sessions.record_changed_request(id, request);
        }
    }

    async fn execute_response_middleware(
        &self,
        response: &mut ResponseContext,
    ) -> MiddlewareOutcome {
        let chain = self.middleware_chain.read().await.clone();
        match chain.execute_response(response).await {
            MiddlewareAction::Continue => MiddlewareOutcome::Continue,
            MiddlewareAction::StopAndReturn => {
                info!("Response stopped by middleware");
                MiddlewareOutcome::ShortCircuit(Box::new(
                    (StatusCode::FORBIDDEN, "Response stopped by middleware").into_response(),
                ))
            }
        }
    }

    /// Runs the response middleware on the reply to `request`.
    pub(crate) async fn finish_response(
        &self,
        response: &mut ResponseContext,
        request: &RequestContext,
    ) -> MiddlewareOutcome {
        if request.rewritten {
            response.tags.push("rewrite".to_string());
        }
        self.execute_response_middleware(response).await
    }

    fn response_builder(&self, response: &ResponseContext) -> axum::http::response::Builder {
        let status =
            StatusCode::from_u16(response.status).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR);
        let mut builder = Response::builder().status(status);
        for (name, value) in &response.headers {
            builder = builder.header(name, value);
        }
        if let Some(alt_svc) = self.alt_svc_header.get() {
            builder = builder.header("alt-svc", alt_svc);
        }
        builder
    }

    pub(crate) async fn prepare_upstream(
        &self,
        request: &mut RequestContext,
    ) -> Result<PreparedUpstream, Box<Response>> {
        let destination = request.destination.take();
        sanitize_forwarded_request_headers(&mut request.headers);
        let path = upstream_path(&request.uri);
        let mut url = target_url(
            destination.as_deref(),
            &request.host,
            &path,
            &mut request.headers,
        );
        let mut headers = upstream_headers(&request.headers);
        let bad_gateway =
            |message: String| Box::new((StatusCode::BAD_GATEWAY, message).into_response());
        let mut address = match host_of(&url) {
            Some(host) => self.overridden_address(&host).await.map_err(bad_gateway)?,
            None => None,
        };
        let selected = match address {
            Some(address) => Some((FlowTargetSource::DnsOverride, address.to_string())),
            None if destination.is_none() => Some((FlowTargetSource::OriginalHost, url.clone())),
            None => None,
        };
        if let Some((source, target)) = selected {
            request.push_flow(RequestFlowEvent::TargetSelected {
                source,
                target,
                rule_id: None,
                rule_name: None,
            });
        }
        // Clients do not look up a host that is an address already.
        if let Some(ip) = address
            && let Ok(mut parsed) = reqwest::Url::parse(&url)
            && parsed.domain().is_none()
        {
            if let Ok(host) = parsed.authority().parse() {
                headers.insert(reqwest::header::HOST, host);
            }
            if parsed.set_ip_host(ip).is_ok() {
                url = parsed.into();
                address = None;
            }
        }
        if self.is_self_proxy(&url, address) {
            tracing::warn!(%url, "Proxy loop detected");
            return Err(bad_gateway(
                "Proxy error: Proxy loop detected (request forwarded to the proxy itself)".into(),
            ));
        }
        let method = reqwest::Method::from_bytes(request.method.as_bytes()).map_err(|error| {
            tracing::warn!(method = %request.method, %error, "rejecting invalid HTTP method");
            Box::new((StatusCode::BAD_REQUEST, "invalid HTTP method").into_response())
        })?;
        Ok(PreparedUpstream {
            url,
            headers,
            method,
            address,
            session_id: request.session_id.clone(),
            protocol_context: request.protocol_context.clone(),
        })
    }

    async fn record_forward_failure(
        &self,
        error: &reqwest::Error,
        metadata: RequestMetadata<'_>,
        session_id: Option<String>,
        protocol_context: Option<ProtocolContext>,
        ttfb_ms: u64,
        flow: Vec<RequestFlowEvent>,
    ) -> Response {
        let mut source_chain = error.to_string();
        let mut source = std::error::Error::source(error);
        while let Some(next) = source {
            source_chain.push_str(&format!(": {next}"));
            source = next.source();
        }
        tracing::error!(error = %source_chain, "Proxy error");

        // Include a specific upstream failure cause because a generic error does
        // not distinguish DNS, refused connections, timeouts, or (the most
        // common first-run stumble) an untrusted upstream TLS certificate.
        // Classify it so both the recorded session and the client response
        // say what actually went wrong.
        let cause = classify_forward_error(error, &source_chain);
        let client_message = format!("Proxy error: {cause}");
        let mut response = ResponseContext {
            status: 502,
            body: Bytes::from(client_message.clone()),
            request_uri: metadata.uri.to_string(),
            session_id,
            ttfb_ms,
            request_host: metadata.host.to_string(),
            request_method: metadata.method.to_string(),
            protocol_context,
            ..Default::default()
        };
        response.extend_flow(flow);
        response.push_flow(RequestFlowEvent::Failed {
            stage: FlowStage::Forwarding,
            message: cause,
        });
        let chain = self.middleware_chain.read().await.clone();
        chain.execute_response(&mut response).await;
        self.record_short_circuit_response(&response).await;
        (StatusCode::BAD_GATEWAY, client_message).into_response()
    }

    async fn append_session_event(&self, session_id: &str, event: crate::session::SessionEvent) {
        let Some(session_manager) = self.short_circuit_session_manager.read().await.clone() else {
            return;
        };
        session_manager.append_event(session_id, event);
    }

    pub(crate) async fn record_socks5_tunnel_opened(
        &self,
        host: &str,
        port: u16,
    ) -> Option<String> {
        let session_manager = self.short_circuit_session_manager.read().await.clone()?;
        let id = uuid::Uuid::new_v4().to_string();
        let uri = format!("socks5://{host}:{port}");
        let connection_id = format!("socks5:{id}");
        let request = RequestContext {
            method: "CONNECT".to_string(),
            uri,
            host: host.to_string(),
            protocol_context: Some(
                ProtocolContext::socks5_tunnel()
                    .with_identity(Some(connection_id.clone()), Some(1)),
            ),
            downstream_protocol: Some(WireProtocol::Socks5.label().to_string()),
            connection_id: Some(connection_id),
            stream_id: Some(1),
            ..Default::default()
        };
        session_manager.record_request_with_source(
            id.clone(),
            request,
            crate::session::SessionSource::Proxy,
        );
        session_manager.append_event(&id, crate::session::SessionEvent::TunnelOpened);
        Some(id)
    }

    pub(crate) async fn record_socks5_tunnel_closed(
        &self,
        session_id: &str,
        bytes_up: u64,
        bytes_down: u64,
    ) {
        let Some(session_manager) = self.short_circuit_session_manager.read().await.clone() else {
            return;
        };
        session_manager.flush().await;
        let Some(session) = session_manager.get_session(session_id) else {
            return;
        };
        session_manager.append_event(
            session_id,
            crate::session::SessionEvent::TunnelClosed {
                bytes_up,
                bytes_down,
            },
        );
        let body = Bytes::from(format!("up={bytes_up} down={bytes_down}"));
        let response = ResponseContext {
            status: 200,
            headers: crate::middleware::HeaderMap::new(),
            body: body.clone(),
            request_uri: session.request.uri.clone(),
            session_id: Some(session_id.to_string()),
            request_host: session.request.host.clone(),
            request_method: session.request.method.clone(),
            protocol: Some(WireProtocol::Socks5.label().to_string()),
            protocol_context: session.protocol_context.clone(),
            ..Default::default()
        };
        let metrics = crate::session::InspectionMetrics {
            latency_ms: (chrono::Utc::now() - session.timestamp)
                .num_milliseconds()
                .max(0) as u64,
            request_size_bytes: bytes_up as usize,
            response_size_bytes: bytes_down as usize,
            status_code: 200,
            protocol: Some(WireProtocol::Socks5.label().to_string()),
            ..Default::default()
        };
        session_manager.record_response_with_metrics(session_id.to_string(), response, metrics);
    }

    pub(crate) async fn terminal_guard_for_socks5_tunnel(
        &self,
        session_id: &str,
    ) -> Option<TerminalSessionGuard> {
        let session_manager = self.short_circuit_session_manager.read().await.clone()?;
        session_manager.flush().await;
        let session = session_manager.get_session(session_id)?;
        let mut guard = TerminalSessionGuard::new(
            session_manager,
            session_id.to_string(),
            session.request.uri.clone(),
            session.request.host.clone(),
            session.request.method.clone(),
            session.protocol_context.clone(),
            session.flow.clone(),
            Instant::now(),
            "SOCKS5 tunnel closed before oproxy recorded tunnel completion.",
        );
        guard.protocol = Some(WireProtocol::Socks5.label().to_string());
        Some(guard)
    }

    pub(crate) async fn record_socks5_mock_served(
        &self,
        host: &str,
        port: u16,
        rule_id: String,
        behavior: String,
    ) {
        let Some(session_manager) = self.short_circuit_session_manager.read().await.clone() else {
            return;
        };
        let id = uuid::Uuid::new_v4().to_string();
        let request = RequestContext {
            method: "CONNECT".to_string(),
            uri: format!("socks5://{host}:{port}"),
            host: host.to_string(),
            protocol_context: Some(ProtocolContext::socks5_tunnel()),
            downstream_protocol: Some(WireProtocol::Socks5.label().to_string()),
            ..Default::default()
        };
        session_manager.record_request_with_source(
            id.clone(),
            request,
            crate::session::SessionSource::Proxy,
        );
        session_manager.append_event(
            &id,
            crate::session::SessionEvent::MockServed { rule_id, behavior },
        );
    }

    /// Derives the [`RequestHead`] from the incoming request before its body is
    /// read. Pure with respect to `self` (only reads config-free helpers), so it
    /// is cheap and safe to run for every request, including the CONNECT
    /// safety-net case that returns immediately afterwards.
    fn build_request_head(
        &self,
        req: &Request<Body>,
        mitm_destination: Option<&str>,
    ) -> RequestHead {
        let method = req.method().clone();
        let uri = req.uri().clone();
        // HTTP/2 and HTTP/3 carry the target authority in the `:authority`
        // pseudo-header (exposed via the request URI), not a `Host` header. Fall
        // back to the URI authority so forward-proxied h2/h3 requests resolve a
        // real upstream instead of "unknown" (which 502s).
        let host = req
            .headers()
            .get("host")
            .and_then(|h| h.to_str().ok())
            .map(str::to_string)
            .or_else(|| req.uri().authority().map(|a| a.to_string()))
            .unwrap_or_else(|| "unknown".to_string());

        debug!(method = %method, uri = %uri, host = %host, "Processing request");

        // Capture downstream connection identity exactly once per request —
        // `next_stream()` mutates the per-connection counter. The downstream protocol
        // is the negotiated request version (h2 requests arrive as HTTP/2 regardless
        // of the upstream leg).
        let remote_addr = req
            .extensions()
            .get::<crate::transport::http::DownstreamPeer>()
            .map(|p| p.0.to_string());
        let (connection_id, stream_id, downstream_protocol) = {
            let conn = req
                .extensions()
                .get::<crate::transport::http::DownstreamConn>();
            (
                conn.map(|c| c.id.clone()),
                conn.map(|c| c.next_stream()),
                Some(protocol_label(req.version()).to_string()),
            )
        };

        let req_method = method.to_string();
        let mut req_headers = crate::middleware::HeaderMap::new();
        for (name, value) in req.headers().iter() {
            req_headers.append(name.to_string(), value.to_str().unwrap_or("").to_string());
        }

        let display_uri = display_request_uri(&uri, mitm_destination, &host);
        let protocol_context = ProtocolContext::http(
            req.version(),
            request_scheme(&uri, mitm_destination),
            infer_application_protocol(&req_headers),
            infer_body_mode(&method, &req_headers, self.stream_threshold_bytes()),
        )
        .with_identity(connection_id.clone(), stream_id);

        RequestHead {
            method,
            uri,
            host,
            remote_addr,
            connection_id,
            stream_id,
            downstream_protocol,
            req_method,
            req_headers,
            display_uri,
            protocol_context,
        }
    }

    pub async fn handle_request(self: Arc<Self>, req: Request<Body>) -> Response {
        self.handle_request_with_destination(req, None).await
    }

    /// Like [`handle_request`] but with an explicit upstream destination supplied by
    /// the MITM TLS layer. Passing it as a typed argument (rather than the former
    /// `x-oproxy-destination` request header) keeps it off the wire and prevents a
    /// client from spoofing the proxy target.
    #[instrument(skip(self, req, mitm_destination))]
    pub async fn handle_request_with_destination(
        self: Arc<Self>,
        req: Request<Body>,
        mitm_destination: Option<String>,
    ) -> Response {
        let start = Instant::now();
        let RequestHead {
            method,
            uri,
            host,
            remote_addr,
            connection_id,
            stream_id,
            downstream_protocol,
            req_method,
            req_headers,
            display_uri,
            protocol_context,
        } = self.build_request_head(&req, mitm_destination.as_deref());

        // CONNECT is handled at the hyper service level in main.rs (before axum
        // middleware) so it never reaches here.  Return BAD_GATEWAY as a safety net.
        if method == axum::http::Method::CONNECT {
            return (
                StatusCode::BAD_GATEWAY,
                "CONNECT should be handled upstream",
            )
                .into_response();
        }

        // Decide the forwarding class from the active plugins' body hints BEFORE
        // the body is buffered (head-only, per the streaming contract). Today
        // every plugin defaults to BodyHint::FullBody, so this resolves to
        // ForwardClass::Buffered and the body is buffered exactly as before; the
        // streaming branch is introduced when handle_request is split. Computing
        // it here makes the decision load-bearing and observable now.
        let forward_class = {
            let head_ctx = RequestContext {
                method: req_method.clone(),
                uri: display_uri.clone(),
                headers: req_headers.clone(),
                host: host.clone(),
                protocol_context: Some(protocol_context.clone()),
                ..Default::default()
            };
            self.middleware_chain
                .read()
                .await
                .capability_plan(&head_ctx, &protocol_context)
        };
        debug!(
            execution = ?forward_class.execution,
            forward_class = ?forward_class.forward_class,
            diagnostic = ?forward_class.diagnostic,
            protocol = protocol_context.downstream.label(),
            body_mode = ?protocol_context.body_mode,
            "Forwarding capability plan decided"
        );

        // Streaming class: forward without buffering the body. Reached only when
        // every active plugin declared a streaming-capable body hint (inspect-only
        // in v1), so no plugin needs the whole body and none can mutate it. The
        // move of `req`/`req_headers`/`uri` here is sound: this branch diverges
        // (returns), so the buffered path below still owns them when it runs.
        if forward_class.forward_class == crate::core::forward::ForwardClass::Streaming {
            return self
                .forward_stream(
                    req,
                    StreamRequest {
                        method: req_method,
                        uri,
                        display_uri,
                        headers: req_headers,
                        host,
                        destination: mitm_destination,
                        started_at: start,
                        identity: StreamIdentity {
                            connection_id,
                            stream_id,
                            downstream_protocol,
                            remote_addr,
                        },
                        protocol_context,
                    },
                )
                .await;
        }

        // Forward requests whose declared body exceeds the capture limit without
        // buffering so large uploads remain transparent. Chunked bodies that
        // exceed the limit while buffering still return 413.
        let declared_content_length =
            header_value(&req_headers, "content-length").and_then(|v| v.trim().parse::<u64>().ok());
        let request_streamed_unbuffered =
            declared_content_length.is_some_and(|len| len > self.max_body_bytes() as u64);

        let (req_body_bytes, streamed_request_body) = if request_streamed_unbuffered {
            (Bytes::new(), Some(req.into_body().into_data_stream()))
        } else {
            match axum::body::to_bytes(req.into_body(), self.max_body_bytes()).await {
                Ok(b) => (b, None),
                Err(error) if !is_length_limit(&error) => {
                    return (
                        StatusCode::BAD_REQUEST,
                        format!("The request body did not arrive: {error}"),
                    )
                        .into_response();
                }
                Err(_) => {
                    return (
                        StatusCode::PAYLOAD_TOO_LARGE,
                        format!(
                            "Request body exceeds the {} byte limit. \
                             Raise max_body_bytes in settings to increase it.",
                            self.max_body_bytes()
                        ),
                    )
                        .into_response();
                }
            }
        };

        let mut req_ctx = RequestContext {
            method: req_method.clone(),
            uri: display_uri.clone(),
            headers: req_headers,
            body: req_body_bytes,
            host: host.clone(),
            // MITM supplies the upstream target up front; routing/dns middleware may
            // still override it during the chain.
            destination: mitm_destination,
            connection_id,
            stream_id,
            downstream_protocol,
            remote_addr,
            protocol_context: Some(protocol_context.clone()),
            ..Default::default()
        };
        req_ctx.push_flow(RequestFlowEvent::RequestReceived {
            method: req_method.clone(),
            host: host.clone(),
            path: display_uri.clone(),
        });

        debug!("Executing request middleware chain");
        if let MiddlewareOutcome::ShortCircuit(response) = self
            .execute_request_middleware(
                &mut req_ctx,
                RequestMetadata {
                    uri: &display_uri,
                    host: &host,
                    method: &req_method,
                },
            )
            .await
        {
            return *response;
        }

        let mut terminal_guard = self
            .terminal_guard_for_request(
                &req_ctx,
                start,
                "Client closed the downstream connection before oproxy recorded a terminal response.",
            )
            .await;

        let upstream = match self.prepare_upstream(&mut req_ctx).await {
            Ok(upstream) => upstream,
            Err(response) => {
                if let Some(guard) = terminal_guard.as_mut() {
                    guard.update_flow(&req_ctx.flow);
                    guard.record_failure(
                        response.status().as_u16(),
                        FlowStage::TargetResolution,
                        "Target resolution failed before oproxy recorded an upstream response.",
                    );
                }
                return *response;
            }
        };
        req_ctx.push_flow(RequestFlowEvent::Forwarded {
            target: upstream.url.clone(),
        });
        if let Some(guard) = terminal_guard.as_mut() {
            guard.update_flow(&req_ctx.flow);
        }
        debug!(url = %upstream.url, "Forwarding request");

        // Use the no-timeout streaming client for all proxied requests.
        // Proxied traffic can be arbitrarily long (SSE, large downloads); the timeout
        // client (pool.0) is reserved for control-plane outbound calls via http_client().
        let client = self.clients_for(&upstream).await.streaming;

        let mut request_builder = client
            .request(upstream.method, &upstream.url)
            .headers(upstream.headers);

        if let Some(stream) = streamed_request_body {
            // Relay the oversized request body unbuffered instead of
            // the (empty, since it was never read) req_ctx.body.
            request_builder = request_builder.body(reqwest::Body::wrap_stream(stream));
        } else if !req_ctx.body.is_empty() || req_ctx.headers.contains_key("content-length") {
            // Avoid attaching an empty body to methods like GET if the original request didn't specify one.
            // reqwest automatically adds `Content-Length: 0` if we call `.body()`, which strict servers reject.
            request_builder = request_builder.body(reqwest::Body::from(req_ctx.body.clone()));
        }

        let net_start = Instant::now();
        let response = request_builder.send().await;

        match response {
            Ok(res) => {
                let ttfb_ms = net_start.elapsed().as_millis() as u64;
                let status = res.status().as_u16();
                // Record the negotiated upstream protocol for observability.
                let upstream_protocol = protocol_label(res.version()).to_string();
                let mut res_headers = crate::middleware::HeaderMap::new();
                for (name, value) in res.headers().iter() {
                    // append (not insert) so duplicate upstream headers such as
                    // multiple Set-Cookie survive instead of collapsing to the last one.
                    res_headers.append(name.to_string(), value.to_str().unwrap_or("").to_string());
                }

                let content_type = header_value(&res_headers, "content-type").unwrap_or_default();
                strip_hop_by_hop_response_headers(&mut res_headers);

                // Large, chunked and live replies are passed on as they arrive,
                // unless something needs to change their body.
                let content_length = res.content_length();
                let is_chunked = res
                    .headers()
                    .get("transfer-encoding")
                    .and_then(|value| value.to_str().ok())
                    .is_some_and(|value| value.to_ascii_lowercase().contains("chunked"));
                let is_large = content_length.is_some_and(|n| n > self.stream_threshold_bytes());
                let live = is_live_stream(&content_type);
                let mut streams = live || is_chunked || is_large;
                let mut upstream_body = UpstreamBody::new(res);
                let mut body_rules_skipped = false;
                if streams {
                    let head = ResponseContext {
                        status,
                        headers: res_headers.clone(),
                        request_uri: display_uri.clone(),
                        request_host: host.clone(),
                        request_method: req_method.clone(),
                        protocol_context: req_ctx.protocol_context.clone(),
                        ..Default::default()
                    };
                    let chain = self.middleware_chain.read().await.clone();
                    if chain.wants_response_body(&head).await {
                        let limit = self.max_body_bytes();
                        let fits = content_length.is_none_or(|n| n <= limit as u64);
                        streams = live || !fits || !upstream_body.hold(limit).await;
                        body_rules_skipped = streams;
                    }
                }
                if streams {
                    let mut res_ctx = ResponseContext {
                        status,
                        headers: res_headers.clone(),
                        request_uri: display_uri.clone(),
                        session_id: upstream.session_id,
                        ttfb_ms,
                        request_host: host.clone(),
                        request_method: req_method.clone(),
                        protocol: Some(upstream_protocol.clone()),
                        protocol_context: req_ctx.protocol_context.clone(),
                        terminal_recording_pending: self.owns_terminal_response_recording().await,
                        // The body is not available at this point because
                        // it's about to be relayed to the client as it streams
                        // in, below, rather than buffered first. Recording is
                        // deferred until after it's been teed into a capped
                        // buffer, so tell InspectionMiddleware to skip its own
                        // (would-be-empty-body) record here.
                        response_body_observer_pending: true,
                        ..Default::default()
                    };
                    res_ctx.extend_flow(req_ctx.take_flow());
                    res_ctx.push_flow(RequestFlowEvent::ResponseReceived { status, ttfb_ms });
                    if let Some(guard) = terminal_guard.as_mut() {
                        guard.update_from_response(&res_ctx);
                    }
                    res_ctx.tags.push("streamed".to_string());
                    if body_rules_skipped {
                        res_ctx.tags.push(BODY_RULES_SKIPPED.to_string());
                    }
                    if let MiddlewareOutcome::ShortCircuit(response) =
                        self.finish_response(&mut res_ctx, &req_ctx).await
                    {
                        if let Some(guard) = terminal_guard.as_mut() {
                            guard.update_from_response(&res_ctx);
                            guard.record_failure(
                                response.status().as_u16(),
                                FlowStage::ResponseMiddleware,
                                "Response middleware stopped the streamed response before terminal recording.",
                            );
                        }
                        return *response;
                    }
                    if !res_ctx.body.is_empty() {
                        // Replaced without needing the original.
                        res_ctx
                            .tags
                            .retain(|tag| tag != "streamed" && tag != BODY_RULES_SKIPPED);
                        return self.complete(res_ctx, start, terminal_guard).await;
                    }
                    let status_code = StatusCode::from_u16(res_ctx.status)
                        .unwrap_or(StatusCode::INTERNAL_SERVER_ERROR);
                    let mut builder = Response::builder().status(status_code);
                    for (name, value) in &res_ctx.headers {
                        builder = builder.header(name, value);
                    }
                    // This branch builds its own response directly rather than
                    // via `response_builder()` (which every other response path
                    // uses), so it was the one place that never advertised the
                    // HTTP/3 listener - chunked/SSE responses never carried
                    // `alt-svc`, meaning clients could never discover HTTP/3
                    // for exactly the traffic most likely to be a long-lived
                    // connection worth upgrading. Match `response_builder()`'s
                    // behavior here too.
                    if let Some(alt_svc) = self.alt_svc_header.get() {
                        builder = builder.header("alt-svc", alt_svc);
                    }

                    // Tee the streamed body into a capped buffer while relaying
                    // every byte to the client unmodified; only what's
                    // *retained* for the session record is capped, not what
                    // the client receives.
                    let max_retained = self.max_body_bytes();
                    let expected_total = content_length.map(|length| length as usize);
                    let engine = self.clone();
                    let body_start = Instant::now();
                    let stream_body = Body::new(StreamBody::new(async_stream::stream! {
                        let mut terminal_guard = terminal_guard;
                        let mut res_ctx = res_ctx;
                        let mut upstream = upstream_body;
                        let mut retained: Vec<u8> = Vec::new();
                        let mut total_bytes: usize = 0;
                        let mut recorded_terminal = false;
                        let failure = loop {
                            let chunk = match upstream.chunk().await {
                                Ok(Some(chunk)) => chunk,
                                Ok(None) => break None,
                                Err(error) => break Some(error),
                            };
                            total_bytes += chunk.len();
                            if retained.len() < max_retained {
                                let remaining = max_retained - retained.len();
                                let take = remaining.min(chunk.len());
                                retained.extend_from_slice(&chunk[..take]);
                            }
                            if !recorded_terminal
                                && expected_total.is_some_and(|expected| total_bytes >= expected)
                            {
                                res_ctx.body_ms = body_start.elapsed().as_millis() as u64;
                                res_ctx.body = Bytes::from(retained.clone());
                                res_ctx.push_flow(RequestFlowEvent::Completed {
                                    status: res_ctx.status,
                                    latency_ms: start.elapsed().as_millis() as u64,
                                });
                                engine.record_streamed_response(res_ctx.clone(), total_bytes).await;
                                if let Some(guard) = terminal_guard.as_mut() {
                                    guard.disarm();
                                }
                                recorded_terminal = true;
                            }
                            yield Ok::<_, reqwest::Error>(Frame::data(chunk));
                        };
                        if !recorded_terminal {
                            res_ctx.body_ms = body_start.elapsed().as_millis() as u64;
                            res_ctx.body = Bytes::from(retained);
                            res_ctx.push_flow(end_of_response(&failure, res_ctx.status, start));
                            engine.record_streamed_response(res_ctx, total_bytes).await;
                            if let Some(guard) = terminal_guard.as_mut() {
                                guard.disarm();
                            }
                        }
                        match failure {
                            Some(error) => yield Err(error),
                            None => {
                                let trailers = upstream.into_trailers();
                                if !trailers.is_empty() {
                                    yield Ok(Frame::trailers(to_http_trailers(&trailers)));
                                }
                            }
                        }
                    }));
                    return builder
                        .body(stream_body)
                        .unwrap_or_else(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response());
                }

                let body_start = Instant::now();
                let (res_bytes, trailers) = match upstream_body.collect().await {
                    Ok(complete) => complete,
                    Err(error) => {
                        let response = self
                            .record_forward_failure(
                                &error,
                                RequestMetadata {
                                    uri: &display_uri,
                                    host: &host,
                                    method: &req_method,
                                },
                                upstream.session_id,
                                upstream.protocol_context,
                                ttfb_ms,
                                req_ctx.take_flow(),
                            )
                            .await;
                        if let Some(guard) = terminal_guard.as_mut() {
                            guard.disarm();
                        }
                        return response;
                    }
                };
                let body_ms = body_start.elapsed().as_millis() as u64;

                // Decompress gzip/deflate if the upstream ignored our stripped Accept-Encoding.
                // On success strip Content-Encoding and Content-Length so they match the decoded body.
                // The canonical decoded bytes are the single source of truth; binary vs. text
                // presentation (base64 for the UI) is handled at serialisation time.
                let res_body =
                    decoded_response_body(&mut res_headers, &res_bytes, self.max_body_bytes());

                let mut res_ctx = ResponseContext {
                    status,
                    headers: res_headers,
                    body: res_body,
                    trailers,
                    request_uri: display_uri.clone(),
                    session_id: upstream.session_id,
                    ttfb_ms,
                    body_ms,
                    request_host: host.clone(),
                    request_method: req_method.clone(),
                    protocol: Some(upstream_protocol.clone()),
                    protocol_context: req_ctx.protocol_context.clone(),
                    terminal_recording_pending: self.owns_terminal_response_recording().await,
                    ..Default::default()
                };
                res_ctx.extend_flow(req_ctx.take_flow());
                res_ctx.push_flow(RequestFlowEvent::ResponseReceived { status, ttfb_ms });
                if let Some(guard) = terminal_guard.as_mut() {
                    guard.update_from_response(&res_ctx);
                }
                if request_streamed_unbuffered {
                    // The request body was relayed unbuffered because
                    // it exceeded max_body_bytes, so request-side body-mutating
                    // middleware couldn't see it either. Tag the session so
                    // that's visible, same as the response-streaming case.
                    res_ctx.tags.push("streamed".to_string());
                }

                debug!("Executing response middleware chain");
                if let MiddlewareOutcome::ShortCircuit(response) =
                    self.finish_response(&mut res_ctx, &req_ctx).await
                {
                    if let Some(guard) = terminal_guard.as_mut() {
                        guard.update_from_response(&res_ctx);
                        guard.record_failure(
                            response.status().as_u16(),
                            FlowStage::ResponseMiddleware,
                            "Response middleware stopped the response before terminal recording.",
                        );
                    }
                    return *response;
                }
                self.complete(res_ctx, start, terminal_guard).await
            }
            Err(error) => {
                let response = self
                    .record_forward_failure(
                        &error,
                        RequestMetadata {
                            uri: &display_uri,
                            host: &host,
                            method: &req_method,
                        },
                        upstream.session_id,
                        upstream.protocol_context,
                        net_start.elapsed().as_millis() as u64,
                        req_ctx.take_flow(),
                    )
                    .await;
                if let Some(guard) = terminal_guard.as_mut() {
                    guard.disarm();
                }
                response
            }
        }
    }

    /// Records a reply that is ready as a whole and answers with it.
    async fn complete(
        &self,
        mut response: ResponseContext,
        started_at: Instant,
        terminal_guard: Option<TerminalSessionGuard>,
    ) -> Response {
        let latency_ms = started_at.elapsed().as_millis() as u64;
        info!(
            method = %response.request_method,
            uri = %response.request_uri,
            status = response.status,
            latency_ms,
            "Request completed"
        );
        response.push_flow(RequestFlowEvent::Completed {
            status: response.status,
            latency_ms,
        });
        self.record_response_with_optional_size(&response, None)
            .await;
        if let Some(mut guard) = terminal_guard {
            guard.disarm();
        }
        self.response_builder(&response)
            .body(body_with_trailers(response.body, &response.trailers))
            .unwrap_or_else(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response())
    }

    /// Streaming-class forwarding: relays the request body upstream without
    /// buffering and streams the response straight back. Reached only when every
    /// active plugin declared a streaming-capable body hint, so the request chain
    /// runs head-only (no plugin needs or mutates the body) and inspection is
    /// limited to headers/metadata in v1 (streaming = inspect-only).
    async fn forward_stream(
        self: Arc<Self>,
        req: Request<Body>,
        request: StreamRequest,
    ) -> Response {
        let StreamRequest {
            method: req_method,
            uri,
            display_uri,
            headers: req_headers,
            host,
            destination: mitm_destination,
            started_at: start,
            identity,
            protocol_context,
        } = request;
        let req_uri = uri.to_string();
        let mut req_ctx = RequestContext {
            method: req_method.clone(),
            uri: display_uri.clone(),
            headers: req_headers,
            host: host.clone(),
            destination: mitm_destination,
            connection_id: identity.connection_id,
            stream_id: identity.stream_id,
            downstream_protocol: identity.downstream_protocol,
            remote_addr: identity.remote_addr,
            protocol_context: Some(protocol_context.clone()),
            ..Default::default()
        };
        req_ctx.push_flow(RequestFlowEvent::RequestReceived {
            method: req_method.clone(),
            host: host.clone(),
            path: display_uri.clone(),
        });

        if let MiddlewareOutcome::ShortCircuit(response) = self
            .execute_request_middleware(
                &mut req_ctx,
                RequestMetadata {
                    uri: &display_uri,
                    host: &host,
                    method: &req_method,
                },
            )
            .await
        {
            return *response;
        }

        let mut terminal_guard = self
            .terminal_guard_for_request(
                &req_ctx,
                start,
                "Client closed the downstream stream before oproxy recorded a terminal response.",
            )
            .await;

        let upstream = match self.prepare_upstream(&mut req_ctx).await {
            Ok(upstream) => upstream,
            Err(response) => {
                if let Some(guard) = terminal_guard.as_mut() {
                    guard.update_flow(&req_ctx.flow);
                    guard.record_failure(
                        response.status().as_u16(),
                        FlowStage::TargetResolution,
                        "Target resolution failed before oproxy recorded an upstream response.",
                    );
                }
                return *response;
            }
        };
        req_ctx.push_flow(RequestFlowEvent::Forwarded {
            target: upstream.url.clone(),
        });
        if let Some(guard) = terminal_guard.as_mut() {
            guard.update_flow(&req_ctx.flow);
        }

        let client = self.clients_for(&upstream).await.streaming;

        // Collect stream observers now — after the request chain has set session_id
        // and other side-channel fields — so observers can capture that state.
        // Observers are created before send() so they can also tap the request body.
        let observers_arc = {
            let chain = self.middleware_chain.read().await;
            let observers = chain.stream_observers(&req_ctx);
            std::sync::Arc::new(tokio::sync::Mutex::new(observers))
        };

        // Relay request body as a stream, feeding each chunk to observers.
        let obs_for_req = observers_arc.clone();
        let body_stream = async_stream::stream! {
            let mut body = req.into_body().into_data_stream();
            while let Some(result) = body.next().await {
                match result {
                    Ok(bytes) => {
                        let mut next = Some(bytes);
                        let mut observers = obs_for_req.lock().await;
                        for observer in observers.iter_mut() {
                            let Some(bytes) = next.take() else { break };
                            next = observer.on_request_chunk(bytes).await;
                        }
                        drop(observers);
                        if let Some(bytes) = next
                            && !bytes.is_empty()
                        {
                            yield Ok::<_, axum::Error>(bytes);
                        }
                    }
                    Err(err) => yield Err(err),
                }
            }
        };
        let request_builder = client
            .request(upstream.method, &upstream.url)
            .headers(upstream.headers)
            .body(reqwest::Body::wrap_stream(body_stream));

        let net_start = Instant::now();
        match request_builder.send().await {
            Ok(res) => {
                let ttfb_ms = net_start.elapsed().as_millis() as u64;
                let status = res.status().as_u16();
                let upstream_protocol = protocol_label(res.version()).to_string();
                let mut res_headers = crate::middleware::HeaderMap::new();
                for (name, value) in res.headers().iter() {
                    res_headers.append(name.to_string(), value.to_str().unwrap_or("").to_string());
                }
                strip_hop_by_hop_response_headers(&mut res_headers);

                let mut res_ctx = ResponseContext {
                    status,
                    headers: res_headers,
                    request_uri: display_uri.clone(),
                    session_id: upstream.session_id,
                    ttfb_ms,
                    request_host: host.clone(),
                    request_method: req_method.clone(),
                    protocol: Some(upstream_protocol),
                    protocol_context: req_ctx.protocol_context.clone(),
                    terminal_recording_pending: self.owns_terminal_response_recording().await,
                    // Signal to InspectionMiddleware that recording is deferred to
                    // the BodyObserver so that on_response skips size recording.
                    response_body_observer_pending: true,
                    ..Default::default()
                };
                res_ctx.extend_flow(req_ctx.take_flow());
                res_ctx.push_flow(RequestFlowEvent::ResponseReceived { status, ttfb_ms });
                if let Some(guard) = terminal_guard.as_mut() {
                    guard.update_from_response(&res_ctx);
                }

                if let MiddlewareOutcome::ShortCircuit(response) =
                    self.finish_response(&mut res_ctx, &req_ctx).await
                {
                    if let Some(guard) = terminal_guard.as_mut() {
                        guard.update_from_response(&res_ctx);
                        guard.record_failure(
                            response.status().as_u16(),
                            FlowStage::ResponseMiddleware,
                            "Response middleware stopped the streamed response before terminal recording.",
                        );
                    }
                    return *response;
                }

                let encoded_response = header_value(&res_ctx.headers, "content-encoding")
                    .map(|value| !value.trim().is_empty())
                    .unwrap_or(false);
                let content_type = header_value(&res_ctx.headers, "content-type")
                    .unwrap_or_default()
                    .to_ascii_lowercase();
                let content_length = res.content_length();
                if encoded_response
                    && !content_type.contains("text/event-stream")
                    && content_length.is_none_or(|len| len <= self.max_body_bytes() as u64)
                {
                    let body_start = Instant::now();
                    // Read with the cap enforced DURING the read: chunked encoded
                    // responses carry no content-length, so buffering via
                    // `res.bytes()` first and checking the size afterwards would
                    // let a hostile upstream exhaust memory before the check runs.
                    let max = self.max_body_bytes();
                    let mut upstream = UpstreamBody::new(res);
                    let mut raw: Vec<u8> =
                        Vec::with_capacity(content_length.unwrap_or(0).min(64 * 1024) as usize);
                    let mut too_large = false;
                    while let Ok(Some(chunk)) = upstream.chunk().await {
                        if raw.len() + chunk.len() > max {
                            too_large = true;
                            break;
                        }
                        raw.extend_from_slice(&chunk);
                    }
                    if !too_large {
                        let raw = Bytes::from(raw);
                        res_ctx.trailers = upstream.into_trailers();
                        let decoded = decoded_response_body(&mut res_ctx.headers, &raw, max);
                        res_ctx.body = decoded.clone();
                        res_ctx.body_ms = body_start.elapsed().as_millis() as u64;
                        res_ctx.response_body_observer_pending = false;
                        res_ctx.push_flow(RequestFlowEvent::Completed {
                            status: res_ctx.status,
                            latency_ms: start.elapsed().as_millis() as u64,
                        });

                        let mut observers = std::mem::take(&mut *observers_arc.lock().await);
                        for obs in &mut observers {
                            obs.on_response_head(&res_ctx, start).await;
                            let _ = obs.on_chunk(decoded.clone()).await;
                        }
                        let end = StreamEnd {
                            trailers: &res_ctx.trailers,
                            error: None,
                        };
                        for obs in observers {
                            obs.finish(&end).await;
                        }
                        if let Some(guard) = terminal_guard.as_mut() {
                            guard.disarm();
                        }

                        let builder = self.response_builder(&res_ctx);
                        return builder
                            .body(body_with_trailers(decoded, &res_ctx.trailers))
                            .unwrap_or_else(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response());
                    }
                    let message = format!(
                        "encoded response exceeded max_body_bytes ({}) while normalizing content-encoding",
                        self.max_body_bytes()
                    );
                    res_ctx.status = StatusCode::PAYLOAD_TOO_LARGE.as_u16();
                    res_ctx.headers = crate::middleware::HeaderMap::new();
                    res_ctx.body = Bytes::from(message.clone());
                    res_ctx.body_ms = body_start.elapsed().as_millis() as u64;
                    res_ctx.response_body_observer_pending = false;
                    res_ctx.push_flow(RequestFlowEvent::Completed {
                        status: res_ctx.status,
                        latency_ms: start.elapsed().as_millis() as u64,
                    });
                    self.record_response_with_optional_size(&res_ctx, None)
                        .await;
                    if let Some(guard) = terminal_guard.as_mut() {
                        guard.disarm();
                    }
                    return (StatusCode::PAYLOAD_TOO_LARGE, message).into_response();
                }

                res_ctx.tags.push("streamed".to_string());

                // Observers stay inside the shared Arc for the rest of the
                // exchange: for bidirectional streams (gRPC bidi) the response
                // head can arrive while the client is still sending request
                // messages, so stealing the observers here would silently stop
                // request-side frame inspection mid-stream. Both directions lock
                // the mutex per chunk instead; the response stream takes the
                // observers out only after the response body completes.
                {
                    let mut observers = observers_arc.lock().await;
                    for obs in observers.iter_mut() {
                        obs.on_response_head(&res_ctx, start).await;
                    }
                    // Observers may drop or resize frames (gRPC frame breakpoints),
                    // which would falsify a fixed content-length; the streamed body
                    // is delivered chunked instead.
                    if !observers.is_empty() {
                        remove_header(&mut res_ctx.headers, "content-length");
                    }
                }

                info!(
                    method = %req_method,
                    uri = %req_uri,
                    status = res_ctx.status,
                    latency_ms = start.elapsed().as_millis(),
                    "Streaming request completed"
                );

                let mut upstream = UpstreamBody::new(res);
                let builder = self.response_builder(&res_ctx);
                if upstream.is_finished() {
                    let observers = std::mem::take(&mut *observers_arc.lock().await);
                    let end = StreamEnd {
                        trailers: &crate::middleware::HeaderMap::new(),
                        error: None,
                    };
                    for obs in observers {
                        obs.finish(&end).await;
                    }
                    if let Some(guard) = terminal_guard.as_mut() {
                        guard.disarm();
                    }
                    return builder
                        .body(Body::empty())
                        .unwrap_or_else(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response());
                }
                let stream_body = Body::new(StreamBody::new(async_stream::stream! {
                    let mut terminal_guard = terminal_guard;
                    let observers_arc = observers_arc;
                    let failure = loop {
                        let chunk = match upstream.chunk().await {
                            Ok(Some(chunk)) => chunk,
                            Ok(None) => break None,
                            Err(error) => break Some(error),
                        };
                        let mut next = Some(chunk);
                        {
                            // Lock held across on_chunk: a paused frame breakpoint
                            // intentionally pauses the whole exchange (both
                            // directions), matching buffered-path semantics.
                            let mut observers = observers_arc.lock().await;
                            for obs in observers.iter_mut() {
                                let Some(bytes) = next.take() else { break };
                                next = obs.on_chunk(bytes).await;
                            }
                        }
                        if let Some(bytes) = next
                            && !bytes.is_empty()
                        {
                            yield Ok::<_, reqwest::Error>(Frame::data(bytes));
                        }
                    };
                    let trailers = upstream.into_trailers();
                    // Response complete: take the observers out (a still-running
                    // request stream then sees an empty set) and finalize.
                    let observers = std::mem::take(&mut *observers_arc.lock().await);
                    let end = StreamEnd {
                        trailers: &trailers,
                        error: failure.as_ref().map(ToString::to_string),
                    };
                    for obs in observers {
                        obs.finish(&end).await;
                    }
                    if let Some(guard) = terminal_guard.as_mut() {
                        guard.disarm();
                    }
                    match failure {
                        Some(error) => yield Err(error),
                        None if !trailers.is_empty() => {
                            yield Ok(Frame::trailers(to_http_trailers(&trailers)));
                        }
                        None => {}
                    }
                }));
                builder
                    .body(stream_body)
                    .unwrap_or_else(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response())
            }
            Err(error) => {
                let response = self
                    .record_forward_failure(
                        &error,
                        RequestMetadata {
                            uri: &display_uri,
                            host: &host,
                            method: &req_method,
                        },
                        upstream.session_id,
                        upstream.protocol_context,
                        net_start.elapsed().as_millis() as u64,
                        req_ctx.take_flow(),
                    )
                    .await;
                if let Some(guard) = terminal_guard.as_mut() {
                    guard.disarm();
                }
                response
            }
        }
    }
}

/// The last entry of a session's flow: how its response ended.
pub(crate) fn end_of_response(
    failure: &Option<impl std::fmt::Display>,
    status: u16,
    start: Instant,
) -> RequestFlowEvent {
    match failure {
        Some(error) => RequestFlowEvent::Failed {
            stage: FlowStage::Forwarding,
            message: format!("The upstream response broke off: {error}"),
        },
        None => RequestFlowEvent::Completed {
            status,
            latency_ms: start.elapsed().as_millis() as u64,
        },
    }
}

fn is_length_limit(error: &axum::Error) -> bool {
    std::iter::successors(Some(error as &dyn std::error::Error), |e| e.source())
        .any(|e| e.is::<http_body_util::LengthLimitError>())
}

/// Classify a failed upstream request into a short, actionable cause
/// for client-facing errors. `reqwest` and rustls
/// don't expose a single stable typed cause across DNS/connect/TLS failures,
/// so this is a best-effort match on well-known substrings in the error's
/// `Display` and its `source()` chain (already flattened into
/// `source_chain` by the caller) - falling back to the raw error text when
/// nothing recognisable matches.
fn classify_forward_error(error: &reqwest::Error, source_chain: &str) -> String {
    if error.is_timeout() {
        return "the upstream connection timed out".to_string();
    }
    let haystack = source_chain.to_ascii_lowercase();
    if haystack.contains("certificate")
        || haystack.contains("unknownissuer")
        || haystack.contains("invalid peer certificate")
        || haystack.contains("invalidcertificate")
    {
        return "TLS certificate verification failed for the upstream server \
                (it may be using a self-signed or otherwise untrusted \
                certificate). If this is expected, e.g. a dev/staging \
                upstream, set OPROXY_INSECURE_UPSTREAM=1 - see \
                docs/configuration.md for the tradeoffs."
            .to_string();
    }
    if haystack.contains("dns error")
        || haystack.contains("failed to lookup address")
        || haystack.contains("nodename nor servname")
        || haystack.contains("name or service not known")
        || haystack.contains("no such host")
    {
        return "DNS resolution failed for the upstream host".to_string();
    }
    // "actively refused" covers Windows' WSAECONNREFUSED wording ("...the
    // target machine actively refused it"), which doesn't contain the
    // literal phrase "connection refused" the way Linux/macOS errors do.
    if haystack.contains("connection refused") || haystack.contains("actively refused") {
        return "the upstream server refused the connection (nothing appears \
                to be listening on that host/port)"
            .to_string();
    }
    if haystack.contains("connection reset") {
        return "the upstream server reset the connection".to_string();
    }
    if haystack.contains("no route to host") || haystack.contains("network is unreachable") {
        return "the upstream host is unreachable".to_string();
    }
    if error.is_connect() {
        return format!("failed to connect to the upstream server: {error}");
    }
    format!("{error}")
}

#[cfg(test)]
mod tests {
    use super::{
        TerminalSessionGuard, classify_forward_error, decoded_response_body, display_request_uri,
    };
    use crate::core::forward::{ApplicationProtocol, BodyMode, ProtocolContext};
    use crate::middleware::RequestContext;
    use crate::session::{FlowStage, RequestFlowEvent, SessionManager};
    use axum::http::{Uri, Version};
    use bytes::Bytes;
    use flate2::{Compression, write::ZlibEncoder};
    use std::io::Write as _;
    use std::sync::Arc;
    use std::time::Instant;

    // ── Upstream error classification ───────────────────────────────────────
    //
    // `classify_forward_error` only calls `error.is_timeout()`/`is_connect()`
    // before falling through to substring matching on the (separately
    // constructed) `source_chain` string, so any real, non-timeout
    // `reqwest::Error` is enough to drive every branch below - what matters
    // for these tests is the crafted `source_chain` text, not how the error
    // itself was produced. A connect-refused-on-loopback request is a cheap,
    // deterministic way to get a real `reqwest::Error` without any network
    // dependency (nothing external is contacted).
    async fn any_real_forward_error() -> reqwest::Error {
        reqwest::Client::new()
            .get("http://127.0.0.1:1/unreachable")
            .send()
            .await
            .expect_err("port 1 should refuse the connection")
    }

    #[tokio::test]
    async fn classify_forward_error_recognises_tls_certificate_failures() {
        let error = any_real_forward_error().await;
        let msg = classify_forward_error(&error, "invalid peer certificate: UnknownIssuer");
        assert!(msg.contains("TLS certificate verification failed"), "{msg}");
        assert!(
            msg.contains("OPROXY_INSECURE_UPSTREAM"),
            "must point at the escape hatch: {msg}"
        );
    }

    #[tokio::test]
    async fn terminal_guard_records_cancelled_terminal_response_for_protocol_contexts() {
        let cases = [
            (
                "http1",
                "GET",
                ProtocolContext::http(
                    Version::HTTP_11,
                    "http",
                    ApplicationProtocol::Http,
                    BodyMode::Full,
                ),
            ),
            (
                "grpc-h2",
                "POST",
                ProtocolContext::http(
                    Version::HTTP_2,
                    "https",
                    ApplicationProtocol::Grpc,
                    BodyMode::StreamMessages,
                ),
            ),
            (
                "http3",
                "GET",
                ProtocolContext::http(
                    Version::HTTP_3,
                    "https",
                    ApplicationProtocol::Http,
                    BodyMode::Full,
                ),
            ),
            ("websocket", "GET", ProtocolContext::websocket("ws")),
            ("socks5", "CONNECT", ProtocolContext::socks5_tunnel()),
        ];

        for (name, method, context) in cases {
            let session_manager = Arc::new(SessionManager::new(10_000));
            let id = format!("cancelled-{name}");
            let mut request = RequestContext {
                method: method.to_string(),
                uri: format!("{}://example.test/{name}", context.scheme),
                host: "example.test".to_string(),
                protocol_context: Some(context.clone()),
                downstream_protocol: Some(context.downstream.label().to_string()),
                ..Default::default()
            };
            request.push_flow(RequestFlowEvent::RequestReceived {
                method: method.to_string(),
                host: "example.test".to_string(),
                path: request.uri.clone(),
            });
            session_manager.record_request(id.clone(), request.clone());
            session_manager.flush().await;

            let mut guard = TerminalSessionGuard::new(
                session_manager.clone(),
                id.clone(),
                request.uri.clone(),
                request.host.clone(),
                request.method.clone(),
                Some(context.clone()),
                request.flow.clone(),
                Instant::now(),
                "cancelled by test",
            );
            guard.protocol = Some(context.downstream.label().to_string());
            drop(guard);
            session_manager.flush().await;

            let session = session_manager.get_session(&id).expect("session");
            let response = session.response.expect("terminal response");
            assert_eq!(response.status, 499, "{name}");
            assert_eq!(response.protocol_context.as_ref(), Some(&context), "{name}");
            assert!(matches!(
                session.flow.last(),
                Some(RequestFlowEvent::Failed {
                    stage: FlowStage::Forwarding,
                    message
                }) if message == "cancelled by test"
            ));
            assert_eq!(
                session.metrics.and_then(|metrics| metrics.protocol),
                Some(context.downstream.label().to_string()),
                "{name}"
            );
        }
    }

    #[tokio::test]
    async fn classify_forward_error_recognises_dns_failures() {
        let error = any_real_forward_error().await;
        let msg = classify_forward_error(
            &error,
            "dns error: failed to lookup address information: Name or service not known",
        );
        assert!(msg.contains("DNS resolution failed"), "{msg}");
    }

    #[tokio::test]
    async fn classify_forward_error_recognises_connection_refused_both_platforms() {
        let error = any_real_forward_error().await;
        for text in [
            "Connection refused (os error 111)",
            "No connection could be made because the target machine actively refused it. (os error 10061)",
        ] {
            let msg = classify_forward_error(&error, text);
            assert!(msg.contains("refused the connection"), "{text} -> {msg}");
        }
    }

    #[tokio::test]
    async fn classify_forward_error_recognises_connection_reset_and_unreachable() {
        let error = any_real_forward_error().await;
        assert!(
            classify_forward_error(&error, "Connection reset by peer (os error 104)")
                .contains("reset the connection")
        );
        assert!(
            classify_forward_error(&error, "No route to host (os error 113)")
                .contains("unreachable")
        );
        assert!(
            classify_forward_error(&error, "Network is unreachable (os error 101)")
                .contains("unreachable")
        );
    }

    #[tokio::test]
    async fn classify_forward_error_falls_back_for_connect_errors() {
        let error = any_real_forward_error().await;
        assert!(
            error.is_connect(),
            "test setup: connecting to port 1 should produce a connect-class error"
        );
        let msg = classify_forward_error(&error, "some totally unrecognised diagnostic text");
        assert_eq!(
            msg,
            format!("failed to connect to the upstream server: {error}"),
            "an unrecognised connect-class cause must still say *something* \
             actionable, not swallow it"
        );
    }

    #[test]
    fn display_request_uri_uses_mitm_destination_for_origin_form_requests() {
        let uri: Uri = "/login?next=1".parse().unwrap();

        assert_eq!(
            display_request_uri(&uri, Some("https://example.com"), "example.com"),
            "https://example.com/login?next=1"
        );
    }

    #[test]
    fn display_request_uri_preserves_absolute_forward_proxy_uri() {
        let uri: Uri = "http://api.example.test/v1?q=1".parse().unwrap();

        assert_eq!(
            display_request_uri(&uri, None, "api.example.test"),
            "http://api.example.test/v1?q=1"
        );
    }

    #[test]
    fn display_request_uri_keeps_root_path_for_mitm_requests() {
        let uri: Uri = "/".parse().unwrap();

        assert_eq!(
            display_request_uri(&uri, Some("https://example.com"), "example.com"),
            "https://example.com/"
        );
    }

    #[test]
    fn upstream_path_is_what_follows_the_host() {
        for (uri, path) in [
            ("http://h/a?b=1", "/a?b=1"),
            ("http://h", "/"),
            ("http://h?b=1", "/?b=1"),
            ("https://h:1/a?u=http://x/y", "/a?u=http://x/y"),
            ("/a?u=http://x/y", "/a?u=http://x/y"),
            ("http://h/a#part", "/a"),
        ] {
            assert_eq!(super::wire::upstream_path(uri), path, "{uri}");
        }
    }

    #[test]
    fn decoded_response_body_decodes_zlib_wrapped_deflate() {
        let mut encoder = ZlibEncoder::new(Vec::new(), Compression::default());
        encoder.write_all(b"hello-deflate-body").unwrap();
        let compressed = encoder.finish().unwrap();
        let mut headers = crate::middleware::HeaderMap::new();
        headers.insert("Content-Encoding".to_string(), "deflate".to_string());
        headers.insert("Content-Length".to_string(), compressed.len().to_string());

        let bytes = decoded_response_body(&mut headers, &Bytes::from(compressed), 1024);

        assert_eq!(&bytes[..], b"hello-deflate-body");
        assert!(!headers.contains_key("Content-Encoding"));
        assert!(!headers.contains_key("Content-Length"));
    }

    #[test]
    fn decoded_response_body_decodes_zstd() {
        let compressed = zstd::stream::encode_all(&b"hello-zstd-body"[..], 0).unwrap();
        let mut headers = crate::middleware::HeaderMap::new();
        headers.insert("Content-Encoding".to_string(), "zstd".to_string());
        headers.insert("Content-Length".to_string(), compressed.len().to_string());

        let bytes = decoded_response_body(&mut headers, &Bytes::from(compressed), 1024);

        assert_eq!(&bytes[..], b"hello-zstd-body");
        assert!(!headers.contains_key("Content-Encoding"));
        assert!(!headers.contains_key("Content-Length"));
    }

    #[test]
    fn decoded_response_body_preserves_invalid_zstd_frames() {
        let complete = zstd::stream::encode_all(&b"complete decoded payload"[..], 0).unwrap();
        let malformed = vec![0x28, 0xb5, 0x2f, 0xfd, 0xff];
        for frame in [malformed, complete[..complete.len() - 1].to_vec()] {
            let mut headers = crate::middleware::HeaderMap::new();
            headers.insert("Content-Encoding".to_string(), "zstd".to_string());
            headers.insert("Content-Length".to_string(), frame.len().to_string());
            let original_headers = headers.clone();
            let original = Bytes::from(frame);

            let decoded = decoded_response_body(&mut headers, &original, 1024);

            assert_eq!(
                decoded, original,
                "invalid frames must not return partial data"
            );
            assert_eq!(headers, original_headers);
        }
    }

    #[test]
    fn decoded_response_body_strips_stale_zstd_header_for_plain_body() {
        let mut headers = crate::middleware::HeaderMap::new();
        headers.insert("Content-Encoding".to_string(), "zstd".to_string());
        headers.insert("Content-Length".to_string(), "15".to_string());

        let bytes =
            decoded_response_body(&mut headers, &Bytes::from_static(b"already decoded"), 1024);

        assert_eq!(&bytes[..], b"already decoded");
        assert!(!headers.contains_key("Content-Encoding"));
        assert!(!headers.contains_key("Content-Length"));
    }

    #[tokio::test]
    async fn streamed_response_waits_for_queued_request() {
        let sessions: crate::session::SharedSessionManager =
            std::sync::Arc::new(crate::session::SessionManager::new(10));
        let engine = super::ProxyEngine::new(super::ProxyEngineConfig::default());
        engine
            .set_short_circuit_session_manager(sessions.clone())
            .await;

        // No flush: the request is still queued when the response is recorded.
        sessions.record_request(
            "fast".to_string(),
            crate::middleware::RequestContext::default(),
        );
        assert!(sessions.get_session("fast").is_none());
        let response = crate::middleware::ResponseContext {
            status: 200,
            session_id: Some("fast".to_string()),
            tags: vec!["streamed".to_string()],
            ..Default::default()
        };
        engine.record_streamed_response(response, 42).await;
        sessions.flush().await;

        let session = sessions.get_session("fast").unwrap();
        let metrics = session.metrics.expect("metrics must be recorded");
        assert_eq!(metrics.response_size_bytes, 42);
        assert_eq!(session.tags, ["streamed"]);
    }
}
