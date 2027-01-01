//! Makes sessions show how every exchange ended.

use super::ProxyEngine;
use crate::middleware::{RequestContext, ResponseContext};
use crate::session::{
    BodySizes, FlowStage, InspectionMetrics, RequestFlowEvent, SharedSessionManager,
};
use axum::http::StatusCode;
use bytes::Bytes;
use std::time::Instant;

impl ProxyEngine {
    pub(super) async fn sessions(&self) -> Option<SharedSessionManager> {
        self.short_circuit_session_manager.read().await.clone()
    }

    /// Whether the engine records replies itself, once rules are done with them.
    pub(super) async fn records(&self) -> bool {
        self.sessions().await.is_some()
    }

    pub(super) async fn record(&self, response: ResponseContext, sizes: BodySizes) {
        if let Some(sessions) = self.sessions().await {
            sessions.finish_exchange(response, sizes).await;
        }
    }
}

/// Records a failure if an exchange is dropped before its end was recorded, for
/// example because the client hung up.
pub(crate) struct TerminalSessionGuard {
    /// `None` once the end is recorded.
    sessions: Option<SharedSessionManager>,
    /// What is known of the reply so far.
    pub(super) response: ResponseContext,
    started_at: Instant,
    /// Set while the body of the reply arrives.
    pub(super) body_started_at: Option<Instant>,
    message: &'static str,
}

/// Something that a guard learns the state of an exchange from.
pub(super) trait Progress {
    fn update(&self, known: &mut ResponseContext);
}

impl Progress for RequestContext {
    fn update(&self, known: &mut ResponseContext) {
        known.flow = self.flow.clone();
    }
}

impl Progress for ResponseContext {
    fn update(&self, known: &mut ResponseContext) {
        known.protocol = self.protocol.clone();
        known.ttfb_ms = self.ttfb_ms;
        known.flow = self.flow.clone();
    }
}

impl TerminalSessionGuard {
    /// Returns nothing if the exchange has no session.
    pub(super) fn new(
        sessions: Option<SharedSessionManager>,
        request: &RequestContext,
        started_at: Instant,
        message: &'static str,
    ) -> Option<Self> {
        request.session_id.as_ref()?;
        Some(Self {
            sessions: Some(sessions?),
            response: ResponseContext {
                request_uri: request.uri.clone(),
                request_host: request.host.clone(),
                request_method: request.method.clone(),
                session_id: request.session_id.clone(),
                protocol_context: request.protocol_context.clone(),
                flow: request.flow.clone(),
                ..Default::default()
            },
            started_at,
            body_started_at: None,
            message,
        })
    }

    pub(super) fn follow(&mut self, progress: &impl Progress) {
        progress.update(&mut self.response);
    }

    pub(crate) fn disarm(&mut self) {
        self.sessions = None;
    }

    pub(super) fn fail(&mut self, status: StatusCode, stage: FlowStage, message: &str) {
        let Some(sessions) = self.sessions.take() else {
            return;
        };
        let mut response = std::mem::take(&mut self.response);
        let id = response.session_id.clone().unwrap_or_default();
        response.status = status.as_u16();
        response.body = Bytes::copy_from_slice(message.as_bytes());
        response.push_flow(RequestFlowEvent::Failed {
            stage,
            message: message.to_string(),
        });
        let metrics = InspectionMetrics {
            latency_ms: self.started_at.elapsed().as_millis() as u64,
            status_code: response.status,
            ttfb_ms: response.ttfb_ms,
            body_ms: (self.body_started_at).map_or(0, |start| start.elapsed().as_millis() as u64),
            protocol: response.protocol.clone(),
            ..Default::default()
        };
        sessions.record_failure(id, response, metrics);
    }
}

impl Drop for TerminalSessionGuard {
    fn drop(&mut self) {
        if std::thread::panicking() {
            let message = "oproxy failed on this request because of an internal error.";
            let status = StatusCode::INTERNAL_SERVER_ERROR;
            self.fail(status, FlowStage::Forwarding, message);
        } else {
            // Logs commonly use this status for clients that hang up.
            let status = StatusCode::from_u16(499).expect("a valid status");
            self.fail(status, FlowStage::Forwarding, self.message);
        }
    }
}

/// The last entry of a session's flow: how its response ended.
pub(crate) fn end_of_response(
    failure: &Option<impl std::fmt::Display>,
    status: u16,
    start: Instant,
) -> RequestFlowEvent {
    match failure {
        Some(error) => RequestFlowEvent::Failed {
            stage: FlowStage::Forwarding,
            message: format!("The upstream response broke off: {error}"),
        },
        None => RequestFlowEvent::Completed {
            status,
            latency_ms: start.elapsed().as_millis() as u64,
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::forward::{ApplicationProtocol, BodyMode, ProtocolContext, WireProtocol};
    use crate::session::{ExchangeRecorder, SessionManager};
    use axum::http::Version;
    use std::sync::Arc;

    #[tokio::test]
    async fn terminal_guard_records_cancelled_terminal_response_for_protocol_contexts() {
        let cases = [
            (
                "http1",
                "GET",
                ProtocolContext::http(
                    Version::HTTP_11,
                    "http",
                    ApplicationProtocol::Http,
                    BodyMode::Full,
                ),
            ),
            (
                "grpc-h2",
                "POST",
                ProtocolContext::http(
                    Version::HTTP_2,
                    "https",
                    ApplicationProtocol::Grpc,
                    BodyMode::StreamMessages,
                ),
            ),
            (
                "http3",
                "GET",
                ProtocolContext::http(
                    Version::HTTP_3,
                    "https",
                    ApplicationProtocol::Http,
                    BodyMode::Full,
                ),
            ),
            ("websocket", "GET", ProtocolContext::websocket("ws")),
            (
                "socks5",
                "CONNECT",
                ProtocolContext::tunnel(WireProtocol::Socks5, "socks5"),
            ),
        ];

        for (name, method, context) in cases {
            let session_manager = Arc::new(SessionManager::new(10_000));
            let id = format!("cancelled-{name}");
            let mut request = RequestContext {
                method: method.to_string(),
                uri: format!("{}://example.test/{name}", context.scheme),
                host: "example.test".to_string(),
                protocol_context: Some(context.clone()),
                downstream_protocol: Some(context.downstream.label().to_string()),
                ..Default::default()
            };
            request.push_flow(RequestFlowEvent::RequestReceived {
                method: method.to_string(),
                host: "example.test".to_string(),
                path: request.uri.clone(),
            });
            session_manager.record_request(id.clone(), request.clone());
            session_manager.flush().await;

            request.session_id = Some(id.clone());
            let mut guard = TerminalSessionGuard::new(
                Some(session_manager.clone()),
                &request,
                Instant::now(),
                "cancelled by test",
            )
            .unwrap();
            guard.response.protocol = Some(context.downstream.label().to_string());
            drop(guard);
            session_manager.flush().await;

            let session = session_manager.get_session(&id).expect("session");
            let response = session.response.expect("terminal response");
            assert_eq!(response.status, 499, "{name}");
            assert_eq!(response.protocol_context.as_ref(), Some(&context), "{name}");
            assert!(matches!(
                session.flow.last(),
                Some(RequestFlowEvent::Failed {
                    stage: FlowStage::Forwarding,
                    message
                }) if message == "cancelled by test"
            ));
            assert_eq!(
                session.metrics.and_then(|metrics| metrics.protocol),
                Some(context.downstream.label().to_string()),
                "{name}"
            );
        }
    }

    #[tokio::test]
    async fn streamed_response_waits_for_queued_request() {
        let sessions: SharedSessionManager = Arc::new(SessionManager::new(10));
        let engine = ProxyEngine::new(super::super::ProxyEngineConfig::default());
        engine
            .set_short_circuit_session_manager(sessions.clone())
            .await;

        // No flush: the request is still queued when the response is recorded.
        sessions.record_request("fast".to_string(), RequestContext::default());
        assert!(sessions.get_session("fast").is_none());
        let response = ResponseContext {
            status: 200,
            session_id: Some("fast".to_string()),
            tags: vec!["response-cut".to_string()],
            ..Default::default()
        };
        let sizes = BodySizes {
            response: Some(42),
            ..Default::default()
        };
        engine.record(response, sizes).await;
        sessions.flush().await;

        let session = sessions.get_session("fast").unwrap();
        let metrics = session.metrics.expect("metrics must be recorded");
        assert_eq!(metrics.response_size_bytes, 42);
        assert_eq!(session.tags, ["response-cut"]);
    }

    /// The chunks are still on their way to the session when the client leaves.
    #[tokio::test]
    async fn a_reply_that_breaks_off_keeps_what_arrived() {
        let a_second = std::time::Duration::from_secs(1);
        for chunks in [&[][..], &["one ", "two"]] {
            let sessions = Arc::new(SessionManager::new(10));
            let mut request = RequestContext::default();
            sessions.begin_exchange(&mut request);
            let guard = TerminalSessionGuard::new(
                Some(sessions.clone()),
                &request,
                Instant::now() - a_second,
                "The client left.",
            );
            let id = request.session_id.unwrap();
            let head = ResponseContext {
                headers: [("x-reply".to_string(), "yes".to_string())]
                    .into_iter()
                    .collect(),
                ..Default::default()
            };
            sessions.begin_response(&id, head);
            for chunk in chunks {
                sessions.append_response_body(&id, Bytes::from_static(chunk.as_bytes()));
            }
            drop(guard);
            sessions.flush().await;

            let session = sessions.get_session(&id).unwrap();
            let response = session.response.unwrap();
            assert_eq!(response.status, 499);
            assert_eq!(response.headers.get("x-reply").unwrap(), "yes");
            assert_eq!(response.body, chunks.concat());
            let metrics = session.metrics.unwrap();
            assert_eq!(metrics.response_size_bytes, response.body.len());
            assert!(metrics.latency_ms >= 1_000, "{}", metrics.latency_ms);
        }
    }
}
