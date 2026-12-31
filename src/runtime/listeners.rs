use std::net::SocketAddr;
use std::sync::Arc;

use crate::certs::CertificateAuthority;
use crate::config::Config;

use super::StartupError;

use std::time::Duration;

use tokio::net::TcpListener;
use tokio::sync::watch;

use crate::transport::http::{ProxyHttpService, serve_http_connection};
use crate::transport::idle_timeout::IdleTimeout;
use crate::transport::lifecycle::{complete_handshake, wait_for_shutdown};
use crate::transport::socks5::ProxySocks5Service;

use super::supervisor::RuntimeSupervisor;

/// The sockets that clients connect to.
pub(super) struct Sockets {
    pub(super) http: TcpListener,
    pub(super) https: Option<TcpListener>,
    pub(super) socks5: Option<TcpListener>,
}

impl Sockets {
    pub(super) async fn bind(config: &Config) -> Result<Self, StartupError> {
        Ok(Self {
            http: bind(config, config.port).await?,
            https: bind_optional(config, config.https_port, "HTTPS").await?,
            socks5: bind_optional(config, config.socks5_port, "SOCKS5").await?,
        })
    }

    /// The ports that are really oproxy's, which another program may have taken.
    pub(super) fn ports(&self) -> Vec<u16> {
        [Some(&self.http), self.https.as_ref(), self.socks5.as_ref()]
            .into_iter()
            .flatten()
            .filter_map(|socket| Some(socket.local_addr().ok()?.port()))
            .collect()
    }
}

async fn bind(config: &Config, port: u16) -> Result<TcpListener, StartupError> {
    let addr = format!("{}:{port}", config.bind_host);
    let address: SocketAddr = match addr.parse() {
        Ok(address) => address,
        Err(source) => return Err(StartupError::InvalidAddr { addr, source }),
    };
    let bound = TcpListener::bind(address).await;
    bound.map_err(|source| StartupError::BindFailed { addr, source })
}

/// oproxy works without this listener if its port is taken.
async fn bind_optional(
    config: &Config,
    port: Option<u16>,
    name: &str,
) -> Result<Option<TcpListener>, StartupError> {
    let Some(port) = port else {
        return Ok(None);
    };
    match bind(config, port).await {
        Ok(listener) => Ok(Some(listener)),
        Err(StartupError::BindFailed { source, .. }) => {
            tracing::warn!(error = %source, port, "Failed to bind {name} listener, continuing without it");
            Ok(None)
        }
        Err(error) => Err(error),
    }
}

/// Adds the certificate that clients of the HTTPS listener see.
pub(super) async fn with_certificate(
    listener: Option<TcpListener>,
    config: &Config,
    ca: &CertificateAuthority,
) -> Option<(TcpListener, tokio_rustls::TlsAcceptor)> {
    let listener = listener?;
    match build_https_acceptor(config, ca).await {
        Ok(acceptor) => Some((listener, acceptor)),
        Err(error) => {
            tracing::warn!(%error, "Failed to prepare HTTPS listener");
            None
        }
    }
}

/// What clients call oproxy. Those that use an address do not say so in the TLS
/// handshake, so one certificate has to cover them all.
fn own_names(config: &Config) -> Vec<String> {
    let bound = config.bind_host.trim_matches(['[', ']']);
    let everywhere = matches!(bound, "0.0.0.0" | "::");
    let advertised = crate::setup::advertised_lan_ip(config.advertised_host.as_deref());
    let mut names: Vec<_> = ["localhost", "127.0.0.1", "::1"].map(String::from).into();
    let host = if everywhere {
        advertised
    } else {
        Some(bound.to_string())
    };
    names.extend(host.and_then(|host| certificate_name(&host)));
    let mut seen = std::collections::HashSet::new();
    names.retain(|name| seen.insert(name.clone()));
    names
}

/// The name as certificates and TLS clients write it, which is ASCII only.
fn certificate_name(host: &str) -> Option<String> {
    let address = host.trim_matches(['[', ']']);
    if address.parse::<std::net::IpAddr>().is_ok() {
        return Some(address.to_string());
    }
    let url = reqwest::Url::parse(&format!("https://{host}/"));
    let name = url.ok().and_then(|url| url.host_str().map(String::from));
    if name.is_none() {
        tracing::warn!(host, "The certificate of the web UI cannot cover this host");
    }
    name
}

async fn build_https_acceptor(
    config: &Config,
    ca: &CertificateAuthority,
) -> Result<tokio_rustls::TlsAcceptor, String> {
    let (certificate, key) = ca
        .get_certificate_for_names(&own_names(config))
        .await
        .map_err(|error| format!("certificate: {error}"))?;
    let config = rustls::ServerConfig::builder()
        .with_no_client_auth()
        .with_single_cert(
            vec![rustls::pki_types::CertificateDer::from(certificate)],
            rustls::pki_types::PrivatePkcs8KeyDer::from(key).into(),
        )
        .map_err(|error| format!("TLS configuration: {error}"))?;
    Ok(tokio_rustls::TlsAcceptor::from(Arc::new(config)))
}

pub(super) fn spawn_http_listener(
    listener: tokio::net::TcpListener,
    http_service: ProxyHttpService,
    shutdown_rx: watch::Receiver<bool>,
    idle_timeout: Option<Duration>,
    supervisor: &mut RuntimeSupervisor,
) {
    let connections = supervisor.connections();
    let mut shutdown_rx = shutdown_rx;
    supervisor.spawn_listener("http", async move {
        loop {
            let (stream, peer) = match tokio::select! {
                res = listener.accept() => res,
                _ = wait_for_shutdown(&mut shutdown_rx) => {
                    tracing::info!("HTTP listener stopped");
                    break;
                }
            } {
                Ok(pair) => pair,
                Err(e) => {
                    tracing::warn!(error=%e, "HTTP accept error");
                    continue;
                }
            };
            tracing::debug!(peer = %peer, "new connection");
            let Some(slot) = connections.admit("http", peer).await else {
                continue;
            };
            let stream = IdleTimeout::new(stream, idle_timeout);
            let io = hyper_util::rt::TokioIo::new(stream);
            let service = http_service.clone();
            let conn_shutdown = shutdown_rx.clone();

            let connection =
                serve_http_connection(io, service, conn_shutdown, "http", Some(peer), slot);
            connections.spawn_connection("http", Some(peer), connection);
        }
    });
}

pub(super) fn spawn_https_listener(
    tls_listener_state: Option<(tokio::net::TcpListener, tokio_rustls::TlsAcceptor)>,
    http_service: ProxyHttpService,
    shutdown_rx: watch::Receiver<bool>,
    handshake_timeout: Option<Duration>,
    idle_timeout: Option<Duration>,
    supervisor: &mut RuntimeSupervisor,
) {
    let Some((tls_tcp, tls_acceptor)) = tls_listener_state else {
        return;
    };

    let connections = supervisor.connections();
    let mut shutdown_rx = shutdown_rx;

    supervisor.spawn_listener("https", async move {
        loop {
            let (tcp_stream, peer) = match tokio::select! {
                res = tls_tcp.accept() => res,
                _ = wait_for_shutdown(&mut shutdown_rx) => {
                    tracing::info!("HTTPS listener stopped");
                    break;
                }
            } {
                Ok(pair) => pair,
                Err(e) => {
                    tracing::warn!(error=%e, "HTTPS accept error");
                    continue;
                }
            };
            let Some(slot) = connections.admit("https", peer).await else {
                continue;
            };
            let service = http_service.clone();
            let mut conn_shutdown = shutdown_rx.clone();
            let tcp_stream = IdleTimeout::new(tcp_stream, idle_timeout);
            let handshake = tls_acceptor.accept(tcp_stream);
            // Handshakes run on their own task, so a slow one delays nobody else.
            connections.spawn_connection("https", Some(peer), async move {
                let limit = handshake_timeout;
                match complete_handshake(handshake, limit, Some(&slot), &mut conn_shutdown).await {
                    Some(Ok(tls_stream)) => {
                        let io = hyper_util::rt::TokioIo::new(tls_stream);
                        serve_http_connection(
                            io,
                            service,
                            conn_shutdown,
                            "https",
                            Some(peer),
                            slot,
                        )
                        .await;
                    }
                    Some(Err(e)) => tracing::debug!(error=%e, "HTTPS TLS handshake failed"),
                    None => tracing::debug!("HTTPS TLS handshake not completed"),
                }
            });
        }
    });
}

/// Bind the HTTP/3 UDP endpoint. Only available with the `http3` feature.
/// Returns `None` when the config option is unset or binding fails.
#[cfg(feature = "http3")]
pub(super) async fn bind_http3_listener(
    config: &Config,
    ca: &std::sync::Arc<CertificateAuthority>,
) -> Option<h3_quinn::quinn::Endpoint> {
    if !config.http3_enabled {
        return None;
    }
    let port = config.http3_port?;
    let own_names = own_names(config);
    let host = &config.bind_host;
    match crate::transport::http3::bind_h3_listener(host, port, ca.clone(), own_names).await {
        Ok(ep) => Some(ep),
        Err(e) => {
            tracing::warn!(error=%e, "Failed to bind HTTP/3 listener, continuing without it");
            None
        }
    }
}

/// Spawn the HTTP/3 accept task. Only available with the `http3` feature.
#[cfg(feature = "http3")]
pub(super) fn spawn_http3_listener(
    endpoint: Option<h3_quinn::quinn::Endpoint>,
    engine: std::sync::Arc<crate::core::engine::ProxyEngine>,
    shutdown_rx: watch::Receiver<bool>,
    supervisor: &mut RuntimeSupervisor,
) {
    let Some(ep) = endpoint else { return };
    supervisor.spawn_listener("http3", async move {
        crate::transport::http3::run_h3_listener(ep, engine, shutdown_rx).await;
    });
}

pub fn spawn_socks5_listener(
    listener: Option<tokio::net::TcpListener>,
    service: ProxySocks5Service,
    shutdown_rx: watch::Receiver<bool>,
    idle_timeout: Option<Duration>,
    supervisor: &mut RuntimeSupervisor,
) {
    let Some(socks5_listener) = listener else {
        return;
    };

    let connections = supervisor.connections();
    supervisor.spawn_listener("socks5", async move {
        loop {
            let mut shutdown_rx = shutdown_rx.clone();

            let (stream, peer) = match tokio::select! {
                res = socks5_listener.accept() => res,
                _ = wait_for_shutdown(&mut shutdown_rx) => {
                    tracing::info!("SOCKS5 listener stopped");
                    break;
                }
            } {
                Ok(pair) => pair,
                Err(e) => {
                    tracing::warn!(error=%e, "SOCKS5 accept error");
                    continue;
                }
            };
            let Some(slot) = connections.admit("socks5", peer).await else {
                continue;
            };

            let stream = IdleTimeout::new(stream, idle_timeout);
            let conn_service = service.clone();
            connections.spawn_connection("socks5", Some(peer), async move {
                conn_service
                    .serve_connection(stream, Some(peer), slot, shutdown_rx)
                    .await;
            });
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn any_advertised_host_leaves_https_on() {
        let directory = std::env::temp_dir().join(uuid::Uuid::new_v4().to_string());
        let ca = CertificateAuthority::new(&directory).await.unwrap();
        for (host, name) in [
            ("büro.test", Some("xn--bro-hoa.test")),
            ("no name", None),
            ("fe80::1", Some("fe80::1")),
            ("[fe80::1]", Some("fe80::1")),
        ] {
            let config = Config {
                bind_host: "0.0.0.0".into(),
                advertised_host: Some(host.into()),
                ..Default::default()
            };
            let names = own_names(&config);
            assert_eq!(names.get(3).map(String::as_str), name);
            assert!(build_https_acceptor(&config, &ca).await.is_ok(), "{host}");
        }
        let _ = std::fs::remove_dir_all(directory);
    }
}
