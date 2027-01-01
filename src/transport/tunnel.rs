//! Connections that a client asks for by host and port, with `CONNECT` or SOCKS5.
//!
//! oproxy reads what they carry if it can: TLS, with a certificate of its own, and
//! plain HTTP/1. Those requests go through the same rules as any other. Everything
//! else passes through unread, and only the rules for tunnels apply to it.

// This module reads bytes that others choose.
#![cfg_attr(
    not(test),
    warn(
        clippy::arithmetic_side_effects,
        clippy::indexing_slicing,
        clippy::string_slice
    )
)]

use std::net::{Ipv6Addr, SocketAddr};
use std::time::Duration;

use axum::http::StatusCode;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite};
use tokio::net::TcpStream;
use tokio::sync::watch;
use tokio::time::{sleep, timeout};

use crate::core::engine::TunnelSession;
use crate::core::forward::{ProtocolContext, WireProtocol};
use crate::middleware::RequestContext;
use crate::middleware::matcher::MatchTarget;
use crate::middleware::plugins::access_control::is_blocked;
use crate::middleware::plugins::breakpoints::{
    BreakpointContext, BreakpointResolution, BreakpointTier,
};
use crate::middleware::plugins::dns_override::overridden;
use crate::middleware::plugins::mock::{MockBehavior, TunnelDecision, serve_first};
use crate::transport::TransportContext;
use crate::transport::lifecycle::{wait_for_shutdown, within};
use crate::transport::prefixed_io::PrefixedIo;
use crate::transport::tls::{InterceptedClient, mitm_intercept, serve_intercepted_http};

/// The first byte of a TLS connection: a record that carries a handshake.
const TLS_HANDSHAKE_RECORD: u8 = 0x16;

/// How long a client may stay silent before oproxy asks the server whether it is
/// the one to speak first, as mail and database servers are.
const CLIENT_SPEAKS_FIRST: Duration = Duration::from_millis(300);

/// How much longer it has if the server cannot be reached. A mock may answer in its
/// place, once the request is here.
const CLIENT_IS_SLOW: Duration = Duration::from_secs(3);

/// A connection to a client, whatever watches over it.
pub trait ClientStream: AsyncRead + AsyncWrite + Unpin + Send + 'static {}

impl<S: AsyncRead + AsyncWrite + Unpin + Send + 'static> ClientStream for S {}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Via {
    Connect,
    Socks5,
}

/// Where a client wants to go.
#[derive(Debug, Clone)]
pub struct TunnelTarget {
    pub via: Via,
    /// A name or an address, without brackets.
    pub host: String,
    pub port: u16,
}

impl TunnelTarget {
    pub fn authority(&self) -> String {
        authority(&self.host, self.port)
    }

    /// The host as requests to the same server name it, which leave out the usual port.
    fn shown_host(&self) -> String {
        let authority = self.authority();
        match authority.strip_suffix(":443") {
            Some(host) => host.to_string(),
            None => authority,
        }
    }

    fn request(&self, peer: Option<SocketAddr>) -> RequestContext {
        let (scheme, wire) = match self.via {
            Via::Connect => ("https", WireProtocol::Http1),
            Via::Socks5 => ("socks5", WireProtocol::Socks5),
        };
        RequestContext {
            method: "CONNECT".to_string(),
            uri: format!("{scheme}://{}", self.authority()),
            host: self.shown_host(),
            remote_addr: peer.map(|peer| peer.to_string()),
            protocol_context: Some(ProtocolContext::tunnel(wire, scheme)),
            downstream_protocol: Some(wire.label().to_string()),
            ..Default::default()
        }
    }
}

fn authority(host: &str, port: u16) -> String {
    if host.parse::<Ipv6Addr>().is_ok() {
        format!("[{host}]:{port}")
    } else {
        format!("{host}:{port}")
    }
}

/// Why a client does not get its tunnel.
#[derive(Debug)]
pub struct Refusal {
    pub status: StatusCode,
    pub message: String,
}

impl Refusal {
    fn new(status: StatusCode, message: impl Into<String>) -> Self {
        Self {
            status,
            message: message.into(),
        }
    }
}

/// A tunnel that the client may use.
pub struct Tunnel {
    context: TransportContext,
    target: TunnelTarget,
    request: RequestContext,
    client: Option<SocketAddr>,
    /// Tunnels whose requests are read have one only if a tunnel rule applied.
    session: Option<TunnelSession>,
    /// The connection to the server, once there is one.
    upstream: Option<TcpStream>,
}

impl Tunnel {
    /// Applies the rules for tunnels, and connects to the server if oproxy does not
    /// read tunnels. If it does, a mock may answer for a server that does not exist,
    /// so the client gets its tunnel first.
    pub async fn open(
        context: TransportContext,
        target: TunnelTarget,
        peer: Option<SocketAddr>,
        mut shutdown: watch::Receiver<bool>,
    ) -> Result<Self, Refusal> {
        let mut tunnel = Self {
            request: target.request(peer),
            client: peer,
            context,
            target,
            session: None,
            upstream: None,
        };
        let admitted = tokio::select! {
            admitted = tunnel.admit() => admitted,
            _ = wait_for_shutdown(&mut shutdown) => {
                let message = "oproxy is shutting down";
                Err(Refusal::new(StatusCode::SERVICE_UNAVAILABLE, message))
            }
        };
        match admitted {
            Ok(()) => Ok(tunnel),
            Err(refusal) => {
                tunnel.record_failure(&refusal).await;
                Err(refusal)
            }
        }
    }

    async fn admit(&mut self) -> Result<(), Refusal> {
        self.apply_mock().await?;
        self.apply_breakpoint().await?;
        if self.context.engine.interceptor().is_none() {
            self.apply_access_rules().await?;
            self.upstream = Some(self.connect().await?);
        }
        Ok(())
    }

    async fn apply_mock(&mut self) -> Result<(), Refusal> {
        let served = serve_first(
            &self.context.mock_rules,
            &self.request,
            |behavior| match behavior {
                MockBehavior::TunnelDecision { decision } => Some(decision.clone()),
                _ => None,
            },
        );
        let Some((rule_id, TunnelDecision { allow, delay_ms })) = served.await else {
            return Ok(());
        };
        if let Some(session) = self.session().await {
            session.mock_served(rule_id);
        }
        sleep(Duration::from_millis(delay_ms)).await;
        if allow {
            Ok(())
        } else {
            let message = "Refused by a tunnel mock rule";
            Err(Refusal::new(StatusCode::FORBIDDEN, message))
        }
    }

    async fn apply_breakpoint(&mut self) -> Result<(), Refusal> {
        let breakpoints = self.context.breakpoint_manager.clone();
        let paused = BreakpointContext::Request(Box::new(self.request.clone()));
        let tier = BreakpointTier::Tunnel;
        if !breakpoints.pauses(tier, &paused).await {
            return Ok(());
        }
        let session_id = match self.session().await {
            Some(session) => session.id().to_string(),
            None => String::new(),
        };
        let sessions = &self.context.session_manager;
        match breakpoints.pause(sessions, &session_id, tier, paused).await {
            BreakpointResolution::Drop => {
                let message = "Dropped at a tunnel breakpoint";
                Err(Refusal::new(StatusCode::FORBIDDEN, message))
            }
            BreakpointResolution::Continue | BreakpointResolution::Modify(_) => Ok(()),
        }
    }

    async fn apply_access_rules(&self) -> Result<(), Refusal> {
        let rules = self.context.access_rules.read().await;
        // Whether unread traffic is HTTP or HTTPS is unknown, so a rule for either
        // counts.
        let blocked = ["http", "https"].into_iter().any(|scheme| {
            let target = MatchTarget {
                protocol: Some(scheme.to_string()),
                ..MatchTarget::from_request(&self.request)
            };
            is_blocked(&rules, &target)
        });
        if blocked {
            let message = "Blocked by access control rule";
            return Err(Refusal::new(StatusCode::FORBIDDEN, message));
        }
        Ok(())
    }

    /// Passes the client's connection on until it ends.
    pub async fn serve(mut self, mut io: impl ClientStream, client: InterceptedClient) {
        let mut shutdown = client.shutdown.clone();
        let Some(ca) = self.context.engine.interceptor().cloned() else {
            return self.pass_on(io, &mut shutdown).await;
        };

        let access = self.apply_access_rules().await;
        let sent = tokio::select! {
            sent = self.first_bytes(&mut io, access.is_ok()) => sent,
            _ = wait_for_shutdown(&mut shutdown) => return,
        };
        let sent = match sent {
            Ok(sent) => sent,
            Err(refusal) => return self.record_failure(&refusal).await,
        };
        let traffic = Traffic::of(&sent).unwrap_or(Traffic::Other);
        if traffic != Traffic::Other {
            // The requests in the tunnel get connections of their own.
            self.upstream = None;
        }
        let io = PrefixedIo::new(sent, io);
        let authority = self.target.authority();
        match traffic {
            Traffic::Tls => {
                let host = self.target.host.clone();
                match mitm_intercept(io, host, authority, ca, client).await {
                    Ok(()) => self.record_interception(),
                    Err(message) => self.record_client_failure(&message).await,
                }
            }
            // A client that reaches the web UI through a tunnel must not get proxied
            // requests to oproxy itself.
            Traffic::Http if !self.leads_back().await => {
                serve_intercepted_http(io, format!("http://{authority}"), false, client).await;
                self.record_interception();
            }
            Traffic::Http | Traffic::Other => {
                if self.target.via == Via::Connect {
                    self.request.uri = format!("http://{authority}");
                }
                match access {
                    Ok(()) => self.pass_on(io, &mut shutdown).await,
                    Err(refusal) => self.record_failure(&refusal).await,
                }
            }
        }
    }

    /// Reads the first bytes of the client. There are none if the server speaks
    /// first, which a silent client may be waiting for.
    async fn first_bytes(
        &mut self,
        io: &mut impl ClientStream,
        may_connect: bool,
    ) -> Result<Vec<u8>, Refusal> {
        let mut sent = Vec::with_capacity(8192);
        let server_speaks = async {
            sleep(CLIENT_SPEAKS_FIRST).await;
            if !may_connect {
                return std::future::pending().await;
            }
            match self.connect().await {
                Ok(upstream) => {
                    // It may also hang up, which the client is then to hear.
                    let _ = self.upstream.insert(upstream).peek(&mut [0]).await;
                    Ok(())
                }
                Err(refusal) => {
                    sleep(CLIENT_IS_SLOW).await;
                    Err(refusal)
                }
            }
        };
        tokio::select! {
            _ = io.read_buf(&mut sent) => {}
            spoken = server_speaks => spoken?,
        }
        while Traffic::of(&sent).is_none() {
            let more = timeout(CLIENT_SPEAKS_FIRST, io.read_buf(&mut sent)).await;
            if !matches!(more, Ok(Ok(1..))) {
                break;
            }
        }
        Ok(sent)
    }

    async fn leads_back(&self) -> bool {
        let url = format!("http://{}", self.target.authority());
        self.context.engine.leads_back(&url, None).await
    }

    /// Whether oproxy would take a client from another machine for a local one, which
    /// may use the admin API without a token.
    fn hides_a_remote_client(&self, upstream: &TcpStream) -> bool {
        let is_loopback = |address: SocketAddr| address.ip().to_canonical().is_loopback();
        !self.client.is_some_and(is_loopback)
            && upstream.local_addr().is_ok_and(is_loopback)
            && upstream
                .peer_addr()
                .is_ok_and(|address| self.context.engine.own_address.is_at(address))
    }

    /// Copies bytes both ways. An unread tunnel cannot tell when it is idle, so a
    /// shutdown stops it at once.
    async fn pass_on(mut self, mut io: impl ClientStream, shutdown: &mut watch::Receiver<bool>) {
        self.session().await;
        let mut upstream = match self.upstream.take() {
            Some(upstream) => upstream,
            None => {
                let connected = tokio::select! {
                    connected = self.connect() => connected,
                    _ = wait_for_shutdown(shutdown) => return,
                };
                match connected {
                    Ok(upstream) => upstream,
                    Err(refusal) => return self.record_failure(&refusal).await,
                }
            }
        };
        tokio::select! {
            copied = tokio::io::copy_bidirectional(&mut io, &mut upstream) => {
                let (up, down) = copied.unwrap_or_else(|error| {
                    tracing::debug!(%error, host = %self.target.host, "Tunnel broke off");
                    (0, 0)
                });
                if let Some(session) = self.session.take() {
                    session.closed(up, down);
                }
            }
            _ = wait_for_shutdown(shutdown) => {
                tracing::debug!(host = %self.target.host, "Tunnel stopped by shutdown");
            }
        }
    }

    async fn connect(&self) -> Result<TcpStream, Refusal> {
        // Only the connection uses an overridden address. Rules, sessions and
        // certificates need the name that the client asked for.
        let host = overridden(&self.context.dns_overrides, &self.target.host).await;
        let host = host.as_deref().unwrap_or(&self.target.host);
        let connecting = TcpStream::connect((host, self.target.port));
        match within(self.context.connect_timeout, connecting).await {
            Some(Ok(upstream)) if self.hides_a_remote_client(&upstream) => {
                let message = "Other machines cannot reach oproxy itself through a tunnel";
                Err(Refusal::new(StatusCode::FORBIDDEN, message))
            }
            Some(Ok(upstream)) => Ok(upstream),
            Some(Err(error)) => {
                let message = format!("The server could not be reached: {error}");
                Err(Refusal::new(StatusCode::BAD_GATEWAY, message))
            }
            None => {
                let message = "The server did not accept the connection in time";
                Err(Refusal::new(StatusCode::GATEWAY_TIMEOUT, message))
            }
        }
    }

    /// The session of this tunnel, unless its host is not to be recorded.
    async fn session(&mut self) -> Option<&TunnelSession> {
        if self.session.is_none() && self.context.records(&self.target.host).await {
            let sessions = self.context.session_manager.clone();
            self.session = Some(TunnelSession::open(sessions, self.request.clone()));
        }
        self.session.as_ref()
    }

    async fn record_failure(&mut self, refusal: &Refusal) {
        self.session().await;
        if let Some(session) = self.session.take() {
            session.failed(refusal.status, &refusal.message);
        }
    }

    async fn record_client_failure(mut self, message: &str) {
        // Logs commonly use this status for clients that hang up.
        let status = StatusCode::from_u16(499).expect("a valid status");
        self.record_failure(&Refusal::new(status, message)).await;
    }

    /// The requests in the tunnel have sessions of their own.
    fn record_interception(self) {
        if let Some(session) = self.session {
            session.closed(0, 0);
        }
    }
}

/// What a client sends through a tunnel.
#[derive(Debug, PartialEq, Eq)]
enum Traffic {
    Tls,
    Http,
    Other,
}

impl Traffic {
    /// Tells from the first bytes, or `None` if there are too few of them.
    fn of(sent: &[u8]) -> Option<Self> {
        match sent.first() {
            Some(&TLS_HANDSHAKE_RECORD) => Some(Self::Tls),
            Some(_) => starts_http1(sent).map(|http| if http { Self::Http } else { Self::Other }),
            None => Some(Self::Other),
        }
    }
}

/// Whether a request line of HTTP/1 comes first, for a path on the server. The line
/// may be longer than what has arrived.
///
/// `OPTIONS *` is for the server as a whole. The HTTP client cannot send it, so it is
/// better passed on unread.
fn starts_http1(sent: &[u8]) -> Option<bool> {
    const LONGEST_METHOD: usize = 32;
    let line = sent.split(|&byte| byte == b'\n').next().unwrap_or(sent);
    let complete = line.len() < sent.len();
    let mut parts = line.split(|&byte| byte == b' ');
    let is_method = |method: &[u8]| {
        !method.is_empty()
            && method.len() <= LONGEST_METHOD
            && method
                .iter()
                .all(|byte| byte.is_ascii_uppercase() || *byte == b'-')
    };
    if !parts.next().is_some_and(is_method) {
        return Some(false);
    }
    let path = parts.next().unwrap_or_default();
    if path.is_empty() && !complete && parts.next().is_none() {
        return None;
    }
    let is_version = |version: &[u8]| version.starts_with(b"HTTP/1.");
    Some(path.starts_with(b"/") && (!complete || parts.next().is_some_and(is_version)))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::engine::{ProxyEngine, ProxyEngineConfig};

    #[test]
    fn traffic_is_told_by_its_first_bytes() {
        for (sent, traffic) in [
            (&b"\x16\x03\x01"[..], Some(Traffic::Tls)),
            (b"GET /a HTTP/1.1\r\n", Some(Traffic::Http)),
            (b"GET /a-long-path-that-goes-o", Some(Traffic::Http)),
            (b"G", None),
            (b"GET", None),
            (b"GET ", None),
            (b"GET  ", Some(Traffic::Other)),
            (b"GET\r\n", Some(Traffic::Other)),
            (b"", Some(Traffic::Other)),
            (b"\0GET /", Some(Traffic::Other)),
            (b"QUIT\r\n", Some(Traffic::Other)),
            (b"EHLO me\r\n", Some(Traffic::Other)),
            (b"GET /a\r\n", Some(Traffic::Other)),
            (b"OPTIONS * HTTP/1.1\r\n", Some(Traffic::Other)),
            (&[b'A'; 40], Some(Traffic::Other)),
        ] {
            let shown = String::from_utf8_lossy(sent);
            assert_eq!(Traffic::of(sent), traffic, "{shown}");
        }
    }

    #[tokio::test]
    async fn a_shutdown_does_not_wait_for_a_tunnel_to_open() {
        let context = TransportContext::for_tests();
        let slow: crate::middleware::plugins::mock::MockRule = serde_json::from_value(serde_json::json!({
            "name": "slow", "enabled": true, "location": {},
            "behavior": {"type": "tunnel_decision", "decision": {"allow": true, "delay_ms": 60_000}},
        }))
        .unwrap();
        context.mock_rules.write().await.push(slow);
        let target = TunnelTarget {
            via: Via::Socks5,
            host: "a.test".into(),
            port: 1,
        };
        let (stop, shutdown) = watch::channel(false);
        let opening = tokio::spawn(Tunnel::open(context, target, None, shutdown));
        sleep(Duration::from_millis(50)).await;
        assert!(!opening.is_finished());
        stop.send(true).unwrap();
        let opened = timeout(Duration::from_secs(5), opening)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            opened.err().unwrap().status,
            StatusCode::SERVICE_UNAVAILABLE
        );
    }

    /// The admin API trusts local clients, and a tunnel from oproxy looks like one.
    #[tokio::test]
    async fn only_local_clients_reach_oproxy_through_a_tunnel() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let own = listener.local_addr().unwrap();
        let other = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let other = other.local_addr().unwrap();
        let mut context = TransportContext::for_tests();
        context.engine = std::sync::Arc::new(ProxyEngine::new(ProxyEngineConfig {
            bind_ports: vec![own.port()],
            ..Default::default()
        }));
        let (_stop, shutdown) = watch::channel(false);
        let remote = "192.0.2.1:5000".parse().ok();
        for (client, port, allowed) in [
            ("127.0.0.1:5000".parse().ok(), own.port(), true),
            ("[::ffff:127.0.0.1]:5000".parse().ok(), own.port(), true),
            (remote, own.port(), false),
            (None, own.port(), false),
            (remote, other.port(), true),
        ] {
            let target = TunnelTarget {
                via: Via::Connect,
                host: "localhost".into(),
                port,
            };
            let opened = Tunnel::open(context.clone(), target, client, shutdown.clone()).await;
            let refused = opened.err().map(|refusal| refusal.status);
            let expected = (!allowed).then_some(StatusCode::FORBIDDEN);
            assert_eq!(refused, expected, "{client:?} to port {port}");
        }
    }
}
