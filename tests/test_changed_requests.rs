//! Every way to change a request, through every way to send one.
//!
//! The server must receive the change, and the session must show what the
//! server received. Both are compared as a whole, so a change that is lost or
//! that spoils another part of the request fails.

#[path = "common/application.rs"]
mod application;

use application::Application;
use axum::{Router, extract::Request, serve::Listener};
use reqwest::{Client, Method, Url};
use serde_json::{Value, json};
use std::{io, net::SocketAddr, path::PathBuf, sync::Arc, time::Duration};
use tokio::{
    net::{TcpListener, TcpStream},
    sync::mpsc,
};
use tokio_rustls::{TlsAcceptor, server::TlsStream};

/// The parts of a request that a user can change.
#[derive(Clone, Debug, PartialEq)]
struct Message {
    method: String,
    host: String,
    target: String,
    mark: Option<String>,
    body: String,
}

/// A server that reports what it receives.
struct Origin {
    address: String,
    received: mpsc::UnboundedReceiver<Message>,
}

impl Origin {
    async fn start(tls: bool) -> Self {
        let (report, received) = mpsc::unbounded_channel();
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap().to_string();
        let app = Router::new().fallback(move |request: Request| {
            let report = report.clone();
            async move {
                let (head, body) = request.into_parts();
                let header = |name| {
                    let value = head.headers.get(name)?;
                    Some(value.to_str().unwrap().to_string())
                };
                let mut message = Message {
                    method: head.method.to_string(),
                    host: header("host").unwrap(),
                    target: head.uri.to_string(),
                    mark: header("x-mark"),
                    body: String::new(),
                };
                let body = axum::body::to_bytes(body, 1024).await;
                message.body = String::from_utf8(body.unwrap().to_vec()).unwrap();
                report.send(message).unwrap();
                "ok"
            }
        });
        if tls {
            let listener = TlsListener::new(listener);
            tokio::spawn(async move { axum::serve(listener, app).await });
        } else {
            tokio::spawn(async move { axum::serve(listener, app).await });
        }
        Self { address, received }
    }
}

struct TlsListener {
    tcp: TcpListener,
    tls: TlsAcceptor,
}

impl TlsListener {
    fn new(tcp: TcpListener) -> Self {
        let identity = rcgen::generate_simple_self_signed(["127.0.0.1".to_string()]).unwrap();
        let key = rustls::pki_types::PrivatePkcs8KeyDer::from(identity.signing_key.serialize_der());
        let provider = Arc::new(rustls::crypto::aws_lc_rs::default_provider());
        let config = rustls::ServerConfig::builder_with_provider(provider)
            .with_safe_default_protocol_versions()
            .unwrap()
            .with_no_client_auth()
            .with_single_cert(vec![identity.cert.der().clone()], key.into())
            .unwrap();
        Self {
            tcp,
            tls: TlsAcceptor::from(Arc::new(config)),
        }
    }
}

impl Listener for TlsListener {
    type Io = TlsStream<TcpStream>;
    type Addr = SocketAddr;

    async fn accept(&mut self) -> (Self::Io, Self::Addr) {
        loop {
            let (stream, address) = Listener::accept(&mut self.tcp).await;
            if let Ok(stream) = self.tls.accept(stream).await {
                return (stream, address);
            }
        }
    }

    fn local_addr(&self) -> io::Result<Self::Addr> {
        self.tcp.local_addr()
    }
}

/// Something that changes requests to `/api/*`, and how.
struct Change {
    name: &'static str,
    by: By,
    expect: fn(&mut Message, other_host: &str),
}

enum By {
    /// A rewrite rule action. `OTHER` stands for the second server.
    Rule(Value),
    /// A Lua script.
    Script(&'static str),
    /// A user, while a breakpoint holds the request.
    Hand(fn(&mut Value)),
}

fn changes() -> Vec<Change> {
    let change = |name, by, expect| Change { name, by, expect };
    vec![
        change(
            "rule sets a header",
            By::Rule(json!({"type": "set_header", "name": "x-mark", "value": "new"})),
            |m, _| m.mark = Some("new".into()),
        ),
        change(
            "rule removes a header",
            By::Rule(json!({"type": "remove_header", "name": "x-mark"})),
            |m, _| m.mark = None,
        ),
        change(
            "rule replaces body text",
            By::Rule(json!({"type": "replace_body", "pattern": "old", "replacement": "newer"})),
            |m, _| m.body = "newer body".into(),
        ),
        change(
            "rule changes the path",
            By::Rule(
                json!({"type": "set_path", "pattern": "^/api/old", "replacement": "/api/new"}),
            ),
            |m, _| m.target = "/api/new?a=1&b=".into(),
        ),
        change(
            "rule sets a query parameter",
            By::Rule(json!({"type": "set_query_param", "name": "a", "value": "2"})),
            |m, _| m.target = "/api/old?a=2&b=".into(),
        ),
        change(
            "rule removes a query parameter",
            By::Rule(json!({"type": "remove_query_param", "name": "a"})),
            |m, _| m.target = "/api/old?b=".into(),
        ),
        change(
            "rule changes the host",
            By::Rule(json!({"type": "set_host", "value": "OTHER"})),
            |m, other| m.host = other.into(),
        ),
        change(
            "script changes everything but the host",
            By::Script(
                r#"if request then
                    request.method = "PUT"
                    request.uri = string.gsub(request.uri, "old", "new")
                    request.headers["x-mark"] = "new"
                    request.body = "from a script"
                end"#,
            ),
            |m, _| {
                m.method = "PUT".into();
                m.target = "/api/new?a=1&b=".into();
                m.mark = Some("new".into());
                m.body = "from a script".into();
            },
        ),
        change(
            "script removes a header",
            By::Script(r#"if request then request.headers["x-mark"] = nil end"#),
            |m, _| m.mark = None,
        ),
        change("user leaves it alone", By::Hand(|_| {}), |_, _| {}),
        change(
            "user changes everything but the host",
            By::Hand(|request| {
                let uri = request["uri"].as_str().unwrap().replace("old", "new");
                request["uri"] = uri.into();
                request["method"] = "PUT".into();
                request["headers"]["x-mark"] = "new".into();
                request["body"] = "typed by hand".into();
            }),
            |m, _| {
                m.method = "PUT".into();
                m.target = "/api/new?a=1&b=".into();
                m.mark = Some("new".into());
                m.body = "typed by hand".into();
            },
        ),
    ]
}

#[derive(Clone, Copy, Debug)]
enum Sender {
    Client,
    Compose,
}

/// oproxy with a client that uses it as its proxy.
struct Proxy {
    app: Application,
    client: Client,
    directory: PathBuf,
}

impl Proxy {
    async fn start() -> Self {
        let directory = std::env::temp_dir().join(format!("oproxy-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&directory).unwrap();
        let free = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = free.local_addr().unwrap().port();
        drop(free);
        let config = json!({
            "port": port, "bind_host": "127.0.0.1", "advertised_host": "127.0.0.1",
            "storage_path": directory.join("storage"), "update_check": false,
            "mitm": {"enabled": true, "root_ca_path": directory.join("certs")},
            "log": {"dir": directory.join("logs")},
        });
        std::fs::write(directory.join("config.json"), config.to_string()).unwrap();
        // The test server's certificate is self-signed.
        let app =
            Application::start(&directory, port, &[("OPROXY_INSECURE_UPSTREAM", "true")]).await;
        let client = Client::builder()
            .proxy(reqwest::Proxy::all(&app.base).unwrap())
            .danger_accept_invalid_certs(true)
            .timeout(Duration::from_secs(10))
            .build()
            .unwrap();
        Self {
            app,
            client,
            directory,
        }
    }

    async fn admin(&self, method: Method, path: &str, body: Value) -> Value {
        let url = format!("{}{path}", self.app.base);
        let request = self.app.client.request(method, &url).json(&body);
        let response = request.send().await.unwrap();
        let status = response.status();
        let text = response.text().await.unwrap();
        assert!(status.is_success(), "{url}: {status} {text}");
        serde_json::from_str(&text).unwrap_or(Value::Null)
    }

    /// Sets up a change and returns the list it was added to.
    async fn add(&self, by: &By, other: &str) -> &'static str {
        let location = json!({"path": "/api/*", "mode": "glob", "methods": []});
        let (list, item) = match by {
            By::Rule(action) => {
                let action = action.to_string().replace("OTHER", other);
                let action: Value = serde_json::from_str(&action).unwrap();
                let rule = json!({
                    "name": "change", "applies_to": "request",
                    "location": location, "actions": [action],
                });
                ("/admin/rule-sets", rule)
            }
            By::Script(code) => (
                "/admin/scripts",
                json!({"name": "change", "code": code, "enabled": true}),
            ),
            By::Hand(_) => (
                "/admin/breakpoints",
                json!({"location": location, "bp_type": "Request", "enabled": true}),
            ),
        };
        self.admin(Method::POST, list, item).await;
        list
    }

    async fn clear(&self, list: &str) {
        let items = self.admin(Method::GET, list, Value::Null).await;
        for item in items.as_array().unwrap() {
            let item = format!("{list}/{}", item["id"].as_str().unwrap());
            self.admin(Method::DELETE, &item, Value::Null).await;
        }
        self.admin(Method::DELETE, "/admin/sessions", Value::Null)
            .await;
    }

    async fn send(&self, sender: Sender, url: &str) {
        match sender {
            Sender::Client => {
                let request = self.client.post(url).header("x-mark", "old");
                let response = request.body("old body").send().await.unwrap();
                assert_eq!(response.text().await.unwrap(), "ok");
            }
            Sender::Compose => {
                let request = json!({
                    "method": "POST", "url": url,
                    "headers": {"x-mark": "old"}, "body": "old body",
                });
                let reply = self.admin(Method::POST, "/admin/forward", request).await;
                assert_eq!(reply["body"], "ok");
            }
        }
    }

    /// Waits for the breakpoint to hold a request, then releases it edited.
    async fn release(&self, edit: fn(&mut Value)) {
        let pending = "/admin/breakpoints/pending";
        let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        let mut held = loop {
            let mut requests = self.admin(Method::GET, pending, Value::Null).await;
            if let Some(held) = requests.get_mut(0) {
                break held.take();
            }
            assert!(tokio::time::Instant::now() < deadline, "nothing was held");
            tokio::time::sleep(Duration::from_millis(20)).await;
        };
        edit(&mut held["context"]["Request"]);
        self.admin(
            Method::POST,
            &format!("{pending}/{}/resolve", held["id"].as_str().unwrap()),
            json!({"action": "modify", "context": held["context"]}),
        )
        .await;
    }

    /// The only session, as the API returns it.
    async fn session(&self) -> Value {
        let list = "/admin/sessions?include_bodies=true";
        let mut sessions = self.admin(Method::GET, list, Value::Null).await;
        assert_eq!(sessions["total"], 1, "{sessions:#}");
        sessions["sessions"][0].take()
    }
}

impl Drop for Proxy {
    fn drop(&mut self) {
        let _ = self.app.child.kill();
        let _ = self.app.child.wait();
        let _ = std::fs::remove_dir_all(&self.directory);
    }
}

fn recorded(session: &Value) -> Message {
    let request = &session["request"];
    let text = |name: &str| request[name].as_str().unwrap().to_string();
    let url = Url::parse(&text("uri")).unwrap();
    Message {
        method: text("method"),
        host: format!("{}:{}", url.host_str().unwrap(), url.port().unwrap()),
        target: format!("{}?{}", url.path(), url.query().unwrap()),
        mark: request["headers"]["x-mark"].as_str().map(str::to_string),
        body: text("body"),
    }
}

#[tokio::test]
async fn changed_requests_are_sent_and_recorded_as_changed() {
    let proxy = Proxy::start().await;
    let mut failures = Vec::new();
    for scheme in ["http", "https"] {
        let mut origin = Origin::start(scheme == "https").await;
        let mut other = Origin::start(scheme == "https").await;
        let url = format!("{scheme}://{}/api/old?a=1&b=", origin.address);
        for change in changes() {
            for sender in [Sender::Client, Sender::Compose] {
                let list = proxy.add(&change.by, &other.address).await;
                if let By::Hand(edit) = change.by {
                    tokio::join!(proxy.send(sender, &url), proxy.release(edit));
                } else {
                    proxy.send(sender, &url).await;
                }
                let mut expected = Message {
                    method: "POST".into(),
                    host: origin.address.clone(),
                    target: "/api/old?a=1&b=".into(),
                    mark: Some("old".into()),
                    body: "old body".into(),
                };
                (change.expect)(&mut expected, &other.address);

                let received = tokio::select! {
                    message = origin.received.recv() => message.unwrap(),
                    message = other.received.recv() => message.unwrap(),
                };
                let recorded = recorded(&proxy.session().await);
                for (what, actual) in [("sent", received), ("recorded", recorded)] {
                    if actual != expected {
                        let name = change.name;
                        failures.push(format!(
                            "{name}, {scheme} from {sender:?}, {what}:\n  {actual:?}\n  expected\n  {expected:?}"
                        ));
                    }
                }
                proxy.clear(list).await;
            }
        }
    }
    assert!(
        failures.is_empty(),
        "{} problems\n{}",
        failures.len(),
        failures.join("\n")
    );
}

#[tokio::test]
async fn held_and_composed_requests_are_inspected() {
    let proxy = Proxy::start().await;
    let origin = Origin::start(false).await;
    let url = format!("http://{}/api/me", origin.address);
    // {"alg":"HS256"} . {"sub":"dev"} . signature
    let token = "Bearer eyJhbGciOiJIUzI1NiJ9.eyJzdWIiOiJkZXYifQ.c2ln";
    let list = proxy.add(&By::Hand(|_| {}), "").await;

    let held = proxy.client.get(&url).header("authorization", token);
    let (reply, ()) = tokio::join!(held.send(), proxy.release(|_| {}));
    assert!(reply.unwrap().status().is_success());
    let session = proxy.session().await;
    assert_eq!(session["inspector_data"]["jwt"]["claims"]["sub"], "dev");
    proxy.clear(list).await;

    let request = json!({"method": "GET", "url": url, "headers": {"authorization": token}});
    proxy.admin(Method::POST, "/admin/forward", request).await;
    let session = proxy.session().await;
    assert_eq!(session["inspector_data"]["jwt"]["claims"]["sub"], "dev");
}
