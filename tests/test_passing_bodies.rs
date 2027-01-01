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
    let head = read_head(stream).await;
    head.lines().next().unwrap_or_default().to_string()
}

async fn read_head(stream: &mut Connection) -> String {
    let mut head = String::new();
    loop {
        let line = read_line(stream).await;
        if line.is_empty() {
            return head;
        }
        head += &format!("{line}\n");
    }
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
        self.post("/admin/rule-sets", &rule).await;
    }

    async fn post(&self, path: &str, content: &Value) {
        let url = format!("{}{path}", self.app.base);
        let request = self.app.client.post(url).json(content);
        let answer = request.send().await.unwrap();
        assert!(answer.status().is_success(), "{answer:?}");
    }

    async fn add_script(&self, code: &str) {
        let script = json!({"name": "script", "code": code, "enabled": true});
        self.post("/admin/scripts", &script).await;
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
        self.session(|session| session["metrics"].is_object()).await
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

/// The rule cannot see a whole gRPC reply: its server waits for the client.
#[tokio::test]
async fn both_sides_may_take_turns() {
    take_turns(&Proxy::start().await, "").await;
    let proxy = Proxy::start().await;
    let rule = replace("one", "two");
    proxy.add_rule("response", everything(), rule).await;
    take_turns(&proxy, "content-type: application/grpc\r\n").await;
}

async fn take_turns(proxy: &Proxy, content_type: &str) {
    let origin = origin(|mut stream| async move {
        let is_grpc = read_head(&mut stream).await.contains("grpc");
        let mime = if is_grpc {
            "application/grpc"
        } else {
            "text/plain"
        };
        let head = format!(
            "HTTP/1.1 200 OK\r\ncontent-type: {mime}\r\ntransfer-encoding: chunked\r\n\r\n"
        );
        stream.write_all(head.as_bytes()).await.unwrap();
        loop {
            let (size, data) = (read_line(&mut stream).await, read_line(&mut stream).await);
            let echo = format!("{size}\r\n{data}\r\n");
            stream.write_all(echo.as_bytes()).await.unwrap();
        }
    })
    .await;
    let headers = format!("{content_type}transfer-encoding: chunked\r\n");
    let mut client = proxy.request("POST /", &origin, &headers).await;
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
    // With a rule for replies, oproxy records the exchange in another way.
    for (headers, body, framing, holds_reply) in [
        (&by_length[..], "x".repeat(size), "length", false),
        (&by_length[..], "x".repeat(size), "length", true),
        (
            "transfer-encoding: chunked\r\n",
            chunks(size),
            "chunked",
            false,
        ),
    ] {
        let proxy = Proxy::start().await;
        if holds_reply {
            let rule = replace("nothing", "");
            proxy.add_rule("response", everything(), rule).await;
        }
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

/// A stream may never end, so people have to see it while it is open.
#[tokio::test]
async fn live_streams_are_shown_while_they_are_open() {
    let origin = origin(|mut stream| async move {
        skip_head(&mut stream).await;
        let head = b"HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\n\r\ndata: 1\n\n";
        stream.write_all(head).await.unwrap();
        sleep(Duration::from_millis(100)).await;
        stream.write_all(b"data: 2\n\n").await.unwrap();
        let _ = stream.read(&mut [0]).await;
    })
    .await;
    let proxy = Proxy::start().await;
    let client = proxy.request("GET /", &origin, "").await;
    const BOTH: &str = "data: 1\n\ndata: 2\n\n";
    let session = proxy.session(|s| s["response"]["body"] == BOTH).await;
    assert_eq!(session["response"]["status"], 200);
    assert_eq!(session["metrics"], Value::Null, "it has not ended");

    drop(client);
    let session = proxy.finished().await;
    assert_eq!(session["response"]["body"], BOTH);
    let ending = session["flow"].as_array().unwrap().last().unwrap();
    assert_eq!(ending["type"], "failed", "the client left");
}

/// A delay is not a slow download.
#[tokio::test]
async fn delays_do_not_count_as_download_time() {
    let proxy = Proxy::start().await;
    let origin = origin(count).await;
    let delay = json!({"enabled": true, "latency_ms": 400, "bandwidth_limit_kbps": 0});
    proxy.post("/admin/throttling", &delay).await;
    let mut client = proxy.request("GET /", &origin, "").await;
    skip_head(&mut client).await;
    let metrics = proxy.finished().await["metrics"].take();
    let ms = |name: &str| metrics[name].as_u64().unwrap();
    assert!(ms("latency_ms") >= 400, "{metrics}");
    assert!(ms("body_ms") < 200, "{metrics}");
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
    let subscribing = format!("accept: text/event-stream\r\n{headers}");
    for (headers, has_rule) in [
        (&headers, false),
        (&headers, true),
        (&subscribing, false),
        (&subscribing, true),
    ] {
        let proxy = Proxy::start().await;
        if has_rule {
            let mut location = everything();
            location["application_protocol"] = json!("graphql");
            let mark = json!({"type": "set_header", "name": "x-mark", "value": "graphql"});
            proxy.add_rule("request", location, mark).await;
        }
        let mut client = proxy.request("POST /", &origin, headers).await;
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

/// They would replace a large body with the little that they add to it.
#[tokio::test]
async fn rules_leave_alone_what_was_too_large_to_show_them() {
    let origin = origin(|mut stream| async move {
        let mut upload = Message::read(&mut stream, |_| false).await.unwrap().body;
        assert_eq!(upload.pop(), Some(b'.'));
        let body = "y".repeat(upload.len());
        let head = format!("HTTP/1.1 200 OK\r\ncontent-length: {}\r\n\r\n", body.len());
        stream.write_all(head.as_bytes()).await.unwrap();
        stream.write_all(body.as_bytes()).await.unwrap();
    })
    .await;
    let size = 4 * LIMIT;
    for is_script in [true, false] {
        let proxy = Proxy::start().await;
        if is_script {
            let code = r#"
                if response then response.body = response.body .. "!"
                else request.body = request.body .. "!" end"#;
            proxy.add_script(code).await;
        } else {
            proxy
                .add_rule("both", everything(), replace("^", "!"))
                .await;
        }
        let headers = format!("content-length: {}\r\n", size + 1);
        let mut client = proxy.request("POST /", &origin, &headers).await;
        let upload = "x".repeat(size) + ".";
        client.write_all(upload.as_bytes()).await.unwrap();
        let reply = Message::read(&mut client, |_| false).await.unwrap();
        assert!(
            reply.body == "y".repeat(size).as_bytes(),
            "{}",
            reply.body.len()
        );
        let tags = proxy.finished().await["tags"].to_string();
        for tag in ["request-rules-skipped", "body-rules-skipped"] {
            assert!(tags.contains(tag), "{tags}");
        }
    }
}

/// Nobody knows when such an upload ends, so a script cannot wait for that.
#[tokio::test]
async fn live_uploads_pass_even_if_a_script_would_like_to_see_them() {
    let proxy = Proxy::start().await;
    proxy.add_script("local unused = 1").await;
    let origin = origin(|mut stream| async move {
        skip_head(&mut stream).await;
        let (_, event) = (read_line(&mut stream).await, read_line(&mut stream).await);
        let reply = format!("HTTP/1.1 200 OK\r\n\r\n{event}\n");
        stream.write_all(reply.as_bytes()).await.unwrap();
    })
    .await;
    let headers = "content-type: application/x-ndjson\r\ntransfer-encoding: chunked\r\n";
    let mut client = proxy.request("POST /", &origin, headers).await;
    client.write_all(b"3\r\n{}\n\r\n").await.unwrap();
    assert!(skip_head(&mut client).await.contains("200"));
}

/// The mock is for the path that the rule before it makes.
#[tokio::test]
async fn bodies_are_shown_to_rules_that_match_after_a_rewrite() {
    let proxy = Proxy::start().await;
    let location = json!({"path": "/before", "mode": "glob", "methods": []});
    let rewrite = json!({"type": "set_path", "pattern": "before", "replacement": "after"});
    proxy.add_rule("request", location, rewrite).await;
    let mock = json!({
        "name": "mock", "enabled": true,
        "location": {"path": "/after", "mode": "glob", "methods": []},
        "responses": [{"status": 299, "headers": {}, "body": "", "delay_ms": 0}],
    });
    proxy.post("/admin/mock/rules", &mock).await;
    let headers = "content-length: 4\r\n";
    let mut client = proxy.request("POST /before", "192.0.2.1", headers).await;
    client.write_all(b"body").await.unwrap();
    assert!(skip_head(&mut client).await.contains("299"));
    assert_eq!(proxy.finished().await["request"]["body"], "body");
}

/// Its length is only known once people have edited it.
#[tokio::test]
async fn an_edited_message_may_be_longer_than_the_client_announced() {
    let proxy = Proxy::start().await;
    let breakpoint = json!({
        "location": everything(), "bp_type": "Request", "tier": "frame", "enabled": true,
    });
    proxy.post("/admin/breakpoints", &breakpoint).await;
    let origin = origin(count).await;
    let headers = "content-type: application/grpc\r\ncontent-length: 8\r\n";
    let mut client = proxy
        .request("POST /service/method", &origin, headers)
        .await;
    client.write_all(b"\0\0\0\0\x03\x0a\x01a").await.unwrap();

    let pending = format!("{}/admin/breakpoints/pending", proxy.app.base);
    let reply = async { Message::read(&mut client, |_| false).await.unwrap() };
    let edit = async {
        loop {
            let answer = proxy.app.client.get(&pending).send().await.unwrap();
            for mut held in answer.json::<Vec<Value>>().await.unwrap() {
                let request = &mut held["context"]["Request"];
                // The head is held first, without a message.
                if request["body"] != "" {
                    request["body"] = json!("CgJhYQ==");
                }
                let path = format!(
                    "/admin/breakpoints/pending/{}/resolve",
                    held["id"].as_str().unwrap()
                );
                let edited = json!({"action": "modify", "context": held["context"]});
                proxy.post(&path, &edited).await;
            }
            sleep(Duration::from_millis(20)).await;
        }
    };
    let reply = tokio::select! { reply = reply => reply, () = edit => unreachable!() };
    assert_eq!(reply.body, b"9 chunked");
}

/// It starts with the head, also if oproxy holds the reply for a rule.
#[tokio::test]
async fn sessions_show_how_long_a_held_reply_took() {
    let proxy = Proxy::start().await;
    proxy
        .add_rule("response", everything(), replace("half", "all"))
        .await;
    let origin = origin(|mut stream| async move {
        skip_head(&mut stream).await;
        let half = b"HTTP/1.1 200 OK\r\ncontent-length: 8\r\n\r\nhalf";
        stream.write_all(half).await.unwrap();
        sleep(Duration::from_millis(300)).await;
        stream.write_all(b"half").await.unwrap();
    })
    .await;
    let mut client = proxy.request("GET /", &origin, "").await;
    let reply = Message::read(&mut client, |_| false).await.unwrap();
    assert_eq!(reply.body, b"allall");
    let session = proxy.finished().await;
    let body_ms = session["metrics"]["body_ms"].as_u64().unwrap();
    assert!(body_ms >= 250, "{body_ms}");
}

/// An empty body is one too, also in place of a body that scripts cannot see.
#[tokio::test]
async fn scripts_can_empty_a_body_that_they_cannot_see() {
    let origin = origin(|mut stream| async move {
        let request = Message::read(&mut stream, |_| false).await.unwrap();
        let body = format!("{:>1$}", request.body.len(), 2 * LIMIT);
        let head = format!("HTTP/1.1 200 OK\r\ncontent-length: {}\r\n\r\n", body.len());
        stream.write_all((head + &body).as_bytes()).await.unwrap();
    })
    .await;
    let live = "content-type: application/x-ndjson\r\ntransfer-encoding: chunked\r\n";
    let proxy = Proxy::start().await;
    proxy.add_script("request.body = ''").await;
    let mut client = proxy.request("POST /", &origin, live).await;
    client.write_all(b"3\r\n{}\n\r\n0\r\n\r\n").await.unwrap();
    let reply = Message::read(&mut client, |_| false).await.unwrap();
    let received = String::from_utf8(reply.body).unwrap();

    let proxy = Proxy::start().await;
    proxy
        .add_script("if response then response.body = '' end")
        .await;
    let mut client = proxy.request("GET /", &origin, "").await;
    let reply = Message::read(&mut client, |_| false).await.unwrap();
    assert_eq!((received.trim(), reply.body.len()), ("0", 0));
}

/// Nothing but the body itself says how long it is.
#[tokio::test]
async fn a_rule_cannot_miscount_a_request() {
    let origin = origin(count).await;
    let mut answers = vec![];
    for length in ["1", "9"] {
        let proxy = Proxy::start().await;
        let miscount = json!({"type": "set_header", "name": "content-length", "value": length});
        proxy.add_rule("request", everything(), miscount).await;
        let mut client = proxy
            .request("POST /", &origin, "content-length: 4\r\n")
            .await;
        client.write_all(b"body").await.unwrap();
        let reply = Message::read(&mut client, |_| false);
        let reply = timeout(Duration::from_secs(8), reply).await;
        let body = reply.ok().flatten().map(|reply| reply.body);
        answers.push(body.map(|body| String::from_utf8(body).unwrap()));
    }
    assert_eq!(answers, [Some("4 length".into()), Some("4 length".into())]);
}

/// The mock is for GraphQL, which the call still is without its `Content-Type`.
#[tokio::test]
async fn graphql_is_recognised_if_a_rule_removes_its_type() {
    let call = json!({"query": "{ pets { name } }"}).to_string();
    let headers = format!(
        "content-type: application/json\r\ncontent-length: {}\r\n",
        call.len()
    );
    let mut answers = vec![];
    for removes in [false, true] {
        let proxy = Proxy::start().await;
        if removes {
            let remove = json!({"type": "remove_header", "name": "content-type"});
            proxy.add_rule("request", everything(), remove).await;
        }
        let mut location = everything();
        location["application_protocol"] = json!("graphql");
        let mock = json!({
            "name": "mock", "enabled": true, "location": location,
            "responses": [{"status": 299, "headers": {}, "body": "", "delay_ms": 0}],
        });
        proxy.post("/admin/mock/rules", &mock).await;
        let closed = "127.0.0.1:1";
        let mut client = proxy.request("POST /", closed, &headers).await;
        client.write_all(call.as_bytes()).await.unwrap();
        answers.push(skip_head(&mut client).await);
    }
    assert!(answers.iter().all(|answer| answer.contains("299")));
}

/// The server already knows how long the call is.
#[tokio::test]
async fn a_new_breakpoint_leaves_alone_a_call_whose_length_is_announced() {
    let proxy = Proxy::start().await;
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let origin = listener.local_addr().unwrap().to_string();
    let headers = "content-type: application/grpc\r\ncontent-length: 8\r\n";
    let mut client = proxy
        .request("POST /service/method", &origin, headers)
        .await;
    let accepted = timeout(Duration::from_secs(5), listener.accept()).await;
    let mut server = BufReader::new(accepted.unwrap().unwrap().0);
    read_head(&mut server).await;
    let breakpoint = json!({
        "location": everything(), "bp_type": "Request", "tier": "frame", "enabled": true,
    });
    proxy.post("/admin/breakpoints", &breakpoint).await;
    client.write_all(b"\0\0\0\0\x03\x0a\x01a").await.unwrap();

    let pending = format!("{}/admin/breakpoints/pending", proxy.app.base);
    let edit = async {
        loop {
            let answer = proxy.app.client.get(&pending).send().await.unwrap();
            for mut held in answer.json::<Vec<Value>>().await.unwrap() {
                held["context"]["Request"]["body"] = json!("CgJhYQ==");
                let id = held["id"].as_str().unwrap();
                let path = format!("/admin/breakpoints/pending/{id}/resolve");
                let edited = json!({"action": "modify", "context": held["context"]});
                proxy.post(&path, &edited).await;
            }
            sleep(Duration::from_millis(20)).await;
        }
    };
    let mut body = [0; 8];
    let read = timeout(Duration::from_secs(8), server.read_exact(&mut body));
    let read = tokio::select! { read = read => read, () = edit => unreachable!() };
    read.unwrap().unwrap();
    assert_eq!(&body, b"\0\0\0\0\x03\x0a\x01a");
}

/// Nobody asks for the body of such a reply, so its end cannot wait for that.
#[tokio::test]
async fn replies_that_lose_their_body_to_a_rule_are_complete() {
    let origin = origin(count).await;
    for (method, status) in [("GET", 204), ("GET", 304), ("HEAD", 200)] {
        let proxy = Proxy::start().await;
        if method == "HEAD" {
            proxy.add_script("request.method = 'GET'").await;
        } else {
            let change = json!({"type": "set_status", "code": status});
            proxy.add_rule("response", everything(), change).await;
        }
        let start = format!("{method} /");
        let mut client = proxy.request(&start, &origin, "").await;
        let head = read_head(&mut client).await;
        assert!(head.contains(&format!(" {status}")), "{head}");
        // A 304 may tell the length of what it stands for.
        assert!(status != 204 || !head.contains("content-length"), "{head}");
        let session = proxy.finished().await;
        assert_eq!(session["response"]["status"], status, "{session:#}");
    }
}
