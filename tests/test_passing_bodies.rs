//! Bodies pass on as they arrive. oproxy waits for one only if a rule needs it, and
//! keeps as much of it as `max_body_bytes` allows for people to see.

#[path = "common/application.rs"]
mod application;
#[path = "common/raw_http.rs"]
#[allow(dead_code, reason = "this test only reads messages")]
mod raw_http;

use application::Application;
use raw_http::Message;
use serde_json::{Value, json};
use std::{future::Future, path::PathBuf, time::Duration};
use tokio::{
    io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader},
    net::{TcpListener, TcpStream},
    time::{Instant, sleep, timeout},
};

type Connection = BufReader<TcpStream>;

/// How much of a body oproxy may hold or keep.
const LIMIT: usize = 10_000;

/// Starts a server that handles every connection with `serve`.
async fn origin<F>(serve: fn(Connection) -> F) -> String
where
    F: Future<Output = ()> + Send + 'static,
{
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap().to_string();
    tokio::spawn(async move {
        while let Ok((stream, _)) = listener.accept().await {
            tokio::spawn(serve(BufReader::new(stream)));
        }
    });
    address
}

/// A server that tells how many bytes it received, and whether in chunks.
async fn count(mut stream: Connection) {
    while let Some(request) = Message::read(&mut stream, |_| false).await {
        let framing = match request.header("transfer-encoding") {
            Some(_) => "chunked",
            None => "length",
        };
        let answer = format!("{} {framing}", request.body.len());
        let reply = format!(
            "HTTP/1.1 200 OK\r\ncontent-length: {}\r\n\r\n{answer}",
            answer.len()
        );
        stream.write_all(reply.as_bytes()).await.unwrap();
    }
}

async fn read_line(stream: &mut Connection) -> String {
    let mut line = String::new();
    let read = timeout(Duration::from_secs(5), stream.read_line(&mut line));
    read.await.expect("a line arrives").unwrap();
    line.trim_end().to_string()
}

async fn skip_head(stream: &mut Connection) -> String {
    let start = read_line(stream).await;
    while !read_line(stream).await.is_empty() {}
    start
}

struct Proxy {
    app: Application,
    directory: PathBuf,
}

impl Proxy {
    async fn start() -> Self {
        let settings = json!({"max_body_bytes": LIMIT});
        let (app, directory) = Application::with_settings(settings).await;
        Self { app, directory }
    }

    /// Sends the head of a request.
    async fn request(&self, start: &str, origin: &str, headers: &str) -> Connection {
        let (method, path) = start.split_once(' ').unwrap();
        let address = self.app.base.trim_start_matches("http://");
        let mut client = BufReader::new(TcpStream::connect(address).await.unwrap());
        let head =
            format!("{method} http://{origin}{path} HTTP/1.1\r\nhost: {origin}\r\n{headers}\r\n");
        client.write_all(head.as_bytes()).await.unwrap();
        client
    }

    async fn add_rule(&self, applies_to: &str, location: Value, action: Value) {
        let rule = json!({
            "name": "change", "applies_to": applies_to,
            "location": location, "actions": [action],
        });
        let url = format!("{}/admin/rule-sets", self.app.base);
        let answer = self.app.client.post(url).json(&rule).send().await.unwrap();
        assert!(answer.status().is_success(), "{answer:?}");
    }

    /// The only session, once `condition` holds.
    async fn session(&self, condition: fn(&Value) -> bool) -> Value {
        let url = format!("{}/admin/sessions?include_bodies=true", self.app.base);
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            let answer = self.app.client.get(&url).send().await.unwrap();
            let mut answer: Value = answer.json().await.unwrap();
            if condition(&answer["sessions"][0]) {
                return answer["sessions"][0].take();
            }
            assert!(Instant::now() < deadline, "{answer:#}");
            sleep(Duration::from_millis(20)).await;
        }
    }

    async fn finished(&self) -> Value {
        self.session(|session| session["response"].is_object())
            .await
    }
}

impl Drop for Proxy {
    fn drop(&mut self) {
        let _ = self.app.child.kill();
        let _ = self.app.child.wait();
        let _ = std::fs::remove_dir_all(&self.directory);
    }
}

fn everything() -> Value {
    json!({"path": "/*", "mode": "glob", "methods": []})
}

fn replace(pattern: &str, replacement: &str) -> Value {
    json!({"type": "replace_body", "pattern": pattern, "replacement": replacement})
}

fn chunks(size: usize) -> String {
    let chunk = format!("{:x}\r\n{}\r\n", LIMIT / 2, "x".repeat(LIMIT / 2));
    chunk.repeat(size / (LIMIT / 2)) + "0\r\n\r\n"
}

/// Servers refuse uploads early, to spare the client from sending all of it.
#[tokio::test]
async fn a_server_may_answer_before_the_upload_is_complete() {
    let proxy = Proxy::start().await;
    let origin = origin(|mut stream| async move {
        skip_head(&mut stream).await;
        let refusal = b"HTTP/1.1 401 Unauthorized\r\ncontent-length: 2\r\n\r\nno";
        stream.write_all(refusal).await.unwrap();
        sleep(Duration::from_secs(10)).await;
    })
    .await;
    for headers in ["content-length: 5000\r\n", "transfer-encoding: chunked\r\n"] {
        let mut client = proxy.request("POST /", &origin, headers).await;
        assert!(skip_head(&mut client).await.contains("401"), "{headers}");
    }
}

#[tokio::test]
async fn both_sides_may_take_turns() {
    let proxy = Proxy::start().await;
    let origin = origin(|mut stream| async move {
        skip_head(&mut stream).await;
        let head = b"HTTP/1.1 200 OK\r\ntransfer-encoding: chunked\r\n\r\n";
        stream.write_all(head).await.unwrap();
        loop {
            let (size, data) = (read_line(&mut stream).await, read_line(&mut stream).await);
            let echo = format!("{size}\r\n{data}\r\n");
            stream.write_all(echo.as_bytes()).await.unwrap();
        }
    })
    .await;
    let headers = "transfer-encoding: chunked\r\n";
    let mut client = proxy.request("POST /", &origin, headers).await;
    skip_head(&mut client).await;
    for turn in ["one", "two", "six"] {
        let chunk = format!("3\r\n{turn}\r\n");
        client.write_all(chunk.as_bytes()).await.unwrap();
        assert_eq!(read_line(&mut client).await, "3");
        assert_eq!(read_line(&mut client).await, turn);
    }
}

/// The limit is for what oproxy keeps, not for what it passes on.
#[tokio::test]
async fn uploads_of_any_size_arrive_and_their_beginning_is_shown() {
    let origin = origin(count).await;
    let size = 4 * LIMIT;
    let by_length = format!("content-length: {size}\r\n");
    for (headers, body, framing) in [
        (&by_length[..], "x".repeat(size), "length"),
        ("transfer-encoding: chunked\r\n", chunks(size), "chunked"),
    ] {
        let proxy = Proxy::start().await;
        let mut client = proxy.request("POST /", &origin, headers).await;
        client.write_all(body.as_bytes()).await.unwrap();
        let reply = Message::read(&mut client, |_| false).await.unwrap();
        assert_eq!(reply.body, format!("{size} {framing}").as_bytes());

        let session = proxy.finished().await;
        assert_eq!(session["tags"], json!(["request-cut"]));
        assert_eq!(session["metrics"]["request_size_bytes"], json!(size));
        assert_eq!(session["request"]["body"], json!("x".repeat(LIMIT)));
    }
}

#[tokio::test]
async fn uploads_that_a_rule_needs_are_changed_or_marked() {
    let origin = origin(count).await;
    for (size, expected, tags) in [
        (LIMIT, format!("{} chunked", 2 * LIMIT), json!([])),
        (
            4 * LIMIT,
            format!("{} chunked", 4 * LIMIT),
            json!(["request-rules-skipped", "request-cut"]),
        ),
    ] {
        let proxy = Proxy::start().await;
        let rule = replace("x", "yy");
        proxy.add_rule("request", everything(), rule).await;
        let headers = "transfer-encoding: chunked\r\n";
        let mut client = proxy.request("POST /", &origin, headers).await;
        client.write_all(chunks(size).as_bytes()).await.unwrap();
        let reply = Message::read(&mut client, |_| false).await.unwrap();
        assert_eq!(String::from_utf8(reply.body).unwrap(), expected);
        let session = proxy.finished().await;
        let mut found = session["tags"].as_array().unwrap().clone();
        found.retain(|tag| tag != "rewrite");
        found.sort_by_key(|tag| tag == "request-cut");
        assert_eq!(json!(found), tags);
    }
}

/// People watch slow requests in the UI, so these must not wait for their body.
#[tokio::test]
async fn a_request_is_shown_before_its_body_arrives() {
    let proxy = Proxy::start().await;
    let origin = origin(count).await;
    let headers = "content-length: 4\r\n";
    let mut client = proxy.request("POST /", &origin, headers).await;
    let session = proxy.session(Value::is_object).await;
    assert_eq!(session["request"]["body"], "");
    client.write_all(b"body").await.unwrap();
    let session = proxy.finished().await;
    assert_eq!(session["request"]["body"], "body");
    assert_eq!(session["metrics"]["request_size_bytes"], 4);
    assert_eq!(session["tags"], json!([]));
}

/// The client sees what it would see without oproxy: the status, and the part that
/// came before the connection broke.
#[tokio::test]
async fn replies_that_break_off_show_what_arrived() {
    let origin = origin(|mut stream| async move {
        let start = skip_head(&mut stream).await;
        let head = if start.contains("/chunked") {
            "transfer-encoding: chunked\r\n\r\n4\r\nhalf\r\n"
        } else {
            "content-length: 8\r\n\r\nhalf"
        };
        let reply = format!("HTTP/1.1 418 I'm a teapot\r\n{head}");
        stream.write_all(reply.as_bytes()).await.unwrap();
    })
    .await;
    for path in ["/length", "/chunked"] {
        // A rule that needs the body changes nothing about that.
        for has_rule in [false, true] {
            let proxy = Proxy::start().await;
            if has_rule {
                let rule = replace("half", "whole");
                proxy.add_rule("response", everything(), rule).await;
            }
            let mut client = proxy.request(&format!("GET {path}"), &origin, "").await;
            assert!(skip_head(&mut client).await.contains("418"), "{path}");
            let mut rest = Vec::new();
            let _ = client.read_to_end(&mut rest).await;
            let rest = String::from_utf8(rest).unwrap();
            assert!(rest.contains("half"), "{path}: {rest:?}");
            assert!(!rest.contains("0\r\n\r\n"), "{path} looks complete");

            let session = proxy.finished().await;
            assert_eq!(session["response"]["status"], 418);
            assert_eq!(session["response"]["body"], "half");
            let ending = session["flow"].as_array().unwrap().last().unwrap();
            assert_eq!(ending["type"], "failed", "{path}");
        }
    }
}

/// A slow reply is as useful in its first second as without oproxy.
#[tokio::test]
async fn small_replies_pass_as_they_arrive() {
    let proxy = Proxy::start().await;
    let origin = origin(|mut stream| async move {
        skip_head(&mut stream).await;
        let half = b"HTTP/1.1 200 OK\r\ncontent-length: 10\r\n\r\nhalf\n";
        stream.write_all(half).await.unwrap();
        sleep(Duration::from_secs(10)).await;
    })
    .await;
    let mut client = proxy.request("GET /", &origin, "").await;
    skip_head(&mut client).await;
    assert_eq!(read_line(&mut client).await, "half");
}

/// Such calls look like any other JSON until their body is known.
#[tokio::test]
async fn graphql_is_recognised_with_and_without_a_rule_for_it() {
    let origin = origin(count).await;
    let call = json!({"query": "query Pets { pets { name } }"}).to_string();
    let headers = format!(
        "content-type: application/json\r\ncontent-length: {}\r\n",
        call.len()
    );
    for has_rule in [false, true] {
        let proxy = Proxy::start().await;
        if has_rule {
            let mut location = everything();
            location["application_protocol"] = json!("graphql");
            let mark = json!({"type": "set_header", "name": "x-mark", "value": "graphql"});
            proxy.add_rule("request", location, mark).await;
        }
        let mut client = proxy.request("POST /", &origin, &headers).await;
        client.write_all(call.as_bytes()).await.unwrap();
        Message::read(&mut client, |_| false).await.unwrap();
        let session = proxy.finished().await;
        let graphql = &session["inspector_data"]["graphql"];
        assert_eq!(graphql["operation_name"], "Pets", "{session:#}");
        assert_eq!(session["protocol_context"]["application"], "graphql");
        let mark = &session["request"]["headers"]["x-mark"];
        assert_eq!(mark == "graphql", has_rule, "{mark}");
    }
}

#[tokio::test]
async fn an_upload_that_breaks_off_is_reported_as_the_clients_doing() {
    let proxy = Proxy::start().await;
    let origin = origin(count).await;
    let headers = "transfer-encoding: chunked\r\n";
    let mut client = proxy.request("POST /", &origin, headers).await;
    client.write_all(b"4\r\nhalf\r\n").await.unwrap();
    // Not a chunk.
    client.write_all(b"nonsense\r\n").await.unwrap();
    let session = proxy.finished().await;
    assert_eq!(session["request"]["body"], "half");
    assert_ne!(session["response"]["status"], 200);
}

/// Many clients read nothing before they have sent everything. If oproxy hung up
/// earlier, they would never see the answer of a rule.
#[tokio::test]
async fn an_early_answer_waits_for_clients_that_send_everything_first() {
    let proxy = Proxy::start().await;
    let block = json!({"type": "block", "status": 451});
    proxy.add_rule("request", everything(), block).await;
    let size = 3_000 * LIMIT;
    for headers in [
        format!("content-length: {size}\r\n"),
        "transfer-encoding: chunked\r\n".to_string(),
    ] {
        let body = match headers.starts_with("content-length") {
            true => "x".repeat(size),
            false => chunks(size),
        };
        let mut client = proxy.request("POST /", "192.0.2.1", &headers).await;
        client.write_all(body.as_bytes()).await.unwrap();
        assert!(skip_head(&mut client).await.contains("451"), "{headers}");
    }
}
