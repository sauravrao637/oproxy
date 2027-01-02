//! What goes through `CONNECT` and SOCKS5 tunnels: rules apply to it, and sessions
//! show it.

#[path = "common/application.rs"]
mod application;
#[path = "common/tls.rs"]
mod tls;
#[path = "common/tunnels.rs"]
mod tunnels;

use application::Application;
use futures_util::{SinkExt, StreamExt};
use hyper::{Request, Response, body::Incoming};
use hyper_util::{
    rt::{TokioExecutor, TokioIo},
    server::conn::auto,
};
use reqwest::Method;
use rustls::pki_types::{CertificateDer, ServerName, pem::PemObject};
use serde_json::{Value, json};
use std::{path::PathBuf, sync::Arc, time::Duration};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{TcpListener, TcpStream},
};
use tokio_rustls::TlsAcceptor;
use tokio_tungstenite::tungstenite::{self, protocol::WebSocketConfig};
use tunnels::Via;

/// What SOCKS5 calls "connection not allowed".
const NOT_ALLOWED: u16 = 0x02;

struct Proxy {
    app: Application,
    directory: PathBuf,
    socks5_port: u16,
}

impl Proxy {
    async fn start(mitm: bool) -> Self {
        let socks5_port = application::free_port();
        let mut settings = json!({"socks5_port": socks5_port});
        if !mitm {
            settings["mitm"] = json!({"enabled": false, "root_ca_path": "certs"});
        }
        let (app, directory) = Application::with_settings(settings).await;
        Self {
            app,
            directory,
            socks5_port,
        }
    }

    async fn admin(&self, method: Method, path: &str, body: Value) -> Value {
        let url = format!("{}{path}", self.app.base);
        let response = self.app.client.request(method, &url).json(&body).send();
        let response = response.await.unwrap();
        let status = response.status();
        let text = response.text().await.unwrap();
        assert!(status.is_success(), "{url}: {status} {text}");
        serde_json::from_str(&text).unwrap_or(Value::Null)
    }

    async fn block(&self, host: &str) {
        let rule = json!({"name": "no", "action": "block", "location": {"host": host}});
        self.admin(Method::POST, "/admin/access-rules", rule).await;
    }

    /// Opens a tunnel, or says how it was refused.
    async fn tunnel(&self, via: Via, port: u16) -> Result<TcpStream, u16> {
        let main_port = self.app.base.rsplit(':').next().unwrap();
        let entry = match via {
            Via::Connect => main_port.parse().unwrap(),
            Via::Socks5 => self.socks5_port,
        };
        tunnels::open(via, ("127.0.0.1", entry), ("127.0.0.1", port)).await
    }

    /// Waits until the only session is finished.
    async fn session(&self) -> Value {
        for _ in 0..100 {
            let sessions = self
                .admin(
                    Method::GET,
                    "/admin/sessions?include_bodies=true",
                    Value::Null,
                )
                .await;
            let sessions = sessions["sessions"].as_array().unwrap().clone();
            if let [session] = &sessions[..]
                && session["metrics"].is_object()
            {
                return session.clone();
            }
            assert!(sessions.len() < 2, "{sessions:#?}");
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        panic!("no finished session");
    }

    async fn forget(&self) {
        self.admin(Method::DELETE, "/admin/sessions", Value::Null)
            .await;
    }
}

impl Drop for Proxy {
    fn drop(&mut self) {
        let _ = self.app.child.kill();
        let _ = self.app.child.wait();
        let _ = std::fs::remove_dir_all(&self.directory);
    }
}

/// Serves each connection with `serve`.
async fn server<F>(serve: impl Fn(TcpStream) -> F + Send + 'static) -> u16
where
    F: Future<Output = ()> + Send + 'static,
{
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    tokio::spawn(async move {
        while let Ok((stream, _)) = listener.accept().await {
            tokio::spawn(serve(stream));
        }
    });
    port
}

/// Repeats what it gets, until the client is done.
async fn echo(mut stream: TcpStream) {
    let (mut read, mut write) = stream.split();
    let _ = tokio::io::copy(&mut read, &mut write).await;
}

/// Speaks first, like a mail server.
async fn greet(mut stream: TcpStream) {
    let _ = stream.write_all(b"220 hello\r\n").await;
    echo(stream).await;
}

/// All that comes back for `sent`. Breaking off counts as the end. HTTP clients
/// leave their side open.
async fn converse(mut stream: TcpStream, sent: &[u8]) -> String {
    stream.write_all(sent).await.unwrap();
    if !sent.starts_with(b"GET") {
        let _ = stream.shutdown().await;
    }
    let mut reply = Vec::new();
    let reading = stream.read_to_end(&mut reply);
    let _ = tokio::time::timeout(Duration::from_secs(10), reading).await;
    String::from_utf8(reply).unwrap()
}

#[tokio::test]
async fn access_rules_apply_to_every_tunnel() {
    let port = server(echo).await;
    for mitm in [true, false] {
        let proxy = Proxy::start(mitm).await;
        for via in [Via::Connect, Via::Socks5] {
            let stream = proxy.tunnel(via, port).await.unwrap();
            assert_eq!(converse(stream, b"\x01raw").await, "\x01raw", "{via:?}");
            let session = proxy.session().await;
            assert_eq!(session["response"]["status"], 200);
            // As for requests to the server, which would look like another one otherwise.
            assert_eq!(session["request"]["host"], format!("127.0.0.1:{port}"));
            proxy.forget().await;
        }
        proxy.block("127.0.0.1").await;
        for via in [Via::Connect, Via::Socks5] {
            match proxy.tunnel(via, port).await {
                // It is only known what a tunnel carries once it is open.
                Ok(stream) if mitm => assert_eq!(converse(stream, b"\x01raw").await, ""),
                Err(403) if !mitm && via == Via::Connect => {}
                Err(code) if !mitm && code == NOT_ALLOWED => {}
                other => panic!("{via:?}: {other:?}"),
            }
            assert_eq!(proxy.session().await["response"]["status"], 403);
            proxy.forget().await;
        }
    }
}

#[tokio::test]
async fn http_in_a_tunnel_goes_through_the_rules() {
    let port = server(|mut stream| async move {
        let _ = stream.read(&mut [0; 4096]).await;
        let reply = b"HTTP/1.1 200 OK\r\ncontent-length: 2\r\nconnection: close\r\n\r\nok";
        let _ = stream.write_all(reply).await;
    })
    .await;
    let proxy = Proxy::start(true).await;
    let request = format!("GET /a HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nConnection: close\r\n\r\n");
    for via in [Via::Connect, Via::Socks5] {
        let stream = proxy.tunnel(via, port).await.unwrap();
        let reply = converse(stream, request.as_bytes()).await;
        assert!(reply.ends_with("ok"), "{via:?}: {reply}");
        let session = proxy.session().await;
        assert_eq!(session["request"]["method"], "GET");
        assert_eq!(
            session["request"]["uri"],
            format!("http://127.0.0.1:{port}/a")
        );
        // Nothing else says how it got here.
        let tags = match via {
            Via::Connect => json!([]),
            Via::Socks5 => json!(["socks5"]),
        };
        assert_eq!(session["tags"], tags);
        proxy.forget().await;
    }
    proxy.block("127.0.0.1").await;
    for via in [Via::Connect, Via::Socks5] {
        let stream = proxy.tunnel(via, port).await.unwrap();
        let reply = converse(stream, request.as_bytes()).await;
        assert!(reply.starts_with("HTTP/1.1 403"), "{via:?}: {reply}");
        proxy.forget().await;
    }
}

#[tokio::test]
async fn servers_may_speak_first() {
    let port = server(greet).await;
    let proxy = Proxy::start(true).await;
    for via in [Via::Connect, Via::Socks5] {
        let mut stream = proxy.tunnel(via, port).await.unwrap();
        let mut greeting = [0; 11];
        let reading = stream.read_exact(&mut greeting);
        let read = tokio::time::timeout(Duration::from_secs(10), reading).await;
        read.expect("no greeting").unwrap();
        assert_eq!(&greeting, b"220 hello\r\n");
        assert_eq!(converse(stream, b"EHLO me").await, "EHLO me");
    }
}

#[tokio::test]
async fn tunnel_mocks_and_breakpoints_hold_every_tunnel() {
    let port = server(echo).await;
    let proxy = Proxy::start(true).await;
    let location = json!({"host": "127.0.0.1", "body_mode": "tunnel"});

    let mock = json!({
        "name": "refuse", "enabled": true, "location": location, "responses": [],
        "behavior": {"type": "tunnel_decision", "decision": {"allow": false, "delay_ms": 0}},
    });
    let mock = proxy.admin(Method::POST, "/admin/mock/rules", mock).await;
    assert_eq!(proxy.tunnel(Via::Connect, port).await.unwrap_err(), 403);
    assert_eq!(
        proxy.tunnel(Via::Socks5, port).await.unwrap_err(),
        NOT_ALLOWED
    );
    let mock = format!("/admin/mock/rules/{}", mock["id"].as_str().unwrap());
    proxy.admin(Method::DELETE, &mock, Value::Null).await;

    let hold = json!({
        "location": location, "bp_type": "Request", "tier": "tunnel", "enabled": true,
    });
    proxy.admin(Method::POST, "/admin/breakpoints", hold).await;
    for via in [Via::Connect, Via::Socks5] {
        let opening = proxy.tunnel(via, port);
        let dropping = async {
            loop {
                let held = "/admin/breakpoints/pending";
                let held = proxy.admin(Method::GET, held, Value::Null).await;
                if let Some(held) = held.as_array().unwrap().first() {
                    let id = held["id"].as_str().unwrap();
                    let url = format!("/admin/breakpoints/pending/{id}/resolve");
                    return proxy
                        .admin(Method::POST, &url, json!({"action": "drop"}))
                        .await;
                }
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        };
        let (opened, _) = tokio::join!(opening, dropping);
        assert!(opened.is_err(), "{via:?}");
    }
}

#[tokio::test]
async fn websockets_in_a_tunnel_show_their_messages() {
    let acceptor = tls::self_signed();
    let secure = server(move |stream| {
        let acceptor = acceptor.clone();
        async move {
            let stream = acceptor.accept(stream).await.unwrap();
            let mut socket = tokio_tungstenite::accept_async(stream).await.unwrap();
            socket.send("hello".into()).await.unwrap();
            while socket.next().await.is_some_and(|message| message.is_ok()) {}
        }
    })
    .await;
    let plain = server(|stream| async move {
        let mut socket = tokio_tungstenite::accept_async(stream).await.unwrap();
        socket.send("hello".into()).await.unwrap();
        while socket.next().await.is_some_and(|message| message.is_ok()) {}
    })
    .await;
    let proxy = Proxy::start(true).await;

    let url = format!("ws://127.0.0.1:{plain}/live");
    for via in [Via::Connect, Via::Socks5] {
        let stream = proxy.tunnel(via, plain).await.unwrap();
        let (mut socket, _) = tokio_tungstenite::client_async(&url, stream).await.unwrap();
        let hello = socket.next().await.unwrap().unwrap();
        assert_eq!(hello.into_text().unwrap(), "hello");
        let session = proxy.session().await;
        assert_eq!(session["request"]["uri"], url);
        assert_eq!(session["response"]["status"], 101);
        let tags = session["tags"].as_array().unwrap();
        assert_eq!(tags.contains(&json!("socks5")), via == Via::Socks5);
        drop(socket);
        proxy.forget().await;
    }

    // The server's certificate is not one that anybody trusts.
    let request = json!({
        "url": format!("wss://127.0.0.1:{secure}/"), "headers": {}, "frames": [],
    });
    let path = "/admin/forward/websocket";
    let reply = proxy.admin(Method::POST, path, request).await;
    assert_eq!(reply["frames"][0]["payload"], "hello", "{reply:#}");
}

/// Whoever closes first waits for an answer. Browsers call the end unclean without it.
#[tokio::test]
async fn both_sides_of_a_websocket_see_it_close() {
    let close = |code: u16| {
        let (code, reason) = (code.into(), "done".into());
        tungstenite::Message::Close(Some(tungstenite::protocol::CloseFrame { code, reason }))
    };
    let (answered, mut answer) = tokio::sync::mpsc::unbounded_channel();
    let port = server(move |stream| {
        let answered = answered.clone();
        async move {
            let mut socket = tokio_tungstenite::accept_async(stream).await.unwrap();
            let mut message = socket.next().await;
            if let Some(Ok(tungstenite::Message::Text(_))) = message {
                socket.send(close(4002)).await.unwrap();
                message = socket.next().await;
            }
            answered.send(message).unwrap();
            // Sends the answer to a close.
            let _ = socket.next().await;
        }
    })
    .await;
    let proxy = Proxy::start(true).await;
    let url = format!("ws://127.0.0.1:{port}/");

    let stream = proxy.tunnel(Via::Connect, port).await.unwrap();
    let (mut socket, _) = tokio_tungstenite::client_async(&url, stream).await.unwrap();
    socket.send(close(4001)).await.unwrap();
    assert_eq!(socket.next().await.unwrap().unwrap(), close(4001));
    assert_eq!(answer.recv().await.unwrap().unwrap().unwrap(), close(4001));

    let stream = proxy.tunnel(Via::Connect, port).await.unwrap();
    let (mut socket, _) = tokio_tungstenite::client_async(&url, stream).await.unwrap();
    socket.send("close, please".into()).await.unwrap();
    assert_eq!(socket.next().await.unwrap().unwrap(), close(4002));
    assert_eq!(answer.recv().await.unwrap().unwrap().unwrap(), close(4002));
}

#[tokio::test]
async fn mocked_websockets_end_with_a_goodbye() {
    let proxy = Proxy::start(true).await;
    let mock = json!({
        "name": "script", "enabled": true, "location": {"host": "127.0.0.1"}, "responses": [],
        "behavior": {"type": "web_socket_script", "frames": [{"opcode": 1, "payload": "hi"}]},
    });
    proxy.admin(Method::POST, "/admin/mock/rules", mock).await;
    let (_closed, port) = application::closed_port();
    let stream = proxy.tunnel(Via::Connect, port).await.unwrap();
    let url = format!("ws://127.0.0.1:{port}/");
    let (mut socket, _) = tokio_tungstenite::client_async(&url, stream).await.unwrap();
    assert_eq!(socket.next().await.unwrap().unwrap(), "hi".into());
    assert!(socket.next().await.unwrap().unwrap().is_close());
    // Slower than oproxy, as clients on other machines are.
    tokio::time::sleep(Duration::from_millis(200)).await;
    let answer = socket.next().await;
    assert!(answer.is_none(), "{answer:?}");
}

/// Larger than the WebSocket library takes by default.
#[tokio::test]
async fn websocket_messages_may_be_large() {
    let unlimited = || Some(WebSocketConfig::default().max_frame_size(None));
    let port = server(move |stream| async move {
        let accepting = tokio_tungstenite::accept_async_with_config(stream, unlimited());
        let mut socket = accepting.await.unwrap();
        while let Some(Ok(message)) = socket.next().await {
            let _ = socket.send(message).await;
        }
    })
    .await;
    let proxy = Proxy::start(true).await;
    let stream = proxy.tunnel(Via::Connect, port).await.unwrap();
    let url = format!("ws://127.0.0.1:{port}/");
    let opening = tokio_tungstenite::client_async_with_config(&url, stream, unlimited());
    let (mut socket, _) = opening.await.unwrap();
    let message = tungstenite::Message::binary(vec![7; 20 << 20]);
    socket.send(message.clone()).await.unwrap();
    // Not `assert_eq!`, which would print all of it.
    assert!(socket.next().await.unwrap().unwrap() == message);
}

#[tokio::test]
async fn websockets_that_do_not_open_are_recorded() {
    let refusing = server(|mut stream| async move {
        let _ = stream.read(&mut [0; 4096]).await;
        let reply = b"HTTP/1.1 401 Unauthorized\r\ncontent-length: 4\r\n\r\nno!\n";
        let _ = stream.write_all(reply).await;
    })
    .await;
    let (_closed, closed_port) = application::closed_port();
    let proxy = Proxy::start(true).await;
    let address = proxy.app.base.trim_start_matches("http://").to_string();
    let open = async |port: u16| {
        let stream = TcpStream::connect(&address).await.unwrap();
        let request = format!(
            "GET http://127.0.0.1:{port}/live HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\n\
             Connection: Upgrade, close\r\nUpgrade: websocket\r\nSec-WebSocket-Version: 13\r\n\
             Sec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\n\r\n"
        );
        let reply = converse(stream, request.as_bytes()).await;
        let status = reply.split(' ').nth(1).unwrap();
        status.parse::<u16>().unwrap()
    };

    assert_eq!(open(refusing).await, 401);
    let session = proxy.session().await;
    assert_eq!(session["response"]["status"], 401);
    assert_eq!(session["response"]["body"], "no!\n");
    proxy.forget().await;

    let status = open(closed_port).await;
    assert!([502, 504].contains(&status), "{status}");
    assert_eq!(proxy.session().await["response"]["status"], status);
    proxy.forget().await;

    proxy.block("127.0.0.1").await;
    assert_eq!(open(refusing).await, 403);
    assert_eq!(proxy.session().await["response"]["status"], 403);
}

/// As HTTP/3 clients do, which have no tunnels.
#[tokio::test]
async fn https_without_a_tunnel_stays_https() {
    let acceptor = tls::self_signed();
    let port = server(move |stream| {
        let acceptor = acceptor.clone();
        async move {
            let mut stream = acceptor.accept(stream).await.unwrap();
            let _ = stream.read(&mut [0; 4096]).await;
            let reply = b"HTTP/1.1 200 OK\r\ncontent-length: 2\r\n\r\nok";
            let _ = stream.write_all(reply).await;
        }
    })
    .await;
    let proxy = Proxy::start(true).await;
    let address = proxy.app.base.trim_start_matches("http://");
    let stream = TcpStream::connect(address).await.unwrap();
    let request = format!(
        "GET https://127.0.0.1:{port}/a HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nConnection: close\r\n\r\n"
    );
    let reply = converse(stream, request.as_bytes()).await;
    assert!(reply.ends_with("ok"), "{reply}");
    let uri = &proxy.session().await["request"]["uri"];
    assert_eq!(uri, &format!("https://127.0.0.1:{port}/a"));
}

/// HTTP/2 cannot say that a request to one server is for another, so it takes HTTP/1.
#[tokio::test]
async fn servers_hear_the_name_that_http2_clients_call_them() {
    let acceptor = with_http2(tls::self_signed());
    let port = server(move |stream| {
        let acceptor = acceptor.clone();
        async move {
            let stream = TokioIo::new(acceptor.accept(stream).await.unwrap());
            let service = hyper::service::service_fn(|request: Request<Incoming>| async move {
                let named = request
                    .headers()
                    .get("host")
                    .map(|host| host.to_str().unwrap());
                let name = request.uri().authority().map(|name| name.as_str());
                assert!(name.is_none() || named.is_none(), "{request:?}");
                let version = request.version();
                let told = format!("{version:?} {}", name.or(named).unwrap());
                Ok::<_, std::convert::Infallible>(Response::new(told))
            });
            let server = auto::Builder::new(TokioExecutor::new());
            let _ = server.serve_connection(stream, service).await;
        }
    })
    .await;
    let proxy = Proxy::start(true).await;
    let server = format!("127.0.0.1:{port}");
    for (name, version) in [(&server[..], "HTTP/2.0"), ("elsewhere.example", "HTTP/1.1")] {
        let mut client = http2_client(&proxy, port).await;
        let request = Request::get(format!("https://{name}/")).body(()).unwrap();
        let (reply, _) = client.send_request(request, true).unwrap();
        let mut body = reply.await.unwrap().into_body();
        let told = body.data().await.unwrap().unwrap();
        assert_eq!(told, format!("{version} {name}"));
    }
    // The Test button of a Map Remote rule connects in the same way.
    let other = json!({"ip": "127.0.0.1"});
    proxy
        .admin(Method::PUT, "/admin/dns/127.0.0.5", other)
        .await;
    let rule = json!({"destination": format!("https://127.0.0.5:{port}")});
    let test = "/admin/map-remote-rules/test";
    let answer = proxy.admin(Method::POST, test, rule).await;
    assert_eq!(answer, json!({"ok": true, "status": 200}));
}

/// Unlike HTTP/1, HTTP/2 can send trailers after a body whose length is known.
#[tokio::test]
async fn trailers_after_a_known_length_are_recorded() {
    let acceptor = with_http2(tls::self_signed());
    let port = server(move |stream| {
        let acceptor = acceptor.clone();
        async move {
            let stream = acceptor.accept(stream).await.unwrap();
            let mut connection = h2::server::handshake(stream).await.unwrap();
            while let Some(Ok((_, mut respond))) = connection.accept().await {
                let head = Response::builder().header("content-length", 4);
                let mut body = respond
                    .send_response(head.body(()).unwrap(), false)
                    .unwrap();
                body.send_data("body".into(), false).unwrap();
                tokio::spawn(async move {
                    tokio::time::sleep(Duration::from_millis(100)).await;
                    let trailers = [("x-checksum".parse().unwrap(), "abc".parse().unwrap())];
                    body.send_trailers(trailers.into_iter().collect()).unwrap();
                });
            }
        }
    })
    .await;
    let proxy = Proxy::start(true).await;
    let url = format!("https://127.0.0.1:{port}/");

    let mut client = http2_client(&proxy, port).await;
    let request = Request::get(&url).body(()).unwrap();
    let (reply, _) = client.send_request(request, true).unwrap();
    let mut body = reply.await.unwrap().into_body();
    assert_eq!(body.data().await.unwrap().unwrap(), "body");
    let trailers = body.trailers().await.unwrap().unwrap();
    assert_eq!(trailers["x-checksum"], "abc");
    let session = proxy.session().await;
    assert_eq!(session["response"]["trailers"]["x-checksum"], "abc");
    assert_eq!(session["response"]["body"], "body");
    proxy.forget().await;

    // An HTTP/1 client is done once it has the length.
    let address = proxy.app.base.strip_prefix("http://").unwrap();
    let stream = TcpStream::connect(address).await.unwrap();
    let request =
        format!("GET {url} HTTP/1.1\r\nhost: 127.0.0.1:{port}\r\nconnection: close\r\n\r\n");
    let reply = converse(stream, request.as_bytes()).await;
    assert!(reply.ends_with("body"), "{reply}");
    let session = proxy.session().await;
    assert_eq!(session["response"]["status"], 200);
    let tags = session["tags"].to_string();
    assert!(
        !tags.contains("incomplete") && !tags.contains("cut"),
        "{tags}"
    );
}

/// Cookies and tokens get larger than the 16 KB that HTTP libraries take.
#[tokio::test]
async fn http2_headers_may_be_large() {
    let acceptor = with_http2(tls::self_signed());
    let port = server(move |stream| {
        let acceptor = acceptor.clone();
        async move {
            let stream = TokioIo::new(acceptor.accept(stream).await.unwrap());
            let service = hyper::service::service_fn(|request: Request<Incoming>| async move {
                let cookie = request.headers()["cookie"].clone();
                let reply = Response::builder().header("set-cookie", cookie);
                reply.body(String::new())
            });
            let mut server = auto::Builder::new(TokioExecutor::new());
            server.http2().max_header_list_size(1 << 20);
            let _ = server.serve_connection(stream, service).await;
        }
    })
    .await;
    let proxy = Proxy::start(true).await;
    let mut client = http2_client(&proxy, port).await;
    let cookie = "c".repeat(100_000);
    let request = Request::get(format!("https://127.0.0.1:{port}/")).header("cookie", &cookie);
    let (reply, _) = client
        .send_request(request.body(()).unwrap(), true)
        .unwrap();
    let reply = reply.await.unwrap();
    assert_eq!(reply.status(), 200);
    assert_eq!(reply.headers()["set-cookie"], cookie);
}

/// A client that speaks HTTP/2 through an intercepted tunnel to this port.
async fn http2_client(proxy: &Proxy, port: u16) -> h2::client::SendRequest<bytes::Bytes> {
    let mut roots = rustls::RootCertStore::empty();
    let root = CertificateDer::from_pem_file(proxy.directory.join("certs/root.crt")).unwrap();
    roots.add(root).unwrap();
    let provider = Arc::new(rustls::crypto::aws_lc_rs::default_provider());
    let mut config = rustls::ClientConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .unwrap()
        .with_root_certificates(roots)
        .with_no_client_auth();
    config.alpn_protocols = vec![b"h2".to_vec()];
    let connector = tokio_rustls::TlsConnector::from(Arc::new(config));

    let tunnel = proxy.tunnel(Via::Connect, port).await.unwrap();
    let server_name = ServerName::try_from("127.0.0.1").unwrap();
    let stream = connector.connect(server_name, tunnel).await.unwrap();
    let (client, connection) = h2::client::handshake(stream).await.unwrap();
    tokio::spawn(connection);
    client
}

fn with_http2(acceptor: TlsAcceptor) -> TlsAcceptor {
    let mut config = (**acceptor.config()).clone();
    config.alpn_protocols = vec![b"h2".to_vec(), b"http/1.1".to_vec()];
    TlsAcceptor::from(Arc::new(config))
}

#[tokio::test]
async fn a_client_that_does_not_trust_oproxy_is_shown() {
    let proxy = Proxy::start(true).await;
    let port = server(echo).await;
    let stream = proxy.tunnel(Via::Connect, port).await.unwrap();
    let provider = std::sync::Arc::new(rustls::crypto::aws_lc_rs::default_provider());
    let config = rustls::ClientConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .unwrap()
        .with_root_certificates(rustls::RootCertStore::empty())
        .with_no_client_auth();
    let connector = tokio_rustls::TlsConnector::from(std::sync::Arc::new(config));
    let name = rustls::pki_types::ServerName::try_from("127.0.0.1").unwrap();
    connector.connect(name, stream).await.unwrap_err();

    let session = proxy.session().await;
    assert_eq!(session["request"]["method"], "CONNECT");
    assert_eq!(session["response"]["status"], 499);
    let reason = session["response"]["body"].as_str().unwrap();
    assert!(reason.contains("may not trust"), "{reason}");
}

#[tokio::test]
async fn silent_clients_hear_when_the_server_is_gone() {
    let leaving = server(|stream| async move { drop(stream) }).await;
    let (_closed, closed_port) = application::closed_port();
    let proxy = Proxy::start(true).await;
    for via in [Via::Connect, Via::Socks5] {
        for (port, status) in [(leaving, 200), (closed_port, 502)] {
            let mut stream = proxy.tunnel(via, port).await.unwrap();
            let mut byte = [0];
            let ending = tokio::time::timeout(Duration::from_secs(15), stream.read(&mut byte));
            let end = ending.await.expect("the tunnel stayed open");
            assert!(!matches!(end, Ok(1..)), "{via:?}: {end:?}");
            drop(stream);
            assert_eq!(proxy.session().await["response"]["status"], status);
            proxy.forget().await;
        }
    }
}

#[tokio::test]
async fn slow_clients_use_one_connection() {
    let connections = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let counter = connections.clone();
    let port = server(move |stream| {
        counter.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        echo(stream)
    })
    .await;
    let proxy = Proxy::start(true).await;
    let stream = proxy.tunnel(Via::Socks5, port).await.unwrap();
    tokio::time::sleep(Duration::from_millis(800)).await;
    assert_eq!(converse(stream, b"\x01raw").await, "\x01raw");
    assert_eq!(connections.load(std::sync::atomic::Ordering::SeqCst), 1);
}

/// On Windows, it takes two seconds to learn that a port is closed.
const UNTIL_REFUSED: Duration = Duration::from_millis(2600);

#[tokio::test]
async fn slow_clients_get_mocks_of_servers_that_are_gone() {
    let (_closed, port) = application::closed_port();
    let proxy = Proxy::start(true).await;
    let mock = json!({
        "name": "stand-in", "enabled": true, "location": {"host": "127.0.0.1", "path": "/a"},
        "responses": [{"status": 200, "headers": {}, "body": "mocked", "delay_ms": 0}],
    });
    proxy.admin(Method::POST, "/admin/mock/rules", mock).await;
    let stream = proxy.tunnel(Via::Socks5, port).await.unwrap();
    tokio::time::sleep(UNTIL_REFUSED).await;
    let request = format!("GET /a HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nConnection: close\r\n\r\n");
    let reply = converse(stream, request.as_bytes()).await;
    assert!(reply.ends_with("mocked"), "{reply}");
}

#[tokio::test]
async fn connections_that_are_not_needed_are_closed() {
    let (unused, mut closed) = tokio::sync::mpsc::unbounded_channel();
    let port = server(move |mut stream| {
        let unused = unused.clone();
        async move {
            if let Ok(0) = stream.read(&mut [0; 4096]).await {
                let _ = unused.send(());
            }
            let _ = stream
                .write_all(b"HTTP/1.1 200 OK\r\ncontent-length: 0\r\n\r\n")
                .await;
        }
    })
    .await;
    let proxy = Proxy::start(true).await;
    let mut stream = proxy.tunnel(Via::Socks5, port).await.unwrap();
    // oproxy asks the server first, then the client turns out to speak HTTP.
    tokio::time::sleep(Duration::from_millis(800)).await;
    let request = format!("GET / HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\n\r\n");
    stream.write_all(request.as_bytes()).await.unwrap();
    let closed = tokio::time::timeout(Duration::from_secs(5), closed.recv()).await;
    closed.expect("the connection stayed open");
}

#[tokio::test]
async fn requests_that_arrive_in_pieces_are_read() {
    let port = server(|mut stream| async move {
        let _ = stream.read(&mut [0; 4096]).await;
        let reply = b"HTTP/1.1 200 OK\r\ncontent-length: 2\r\nconnection: close\r\n\r\nok";
        let _ = stream.write_all(reply).await;
    })
    .await;
    let proxy = Proxy::start(true).await;
    let rest = format!("a HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nConnection: close\r\n\r\n");
    for (first, second) in [("G", "ET /"), ("GET ", "/")] {
        let mut stream = proxy.tunnel(Via::Socks5, port).await.unwrap();
        stream.set_nodelay(true).unwrap();
        stream.write_all(first.as_bytes()).await.unwrap();
        tokio::time::sleep(Duration::from_millis(50)).await;
        stream
            .write_all((second.to_string() + &rest).as_bytes())
            .await
            .unwrap();
        let mut reply = String::new();
        stream.read_to_string(&mut reply).await.unwrap();
        assert!(reply.ends_with("ok"), "{first:?}: {reply}");
        let uri = &proxy.session().await["request"]["uri"];
        assert_eq!(uri, &format!("http://127.0.0.1:{port}/a"));
        proxy.forget().await;
    }
}

#[tokio::test]
async fn websocket_replies_lose_what_was_for_one_connection() {
    use tungstenite::handshake::server::{Request, Response};
    let port = server(|stream| async move {
        #[allow(clippy::result_large_err, reason = "tungstenite wants this type")]
        let answer = |_: &Request, mut reply: Response| {
            let headers = reply.headers_mut();
            headers.insert("connection", "upgrade, x-internal".parse().unwrap());
            headers.insert("x-internal", "1".parse().unwrap());
            headers.insert("keep-alive", "timeout=5".parse().unwrap());
            headers.insert("set-cookie", "a=1".parse().unwrap());
            Ok(reply)
        };
        let _ = tokio_tungstenite::accept_hdr_async(stream, answer).await;
    })
    .await;
    let proxy = Proxy::start(true).await;
    let stream = proxy.tunnel(Via::Connect, port).await.unwrap();
    let url = format!("ws://127.0.0.1:{port}/live");
    let (_, reply) = tokio_tungstenite::client_async(&url, stream).await.unwrap();
    let headers = reply.headers();
    assert!(!headers.contains_key("x-internal"), "{headers:?}");
    assert!(!headers.contains_key("keep-alive"), "{headers:?}");
    assert_eq!(headers["set-cookie"], "a=1");
}

#[tokio::test]
async fn oproxy_does_not_forward_to_any_of_its_ports() {
    let proxy = Proxy::start(true).await;
    let through = reqwest::Client::builder()
        .proxy(reqwest::Proxy::all(&proxy.app.base).unwrap())
        .timeout(Duration::from_secs(5))
        .build()
        .unwrap();
    let main_port = proxy.app.base.rsplit(':').next().unwrap();
    for port in [main_port, &proxy.socks5_port.to_string()] {
        let url = format!("http://localhost.:{port}/");
        let reply = through.get(&url).send().await.unwrap();
        assert_eq!(reply.status(), 404, "{url}");
    }
}

/// oproxy starts without the listeners whose ports are taken.
#[tokio::test]
async fn ports_that_others_have_taken_are_not_its_own() {
    let port = server(|mut stream| async move {
        let _ = stream.read(&mut [0; 1024]).await;
        let reply = b"HTTP/1.1 200 OK\r\ncontent-length: 0\r\nconnection: close\r\n\r\n";
        let _ = stream.write_all(reply).await;
    })
    .await;
    let settings = json!({"https_port": port, "socks5_port": port});
    let (app, directory) = Application::with_settings(settings).await;
    let through = reqwest::Client::builder()
        .proxy(reqwest::Proxy::all(&app.base).unwrap())
        .build()
        .unwrap();
    let reply = through.get(format!("http://127.0.0.1:{port}/")).send();
    assert_eq!(reply.await.unwrap().status(), 200);
    drop(app);
    let _ = std::fs::remove_dir_all(directory);
}
