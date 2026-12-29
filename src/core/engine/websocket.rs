//! Opens WebSockets to upstream servers, with the same certificates, DNS overrides
//! and upstream proxy as any other request.

use super::{PreparedUpstream, ProxyEngine, wire};
use crate::middleware::HeaderMap;
use axum::{body::Body, http::StatusCode};
use bytes::Bytes;
use reqwest::header::{CONNECTION, UPGRADE};
use tokio_tungstenite::{
    WebSocketStream,
    tungstenite::{
        handshake::{client::generate_key, derive_accept_key},
        protocol::Role,
    },
};

pub(crate) type UpstreamWebSocket = WebSocketStream<reqwest::Upgraded>;

pub(crate) enum NotOpened {
    /// The server gave an ordinary reply instead.
    Declined(StatusCode, HeaderMap, Bytes),
    Failed(String),
}

impl ProxyEngine {
    /// Opens a WebSocket at a `ws://` or `wss://` URL, and returns it with the
    /// headers of the server's reply.
    pub(crate) async fn open_websocket(
        &self,
        url: &str,
        headers: &HeaderMap,
    ) -> Result<(UpstreamWebSocket, HeaderMap), NotOpened> {
        let failed = |error: reqwest::Error| NotOpened::Failed(super::send::explain(&error));

        let mut url = url.replacen("ws", "http", 1);
        let mut headers = headers.clone();
        wire::sanitize_forwarded_request_headers(&mut headers);
        // oproxy reads the messages, so it makes its own handshake, and cannot offer
        // extensions such as compression.
        headers.retain(|name, _| {
            !name.starts_with("sec-websocket-") || name == "sec-websocket-protocol"
        });
        self.keep_proxy_credentials_private(&url, &mut headers)
            .await;
        let mut headers = wire::upstream_headers(&headers, &url);
        let instead = self
            .apply_dns_override(&mut url, &mut headers)
            .await
            .map_err(NotOpened::Failed)?;
        let address = instead.as_ref().map(|instead| instead.address);
        if self.leads_back(&url, address).await {
            return Err(NotOpened::Failed("It leads back to oproxy".to_string()));
        }
        let upstream = PreparedUpstream {
            url,
            headers,
            method: reqwest::Method::GET,
            instead,
        };
        let key = generate_key();
        let reply = self
            .clients_for(&upstream)
            .await
            .http1
            .get(&upstream.url)
            .headers(upstream.headers)
            .header(CONNECTION, "Upgrade")
            .header(UPGRADE, "websocket")
            .header("sec-websocket-version", "13")
            .header("sec-websocket-key", &key)
            .send()
            .await
            .map_err(failed)?;

        if reply.status() != StatusCode::SWITCHING_PROTOCOLS {
            let status = reply.status();
            let mut headers = HeaderMap::from(reply.headers());
            wire::strip_hop_by_hop_response_headers(&mut headers);
            let body = Body::from_stream(reply.bytes_stream());
            let body = axum::body::to_bytes(body, self.max_body_bytes()).await;
            let body = body.map_err(|error| NotOpened::Failed(error.to_string()))?;
            return Err(NotOpened::Declined(status, headers, body));
        }
        let mut reply_headers = HeaderMap::from(reply.headers());
        let accept = reply_headers.get("sec-websocket-accept");
        if accept.map(|value| value.trim()) != Some(derive_accept_key(key.as_bytes()).as_str()) {
            let message = "The server's WebSocket handshake is not valid";
            return Err(NotOpened::Failed(message.to_string()));
        }
        wire::strip_hop_by_hop_response_headers(&mut reply_headers);
        let connection = reply.upgrade().await.map_err(failed)?;
        let socket = WebSocketStream::from_raw_socket(connection, Role::Client, None).await;
        Ok((socket, reply_headers))
    }
}
