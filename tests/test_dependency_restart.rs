use axum::{
    Router,
    body::{Body, Bytes},
    extract::Request,
    routing::post,
};
use oproxy::session::{Exchange, RequestFlowEvent};
use reqwest::{Client, Method, StatusCode};
use serde_json::{Value, json};
use std::{
    collections::BTreeMap,
    io::Write,
    net::{TcpListener, UdpSocket},
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
    sync::Arc,
    time::Duration,
};

struct Application {
    child: Child,
    base: String,
    client: Client,
}

impl Application {
    async fn start(directory: &Path, port: u16) -> Self {
        let log_path = directory.join(format!("process-{}.log", uuid::Uuid::new_v4()));
        let log = std::fs::File::create(&log_path).unwrap();
        let mut command = Command::new(env!("CARGO_BIN_EXE_oproxy"));
        // Do not inherit proxy, trust, or product configuration from the runner.
        for (name, _) in std::env::vars_os() {
            let upper = name.to_string_lossy().to_ascii_uppercase();
            if upper.starts_with("OPROXY_")
                || upper.ends_with("_PROXY")
                || upper.starts_with("SSL_CERT_")
                || upper == "RUST_LOG"
            {
                command.env_remove(name);
            }
        }
        let child = command
            .current_dir(directory)
            .env("OPROXY_CONFIG", directory.join("config.json"))
            .stdin(Stdio::null())
            .stdout(log.try_clone().unwrap())
            .stderr(log)
            .spawn()
            .unwrap();
        let mut app = Self {
            child,
            base: format!("http://127.0.0.1:{port}"),
            client: Client::builder()
                .no_proxy()
                .timeout(Duration::from_secs(3))
                .build()
                .unwrap(),
        };
        let deadline = tokio::time::Instant::now() + Duration::from_secs(20);
        loop {
            assert!(
                app.child.try_wait().unwrap().is_none(),
                "app exited: {}",
                std::fs::read_to_string(&log_path).unwrap()
            );
            if let Ok(response) = app.client.get(format!("{}/health", app.base)).send().await
                && response.status() == StatusCode::OK
            {
                return app;
            }
            assert!(tokio::time::Instant::now() < deadline, "startup timed out");
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    }

    async fn auth(&self, token: &str) {
        for supplied in [None, Some("wrong-token"), Some(token)] {
            let mut request = self.client.get(format!("{}/admin/sessions", self.base));
            if let Some(value) = supplied {
                request = request.bearer_auth(value);
            }
            assert_eq!(
                request.send().await.unwrap().status(),
                if supplied == Some(token) {
                    StatusCode::OK
                } else {
                    StatusCode::UNAUTHORIZED
                }
            );
        }
    }

    async fn operation(&self, method: Method, path: &str, token: &str, body: Value) {
        let response = self
            .client
            .request(method, format!("{}{path}", self.base))
            .header("x-oproxy-admin-token", token)
            .json(&body)
            .send()
            .await
            .unwrap();
        assert_eq!(
            response.status(),
            StatusCode::OK,
            "{}",
            response.text().await.unwrap()
        );
    }

    async fn sessions(&self, token: &str) -> Value {
        self.client
            .get(format!("{}/admin/sessions?include_bodies=true", self.base))
            .bearer_auth(token)
            .send()
            .await
            .unwrap()
            .error_for_status()
            .unwrap()
            .json()
            .await
            .unwrap()
    }

    fn stop(mut self) {
        // Explicit save has completed; force termination also tests durability
        // without relying on a graceful-shutdown persistence hook.
        self.child.kill().unwrap();
        self.child.wait().unwrap();
    }
}

impl Drop for Application {
    fn drop(&mut self) {
        if self.child.try_wait().ok().flatten().is_none() {
            let _ = self.child.kill();
            let _ = self.child.wait();
        }
    }
}

fn configure(directory: &Path, port: u16, udp_port: u16, token: &str, cap: usize) {
    std::fs::write(
        directory.join("config.json"),
        serde_json::to_vec(&json!({
            "port": port, "bind_host": "127.0.0.1", "admin_token": token,
            "storage_path": directory.join("storage"), "update_check": false,
            "advertised_host": "127.0.0.1",
            "mitm": {"enabled": false, "root_ca_path": directory.join("certs")},
            "log": {"dir": directory.join("logs")},
            "max_body_bytes": cap, "http3_port": udp_port
        }))
        .unwrap(),
    )
    .unwrap();
}

#[tokio::test]
async fn gzip_stream_capture_and_authenticated_sessions_survive_process_restart() {
    for margin in [-1, 0, 1] {
        for mime in [None, Some("text/plain"), Some("application/json")] {
            restart_case("gzip", margin, mime).await;
        }
    }
}

#[tokio::test]
async fn zstd_stream_capture_and_authenticated_sessions_survive_process_restart() {
    for margin in [-1, 0, 1] {
        for mime in [None, Some("text/plain"), Some("application/json")] {
            restart_case("zstd", margin, mime).await;
        }
    }
}

#[tokio::test]
async fn plain_stream_capture_and_authenticated_sessions_survive_process_restart() {
    for margin in [-1, 0, 1] {
        restart_case("identity", margin, None).await;
    }
}

async fn restart_case(encoding: &'static str, margin: isize, mime: Option<&'static str>) {
    let directory: PathBuf =
        std::env::temp_dir().join(format!("oproxy-restart-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&directory).unwrap();
    let payload = format!("{}-", uuid::Uuid::new_v4())
        .repeat(128)
        .into_bytes();
    let encoded = if encoding == "gzip" {
        let mut encoder = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
        encoder.write_all(&payload).unwrap();
        encoder.finish().unwrap()
    } else if encoding == "zstd" {
        zstd::stream::encode_all(payload.as_slice(), 0).unwrap()
    } else {
        payload.clone()
    };
    let cap = encoded.len().checked_add_signed(margin).unwrap();
    let expected = encoded.clone();
    let split = encoded.len() / 2;
    let release = Arc::new(tokio::sync::Notify::new());
    let origin_release = release.clone();
    let request_body = b"unaltered-request";
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let origin_address = listener.local_addr().unwrap();
    let upstream = Router::new().route(
        "/encoded",
        post(move |request: Request| {
            let encoded = encoded.clone();
            let release = origin_release.clone();
            async move {
                assert_eq!(request.method(), Method::POST);
                assert_eq!(request.headers()["host"], origin_address.to_string());
                assert_eq!(
                    request.uri().path_and_query().unwrap().as_str(),
                    "/encoded?nonce=unchanged"
                );
                assert_eq!(request.headers()["x-request-marker"], "original");
                assert_eq!(
                    axum::body::to_bytes(request.into_body(), 1024)
                        .await
                        .unwrap()
                        .as_ref(),
                    request_body
                );
                let stream = async_stream::stream! {
                    yield Ok::<_, std::io::Error>(Bytes::copy_from_slice(&encoded[..split]));
                    release.notified().await;
                    yield Ok(Bytes::copy_from_slice(&encoded[split..]));
                };
                let mut headers = axum::http::HeaderMap::new();
                headers.insert("content-encoding", encoding.parse().unwrap());
                headers.insert("x-origin-marker", "unchanged".parse().unwrap());
                if let Some(mime) = mime {
                    headers.insert("content-type", mime.parse().unwrap());
                }
                (headers, Body::from_stream(stream))
            }
        }),
    );
    let origin = tokio::spawn(async move { axum::serve(listener, upstream).await.unwrap() });
    let port = TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port();
    let udp_port = UdpSocket::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port();
    let token = uuid::Uuid::new_v4().to_string();
    configure(&directory, port, udp_port, &token, cap);
    let app = Application::start(&directory, port).await;
    app.auth(&token).await;
    // A configured UDP port must remain unused while HTTP/3 is default-disabled.
    let unused_udp = UdpSocket::bind((std::net::Ipv4Addr::LOCALHOST, udp_port)).unwrap();
    let client = Client::builder()
        .no_proxy()
        .proxy(reqwest::Proxy::http(&app.base).unwrap())
        .no_gzip()
        .no_brotli()
        .no_deflate()
        .no_zstd()
        .timeout(Duration::from_secs(10))
        .build()
        .unwrap();
    let mut response = client
        .post(format!("http://{origin_address}/encoded?nonce=unchanged"))
        .header("x-request-marker", "original")
        .body(request_body.to_vec())
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(response.headers()["content-encoding"], encoding);
    assert_eq!(
        response
            .headers()
            .get("content-type")
            .map(|v| v.to_str().unwrap()),
        mime
    );
    assert_eq!(response.headers()["x-origin-marker"], "unchanged");
    // The origin cannot finish until the client has received its first bytes.
    let first = tokio::time::timeout(Duration::from_secs(5), response.chunk())
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    assert!(!first.is_empty());
    assert!(first.len() <= split);
    assert_eq!(first.as_ref(), &expected[..first.len()]);
    release.notify_one();
    let mut forwarded = first.to_vec();
    forwarded.extend_from_slice(&response.bytes().await.unwrap());
    assert_eq!(forwarded, expected);
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    loop {
        app.operation(
            Method::POST,
            "/admin/sessions/save",
            &token,
            json!({"path":"pending.json"}),
        )
        .await;
        let records: BTreeMap<String, Exchange> =
            serde_json::from_slice(&std::fs::read(directory.join("storage/pending.json")).unwrap())
                .unwrap();
        if records.len() == 1
            && records.values().all(|exchange| {
                exchange
                    .metrics
                    .as_ref()
                    .is_some_and(|m| m.response_size_bytes == expected.len())
                    && matches!(
                        exchange.flow.last(),
                        Some(RequestFlowEvent::Completed { status: 200, .. })
                    )
            })
        {
            break;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "terminal capture timed out"
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    app.operation(
        Method::POST,
        "/admin/sessions/save",
        &token,
        json!({"path":"captured.json"}),
    )
    .await;
    let saved_path = directory.join("storage/captured.json");
    let saved: Value = serde_json::from_slice(&std::fs::read(&saved_path).unwrap()).unwrap();
    let exchanges: BTreeMap<String, Exchange> = serde_json::from_value(saved.clone()).unwrap();
    assert_eq!(exchanges.len(), 1);
    let exchange = exchanges.values().next().unwrap();
    assert_eq!(exchange.response.as_ref().unwrap().status, 200);
    assert_eq!(
        exchange.response.as_ref().unwrap().body,
        expected[..cap.min(expected.len())]
    );
    assert!(exchange.tags.iter().any(|tag| tag == "streamed"));
    assert_eq!(
        exchange.metrics.as_ref().unwrap().response_size_bytes,
        expected.len()
    );
    let headers = &exchange.response.as_ref().unwrap().headers;
    assert_eq!(headers.get("content-type").map(String::as_str), mime);
    assert!(
        headers.iter().any(
            |(name, value)| name.eq_ignore_ascii_case("content-encoding") && value == encoding
        )
    );
    assert!(
        headers
            .iter()
            .any(|(name, value)| name.eq_ignore_ascii_case("x-origin-marker")
                && value == "unchanged")
    );
    assert!(exchange.flow.iter().any(|event| matches!(
        event,
        RequestFlowEvent::ResponseReceived { status: 200, .. }
    )));
    assert!(matches!(
        exchange.flow.last(),
        Some(RequestFlowEvent::Completed { status: 200, .. })
    ));
    app.stop();
    drop(client);
    drop(unused_udp);

    let app = Application::start(&directory, port).await;
    app.auth(&token).await;
    app.operation(
        Method::POST,
        "/admin/sessions/load",
        &token,
        json!({"path":"captured.json"}),
    )
    .await;
    assert_eq!(app.sessions(&token).await["total"], 1);
    app.operation(
        Method::POST,
        "/admin/sessions/save",
        &token,
        json!({"path":"restored.json"}),
    )
    .await;
    let restored: Value =
        serde_json::from_slice(&std::fs::read(directory.join("storage/restored.json")).unwrap())
            .unwrap();
    assert_eq!(
        restored, saved,
        "restart must preserve every exchange field"
    );
    let decoded: BTreeMap<String, Exchange> = serde_json::from_value(restored).unwrap();
    assert_eq!(
        decoded
            .values()
            .next()
            .unwrap()
            .response
            .as_ref()
            .unwrap()
            .body,
        expected[..cap.min(expected.len())]
    );
    app.operation(Method::DELETE, "/admin/sessions", &token, json!({}))
        .await;
    assert_eq!(app.sessions(&token).await["total"], 0);
    app.operation(
        Method::POST,
        "/admin/sessions/save",
        &token,
        json!({"path":"captured.json"}),
    )
    .await;
    app.stop();

    let replacement_token = uuid::Uuid::new_v4().to_string();
    configure(&directory, port, udp_port, &replacement_token, cap);
    let app = Application::start(&directory, port).await;
    app.auth(&replacement_token).await;
    assert_eq!(
        app.client
            .get(format!("{}/admin/sessions", app.base))
            .bearer_auth(&token)
            .send()
            .await
            .unwrap()
            .status(),
        StatusCode::UNAUTHORIZED
    );
    app.operation(
        Method::POST,
        "/admin/sessions/load",
        &replacement_token,
        json!({"path":"captured.json"}),
    )
    .await;
    assert_eq!(app.sessions(&replacement_token).await["total"], 0);
    app.stop();
    origin.abort();
    assert!(origin.await.unwrap_err().is_cancelled());
    std::fs::remove_dir_all(directory).unwrap();
}
