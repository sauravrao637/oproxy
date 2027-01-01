//! Which requests become sessions, and which addresses the web UI may reach.

#[path = "common/application.rs"]
mod application;
#[path = "common/raw_http.rs"]
#[allow(dead_code, reason = "this test needs only some of it")]
mod raw_http;

use application::Application;
use raw_http::{Framing, Message};
use reqwest::{Client, Method, Proxy, StatusCode};
use serde_json::{Value, json};
use std::time::Duration;
use tokio::io::{AsyncWriteExt, BufReader};

const TOKEN: &str = "a-token-for-tests-of-oproxy-0123456789";

async fn admin(app: &Application, method: Method, path: &str, body: Value) -> (StatusCode, Value) {
    let url = format!("{}{path}", app.base);
    let request = app.client.request(method, url).bearer_auth(TOKEN);
    let response = request.json(&body).send().await.unwrap();
    let status = response.status();
    (status, response.json().await.unwrap_or_default())
}

fn client_of(app: &Application) -> Client {
    let client = Client::builder().proxy(Proxy::http(&app.base).unwrap());
    let client = client.redirect(reqwest::redirect::Policy::none());
    client.timeout(Duration::from_secs(3)).build().unwrap()
}

/// People look for these first when a rule surprises them.
#[tokio::test]
async fn requests_that_a_rule_answers_are_recorded() {
    let (app, directory) = Application::with_settings(json!({})).await;
    let everything = |host: &str| json!({"host": host, "mode": "glob"});
    let block = json!({"name": "no", "action": "block", "location": everything("blocked.test")});
    let redirect = json!({
        "name": "elsewhere", "applies_to": "request", "location": everything("moved.test"),
        "actions": [{"type": "redirect", "status": 302, "location": "http://new.test/"}],
    });
    for (path, rule) in [
        ("/admin/access-rules", block),
        ("/admin/rule-sets", redirect),
    ] {
        let (status, answer) = admin(&app, Method::POST, path, rule).await;
        assert!(status.is_success(), "{path}: {answer}");
    }

    let client = client_of(&app);
    let send = async |url: &str| client.get(url).send().await.unwrap().status().as_u16();
    assert_eq!(send("http://blocked.test/a").await, 403);
    assert_eq!(send("http://moved.test/b").await, 302);
    let sessions = app.finished_sessions(2).await;
    for (host, status, reason) in [
        ("blocked.test", 403, "access_denied"),
        ("moved.test", 302, "rewrite_redirect"),
    ] {
        let session = sessions.iter().find(|s| s["request"]["host"] == host);
        let session = session.unwrap_or_else(|| panic!("{host} is missing: {sessions:#?}"));
        assert_eq!(session["response"]["status"], status);
        let flow = session["flow"].as_array().unwrap();
        assert!(flow.iter().any(|e| e["reason"] == reason), "{flow:#?}");
    }

    // The capture filter still decides what is recorded.
    let filter = json!({"enabled": true, "mode": "denylist", "hosts": ["*.test"]});
    let (status, answer) = admin(&app, Method::POST, "/admin/capture-filter", filter).await;
    assert!(status.is_success(), "{answer}");
    assert_eq!(send("http://blocked.test/c").await, 403);
    assert_eq!(send("http://moved.test/d").await, 302);
    assert_eq!(app.finished_sessions(2).await, sessions);

    drop(app);
    let _ = std::fs::remove_dir_all(directory);
}

/// Compose, replays and webhooks of a shared oproxy reach private addresses only if
/// its owner allows it. The choice applies at once and outlives a restart.
#[tokio::test]
async fn private_addresses_can_be_allowed_while_it_runs() {
    let settings = json!({"admin_token": TOKEN, "allow_remote_admin": true});
    let (mut app, directory) = Application::with_settings(settings).await;
    let port = app.base.rsplit(':').next().unwrap().parse().unwrap();
    let origin = axum::Router::new().fallback(|| async { "private" });
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}/", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, origin).await });
    let compose = json!({"method": "GET", "url": url, "headers": {}});
    let send =
        async |app: &Application| admin(app, Method::POST, "/admin/forward", compose.clone()).await;
    let allow = async |app: &Application, allow: bool| {
        let change = json!({"allow_private_admin_egress": allow});
        let (status, answer) = admin(app, Method::POST, "/admin/config/reload", change).await;
        assert!(status.is_success(), "{answer}");
        assert_eq!(answer["allow_private_admin_egress"], allow);
    };

    let (status, answer) = send(&app).await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    let error = answer["error"].as_str().unwrap();
    assert!(error.contains("Settings can allow it"), "{error}");
    // A choice made in Settings wins over the variable.
    assert!(!error.contains("OPROXY_"), "{error}");

    allow(&app, true).await;
    let (_, answer) = send(&app).await;
    assert_eq!(answer["body"], "private", "{answer}");

    drop(app);
    app = Application::start(&directory, port, &[]).await;
    let (_, answer) = send(&app).await;
    assert_eq!(answer["body"], "private", "{answer}");
    let (_, config) = admin(&app, Method::GET, "/admin/config", Value::Null).await;
    assert_eq!(config["allow_private_admin_egress"], true);
    // Reading the config file again leaves the choice alone.
    let (_, answer) = admin(&app, Method::POST, "/admin/config/reload", json!({})).await;
    assert_eq!(answer["allow_private_admin_egress"], true);

    std::fs::write(directory.join("config.json"), "port: many").unwrap();
    let (status, answer) = admin(&app, Method::POST, "/admin/config/reload", json!({})).await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    assert!(
        answer["error"].as_str().unwrap().contains("config.json"),
        "{answer}"
    );

    allow(&app, false).await;
    assert_eq!(send(&app).await.0, StatusCode::FORBIDDEN);

    drop(app);
    let _ = std::fs::remove_dir_all(directory);
}

/// Clients end most live streams, and a download can be given up as well.
#[tokio::test]
async fn replies_that_clients_leave_show_how_much_arrived() {
    use axum::{body::Body, http::header::CONTENT_TYPE};
    use futures_util::{StreamExt, stream};
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let origin = listener.local_addr().unwrap();
    let reply = async |uri: axum::http::Uri| {
        let start = stream::iter([Ok::<_, std::io::Error>("a".repeat(100))]);
        let mime = uri.path().trim_start_matches('/').to_string();
        let body = Body::from_stream(start.chain(stream::pending()));
        ([(CONTENT_TYPE, mime)], body)
    };
    let router = axum::Router::new().fallback(reply);
    tokio::spawn(async move { axum::serve(listener, router).await });

    for (limit, mime, kept, tags) in [
        (60, "text/event-stream", 60, json!(["response-cut"])),
        (100, "text/event-stream", 100, json!([])),
        (60, "text/plain", 0, json!(["response-cut"])),
        (100, "text/plain", 0, json!([])),
    ] {
        let (app, directory) = Application::with_settings(json!({"max_body_bytes": limit})).await;
        let url = format!("http://{origin}/{mime}");
        let mut reply = client_of(&app).get(url).send().await.unwrap();
        assert_eq!(reply.chunk().await.unwrap().unwrap().len(), 100);
        drop(reply);
        let session = &app.finished_sessions(1).await[0];
        assert_eq!(session["response"]["status"], 499);
        let body = session["response"]["body"].as_str().unwrap();
        assert_eq!(body.len(), kept, "{limit} {mime}");
        assert_eq!(
            session["metrics"]["response_size_bytes"], 100,
            "{limit} {mime}"
        );
        assert_eq!(session["tags"], tags, "{limit} {mime}");
        drop(app);
        let _ = std::fs::remove_dir_all(directory);
    }
}

/// It would look as if the client still waited.
#[tokio::test]
async fn a_dropped_reply_of_a_rule_ends_its_session() {
    let (app, directory) = Application::with_settings(json!({})).await;
    let location = json!({"host": "moved.test", "mode": "glob"});
    let redirect = json!({
        "name": "elsewhere", "applies_to": "request", "location": location,
        "actions": [{"type": "redirect", "status": 302, "location": "http://new.test/"}],
    });
    let breakpoint = json!({"location": location, "bp_type": "Response", "enabled": true});
    for (path, rule) in [
        ("/admin/rule-sets", redirect),
        ("/admin/breakpoints", breakpoint),
    ] {
        let (status, answer) = admin(&app, Method::POST, path, rule).await;
        assert!(status.is_success(), "{path}: {answer}");
    }

    let client = client_of(&app);
    let reply = async { client.get("http://moved.test/").send().await.unwrap() };
    let drop_it = async {
        let pending = "/admin/breakpoints/pending";
        loop {
            let (_, held) = admin(&app, Method::GET, pending, Value::Null).await;
            if let Some(id) = held[0]["id"].as_str() {
                let path = format!("{pending}/{id}/resolve");
                // None of these may let it go on unchanged.
                for unclear in [json!({"action": "abort"}), json!({"action": "modify"})] {
                    let (status, _) = admin(&app, Method::POST, &path, unclear).await;
                    assert_eq!(status, 422);
                }
                let (status, answer) =
                    admin(&app, Method::POST, &path, json!({"action": "drop"})).await;
                assert!(status.is_success(), "{answer}");
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    };
    let drop_it = tokio::time::timeout(Duration::from_secs(5), drop_it);
    let (reply, dropped) = tokio::join!(reply, drop_it);
    dropped.expect("the breakpoint held nothing");
    assert_eq!(reply.status(), 403);
    let session = &app.finished_sessions(1).await[0];
    assert_eq!(session["response"]["status"], 403, "{session:#}");
    drop(app);
    let _ = std::fs::remove_dir_all(directory);
}

/// Clients that open the web UI by its address do not name it in the handshake.
#[tokio::test]
async fn the_web_ui_has_a_certificate_for_its_address() {
    let https_port = application::free_port();
    let (app, directory) = Application::with_settings(json!({"https_port": https_port})).await;
    let ca = app
        .client
        .get(format!("{}/admin/ca", app.base))
        .send()
        .await;
    let ca = ca.unwrap().bytes().await.unwrap();
    let ca = reqwest::Certificate::from_pem(&ca).unwrap();
    let client = Client::builder().no_proxy().tls_certs_only([ca]);
    let client = client.build().unwrap();
    for host in ["127.0.0.1", "localhost"] {
        let url = format!("https://{host}:{https_port}/health");
        let answer = client.get(&url).send().await;
        assert!(answer.is_ok(), "{url}: {answer:?}");
    }
    drop(app);
    let _ = std::fs::remove_dir_all(directory);
}

/// Calls report their result after the body, so it is part of what the server said.
#[tokio::test]
async fn trailers_are_part_of_a_session() {
    let (app, directory) = Application::with_settings(json!({})).await;
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let origin = listener.local_addr().unwrap();
    tokio::spawn(async move {
        while let Ok((stream, _)) = listener.accept().await {
            let mut stream = BufReader::new(stream);
            Message::read(&mut stream, |_| false).await;
            let header = |name: &str, value: &str| (name.to_string(), value.as_bytes().to_vec());
            let reply = Message {
                start: "HTTP/1.1 200 OK".into(),
                headers: vec![header("trailer", "x-checksum")],
                body: b"body".to_vec(),
                trailers: vec![header("x-checksum", "abc")],
            };
            let _ = stream.write_all(&reply.encode(Framing::Chunked(4))).await;
        }
    });
    let client = client_of(&app);
    let send = async || {
        client
            .get(format!("http://{origin}/"))
            .send()
            .await
            .unwrap()
    };
    send().await.bytes().await.unwrap();
    // A rule for the body makes oproxy wait for all of the reply.
    let rule = json!({
        "name": "change", "applies_to": "response", "location": {"host": "*", "mode": "glob"},
        "actions": [{"type": "replace_body", "pattern": "body", "replacement": "text"}],
    });
    let (status, answer) = admin(&app, Method::POST, "/admin/rule-sets", rule).await;
    assert!(status.is_success(), "{answer}");
    assert_eq!(send().await.text().await.unwrap(), "text");

    for session in app.finished_sessions(2).await {
        let trailers = &session["response"]["trailers"];
        assert_eq!(trailers["x-checksum"], "abc", "{session:#}");
    }

    drop(app);
    let _ = std::fs::remove_dir_all(directory);
}
