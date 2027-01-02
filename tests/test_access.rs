//! Who reaches the admin API, for every way to ask for it.
//!
//! The API shows all traffic and can read local files. Without a token it is for
//! clients on this machine alone, whatever name, header or detour others try.
//! [`expected`] says so in one place; the test compares it with the real program.

#[path = "common/application.rs"]
mod application;
#[path = "common/raw_http.rs"]
#[allow(dead_code, reason = "this test only reads messages")]
mod raw_http;
#[path = "common/tunnels.rs"]
mod tunnels;

use application::Application;
use futures_util::{StreamExt, stream};
use raw_http::Message;
use serde_json::json;
use std::{net::UdpSocket, time::Duration};
use tokio::{
    io::{AsyncWriteExt, BufReader},
    net::TcpStream,
    time::timeout,
};
use tunnels::Via;

const TOKEN: &str = "token-for-tests";
/// On macOS, connections to 127.0.0.2 get no answer. On Windows, `localhost` takes
/// two seconds, as it stands for an IPv6 address first.
const CONNECT_LIMIT: Duration = Duration::from_secs(5);

#[derive(Clone, Copy, Debug, PartialEq)]
enum Client {
    Local,
    /// It uses the machine's address in the network, and so oproxy sees that one
    /// instead of a loopback address, as with clients on other machines.
    Remote,
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum Way {
    /// Like a browser that opens the UI.
    Direct,
    /// The same on the TLS port.
    Tls,
    /// Like a browser that uses oproxy as its proxy.
    Forwarded,
    Tunnel(Via),
}

/// Who may use the admin API.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Policy {
    LocalClients,
    LocalClientsWithToken,
    AllClientsWithToken,
}

#[derive(Clone, Debug)]
struct Attempt {
    client: Client,
    way: Way,
    /// Where the request or the tunnel goes, unless it is sent to oproxy directly.
    target: String,
    /// What the `Host` header says.
    host: String,
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum Answer {
    Granted,
    AsksForToken,
    /// It does not even look like an admin API.
    Hidden,
}

fn expected(attempt: &Attempt, policy: Policy, lan: &str) -> Answer {
    let is_remote_admin = policy == Policy::AllClientsWithToken;
    let client = match attempt.way {
        // oproxy is the client of its own tunnels.
        Way::Tunnel(_) if attempt.target == lan => Client::Remote,
        Way::Tunnel(_) if attempt.client == Client::Remote => return Answer::Hidden,
        _ => attempt.client,
    };
    let name = match attempt.way {
        // The URL decides if the header says something else.
        Way::Forwarded => &attempt.target,
        _ => &attempt.host,
    };
    let names_oproxy = match &name.to_ascii_lowercase()[..] {
        "localhost" | "127.0.0.1" | "0.0.0.0" => true,
        host => host == lan && is_remote_admin,
    };
    if !names_oproxy || (client == Client::Remote && !is_remote_admin) {
        return Answer::Hidden;
    }
    match policy {
        Policy::LocalClients => Answer::Granted,
        _ => Answer::AsksForToken,
    }
}

/// Names for this machine.
fn names(lan: &str) -> [&str; 8] {
    [
        "localhost",
        "LOCALHOST",
        "localhost.",
        "127.0.0.1",
        "127.0.0.2",
        "0.0.0.0",
        "[::ffff:127.0.0.1]",
        lan,
    ]
}

/// URLs and `CONNECT` need them around IPv6 addresses. Nothing else knows them.
fn without_brackets(name: &str) -> &str {
    name.trim_matches(['[', ']'])
}

fn attempts(lan: &str) -> Vec<Attempt> {
    let names = names(lan);
    let mut attempts = Vec::new();
    for client in [Client::Local, Client::Remote] {
        for host in names {
            let mut attempt = |way, target: &str| {
                let (target, host) = (target.to_string(), host.to_string());
                attempts.push(Attempt {
                    client,
                    way,
                    target,
                    host,
                });
            };
            attempt(Way::Direct, "");
            attempt(Way::Tls, "");
            for target in names {
                attempt(Way::Forwarded, target);
                attempt(Way::Tunnel(Via::Connect), target);
                attempt(Way::Tunnel(Via::Socks5), target);
            }
        }
    }
    attempts
}

struct Proxy {
    app: Application,
    lan: String,
    port: u16,
    tls_port: u16,
    socks5_port: u16,
}

impl Proxy {
    /// Returns the status, or nothing if there was no reply.
    async fn ask(&self, attempt: &Attempt, token: &str) -> Option<u16> {
        let entry = match attempt.client {
            Client::Local => "127.0.0.1",
            Client::Remote => &self.lan,
        };
        let Attempt { target, host, .. } = attempt;
        let (port, path) = (self.port, "/api/sessions");
        let mut url = path.to_string();
        let stream = match attempt.way {
            Way::Tls => {
                let client = reqwest::Client::builder()
                    .no_proxy()
                    .danger_accept_invalid_certs(true)
                    .build()
                    .unwrap();
                let reply = client
                    .get(format!("https://{entry}:{}{path}", self.tls_port))
                    .header("host", format!("{host}:{}", self.tls_port))
                    .header("x-oproxy-admin-token", token);
                return Some(reply.send().await.unwrap().status().as_u16());
            }
            Way::Tunnel(via) => {
                let (entry_port, target) = match via {
                    Via::Connect => (port, &target[..]),
                    Via::Socks5 => (self.socks5_port, without_brackets(target)),
                };
                let opened = tunnels::open(via, (entry, entry_port), (target, port));
                opened.await.ok()?
            }
            Way::Forwarded => {
                url = format!("http://{target}:{port}{path}");
                TcpStream::connect((entry, port)).await.unwrap()
            }
            Way::Direct => TcpStream::connect((entry, port)).await.unwrap(),
        };
        let mut stream = BufReader::new(stream);
        let request = format!(
            "GET {url} HTTP/1.1\r\nhost: {host}:{port}\r\nx-oproxy-admin-token: {token}\r\n\r\n"
        );
        stream.write_all(request.as_bytes()).await.ok()?;
        let reply = Message::read(&mut stream, |_| false).await?;
        reply.start.split(' ').nth(1).unwrap().parse().ok()
    }

    /// Asks without the token, and with it if oproxy wants it.
    async fn answer(&self, attempt: &Attempt) -> Answer {
        let limit = Duration::from_secs(10);
        let ask = |token| async move {
            let reply = timeout(limit, self.ask(attempt, token)).await;
            reply.unwrap_or_else(|_| panic!("no end to {attempt:?}"))
        };
        match ask("").await {
            Some(200) => Answer::Granted,
            Some(401) => {
                assert_eq!(ask(TOKEN).await, Some(200), "{attempt:?}");
                Answer::AsksForToken
            }
            _ => Answer::Hidden,
        }
    }
}

async fn check(policy: Policy, mitm: bool) {
    // This sends nothing. It asks for the address that would be used.
    let socket = UdpSocket::bind("0.0.0.0:0").unwrap();
    socket
        .connect("192.0.2.1:9")
        .expect("this test needs a network");
    let lan = socket.local_addr().unwrap().ip().to_string();

    let [tls_port, socks5_port] = [(); 2].map(|()| application::free_port());
    let mut settings = json!({
        "bind_host": "0.0.0.0", "https_port": tls_port, "socks5_port": socks5_port,
        "allow_remote_admin": policy == Policy::AllClientsWithToken,
        "mitm": {"enabled": mitm, "root_ca_path": "certs"},
        "connect_timeout_secs": CONNECT_LIMIT.as_secs(),
    });
    if policy != Policy::LocalClients {
        settings["admin_token"] = TOKEN.into();
    }
    let (app, directory) = Application::with_settings(settings).await;
    let port = app.base.rsplit(':').next().unwrap().parse().unwrap();
    let proxy = Proxy {
        app,
        lan,
        port,
        tls_port,
        socks5_port,
    };
    // Not every system connects to all of these names.
    let reachable: Vec<_> = stream::iter(names(&proxy.lan))
        .filter(|name| {
            let connecting = TcpStream::connect((without_brackets(name).to_string(), port));
            async { matches!(timeout(CONNECT_LIMIT, connecting).await, Ok(Ok(_))) }
        })
        .map(str::to_string)
        .collect()
        .await;
    let wrong: Vec<_> = stream::iter(attempts(&proxy.lan))
        .map(|attempt| async {
            let attempt = attempt;
            let leads_nowhere =
                matches!(attempt.way, Way::Tunnel(_)) && !reachable.contains(&attempt.target);
            let expected = if leads_nowhere {
                Answer::Hidden
            } else {
                expected(&attempt, policy, &proxy.lan)
            };
            let answer = proxy.answer(&attempt).await;
            (answer != expected).then(|| format!("{attempt:?}: {answer:?} instead of {expected:?}"))
        })
        .buffer_unordered(64)
        .filter_map(std::future::ready)
        .collect()
        .await;
    drop(proxy.app);
    let _ = std::fs::remove_dir_all(directory);
    assert!(
        wrong.is_empty(),
        "{policy:?}, MITM {mitm}:\n{}",
        wrong.join("\n")
    );
}

#[tokio::test]
async fn without_a_token_only_local_clients_are_let_in() {
    tokio::join!(
        check(Policy::LocalClients, true),
        check(Policy::LocalClients, false)
    );
}

#[tokio::test]
async fn a_token_does_not_let_remote_clients_in() {
    tokio::join!(
        check(Policy::LocalClientsWithToken, true),
        check(Policy::LocalClientsWithToken, false)
    );
}

#[tokio::test]
async fn remote_clients_need_the_token_when_they_are_allowed() {
    tokio::join!(
        check(Policy::AllClientsWithToken, true),
        check(Policy::AllClientsWithToken, false)
    );
}

/// Browsers cannot send the token's header. They sign in with a page instead.
#[tokio::test]
async fn browsers_sign_in_with_the_token() {
    let (app, directory) = Application::with_settings(json!({"admin_token": TOKEN})).await;
    let browser = reqwest::Client::builder()
        .no_proxy()
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .unwrap();
    let page = format!("{}/api/sessions?limit=1", app.base);
    let ask = |accept, cookie: &str| {
        let request = browser.get(&page).header("accept", accept);
        request.header("cookie", cookie).send()
    };
    let location = |reply: &reqwest::Response| {
        let location = reply.headers()["location"].to_str().unwrap();
        location.to_string()
    };

    let reply = ask("text/html", "").await.unwrap();
    assert_eq!(reply.status(), 302);
    assert_eq!(location(&reply), "/login?next=/api/sessions%3Flimit%3D1");
    // Browsers fetch what the sign-in page names without a token.
    for public in ["login", "manifest.json", "icons/icon.svg"] {
        let reply = browser.get(format!("{}/{public}", app.base)).send().await;
        assert_eq!(reply.unwrap().status(), 200, "{public}");
    }
    let page = browser.get(format!("{}/login", app.base)).send().await;
    let page = page.unwrap().text().await.unwrap();
    assert!(page.contains(r#"<img src="/icons/icon.svg""#), "{page}");
    // Scripts could do nothing with a page.
    assert_eq!(ask("*/*", "").await.unwrap().status(), 401);

    let sign_in = |token| {
        browser
            .post(format!("{}/login", app.base))
            .header("content-type", "application/x-www-form-urlencoded")
            .body(format!("token={token}&next=/api/sessions%3Flimit%3D1"))
            .send()
    };
    let reply = sign_in("wrong").await.unwrap();
    assert!(!reply.headers().contains_key("set-cookie"));
    assert!(location(&reply).starts_with("/login?error=1"));

    let reply = sign_in(TOKEN).await.unwrap();
    assert_eq!(location(&reply), "/api/sessions?limit=1");
    let cookie = reply.headers()["set-cookie"].to_str().unwrap();
    let cookie = cookie.split(';').next().unwrap();
    assert_eq!(ask("*/*", cookie).await.unwrap().status(), 200);
    // Going back must not look like being signed out.
    let back = browser.get(format!("{}/login?next=/a", app.base));
    let reply = back.header("cookie", cookie).send().await.unwrap();
    assert_eq!(location(&reply), "/a");
    // Links to the sign-in page must not lead anywhere else, however browsers read them.
    for (next, page) in [
        ("//b.test", "/"),
        ("/%5Cb.test", "/"),
        ("/%09/b.test", "/"),
        ("/.//b.test", "/"),
        ("https://b.test", "/"),
        ("/login%3Ferror=1", "/"),
        ("/a%0D%0Ax:1", "/ax:1"),
        ("/%3Fa=1%23rules", "/?a=1#rules"),
    ] {
        let link = browser.get(format!("{}/login?next={next}", app.base));
        let reply = link.header("cookie", cookie).send().await.unwrap();
        assert_eq!(location(&reply), page, "{next}");
    }

    drop(app);
    let _ = std::fs::remove_dir_all(directory);
}
