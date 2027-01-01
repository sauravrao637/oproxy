//! With no rules, oproxy changes nothing.
//!
//! Random exchanges go to a server twice: directly, and through oproxy. Both
//! sides must see the same messages. [`as_forwarded`] lists the only
//! differences that a proxy may make.
//!
//! `PROPTEST_CASES` sets how many exchanges to try.

#[path = "common/application.rs"]
mod application;
#[path = "common/raw_http.rs"]
mod raw_http;
#[path = "common/tls.rs"]
mod tls;

use application::Application;
use flate2::{Compression, write::GzEncoder};
use proptest::{
    collection::vec,
    option,
    prelude::*,
    sample::select,
    test_runner::{Config, TestError, TestRunner},
};
use raw_http::{Framing, Message};
use rustls::pki_types::{CertificateDer, ServerName, pem::PemObject};
use serde_json::json;
use std::{
    io::Write,
    path::Path,
    sync::{Arc, Mutex},
    time::Duration,
};
use tokio::{
    io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, BufReader},
    net::{TcpListener, TcpStream},
};
use tokio_rustls::TlsConnector;

/// Requests and replies list this in `Connection`, so a proxy must drop it.
const NAMED_BY_CONNECTION: &str = "x-this-hop";

/// oproxy keeps this much of a body to show it.
const KEPT_AT_MOST: usize = 20_000;

#[derive(Clone, Debug)]
struct Exchange {
    /// Names another server than the one that the request goes to.
    host: Option<String>,
    request: Message,
    request_framing: Framing,
    reply: Message,
    reply_framing: Framing,
}

/// The message as a proxy may pass it on. Everything else must stay the same.
fn as_forwarded(mut message: Message) -> Message {
    // Some headers are about one connection, not about the message.
    const PER_CONNECTION: [&str; 2] = ["connection", "proxy-connection"];
    for (name, _) in &mut message.headers {
        name.make_ascii_lowercase();
    }
    message
        .headers
        .retain(|(name, _)| !PER_CONNECTION.contains(&name.as_str()));
    // The order matters only between headers with the same name.
    message.headers.sort_by(|(a, _), (b, _)| a.cmp(b));
    // Newer versions of HTTP have no text after the status.
    if message.start.starts_with("HTTP/") {
        message.start = message.start.split(' ').nth(1).unwrap().to_string();
    }
    message
}

/// Removes what oproxy may add to a message that did not have it.
fn without_additions(mut proxied: Message, direct: &Message) -> Message {
    // A fault: reqwest cannot send a request without this header.
    if direct.header("accept").is_none() {
        proxied
            .headers
            .retain(|(name, value)| name != "accept" || value != b"*/*");
    }
    proxied
}

fn headers() -> impl Strategy<Value = Vec<(String, Vec<u8>)>> {
    let known = select(vec![
        "Accept",
        "Accept-Encoding",
        "Accept-Language",
        "Authorization",
        "Cache-Control",
        "Cookie",
        "ETag",
        "Origin",
        "Range",
        "Referer",
        "Set-Cookie",
        "User-Agent",
        "Vary",
        "Via",
        "X-Forwarded-For",
        "X-Oproxy-Destination",
    ]);
    let name = prop_oneof![known.prop_map(str::to_string), "x-[a-zA-Z0-9_.!~-]{1,12}"];
    // Printable text, and the bytes above it that old servers send.
    let byte = prop_oneof![9 => 0x20..=0x7e_u8, 1 => 0x80..=0xff_u8];
    let value = |size| vec(byte.clone(), size).prop_map(|value| value.trim_ascii().to_vec());
    let header = (
        name,
        prop_oneof![9 => value(0..40), 1 => value(1_000..9_000)],
    );
    let short = (header.0.clone(), value(0..40));
    // HTTP libraries take 100 by default, and servers send more.
    let headers = prop_oneof![9 => vec(header, 0..8), 1 => vec(short, 90..900)];
    let connection = option::weighted(0.2, Just(()));
    (headers, connection).prop_map(|(mut headers, connection)| {
        if connection.is_some() {
            headers.extend([
                ("Connection".into(), b"keep-alive, X-This-Hop".to_vec()),
                ("Keep-Alive".into(), b"timeout=5".to_vec()),
                (NAMED_BY_CONNECTION.into(), b"1".to_vec()),
            ]);
        }
        headers
    })
}

fn body() -> impl Strategy<Value = (Framing, Vec<u8>)> {
    let size = prop_oneof![
        Just(0),
        1..1_000_usize,
        1_000..KEPT_AT_MOST,
        KEPT_AT_MOST..3 * KEPT_AT_MOST,
    ];
    let content = (size, any::<u8>()).prop_map(|(size, seed)| {
        let bytes = (0..size).map(|i| (i as u8).wrapping_mul(31).wrapping_add(seed));
        bytes.collect::<Vec<_>>()
    });
    let framed = prop_oneof![
        Just(Framing::Length),
        (1..5_000_usize).prop_map(Framing::Chunked)
    ];
    prop_oneof![
        1 => Just((Framing::None, Vec::new())),
        3 => (framed, content),
    ]
}

fn request() -> impl Strategy<Value = (Message, Framing)> {
    let method = select(vec![
        "GET", "HEAD", "POST", "PUT", "PATCH", "DELETE", "OPTIONS", "PROPFIND",
    ]);
    // A fault: reqwest changes some targets, so these have no `'` in the query
    // and no part of the path that consists of dots.
    let target = r"(/([a-zA-Z0-9_~!$&'()*+,;=:@|-]([a-zA-Z0-9._~!$&'()*+,;=:@|-]|%[0-9A-F]{2}){0,8})?){1,4}(\?([a-zA-Z0-9._~!$&()*+,;=:@/?|-]|%[0-9A-F]{2}){0,20})?";
    let trailer = option::weighted(0.2, "[a-z0-9]{1,20}");
    (method, target, headers(), body(), trailer).prop_map(
        |(method, target, mut headers, (framing, body), trailer)| {
            let mut trailers = Vec::new();
            if let (Framing::Chunked(_), Some(value)) = (framing, trailer) {
                headers.push(("Trailer".into(), b"X-Checksum".into()));
                trailers.push(("x-checksum".into(), value.into()));
            }
            let start = format!("{method} {target} HTTP/1.1");
            let message = Message {
                start,
                headers,
                body,
                trailers,
            };
            (message, framing)
        },
    )
}

fn reply() -> impl Strategy<Value = (Message, Framing)> {
    let status = prop_oneof![
        3 => Just("200 OK"),
        2 => select(vec![
            "201 Created", "204 No Content", "206 Partial Content", "301 Moved Permanently",
            "304 Not Modified", "401 Unauthorized", "404 Not Found", "418 I'm a teapot",
            "500 Internal Server Error", "503 Service Unavailable", "599 Custom",
        ]),
    ];
    let mime = select(vec![
        "application/grpc",
        "application/json",
        "application/octet-stream",
        "text/event-stream",
        "text/html; charset=latin1",
    ]);
    // Servers also send bodies that are not what the header says.
    let encoding = select(vec![
        ("gzip", true),
        ("gzip", false),
        ("br", false),
        ("deflate, gzip", false),
        ("unknown", false),
    ]);
    (
        status,
        headers(),
        option::of(mime),
        option::weighted(0.4, encoding),
        option::weighted(0.1, Just(Framing::UntilClose)),
        body(),
    )
        .prop_map(
            |(status, mut headers, mime, encoding, until_close, (mut framing, mut body))| {
                headers.push(("Date".into(), b"Tue, 29 Dec 2026 00:00:00 GMT".into()));
                headers.extend(mime.map(|mime| ("Content-Type".into(), mime.into())));
                if status.starts_with("204") || status.starts_with("304") {
                    (framing, body) = (Framing::None, Vec::new());
                } else if framing == Framing::None {
                    framing = Framing::Length;
                }
                if framing != Framing::None {
                    framing = until_close.unwrap_or(framing);
                }
                if let Some((encoding, is_true)) = encoding
                    && !body.is_empty()
                {
                    if is_true {
                        let mut encoder = GzEncoder::new(Vec::new(), Compression::fast());
                        encoder.write_all(&body).unwrap();
                        body = encoder.finish().unwrap();
                    }
                    headers.push(("Content-Encoding".into(), encoding.into()));
                }
                let version = if framing == Framing::UntilClose {
                    "1.0"
                } else {
                    "1.1"
                };
                let start = format!("HTTP/{version} {status}");
                let message = Message {
                    start,
                    headers,
                    body,
                    trailers: Vec::new(),
                };
                (message, framing)
            },
        )
}

fn exchange(oproxy: &str) -> impl Strategy<Value = Exchange> {
    let others = ["elsewhere.example", "elsewhere.example:81", oproxy].map(str::to_string);
    let host = option::weighted(0.3, select(others.to_vec()));
    (host, request(), reply()).prop_map(
        |(host, (request, request_framing), (reply, reply_framing))| Exchange {
            host,
            request,
            request_framing,
            reply,
            reply_framing,
        },
    )
}

/// A server that reports what it receives and replies with what it is told to.
struct Origin {
    address: String,
    reply: Arc<Mutex<Vec<u8>>>,
    received: Arc<Mutex<Option<Message>>>,
}

impl Origin {
    async fn start(tls: bool) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap().to_string();
        let reply = Arc::new(Mutex::new(Vec::new()));
        let received = Arc::new(Mutex::new(None));
        let acceptor = tls.then(tls::self_signed);
        let (told, report) = (reply.clone(), received.clone());
        tokio::spawn(async move {
            while let Ok((stream, _)) = listener.accept().await {
                let (acceptor, told, report) = (acceptor.clone(), told.clone(), report.clone());
                tokio::spawn(async move {
                    match acceptor {
                        None => Self::serve(stream, told, report).await,
                        Some(tls) => {
                            Self::serve(tls.accept(stream).await.unwrap(), told, report).await
                        }
                    }
                });
            }
        });
        Self {
            address,
            reply,
            received,
        }
    }

    async fn serve(
        stream: impl AsyncRead + AsyncWrite + Unpin,
        reply: Arc<Mutex<Vec<u8>>>,
        received: Arc<Mutex<Option<Message>>>,
    ) {
        let mut stream = BufReader::new(stream);
        while let Some(request) = Message::read(&mut stream, |_| false).await {
            let is_head = request.start.starts_with("HEAD ");
            let mut reply = reply.lock().unwrap().clone();
            let is_last = reply.starts_with(b"HTTP/1.0 ");
            if is_head {
                let end = reply.windows(4).position(|four| four == b"\r\n\r\n");
                reply.truncate(end.unwrap() + 4);
            }
            *received.lock().unwrap() = Some(request);
            if stream.write_all(&reply).await.is_err() || stream.flush().await.is_err() {
                return;
            }
            if is_last {
                let _ = stream.shutdown().await;
                return;
            }
        }
    }
}

/// How a request gets to the server.
#[derive(Clone)]
enum Route {
    Direct,
    Proxy(String),
}

struct Client {
    tls: Option<TlsConnector>,
}

impl Client {
    /// Trusts nothing but oproxy when it speaks TLS, so a request that avoids
    /// oproxy fails.
    fn new(root: Option<&Path>) -> Self {
        let tls = root.map(|root| {
            let mut roots = rustls::RootCertStore::empty();
            roots
                .add(CertificateDer::from_pem_file(root).unwrap())
                .unwrap();
            let provider = Arc::new(rustls::crypto::aws_lc_rs::default_provider());
            let config = rustls::ClientConfig::builder_with_provider(provider)
                .with_safe_default_protocol_versions()
                .unwrap()
                .with_root_certificates(roots)
                .with_no_client_auth();
            TlsConnector::from(Arc::new(config))
        });
        Self { tls }
    }

    async fn send(&self, exchange: &Exchange, route: &Route, server: &str) -> Message {
        let mut request = exchange.request.clone();
        let host = exchange.host.as_deref().unwrap_or(server);
        let host = ("Host".to_string(), host.as_bytes().to_vec());
        request.headers.insert(0, host);
        let Route::Proxy(proxy) = route else {
            let stream = TcpStream::connect(server).await.unwrap();
            return Self::exchange(stream, &request, exchange.request_framing).await;
        };
        let mut stream = TcpStream::connect(proxy).await.unwrap();
        let Some(tls) = &self.tls else {
            request.start = request.start.replacen(' ', &format!(" http://{server}"), 1);
            return Self::exchange(stream, &request, exchange.request_framing).await;
        };
        let connect = format!("CONNECT {server} HTTP/1.1\r\nHost: {server}\r\n\r\n");
        stream.write_all(connect.as_bytes()).await.unwrap();
        let mut answer = Vec::new();
        while !answer.ends_with(b"\r\n\r\n") {
            answer.push(stream.read_u8().await.unwrap());
        }
        let name = ServerName::try_from("127.0.0.1").unwrap();
        let stream = tls.connect(name, stream).await.unwrap();
        Self::exchange(stream, &request, exchange.request_framing).await
    }

    async fn exchange(
        stream: impl AsyncRead + AsyncWrite + Unpin,
        request: &Message,
        framing: Framing,
    ) -> Message {
        let mut stream = BufReader::new(stream);
        stream.write_all(&request.encode(framing)).await.unwrap();
        stream.flush().await.unwrap();
        let is_head = request.start.starts_with("HEAD ");
        let bodiless = |status: &str| is_head || status.contains(" 204") || status.contains(" 304");
        let reply = Message::read(&mut stream, bodiless);
        let reply = tokio::time::timeout(Duration::from_secs(10), reply).await;
        reply.expect("no reply").expect("the reply broke off")
    }
}

/// What the server received and what the client got back.
async fn observe(
    exchange: &Exchange,
    client: &Client,
    route: &Route,
    origin: &Origin,
) -> [Message; 2] {
    let reply = exchange.reply.encode(exchange.reply_framing);
    *origin.reply.lock().unwrap() = reply;
    let reply = client.send(exchange, route, &origin.address).await;
    let received = origin.received.lock().unwrap().take();
    let received = received.unwrap_or_else(|| panic!("the server got nothing: {reply:?}"));
    [as_forwarded(received), as_forwarded(reply)]
}

fn assert_transparent(tls: bool) {
    let runtime = tokio::runtime::Runtime::new().unwrap();
    let (app, directory, plain, origin) = runtime.block_on(async {
        let settings = json!({
            "max_body_bytes": KEPT_AT_MOST,
        });
        let (app, directory) = Application::with_settings(settings).await;
        let origin = Origin::start(tls).await;
        (app, directory, Origin::start(false).await, origin)
    });
    let root = directory.join("certs/root.crt");
    let client = Client::new(tls.then_some(root.as_path()));
    let oproxy = app.base.trim_start_matches("http://");
    let route = Route::Proxy(oproxy.to_string());

    let config = Config {
        failure_persistence: None,
        ..Config::default()
    };
    let result = TestRunner::new(config).run(&exchange(oproxy), |exchange| {
        runtime.block_on(async {
            let direct = observe(&exchange, &client, &Route::Direct, &plain).await;
            let proxied = observe(&exchange, &client, &route, &origin).await;
            // The two servers differ only in their address.
            let direct = direct.map(|mut message| {
                for (name, value) in &mut message.headers {
                    if name == "host" && exchange.host.is_none() {
                        *value = origin.address.as_bytes().to_vec();
                    }
                }
                // A proxy must drop these, so they stay in what it passed on.
                message
                    .headers
                    .retain(|(name, _)| !["keep-alive", NAMED_BY_CONNECTION].contains(&&name[..]));
                message
            });
            for (side, [mut direct, proxied]) in ["request", "reply"]
                .into_iter()
                .zip(std::iter::zip(direct, proxied).map(|(a, b)| [a, b]))
            {
                let mut proxied = without_additions(proxied, &direct);
                let name = "transfer-encoding";
                // Instead of hanging up, oproxy ends such a body with a last chunk.
                let ends_by_chunk = exchange.reply_framing == Framing::UntilClose;
                // Without a body, the header is optional.
                let is_head = exchange.request.start.starts_with("HEAD ");
                if side == "reply" && (ends_by_chunk || is_head) {
                    direct.headers.retain(|(known, _)| known != name);
                    proxied.headers.retain(|(known, _)| known != name);
                }
                prop_assert!(
                    direct == proxied,
                    "oproxy changed the {side}\n\ndirect: {direct:?}\n\nproxied: {proxied:?}"
                );
            }
            Ok(())
        })
    });
    drop(app);
    let _ = std::fs::remove_dir_all(directory);
    match result {
        Ok(()) => {}
        Err(TestError::Fail(reason, exchange)) => panic!("{reason}\n\n{exchange:#?}"),
        Err(error) => panic!("{error}"),
    }
}

#[test]
fn http_passes_through_unchanged() {
    assert_transparent(false);
}

#[test]
fn https_passes_through_unchanged() {
    assert_transparent(true);
}
