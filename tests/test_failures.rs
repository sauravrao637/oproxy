//! Clients and servers that stall, leave or break off, and what is left of
//! oproxy when they do.

#[path = "common/application.rs"]
mod application;
#[path = "common/raw_http.rs"]
#[allow(dead_code, reason = "this test only reads messages")]
mod raw_http;

use application::Application;
use raw_http::Message;
use serde_json::{Value, json};
use std::{
    path::PathBuf,
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
    time::Duration,
};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt, BufReader},
    net::{TcpListener, TcpStream},
    time::{Instant, sleep, timeout},
};

const MEGABYTE: usize = 1 << 20;

/// How long the slow side keeps the other one waiting. Nightly runs wait longer
/// than any default timeout of the libraries that oproxy is built on.
fn patience() -> Duration {
    let seconds = std::env::var("OPROXY_TEST_PATIENCE_SECS").ok();
    Duration::from_secs(seconds.map_or(3, |seconds| seconds.parse().unwrap()))
}

/// A server that misbehaves in the way that the path asks for.
struct Origin {
    address: String,
    /// Bytes of `/large` that oproxy has taken.
    taken: Arc<AtomicUsize>,
    /// Connections that are open.
    open: Arc<AtomicUsize>,
}

impl Origin {
    async fn start() -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let origin = Self {
            address: listener.local_addr().unwrap().to_string(),
            taken: Arc::default(),
            open: Arc::default(),
        };
        let (taken, open) = (origin.taken.clone(), origin.open.clone());
        tokio::spawn(async move {
            loop {
                let (stream, _) = listener.accept().await.unwrap();
                let (taken, open) = (taken.clone(), open.clone());
                tokio::spawn(async move {
                    open.fetch_add(1, Ordering::SeqCst);
                    let mut stream = BufReader::new(stream);
                    while let Some(request) = Message::read(&mut stream, |_| false).await {
                        let path = request.start.split(' ').nth(1).unwrap();
                        if reply(&mut stream, path, &taken).await.is_none() {
                            break;
                        }
                    }
                    open.fetch_sub(1, Ordering::SeqCst);
                });
            }
        });
        origin
    }
}

/// Returns nothing if the connection must not be used again.
async fn reply(stream: &mut BufReader<TcpStream>, path: &str, taken: &AtomicUsize) -> Option<()> {
    let head = |length| format!("HTTP/1.1 200 OK\r\ncontent-length: {length}\r\n\r\n");
    let chunked = "HTTP/1.1 200 OK\r\ntransfer-encoding: chunked\r\n\r\n";
    match path {
        "/cut" => {
            let half = head(100) + &"x".repeat(50);
            stream.write_all(half.as_bytes()).await.ok()?;
            return None;
        }
        "/cut-large" => {
            let half = head(2 * MEGABYTE) + &"x".repeat(MEGABYTE);
            stream.write_all(half.as_bytes()).await.ok()?;
            return None;
        }
        "/cut-chunked" => {
            let half = format!("{chunked}5\r\nabcde\r\n");
            stream.write_all(half.as_bytes()).await.ok()?;
            return None;
        }
        path if path.starts_with("/coded/") => {
            let coding = path.trim_start_matches("/coded/").replace('+', ", ");
            let coded = format!("HTTP/1.1 200 OK\r\ntransfer-encoding: {coding}\r\n\r\n0\r\n\r\n");
            stream.write_all(coded.as_bytes()).await.ok()?;
        }
        "/unchanged" => {
            let head = "HTTP/1.1 304 Not Modified\r\ntransfer-encoding: gzip, chunked\r\n\r\n";
            stream.write_all(head.as_bytes()).await.ok()?;
        }
        "/many-headers" => {
            let reply = format!(
                "HTTP/1.1 200 OK\r\n{}content-length: 0\r\n\r\n",
                many_headers()
            );
            stream.write_all(reply.as_bytes()).await.ok()?;
        }
        "/endless" => {
            stream.write_all(chunked.as_bytes()).await.ok()?;
            loop {
                stream.write_all(b"5\r\nabcde\r\n").await.ok()?;
                sleep(Duration::from_millis(50)).await;
            }
        }
        "/large" => {
            let head = head(200 * MEGABYTE);
            stream.write_all(head.as_bytes()).await.ok()?;
            let chunk = vec![b'x'; MEGABYTE / 16];
            for _ in 0..200 * 16 {
                stream.write_all(&chunk).await.ok()?;
                taken.fetch_add(chunk.len(), Ordering::SeqCst);
            }
        }
        "/late" => {
            sleep(patience()).await;
            stream.write_all((head(4) + "late").as_bytes()).await.ok()?;
        }
        _ => stream.write_all((head(2) + "ok").as_bytes()).await.ok()?,
    }
    Some(())
}

/// More than HTTP libraries take by default.
fn many_headers() -> String {
    (0..500).map(|n| format!("x-{n}: {n}\r\n")).collect()
}

struct Proxy {
    app: Application,
    origin: Origin,
    directory: PathBuf,
}

impl Proxy {
    async fn start(settings: Value) -> Self {
        let (app, directory) = Application::with_settings(settings).await;
        Self {
            app,
            origin: Origin::start().await,
            directory,
        }
    }

    async fn connect(&self) -> BufReader<TcpStream> {
        let address = self.app.base.trim_start_matches("http://");
        BufReader::new(TcpStream::connect(address).await.unwrap())
    }

    fn head(&self, method: &str, path: &str, headers: &str) -> String {
        let origin = &self.origin.address;
        format!("{method} http://{origin}{path} HTTP/1.1\r\nhost: {origin}\r\n{headers}\r\n")
    }

    /// Sends a request and leaves its reply unread.
    async fn request(&self, path: &str) -> BufReader<TcpStream> {
        let mut client = self.connect().await;
        self.request_again(&mut client, path).await;
        client
    }

    async fn request_again(&self, client: &mut BufReader<TcpStream>, path: &str) {
        let head = self.head("GET", path, "");
        client.write_all(head.as_bytes()).await.unwrap();
    }

    async fn is_healthy(&self) -> bool {
        // A new connection each time, as from a new client.
        let client = reqwest::Client::builder().no_proxy();
        let client = client.timeout(Duration::from_secs(3)).build().unwrap();
        let url = format!("{}/health", self.app.base);
        client
            .get(url)
            .send()
            .await
            .is_ok_and(|r| r.status() == 200)
    }

    /// How the only session ended.
    async fn ending(&self) -> Value {
        let url = format!("{}/admin/sessions?include_bodies=true", self.app.base);
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            let answer = self.app.client.get(&url).send().await.unwrap();
            let mut answer: Value = answer.json().await.unwrap();
            let session = &mut answer["sessions"][0];
            if session["metrics"].is_object() {
                return session["flow"].as_array().unwrap().last().unwrap().clone();
            }
            assert!(Instant::now() < deadline, "{answer:#}");
            sleep(Duration::from_millis(20)).await;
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

async fn read(client: &mut BufReader<TcpStream>) -> Option<Message> {
    let limit = patience() + Duration::from_secs(10);
    let reply = timeout(limit, Message::read(client, |_| false));
    reply.await.expect("the reply ends")
}

/// Waits until `condition` holds.
async fn eventually(what: &str, condition: impl Fn() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(5);
    while !condition() {
        assert!(Instant::now() < deadline, "{what}");
        sleep(Duration::from_millis(20)).await;
    }
}

/// A client that cannot tell would keep half a file as if it were whole.
#[tokio::test]
async fn broken_replies_do_not_look_complete() {
    for path in ["/cut", "/cut-chunked", "/cut-large"] {
        let proxy = Proxy::start(json!({})).await;
        let mut client = proxy.request(path).await;
        assert_eq!(read(&mut client).await, None, "{path}");
        assert_eq!(proxy.ending().await["type"], "failed", "{path}");
        assert!(proxy.is_healthy().await);
    }
}

#[tokio::test]
async fn messages_may_have_many_headers() {
    let proxy = Proxy::start(json!({})).await;
    let mut client = proxy.connect().await;
    let head = proxy.head("GET", "/many-headers", &many_headers());
    client.write_all(head.as_bytes()).await.unwrap();
    let reply = read(&mut client).await.unwrap();
    assert!(reply.start.contains("200"), "{reply:?}");
    assert_eq!(reply.header("x-499"), Some(&b"499"[..]));
}

/// Passing such a body on without its label would corrupt it.
#[tokio::test]
async fn unknown_transfer_codings_are_refused() {
    let proxy = Proxy::start(json!({})).await;
    for coding in [
        "gzip+chunked",
        "GZIP+Chunked",
        "identity+chunked",
        "x-new+gzip+chunked",
    ] {
        let mut client = proxy.request(&format!("/coded/{coding}")).await;
        let reply = read(&mut client).await.unwrap();
        assert!(reply.start.contains("502"), "{coding}: {reply:?}");

        let header = format!("transfer-encoding: {}\r\n", coding.replace('+', ", "));
        let request = proxy.head("POST", "/", &header) + "0\r\n\r\n";
        let mut client = proxy.connect().await;
        client.write_all(request.as_bytes()).await.unwrap();
        let reply = read(&mut client).await.unwrap();
        assert!(reply.start.contains("501"), "{coding}: {reply:?}");
    }
}

/// Their headers describe the body that another request would get.
#[tokio::test]
async fn replies_without_a_body_may_name_any_transfer_coding() {
    let proxy = Proxy::start(json!({})).await;
    for (method, path, status) in [
        ("HEAD", "/coded/gzip+chunked", 200),
        ("GET", "/unchanged", 304),
    ] {
        let url = format!("http://{}{path}", proxy.origin.address);
        let through = reqwest::Client::builder()
            .proxy(reqwest::Proxy::all(&proxy.app.base).unwrap())
            .build()
            .unwrap();
        let reply = through.request(method.parse().unwrap(), url).send().await;
        assert_eq!(reply.unwrap().status(), status, "{method}");
    }
}

#[tokio::test]
async fn a_client_that_leaves_releases_the_server() {
    for path in ["/endless", "/large"] {
        let proxy = Proxy::start(json!({})).await;
        let mut client = proxy.request(path).await;
        client.read_exact(&mut [0; 100]).await.unwrap();
        assert_eq!(proxy.origin.open.load(Ordering::SeqCst), 1);
        drop(client);
        let open = &proxy.origin.open;
        eventually("the server is still busy", || {
            open.load(Ordering::SeqCst) == 0
        })
        .await;
        assert_eq!(proxy.ending().await["type"], "failed", "{path}");
    }
}

/// oproxy must take data no faster than the client does.
#[tokio::test]
async fn a_client_that_stops_reading_stops_the_server() {
    let proxy = Proxy::start(json!({})).await;
    let mut client = proxy.request("/large").await;
    let taken = || proxy.origin.taken.load(Ordering::SeqCst);
    let mut before = usize::MAX;
    while before != taken() {
        before = taken();
        sleep(Duration::from_millis(500)).await;
    }
    assert!(before < 50 * MEGABYTE, "took {before} bytes ahead");

    let reply = read(&mut client).await.unwrap();
    assert_eq!(reply.body.len(), 200 * MEGABYTE);
}

/// How long to wait is up to the client and the server, so `timeout_secs`,
/// which is for requests that oproxy makes itself, must not matter.
#[tokio::test]
async fn slow_sides_get_all_the_time_they_take() {
    let proxy = Proxy::start(json!({"timeout_secs": 1})).await;
    let silent_server = async {
        let mut client = proxy.request("/late").await;
        assert_eq!(read(&mut client).await.unwrap().body, b"late");
    };
    let paused_upload = async {
        let mut client = proxy.connect().await;
        let head = proxy.head("POST", "/", "content-length: 6\r\n");
        client.write_all((head + "abc").as_bytes()).await.unwrap();
        sleep(patience()).await;
        client.write_all(b"def").await.unwrap();
        assert_eq!(read(&mut client).await.unwrap().body, b"ok");
    };
    let rested_connection = async {
        let mut client = proxy.request("/").await;
        read(&mut client).await.unwrap();
        sleep(patience()).await;
        proxy.request_again(&mut client, "/").await;
        assert_eq!(read(&mut client).await.unwrap().body, b"ok");
    };
    tokio::join!(silent_server, paused_upload, rested_connection);
}

/// A busy server can leave an upload unread for a long time.
#[tokio::test]
async fn servers_may_take_uploads_late() {
    const SIZE: usize = 30 * MEGABYTE;
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let origin = listener.local_addr().unwrap();
    let proxy = Proxy::start(json!({})).await;
    let server = async {
        let (stream, _) = listener.accept().await.unwrap();
        sleep(patience()).await;
        let mut stream = BufReader::new(stream);
        let upload = Message::read(&mut stream, |_| false).await.unwrap();
        let reply = b"HTTP/1.1 200 OK\r\ncontent-length: 2\r\n\r\nok";
        stream.write_all(reply).await.unwrap();
        upload.body.len()
    };
    let client = async {
        let mut client = proxy.connect().await;
        let head = format!(
            "POST http://{origin}/ HTTP/1.1\r\nhost: {origin}\r\ncontent-length: {SIZE}\r\n\r\n"
        );
        client.write_all(head.as_bytes()).await.unwrap();
        client.write_all(&vec![b'x'; SIZE]).await.unwrap();
        read(&mut client).await.unwrap().body
    };
    let (received, answer) = tokio::join!(server, client);
    assert_eq!((received, &answer[..]), (SIZE, &b"ok"[..]));
}

#[tokio::test]
async fn composed_requests_end_at_the_limit() {
    for (limit, path, status) in [(0, "/", 200), (1, "/", 200), (1, "/late", 502)] {
        let proxy = Proxy::start(json!({"timeout_secs": limit})).await;
        let url = format!("http://{}{path}", proxy.origin.address);
        let request = json!({"method": "GET", "url": url, "headers": {}, "body": ""});
        let forward = format!("{}/admin/forward", proxy.app.base);
        let sending = proxy.app.client.post(forward).json(&request);
        let reply = sending.send().await.unwrap();
        assert_eq!(reply.status(), status, "{limit} s, {path}");
    }
}

#[tokio::test]
async fn requests_are_logged_when_they_are_done() {
    let proxy = Proxy::start(json!({})).await;
    read(&mut proxy.request("/").await).await.unwrap();
    let logged = || {
        let files = std::fs::read_dir(&proxy.directory).unwrap();
        files
            .filter_map(|file| std::fs::read_to_string(file.unwrap().path()).ok())
            .any(|text| text.contains("Request completed"))
    };
    eventually("the request is not in the log", logged).await;
}

#[tokio::test]
async fn an_idle_limit_ends_what_does_not_move() {
    let proxy = Proxy::start(json!({"idle_timeout_secs": 1})).await;
    let mut client = proxy.connect().await;
    let head = proxy.head("POST", "/", "content-length: 6\r\n");
    client.write_all((head + "abc").as_bytes()).await.unwrap();
    let mut rest = Vec::new();
    let end = timeout(Duration::from_secs(5), client.read_to_end(&mut rest));
    let _ = end.await.expect("the connection is closed");

    let mut client = proxy.request("/endless").await;
    let mut received = vec![0; 500];
    let moving = timeout(Duration::from_secs(10), client.read_exact(&mut received));
    moving.await.unwrap().expect("a reply that moves goes on");
}

const PLACES: usize = 10;

#[tokio::test]
async fn idle_clients_make_room_for_new_ones() {
    for state in ["silent", "rested"] {
        let proxy = Proxy::start(json!({"max_connections": PLACES})).await;
        let mut clients = Vec::new();
        for _ in 0..PLACES {
            let mut client = proxy.connect().await;
            if state == "rested" {
                proxy.request_again(&mut client, "/").await;
                read(&mut client).await.unwrap();
            }
            clients.push(client);
        }
        for _ in 0..3 {
            assert!(proxy.is_healthy().await, "full of {state} clients");
        }
    }
}

#[tokio::test]
async fn requests_in_progress_keep_their_places() {
    let proxy = Proxy::start(json!({"max_connections": PLACES})).await;
    let mut clients = Vec::new();
    for _ in 0..PLACES {
        clients.push(proxy.request("/late").await);
    }
    let open = &proxy.origin.open;
    eventually("not all requests arrived", || {
        open.load(Ordering::SeqCst) == PLACES
    })
    .await;
    // Whether these get an answer does not matter, only that nobody pays for it.
    let crowd = (0..PLACES).map(|_| proxy.is_healthy());
    futures_util::future::join_all(crowd).await;

    for client in &mut clients {
        assert_eq!(read(client).await.unwrap().body, b"late");
    }
    assert!(proxy.is_healthy().await, "after they are done");
}

/// `docker stop` and service managers end oproxy with this signal.
#[cfg(unix)]
mod shutdown {
    use super::*;
    use std::process::Command;

    impl Proxy {
        fn terminate(&self) {
            let process = self.app.child.id().to_string();
            let sent = Command::new("kill").arg(process).status().unwrap();
            assert!(sent.success());
        }

        /// Waits for the process to end, and returns how long that took.
        async fn ended(&mut self) -> Duration {
            let start = Instant::now();
            loop {
                if let Some(status) = self.app.child.try_wait().unwrap() {
                    assert!(status.success(), "{status}");
                    return start.elapsed();
                }
                assert!(start.elapsed() < Duration::from_secs(20), "still running");
                sleep(Duration::from_millis(20)).await;
            }
        }
    }

    #[tokio::test]
    async fn requests_in_progress_finish() {
        let grace = patience().as_secs() + 5;
        let mut proxy = Proxy::start(json!({"shutdown_grace_secs": grace})).await;
        let mut clients = Vec::new();
        for _ in 0..20 {
            clients.push(proxy.request("/late").await);
        }
        let open = proxy.origin.open.clone();
        eventually("not all requests arrived", || {
            open.load(Ordering::SeqCst) == 20
        })
        .await;
        proxy.terminate();
        for client in &mut clients {
            assert_eq!(read(client).await.unwrap().body, b"late");
        }
        assert!(proxy.ended().await < Duration::from_secs(2));
    }

    #[tokio::test]
    async fn stuck_requests_only_get_the_grace_period() {
        let mut proxy = Proxy::start(json!({"shutdown_grace_secs": 1})).await;
        let _streaming = proxy.request("/endless").await;
        let mut uploading = proxy.connect().await;
        let head = proxy.head("POST", "/", "content-length: 6\r\n");
        uploading.write_all(head.as_bytes()).await.unwrap();
        let _silent = proxy.connect().await;
        sleep(Duration::from_millis(300)).await;
        proxy.terminate();
        assert!(proxy.ended().await < Duration::from_secs(5));
    }
}

/// Rules may change what a client hears of a failure, and the session must agree.
#[tokio::test]
async fn failures_are_recorded_as_the_client_got_them() {
    let (app, directory) = Application::with_settings(json!({})).await;
    let rule = json!({
        "name": "teapot", "applies_to": "response", "location": {"mode": "glob"},
        "actions": [{"type": "set_status", "code": 418}],
    });
    let rules = format!("{}/admin/rule-sets", app.base);
    let added = app.client.post(rules).json(&rule).send().await.unwrap();
    assert!(
        added.status().is_success(),
        "{}",
        added.text().await.unwrap()
    );
    let (_closed, port) = application::closed_port();
    let url = format!("http://127.0.0.1:{port}/");

    let through = reqwest::Client::builder()
        .proxy(reqwest::Proxy::all(&app.base).unwrap())
        .build()
        .unwrap();
    assert_eq!(through.get(&url).send().await.unwrap().status(), 418);
    let compose = json!({"method": "GET", "url": url, "headers": {}, "body": ""});
    let sent = app.client.post(format!("{}/admin/forward", app.base));
    let reply: Value = sent
        .json(&compose)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(reply["status"], 418);
    for session in app.finished_sessions(2).await {
        assert_eq!(session["response"]["status"], 418);
    }
    drop(app);
    let _ = std::fs::remove_dir_all(directory);
}

#[tokio::test]
async fn files_that_a_crash_left_unfinished_are_no_fixtures() {
    let (app, directory) = Application::with_settings(json!({})).await;
    let fixtures = directory.join("storage/map-local");
    std::fs::write(fixtures.join(".oproxy-unfinished-1"), "half").unwrap();
    std::fs::write(fixtures.join("mine.txt.1.tmp"), "whole").unwrap();
    let url = format!("{}/admin/map-local-rules/fixtures", app.base);
    let listed = app.client.get(url).send().await.unwrap();
    let listed: Value = listed.json().await.unwrap();
    let listed = listed.to_string();
    assert!(listed.contains("mine.txt.1.tmp"), "{listed}");
    assert!(!listed.contains("unfinished"), "{listed}");
    drop(app);
    let _ = std::fs::remove_dir_all(directory);
}
