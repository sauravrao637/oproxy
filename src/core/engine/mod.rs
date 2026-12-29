//! The proxy engine: takes a request in, sends it to its server, and takes the
//! reply back.
//!
//! [`ProxyEngine::handle_request_with_destination`] shows the whole way. Each
//! step has a module of its own; [`InFlight`] lists them.

mod certified_for;
mod clients;
#[cfg(test)]
mod dependency_tests;
mod in_flight;
mod own_address;
mod receive;
mod recording;
mod reply;
mod rules;
mod send;
mod target;
mod tunnel_sessions;
mod upstream_body;
mod websocket;
mod wire;

pub use clients::check_upstream_proxy;
pub(crate) use in_flight::{Ended, InFlight, RequestBody};
pub(crate) use recording::{TerminalSessionGuard, end_of_response};
pub(crate) use send::{Patience, UpstreamReply};
pub(crate) use target::PreparedUpstream;
pub(crate) use tunnel_sessions::TunnelSession;
pub(crate) use websocket::{NotOpened, UpstreamWebSocket, new_websocket};
pub use wire::{is_binary_content_type, protocol_label};

use crate::middleware::{
    BodyObserver, chain::MiddlewareChain, plugins::dns_override::SharedDnsOverrides,
};
use axum::{
    body::Body,
    http::{Request, StatusCode},
    response::{IntoResponse, Response},
};
use clients::{ClientSettings, UpstreamClients};
use own_address::OwnAddress;
use reply::Delivery;
use reqwest::Client;
use std::{
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
    time::Duration,
};
use tokio::sync::{Mutex, RwLock};
use tracing::instrument;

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

/// Those who watch the bodies of one exchange pass, in both directions.
type SharedObservers = Arc<Mutex<Vec<Box<dyn BodyObserver>>>>;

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
    pub(crate) own_address: OwnAddress,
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
///     bind_ports: vec![8080],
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
    /// Every TCP port that oproxy listens on.
    pub bind_ports: Vec<u16>,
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
            bind_ports: vec![8080],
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
            bind_ports,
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
            timeout: (timeout_secs > 0).then(|| Duration::from_secs(timeout_secs)),
            max_idle_per_host: pool_max_idle_per_host,
            idle_timeout: Duration::from_secs(pool_idle_timeout_secs),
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
            own_address: OwnAddress::new(&bind_host, bind_ports),
            alt_svc_header: std::sync::OnceLock::new(),
        }
    }

    pub async fn set_short_circuit_session_manager(
        &self,
        session_manager: crate::session::SharedSessionManager,
    ) {
        *self.short_circuit_session_manager.write().await = Some(session_manager);
    }

    /// Returns a clone of the HTTP client (cheap — reqwest::Client is Arc-wrapped internally).
    pub async fn http_client(&self) -> Client {
        self.clients.read().await.default.timed.clone()
    }

    /// How long to wait for the reply to a request that oproxy makes now.
    pub(crate) async fn limited_patience(&self) -> Patience {
        let limit = self.clients.read().await.timeout();
        let deadline = limit.and_then(|limit| tokio::time::Instant::now().checked_add(limit));
        deadline.map_or(Patience::Unlimited, Patience::Until)
    }

    /// Rebuilds both clients with a new upstream proxy URL. Pass None to disable proxy.
    pub async fn set_upstream_proxy(&self, proxy_url: Option<&str>) {
        let proxy_url = proxy_url.map(str::to_string);
        self.clients.write().await.set_upstream_proxy(proxy_url);
    }

    /// The authority that signs certificates for TLS in tunnels. Without it, oproxy
    /// does not read what tunnels carry.
    pub(crate) fn interceptor(&self) -> Option<&Arc<crate::certs::CertificateAuthority>> {
        self.ca.as_ref().filter(|_| self.mitm_enabled)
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

    pub async fn handle_request(self: Arc<Self>, req: Request<Body>) -> Response {
        self.handle_request_with_destination(req, None).await
    }

    /// Like [`handle_request`](Self::handle_request), for a server that the TLS
    /// layer names. Clients cannot name one themselves, because it is not part of
    /// the request.
    #[instrument(skip(self, request, destination))]
    pub async fn handle_request_with_destination(
        self: Arc<Self>,
        request: Request<Body>,
        destination: Option<String>,
    ) -> Response {
        // The transport layer handles these; this is a safety net.
        if request.method() == axum::http::Method::CONNECT {
            let message = "CONNECT should be handled upstream";
            return (StatusCode::BAD_GATEWAY, message).into_response();
        }
        // A client that uses oproxy as its proxy would look for HTTP/3 at the server.
        let direct = destination.is_none() && request.uri().scheme().is_none();
        let reply = self.pass_on(request, destination).await;
        let mut reply = reply.unwrap_or_else(IntoResponse::into_response);
        let alt_svc = self.alt_svc_header.get().filter(|_| direct);
        if let Some(alt_svc) = alt_svc.and_then(|value| value.parse().ok()) {
            reply.headers_mut().append("alt-svc", alt_svc);
        }
        reply
    }

    async fn pass_on(
        &self,
        request: Request<Body>,
        destination: Option<String>,
    ) -> Result<Response, Ended> {
        let (mut exchange, body) = self.receive_request(request, destination).await?;
        self.apply_request_rules(&mut exchange).await?;
        let upstream = self
            .prepare_upstream(&mut exchange, Patience::Unlimited)
            .await?;

        let observers = self.observers(&exchange).await;
        let mut reply = self
            .send(
                &mut exchange,
                upstream,
                body,
                &observers,
                Patience::Unlimited,
            )
            .await?;
        match self.choose_delivery(&exchange, &mut reply).await {
            Delivery::AsItArrives { rules_skipped } => {
                self.relay(exchange, reply, observers, rules_skipped).await
            }
            Delivery::Whole => {
                let (mut response, sent_body) = self.receive_whole(&mut exchange, reply).await?;
                self.record_reply(&mut exchange, &mut response).await;
                if let Some(sent_body) = sent_body {
                    sent_body.restore(&mut response);
                }
                Ok(self.respond(response))
            }
        }
    }

    async fn observers(&self, exchange: &InFlight) -> SharedObservers {
        let chain = self.chain().await;
        let observers = chain.stream_observers(&exchange.request, self.max_body_bytes());
        Arc::new(Mutex::new(observers))
    }
}
