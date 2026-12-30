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
/// What happens to a connection after the handshake is the same as for `CONNECT`;
/// see [`tunnel`](crate::transport::tunnel).
use std::net::{Ipv4Addr, Ipv6Addr};
use std::sync::Arc;

use axum::http::StatusCode;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::sync::watch;
use tracing::debug;

use crate::transport::TransportContext;
use crate::transport::lifecycle::complete_handshake;
use crate::transport::slots::ConnectionSlot;
use crate::transport::tls::InterceptedClient;
use crate::transport::tunnel::{ClientStream, Tunnel, TunnelTarget, Via};

/// Reply codes of RFC 1928.
const SUCCEEDED: u8 = 0x00;
const NOT_ALLOWED: u8 = 0x02;
const REFUSED: u8 = 0x05;
const TIMED_OUT: u8 = 0x06;
const COMMAND_NOT_SUPPORTED: u8 = 0x07;

#[derive(Clone)]
pub struct ProxySocks5Service {
    pub context: TransportContext,
}

impl ProxySocks5Service {
    pub async fn serve_connection(
        self,
        mut stream: impl ClientStream,
        peer: Option<std::net::SocketAddr>,
        slot: ConnectionSlot,
        shutdown: watch::Receiver<bool>,
    ) {
        let mut stopped = shutdown.clone();
        let accepted = self.accept_target(&mut stream, &slot, &mut stopped);
        let Some(target) = accepted.await else {
            return;
        };
        let opened = Tunnel::open(self.context.clone(), target, peer, shutdown.clone()).await;
        let code = match &opened {
            Ok(_) => SUCCEEDED,
            Err(refusal) => match refusal.status {
                StatusCode::FORBIDDEN => NOT_ALLOWED,
                StatusCode::GATEWAY_TIMEOUT => TIMED_OUT,
                _ => REFUSED,
            },
        };
        let limit = self.context.handshake_timeout;
        let replying = reply(&mut stream, code);
        let replied = complete_handshake(replying, limit, Some(&slot), &mut stopped).await;
        let (Ok(tunnel), Some(Ok(()))) = (opened, replied) else {
            return;
        };
        let client = InterceptedClient {
            transport: self.context,
            via: Via::Socks5,
            peer,
            slot: Some(Arc::new(slot)),
            shutdown,
        };
        tunnel.serve(stream, client).await;
    }

    async fn accept_target(
        &self,
        stream: &mut impl ClientStream,
        slot: &ConnectionSlot,
        shutdown: &mut watch::Receiver<bool>,
    ) -> Option<TunnelTarget> {
        let limit = self.context.handshake_timeout;
        match complete_handshake(handshake(stream), limit, Some(slot), shutdown).await {
            Some(Ok(target)) => Some(target),
            Some(Err(e)) => {
                tracing::debug!(error=%e, "SOCKS5 handshake failed");
                None
            }
            None => {
                tracing::debug!("SOCKS5 handshake not completed");
                None
            }
        }
    }
}

/// Perform the SOCKS5 handshake and parse the CONNECT command.
/// Returns the target host:port on success.
pub async fn handshake(stream: &mut impl ClientStream) -> Result<TunnelTarget, Socks5Error> {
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
        reply(stream, COMMAND_NOT_SUPPORTED).await?;
        return Err(Socks5Error::UnsupportedCommand(cmd));
    }

    debug!("SOCKS5 CONNECT {} {}", host, port);

    Ok(TunnelTarget {
        via: Via::Socks5,
        host,
        port,
    })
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
}

/// Server → Client: [0x05][code][0x00][0x01][0.0.0.0][0][0]
async fn reply(stream: &mut impl ClientStream, code: u8) -> Result<(), Socks5Error> {
    stream
        .write_all(&[0x05, code, 0x00, 0x01, 0, 0, 0, 0, 0, 0])
        .await
        .map_err(|_| Socks5Error::Io)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;
    use tokio::net::{TcpListener, TcpStream};
    use tokio::time::timeout;

    async fn assert_no_target(service: &ProxySocks5Service, stream: &mut TcpStream) {
        let slot = crate::transport::slots::ConnectionSlots::new(1)
            .take()
            .await
            .unwrap();
        let (_running, mut shutdown) = watch::channel(false);
        let accepted = service.accept_target(stream, &slot, &mut shutdown);
        assert!(accepted.await.is_none());
    }

    fn test_service() -> ProxySocks5Service {
        ProxySocks5Service {
            context: TransportContext::for_tests(),
        }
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
                    let service = test_service();
                    let server = tokio::spawn(async move {
                        assert_no_target(&service, &mut stream).await;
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
            let mut service = test_service();
            service.context.handshake_timeout = Some(Duration::from_millis(150));
            let started = tokio::time::Instant::now();
            let mut server = tokio::spawn(async move {
                assert_no_target(&service, &mut stream).await;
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

    async fn completed_handshake(packet: &[u8]) -> (Vec<u8>, Result<TunnelTarget, Socks5Error>) {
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
            assert_eq!(target.authority(), "[::1]:18291");
        });

        let mut client = TcpStream::connect(addr).await.unwrap();
        client.write_all(&pkt).await.unwrap();
        let mut buf = [0u8; 2];
        client.read_exact(&mut buf).await.unwrap();
        assert_eq!(buf, [0x05, 0x00]);
    }
}
