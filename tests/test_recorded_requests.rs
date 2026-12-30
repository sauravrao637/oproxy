//! Which requests become sessions, and which addresses the web UI may reach.

#[path = "common/application.rs"]
mod application;

use application::Application;
use reqwest::{Client, Method, Proxy, StatusCode};
use serde_json::{Value, json};
use std::time::Duration;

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
    let recorded = async || {
        let path = "/admin/sessions?include_bodies=true";
        let (_, mut answer) = admin(&app, Method::GET, path, Value::Null).await;
        let Value::Array(sessions) = answer["sessions"].take() else {
            panic!("{answer}");
        };
        sessions
    };
    assert_eq!(send("http://blocked.test/a").await, 403);
    assert_eq!(send("http://moved.test/b").await, 302);
    let sessions = recorded().await;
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
    assert_eq!(recorded().await.len(), sessions.len());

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

    allow(&app, true).await;
    let (_, answer) = send(&app).await;
    assert_eq!(answer["body"], "private", "{answer}");

    drop(app);
    app = Application::start(&directory, port, &[]).await;
    let (_, answer) = send(&app).await;
    assert_eq!(answer["body"], "private", "{answer}");
    let (_, config) = admin(&app, Method::GET, "/admin/config", Value::Null).await;
    assert_eq!(config["allow_private_admin_egress"], true);

    allow(&app, false).await;
    assert_eq!(send(&app).await.0, StatusCode::FORBIDDEN);

    drop(app);
    let _ = std::fs::remove_dir_all(directory);
}

/// Clients that open the web UI by its address do not name it in the handshake.
#[tokio::test]
async fn the_web_ui_has_a_certificate_for_its_address() {
    let free = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let https_port = free.local_addr().unwrap().port();
    drop(free);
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
