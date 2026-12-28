// This module reads bytes that others choose.
#![cfg_attr(
    not(test),
    warn(
        clippy::arithmetic_side_effects,
        clippy::indexing_slicing,
        clippy::string_slice
    )
)]

/// SOCKS5 proxy listener (RFC 1928).
///
/// Supports:
///   - No-auth method (0x00)
///   - CONNECT command only
///   - IPv4, IPv6, domain name address types
///
/// Integration with the proxy engine mirrors the existing CONNECT handler:
///   - TLS + MITM: calls `mitm_intercept()` (if `mitm_enabled`)
///   - Plain TCP: `tokio::io::copy_bidirectional`
use std::net::{Ipv4Addr, Ipv6Addr};
use std::time::Duration;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::net::TcpStream;
use tokio::time::timeout;
use tracing::debug;

use std::sync::Arc;

use tokio::sync::watch;

use crate::core::engine::ProxyEngine;
use crate::middleware::plugins::dns_override::{SharedDnsOverrides, overridden};
use crate::middleware::plugins::mock::{MockBehavior, SharedMockRules, TunnelDecision};
use crate::transport::lifecycle::wait_for_shutdown;
use crate::transport::slots::ConnectionSlot;
use crate::transport::tls::{InterceptedClient, is_tls_port, mitm_intercept};

/// A connection to a client, whatever watches over it.
pub trait ClientStream: AsyncRead + AsyncWrite + Unpin + Send + 'static {}

impl<S: AsyncRead + AsyncWrite + Unpin + Send + 'static> ClientStream for S {}

#[derive(Clone)]
pub struct ProxySocks5Service {
    pub engine: Arc<ProxyEngine>,
    pub dns: SharedDnsOverrides,
    pub mock_rules: SharedMockRules,
    pub connect_timeout: Duration,
    pub handshake_timeout: Duration,
}

impl ProxySocks5Service {
    pub async fn serve_connection(
        self,
        mut stream: impl ClientStream,
        peer: Option<std::net::SocketAddr>,
        slot: ConnectionSlot,
        mut shutdown: watch::Receiver<bool>,
    ) {
        let Some(target) = self.accept_target(&mut stream).await else {
            return;
        };
        if !self.apply_tunnel_policy(&mut stream, &target).await {
            return;
        }
        if self.should_intercept(&target) {
            let client = InterceptedClient {
                transport: None,
                peer,
                slot: Some(Arc::new(slot)),
                shutdown,
            };
            self.serve_mitm(stream, target, client).await;
            return;
        }
        self.serve_tunnel(stream, target, &mut shutdown).await;
    }

    async fn accept_target(&self, stream: &mut impl ClientStream) -> Option<Socks5Target> {
        match timeout(self.handshake_timeout, handshake(stream)).await {
            Ok(Ok(target)) => Some(target),
            Ok(Err(e)) => {
                tracing::debug!(error=%e, "SOCKS5 handshake failed");
                None
            }
            Err(_) => {
                tracing::debug!("SOCKS5 handshake timed out");
                None
            }
        }
    }

    async fn apply_tunnel_policy(
        &self,
        stream: &mut impl ClientStream,
        target: &Socks5Target,
    ) -> bool {
        if let Some((rule_id, decision)) = self.tunnel_decision_for(target).await {
            if decision.delay_ms > 0 {
                tokio::time::sleep(Duration::from_millis(decision.delay_ms)).await;
            }
            self.engine
                .record_socks5_mock_served(
                    &target.host,
                    target.port,
                    rule_id,
                    "tunnel_decision".to_string(),
                )
                .await;
            if !decision.allow {
                let _ = send_failure_reply(stream, 0x02).await;
                return false;
            }
        }
        true
    }

    fn should_intercept(&self, target: &Socks5Target) -> bool {
        self.engine.mitm_enabled && is_tls_port(target.port) && self.engine.ca.is_some()
    }

    async fn serve_mitm(
        &self,
        mut stream: impl ClientStream,
        target: Socks5Target,
        client: InterceptedClient,
    ) {
        if let Some(ca) = self.engine.ca.clone() {
            if let Err(e) = timeout(self.handshake_timeout, send_success_reply(&mut stream))
                .await
                .unwrap_or(Err(Socks5Error::Io))
            {
                tracing::debug!(error=%e, "SOCKS5 success reply failed");
                return;
            }
            mitm_intercept(
                stream,
                target.host.clone(),
                format!("{}:{}", target.host, target.port),
                self.engine.clone(),
                ca,
                self.handshake_timeout,
                client,
            )
            .await;
        }
    }

    async fn serve_tunnel(
        &self,
        stream: impl ClientStream,
        target: Socks5Target,
        shutdown: &mut watch::Receiver<bool>,
    ) {
        let session_id = self
            .engine
            .record_socks5_tunnel_opened(&target.host, target.port)
            .await;
        let mut terminal_guard = match session_id.as_deref() {
            Some(id) => self.engine.terminal_guard_for_socks5_tunnel(id).await,
            None => None,
        };

        // Only the connection uses an overridden address. Rules, sessions and
        // certificates need the name that the client asked for.
        let host = overridden(&self.dns, &target.host).await;
        let address = Socks5Target {
            host: host.unwrap_or(target.host),
            port: target.port,
        };
        let connection = tunnel_with_connect_timeout(stream, &address, self.connect_timeout);
        tokio::pin!(connection);
        tokio::select! {
            res = &mut connection => {
                let (bytes_up, bytes_down) = res.unwrap_or_else(|e| {
                        tracing::debug!(error=%e, "SOCKS5 tunnel error");
                        (0, 0)
                    });
                if let Some(session_id) = session_id {
                self.engine
                    .record_socks5_tunnel_closed(&session_id, bytes_up, bytes_down)
                    .await;
                    if let Some(guard) = terminal_guard.as_mut() {
                        guard.disarm();
                    }
                }
            }
            _ = wait_for_shutdown(shutdown) => {
                tracing::debug!("SOCKS5 connection stopped by shutdown");
            }
        }
    }

    async fn tunnel_decision_for(&self, target: &Socks5Target) -> Option<(String, TunnelDecision)> {
        let ctx = socks5_request_context(target);
        let snapshots = {
            let rules = self.mock_rules.read().await;
            rules
                .iter()
                .filter(|rule| rule.enabled)
                .cloned()
                .collect::<Vec<_>>()
        };

        for rule in snapshots {
            let Some(MockBehavior::TunnelDecision { decision }) = rule.behavior.clone() else {
                continue;
            };
            if !rule.matches(&ctx) {
                continue;
            }
            // Look the live rule up by id, not snapshot index (rules may have
            // been edited/reordered concurrently).
            let mut rules = self.mock_rules.write().await;
            if let Some(live) = rules.iter_mut().find(|r| r.id == rule.id) {
                live.call_count = live.call_count.saturating_add(1);
            }
            return Some((rule.id, decision));
        }
        None
    }
}

fn socks5_request_context(target: &Socks5Target) -> crate::middleware::RequestContext {
    crate::middleware::RequestContext {
        method: "CONNECT".to_string(),
        uri: format!("socks5://{}:{}", target.host, target.port),
        host: target.host.clone(),
        protocol_context: Some(crate::core::forward::ProtocolContext::socks5_tunnel()),
        downstream_protocol: Some(
            crate::core::forward::WireProtocol::Socks5
                .label()
                .to_string(),
        ),
        ..Default::default()
    }
}

/// SOCKS5 handshake + connect result.
#[derive(Debug)]
pub struct Socks5Target {
    pub host: String,
    pub port: u16,
}

/// Perform the SOCKS5 handshake and parse the CONNECT command.
/// Returns the target host:port on success.
pub async fn handshake(stream: &mut impl ClientStream) -> Result<Socks5Target, Socks5Error> {
    // ── Greeting ────────────────────────────────────────────────────────────
    // Client → Server: [0x05][n_methods][method1..methodN]
    let mut buf = [0u8; 2];
    stream
        .read_exact(&mut buf)
        .await
        .map_err(|_| Socks5Error::Io)?;
    let ver = buf[0];
    if ver != 5 {
        return Err(Socks5Error::BadVersion(ver));
    }
    let n_methods = buf[1] as usize;
    let mut methods = vec![0u8; n_methods];
    stream
        .read_exact(&mut methods)
        .await
        .map_err(|_| Socks5Error::Io)?;

    // We only support no-auth (0x00).
    if !methods.contains(&0x00) {
        // Server → Client: [0x05][0xFF] = no acceptable methods
        stream
            .write_all(&[0x05, 0xFF])
            .await
            .map_err(|_| Socks5Error::Io)?;
        return Err(Socks5Error::NoAcceptableMethod);
    }
    // Server → Client: [0x05][0x00] = no auth required
    stream
        .write_all(&[0x05, 0x00])
        .await
        .map_err(|_| Socks5Error::Io)?;

    // ── Request ─────────────────────────────────────────────────────────────
    // Client → Server: [0x05][cmd][0x00][addr_type][addr][port_hi][port_lo]
    let mut hdr = [0u8; 4];
    stream
        .read_exact(&mut hdr)
        .await
        .map_err(|_| Socks5Error::Io)?;
    if hdr[0] != 5 {
        return Err(Socks5Error::BadVersion(hdr[0]));
    }
    let cmd = hdr[1];
    let addr_type = hdr[3];

    let host = match addr_type {
        0x01 => {
            // IPv4
            let mut ip = [0u8; 4];
            stream
                .read_exact(&mut ip)
                .await
                .map_err(|_| Socks5Error::Io)?;
            Ipv4Addr::from(ip).to_string()
        }
        0x03 => {
            // Domain name
            let len = stream.read_u8().await.map_err(|_| Socks5Error::Io)? as usize;
            let mut name = vec![0u8; len];
            stream
                .read_exact(&mut name)
                .await
                .map_err(|_| Socks5Error::Io)?;
            String::from_utf8(name).map_err(|_| Socks5Error::InvalidAddress)?
        }
        0x04 => {
            // IPv6
            let mut ip = [0u8; 16];
            stream
                .read_exact(&mut ip)
                .await
                .map_err(|_| Socks5Error::Io)?;
            Ipv6Addr::from(ip).to_string()
        }
        _ => return Err(Socks5Error::UnsupportedAddrType(addr_type)),
    };

    let port_hi = stream.read_u8().await.map_err(|_| Socks5Error::Io)?;
    let port_lo = stream.read_u8().await.map_err(|_| Socks5Error::Io)?;
    let port = u16::from_be_bytes([port_hi, port_lo]);

    if cmd != 0x01 {
        // Consume the declared frame before closing so unread address/port
        // bytes cannot reset the connection and discard the rejection reply.
        send_failure_reply(stream, 0x07).await?;
        return Err(Socks5Error::UnsupportedCommand(cmd));
    }

    debug!("SOCKS5 CONNECT {} {}", host, port);

    Ok(Socks5Target { host, port })
}

#[derive(Debug, thiserror::Error)]
pub enum Socks5Error {
    #[error("I/O error during SOCKS5 handshake")]
    Io,
    #[error("unsupported SOCKS version: {0}")]
    BadVersion(u8),
    #[error("no acceptable authentication method")]
    NoAcceptableMethod,
    #[error("unsupported SOCKS5 command: {0:#04x}")]
    UnsupportedCommand(u8),
    #[error("unsupported address type: {0:#04x}")]
    UnsupportedAddrType(u8),
    #[error("invalid address encoding")]
    InvalidAddress,
    #[error("upstream connect failed: {0}")]
    ConnectFailed(String),
    #[error("upstream connect timed out")]
    ConnectTimeout,
}

fn connect_addr(target: &Socks5Target) -> String {
    if target.host.parse::<Ipv6Addr>().is_ok() {
        format!("[{}]:{}", target.host, target.port)
    } else {
        format!("{}:{}", target.host, target.port)
    }
}

pub async fn send_success_reply(stream: &mut impl ClientStream) -> Result<(), Socks5Error> {
    // Server → Client: success reply [0x05][0x00][0x00][0x01][0.0.0.0][0][0]
    stream
        .write_all(&[0x05, 0x00, 0x00, 0x01, 0, 0, 0, 0, 0, 0])
        .await
        .map_err(|_| Socks5Error::Io)
}

async fn send_failure_reply(stream: &mut impl ClientStream, code: u8) -> Result<(), Socks5Error> {
    stream
        .write_all(&[0x05, code, 0x00, 0x01, 0, 0, 0, 0, 0, 0])
        .await
        .map_err(|_| Socks5Error::Io)
}

/// Forward a SOCKS5 stream with an explicit timeout for the upstream TCP dial.
pub async fn tunnel_with_connect_timeout(
    mut client: impl ClientStream,
    target: &Socks5Target,
    connect_timeout: Duration,
) -> Result<(u64, u64), Socks5Error> {
    let addr = connect_addr(target);
    let mut upstream = match timeout(connect_timeout, TcpStream::connect(&addr)).await {
        Ok(Ok(upstream)) => upstream,
        Ok(Err(e)) => {
            let _ = send_failure_reply(&mut client, 0x05).await;
            return Err(Socks5Error::ConnectFailed(e.to_string()));
        }
        Err(_) => {
            let _ = send_failure_reply(&mut client, 0x06).await;
            return Err(Socks5Error::ConnectTimeout);
        }
    };
    send_success_reply(&mut client).await?;
    let (bytes_up, bytes_down) = tokio::io::copy_bidirectional(&mut client, &mut upstream)
        .await
        .map_err(|_| Socks5Error::Io)?;
    Ok((bytes_up, bytes_down))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::engine::ProxyEngineConfig;
    use crate::middleware::matcher::{Location, MatchMode};
    use crate::middleware::plugins::mock::MockRule;
    use std::collections::HashMap;
    use tokio::io::AsyncWriteExt;
    use tokio::net::TcpListener;
    use tokio::sync::RwLock;

    fn test_engine() -> Arc<ProxyEngine> {
        Arc::new(ProxyEngine::new(ProxyEngineConfig {
            middleware_chain: Arc::new(RwLock::new(
                crate::middleware::chain::MiddlewareChain::new(),
            )),
            mitm_enabled: false,
            bind_host: "127.0.0.1".to_string(),
            ..Default::default()
        }))
    }

    fn test_service_with_mock_rules(rules: Vec<MockRule>) -> ProxySocks5Service {
        ProxySocks5Service {
            engine: test_engine(),
            dns: Default::default(),
            mock_rules: Arc::new(RwLock::new(rules)),
            connect_timeout: Duration::from_millis(50),
            handshake_timeout: Duration::from_millis(50),
        }
    }

    fn tunnel_rule(id: &str, host: &str, allow: bool, delay_ms: u64) -> MockRule {
        MockRule {
            id: id.to_string(),
            name: id.to_string(),
            enabled: true,
            location: Location {
                host: Some(host.to_string()),
                mode: MatchMode::Glob,
                wire_protocol: Some("socks5".to_string()),
                body_mode: Some("tunnel".to_string()),
                ..Default::default()
            },
            behavior: Some(MockBehavior::TunnelDecision {
                decision: TunnelDecision { allow, delay_ms },
            }),
            responses: Vec::new(),
            call_count: 0,
        }
    }

    #[tokio::test]
    async fn dns_override_moves_the_tunnel_but_the_session_keeps_the_name() {
        let origin = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = origin.local_addr().unwrap().port();
        let service = test_service_with_mock_rules(Vec::new());
        let entry = serde_json::json!({"ip": "127.0.0.1"});
        let entry = serde_json::from_value(entry).unwrap();
        let name = "shop.test".to_string();
        service.dns.write().await.insert(name.clone(), entry);
        let sessions = Arc::new(crate::session::SessionManager::new(10));
        let engine = service.engine.clone();
        engine
            .set_short_circuit_session_manager(sessions.clone())
            .await;

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let mut client = TcpStream::connect(listener.local_addr().unwrap())
            .await
            .unwrap();
        let (stream, _) = listener.accept().await.unwrap();
        let target = Socks5Target { host: name, port };
        let (_stop, mut shutdown) = watch::channel(false);
        let tunnel =
            tokio::spawn(async move { service.serve_tunnel(stream, target, &mut shutdown).await });

        let (mut upstream, _) = timeout(Duration::from_secs(5), origin.accept())
            .await
            .expect("the tunnel connects to the override")
            .unwrap();
        upstream.write_all(b"hi").await.unwrap();
        drop(upstream);
        let mut reply = [0; 12];
        client.read_exact(&mut reply).await.unwrap();
        assert_eq!(&reply[10..], b"hi");
        drop(client);
        tunnel.await.unwrap();
        sessions.flush().await;
        assert_eq!(sessions.get_all_sessions()[0].request.host, "shop.test");
    }

    #[tokio::test]
    async fn tunnel_decision_matches_socks5_target_and_increments_count() {
        let service =
            test_service_with_mock_rules(vec![tunnel_rule("deny-api", "api.test", false, 25)]);

        let (rule_id, decision) = service
            .tunnel_decision_for(&Socks5Target {
                host: "api.test".to_string(),
                port: 443,
            })
            .await
            .expect("matching tunnel rule");

        assert_eq!(rule_id, "deny-api");
        assert!(!decision.allow);
        assert_eq!(decision.delay_ms, 25);
        assert_eq!(service.mock_rules.read().await[0].call_count, 1);
    }

    #[tokio::test]
    async fn tunnel_decision_ignores_legacy_http_mock_rules() {
        let mut rule = tunnel_rule("http-only", "api.test", false, 0);
        rule.behavior = None;
        rule.responses = vec![crate::middleware::plugins::mock::MockResponse {
            status: 200,
            headers: HashMap::new(),
            body: "nope".to_string(),
            delay_ms: 0,
        }];
        let service = test_service_with_mock_rules(vec![rule]);

        assert!(
            service
                .tunnel_decision_for(&Socks5Target {
                    host: "api.test".to_string(),
                    port: 443,
                })
                .await
                .is_none()
        );
    }

    /// Build a raw SOCKS5 no-auth greeting + IPv4 CONNECT request.
    fn build_connect_packet(ip: [u8; 4], port: u16) -> Vec<u8> {
        let mut pkt = vec![
            // Greeting: ver=5, 1 method, no-auth
            0x05, 0x01, 0x00, // Request: ver=5, CONNECT, RSV, IPv4
            0x05, 0x01, 0x00, 0x01,
        ];
        pkt.extend_from_slice(&ip);
        pkt.extend_from_slice(&port.to_be_bytes());
        pkt
    }

    /// Build a SOCKS5 packet with a domain address.
    fn build_domain_connect_packet(domain: &str, port: u16) -> Vec<u8> {
        let d = domain.as_bytes();
        let mut pkt = vec![
            0x05,
            0x01,
            0x00, // greeting
            0x05,
            0x01,
            0x00,
            0x03, // CONNECT, domain
            d.len() as u8,
        ];
        pkt.extend_from_slice(d);
        pkt.extend_from_slice(&port.to_be_bytes());
        pkt
    }

    fn build_ipv6_connect_packet(ip: [u8; 16], port: u16) -> Vec<u8> {
        let mut pkt = vec![
            0x05, 0x01, 0x00, // greeting
            0x05, 0x01, 0x00, 0x04, // CONNECT, IPv6
        ];
        pkt.extend_from_slice(&ip);
        pkt.extend_from_slice(&port.to_be_bytes());
        pkt
    }

    #[tokio::test]
    async fn no_auth_handshake_succeeds_ipv4() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();

        let pkt = build_connect_packet([93, 184, 216, 34], 80);

        tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.unwrap();
            let target = handshake(&mut stream).await.unwrap();
            assert_eq!(target.host, "93.184.216.34");
            assert_eq!(target.port, 80);
        });

        let mut client = TcpStream::connect(addr).await.unwrap();
        client.write_all(&pkt).await.unwrap();
        // Read greeting reply. CONNECT success is sent only after upstream connect.
        let mut buf = [0u8; 2];
        client.read_exact(&mut buf).await.unwrap();
        assert_eq!(buf, [0x05, 0x00]);
    }

    #[tokio::test]
    async fn domain_address_parsed() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();

        let pkt = build_domain_connect_packet("example.com", 443);

        tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.unwrap();
            let target = handshake(&mut stream).await.unwrap();
            assert_eq!(target.host, "example.com");
            assert_eq!(target.port, 443);
        });

        let mut client = TcpStream::connect(addr).await.unwrap();
        client.write_all(&pkt).await.unwrap();
        let mut buf = [0u8; 2];
        client.read_exact(&mut buf).await.unwrap();
        assert_eq!(buf, [0x05, 0x00]);
    }

    #[tokio::test]
    async fn bad_version_rejected() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();

        tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.unwrap();
            let result = handshake(&mut stream).await;
            assert!(matches!(result, Err(Socks5Error::BadVersion(4))));
        });

        let mut client = TcpStream::connect(addr).await.unwrap();
        // Send SOCKS4 version
        client.write_all(&[0x04, 0x01, 0x00]).await.unwrap();
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }

    #[tokio::test]
    async fn no_acceptable_method_rejected() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();

        tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.unwrap();
            let result = handshake(&mut stream).await;
            assert!(matches!(result, Err(Socks5Error::NoAcceptableMethod)));
        });

        let mut client = TcpStream::connect(addr).await.unwrap();
        // Offer only username/password auth (0x02), no no-auth
        client.write_all(&[0x05, 0x01, 0x02]).await.unwrap();
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }

    #[tokio::test]
    async fn unsupported_request_waits_for_complete_frame() {
        for mut packet in [
            build_connect_packet([127, 0, 0, 1], 80),
            build_ipv6_connect_packet(Ipv6Addr::LOCALHOST.octets(), 80),
            build_domain_connect_packet("example.test", 80),
            build_domain_connect_packet(&"a".repeat(255), 80),
        ] {
            for command in [2, 3] {
                packet[4] = command;
                for split in [7, packet.len() - 1, packet.len()] {
                    timeout(Duration::from_secs(3), async {
                        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
                        let mut client = TcpStream::connect(listener.local_addr().unwrap()).await.unwrap();
                        let (mut stream, _) = listener.accept().await.unwrap();
                        let server = tokio::spawn(async move { handshake(&mut stream).await });
                        client.write_all(&packet[..split]).await.unwrap();
                        let mut greeting = [0; 2];
                        client.read_exact(&mut greeting).await.unwrap();
                        assert_eq!(greeting, [5, 0]);
                        let early_reply = if split < packet.len() {
                            let mut byte = [0];
                            let result = timeout(Duration::from_millis(25), client.read(&mut byte)).await;
                            // Save the observation, then finish and join the server before asserting.
                            let _ = client.write_all(&packet[split..]).await;
                            result.is_ok()
                        } else {
                            false
                        };
                        let mut reply = [0; 10];
                        let received = client.read_exact(&mut reply).await;
                        let result = server.await.unwrap();
                        assert!(!early_reply, "replied before address/port completed: command={command}, split={split}");
                        received.unwrap();
                        assert_eq!(reply, [5, 7, 0, 1, 0, 0, 0, 0, 0, 0]);
                        assert!(matches!(result, Err(Socks5Error::UnsupportedCommand(c)) if c == command));
                    }).await.expect("bounded unsupported-command exchange");
                }
            }
        }
    }

    #[tokio::test]
    async fn unsupported_truncated_frames_obey_handshake_deadline() {
        for packet in [
            build_connect_packet([127, 0, 0, 1], 80),
            build_ipv6_connect_packet(Ipv6Addr::LOCALHOST.octets(), 80),
            build_domain_connect_packet("example.test", 80),
        ] {
            for split in [4, 7, 8, packet.len() - 1] {
                timeout(Duration::from_secs(3), async {
                    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
                    let mut client = TcpStream::connect(listener.local_addr().unwrap())
                        .await
                        .unwrap();
                    let (mut stream, _) = listener.accept().await.unwrap();
                    let service = test_service_with_mock_rules(vec![]);
                    let server = tokio::spawn(async move {
                        assert!(service.accept_target(&mut stream).await.is_none());
                    });
                    let mut partial = packet[..split].to_vec();
                    if partial.len() > 4 {
                        partial[4] = 3;
                    }
                    client.write_all(&partial).await.unwrap();
                    let mut greeting = [0; 2];
                    client.read_exact(&mut greeting).await.unwrap();
                    assert_eq!(greeting, [5, 0]);
                    let mut reply = Vec::new();
                    client.read_to_end(&mut reply).await.unwrap();
                    server.await.unwrap();
                    assert!(reply.is_empty(), "incomplete request must not get a reply");
                })
                .await
                .expect("partial request must close within handshake deadline");
            }
        }
    }

    #[tokio::test]
    async fn fragmented_request_does_not_restart_handshake_deadline() {
        timeout(Duration::from_secs(3), async {
            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let mut client = TcpStream::connect(listener.local_addr().unwrap())
                .await
                .unwrap();
            let (mut stream, _) = listener.accept().await.unwrap();
            let mut service = test_service_with_mock_rules(vec![]);
            service.handshake_timeout = Duration::from_millis(150);
            let started = tokio::time::Instant::now();
            let mut server = tokio::spawn(async move {
                assert!(service.accept_target(&mut stream).await.is_none());
            });
            // An incomplete maximum-length domain keeps every fragment valid.
            client.write_all(&[5, 1, 0, 5, 3, 0, 3, 255]).await.unwrap();
            let mut greeting = [0; 2];
            client.read_exact(&mut greeting).await.unwrap();
            assert_eq!(greeting, [5, 0]);
            let (_reader, mut writer) = client.into_split();
            let sender = tokio::spawn(async move {
                loop {
                    tokio::time::sleep(Duration::from_millis(20)).await;
                    if writer.write_all(b"a").await.is_err() {
                        break;
                    }
                }
            });
            let finished = timeout(Duration::from_millis(500), &mut server).await;
            sender.abort();
            let _ = sender.await;
            if finished.is_err() {
                server.abort();
                let _ = server.await;
            }
            finished
                .expect("fragments must not extend total deadline")
                .unwrap();
            assert!(started.elapsed() >= Duration::from_millis(150));
        })
        .await
        .expect("bounded slow handshake");
    }

    async fn completed_handshake(packet: &[u8]) -> (Vec<u8>, Result<Socks5Target, Socks5Error>) {
        timeout(Duration::from_secs(3), async {
            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let mut client = TcpStream::connect(listener.local_addr().unwrap())
                .await
                .unwrap();
            let (mut stream, _) = listener.accept().await.unwrap();
            let server = tokio::spawn(async move { handshake(&mut stream).await });
            client.write_all(packet).await.unwrap();
            client.shutdown().await.unwrap();
            let mut reply = Vec::new();
            let received = client.read_to_end(&mut reply).await;
            let result = server.await.unwrap();
            received.unwrap();
            (reply, result)
        })
        .await
        .expect("bounded complete or malformed handshake")
    }

    #[tokio::test]
    async fn connect_and_authentication_results_are_preserved() {
        for (packet, host) in [
            (build_connect_packet([127, 0, 0, 1], 80), "127.0.0.1"),
            (
                build_ipv6_connect_packet(Ipv6Addr::LOCALHOST.octets(), 80),
                "::1",
            ),
            (
                build_domain_connect_packet("example.test", 80),
                "example.test",
            ),
        ] {
            let (reply, result) = completed_handshake(&packet).await;
            assert_eq!(reply, [5, 0]);
            let target = result.unwrap();
            assert_eq!(target.host, host);
            assert_eq!(target.port, 80);
        }
        let (reply, result) = completed_handshake(&[5, 1, 2]).await;
        assert_eq!(reply, [5, 255]);
        assert!(matches!(result, Err(Socks5Error::NoAcceptableMethod)));
    }

    #[tokio::test]
    async fn malformed_unsupported_frames_fail_without_command_reply() {
        for (packet, expected) in [
            (vec![5, 1, 0, 4, 3, 0, 1], "version"),
            (vec![5, 1, 0, 5, 3, 0, 9], "address type"),
            (vec![5, 1, 0, 5, 3, 0, 3, 1, 255], "encoding"),
            (vec![5, 1, 0, 5, 3, 0, 1, 127], "eof"),
        ] {
            let (reply, result) = completed_handshake(&packet).await;
            assert_eq!(reply, [5, 0]);
            assert!(
                match expected {
                    "version" => matches!(result, Err(Socks5Error::BadVersion(4))),
                    "address type" => matches!(result, Err(Socks5Error::UnsupportedAddrType(9))),
                    "encoding" => matches!(result, Err(Socks5Error::InvalidAddress)),
                    "eof" => matches!(result, Err(Socks5Error::Io)),
                    _ => unreachable!(),
                },
                "unexpected {expected} result: {result:?}"
            );
        }
    }

    #[tokio::test]
    async fn unsupported_command_rejected() {
        let mut packet = build_connect_packet([127, 0, 0, 1], 80);
        packet[4] = 2;
        let (reply, result) = completed_handshake(&packet).await;
        assert_eq!(reply, [5, 0, 5, 7, 0, 1, 0, 0, 0, 0, 0, 0]);
        assert!(matches!(result, Err(Socks5Error::UnsupportedCommand(2))));
    }

    #[tokio::test]
    async fn ipv6_address_parsed() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();

        tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.unwrap();
            let target = handshake(&mut stream).await.unwrap();
            assert_eq!(target.host, "::1");
            assert_eq!(target.port, 8080);
        });

        let mut client = TcpStream::connect(addr).await.unwrap();
        let mut pkt = vec![0x05, 0x01, 0x00, 0x05, 0x01, 0x00, 0x04];
        // ::1 in 16 bytes
        let ipv6: [u8; 16] = [0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1];
        pkt.extend_from_slice(&ipv6);
        pkt.extend_from_slice(&8080u16.to_be_bytes());
        client.write_all(&pkt).await.unwrap();
        let mut buf = [0u8; 2];
        client.read_exact(&mut buf).await.unwrap();
        assert_eq!(buf, [0x05, 0x00]);
    }

    #[tokio::test]
    async fn ipv6_address_parsed_and_formatted_for_connect() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();

        let pkt = build_ipv6_connect_packet(Ipv6Addr::LOCALHOST.octets(), 18291);

        tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.unwrap();
            let target = handshake(&mut stream).await.unwrap();
            assert_eq!(target.host, "::1");
            assert_eq!(target.port, 18291);
            assert_eq!(connect_addr(&target), "[::1]:18291");
        });

        let mut client = TcpStream::connect(addr).await.unwrap();
        client.write_all(&pkt).await.unwrap();
        let mut buf = [0u8; 2];
        client.read_exact(&mut buf).await.unwrap();
        assert_eq!(buf, [0x05, 0x00]);
    }

    #[tokio::test]
    async fn tunnel_sends_failure_reply_when_upstream_connect_fails() {
        let unused_upstream = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let unused_port = unused_upstream.local_addr().unwrap().port();
        drop(unused_upstream);

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();

        let server = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let target = Socks5Target {
                host: "127.0.0.1".to_string(),
                port: unused_port,
            };
            let result =
                tunnel_with_connect_timeout(stream, &target, Duration::from_secs(30)).await;
            assert!(matches!(result, Err(Socks5Error::ConnectFailed(_))));
        });

        let mut client = TcpStream::connect(addr).await.unwrap();
        let mut reply = [0u8; 10];
        client.read_exact(&mut reply).await.unwrap();
        assert_eq!(reply[0], 0x05);
        assert_eq!(reply[1], 0x05);
        timeout(Duration::from_secs(3), server)
            .await
            .unwrap()
            .unwrap();
    }
}
