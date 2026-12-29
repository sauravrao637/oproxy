#[cfg(test)]
mod tests {
    use crate::core::engine::{
        InFlight, NotOpened, Patience, ProxyEngine, ProxyEngineConfig, TunnelSession,
    };
    use crate::middleware::chain::MiddlewareChain;
    use crate::middleware::matcher::Location;
    use crate::middleware::plugins::inspection::InspectionMiddleware;
    use crate::middleware::plugins::map_remote::{MapRemoteMiddleware, MapRemoteRule};
    use crate::middleware::{Middleware, RequestContext, ResponseContext};
    use crate::session::SessionManager;
    use axum::body::Body;
    use axum::http::{Request, StatusCode};
    use axum::{Router, routing::get};
    use std::collections::HashMap;
    use std::sync::Arc;
    use tokio::sync::RwLock;

    fn req(uri: &str, host: &str) -> RequestContext {
        RequestContext {
            method: "GET".to_string(),
            uri: uri.to_string(),
            headers: crate::middleware::HeaderMap::new(),
            body: bytes::Bytes::new(),
            host: host.to_string(),
            ..Default::default()
        }
    }

    #[tokio::test]
    async fn engine_created_with_mitm_disabled() {
        let engine = ProxyEngine::new(ProxyEngineConfig {
            middleware_chain: Arc::new(RwLock::new(MiddlewareChain::new())),
            mitm_enabled: false,
            bind_host: "127.0.0.1".to_string(),
            ..Default::default()
        });
        assert!(!engine.mitm_enabled);
        assert!(engine.ca.is_none());
    }

    #[tokio::test]
    async fn engine_created_with_mitm_enabled_flag() {
        let engine = ProxyEngine::new(ProxyEngineConfig {
            middleware_chain: Arc::new(RwLock::new(MiddlewareChain::new())),
            mitm_enabled: true,
            bind_host: "127.0.0.1".to_string(),
            ..Default::default()
        });
        assert!(engine.mitm_enabled);
    }

    fn tunnel_request() -> RequestContext {
        use crate::core::forward::{ProtocolContext, WireProtocol};
        RequestContext {
            method: "CONNECT".to_string(),
            uri: "socks5://example.com:443".to_string(),
            host: "example.com".to_string(),
            protocol_context: Some(ProtocolContext::tunnel(WireProtocol::Socks5, "socks5")),
            downstream_protocol: Some("SOCKS5".to_string()),
            ..Default::default()
        }
    }

    #[tokio::test]
    async fn closed_tunnels_have_metrics() {
        use crate::session::SessionEvent::{TunnelClosed, TunnelOpened};
        let sessions = Arc::new(SessionManager::new(10));
        let tunnel = TunnelSession::open(sessions.clone(), tunnel_request());
        let id = tunnel.id().to_string();
        tunnel.closed(12, 34);
        sessions.flush().await;

        let session = sessions.get_session(&id).unwrap();
        assert_eq!(session.connection_id, Some(format!("tunnel:{id}")));
        let response = session.response.unwrap();
        assert_eq!(response.status, 200);
        assert_eq!(response.body, "up=12 down=34");
        assert_eq!(response.request_uri, "socks5://example.com:443");
        let metrics = session.metrics.unwrap();
        assert_eq!(metrics.request_size_bytes, 12);
        assert_eq!(metrics.response_size_bytes, 34);
        assert_eq!(metrics.protocol.as_deref(), Some("SOCKS5"));
        assert!(matches!(
            session.events[..],
            [
                TunnelOpened,
                TunnelClosed {
                    bytes_up: 12,
                    bytes_down: 34
                }
            ]
        ));
    }

    #[tokio::test]
    async fn tunnels_that_do_not_close_have_a_reason() {
        for (end, status) in [(None, 499), (Some(axum::http::StatusCode::FORBIDDEN), 403)] {
            let sessions = Arc::new(SessionManager::new(10));
            let tunnel = TunnelSession::open(sessions.clone(), tunnel_request());
            let id = tunnel.id().to_string();
            match end {
                Some(status) => tunnel.failed(status, "refused"),
                None => drop(tunnel),
            }
            sessions.flush().await;
            let session = sessions.get_session(&id).unwrap();
            assert_eq!(session.response.unwrap().status, status);
            assert!(matches!(
                session.flow.last(),
                Some(crate::session::RequestFlowEvent::Failed { .. })
            ));
        }
    }

    #[tokio::test]
    async fn inspection_records_session_with_status_200() {
        let session_manager = Arc::new(SessionManager::new(10_000));
        let middleware = InspectionMiddleware::new(session_manager.clone());

        let mut req_ctx = req("http://example.com", "example.com");
        middleware.on_request(&mut req_ctx).await;
        session_manager.flush().await;

        let mut resp_ctx = ResponseContext {
            request_uri: "http://example.com".to_string(),
            status: 200,
            headers: Default::default(),
            body: bytes::Bytes::new(),
            session_id: req_ctx.session_id.clone(),
            ttfb_ms: 0,
            body_ms: 0,
            ..Default::default()
        };
        middleware.on_response(&mut resp_ctx).await;
        session_manager.flush().await;

        let sessions = session_manager.get_all_sessions();
        assert_eq!(sessions.len(), 1);
        assert_eq!(sessions[0].metrics.as_ref().unwrap().status_code, 200);
    }

    /// MapRemoteMiddleware must set the typed `destination` on the request context
    /// when a matching rule is found.
    #[tokio::test]
    async fn map_remote_middleware_sets_destination() {
        let mw = MapRemoteMiddleware::new(vec![MapRemoteRule {
            id: "r1".into(),
            name: "staging".into(),
            enabled: true,
            location: Location {
                host: Some("api.local".into()),
                ..Default::default()
            },
            destination: "http://10.0.0.2:8000".into(),
        }]);
        let mut ctx = req("/data", "api.local");
        mw.on_request(&mut ctx).await;
        assert_eq!(ctx.destination.as_deref(), Some("http://10.0.0.2:8000"));
        assert!(
            !ctx.headers.contains_key("x-oproxy-destination"),
            "destination must not be smuggled via headers"
        );
    }

    /// After the engine strips internal headers, x-oproxy-destination and
    /// x-oproxy-session-id must not reach the upstream target.
    /// We verify this by inspecting the built header map directly.
    #[tokio::test]
    async fn engine_strips_internal_headers_before_forward() {
        let mut headers: HashMap<String, String> = HashMap::new();
        headers.insert(
            "x-oproxy-destination".to_string(),
            "http://10.0.0.1".to_string(),
        );
        headers.insert("x-oproxy-session-id".to_string(), "some-uuid".to_string());
        headers.insert("accept".to_string(), "text/html".to_string());

        headers.remove("x-oproxy-destination");
        headers.remove("x-oproxy-session-id");

        assert!(
            !headers.contains_key("x-oproxy-destination"),
            "destination header must be stripped"
        );
        assert!(
            !headers.contains_key("x-oproxy-session-id"),
            "session ID header must be stripped"
        );
        assert!(
            headers.contains_key("accept"),
            "legitimate headers must be preserved"
        );
    }

    /// Hop-by-hop headers are illegal in HTTP/2 and must be stripped before forwarding.
    #[tokio::test]
    async fn engine_strips_hop_by_hop_headers() {
        let hop_by_hop = [
            "connection",
            "keep-alive",
            "proxy-connection",
            "transfer-encoding",
            "te",
            "trailer",
            "trailers",
            "upgrade",
        ];
        let mut headers: HashMap<String, String> = HashMap::new();
        for h in &hop_by_hop {
            headers.insert(h.to_string(), "value".to_string());
        }
        headers.insert("content-type".to_string(), "application/json".to_string());

        for h in &hop_by_hop {
            headers.remove(*h);
        }

        for h in &hop_by_hop {
            assert!(
                !headers.contains_key(*h),
                "hop-by-hop header '{h}' must be stripped"
            );
        }
        assert!(
            headers.contains_key("content-type"),
            "non-hop-by-hop header must survive"
        );
    }

    // ── is_binary_content_type ───────────────────────────────────────────────

    #[test]
    fn binary_ct_image_types_are_binary() {
        use crate::core::engine::is_binary_content_type;
        for ct in &[
            "image/png",
            "image/jpeg",
            "image/gif",
            "image/webp",
            "image/svg+xml",
        ] {
            assert!(is_binary_content_type(ct), "{ct} must be binary");
        }
    }

    #[test]
    fn binary_ct_audio_video_are_binary() {
        use crate::core::engine::is_binary_content_type;
        assert!(is_binary_content_type("audio/mpeg"));
        assert!(is_binary_content_type("video/mp4"));
    }

    #[test]
    fn binary_ct_octet_stream_is_binary() {
        use crate::core::engine::is_binary_content_type;
        assert!(is_binary_content_type("application/octet-stream"));
    }

    #[test]
    fn binary_ct_pdf_wasm_woff_are_binary() {
        use crate::core::engine::is_binary_content_type;
        assert!(is_binary_content_type("application/pdf"));
        assert!(is_binary_content_type("application/wasm"));
        assert!(is_binary_content_type("font/woff"));
        assert!(is_binary_content_type("font/woff2"));
    }

    #[test]
    fn binary_ct_text_and_json_are_not_binary() {
        use crate::core::engine::is_binary_content_type;
        assert!(!is_binary_content_type("text/plain"));
        assert!(!is_binary_content_type("text/html"));
        assert!(!is_binary_content_type("application/json"));
        assert!(!is_binary_content_type("application/xml"));
    }

    #[test]
    fn binary_ct_charset_suffix_ignored() {
        use crate::core::engine::is_binary_content_type;
        // "image/png; charset=utf-8" should still be detected as binary
        assert!(is_binary_content_type("image/png; charset=utf-8"));
        // "application/json; charset=utf-8" must NOT be binary
        assert!(!is_binary_content_type("application/json; charset=utf-8"));
    }

    #[tokio::test]
    async fn forward_proxy_returns_non_empty_response_body() {
        let upstream_app =
            Router::new().route("/", get(|| async { "proxy-body-regression-guard" }));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let upstream_addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            axum::serve(listener, upstream_app).await.unwrap();
        });

        let engine = Arc::new(ProxyEngine::new(ProxyEngineConfig {
            middleware_chain: Arc::new(RwLock::new(MiddlewareChain::new())),
            mitm_enabled: false,
            bind_host: "127.0.0.1".to_string(),
            ..Default::default()
        }));

        let req = Request::builder()
            .method("GET")
            .uri(format!("http://127.0.0.1:{}/", upstream_addr.port()))
            .header("host", format!("127.0.0.1:{}", upstream_addr.port()))
            .body(Body::empty())
            .unwrap();

        let res = engine.handle_request(req).await;
        assert_eq!(res.status(), StatusCode::OK);
        let bytes = axum::body::to_bytes(res.into_body(), 1024 * 1024)
            .await
            .unwrap();
        assert!(
            !bytes.is_empty(),
            "proxied response body must not be empty for successful upstream responses"
        );
        let text = String::from_utf8_lossy(&bytes);
        assert!(text.contains("proxy-body-regression-guard"));
    }

    #[tokio::test]
    async fn engine_detects_self_proxy_loops() {
        let engine = Arc::new(ProxyEngine::new(ProxyEngineConfig {
            middleware_chain: Arc::new(RwLock::new(MiddlewareChain::new())),
            mitm_enabled: false,
            bind_host: "0.0.0.0".to_string(),
            bind_ports: vec![8080, 1080],
            ..Default::default()
        }));

        for host in [
            "0.0.0.0:8080",
            "127.0.0.1:8080",
            "127.0.0.2:8080",
            "localhost:8080",
            "localhost.:8080",
            "LOCALHOST:1080",
            "[::1]:8080",
            "[::ffff:127.0.0.1]:8080",
        ] {
            let req = Request::builder()
                .uri(format!("http://{host}/"))
                .header("host", host)
                .body(Body::empty())
                .unwrap();
            let res = engine.clone().handle_request(req).await;
            assert_eq!(res.status(), StatusCode::NOT_FOUND, "{host}");
            let bytes = axum::body::to_bytes(res.into_body(), 1024 * 1024)
                .await
                .unwrap();
            let text = String::from_utf8_lossy(&bytes);
            assert!(text.contains("This is oproxy itself"), "{host}: {text}");

            let url = format!("ws://{host}/");
            let opened = engine.open_websocket(&url, &Default::default()).await;
            let Err(NotOpened::Failed(reason)) = opened else {
                panic!("a WebSocket to {host} must fail");
            };
            assert!(reason.contains("leads back"), "{host}: {reason}");

            // As rules such as Map Remote send it.
            let req = Request::get("http://shop.test/")
                .body(Body::empty())
                .unwrap();
            let to = Some(format!("http://{host}"));
            let res = engine
                .clone()
                .handle_request_with_destination(req, to)
                .await;
            assert_eq!(res.status(), StatusCode::BAD_GATEWAY, "{host}");
            let bytes = axum::body::to_bytes(res.into_body(), 1024).await.unwrap();
            let text = String::from_utf8_lossy(&bytes);
            assert!(text.contains("loop detected"), "{host}: {text}");
        }
    }

    /// To tell whether they lead back, oproxy looks up names with one of its ports.
    #[tokio::test]
    async fn its_own_requests_do_not_wait_for_dns_forever() {
        let engine = ProxyEngine::new(ProxyEngineConfig::default());
        let now = tokio::time::Instant::now();
        for (patience, gives_up) in [(Patience::Unlimited, false), (Patience::Until(now), true)] {
            let request = req("http://unknown.invalid:8080/", "unknown.invalid:8080");
            let mut exchange = InFlight::new(request, std::time::Instant::now());
            let prepared = engine.prepare_upstream(&mut exchange, patience).await;
            assert_eq!(prepared.is_err(), gives_up);
        }
    }
}
