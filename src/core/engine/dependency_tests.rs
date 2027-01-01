use super::*;
use crate::certs::CertificateAuthority;
use crate::middleware::plugins::inspection::InspectionMiddleware;
use crate::session::SessionManager;
use rustls::pki_types::{ServerName, pem::PemObject};
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};

#[test]
fn json_inspection_rejects_nested_raw_value_payloads() {
    use crate::middleware::plugins::graphql_inspector::GraphQLInspectorMiddleware;

    let mut nested = "1".to_owned();
    for _ in 0..8 {
        let text = format!("{}{nested}{}", "[".repeat(120), "]".repeat(120))
            .replace('\\', "\\u005c")
            .replace('"', "\\u0022");
        nested = format!(r#"{{"$serde_json::private::RawValue":"{text}"}}"#);
    }
    let error = serde_json::from_str::<serde_json::Value>(&nested).unwrap_err();
    assert!(
        error
            .to_string()
            .contains("unsupported nesting of RawValue")
    );
    let body = format!(r#"{{"query":"query Example {{ viewer {{ id }} }}","variables":{nested}}}"#);
    assert!(GraphQLInspectorMiddleware::parse(&body).is_none());
}

#[test]
fn json_inspection_bounds_nesting_and_preserves_unicode_keys() {
    use crate::middleware::plugins::graphql_inspector::GraphQLInspectorMiddleware;

    let deep = format!("{}0{}", "[".repeat(160), "]".repeat(160));
    let error = serde_json::from_str::<serde_json::Value>(&deep).unwrap_err();
    assert!(error.to_string().contains("recursion limit exceeded"));
    let body = format!(r#"{{"query":"{{ viewer {{ id }} }}","variables":{deep}}}"#);
    assert!(GraphQLInspectorMiddleware::parse(&body).is_none());

    let body = r#"{"query":"{ viewer { id } }","variables":{"éx":"世界","enabled":true,"items":[1,null,false]}}"#;
    let info = GraphQLInspectorMiddleware::parse(body).unwrap();
    assert_eq!(
        info.variables.unwrap(),
        serde_json::json!({"éx":"世界","enabled":true,"items":[1,null,false]})
    );
    assert!(GraphQLInspectorMiddleware::parse("{\"query\":\"é").is_none());
}

#[test]
fn url_origins_bound_nested_blob_urls_and_preserve_network_origins() {
    for input in [
        format!("{}https://example.com/", "blob:".repeat(10_000)),
        "blob:blob:https://example.com/".to_owned(),
        "blob:ws://example.com/".to_owned(),
    ] {
        assert!(!reqwest::Url::parse(&input).unwrap().origin().is_tuple());
    }
    for (input, expected) in [
        ("http://example.com/path", "http://example.com"),
        ("https://example.com:8443/path", "https://example.com:8443"),
        (
            "blob:https://example.com:8443/id",
            "https://example.com:8443",
        ),
    ] {
        assert_eq!(
            reqwest::Url::parse(input)
                .unwrap()
                .origin()
                .ascii_serialization(),
            expected
        );
    }
}

// These roots belong only to individual clients; neither platform trust nor
// process-wide TLS environment variables are changed by these tests.
async fn assert_intercepted_tls(
    origin_trusted: bool,
    origin_name: &str,
    production_clients: Option<bool>,
) {
    crate::transport::tls::install_default_crypto_provider();
    let directory = std::env::temp_dir().join(format!("tls-{}", uuid::Uuid::new_v4()));
    let proxy_ca = Arc::new(
        CertificateAuthority::new(&directory.join("proxy"))
            .await
            .unwrap(),
    );
    let origin_ca = CertificateAuthority::new(&directory.join("origin"))
        .await
        .unwrap();
    let (cert, key) = origin_ca
        .get_certificate_for_domain(origin_name)
        .await
        .unwrap();
    let mut server_config = crate::transport::tls::build_mitm_server_config(cert, key).unwrap();
    Arc::get_mut(&mut server_config).unwrap().alpn_protocols = vec![b"http/1.1".to_vec()];
    let acceptor = tokio_rustls::TlsAcceptor::from(server_config);
    let socket = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = socket.local_addr().unwrap();
    let nonce = format!("verified-origin-{}", uuid::Uuid::new_v4());
    let payload = nonce.clone();
    let origin = tokio::spawn(async move {
        let (socket, _) = socket.accept().await.unwrap();
        let Ok(mut tls) = acceptor.accept(socket).await else {
            return false;
        };
        let mut request = Vec::new();
        while !request.ends_with(b"\r\n\r\n") {
            let mut byte = [0];
            if tls.read_exact(&mut byte).await.is_err() {
                return false;
            }
            request.push(byte[0]);
            assert!(request.len() < 8192);
        }
        assert!(request.starts_with(b"GET /nonce HTTP/1.1\r\n"));
        tls.write_all(
            format!(
                "HTTP/1.1 201 Created\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{payload}",
                payload.len()
            )
            .as_bytes(),
        )
        .await
        .unwrap();
        tls.shutdown().await.unwrap();
        true
    });

    let sessions = Arc::new(SessionManager::new(10_000));
    let mut chain = MiddlewareChain::new();
    chain.add_middleware(Arc::new(InspectionMiddleware::new(sessions.clone())));
    let engine = Arc::new(ProxyEngine::new(ProxyEngineConfig {
        middleware_chain: Arc::new(RwLock::new(chain)),
        ..Default::default()
    }));
    engine
        .set_short_circuit_session_manager(sessions.clone())
        .await;
    if production_clients.is_none() {
        let trusted_pem = if origin_trusted {
            origin_ca.get_root_cert_pem()
        } else {
            proxy_ca.get_root_cert_pem()
        };
        let client = reqwest::Client::builder()
            .tls_certs_only([reqwest::Certificate::from_pem(trusted_pem.as_bytes()).unwrap()])
            .no_proxy()
            .http1_only()
            .timeout(Duration::from_secs(5))
            .build()
            .unwrap();
        engine.clients.write().await.default = clients::ClientSet {
            timed: client.clone(),
            streaming: client.clone(),
            http1: client,
        };
    }

    let mut roots = rustls::RootCertStore::empty();
    for cert in
        rustls::pki_types::CertificateDer::pem_slice_iter(proxy_ca.get_root_cert_pem().as_bytes())
    {
        roots.add(cert.unwrap()).unwrap();
    }
    let mut tls = rustls::ClientConfig::builder()
        .with_root_certificates(roots)
        .with_no_client_auth();
    tls.alpn_protocols = vec![b"http/1.1".to_vec()];
    let (client_io, server_io) = tokio::io::duplex(16_384);
    let (_shutdown, shutdown) = tokio::sync::watch::channel(false);
    let intercepted_client = crate::transport::tls::InterceptedClient {
        via: crate::transport::tunnel::Via::Connect,
        transport: crate::transport::TransportContext {
            engine,
            handshake_timeout: None,
            ..crate::transport::TransportContext::for_tests()
        },
        peer: None,
        slot: None,
        shutdown,
    };
    let interceptor = tokio::spawn(crate::transport::tls::mitm_intercept(
        server_io,
        "localhost".into(),
        address.to_string(),
        proxy_ca,
        intercepted_client,
    ));
    let connector = tokio_rustls::TlsConnector::from(Arc::new(tls));
    let successful = production_clients.unwrap_or(origin_trusted && origin_name == "127.0.0.1");
    tokio::time::timeout(Duration::from_secs(10), async {
        let downstream = connector
            .connect(ServerName::try_from("localhost").unwrap(), client_io)
            .await
            .unwrap();
        let (mut sender, connection) =
            hyper::client::conn::http1::handshake(hyper_util::rt::TokioIo::new(downstream))
                .await
                .unwrap();
        // The server closes this in-memory transport after the HTTP response;
        // do not send an additional TLS close_notify to its dropped duplex end.
        let driver = tokio::spawn(async move { connection.without_shutdown().await });
        let response = sender
            .send_request(
                Request::builder()
                    .uri("/nonce")
                    .header("host", "localhost")
                    .header("connection", "close")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(
            response.status().as_u16(),
            if successful { 201 } else { 502 }
        );
        let body = axum::body::to_bytes(Body::new(response.into_body()), 8192)
            .await
            .unwrap();
        if successful {
            assert_eq!(body.as_ref(), nonce.as_bytes());
        } else {
            assert!(!String::from_utf8_lossy(&body).contains(&nonce));
        }
        drop(sender);
        driver.await.unwrap().unwrap();
        assert_eq!(
            origin.await.unwrap(),
            successful,
            "rejected TLS must not send an HTTP request"
        );
        interceptor.await.unwrap().unwrap();
    })
    .await
    .expect("TLS fixture timed out");
    sessions.flush().await;
    let captured = sessions.get_all_sessions();
    assert_eq!(captured.len(), 1);
    let response = captured[0].response.as_ref().unwrap();
    assert_eq!(response.status, if successful { 201 } else { 502 });
    if successful {
        assert_eq!(response.body.as_ref(), nonce.as_bytes());
    } else {
        assert!(!String::from_utf8_lossy(&response.body).contains(&nonce));
    }
    std::fs::remove_dir_all(directory).unwrap();
}

#[tokio::test]
async fn trusted_tls_interception_captures_exact_origin_response() {
    assert_intercepted_tls(true, "127.0.0.1", None).await;
}

#[tokio::test]
async fn intercepted_tls_rejects_unknown_origin_ca() {
    assert_intercepted_tls(false, "127.0.0.1", None).await;
}

#[tokio::test]
async fn intercepted_tls_rejects_wrong_origin_hostname() {
    assert_intercepted_tls(true, "wrong.example", None).await;
}

#[test]
fn tls_environment_is_isolated() {
    const CASE: &str = "OPROXY_TLS_TEST_CASE";
    if let Ok(case) = std::env::var(CASE) {
        let bypass = case == "1";
        assert_eq!(insecure_upstream_enabled(), bypass);
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap()
            .block_on(assert_intercepted_tls(false, "127.0.0.1", Some(bypass)));
        return;
    }
    // A fresh process for every case exercises the actual client builder and
    // avoids racing other tests over security-sensitive environment variables.
    for case in ["absent", "0", "false", "invalid", "1", "absent"] {
        let mut command = std::process::Command::new(std::env::current_exe().unwrap());
        command.args([
            "--exact",
            "core::engine::dependency_tests::tls_environment_is_isolated",
            "--nocapture",
        ]);
        for (key, _) in std::env::vars_os() {
            let name = key.to_string_lossy().to_ascii_uppercase();
            if name.starts_with("OPROXY_")
                || matches!(
                    name.as_str(),
                    "HTTP_PROXY" | "HTTPS_PROXY" | "ALL_PROXY" | "NO_PROXY"
                )
            {
                command.env_remove(key);
            }
        }
        command.env(CASE, case);
        if case != "absent" {
            command.env("OPROXY_INSECURE_UPSTREAM", case);
        }
        let mut child = command.spawn().unwrap();
        let deadline = std::time::Instant::now() + Duration::from_secs(20);
        loop {
            if let Some(status) = child.try_wait().unwrap() {
                assert!(status.success(), "TLS environment case {case}: {status}");
                break;
            }
            if std::time::Instant::now() >= deadline {
                child.kill().unwrap();
                child.wait().unwrap();
                panic!("TLS environment case {case} timed out");
            }
            std::thread::sleep(Duration::from_millis(20));
        }
    }
}

#[tokio::test]
async fn downstream_tls_rejects_unknown_ca_and_wrong_hostname_without_capture() {
    crate::transport::tls::install_default_crypto_provider();
    let directory = std::env::temp_dir().join(format!("downstream-tls-{}", uuid::Uuid::new_v4()));
    let ca = Arc::new(CertificateAuthority::new(&directory).await.unwrap());
    for trusted in [false, true] {
        let sessions = Arc::new(SessionManager::new(10_000));
        let mut chain = MiddlewareChain::new();
        chain.add_middleware(Arc::new(InspectionMiddleware::new(sessions.clone())));
        let engine = Arc::new(ProxyEngine::new(ProxyEngineConfig {
            middleware_chain: Arc::new(RwLock::new(chain)),
            ..Default::default()
        }));
        let mut roots = rustls::RootCertStore::empty();
        if trusted {
            for cert in
                rustls::pki_types::CertificateDer::pem_slice_iter(ca.get_root_cert_pem().as_bytes())
            {
                roots.add(cert.unwrap()).unwrap();
            }
        }
        let config = rustls::ClientConfig::builder()
            .with_root_certificates(roots)
            .with_no_client_auth();
        let connector = tokio_rustls::TlsConnector::from(Arc::new(config));
        let (client, server) = tokio::io::duplex(16_384);
        let (_shutdown, shutdown) = tokio::sync::watch::channel(false);
        let intercepted_client = crate::transport::tls::InterceptedClient {
            via: crate::transport::tunnel::Via::Connect,
            transport: crate::transport::TransportContext {
                engine,
                handshake_timeout: None,
                ..crate::transport::TransportContext::for_tests()
            },
            peer: None,
            slot: None,
            shutdown,
        };
        let interceptor = tokio::spawn(crate::transport::tls::mitm_intercept(
            server,
            "localhost".into(),
            "127.0.0.1:1".into(),
            ca.clone(),
            intercepted_client,
        ));
        let name = if trusted {
            "wrong.example"
        } else {
            "localhost"
        };
        let result = tokio::time::timeout(
            Duration::from_secs(5),
            connector.connect(ServerName::try_from(name).unwrap(), client),
        )
        .await
        .unwrap();
        let error = match result {
            Ok(_) => panic!("invalid downstream certificate accepted"),
            Err(error) => error,
        };
        let expected = if trusted {
            "NotValidForName"
        } else {
            "UnknownIssuer"
        };
        assert!(
            format!("{error:?}").contains(expected),
            "unexpected verification failure: {error:?}"
        );
        let intercepted = tokio::time::timeout(Duration::from_secs(5), interceptor).await;
        let reason = intercepted.unwrap().unwrap().unwrap_err();
        assert!(reason.contains("may not trust"), "{reason}");
        sessions.flush().await;
        assert!(sessions.get_all_sessions().is_empty());
    }
    std::fs::remove_dir_all(directory).unwrap();
}

#[test]
fn http3_configuration_is_isolated() {
    const CASE: &str = "OPROXY_HTTP3_TEST_CASE";
    if let Ok(case) = std::env::var(CASE) {
        let result = std::panic::catch_unwind(crate::config::Config::load);
        if matches!(case.as_str(), "invalid-bool" | "invalid-port") {
            let panic = result.expect_err("invalid HTTP/3 configuration must fail");
            let message = panic
                .downcast_ref::<String>()
                .map(String::as_str)
                .or_else(|| panic.downcast_ref::<&str>().copied())
                .unwrap_or_default();
            let expected = if case == "invalid-bool" {
                "OPROXY_HTTP3_ENABLED"
            } else {
                "OPROXY_HTTP3_PORT"
            };
            assert!(
                message.contains(expected),
                "unexpected configuration error: {message}"
            );
        } else {
            let config = result.unwrap();
            assert_eq!(config.http3_enabled, case != "default");
            assert_eq!(config.http3_port, (case == "enabled").then_some(18443));
            let warnings = config.validate();
            assert_eq!(
                warnings
                    .iter()
                    .any(|warning| warning.contains("http3_port is not set")),
                case == "no-port"
            );
            assert_eq!(
                warnings
                    .iter()
                    .any(|warning| warning.contains("HTTP/3 is unavailable")),
                case == "enabled" && !cfg!(feature = "http3")
            );
            assert_eq!(config.admin_token.as_deref(), Some(case.as_str()));
        }
        return;
    }
    let directory = std::env::temp_dir().join(format!("h3-config-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir(&directory).unwrap();
    let config = directory.join("config.yaml");
    std::fs::write(
        &config,
        serde_yaml::to_string(&crate::config::Config::default()).unwrap(),
    )
    .unwrap();
    for case in [
        "default",
        "enabled",
        "no-port",
        "invalid-bool",
        "invalid-port",
        "default",
    ] {
        let mut command = std::process::Command::new(std::env::current_exe().unwrap());
        command.args([
            "--exact",
            "core::engine::dependency_tests::http3_configuration_is_isolated",
            "--nocapture",
        ]);
        for (key, _) in std::env::vars_os() {
            if key
                .to_string_lossy()
                .to_ascii_uppercase()
                .starts_with("OPROXY_")
            {
                command.env_remove(key);
            }
        }
        command
            .env(CASE, case)
            .env("OPROXY_CONFIG", &config)
            .env("OPROXY_ADMIN_TOKEN", case);
        if case != "default" {
            command.env(
                "OPROXY_HTTP3_ENABLED",
                if case == "invalid-bool" {
                    "invalid"
                } else {
                    "true"
                },
            );
        }
        if matches!(case, "enabled" | "invalid-port") {
            command.env(
                "OPROXY_HTTP3_PORT",
                if case == "invalid-port" {
                    "65536"
                } else {
                    "18443"
                },
            );
        }
        let output = command.output().unwrap();
        assert!(
            output.status.success(),
            "HTTP/3 configuration case {case}: {}\n{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
    }
    std::fs::remove_dir_all(directory).unwrap();
}
