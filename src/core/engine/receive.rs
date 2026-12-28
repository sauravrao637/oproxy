//! Takes in a request from a client.

use super::{
    Ended, InFlight, ProxyEngine, RequestBody,
    wire::{display_request_uri, infer_body_mode, protocol_label, request_scheme},
};
use crate::core::forward::{ApplicationProtocol, ForwardClass, ProtocolContext};
use crate::middleware::plugins::graphql_inspector::GraphQLInspectorMiddleware;
use crate::middleware::{HeaderMap, RequestContext, header_value};
use crate::redaction::loggable_url;
use crate::session::RequestFlowEvent;
use crate::transport::http::{DownstreamConn, DownstreamPeer};
use axum::{
    body::Body,
    http::{Request, StatusCode},
};
use std::time::Instant;
use tracing::debug;

impl ProxyEngine {
    /// Reads the request, and its body if rules may need it and it is not too
    /// large to hold.
    pub(super) async fn receive_request(
        &self,
        request: Request<Body>,
        mitm_destination: Option<String>,
    ) -> Result<(InFlight, RequestBody), Ended> {
        let started_at = Instant::now();
        let head = self.read_head(&request, mitm_destination);
        let mut exchange = InFlight::new(head, started_at);
        let body = request.into_body();

        exchange.takes_turns = self.takes_turns(&exchange.request).await;
        if exchange.takes_turns {
            return Ok((exchange, RequestBody::Observed(body)));
        }
        let limit = self.max_body_bytes();
        let declared = header_value(&exchange.request.headers, "content-length")
            .and_then(|length| length.trim().parse::<u64>().ok());
        if declared.is_some_and(|length| length > limit as u64) {
            exchange.unread = true;
            return Ok((exchange, RequestBody::Unread(body)));
        }
        exchange.request.body = axum::body::to_bytes(body, limit).await.map_err(|error| {
            if is_length_limit(&error) {
                let message = format!(
                    "Request body exceeds the {limit} byte limit. \
                     Raise max_body_bytes in settings to increase it."
                );
                Ended::with(StatusCode::PAYLOAD_TOO_LARGE, message)
            } else {
                let message = format!("The request body did not arrive: {error}");
                Ended::with(StatusCode::BAD_REQUEST, message)
            }
        })?;
        // Most GraphQL calls name JSON as their type.
        let held = &mut exchange.request;
        if let Some(protocol) = &mut held.protocol_context
            && protocol.application == ApplicationProtocol::Json
            && GraphQLInspectorMiddleware::parse(&String::from_utf8_lossy(&held.body)).is_some()
        {
            protocol.application = ApplicationProtocol::Graphql;
        }
        Ok((exchange, RequestBody::Held))
    }

    fn read_head(
        &self,
        request: &Request<Body>,
        mitm_destination: Option<String>,
    ) -> RequestContext {
        let uri = request.uri();
        // HTTP/2 and HTTP/3 name the server in the URI, not in a `Host` header.
        let host = request
            .headers()
            .get("host")
            .and_then(|host| host.to_str().ok())
            .or_else(|| Some(uri.authority()?.as_str()))
            .unwrap_or("unknown")
            .to_string();
        let method = request.method();
        let headers = HeaderMap::from(request.headers());
        let shown_uri = display_request_uri(uri, mitm_destination.as_deref(), &host);
        debug!(%method, uri = %loggable_url(&shown_uri), %host, "Processing request");

        let connection = request.extensions().get::<DownstreamConn>();
        let connection_id = connection.map(|connection| connection.id.clone());
        // Counts up, so it must be read once per request.
        let stream_id = connection.map(DownstreamConn::next_stream);
        let protocol = ProtocolContext::http(
            request.version(),
            request_scheme(uri, mitm_destination.as_deref()),
            ApplicationProtocol::of(&headers),
            infer_body_mode(method, &headers, self.stream_threshold_bytes()),
        )
        .with_identity(connection_id.clone(), stream_id);
        let peer = request.extensions().get::<DownstreamPeer>();

        let mut head = RequestContext {
            method: method.to_string(),
            uri: shown_uri,
            headers,
            host,
            // Rules may choose another one.
            destination: mitm_destination.or_else(|| secure_origin(uri)),
            connection_id,
            stream_id,
            downstream_protocol: Some(protocol_label(request.version()).to_string()),
            remote_addr: peer.map(|peer| peer.0.to_string()),
            protocol_context: Some(protocol),
            ..Default::default()
        };
        head.push_flow(RequestFlowEvent::RequestReceived {
            method: head.method.clone(),
            host: head.host.clone(),
            path: uri
                .path_and_query()
                .map_or("/", |path| path.as_str())
                .to_string(),
        });
        head
    }

    /// See [`InFlight::takes_turns`].
    async fn takes_turns(&self, head: &RequestContext) -> bool {
        let protocol = head.protocol_context.clone().unwrap_or_default();
        let chain = self.middleware_chain.read().await;
        let plan = chain.capability_plan(head, &protocol);
        debug!(?plan, "Forwarding capability plan decided");
        plan.forward_class == ForwardClass::Streaming
    }
}

/// The server of an `https://` URL, which HTTP/3 clients and some others ask for
/// without a tunnel.
fn secure_origin(uri: &axum::http::Uri) -> Option<String> {
    let secure = uri.scheme() == Some(&axum::http::uri::Scheme::HTTPS);
    let authority = uri.authority().filter(|_| secure)?;
    Some(format!("https://{authority}"))
}

fn is_length_limit(error: &axum::Error) -> bool {
    std::iter::successors(Some(error as &dyn std::error::Error), |e| e.source())
        .any(|e| e.is::<http_body_util::LengthLimitError>())
}
