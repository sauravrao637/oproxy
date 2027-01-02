#[cfg(test)]
mod tests {
    use crate::core::engine::{ProxyEngine, ProxyEngineConfig};
    use crate::middleware::chain::MiddlewareChain;
    use crate::middleware::matcher::Location;
    use crate::middleware::plugins::capture_filter::{
        CaptureFilterConfig, CaptureFilterMiddleware, FilterMode,
    };
    use crate::middleware::plugins::inspection::InspectionMiddleware;
    use crate::middleware::plugins::map_remote::MapRemoteMiddleware;
    use crate::middleware::plugins::rules::{
        AppliesTo, RewriteAction, RewriteRuleSet, UnifiedRewriteMiddleware,
    };
    use crate::session::{SessionManager, SharedSessionManager};
    use axum::Router;
    use axum::body::Body;
    use axum::http::{Request, StatusCode};
    use std::sync::Arc;
    use tokio::sync::RwLock;
    use tower::ServiceExt;

    fn engine_with_capture_filter(
        session_manager: SharedSessionManager,
        mode: FilterMode,
        hosts: &[&str],
    ) -> Arc<ProxyEngine> {
        let mut chain = MiddlewareChain::new();
        let capture_filter = Arc::new(RwLock::new(CaptureFilterConfig {
            mode,
            hosts: hosts.iter().map(|s| s.to_string()).collect(),
        }));
        chain.add_middleware(Arc::new(CaptureFilterMiddleware::new(capture_filter)));
        chain.add_middleware(Arc::new(InspectionMiddleware::new(session_manager)));

        Arc::new(ProxyEngine::new(ProxyEngineConfig {
            middleware_chain: Arc::new(RwLock::new(chain)),
            mitm_enabled: false,
            bind_host: "127.0.0.1".to_string(),
            ..Default::default()
        }))
    }

    struct FullBodyRecordingMiddleware {
        session_manager: SharedSessionManager,
    }

    #[async_trait::async_trait]
    impl crate::middleware::Middleware for FullBodyRecordingMiddleware {
        fn name(&self) -> &str {
            "full-body-recording-test"
        }

        async fn on_request(
            &self,
            ctx: &mut crate::middleware::RequestContext,
        ) -> crate::middleware::MiddlewareAction {
            if ctx.session_id.is_none() {
                let id = uuid::Uuid::new_v4().to_string();
                ctx.session_id = Some(id.clone());
                self.session_manager.record_request(id, ctx.clone());
                let _ = ctx.take_flow();
            }
            crate::middleware::MiddlewareAction::Continue
        }

        async fn on_response(
            &self,
            ctx: &mut crate::middleware::ResponseContext,
        ) -> crate::middleware::MiddlewareAction {
            if ctx.response_body_observer_pending {
                return crate::middleware::MiddlewareAction::Continue;
            }
            if let Some(id) = ctx.session_id.clone() {
                let metrics = crate::session::InspectionMetrics {
                    response_size_bytes: ctx.body.len(),
                    status_code: ctx.status,
                    ttfb_ms: ctx.ttfb_ms,
                    body_ms: ctx.body_ms,
                    ..Default::default()
                };
                self.session_manager
                    .record_response(id, ctx.clone(), metrics);
            }
            crate::middleware::MiddlewareAction::Continue
        }
    }

    async fn engine_with_full_body_recorder(
        session_manager: SharedSessionManager,
    ) -> Arc<ProxyEngine> {
        let mut chain = MiddlewareChain::new();
        chain.add_middleware(Arc::new(FullBodyRecordingMiddleware {
            session_manager: session_manager.clone(),
        }));
        let engine = Arc::new(ProxyEngine::new(ProxyEngineConfig {
            middleware_chain: Arc::new(RwLock::new(chain)),
            mitm_enabled: false,
            bind_host: "127.0.0.1".to_string(),
            ..Default::default()
        }));
        engine
            .set_short_circuit_session_manager(session_manager)
            .await;
        engine
    }

    async fn engine_with_inspection(session_manager: SharedSessionManager) -> Arc<ProxyEngine> {
        let mut chain = MiddlewareChain::new();
        chain.add_middleware(Arc::new(InspectionMiddleware::new(session_manager.clone())));
        let engine = Arc::new(ProxyEngine::new(ProxyEngineConfig {
            middleware_chain: Arc::new(RwLock::new(chain)),
            mitm_enabled: false,
            bind_host: "127.0.0.1".to_string(),
            ..Default::default()
        }));
        engine
            .set_short_circuit_session_manager(session_manager)
            .await;
        engine
    }

    async fn engine_with_rewrite_and_inspection(
        session_manager: SharedSessionManager,
        rules: Vec<RewriteRuleSet>,
        max_body_bytes: usize,
    ) -> Arc<ProxyEngine> {
        let mut chain = MiddlewareChain::new();
        chain.add_middleware(Arc::new(UnifiedRewriteMiddleware::new(rules)));
        chain.add_middleware(Arc::new(InspectionMiddleware::new(session_manager.clone())));
        let engine = Arc::new(ProxyEngine::new(ProxyEngineConfig {
            middleware_chain: Arc::new(RwLock::new(chain)),
            mitm_enabled: false,
            bind_host: "127.0.0.1".to_string(),
            max_body_bytes,
            ..Default::default()
        }));
        engine
            .set_short_circuit_session_manager(session_manager)
            .await;
        engine
    }

    async fn request_unreachable_loopback(engine: Arc<ProxyEngine>, path: &str) -> StatusCode {
        let app = Router::new().fallback(move |req| {
            let engine = engine.clone();
            async move { engine.handle_request(req).await }
        });

        app.oneshot(
            Request::builder()
                .method("GET")
                .uri(format!("http://127.0.0.1:19177{path}"))
                // Port 19177 is very unlikely to have anything listening
                .header("host", "127.0.0.1:19177")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap()
        .status()
    }

    /// Proxy engine with an empty middleware chain forwards to the host in the Host header.
    /// We use a loopback address on a port that is not listening so the connection is
    /// refused immediately (no network dependency, fully deterministic).
    #[tokio::test]
    async fn test_proxy_unreachable_host_returns_bad_gateway() {
        let middleware_chain = Arc::new(RwLock::new(MiddlewareChain::new()));
        let engine = Arc::new(ProxyEngine::new(ProxyEngineConfig {
            middleware_chain,
            mitm_enabled: false,
            bind_host: "127.0.0.1".to_string(),
            ..Default::default()
        }));

        let app = Router::new().fallback(move |req| {
            let engine = engine.clone();
            async move { engine.handle_request(req).await }
        });

        let response = app
            .oneshot(
                Request::builder()
                    .method("GET")
                    .uri("http://127.0.0.1:19177/")
                    // Port 19177 is very unlikely to have anything listening
                    .header("host", "127.0.0.1:19177")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();

        assert_eq!(response.status(), StatusCode::BAD_GATEWAY);

        // A refused loopback connection must produce a specific client-facing cause.
        let body = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        let body = String::from_utf8_lossy(&body);
        assert!(
            body.to_ascii_lowercase().contains("refused"),
            "expected an actionable connect-refused message, got: {body}"
        );
    }

    /// When MapRemoteMiddleware is present with no matching rules,
    /// the engine must still attempt the request (pass-through forward proxy behaviour).
    /// We use a port that nothing listens on so it fails fast with BAD_GATEWAY —
    /// but the important assertion is that it is NOT 403 (StopAndReturn is not triggered).
    #[tokio::test]
    async fn test_proxy_unregistered_host_passes_through() {
        let mut chain = MiddlewareChain::new();
        chain.add_middleware(Arc::new(MapRemoteMiddleware::new(vec![])));
        let middleware_chain = Arc::new(RwLock::new(chain));
        let engine = Arc::new(ProxyEngine::new(ProxyEngineConfig {
            middleware_chain,
            mitm_enabled: false,
            bind_host: "127.0.0.1".to_string(),
            ..Default::default()
        }));

        let app = Router::new().fallback(move |req| {
            let engine = engine.clone();
            async move { engine.handle_request(req).await }
        });

        let response = app
            .oneshot(
                Request::builder()
                    .method("GET")
                    .uri("http://127.0.0.1:19177/api/data")
                    .header("host", "127.0.0.1:19177")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();

        // Must NOT be 403 — unregistered hosts are forwarded, not blocked.
        // 502 (connection refused on the loopback) proves the request was attempted.
        assert_ne!(response.status(), StatusCode::FORBIDDEN);
        assert_eq!(response.status(), StatusCode::BAD_GATEWAY);
    }

    /// HTTP/2 (and h3) forward-proxy requests carry the target authority in the
    /// URI (`:authority`), with no `Host` header. The engine must resolve the host
    /// from the URI authority and forward successfully instead of 502-ing on an
    /// "unknown" host.
    #[tokio::test]
    async fn forwards_when_authority_is_in_uri_without_host_header() {
        use axum::body::Bytes;
        use axum::routing::get;

        let upstream = Router::new().route("/echo", get(|| async { "auth-ok" }));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            axum::serve(listener, upstream).await.unwrap();
        });

        let engine = Arc::new(ProxyEngine::new(ProxyEngineConfig {
            middleware_chain: Arc::new(RwLock::new(MiddlewareChain::new())),
            mitm_enabled: false,
            bind_host: "127.0.0.1".to_string(),
            ..Default::default()
        }));
        let app = Router::new().fallback(move |req| {
            let engine = engine.clone();
            async move { engine.handle_request(req).await }
        });

        // Absolute-form URI, NO Host header — the h2/h3 forward-proxy shape.
        let response = app
            .oneshot(
                Request::builder()
                    .method("GET")
                    .uri(format!("http://127.0.0.1:{}/echo", addr.port()))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();

        assert_eq!(response.status(), StatusCode::OK);
        let body = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        assert_eq!(body, Bytes::from_static(b"auth-ok"));
    }

    #[tokio::test]
    async fn buffered_response_flow_records_final_client_visible_state() {
        use axum::body::Bytes;
        use axum::routing::get;

        let upstream = Router::new().route("/rewrite", get(|| async { "upstream" }));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            axum::serve(listener, upstream).await.unwrap();
        });

        let sessions: SharedSessionManager = Arc::new(SessionManager::new(10_000));
        let engine = engine_with_rewrite_and_inspection(
            sessions.clone(),
            vec![RewriteRuleSet {
                id: "rewrite-status".to_string(),
                name: "rewrite status".to_string(),
                enabled: true,
                location: Location {
                    path: Some("/rewrite".to_string()),
                    ..Default::default()
                },
                applies_to: AppliesTo::Response,
                actions: vec![RewriteAction::SetStatus { code: 201 }],
            }],
            10_000,
        )
        .await;

        let response = engine
            .handle_request(
                Request::builder()
                    .method("GET")
                    .uri(format!("http://127.0.0.1:{}/rewrite", addr.port()))
                    .header("host", format!("127.0.0.1:{}", addr.port()))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await;

        assert_eq!(response.status(), StatusCode::CREATED);
        let body = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        assert_eq!(body, Bytes::from_static(b"upstream"));

        sessions.flush().await;
        let recorded = sessions.get_all_sessions();
        assert_eq!(recorded.len(), 1);
        let exchange = &recorded[0];
        assert_eq!(
            exchange.response.as_ref().map(|response| response.status),
            Some(201)
        );

        let received_pos = exchange
            .flow
            .iter()
            .position(|event| {
                matches!(
                    event,
                    crate::session::RequestFlowEvent::ResponseReceived { status: 200, .. }
                )
            })
            .expect("flow must preserve the real upstream response status");
        let modified_pos = exchange
            .flow
            .iter()
            .position(|event| {
                matches!(
                    event,
                    crate::session::RequestFlowEvent::ResponseModified { .. }
                )
            })
            .expect("flow must include response middleware modifications");
        assert!(
            received_pos < modified_pos,
            "upstream receipt should appear before local response modification"
        );
        assert!(matches!(
            exchange.flow.last(),
            Some(crate::session::RequestFlowEvent::Completed { status: 201, .. })
        ));
    }

    #[tokio::test]
    async fn encoded_stream_over_the_limit_still_passes() {
        for encoding in ["gzip", "zstd"] {
            assert_encoded_stream_limit(encoding, false).await;
        }
    }

    #[cfg(feature = "http3")]
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn http3_trusted_exchange_records_exact_response() {
        use bytes::{Buf, Bytes};
        use rustls::pki_types::pem::PemObject;
        use std::time::Duration;

        crate::transport::tls::install_default_crypto_provider();
        let directory = std::env::temp_dir().join(format!("h3-{}", uuid::Uuid::new_v4()));
        let ca = Arc::new(
            crate::certs::CertificateAuthority::new(&directory)
                .await
                .unwrap(),
        );
        let mut roots = rustls::RootCertStore::empty();
        for cert in
            rustls::pki_types::CertificateDer::pem_slice_iter(ca.get_root_cert_pem().as_bytes())
        {
            roots.add(cert.unwrap()).unwrap();
        }
        let nonce = format!("quic-response-{}", uuid::Uuid::new_v4());
        let payload = nonce.clone();
        let upstream = Router::new()
            .route(
                "/nonce",
                axum::routing::get(move || {
                    let payload = payload.clone();
                    async move { (StatusCode::CREATED, payload) }
                }),
            )
            .route(
                "/echo",
                axum::routing::post(|request: Request<Body>| async { request.into_body() }),
            );
        let origin_socket = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let origin_addr = origin_socket.local_addr().unwrap();
        let origin =
            tokio::spawn(async move { axum::serve(origin_socket, upstream).await.unwrap() });
        let sessions = Arc::new(SessionManager::new(10_000));
        let engine = engine_with_inspection(sessions.clone()).await;
        let server =
            crate::transport::http3::bind_h3_listener("127.0.0.1", 0, ca, vec!["localhost".into()])
                .await
                .unwrap();
        let server_addr = server.local_addr().unwrap();
        let (shutdown, receiver) = tokio::sync::watch::channel(false);
        let listener = tokio::spawn(crate::transport::http3::run_h3_listener(
            server, engine, receiver,
        ));
        let mut tls = rustls::ClientConfig::builder()
            .with_root_certificates(roots)
            .with_no_client_auth();
        tls.alpn_protocols = vec![b"h3".to_vec()];
        let config = quinn::ClientConfig::new(Arc::new(
            quinn::crypto::rustls::QuicClientConfig::try_from(tls).unwrap(),
        ));
        let mut client = quinn::Endpoint::client("127.0.0.1:0".parse().unwrap()).unwrap();
        client.set_default_client_config(config);
        tokio::time::timeout(Duration::from_secs(15), async {
            let mut untrusted_tls = rustls::ClientConfig::builder()
                .with_root_certificates(rustls::RootCertStore::empty())
                .with_no_client_auth();
            untrusted_tls.alpn_protocols = vec![b"h3".to_vec()];
            let untrusted = quinn::ClientConfig::new(Arc::new(
                quinn::crypto::rustls::QuicClientConfig::try_from(untrusted_tls).unwrap(),
            ));
            assert!(
                client
                    .connect_with(untrusted, server_addr, "localhost")
                    .unwrap()
                    .await
                    .is_err()
            );
            let connection = client
                .connect(server_addr, "localhost")
                .unwrap()
                .await
                .unwrap();
            let handshake = connection
                .handshake_data()
                .unwrap()
                .downcast::<quinn::crypto::rustls::HandshakeData>()
                .unwrap();
            assert_eq!(handshake.protocol.as_deref(), Some(b"h3".as_slice()));
            let (mut driver, mut sender) =
                h3::client::new(h3_quinn::Connection::new(connection.clone()))
                    .await
                    .unwrap();
            let driver_task = tokio::spawn(async move {
                futures_util::future::poll_fn(|cx| driver.poll_close(cx)).await
            });
            let request = Request::builder()
                .uri(format!("http://{origin_addr}/nonce"))
                .body(())
                .unwrap();
            let mut stream = sender.send_request(request).await.unwrap();
            stream.finish().await.unwrap();
            let response = stream.recv_response().await.unwrap();
            assert_eq!(response.status(), StatusCode::CREATED);
            let mut body = Vec::new();
            while let Some(mut chunk) = stream.recv_data().await.unwrap() {
                let size = chunk.remaining();
                body.extend_from_slice(&chunk.copy_to_bytes(size));
            }
            assert_eq!(body, nonce.as_bytes());
            sessions.flush().await;
            let captured = sessions.get_all_sessions();
            assert_eq!(captured.len(), 1);
            let response = captured[0].response.as_ref().unwrap();
            assert_eq!(response.status, 201);
            assert_eq!(response.body, Bytes::from(body));
            let saved = directory.join("session.json");
            sessions.save_to_file(&saved).await.unwrap();
            let restored = SessionManager::new(10_000);
            restored.load_from_file(&saved).await.unwrap();
            restored.flush().await;
            assert_eq!(
                serde_json::to_value(restored.get_all_sessions()).unwrap(),
                serde_json::to_value(captured).unwrap()
            );
            // The server answers what has arrived while the client still sends.
            let request = Request::post(format!("http://{origin_addr}/echo"));
            let mut stream = sender
                .send_request(request.body(()).unwrap())
                .await
                .unwrap();
            stream.recv_response().await.unwrap();
            for turn in ["one", "two"] {
                stream.send_data(Bytes::from(turn)).await.unwrap();
                let mut echo = stream.recv_data().await.unwrap().unwrap();
                assert_eq!(echo.copy_to_bytes(echo.remaining()), turn);
            }
            stream.finish().await.unwrap();
            assert!(stream.recv_data().await.unwrap().is_none());
            drop(stream);
            drop(sender);
            connection.close(0u32.into(), b"test complete");
            driver_task.await.unwrap();
        })
        .await
        .expect("HTTP/3 exchange timed out");
        shutdown.send(true).unwrap();
        tokio::time::timeout(Duration::from_secs(5), listener)
            .await
            .unwrap()
            .unwrap();
        client.close(0u32.into(), b"test complete");
        tokio::time::timeout(Duration::from_secs(5), client.wait_idle())
            .await
            .unwrap();
        origin.abort();
        assert!(origin.await.unwrap_err().is_cancelled());
        std::fs::remove_dir_all(directory).unwrap();
    }

    #[tokio::test]
    async fn encoded_stream_passes_as_sent_and_is_shown_decoded() {
        for encoding in ["gzip", "zstd"] {
            assert_encoded_stream_limit(encoding, true).await;
        }
    }

    async fn assert_encoded_stream_limit(encoding: &'static str, at_limit: bool) {
        use axum::http::header;
        use axum::routing::get;
        use bytes::Bytes;
        use flate2::{Compression, write::GzEncoder};
        use std::io::Write as _;

        let payload = b"compressible response payload ".repeat(64);
        let mut encoder = GzEncoder::new(Vec::new(), Compression::default());
        encoder.write_all(&payload).unwrap();
        let encoded = Bytes::from(match encoding {
            "gzip" => encoder.finish().unwrap(),
            "zstd" => zstd::stream::encode_all(&payload[..], 0).unwrap(),
            _ => panic!("unsupported fixture encoding"),
        });
        assert!(payload.len() > encoded.len());
        let sent = encoded.clone();
        let cap = if at_limit {
            payload.len()
        } else {
            encoded.len() - 1
        };

        let upstream = Router::new().route(
            "/encoded",
            get(move || {
                let encoded = encoded.clone();
                async move {
                    let stream = futures_util::stream::iter(vec![Ok::<_, std::io::Error>(encoded)]);
                    (
                        [(header::CONTENT_ENCODING, encoding)],
                        Body::from_stream(stream),
                    )
                }
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let origin = tokio::spawn(async move {
            axum::serve(listener, upstream).await.unwrap();
        });

        let sessions: SharedSessionManager = Arc::new(SessionManager::new(10_000));
        let engine = engine_with_inspection(sessions.clone()).await;
        engine.set_max_body_bytes(cap);

        let response = engine
            .handle_request(
                Request::builder()
                    .method("GET")
                    .uri(format!("http://127.0.0.1:{}/encoded", addr.port()))
                    .header("host", format!("127.0.0.1:{}", addr.port()))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await;

        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(response.headers()[header::CONTENT_ENCODING], encoding);
        let body = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        assert_eq!(body, sent);

        sessions.flush().await;
        let recorded = sessions.get_all_sessions();
        assert_eq!(recorded.len(), 1);
        let exchange = &recorded[0];
        let shown = if at_limit {
            Bytes::from(payload)
        } else {
            sent.slice(..cap)
        };
        assert_eq!(exchange.response.as_ref().unwrap().body, shown);
        let path =
            std::env::temp_dir().join(format!("encoded-session-{}.json", uuid::Uuid::new_v4()));
        sessions.save_to_file(&path).await.unwrap();
        let restored = SessionManager::new(10_000);
        restored.load_from_file(&path).await.unwrap();
        restored.flush().await;
        std::fs::remove_file(&path).unwrap();
        let restored_sessions = restored.get_all_sessions();
        assert_eq!(restored_sessions.len(), 1);
        assert_eq!(
            serde_json::to_value(&restored_sessions[0]).unwrap(),
            serde_json::to_value(exchange).unwrap()
        );
        origin.abort();
        assert!(origin.await.unwrap_err().is_cancelled());
        assert_eq!(
            exchange.response.as_ref().map(|response| response.status),
            Some(200)
        );
        assert!(
            exchange.flow.iter().any(|event| matches!(
                event,
                crate::session::RequestFlowEvent::ResponseReceived { status: 200, .. }
            )),
            "flow should still show the upstream network response"
        );
        assert!(matches!(
            exchange.flow.last(),
            Some(crate::session::RequestFlowEvent::Completed { status: 200, .. })
        ));
    }

    #[tokio::test]
    async fn chunked_replies_are_recorded_with_body_and_size() {
        use axum::routing::get;
        use bytes::Bytes;

        let upstream = Router::new().route(
            "/stream",
            get(|| async {
                let chunks: Vec<Result<Bytes, std::io::Error>> = vec![
                    Ok(Bytes::from_static(b"hello ")),
                    Ok(Bytes::from_static(b"world")),
                ];
                axum::body::Body::from_stream(futures_util::stream::iter(chunks))
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            axum::serve(listener, upstream).await.unwrap();
        });

        let sessions: SharedSessionManager = Arc::new(SessionManager::new(10_000));
        let mut chain = MiddlewareChain::new();
        chain.add_middleware(Arc::new(InspectionMiddleware::new(sessions.clone())));
        let engine = Arc::new(ProxyEngine::new(ProxyEngineConfig {
            middleware_chain: Arc::new(RwLock::new(chain)),
            mitm_enabled: false,
            bind_host: "127.0.0.1".to_string(),
            ..Default::default()
        }));
        engine
            .set_short_circuit_session_manager(sessions.clone())
            .await;

        let app = Router::new().fallback(move |req| {
            let engine = engine.clone();
            async move { engine.handle_request(req).await }
        });

        let response = app
            .oneshot(
                Request::builder()
                    .method("GET")
                    .uri(format!("http://127.0.0.1:{}/stream", addr.port()))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();

        assert_eq!(response.status(), StatusCode::OK);
        let body = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        assert_eq!(
            body,
            Bytes::from_static(b"hello world"),
            "client must still receive every byte unmodified"
        );

        sessions.flush().await;
        let recorded = sessions.get_all_sessions();
        assert_eq!(recorded.len(), 1, "the streamed exchange must be recorded");
        let exchange = &recorded[0];
        let response_ctx = exchange
            .response
            .as_ref()
            .expect("response must be recorded");
        assert_eq!(
            response_ctx.body,
            Bytes::from_static(b"hello world"),
            "streamed response body must be captured, not left empty"
        );
        let metrics = exchange.metrics.as_ref().expect("metrics must be recorded");
        assert_eq!(
            metrics.response_size_bytes, 11,
            "response size must reflect the real transfer size"
        );
        assert!(exchange.tags.is_empty(), "{:?}", exchange.tags);
    }

    #[tokio::test]
    async fn cancelled_buffered_request_records_terminal_499() {
        use axum::routing::get;
        use std::sync::Mutex;
        use std::time::Duration;

        let (seen_tx, seen_rx) = tokio::sync::oneshot::channel::<()>();
        let seen_tx = Arc::new(Mutex::new(Some(seen_tx)));
        let upstream = Router::new().route(
            "/slow",
            get({
                let seen_tx = seen_tx.clone();
                move || {
                    let seen_tx = seen_tx.clone();
                    async move {
                        if let Some(tx) = seen_tx.lock().unwrap().take() {
                            let _ = tx.send(());
                        }
                        tokio::time::sleep(Duration::from_secs(30)).await;
                        "late"
                    }
                }
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            axum::serve(listener, upstream).await.unwrap();
        });

        let sessions: SharedSessionManager = Arc::new(SessionManager::new(10_000));
        let engine = engine_with_full_body_recorder(sessions.clone()).await;
        let request = Request::builder()
            .method("GET")
            .uri(format!("http://127.0.0.1:{}/slow", addr.port()))
            .header("host", format!("127.0.0.1:{}", addr.port()))
            .body(Body::empty())
            .unwrap();

        let task = tokio::spawn({
            let engine = engine.clone();
            async move { engine.handle_request(request).await }
        });
        tokio::time::timeout(Duration::from_secs(2), seen_rx)
            .await
            .expect("upstream should receive request before cancellation")
            .expect("upstream notification should be sent");
        task.abort();
        let _ = task.await;

        sessions.flush().await;
        let recorded = sessions.get_all_sessions();
        assert_eq!(recorded.len(), 1, "cancelled request must stay visible");
        let response = recorded[0]
            .response
            .as_ref()
            .expect("cancelled request must receive a terminal response");
        assert_eq!(response.status, 499);
        assert!(recorded[0].metrics.is_some(), "499 must include metrics");
    }

    #[tokio::test]
    async fn dropped_buffered_streamed_response_records_terminal_499() {
        use axum::http::header;
        use axum::routing::get;
        use bytes::Bytes;

        let upstream = Router::new().route(
            "/events",
            get(|| async {
                let body =
                    Body::from_stream(futures_util::stream::iter(vec![Ok::<_, std::io::Error>(
                        Bytes::from_static(b"data: hello\n\n"),
                    )]));
                ([(header::CONTENT_TYPE, "text/event-stream")], body)
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            axum::serve(listener, upstream).await.unwrap();
        });

        let sessions: SharedSessionManager = Arc::new(SessionManager::new(10_000));
        let engine = engine_with_full_body_recorder(sessions.clone()).await;
        let request = Request::builder()
            .method("GET")
            .uri(format!("http://127.0.0.1:{}/events", addr.port()))
            .header("host", format!("127.0.0.1:{}", addr.port()))
            .body(Body::empty())
            .unwrap();

        let response = engine.handle_request(request).await;
        assert_eq!(response.status(), StatusCode::OK);
        drop(response);

        sessions.flush().await;
        let recorded = sessions.get_all_sessions();
        assert_eq!(recorded.len(), 1, "dropped stream must stay visible");
        let exchange = &recorded[0];
        let response = exchange
            .response
            .as_ref()
            .expect("dropped stream must receive a terminal response");
        assert_eq!(response.status, 499);
        assert!(
            exchange.flow.iter().any(|event| matches!(
                event,
                crate::session::RequestFlowEvent::ResponseReceived { status: 200, .. }
            )),
            "flow should preserve the upstream response head before cancellation"
        );
        assert!(matches!(
            exchange.flow.last(),
            Some(crate::session::RequestFlowEvent::Failed { .. })
        ));
    }

    #[tokio::test]
    async fn dropped_forward_stream_response_records_terminal_499() {
        use axum::http::header;
        use axum::routing::get;
        use bytes::Bytes;

        let upstream = Router::new().route(
            "/events",
            get(|| async {
                let body =
                    Body::from_stream(futures_util::stream::iter(vec![Ok::<_, std::io::Error>(
                        Bytes::from_static(b"data: hello\n\n"),
                    )]));
                ([(header::CONTENT_TYPE, "text/event-stream")], body)
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            axum::serve(listener, upstream).await.unwrap();
        });

        let sessions: SharedSessionManager = Arc::new(SessionManager::new(10_000));
        let engine = engine_with_inspection(sessions.clone()).await;
        let request = Request::builder()
            .method("GET")
            .uri(format!("http://127.0.0.1:{}/events", addr.port()))
            .header("host", format!("127.0.0.1:{}", addr.port()))
            .body(Body::empty())
            .unwrap();

        let response = engine.handle_request(request).await;
        assert_eq!(response.status(), StatusCode::OK);
        drop(response);

        sessions.flush().await;
        let recorded = sessions.get_all_sessions();
        assert_eq!(recorded.len(), 1, "dropped stream must stay visible");
        let exchange = &recorded[0];
        let response = exchange
            .response
            .as_ref()
            .expect("dropped stream must receive a terminal response");
        assert_eq!(response.status, 499);
        assert!(matches!(
            exchange.flow.last(),
            Some(crate::session::RequestFlowEvent::Failed { .. })
        ));
    }

    /// A proxied client cannot use it: it would look for HTTP/3 at the server itself.
    #[tokio::test]
    async fn only_direct_clients_are_told_about_http3() {
        use axum::routing::get;
        use bytes::Bytes;

        let upstream = Router::new().route(
            "/stream",
            get(|| async {
                let chunks: Vec<Result<Bytes, std::io::Error>> = vec![
                    Ok(Bytes::from_static(b"hello ")),
                    Ok(Bytes::from_static(b"world")),
                ];
                axum::body::Body::from_stream(futures_util::stream::iter(chunks))
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            axum::serve(listener, upstream).await.unwrap();
        });

        let sessions: SharedSessionManager = Arc::new(SessionManager::new(10_000));
        let mut chain = MiddlewareChain::new();
        chain.add_middleware(Arc::new(InspectionMiddleware::new(sessions.clone())));
        // Without a rule, oproxy has no server to ask for a direct client.
        let rule = serde_json::from_value(serde_json::json!({
            "id": "a", "name": "a", "enabled": true, "location": {"host": "oproxy.test"},
            "destination": format!("http://{addr}"),
        }));
        chain.add_middleware(Arc::new(MapRemoteMiddleware::new(vec![rule.unwrap()])));
        let engine = Arc::new(ProxyEngine::new(ProxyEngineConfig {
            middleware_chain: Arc::new(RwLock::new(chain)),
            mitm_enabled: false,
            bind_host: "127.0.0.1".to_string(),
            ..Default::default()
        }));
        engine
            .set_short_circuit_session_manager(sessions.clone())
            .await;
        engine.set_alt_svc_header("h3=\":8443\"; ma=86400".to_string());

        let app = Router::new().fallback(move |req| {
            let engine = engine.clone();
            async move { engine.handle_request(req).await }
        });

        let proxied = "http://oproxy.test/stream";
        for (uri, told) in [("/stream", true), (proxied, false)] {
            let request = Request::builder()
                .uri(uri)
                .header("host", "oproxy.test")
                .body(Body::empty())
                .unwrap();
            let response = app.clone().oneshot(request).await.unwrap();
            assert_eq!(response.status(), StatusCode::OK);
            let advertised = response.headers().get("alt-svc");
            assert_eq!(advertised.is_some(), told, "{uri}");
            let body = axum::body::to_bytes(response.into_body(), usize::MAX);
            assert_eq!(body.await.unwrap(), Bytes::from_static(b"hello world"));
        }
    }

    /// Requests above the capture limit must be forwarded without buffering.
    #[tokio::test]
    async fn oversized_upload_is_streamed_through_instead_of_rejected() {
        use axum::extract::State as AxumState;
        use axum::routing::post;
        use bytes::Bytes;

        // Upstream echoes back the exact byte count it received, so the test
        // can confirm the full (over-the-cap) body actually arrived intact.
        let received_len = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let upstream_state = received_len.clone();
        let upstream = Router::new()
            .route(
                "/upload",
                post(
                    |AxumState(counter): AxumState<Arc<std::sync::atomic::AtomicUsize>>,
                     body: Bytes| async move {
                        counter.store(body.len(), std::sync::atomic::Ordering::SeqCst);
                        "ok"
                    },
                ),
            )
            .with_state(upstream_state);
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            axum::serve(listener, upstream).await.unwrap();
        });

        // Tiny cap so a small test payload can still exceed it deterministically.
        const CAP: usize = 16;
        const PAYLOAD_LEN: usize = 64;
        let payload = vec![b'x'; PAYLOAD_LEN];

        let engine = Arc::new(ProxyEngine::new(ProxyEngineConfig {
            middleware_chain: Arc::new(RwLock::new(MiddlewareChain::new())),
            mitm_enabled: false,
            bind_host: "127.0.0.1".to_string(),
            max_body_bytes: CAP,
            ..Default::default()
        }));

        let app = Router::new().fallback(move |req| {
            let engine = engine.clone();
            async move { engine.handle_request(req).await }
        });

        let response = app
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri(format!("http://127.0.0.1:{}/upload", addr.port()))
                    .header("content-length", PAYLOAD_LEN.to_string())
                    .body(Body::from(payload))
                    .unwrap(),
            )
            .await
            .unwrap();

        assert_eq!(
            response.status(),
            StatusCode::OK,
            "oversized upload must be forwarded, not rejected with 413"
        );
        let body = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        assert_eq!(body, Bytes::from_static(b"ok"));
        assert_eq!(
            received_len.load(std::sync::atomic::Ordering::SeqCst),
            PAYLOAD_LEN,
            "upstream must receive the full, unbuffered body intact"
        );
    }

    #[tokio::test]
    async fn requests_on_same_connection_share_id_with_distinct_stream_ids() {
        use crate::transport::http::DownstreamConn;

        let sessions: SharedSessionManager = Arc::new(SessionManager::new(10_000));
        let mut chain = MiddlewareChain::new();
        chain.add_middleware(Arc::new(InspectionMiddleware::new(sessions.clone())));
        let engine = Arc::new(ProxyEngine::new(ProxyEngineConfig {
            middleware_chain: Arc::new(RwLock::new(chain)),
            mitm_enabled: false,
            bind_host: "127.0.0.1".to_string(),
            ..Default::default()
        }));

        let app = Router::new().fallback(move |req| {
            let engine = engine.clone();
            async move { engine.handle_request(req).await }
        });

        // Two requests carrying the SAME DownstreamConn extension = one connection.
        let conn = DownstreamConn::new();
        for path in ["/one", "/two"] {
            let _ = app
                .clone()
                .oneshot(
                    Request::builder()
                        .method("GET")
                        .uri(path)
                        .header("host", "127.0.0.1:19177")
                        .extension(conn.clone())
                        .body(Body::empty())
                        .unwrap(),
                )
                .await
                .unwrap();
        }
        sessions.flush().await;

        let recorded = sessions.get_all_sessions();
        assert_eq!(recorded.len(), 2);
        let conn_ids: std::collections::HashSet<_> = recorded
            .iter()
            .filter_map(|e| e.connection_id.clone())
            .collect();
        assert_eq!(conn_ids.len(), 1, "both exchanges share one connection_id");
        let mut stream_ids: Vec<u64> = recorded.iter().filter_map(|e| e.stream_id).collect();
        stream_ids.sort_unstable();
        assert_eq!(
            stream_ids,
            vec![0, 1],
            "stream ids are distinct and monotonic"
        );
    }

    #[tokio::test]
    async fn capture_filter_denylist_skips_recording_without_blocking_proxy_attempt() {
        let sessions = Arc::new(SessionManager::new(10_000));
        let engine = engine_with_capture_filter(
            sessions.clone(),
            FilterMode::Denylist,
            &["127.0.0.1:19177"],
        );

        let status = request_unreachable_loopback(engine, "/filtered-deny").await;
        sessions.flush().await;

        // BAD_GATEWAY means the request reached the forwarding path and was not blocked
        // by the filter; no listening loopback server is needed for this contract.
        assert_eq!(status, StatusCode::BAD_GATEWAY);
        assert!(
            sessions.get_all_sessions().is_empty(),
            "denylisted traffic must not be recorded"
        );
    }

    #[tokio::test]
    async fn capture_filter_allowlist_records_matches_and_skips_non_matches() {
        let matched_sessions = Arc::new(SessionManager::new(10_000));
        let matched_engine = engine_with_capture_filter(
            matched_sessions.clone(),
            FilterMode::Allowlist,
            &["127.0.0.1:19177"],
        );

        let matched_status = request_unreachable_loopback(matched_engine, "/allowed").await;
        matched_sessions.flush().await;

        assert_eq!(matched_status, StatusCode::BAD_GATEWAY);
        assert_eq!(
            matched_sessions.get_all_sessions().len(),
            1,
            "allowlisted traffic should still be recorded"
        );

        let skipped_sessions = Arc::new(SessionManager::new(10_000));
        let skipped_engine = engine_with_capture_filter(
            skipped_sessions.clone(),
            FilterMode::Allowlist,
            &["does-not-match.local"],
        );

        let skipped_status = request_unreachable_loopback(skipped_engine, "/skipped").await;
        skipped_sessions.flush().await;

        assert_eq!(skipped_status, StatusCode::BAD_GATEWAY);
        assert!(
            skipped_sessions.get_all_sessions().is_empty(),
            "non-allowlisted traffic must not be recorded"
        );
    }

    /// A plugin that opts the exchange into the streaming (inspect-only) class.
    struct StreamingInspectPlugin;

    #[async_trait::async_trait]
    impl crate::middleware::Middleware for StreamingInspectPlugin {
        fn name(&self) -> &str {
            "streaming-inspect-test"
        }
        fn body_hint(
            &self,
            _head: &crate::middleware::RequestContext,
        ) -> crate::core::forward::BodyHint {
            crate::core::forward::BodyHint::StreamingInspect {
                granularity: crate::core::forward::Granularity::Bytes,
            }
        }
    }

    /// End-to-end proof that the streaming class relays a request body upstream
    /// without buffering and streams the response back intact. An upstream echo
    /// server returns the exact bytes it received; a large body (above the 512 KiB
    /// stream threshold) round-trips byte-for-byte through `forward_stream`.
    #[tokio::test]
    async fn streaming_class_round_trips_large_body_through_forward_stream() {
        use axum::body::Bytes;
        use axum::routing::post;

        // Upstream echo server.
        let upstream = Router::new().route("/echo", post(|body: Bytes| async move { body }));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            axum::serve(listener, upstream).await.unwrap();
        });

        // Engine whose only plugin opts into streaming.
        let mut chain = MiddlewareChain::new();
        chain.add_middleware(Arc::new(StreamingInspectPlugin));
        let engine = Arc::new(ProxyEngine::new(ProxyEngineConfig {
            middleware_chain: Arc::new(RwLock::new(chain)),
            mitm_enabled: false,
            bind_host: "127.0.0.1".to_string(),
            ..Default::default()
        }));

        let app = Router::new().fallback(move |req| {
            let engine = engine.clone();
            async move { engine.handle_request(req).await }
        });

        let payload = vec![b'z'; 1024 * 1024]; // 1 MiB, above the stream threshold
        let response = app
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri(format!("http://127.0.0.1:{}/echo", addr.port()))
                    .header("host", format!("127.0.0.1:{}", addr.port()))
                    .body(Body::from(payload.clone()))
                    .unwrap(),
            )
            .await
            .unwrap();

        assert_eq!(response.status(), StatusCode::OK);
        let echoed = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        assert_eq!(
            echoed.len(),
            payload.len(),
            "streamed body must round-trip without truncation"
        );
        assert_eq!(
            &echoed[..],
            &payload[..],
            "streamed body must be byte-identical"
        );
    }

    /// Notes what a session has of the request just before a failure ends it.
    struct LastLook {
        sessions: Arc<SessionManager>,
        request_body: std::sync::Mutex<Option<String>>,
    }

    #[async_trait::async_trait]
    impl crate::middleware::Middleware for LastLook {
        fn name(&self) -> &str {
            "last-look-test"
        }

        fn body_hint(
            &self,
            _: &crate::middleware::RequestContext,
        ) -> crate::core::forward::BodyHint {
            crate::core::forward::BodyHint::PASSING
        }

        async fn on_response(
            &self,
            response: &mut crate::middleware::ResponseContext,
        ) -> crate::middleware::MiddlewareAction {
            self.sessions.flush().await;
            let id = response.session_id.as_ref().unwrap();
            let session = self.sessions.get_session(id).unwrap();
            let body = String::from_utf8_lossy(&session.request.body).into_owned();
            *self.request_body.lock().unwrap() = Some(body);
            crate::middleware::MiddlewareAction::Continue
        }
    }

    #[tokio::test]
    async fn a_failed_session_has_what_arrived_of_its_request_from_the_start() {
        let server = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let sessions = Arc::new(SessionManager::new(10));
        let last_look = Arc::new(LastLook {
            sessions: sessions.clone(),
            request_body: Default::default(),
        });
        let mut chain = MiddlewareChain::new();
        chain.add_middleware(Arc::new(InspectionMiddleware::new(sessions)));
        chain.add_middleware(last_look.clone());
        let engine = Arc::new(ProxyEngine::new(ProxyEngineConfig {
            middleware_chain: Arc::new(RwLock::new(chain)),
            bind_host: "127.0.0.1".to_string(),
            ..Default::default()
        }));
        let upload = futures_util::stream::iter([
            Ok(bytes::Bytes::from_static(b"half")),
            Err(std::io::Error::other("the client left")),
        ]);
        let address = server.local_addr().unwrap().to_string();
        let request = Request::post(format!("http://{address}/"))
            .header("host", address)
            .body(Body::from_stream(upload))
            .unwrap();

        let reply = engine.handle_request(request).await;

        assert_eq!(reply.status(), StatusCode::BAD_GATEWAY);
        assert_eq!(
            last_look.request_body.lock().unwrap().as_deref(),
            Some("half")
        );
    }
}
