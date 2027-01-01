use std::net::SocketAddr;
use std::sync::Arc;

use tokio::sync::watch;

use crate::core::forward::MAX_HTTP2_HEADER_BYTES;
use crate::transport::TransportContext;
use crate::transport::http::{ArrivedThrough, DownstreamPeer, http_server};
use crate::transport::lifecycle::{complete_handshake, drive_connection};
use crate::transport::slots::ConnectionSlot;
use crate::transport::tunnel::Via;
use crate::transport::websocket::{handle_websocket, is_websocket_upgrade};

/// The client side of an intercepted connection.
#[derive(Clone)]
pub struct InterceptedClient {
    pub transport: TransportContext,
    pub via: Via,
    pub peer: Option<SocketAddr>,
    /// The place the connection still holds. A `CONNECT` tunnel has given it back.
    pub slot: Option<Arc<ConnectionSlot>>,
    pub shutdown: watch::Receiver<bool>,
}

/// Install the rustls crypto provider used by oproxy.
///
/// rustls 0.23 cannot auto-select a provider when multiple backends are present
/// in the dependency graph. That happens in `--all-features` builds because
/// reqwest/tokio-rustls pull aws-lc-rs while quinn pulls ring. Installing one
/// provider explicitly keeps runtime startup and lib tests deterministic.
pub(crate) fn install_default_crypto_provider() {
    let _ = rustls::crypto::aws_lc_rs::default_provider().install_default();
}

/// ALPN protocols advertised by the MITM interceptor, in preference order.
/// `h2` first so HTTP/2 (and therefore gRPC / RFC 8441 WebSockets) can be
/// negotiated, with `http/1.1` as the universal fallback.
pub fn mitm_alpn_protocols() -> Vec<Vec<u8>> {
    vec![b"h2".to_vec(), b"http/1.1".to_vec()]
}

/// Builds the per-host MITM `rustls::ServerConfig` with ALPN advertised.
/// Extracted so the ALPN/protocol policy is unit-testable without a live
/// TLS handshake.
pub fn build_mitm_server_config(
    cert_der: Vec<u8>,
    key_der: Vec<u8>,
) -> Result<Arc<rustls::ServerConfig>, rustls::Error> {
    install_default_crypto_provider();
    let cert_chain = vec![rustls::pki_types::CertificateDer::from(cert_der)];
    let private_key: rustls::pki_types::PrivateKeyDer<'static> =
        rustls::pki_types::PrivatePkcs8KeyDer::from(key_der).into();
    let mut cfg = rustls::ServerConfig::builder()
        .with_no_client_auth()
        .with_single_cert(cert_chain, private_key)?;
    cfg.alpn_protocols = mitm_alpn_protocols();
    Ok(Arc::new(cfg))
}

/// Reads the requests that a client sends over TLS. Fails if the client does not
/// complete the handshake.
pub async fn mitm_intercept<IO>(
    io: IO,
    hostname: String,
    authority: String,
    ca: Arc<crate::certs::CertificateAuthority>,
    client: InterceptedClient,
) -> Result<(), String>
where
    IO: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin + Send + 'static,
{
    let tls_stream = accept_mitm_tls(io, &hostname, &ca, &client).await?;
    let http2 = tls_stream.get_ref().1.alpn_protocol() == Some(b"h2");
    tracing::debug!(host = %hostname, http2, "MITM TLS established");
    serve_intercepted_http(tls_stream, format!("https://{authority}"), http2, client).await;
    Ok(())
}

async fn accept_mitm_tls<IO>(
    io: IO,
    hostname: &str,
    ca: &crate::certs::CertificateAuthority,
    client: &InterceptedClient,
) -> Result<tokio_rustls::server::TlsStream<IO>, String>
where
    IO: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin,
{
    let (cert_der, key_der) = ca
        .get_certificate_for_domain(hostname)
        .await
        .map_err(|error| format!("No certificate could be made for {hostname}: {error}"))?;
    let server_config = build_mitm_server_config(cert_der, key_der)
        .map_err(|error| format!("The certificate for {hostname} cannot be used: {error}"))?;
    let acceptor = tokio_rustls::TlsAcceptor::from(server_config);
    let limit = client.transport.handshake_timeout;
    let mut shutdown = client.shutdown.clone();
    let handshake = acceptor.accept(io);
    match complete_handshake(handshake, limit, client.slot.as_deref(), &mut shutdown).await {
        Some(Ok(stream)) => Ok(stream),
        Some(Err(error)) => Err(format!(
            "The client ended the TLS handshake ({error}). It may not trust the oproxy CA certificate."
        )),
        None => Err("The client did not complete the TLS handshake in time.".to_string()),
    }
}

/// Serves requests that came through a tunnel to `origin`, which includes the port.
pub async fn serve_intercepted_http<IO>(
    io: IO,
    origin: String,
    http2: bool,
    client: InterceptedClient,
) where
    IO: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin + Send + 'static,
{
    let io = hyper_util::rt::TokioIo::new(io);
    // One downstream identity per intercepted connection so multiplexed
    // h2 streams to the same MITM'd origin group together.
    let conn = crate::transport::http::DownstreamConn::new();
    let connection_shutdown = client.shutdown.clone();
    let slot = client.slot.clone();
    let request_slot = client.slot.clone();

    let arrived_through = ArrivedThrough {
        mitm: origin.starts_with("https:"),
        socks5: client.via == Via::Socks5,
    };

    let served_origin = origin.clone();
    let svc = hyper::service::service_fn(move |mut req: hyper::Request<hyper::body::Incoming>| {
        let origin = served_origin.clone();
        let client = client.clone();
        if let Some(peer) = client.peer {
            req.extensions_mut().insert(DownstreamPeer(peer));
        }
        req.extensions_mut().insert(conn.clone());
        req.extensions_mut().insert(arrived_through);
        let slot = request_slot.clone();
        let request = async move {
            let InterceptedClient {
                transport,
                peer,
                shutdown,
                ..
            } = client;
            let response = if is_websocket_upgrade(&req) {
                handle_websocket(req, transport, peer, shutdown, Some(origin)).await
            } else {
                let req = req.map(axum::body::Body::new);
                let engine = transport.engine;
                engine
                    .handle_request_with_destination(req, Some(origin))
                    .await
            };
            Ok::<_, std::convert::Infallible>(response)
        };
        async move {
            match slot {
                Some(slot) => slot.track(request).await,
                None => request.await,
            }
        }
    });

    // hyper's auto-builder detects h2 vs h1.1 from the byte stream (the h2 PRI *
    // preface), NOT from the TLS ALPN result. Clients like gRPC that negotiate h2
    // via ALPN but then connect through an HTTP proxy sometimes skip the preface,
    // causing the auto-builder to serve h1.1 even though ALPN said h2. When we
    // know from ALPN that h2 was negotiated, use the h2-specific builder directly
    // so those clients get a proper h2 connection. Fall back to auto (with upgrade
    // support for WebSocket) for http/1.1 and unknown.
    let connection = async {
        let result = if http2 {
            let executor = hyper_util::rt::TokioExecutor::new();
            let mut server = hyper::server::conn::http2::Builder::new(executor);
            server.max_header_list_size(MAX_HTTP2_HEADER_BYTES);
            drive_connection(
                server.serve_connection(io, svc),
                |connection| connection.graceful_shutdown(),
                connection_shutdown,
            )
            .await
            .map_err(Into::into)
        } else {
            drive_connection(
                http_server().serve_connection_with_upgrades(io, svc),
                |connection| connection.graceful_shutdown(),
                connection_shutdown,
            )
            .await
        };
        if let Err(e) = result {
            tracing::debug!(error = %e, %origin, "Intercepted connection closed");
        }
    };
    match slot {
        Some(slot) => {
            slot.serve(connection).await;
        }
        None => connection.await,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn self_signed_der() -> (Vec<u8>, Vec<u8>) {
        let params =
            rcgen::CertificateParams::new(vec!["example.com".to_string()]).expect("cert params");
        let key = rcgen::KeyPair::generate().expect("keypair");
        let cert = params.self_signed(&key).expect("self-signed cert");
        (cert.der().to_vec(), key.serialize_der())
    }

    #[test]
    fn mitm_alpn_prefers_h2_then_http11() {
        // Order matters: rustls offers these to the client in preference order,
        // so h2 must come first for gRPC / RFC 8441 to be reachable.
        assert_eq!(
            mitm_alpn_protocols(),
            vec![b"h2".to_vec(), b"http/1.1".to_vec()]
        );
    }

    #[test]
    fn mitm_server_config_advertises_h2_and_http11_alpn() {
        let (cert_der, key_der) = self_signed_der();
        let cfg = build_mitm_server_config(cert_der, key_der)
            .expect("server config should build from a valid self-signed cert");
        // The interceptor must advertise ALPN so HTTP/2 can be negotiated.
        assert_eq!(
            cfg.alpn_protocols,
            vec![b"h2".to_vec(), b"http/1.1".to_vec()]
        );
    }
}
