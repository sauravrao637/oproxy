//! Sessions of tunnels, whose traffic oproxy does not read.

use super::TerminalSessionGuard;
use crate::middleware::{RequestContext, ResponseContext};
use crate::session::{
    FlowStage, InspectionMetrics, SessionEvent, SessionSource, SharedSessionManager,
};
use axum::http::StatusCode;
use bytes::Bytes;
use std::time::Instant;

/// Records how a tunnel ended, also if it is dropped before its end.
pub(crate) struct TunnelSession {
    id: String,
    sessions: SharedSessionManager,
    guard: Option<TerminalSessionGuard>,
    started_at: Instant,
}

impl TunnelSession {
    pub(crate) fn open(sessions: SharedSessionManager, mut request: RequestContext) -> Self {
        let id = uuid::Uuid::new_v4().to_string();
        let connection_id = format!("tunnel:{id}");
        if let Some(protocol) = &mut request.protocol_context {
            protocol.connection_id = Some(connection_id.clone());
            protocol.stream_id = Some(1);
        }
        request.connection_id = Some(connection_id);
        request.stream_id = Some(1);
        request.session_id = Some(id.clone());

        let started_at = Instant::now();
        let mut guard = TerminalSessionGuard::new(
            Some(sessions.clone()),
            &request,
            started_at,
            "The tunnel was cut off before either side closed it.",
        );
        if let Some(guard) = &mut guard {
            guard.response.protocol = request.downstream_protocol.clone();
        }
        sessions.record_request_with_source(id.clone(), request, SessionSource::Proxy);
        sessions.append_event(&id, SessionEvent::TunnelOpened);
        Self {
            id,
            sessions,
            guard,
            started_at,
        }
    }

    pub(crate) fn id(&self) -> &str {
        &self.id
    }

    pub(crate) fn mock_served(&self, rule_id: String) {
        let behavior = "tunnel_decision".to_string();
        let event = SessionEvent::MockServed { rule_id, behavior };
        self.sessions.append_event(&self.id, event);
    }

    /// Either side closed the tunnel.
    pub(crate) fn closed(mut self, bytes_up: u64, bytes_down: u64) {
        let Some(mut guard) = self.guard.take() else {
            return;
        };
        guard.disarm();
        let event = SessionEvent::TunnelClosed {
            bytes_up,
            bytes_down,
        };
        self.sessions.append_event(&self.id, event);
        let response = ResponseContext {
            status: StatusCode::OK.as_u16(),
            body: Bytes::from(format!("up={bytes_up} down={bytes_down}")),
            ..std::mem::take(&mut guard.response)
        };
        let metrics = InspectionMetrics {
            latency_ms: self.started_at.elapsed().as_millis() as u64,
            request_size_bytes: bytes_up as usize,
            response_size_bytes: bytes_down as usize,
            status_code: response.status,
            protocol: response.protocol.clone(),
            ..Default::default()
        };
        self.sessions
            .record_response(self.id.clone(), response, metrics);
    }

    /// The tunnel did not open, or oproxy could not read it.
    pub(crate) fn failed(mut self, status: StatusCode, message: &str) {
        if let Some(guard) = &mut self.guard {
            guard.fail(status, FlowStage::Forwarding, message);
        }
    }
}
