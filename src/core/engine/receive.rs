//! Takes in a request from a client.

use super::{
    Ended, InFlight, ProxyEngine, RequestBody,
    passing_body::{Hold, RequestStream},
    wire::{display_request_uri, infer_body_mode, is_live_stream, protocol_label, request_scheme},
};
use crate::core::forward::{ApplicationProtocol, ForwardClass, ProtocolContext};
use crate::middleware::{HeaderMap, RequestContext, header_value};
use crate::redaction::loggable_url;
use crate::session::RequestFlowEvent;
use crate::transport::http::{ArrivedThrough, DownstreamConn, DownstreamPeer};
use axum::{
    body::Body,
    http::{Request, StatusCode},
};
use std::time::Instant;
use tracing::debug;

impl ProxyEngine {
    /// Reads the request, and its body if a rule needs it and it is not too large
    /// to hold.
    pub(super) async fn receive_request(
        &self,
        request: Request<Body>,
        mitm_destination: Option<String>,
    ) -> Result<(InFlight, RequestBody), Ended> {
        let started_at = Instant::now();
        let is_bare = mitm_destination.is_none() && request.uri().authority().is_none();
        let head = self.read_head(&request, mitm_destination);
        let mut exchange = InFlight::new(head, started_at);
        exchange.is_bare = is_bare;
        let mut body = RequestStream::new(request.into_body());
        let declared = header_value(&exchange.request.headers, "content-length")
            .and_then(|length| length.trim().parse::<u64>().ok());
        exchange.open_ended = declared.is_none() && !body.is_finished();

        if !body.is_finished() && !self.wants_request_body(&exchange.request).await {
            exchange.request.body_passes = true;
            return Ok((exchange, RequestBody::Passing(body)));
        }
        let limit = self.max_body_bytes();
        let mime = header_value(&exchange.request.headers, "content-type").unwrap_or_default();
        let fits = declared.map_or(!is_live_stream(&mime), |length| length <= limit as u64);
        if !fits || body.hold(limit).await == Hold::TooLarge {
            exchange.rules_skipped = true;
            exchange.request.body_passes = true;
            return Ok((exchange, RequestBody::Passing(body)));
        }
        let held = &mut exchange.request;
        (held.body, exchange.trailers) = body.collect().await.map_err(|error| {
            let message = format!("The request body did not arrive: {error}");
            Ended::with(StatusCode::BAD_REQUEST, message)
        })?;
        if let Some(protocol) = &mut held.protocol_context {
            protocol.application = ApplicationProtocol::of_request(&held.headers, &held.body);
        }
        Ok((exchange, RequestBody::Held))
    }

    fn read_head(
        &self,
        request: &Request<Body>,
        mitm_destination: Option<String>,
    ) -> RequestContext {
        let uri = request.uri();
        // A `Host` header may name another server than the URL, which decides.
        let tunnel = mitm_destination
            .as_deref()
            .and_then(|origin| origin.split_once("://"));
        let host = uri
            .authority()
            .map(|authority| without_credentials(authority.as_str()))
            .or_else(|| request.headers().get("host")?.to_str().ok())
            .or_else(|| Some(tunnel?.1))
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
        let arrived_through = request.extensions().get::<ArrivedThrough>();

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
            received_at: Some(chrono::Utc::now()),
            tags: arrived_through.map_or_else(Vec::new, |through| through.tags()),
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

    /// Whether a rule reads or changes the body of the request with this head, or
    /// needs it to tell whether it applies.
    async fn wants_request_body(&self, head: &RequestContext) -> bool {
        let protocol = head.protocol_context.clone().unwrap_or_default();
        let chain = self.middleware_chain.read().await;
        let plan = chain.capability_plan(head, &protocol);
        debug!(?plan, "Forwarding capability plan decided");
        plan.forward_class == ForwardClass::Buffered
    }
}

/// The server of an `https://` URL, which HTTP/3 clients and some others ask for
/// without a tunnel.
fn secure_origin(uri: &axum::http::Uri) -> Option<String> {
    let secure = uri.scheme() == Some(&axum::http::uri::Scheme::HTTPS);
    let authority = uri.authority().filter(|_| secure)?;
    Some(format!("https://{authority}"))
}

fn without_credentials(authority: &str) -> &str {
    authority.rsplit('@').next().unwrap_or(authority)
}
