use crate::core::{
    decompression::SentBody,
    engine::{end_of_response, is_live_stream},
    forward::BodyHint,
};
use crate::middleware::{
    BodyObserver, Middleware, MiddlewareAction, RequestContext, ResponseContext, StreamEnd,
    header_value,
};
use crate::session::{BodySizes, RESPONSE_CUT, SharedSessionManager};
use async_trait::async_trait;
use bytes::Bytes;
use std::time::Instant;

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

    fn body_hint(&self, _head: &RequestContext) -> BodyHint {
        BodyHint::PASSING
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
            request: Some(Copy::new(body_limit)),
            request_size: None,
            reply: None,
            response: Copy::new(body_limit),
        }))
    }

    async fn on_request(&self, ctx: &mut RequestContext) -> MiddlewareAction {
        let inspector = std::mem::take(&mut ctx.inspector);
        // Compose, or a breakpoint that held it, may have recorded it already.
        self.session_manager.begin_exchange(ctx);
        if let Some(id) = ctx.session_id.as_ref().filter(|_| !inspector.is_empty()) {
            self.session_manager.update_inspector_data(id, inspector);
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

/// The part of a passing body that the session keeps.
struct Copy {
    kept: Vec<u8>,
    limit: usize,
    /// How much has passed, kept or not.
    size: usize,
}

impl Copy {
    fn new(limit: usize) -> Self {
        Self {
            kept: Vec::new(),
            limit,
            size: 0,
        }
    }

    /// Returns how much of the chunk is kept.
    fn add(&mut self, chunk: &[u8]) -> usize {
        let room = self.limit.saturating_sub(self.kept.len());
        let kept = chunk.len().min(room);
        self.kept.extend_from_slice(&chunk[..kept]);
        self.size += chunk.len();
        kept
    }

    fn is_cut(&self) -> bool {
        self.size > self.kept.len()
    }
}

/// Records an exchange whose bodies pass as they arrive.
struct InspectionObserver {
    session_manager: SharedSessionManager,
    session_id: String,
    /// Until it is recorded.
    request: Option<Copy>,
    request_size: Option<usize>,
    reply: Option<Reply>,
    response: Copy,
}

/// A reply whose body is arriving.
struct Reply {
    head: ResponseContext,
    exchange_started_at: Instant,
    body_started_at: Instant,
    /// Whether people read the body while it arrives, because it may never end.
    is_live: bool,
}

impl InspectionObserver {
    fn record_request(&mut self) {
        // Nothing passes if the engine held the body, and it has recorded that.
        if let Some(copy) = self.request.take().filter(|copy| copy.size > 0) {
            self.request_size = Some(copy.size);
            self.session_manager
                .record_request_body(&self.session_id, copy.kept.into(), copy.size);
        }
    }
}

impl Drop for InspectionObserver {
    fn drop(&mut self) {
        self.record_request();
        if self.reply.is_some() {
            let Copy { size, .. } = self.response;
            self.session_manager.record_arrived_size(
                &self.session_id,
                size,
                self.response.is_cut(),
            );
        }
    }
}

#[async_trait]
impl BodyObserver for InspectionObserver {
    async fn on_request_chunk(&mut self, chunk: Bytes) -> Option<Bytes> {
        if let Some(copy) = &mut self.request {
            copy.add(&chunk);
        }
        Some(chunk)
    }

    async fn on_request_end(&mut self) {
        self.record_request();
    }

    async fn on_response_head(&mut self, res: &ResponseContext, start: Instant) {
        self.session_manager
            .begin_response(&self.session_id, res.clone());
        let mime = header_value(&res.headers, "content-type").unwrap_or_default();
        self.reply = Some(Reply {
            head: res.clone(),
            exchange_started_at: start,
            body_started_at: Instant::now(),
            is_live: is_live_stream(&mime) && !res.headers.contains_key("content-encoding"),
        });
    }

    async fn on_chunk(&mut self, chunk: Bytes) -> Option<Bytes> {
        let kept = self.response.add(&chunk);
        if kept > 0 && self.reply.as_ref().is_some_and(|reply| reply.is_live) {
            self.session_manager
                .append_response_body(&self.session_id, chunk.slice(..kept));
        }
        Some(chunk)
    }

    async fn finish(mut self: Box<Self>, end: &StreamEnd<'_>) {
        let Some(reply) = self.reply.take() else {
            return;
        };
        self.record_request();
        let mut response = reply.head;
        response.trailers = end.trailers.clone();
        response.body_ms = reply.body_started_at.elapsed().as_millis() as u64;
        let outcome = end_of_response(&end.error, response.status, reply.exchange_started_at);
        response.push_flow(outcome);
        let mut size = self.response.size;
        let is_cut = self.response.is_cut();
        response.body = std::mem::take(&mut self.response.kept).into();
        if is_cut {
            response.tags.push(RESPONSE_CUT.to_string());
        } else {
            // People want to read the body; the client got it as the server sent it.
            SentBody::decode(&mut response, self.response.limit);
            size = response.body.len();
        }
        let sizes = BodySizes {
            request: self.request_size,
            response: Some(size),
        };
        self.session_manager.finish_exchange(response, sizes).await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::middleware::{Middleware, MiddlewareAction, RequestContext, ResponseContext};
    use crate::security::ADMIN_TOKEN_HEADER;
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
    async fn on_request_does_not_store_the_admin_token() {
        let sm = Arc::new(SessionManager::new(10_000));
        let mw = InspectionMiddleware::new(sm.clone());
        let mut ctx = req("/test");
        ctx.headers.insert(ADMIN_TOKEN_HEADER, "secret");
        ctx.headers.insert("x-oproxy-destination", "of the client");
        mw.on_request(&mut ctx).await;
        sm.flush().await;
        let ex = sm.get_all_sessions().pop().unwrap();
        assert!(!ex.request.headers.contains_key(ADMIN_TOKEN_HEADER));
        assert!(ex.request.headers.contains_key("x-oproxy-destination"));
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
        sm.flush().await;
        let arriving = sm.get_session(&session_id).unwrap().response.unwrap();
        assert!(
            arriving.body.is_empty(),
            "only live streams show their start"
        );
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
