//! Where requests go: to their server, and not in circles or through a proxy that
//! nobody told oproxy about.

#[path = "common/application.rs"]
mod application;

use application::{Application, closed_port};
use reqwest::{Client, Proxy};
use serde_json::{Value, json};
use std::{
    net::{IpAddr, SocketAddr, UdpSocket},
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
    time::Duration,
};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt, copy_bidirectional},
    net::{TcpListener, TcpStream},
};

/// The address of this machine in its network.
fn lan() -> IpAddr {
    // This sends nothing. It asks for the address that would be used.
    let socket = UdpSocket::bind("0.0.0.0:0").unwrap();
    socket
        .connect("192.0.2.1:9")
        .expect("this test needs a network");
    socket.local_addr().unwrap().ip()
}

/// Passes connections on to `target`, as container runtimes do for a port that they
/// publish. The program behind it does not learn of this address.
async fn publish(target: SocketAddr) -> SocketAddr {
    let listener = TcpListener::bind((lan(), 0)).await.unwrap();
    let address = listener.local_addr().unwrap();
    tokio::spawn(async move {
        while let Ok((mut client, _)) = listener.accept().await {
            tokio::spawn(async move {
                let mut server = TcpStream::connect(target).await?;
                copy_bidirectional(&mut client, &mut server).await
            });
        }
    });
    address
}

/// A server that answers everything, and counts.
async fn origin() -> (SocketAddr, Arc<AtomicUsize>) {
    let taken = Arc::new(AtomicUsize::new(0));
    let count = taken.clone();
    let router = axum::Router::new().fallback(move || async move {
        count.fetch_add(1, Ordering::Relaxed);
        "from the server"
    });
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, router).await });
    (address, taken)
}

/// A client that uses oproxy for everything, HTTPS included.
fn client_of(app: &Application) -> Client {
    let client = Client::builder().proxy(Proxy::all(&app.base).unwrap());
    let client = client.danger_accept_invalid_certs(true);
    client.timeout(Duration::from_secs(10)).build().unwrap()
}

/// Sends a request by hand and returns the reply, until the server hangs up.
async fn ask(address: SocketAddr, request: &str) -> String {
    let mut stream = TcpStream::connect(address).await.unwrap();
    stream.write_all(request.as_bytes()).await.unwrap();
    let mut reply = Vec::new();
    let reading = stream.read_to_end(&mut reply);
    let limit = Duration::from_secs(20);
    tokio::time::timeout(limit, reading).await.unwrap().unwrap();
    String::from_utf8(reply).unwrap()
}

#[tokio::test]
async fn requests_to_a_published_port_do_not_circle() {
    let (app, directory) = Application::with_settings(json!({})).await;
    let listener = app.base.strip_prefix("http://").unwrap().parse().unwrap();
    let published = publish(listener).await;

    let end = format!("host: {published}\r\nconnection: close\r\n\r\n");
    let reply = ask(published, &format!("GET /health HTTP/1.1\r\n{end}")).await;
    assert!(reply.starts_with("HTTP/1.1 404"), "{reply}");
    assert!(reply.contains("OPROXY_ADVERTISED_HOST"), "{reply}");
    app.finished_sessions(1).await;

    // A WebSocket handshake.
    let upgrade = "connection: Upgrade\r\nupgrade: websocket\r\n\
                   sec-websocket-version: 13\r\nsec-websocket-key: dGhlIHNhbXBsZSBub25jZQ==";
    let request = format!("GET /ws HTTP/1.1\r\nhost: {published}\r\n{upgrade}\r\n\r\n");
    let mut stream = TcpStream::connect(published).await.unwrap();
    stream.write_all(request.as_bytes()).await.unwrap();
    let mut status = [0; 12];
    stream.read_exact(&mut status).await.unwrap();
    assert_eq!(&status, b"HTTP/1.1 502");
    app.finished_sessions(2).await;

    // Through oproxy, it takes one round until the path comes back without a server.
    let url = format!("http://{published}/health");
    let reply = client_of(&app).get(url).send().await.unwrap();
    assert_eq!(reply.status(), 404);
    app.finished_sessions(4).await;

    drop(app);
    let _ = std::fs::remove_dir_all(directory);
}

/// These variables are for the clients of oproxy. Where they are set for everything,
/// they name oproxy itself.
#[tokio::test]
async fn proxy_variables_do_not_decide_where_traffic_goes() {
    let (app, directory) = Application::with_settings(json!({})).await;
    let port = app.base.rsplit(':').next().unwrap().parse().unwrap();
    let itself = app.base.clone();
    drop(app);
    let env = [("HTTP_PROXY", &*itself), ("ALL_PROXY", &*itself)];
    let app = Application::start(&directory, port, &env).await;

    let (webhook, called) = origin().await;
    let hook = json!({"url": format!("http://{webhook}/"), "events": ["request_captured"], "enabled": true});
    let hooks = format!("{}/admin/webhooks", app.base);
    let reply = app.client.post(&hooks).json(&hook).send().await.unwrap();
    let created: serde_json::Value = reply.error_for_status().unwrap().json().await.unwrap();
    let all = app.client.get(&hooks).send().await.unwrap();
    assert_eq!(
        all.json::<serde_json::Value>().await.unwrap()[0]["id"],
        created["id"]
    );

    let (server, taken) = origin().await;
    let reply = client_of(&app).get(format!("http://{server}/")).send();
    assert_eq!(
        reply.await.unwrap().text().await.unwrap(),
        "from the server"
    );
    assert_eq!(taken.load(Ordering::Relaxed), 1);
    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    while called.load(Ordering::Relaxed) == 0 {
        assert!(tokio::time::Instant::now() < deadline, "no webhook came");
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    // The webhook must not become traffic that calls it again.
    app.finished_sessions(1).await;

    drop(app);
    let _ = std::fs::remove_dir_all(directory);
}

/// Where only the proxy of a company gets out, webhooks have to take it too.
#[tokio::test]
async fn webhooks_take_the_upstream_proxy() {
    let proxy = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let settings = json!({"upstream_proxy": format!("http://{}", proxy.local_addr().unwrap())});
    let (taken, mut asked) = tokio::sync::mpsc::unbounded_channel();
    tokio::spawn(async move {
        while let Ok((mut client, _)) = proxy.accept().await {
            let mut head = [0; 4096];
            let length = client.read(&mut head).await.unwrap_or(0);
            let head = String::from_utf8_lossy(&head[..length]).into_owned();
            let _ = taken.send(head.lines().next().unwrap_or_default().to_string());
            // Following it could lead to an address that webhooks may not reach.
            let status = match head.starts_with("POST") {
                true => "302 Found\r\nlocation: http://elsewhere.test/",
                false => "200 OK",
            };
            let reply =
                format!("HTTP/1.1 {status}\r\ncontent-length: 0\r\nconnection: close\r\n\r\n");
            let _ = client.write_all(reply.as_bytes()).await;
        }
    });
    let (app, directory) = Application::with_settings(settings).await;
    let hook = json!({"url": "http://hook.test/", "events": ["request_captured"], "enabled": true});
    let hooks = format!("{}/admin/webhooks", app.base);
    let reply = app.client.post(hooks).json(&hook).send().await.unwrap();
    assert!(reply.status().is_success());

    let reply = client_of(&app).get("http://server.test/").send().await;
    assert_eq!(reply.unwrap().status(), 200);
    let both = async { [asked.recv().await.unwrap(), asked.recv().await.unwrap()] };
    let both = tokio::time::timeout(Duration::from_secs(10), both).await;
    let mut both = both.expect("no webhook came");
    both.sort();
    assert_eq!(
        both,
        [
            "GET http://server.test/ HTTP/1.1",
            "POST http://hook.test/ HTTP/1.1"
        ]
    );
    let more = tokio::time::timeout(Duration::from_millis(300), asked.recv()).await;
    assert!(more.is_err(), "{more:?}");

    drop(app);
    let _ = std::fs::remove_dir_all(directory);
}

/// What the Test button of a Map Remote rule shows.
#[tokio::test]
async fn testing_a_destination_says_why_it_fails() {
    let (app, directory) = Application::with_settings(json!({})).await;
    let test = async |destination: String| -> Value {
        let url = format!("{}/admin/map-remote-rules/test", app.base);
        let request = app.client.post(url).timeout(Duration::from_secs(20));
        let body = json!({"destination": destination});
        let reply = request.json(&body).send().await.unwrap();
        reply.json().await.unwrap()
    };
    let (server, _) = origin().await;
    // Rules take a host without a scheme too.
    for destination in [format!("http://{server}"), server.to_string()] {
        assert_eq!(test(destination).await, json!({"ok": true, "status": 200}));
    }
    let (_held, closed) = closed_port();
    let answer = test(format!("http://127.0.0.1:{closed}")).await;
    assert_eq!(answer["ok"], false);
    let error = answer["error"].as_str().unwrap();
    assert!(error.contains("upstream server refused"), "{error}");
    let silent = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let answer = test(silent.local_addr().unwrap().to_string()).await;
    let error = answer["error"].as_str().unwrap();
    assert!(error.contains("no answer within 5 seconds"), "{error}");

    drop(app);
    let _ = std::fs::remove_dir_all(directory);
}

/// The server is not at fault then, and may be fine.
#[tokio::test]
async fn failures_of_the_upstream_proxy_name_it() {
    let (_held, closed) = closed_port();
    let locked = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = locked.local_addr().unwrap().port();
    let refusal = "HTTP/1.1 407 Proxy Authentication Required\r\ncontent-length: 0\r\n\r\n";
    tokio::spawn(async move {
        while let Ok((mut client, _)) = locked.accept().await {
            let _ = client.read(&mut [0; 4096]).await;
            let _ = client.write_all(refusal.as_bytes()).await;
        }
    });
    for (port, url, reason) in [
        (closed, "http://server.test/", "upstream proxy refused"),
        (closed, "https://server.test/", "upstream proxy refused"),
        (
            port,
            "https://server.test/",
            "asks for a username and password",
        ),
    ] {
        let settings = json!({"upstream_proxy": format!("http://127.0.0.1:{port}")});
        let (app, directory) = Application::with_settings(settings).await;
        let reply = client_of(&app).get(url).send().await.unwrap();
        assert_eq!(reply.status(), 502, "{url}");
        let text = reply.text().await.unwrap();
        assert!(text.contains(reason), "{url}: {text}");
        let hook =
            json!({"url": "https://hook.test/", "events": ["request_captured"], "enabled": true});
        let hooks = format!("{}/admin/webhooks", app.base);
        let reply = app.client.post(&hooks).json(&hook).send().await.unwrap();
        assert!(reply.status().is_success());
        client_of(&app).get(url).send().await.unwrap();
        let called = async {
            loop {
                let reply = app.client.get(&hooks).send().await.unwrap();
                let listed: Value = reply.json().await.unwrap();
                if let Some(error) = listed[0]["last_delivery"]["error"].as_str() {
                    return error.to_string();
                }
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        };
        let error = tokio::time::timeout(Duration::from_secs(20), called).await;
        let error = error.expect("no webhook was tried");
        assert!(error.contains(reason), "{error}");
        drop(app);
        let _ = std::fs::remove_dir_all(directory);
    }
}
