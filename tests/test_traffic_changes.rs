//! Every way to change traffic, through every way to send it.
//!
//! The other side must receive the change, and the session must show what it
//! received. Messages are compared as a whole, so a change that is lost or that
//! spoils another part fails.

#[path = "common/application.rs"]
mod application;
#[path = "common/tls.rs"]
mod tls;

use application::Application;
use axum::{Router, body::Body, extract::Request, response::IntoResponse, serve::Listener};
use futures_util::{SinkExt, StreamExt};
use reqwest::{Client, Method, Url};
use serde_json::{Value, json};
use std::{io, net::SocketAddr, path::PathBuf, time::Duration};
use tokio::{
    net::{TcpListener, TcpStream},
    sync::mpsc,
};
use tokio_rustls::{TlsAcceptor, server::TlsStream};

/// Repetitions that make a reply larger than oproxy holds in these tests.
const LARGE: usize = 20_000;

/// "old reply", compressed.
const GZIPPED: &[u8] = &[
    31, 139, 8, 0, 0, 0, 0, 0, 2, 255, 203, 207, 73, 81, 40, 74, 45, 200, 169, 4, 0, 18, 179, 72,
    161, 9, 0, 0, 0,
];

/// The parts of a request that a user can change.
#[derive(Clone, Debug, PartialEq)]
struct Message {
    method: String,
    host: String,
    target: String,
    mark: Option<String>,
    body: String,
    /// Whether it carried `Proxy-Authorization`.
    proxy_credentials: bool,
}

/// The parts of a reply that a user can change.
#[derive(Clone, Debug, PartialEq)]
struct Reply {
    status: u64,
    mark: Option<String>,
    body: String,
}

/// A server that reports what it receives.
///
/// It replies "old reply", in the way that the path asks for.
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
                    proxy_credentials: header("proxy-authorization").is_some(),
                };
                let body = axum::body::to_bytes(body, 1024).await;
                message.body = String::from_utf8(body.unwrap().to_vec()).unwrap();
                report.send(message).unwrap();
                let chunks = |chunks: Vec<&'static str>| {
                    let chunks = chunks.into_iter().map(Ok::<_, io::Error>);
                    Body::from_stream(futures_util::stream::iter(chunks))
                };
                let mark = [("x-mark", "old")];
                match head.uri.path() {
                    "/api/chunked" => (mark, chunks(vec!["old", " reply"])).into_response(),
                    "/api/endless" => {
                        let first = futures_util::stream::iter([Ok::<_, io::Error>("old reply")]);
                        let body = first.chain(futures_util::stream::pending());
                        let mime = [("content-type", "text/event-stream")];
                        (mark, mime, Body::from_stream(body)).into_response()
                    }
                    "/api/gzip" => {
                        let encoding = [("content-encoding", "gzip")];
                        (mark, encoding, GZIPPED).into_response()
                    }
                    "/api/large" => (mark, "old reply".repeat(LARGE)).into_response(),
                    "/api/large-gzip" => {
                        let encoding = [("content-encoding", "gzip")];
                        (mark, encoding, "old reply".repeat(LARGE)).into_response()
                    }
                    "/api/large-chunked" => {
                        (mark, chunks(vec!["old reply"; LARGE])).into_response()
                    }
                    _ => (mark, "old reply").into_response(),
                }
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
        Self {
            tcp,
            tls: tls::self_signed(),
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

/// Something that changes traffic to `/api/*`, and how.
struct Change<T> {
    name: &'static str,
    by: By,
    expect: T,
}

/// Makes the expected request, given the address of the second server.
type EditRequest = fn(&mut Message, &str);

/// Which half of an exchange a change applies to.
#[derive(Clone, Copy)]
enum Side {
    Request,
    Response,
}

enum By {
    /// A rewrite rule action. `OTHER` stands for the second server.
    Rule(Value),
    /// A Lua script.
    Script(&'static str),
    /// A user, while a breakpoint holds the message.
    Hand(fn(&mut Value)),
}

fn request_changes() -> Vec<Change<EditRequest>> {
    let change = |name, by, expect: EditRequest| Change { name, by, expect };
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

fn reply_changes() -> Vec<Change<fn(&mut Reply)>> {
    let change = |name, by, expect: fn(&mut Reply)| Change { name, by, expect };
    vec![
        change(
            "rule sets the status",
            By::Rule(json!({"type": "set_status", "code": 418})),
            |r| r.status = 418,
        ),
        change(
            "rule sets a header",
            By::Rule(json!({"type": "set_header", "name": "x-mark", "value": "new"})),
            |r| r.mark = Some("new".into()),
        ),
        change(
            "rule removes a header",
            By::Rule(json!({"type": "remove_header", "name": "x-mark"})),
            |r| r.mark = None,
        ),
        change(
            "rule replaces body text",
            By::Rule(json!({"type": "replace_body", "pattern": "old", "replacement": "newer"})),
            |r| r.body = "newer reply".into(),
        ),
        change(
            "script changes everything",
            By::Script(
                r#"if response then
                    response.status = 418
                    response.headers["x-mark"] = nil
                    response.body = "from a script"
                end"#,
            ),
            |r| {
                r.status = 418;
                r.mark = None;
                r.body = "from a script".into();
            },
        ),
        change(
            "user changes everything",
            By::Hand(|reply| {
                reply["status"] = 418.into();
                reply["headers"]["x-mark"] = "new".into();
                reply["body"] = "typed by hand".into();
            }),
            |r| {
                r.status = 418;
                r.mark = Some("new".into());
                r.body = "typed by hand".into();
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
        let settings = json!({"max_body_bytes": 100_000, "stream_threshold_bytes": 1_000});
        let (app, directory) = Application::with_settings(settings).await;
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
    async fn add(&self, side: Side, by: &By, other: &str) -> &'static str {
        let (applies_to, holds) = match side {
            Side::Request => ("request", "Request"),
            Side::Response => ("response", "Response"),
        };
        let location = json!({"path": "/api/*", "mode": "glob", "methods": []});
        let (list, item) = match by {
            By::Rule(action) => {
                let action = action.to_string().replace("OTHER", other);
                let action: Value = serde_json::from_str(&action).unwrap();
                let rule = json!({
                    "name": "change", "applies_to": applies_to,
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
                json!({"location": location, "bp_type": holds, "enabled": true}),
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

    async fn send(&self, sender: Sender, url: &str) -> Reply {
        match sender {
            Sender::Client => {
                let request = self.client.post(url).header("x-mark", "old");
                let response = request.body("old body").send().await.unwrap();
                let mark = response.headers().get("x-mark");
                Reply {
                    status: response.status().as_u16().into(),
                    mark: mark.map(|value| value.to_str().unwrap().to_string()),
                    body: response.text().await.unwrap(),
                }
            }
            Sender::Compose => {
                let request = json!({
                    "method": "POST", "url": url,
                    "headers": {"x-mark": "old"}, "body": "old body",
                });
                let reply = self.admin(Method::POST, "/admin/forward", request).await;
                reply_in(&reply)
            }
        }
    }

    /// Waits for the breakpoint to hold a message, then releases it edited.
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
        let side = held["bp_type"].as_str().unwrap().to_string();
        edit(&mut held["context"][side]);
        self.admin(
            Method::POST,
            &format!("{pending}/{}/resolve", held["id"].as_str().unwrap()),
            json!({"action": "modify", "context": held["context"]}),
        )
        .await;
    }

    /// The only session.
    async fn session(&self) -> Value {
        self.sessions(1).await.remove(0)
    }

    /// The sessions, as the API returns them once they are complete. Recording
    /// happens in the background, so it can finish after the reply arrives.
    async fn sessions(&self, count: usize) -> Vec<Value> {
        let list = "/admin/sessions?include_bodies=true";
        let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        loop {
            let mut answer = self.admin(Method::GET, list, Value::Null).await;
            let sessions = answer["sessions"].as_array_mut().unwrap();
            if sessions.len() == count && sessions.iter().all(|s| s["response"].is_object()) {
                return std::mem::take(sessions);
            }
            assert!(tokio::time::Instant::now() < deadline, "{answer:#}");
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    }
}

impl Drop for Proxy {
    fn drop(&mut self) {
        let _ = self.app.child.kill();
        let _ = self.app.child.wait();
        let _ = std::fs::remove_dir_all(&self.directory);
    }
}

/// The reply in an API response.
fn reply_in(json: &Value) -> Reply {
    Reply {
        status: json["status"].as_u64().unwrap(),
        mark: json["headers"]["x-mark"].as_str().map(str::to_string),
        body: json["body"].as_str().unwrap().to_string(),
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
        proxy_credentials: false,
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
        for change in request_changes() {
            for sender in [Sender::Client, Sender::Compose] {
                let list = proxy.add(Side::Request, &change.by, &other.address).await;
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
                    proxy_credentials: false,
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
async fn changed_replies_are_received_and_recorded_as_changed() {
    let proxy = Proxy::start().await;
    let mut failures = Vec::new();
    for scheme in ["http", "https"] {
        let origin = Origin::start(scheme == "https").await;
        let paths = ["whole", "chunked"];
        let senders = [Sender::Client, Sender::Compose];
        for change in reply_changes() {
            for (path, sender) in paths.iter().flat_map(|path| senders.map(|s| (path, s))) {
                let url = format!("{scheme}://{}/api/{path}", origin.address);
                let list = proxy.add(Side::Response, &change.by, "").await;
                let received = if let By::Hand(edit) = change.by {
                    tokio::join!(proxy.send(sender, &url), proxy.release(edit)).0
                } else {
                    proxy.send(sender, &url).await
                };
                let mut expected = Reply {
                    status: 200,
                    mark: Some("old".into()),
                    body: "old reply".into(),
                };
                (change.expect)(&mut expected);
                let recorded = reply_in(&proxy.session().await["response"]);
                for (what, actual) in [("received", received), ("recorded", recorded)] {
                    if actual != expected {
                        let name = change.name;
                        failures.push(format!(
                            "{name}, {path} {scheme} to {sender:?}, {what}:\n  {actual:?}\n  expected\n  {expected:?}"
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

/// A reply that is too large to hold must arrive complete, and its session must
/// say that the rule did not apply.
#[tokio::test]
async fn replies_too_large_to_change_are_passed_on_and_marked() {
    let proxy = Proxy::start().await;
    let origin = Origin::start(false).await;
    let replace = By::Rule(json!({"type": "replace_body", "pattern": "old", "replacement": "new"}));
    for path in ["large", "large-chunked"] {
        let url = format!("http://{}/api/{path}", origin.address);
        let list = proxy.add(Side::Response, &replace, "").await;
        let reply = proxy.send(Sender::Client, &url).await;
        assert!(reply.body == "old reply".repeat(LARGE), "{path}");
        let session = proxy.session().await;
        assert_eq!(session["tags"], json!(["streamed", "body-rules-skipped"]));
        proxy.clear(list).await;

        // Without a rule there is nothing to mention.
        proxy.send(Sender::Client, &url).await;
        assert_eq!(proxy.session().await["tags"], json!(["streamed"]));
        proxy.clear(list).await;
    }
}

/// Nothing looks at an upload that is too large to hold, but its session must
/// still tell how large it was.
#[tokio::test]
async fn uploads_too_large_to_hold_are_marked_with_their_size() {
    const SIZE: usize = 200_000;
    let proxy = Proxy::start().await;
    let origin = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}/upload", origin.local_addr().unwrap());
    let count = |body: axum::body::Bytes| async move { body.len().to_string() };
    let app = Router::new().route("/upload", axum::routing::post(count));
    tokio::spawn(async move { axum::serve(origin, app).await });

    let reply = proxy.client.post(&url).body("x".repeat(SIZE)).send().await;
    assert_eq!(reply.unwrap().text().await.unwrap(), SIZE.to_string());
    let session = proxy.session().await;
    assert_eq!(session["tags"], json!(["streamed"]));
    assert_eq!(session["metrics"]["request_size_bytes"], json!(SIZE));
}

/// A replay repeats what was sent, so rules must not change it a second time.
#[tokio::test]
async fn replays_send_the_recorded_request_again() {
    let proxy = Proxy::start().await;
    let mut origin = Origin::start(false).await;
    let double = json!({"type": "replace_body", "pattern": "body", "replacement": "body body"});
    let list = proxy.add(Side::Request, &By::Rule(double), "").await;
    let url = format!("http://{}/api/old?a=1&b=", origin.address);
    let first = proxy.send(Sender::Client, &url).await;
    let sent = origin.received.recv().await.unwrap();
    assert_eq!(sent.body, "old body body");

    let playback = "/admin/playback";
    proxy.admin(Method::POST, playback, Value::Null).await;
    assert_eq!(origin.received.recv().await.unwrap(), sent);
    let sessions = proxy.sessions(2).await;
    let of_kind = |kind| sessions.iter().find(|session| session["source"] == kind);
    let replay = of_kind("playback").expect("a replay");
    assert_eq!(recorded(replay), sent);
    assert_eq!(reply_in(&replay["response"]), first);
    assert_eq!(replay["tags"], json!(["replay"]));
    proxy.clear(list).await;

    // A replay that fails shows why, like any other request.
    let closed = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}/", closed.local_addr().unwrap());
    drop(closed);
    proxy.send(Sender::Client, &url).await;
    proxy.admin(Method::POST, playback, Value::Null).await;
    for session in proxy.sessions(2).await {
        assert_eq!(session["response"]["status"], 502);
    }
}

/// Events must arrive as they happen even if a rule would like to change them.
#[tokio::test]
async fn live_events_are_never_held_back() {
    let proxy = Proxy::start().await;
    let origin = Origin::start(false).await;
    let url = format!("http://{}/api/endless", origin.address);
    let replace = By::Rule(json!({"type": "replace_body", "pattern": "old", "replacement": "new"}));
    proxy.add(Side::Response, &replace, "").await;
    let mut reply = proxy.client.post(&url).send().await.unwrap();
    assert_eq!(reply.chunk().await.unwrap().unwrap(), "old reply");
}

/// A script can replace a reply that it never saw, whatever its size.
#[tokio::test]
async fn a_large_reply_can_be_replaced() {
    let proxy = Proxy::start().await;
    let origin = Origin::start(false).await;
    let script = By::Script(r#"if response then response.body = "short" end"#);
    proxy.add(Side::Response, &script, "").await;
    let url = format!("http://{}/api/large", origin.address);
    assert_eq!(proxy.send(Sender::Client, &url).await.body, "short");
    let session = proxy.session().await;
    assert_eq!(reply_in(&session["response"]).body, "short");

    // The new body is not compressed, so the reply must not say that it is.
    let reply = proxy.client.post(url + "-gzip").send().await.unwrap();
    assert!(!reply.headers().contains_key("content-encoding"));
    assert_eq!(reply.text().await.unwrap(), "short");
}

/// An override replaces the address and nothing else: the server still sees
/// the name that it serves.
#[tokio::test]
async fn dns_overrides_change_only_the_address() {
    let proxy = Proxy::start().await;
    let set = |address: &str| {
        let entry = json!({"host": "Shop.Test", "ip": address});
        proxy.admin(Method::POST, "/admin/dns", entry)
    };
    for scheme in ["http", "https"] {
        let mut origin = Origin::start(scheme == "https").await;
        let host = origin.address.replace("127.0.0.1", "shop.test");
        let url = format!("{scheme}://{host}/api/old?a=1");
        for sender in [Sender::Client, Sender::Compose] {
            set("127.0.0.1").await;
            assert_eq!(proxy.send(sender, &url).await.body, "old reply");
            let received = origin.received.recv().await.unwrap();
            assert_eq!(received.host, host, "{scheme} from {sender:?}");
            let session = proxy.session().await;
            assert_eq!(recorded(&session), received);
            let mut flow = session["flow"].as_array().unwrap().iter();
            assert!(
                flow.any(|step| step["source"] == "dns_override"),
                "{sender:?}"
            );
            proxy.clear("/admin/breakpoints").await;

            // The open connection to the old address must not be used again.
            // Labels have at most 63 characters, so this name fails without asking DNS.
            set(&"a".repeat(64)).await;
            assert_eq!(proxy.send(sender, &url).await.status, 502);
            assert!(origin.received.try_recv().is_err());
            proxy.clear("/admin/breakpoints").await;
        }
    }
}

#[tokio::test]
async fn dns_overrides_apply_to_websockets() {
    let proxy = Proxy::start().await;
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let server = tokio::spawn(async move {
        let (stream, _) = listener.accept().await.unwrap();
        let mut request = vec![0; 1024];
        let length = stream.peek(&mut request).await.unwrap();
        let request = String::from_utf8_lossy(&request[..length]).to_lowercase();
        let mut socket = tokio_tungstenite::accept_async(stream).await.unwrap();
        socket.send("hello".into()).await.unwrap();
        while socket.next().await.is_some_and(|message| message.is_ok()) {}
        request
    });
    let entry = json!({"host": "shop.test", "ip": "127.0.0.1"});
    proxy.admin(Method::POST, "/admin/dns", entry).await;
    let request = json!({"url": format!("ws://shop.test:{port}/"), "headers": {}, "frames": []});
    let reply = proxy
        .admin(Method::POST, "/admin/forward/websocket", request)
        .await;
    assert_eq!(reply["frames"][0]["payload"], "hello", "{reply:#}");
    let request = server.await.unwrap();
    assert!(
        request.contains(&format!("host: shop.test:{port}\r\n")),
        "{request}"
    );
}

#[tokio::test]
async fn held_and_composed_requests_are_inspected() {
    let proxy = Proxy::start().await;
    let origin = Origin::start(false).await;
    let url = format!("http://{}/api/me", origin.address);
    // {"alg":"HS256"} . {"sub":"dev"} . signature
    let token = "Bearer eyJhbGciOiJIUzI1NiJ9.eyJzdWIiOiJkZXYifQ.c2ln";
    let list = proxy.add(Side::Request, &By::Hand(|_| {}), "").await;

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

/// The length is a fact, so a rule that gets it wrong must not break the reply.
#[tokio::test]
async fn a_wrong_length_does_not_break_replies() {
    let proxy = Proxy::start().await;
    let origin = Origin::start(false).await;
    let action = json!({"type": "set_header", "name": "Content-Length", "value": "5"});
    proxy.add(Side::Response, &By::Rule(action), "").await;
    let url = format!("http://{}/api", origin.address);
    assert_eq!(
        proxy.send(Sender::Client, &format!("{url}/old")).await.body,
        "old reply"
    );
    let gzip = proxy
        .client
        .get(format!("{url}/gzip"))
        .send()
        .await
        .unwrap();
    assert_eq!(gzip.headers()["content-encoding"], "gzip");
    assert_eq!(gzip.bytes().await.unwrap().as_ref(), GZIPPED);
    let large = proxy
        .client
        .get(format!("{url}/large"))
        .send()
        .await
        .unwrap();
    assert_eq!(large.text().await.unwrap().len(), "old reply".len() * LARGE);
}

/// Credentials for oproxy, or for the proxy of a recording, are not the server's.
#[tokio::test]
async fn proxy_credentials_never_reach_the_server() {
    let proxy = Proxy::start().await;
    let mut origin = Origin::start(false).await;
    let url = format!("http://{}/api/old", origin.address);
    let request = proxy
        .client
        .get(&url)
        .header("proxy-authorization", "Basic c2VjcmV0");
    request.send().await.unwrap();
    assert!(!origin.received.recv().await.unwrap().proxy_credentials);

    let mut session = proxy.session().await;
    session["request"]["headers"]["proxy-authorization"] = "Basic c2VjcmV0".into();
    let import = json!({"sessions": [session], "merge": false});
    proxy
        .admin(Method::POST, "/admin/sessions/import", import)
        .await;
    proxy
        .admin(Method::POST, "/admin/playback", Value::Null)
        .await;
    assert!(!origin.received.recv().await.unwrap().proxy_credentials);
}
