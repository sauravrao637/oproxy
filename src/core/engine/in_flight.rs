//! What oproxy knows of an exchange that is under way.

use super::{
    TerminalSessionGuard, UpstreamReply,
    passing_body::{PassingBody, RequestStream},
};
use crate::middleware::{HeaderMap, RequestContext, ResponseContext};
use crate::session::FlowStage;
use axum::{
    http::StatusCode,
    response::{IntoResponse, Response},
};
use std::time::Instant;

/// Tags a session whose request was too large for the rules that wanted its body.
const REQUEST_RULES_SKIPPED: &str = "request-rules-skipped";

/// One request on its way through oproxy, until its reply is complete.
///
/// Every sender (a client of the proxy, Compose, a replay) goes through the same
/// steps, in this order:
///
/// 1. [`apply_request_rules`](super::ProxyEngine::apply_request_rules)
/// 2. [`prepare_upstream`](super::ProxyEngine::prepare_upstream)
/// 3. [`send`](super::ProxyEngine::send)
/// 4. [`receive_whole`](super::ProxyEngine::receive_whole), or
///    [`relay`](super::ProxyEngine::relay) for a body that passes as it arrives
/// 5. [`record_reply`](super::ProxyEngine::record_reply)
///
/// A step that ends the exchange early returns [`Ended`].
pub(crate) struct InFlight {
    /// The request, as rules have changed it so far.
    pub(crate) request: RequestContext,
    /// The request line as it arrived. Rules for replies match this one.
    received: Received,
    pub(super) started_at: Instant,
    /// Whether rules, scripts, breakpoints and mocks see this exchange.
    pub(crate) applies_rules: bool,
    /// Whether the client named no server, but only a path, as it does to a server.
    pub(super) is_bare: bool,
    /// Whether the client sent a body without saying how long it is.
    pub(super) open_ended: bool,
    /// What followed a held request body.
    pub(super) trailers: HeaderMap,
    /// Whether a rule wanted the request body, but it was too large to hold.
    pub(super) rules_skipped: bool,
    pub(super) guard: Option<TerminalSessionGuard>,
}

struct Received {
    method: String,
    uri: String,
    host: String,
}

impl InFlight {
    pub(crate) fn new(request: RequestContext, started_at: Instant) -> Self {
        Self {
            received: Received {
                method: request.method.clone(),
                uri: request.uri.clone(),
                host: request.host.clone(),
            },
            request,
            started_at,
            applies_rules: true,
            is_bare: false,
            open_ended: false,
            trailers: HeaderMap::new(),
            rules_skipped: false,
            guard: None,
        }
    }

    pub(crate) fn without_rules(mut self) -> Self {
        self.applies_rules = false;
        self
    }

    /// Records that oproxy does not send this request.
    pub(crate) fn refuse(&mut self, reason: &str) {
        if let Some(guard) = &mut self.guard {
            guard.fail(StatusCode::FORBIDDEN, FlowStage::TargetResolution, reason);
        }
    }

    /// An empty reply to this request.
    pub(super) fn reply(&self, status: u16) -> ResponseContext {
        ResponseContext {
            status,
            request_uri: self.received.uri.clone(),
            request_host: self.received.host.clone(),
            request_method: self.received.method.clone(),
            session_id: self.request.session_id.clone(),
            protocol_context: self.request.protocol_context.clone(),
            tags: (self.rules_skipped)
                .then(|| REQUEST_RULES_SKIPPED.to_string())
                .into_iter()
                .collect(),
            ..Default::default()
        }
    }

    /// The head of the server's reply. The body follows separately.
    pub(super) fn reply_from(&self, upstream: &UpstreamReply) -> ResponseContext {
        ResponseContext {
            headers: upstream.headers.clone(),
            ttfb_ms: upstream.ttfb_ms,
            protocol: Some(upstream.protocol.to_string()),
            body_mode: Some(upstream.body_mode()),
            ..self.reply(upstream.status)
        }
    }
}

/// The body of a request that is about to be sent.
pub(crate) enum RequestBody {
    /// In [`InFlight::request`], where rules can change it.
    Held,
    /// Passed on as it arrives, while observers watch.
    Passing(PassingBody<RequestStream>),
}

/// Why an exchange ended without the server's reply.
pub(crate) enum Ended {
    /// A rule answered, or oproxy refused to send the request.
    Answered(Box<Response>),
    /// The server could not be reached, or broke off its reply.
    Failed(String),
}

impl Ended {
    pub(super) fn with(status: StatusCode, message: impl Into<String>) -> Self {
        Self::Answered(Box::new((status, message.into()).into_response()))
    }
}

impl IntoResponse for Ended {
    fn into_response(self) -> Response {
        match self {
            Self::Answered(response) => *response,
            Self::Failed(message) => (StatusCode::BAD_GATEWAY, message).into_response(),
        }
    }
}
