//! Sessions of SOCKS5 tunnels, whose traffic oproxy does not read.

use super::{ProxyEngine, TerminalSessionGuard};
use crate::core::forward::{ProtocolContext, WireProtocol};
use crate::middleware::{HeaderMap, RequestContext, ResponseContext};
use crate::session::{InspectionMetrics, SessionEvent, SessionSource};
use bytes::Bytes;
use std::time::Instant;

impl ProxyEngine {
    pub(crate) async fn record_socks5_tunnel_opened(
        &self,
        host: &str,
        port: u16,
    ) -> Option<String> {
        let session_manager = self.sessions().await?;
        let id = uuid::Uuid::new_v4().to_string();
        let uri = format!("socks5://{host}:{port}");
        let connection_id = format!("socks5:{id}");
        let request = RequestContext {
            method: "CONNECT".to_string(),
            uri,
            host: host.to_string(),
            protocol_context: Some(
                ProtocolContext::socks5_tunnel()
                    .with_identity(Some(connection_id.clone()), Some(1)),
            ),
            downstream_protocol: Some(WireProtocol::Socks5.label().to_string()),
            connection_id: Some(connection_id),
            stream_id: Some(1),
            ..Default::default()
        };
        session_manager.record_request_with_source(id.clone(), request, SessionSource::Proxy);
        session_manager.append_event(&id, SessionEvent::TunnelOpened);
        Some(id)
    }

    pub(crate) async fn record_socks5_tunnel_closed(
        &self,
        session_id: &str,
        bytes_up: u64,
        bytes_down: u64,
    ) {
        let Some(session_manager) = self.sessions().await else {
            return;
        };
        session_manager.flush().await;
        let Some(session) = session_manager.get_session(session_id) else {
            return;
        };
        session_manager.append_event(
            session_id,
            SessionEvent::TunnelClosed {
                bytes_up,
                bytes_down,
            },
        );
        let body = Bytes::from(format!("up={bytes_up} down={bytes_down}"));
        let response = ResponseContext {
            status: 200,
            headers: HeaderMap::new(),
            body: body.clone(),
            request_uri: session.request.uri.clone(),
            session_id: Some(session_id.to_string()),
            request_host: session.request.host.clone(),
            request_method: session.request.method.clone(),
            protocol: Some(WireProtocol::Socks5.label().to_string()),
            protocol_context: session.protocol_context.clone(),
            ..Default::default()
        };
        let metrics = InspectionMetrics {
            latency_ms: (chrono::Utc::now() - session.timestamp)
                .num_milliseconds()
                .max(0) as u64,
            request_size_bytes: bytes_up as usize,
            response_size_bytes: bytes_down as usize,
            status_code: 200,
            protocol: Some(WireProtocol::Socks5.label().to_string()),
            ..Default::default()
        };
        session_manager.record_response(session_id.to_string(), response, metrics);
    }

    pub(crate) async fn terminal_guard_for_socks5_tunnel(
        &self,
        session_id: &str,
    ) -> Option<TerminalSessionGuard> {
        let session_manager = self.sessions().await?;
        session_manager.flush().await;
        let session = session_manager.get_session(session_id)?;
        let request = RequestContext {
            session_id: Some(session_id.to_string()),
            protocol_context: session.protocol_context,
            flow: session.flow,
            ..session.request
        };
        let mut guard = TerminalSessionGuard::new(
            Some(session_manager),
            &request,
            Instant::now(),
            "SOCKS5 tunnel closed before oproxy recorded tunnel completion.",
        )?;
        guard.response.protocol = Some(WireProtocol::Socks5.label().to_string());
        Some(guard)
    }

    pub(crate) async fn record_socks5_mock_served(
        &self,
        host: &str,
        port: u16,
        rule_id: String,
        behavior: String,
    ) {
        let Some(session_manager) = self.sessions().await else {
            return;
        };
        let id = uuid::Uuid::new_v4().to_string();
        let request = RequestContext {
            method: "CONNECT".to_string(),
            uri: format!("socks5://{host}:{port}"),
            host: host.to_string(),
            protocol_context: Some(ProtocolContext::socks5_tunnel()),
            downstream_protocol: Some(WireProtocol::Socks5.label().to_string()),
            ..Default::default()
        };
        session_manager.record_request_with_source(id.clone(), request, SessionSource::Proxy);
        session_manager.append_event(&id, SessionEvent::MockServed { rule_id, behavior });
    }
}
