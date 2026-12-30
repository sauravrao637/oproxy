//! Tunnels that clients open with the HTTP `CONNECT` method.

use axum::body::Body;
use axum::http::StatusCode;
use axum::response::IntoResponse as _;
use hyper::body::Incoming;
use hyper::{Request, Response};
use tokio::sync::watch;

use crate::transport::TransportContext;
use crate::transport::tls::InterceptedClient;
use crate::transport::tunnel::{Tunnel, TunnelTarget, Via};

pub async fn handle_connect(
    req: Request<Incoming>,
    context: TransportContext,
    peer: Option<std::net::SocketAddr>,
    shutdown: watch::Receiver<bool>,
) -> Response<Body> {
    let Some(target) = target_of(req.uri()) else {
        let message = "CONNECT needs a host, and optionally a port";
        return (StatusCode::BAD_REQUEST, message).into_response();
    };
    let tunnel = match Tunnel::open(context.clone(), target, peer, shutdown.clone()).await {
        Ok(tunnel) => tunnel,
        Err(refusal) => return (refusal.status, refusal.message).into_response(),
    };

    let on_upgrade = hyper::upgrade::on(req);
    let connections = context.connections.clone();
    connections.spawn_tracked("connect-tunnel", peer, async move {
        match on_upgrade.await {
            Ok(upgraded) => {
                let io = hyper_util::rt::TokioIo::new(upgraded);
                let client = InterceptedClient {
                    transport: context,
                    via: Via::Connect,
                    slot: None,
                    peer,
                    shutdown,
                };
                tunnel.serve(io, client).await;
            }
            Err(error) => tracing::debug!(%error, "CONNECT upgrade failed"),
        }
    });
    Response::new(Body::empty())
}

fn target_of(uri: &hyper::Uri) -> Option<TunnelTarget> {
    Some(TunnelTarget {
        via: Via::Connect,
        host: uri.host()?.trim_matches(['[', ']']).to_string(),
        port: uri.port_u16().unwrap_or(443),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn targets_have_a_port_and_no_brackets() {
        for (uri, authority) in [
            ("shop.test:8443", "shop.test:8443"),
            ("shop.test", "shop.test:443"),
            ("[::1]:80", "[::1]:80"),
        ] {
            let target = target_of(&uri.parse().unwrap()).unwrap();
            assert_eq!(target.authority(), authority);
        }
        assert!(target_of(&"/path".parse().unwrap()).is_none());
    }
}
