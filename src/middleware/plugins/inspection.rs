use crate::core::{decompression::SentBody, engine::end_of_response};
use crate::middleware::{
    BodyObserver, Middleware, MiddlewareAction, RequestContext, ResponseContext, StreamEnd, is_grpc,
};
use crate::session::{BodySizes, SharedSessionManager};
use async_trait::async_trait;
use bytes::Bytes;
use uuid::Uuid;

pub struct InspectionMiddleware {
    session_manager: SharedSessionManager,
    label: &'static str,
    observes: bool,
}

impl InspectionMiddleware {
    pub fn new(session_manager: SharedSessionManager) -> Self {
        Self {
            session_manager,
            label: "InspectionMiddleware",
            observes: true,
        }
    }

    /// Second-pass instance that records responses from short-circuit middlewares
    /// (MapLocal, Mock, Lua). Shown as a distinct entry in /admin/plugins.
    pub fn new_response_pass(session_manager: SharedSessionManager) -> Self {
        Self {
            session_manager,
            label: "InspectionMiddleware:response-pass",
            observes: false,
        }
    }
}

#[async_trait]
impl Middleware for InspectionMiddleware {
    fn name(&self) -> &str {
        self.label
    }

    fn body_hint(&self, _head: &RequestContext) -> crate::core::forward::BodyHint {
        crate::core::forward::BodyHint::StreamingInspect {
            granularity: crate::core::forward::Granularity::Bytes,
        }
    }

    fn stream_observer(
        &self,
        req: &RequestContext,
        body_limit: usize,
    ) -> Option<Box<dyn BodyObserver>> {
        if req.skip_recording || !self.observes {
            return None;
        }
        let session_id = req.session_id.clone()?;
        Some(Box::new(InspectionObserver {
            session_manager: self.session_manager.clone(),
            session_id,
            res_ctx: None,
            start: None,
            byte_count: 0,
            retained: Vec::new(),
            request: Vec::new(),
            request_byte_count: 0,
            body_limit,
        }))
    }

    async fn on_request(&self, ctx: &mut RequestContext) -> MiddlewareAction {
        if let Some(id) = &ctx.session_id {
            // Already recorded, by Compose or when a breakpoint held it.
            if !ctx.inspector.is_empty() {
                let inspector = std::mem::take(&mut ctx.inspector);
                self.session_manager.update_inspector_data(id, inspector);
            }
            return MiddlewareAction::Continue;
        }

        // CaptureFilterMiddleware signals "don't record this host" via a typed flag.
        if ctx.skip_recording {
            return MiddlewareAction::Continue;
        }

        // Inspector data is populated by the upstream inspector middlewares into the
        // typed `ctx.inspector` side-channel.
        let inspector = std::mem::take(&mut ctx.inspector);

        let id = Uuid::new_v4().to_string();
        ctx.session_id = Some(id.clone());

        let mut recorded = ctx.clone();
        strip_internal_headers(&mut recorded.headers);
        self.session_manager.record_request(id.clone(), recorded);
        let _ = ctx.take_flow();

        if !inspector.is_empty() {
            self.session_manager.update_inspector_data(&id, inspector);
        }

        MiddlewareAction::Continue
    }

    async fn on_response(&self, ctx: &mut ResponseContext) -> MiddlewareAction {
        // Some engine paths defer recording until the true terminal point:
        // streamed responses need the body byte count, and buffered proxied
        // responses need response middleware plus the final Completed event.
        if ctx.response_body_observer_pending || ctx.terminal_recording_pending {
            return MiddlewareAction::Continue;
        }
        self.session_manager
            .finish_exchange(ctx.clone(), BodySizes::default())
            .await;
        MiddlewareAction::Continue
    }
}

/// Per-stream observer that records an exchange after the response body has
/// been fully streamed. Created by [`InspectionMiddleware::stream_observer`].
struct InspectionObserver {
    session_manager: SharedSessionManager,
    session_id: String,
    /// Set in `on_response_head` once the upstream response head is available.
    res_ctx: Option<ResponseContext>,
    start: Option<std::time::Instant>,
    byte_count: u64,
    /// Body bytes retained so far for the session record. Bounded by
    /// `body_limit`; the client still receives every byte
    /// regardless (this only caps what's kept in memory for the log).
    retained: Vec<u8>,
    /// The same for the request, saved when the exchange ends for any reason.
    request: Vec<u8>,
    request_byte_count: u64,
    body_limit: usize,
}

fn retain(kept: &mut Vec<u8>, chunk: &[u8], limit: usize) {
    let room = limit.saturating_sub(kept.len());
    kept.extend_from_slice(&chunk[..chunk.len().min(room)]);
}

impl Drop for InspectionObserver {
    fn drop(&mut self) {
        let body = std::mem::take(&mut self.request);
        if !body.is_empty() {
            self.session_manager
                .record_request_body(&self.session_id, body.into());
        }
    }
}

#[async_trait]
impl BodyObserver for InspectionObserver {
    async fn on_request_chunk(&mut self, chunk: Bytes) -> Option<Bytes> {
        self.request_byte_count += chunk.len() as u64;
        retain(&mut self.request, &chunk, self.body_limit);
        Some(chunk)
    }

    async fn on_response_head(&mut self, res: &ResponseContext, start: std::time::Instant) {
        self.res_ctx = Some(res.clone());
        self.start = Some(start);
    }

    async fn on_chunk(&mut self, chunk: Bytes) -> Option<Bytes> {
        self.byte_count += chunk.len() as u64;
        retain(&mut self.retained, &chunk, self.body_limit);
        Some(chunk)
    }

    async fn finish(mut self: Box<Self>, end: &StreamEnd<'_>) {
        let Some(mut res_ctx) = self.res_ctx.take() else {
            return;
        };
        let start = self.start.unwrap_or_else(std::time::Instant::now);
        let elapsed_ms = start.elapsed().as_millis() as u64;
        res_ctx.body_ms = elapsed_ms.saturating_sub(res_ctx.ttfb_ms);
        res_ctx.body = Bytes::from(std::mem::take(&mut self.retained));
        res_ctx.push_flow(end_of_response(&end.error, res_ctx.status, start));
        let request_seen = self.request_byte_count as usize;
        let response_seen = self.byte_count as usize;
        let mut response_size = response_seen;
        if response_seen == res_ctx.body.len() {
            // The tag warns that the capture is partial and that rules could not act
            // on it. Neither holds for a complete gRPC call.
            if is_grpc(&res_ctx.headers) && request_seen == self.request.len() {
                res_ctx.tags.retain(|tag| tag != "streamed");
            }
            // People want to read the body; the client got it as the server sent it.
            SentBody::decode(&mut res_ctx, self.body_limit);
            response_size = res_ctx.body.len();
        }
        let sizes = BodySizes {
            // Otherwise the engine held the body, and has recorded it.
            request: (request_seen > 0).then_some(request_seen),
            response: Some(response_size),
        };
        self.session_manager.finish_exchange(res_ctx, sizes).await;
    }
}

/// Internal engine headers that must never appear in session recordings.
/// Only THESE specific names are stripped. User-defined rewrite rules that
/// inject headers with `x-oproxy-*` names are preserved so users can verify
/// the injected values in the session detail panel.
const INTERNAL_HEADERS: &[&str] = &[
    "x-oproxy-session-id",
    "x-oproxy-destination",
    "x-oproxy-mock-response",
    "x-oproxy-tags",
    "x-oproxy-grpc-direction",
    "x-oproxy-grpc-compressed",
    "x-oproxy-frame-direction",
    "x-oproxy-frame-opcode",
    "x-oproxy-admin-token",
];

pub(crate) fn strip_internal_headers(headers: &mut crate::middleware::HeaderMap) {
    headers.retain(|name, _| {
        let name = name.trim().to_ascii_lowercase();
        !INTERNAL_HEADERS.contains(&name.as_str())
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::middleware::{Middleware, MiddlewareAction, RequestContext, ResponseContext};
    use crate::session::SessionManager;
    use std::sync::Arc;

    fn req(uri: &str) -> RequestContext {
        RequestContext {
            method: "GET".to_string(),
            uri: uri.to_string(),
            headers: crate::middleware::HeaderMap::new(),
            body: bytes::Bytes::from_static(b"body12345"),
            host: "localhost".to_string(),
            ..Default::default()
        }
    }

    fn res(uri: &str, status: u16, body: &str) -> ResponseContext {
        ResponseContext {
            status,
            headers: crate::middleware::HeaderMap::new(),
            body: bytes::Bytes::from(body.to_string()),
            request_uri: uri.to_string(),
            ..Default::default()
        }
    }

    #[tokio::test]
    async fn on_request_records_session() {
        let sm = Arc::new(SessionManager::new(10_000));
        let mw = InspectionMiddleware::new(sm.clone());
        let mut ctx = req("/test");
        mw.on_request(&mut ctx).await;
        sm.flush().await;
        assert_eq!(sm.get_all_sessions().len(), 1);
    }

    #[tokio::test]
    async fn on_request_does_not_store_internal_proxy_headers() {
        let sm = Arc::new(SessionManager::new(10_000));
        let mw = InspectionMiddleware::new(sm.clone());
        let mut ctx = req("/test");
        ctx.headers.insert(
            "x-oproxy-destination".to_string(),
            "https://example.com".to_string(),
        );
        mw.on_request(&mut ctx).await;
        sm.flush().await;
        let ex = sm.get_all_sessions().pop().unwrap();
        assert!(!ex.request.headers.contains_key("x-oproxy-session-id"));
        assert!(!ex.request.headers.contains_key("x-oproxy-destination"));
    }

    #[tokio::test]
    async fn on_request_assigns_session_id() {
        let sm = Arc::new(SessionManager::new(10_000));
        let mw = InspectionMiddleware::new(sm.clone());
        let mut ctx = req("/test");
        mw.on_request(&mut ctx).await;
        assert!(
            ctx.session_id.is_some(),
            "session ID must be assigned on the context"
        );
        assert!(
            !ctx.headers.contains_key("x-oproxy-session-id"),
            "session ID must not leak into forwarded headers"
        );
    }

    #[tokio::test]
    async fn on_request_returns_continue() {
        let sm = Arc::new(SessionManager::new(10_000));
        let mw = InspectionMiddleware::new(sm.clone());
        let mut ctx = req("/test");
        assert_eq!(mw.on_request(&mut ctx).await, MiddlewareAction::Continue);
    }

    // No flush between request and response: on the single-threaded test
    // runtime the writer has not run yet, which is the race a fast upstream
    // hits in production.
    #[tokio::test]
    async fn on_response_waits_for_queued_request() {
        let sm = Arc::new(SessionManager::new(10_000));
        let mw = InspectionMiddleware::new(sm.clone());
        let mut rq = req("/fast");
        mw.on_request(&mut rq).await;
        let id = rq.session_id.clone().unwrap();
        assert!(
            sm.get_session(&id).is_none(),
            "request must still be queued"
        );

        let mut rs = res("/fast", 200, "resp-body");
        rs.session_id = Some(id.clone());
        mw.on_response(&mut rs).await;
        sm.flush().await;

        let session = sm.get_session(&id).unwrap();
        assert!(session.response.is_some(), "response must not be dropped");
        assert!(session.metrics.is_some(), "metrics must be recorded");
    }

    #[tokio::test]
    async fn on_response_records_metrics_with_correct_status() {
        let sm = Arc::new(SessionManager::new(10_000));
        let mw = InspectionMiddleware::new(sm.clone());
        let mut rq = req("/check");
        mw.on_request(&mut rq).await;
        sm.flush().await;
        let mut rs = res("/check", 201, "resp-body");
        rs.session_id = rq.session_id.clone();
        mw.on_response(&mut rs).await;
        sm.flush().await;
        let sessions = sm.get_all_sessions();
        let m = sessions[0]
            .metrics
            .as_ref()
            .expect("metrics must be recorded");
        assert_eq!(m.status_code, 201);
    }

    #[tokio::test]
    async fn on_response_records_body_sizes() {
        let sm = Arc::new(SessionManager::new(10_000));
        let mw = InspectionMiddleware::new(sm.clone());
        let mut rq = req("/sizes");
        mw.on_request(&mut rq).await;
        sm.flush().await;
        let mut rs = res("/sizes", 200, "response-payload");
        rs.session_id = rq.session_id.clone();
        mw.on_response(&mut rs).await;
        sm.flush().await;
        let sessions = sm.get_all_sessions();
        let m = sessions[0].metrics.as_ref().unwrap();
        assert_eq!(m.request_size_bytes, "body12345".len());
        assert_eq!(m.response_size_bytes, "response-payload".len());
    }

    #[tokio::test]
    async fn on_response_records_binary_byte_size_instead_of_base64_len() {
        let sm = Arc::new(SessionManager::new(10_000));
        let mw = InspectionMiddleware::new(sm.clone());
        let mut rq = req("/binary");
        mw.on_request(&mut rq).await;
        sm.flush().await;
        let mut rs = res("/binary", 200, "");
        rs.session_id = rq.session_id.clone();
        rs.body = bytes::Bytes::from_static(&[1, 2, 3, 4]);
        mw.on_response(&mut rs).await;
        sm.flush().await;
        let sessions = sm.get_all_sessions();
        let m = sessions[0].metrics.as_ref().unwrap();
        assert_eq!(m.response_size_bytes, 4);
    }

    #[tokio::test]
    async fn on_response_records_streamed_content_length_when_body_not_retained() {
        let sm = Arc::new(SessionManager::new(10_000));
        let mw = InspectionMiddleware::new(sm.clone());
        let mut rq = req("/large");
        mw.on_request(&mut rq).await;
        sm.flush().await;
        let mut rs = res("/large", 200, "");
        rs.session_id = rq.session_id.clone();
        rs.headers
            .insert("Content-Length".to_string(), "614400".to_string());
        mw.on_response(&mut rs).await;
        sm.flush().await;
        let sessions = sm.get_all_sessions();
        let m = sessions[0].metrics.as_ref().unwrap();
        assert_eq!(m.response_size_bytes, 614400);
    }

    #[tokio::test]
    async fn on_response_applies_internal_tags_without_leaking_header() {
        let sm = Arc::new(SessionManager::new(10_000));
        let mw = InspectionMiddleware::new(sm.clone());
        let mut rq = req("/mocked");
        mw.on_request(&mut rq).await;
        sm.flush().await;
        let session_id = rq.session_id.clone().unwrap();
        let mut rs = res("/mocked", 200, "ok");
        rs.session_id = Some(session_id.clone());
        rs.tags = vec!["mock".to_string(), "replay".to_string()];

        mw.on_response(&mut rs).await;
        sm.flush().await;

        let ex = sm.get_session(&session_id).unwrap();
        assert_eq!(ex.tags, vec!["mock".to_string(), "replay".to_string()]);
    }

    #[tokio::test]
    async fn on_response_returns_continue() {
        let sm = Arc::new(SessionManager::new(10_000));
        let mw = InspectionMiddleware::new(sm.clone());
        let mut rq = req("/test");
        mw.on_request(&mut rq).await;
        sm.flush().await;
        let mut rs = res("/test", 200, "");
        assert_eq!(mw.on_response(&mut rs).await, MiddlewareAction::Continue);
    }

    #[tokio::test]
    async fn skip_recording_flag_prevents_session_creation() {
        let sm = Arc::new(SessionManager::new(10_000));
        let mw = InspectionMiddleware::new(sm.clone());
        let mut ctx = req("/filtered");
        ctx.skip_recording = true;
        let action = mw.on_request(&mut ctx).await;
        sm.flush().await;
        assert_eq!(action, MiddlewareAction::Continue);
        assert!(
            sm.get_all_sessions().is_empty(),
            "filtered host must not be recorded"
        );
    }

    #[tokio::test]
    async fn stream_observer_records_correct_byte_count() {
        let sm = Arc::new(SessionManager::new(10_000));
        let mw = InspectionMiddleware::new(sm.clone());

        // Simulate on_request recording the session and setting a session_id.
        let mut rq = req("/stream");
        mw.on_request(&mut rq).await;
        sm.flush().await;
        let session_id = rq.session_id.clone().unwrap();

        // Simulate the response head arriving (no body yet).
        let mut rs = ResponseContext {
            status: 200,
            headers: crate::middleware::HeaderMap::new(),
            request_uri: "/stream".to_string(),
            session_id: rq.session_id.clone(),
            response_body_observer_pending: true,
            ..Default::default()
        };

        // on_response must skip recording because the observer is pending.
        mw.on_response(&mut rs).await;
        sm.flush().await;
        assert!(
            sm.get_session(&session_id).unwrap().response.is_none(),
            "on_response must not record when observer is pending"
        );

        let start = std::time::Instant::now();
        let mut obs = mw
            .stream_observer(&rq, usize::MAX)
            .expect("stream_observer must return Some");
        obs.on_response_head(&rs, start).await;
        let chunk1 = bytes::Bytes::from_static(b"hello ");
        let chunk2 = bytes::Bytes::from_static(b"world");
        assert_eq!(obs.on_chunk(chunk1.clone()).await, Some(chunk1));
        assert_eq!(obs.on_chunk(chunk2.clone()).await, Some(chunk2));
        obs.finish(&StreamEnd {
            trailers: &crate::middleware::HeaderMap::new(),
            error: None,
        })
        .await;
        sm.flush().await;

        let ex = sm.get_session(&session_id).unwrap();
        let m = ex.metrics.as_ref().expect("metrics must be recorded");
        assert_eq!(m.status_code, 200);
        assert_eq!(m.response_size_bytes, 11, "must count bytes across chunks");
    }

    #[tokio::test]
    async fn on_response_with_no_prior_request_is_safe() {
        let sm = Arc::new(SessionManager::new(10_000));
        let mw = InspectionMiddleware::new(sm.clone());
        let mut rs = res("/orphan", 200, "body");
        // Must not panic, sessions store must remain empty
        let action = mw.on_response(&mut rs).await;
        sm.flush().await;
        assert_eq!(action, MiddlewareAction::Continue);
        assert!(sm.get_all_sessions().is_empty());
    }
}
