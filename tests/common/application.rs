//! Runs the real `oproxy` program for tests.

use reqwest::{Client, StatusCode};
use serde_json::{Value, json};
use std::{
    net::{TcpListener, TcpStream, UdpSocket},
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
    time::Duration,
};

/// A port that refuses connections. It stays so while the returned connection exists,
/// as nothing else can take it. A socket that is only bound would not do: macOS does
/// not answer those who try to reach it.
#[allow(dead_code, reason = "not every test that shares this file needs it")]
pub fn closed_port() -> ([TcpStream; 2], u16) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let address = listener.local_addr().unwrap();
    let client = TcpStream::connect(address).unwrap();
    let (server, _) = listener.accept().unwrap();
    ([client, server], address.port())
}

/// A port for a program that binds it later. Systems hand out ports above 32767 to
/// whoever asks for any, so another test could get such a port in the meantime.
/// This one is lower, and holding its UDP twin keeps other tests from choosing it.
pub fn free_port() -> u16 {
    let is_free = |port: &u16| {
        let address = ("127.0.0.1", *port);
        let claim = UdpSocket::bind(address).map(std::mem::forget);
        claim.is_ok() && TcpListener::bind(address).is_ok()
    };
    (12_000..32_768).find(is_free).expect("no port is free")
}

pub struct Application {
    pub child: Child,
    pub base: String,
    pub client: Client,
}

impl Application {
    /// Starts oproxy with these settings on a free port, in a new directory that
    /// the caller removes. It accepts test servers with self-signed certificates.
    #[allow(dead_code, reason = "not every test that shares this file needs it")]
    pub async fn with_settings(settings: Value) -> (Self, PathBuf) {
        let directory = std::env::temp_dir().join(format!("oproxy-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&directory).unwrap();
        let port = free_port();
        let mut config = json!({
            "port": port, "bind_host": "127.0.0.1", "advertised_host": "127.0.0.1",
            "storage_path": directory.join("storage"), "update_check": false,
            "mitm": {"enabled": true, "root_ca_path": directory.join("certs")},
            "log": {"dir": directory.join("logs")},
        });
        let settings = settings.as_object().unwrap().clone();
        config.as_object_mut().unwrap().extend(settings);
        std::fs::write(directory.join("config.json"), config.to_string()).unwrap();
        let env = [("OPROXY_INSECURE_UPSTREAM", "true")];
        (Self::start(&directory, port, &env).await, directory)
    }

    /// Starts oproxy with the `config.json` in `directory`.
    pub async fn start(directory: &Path, port: u16, env: &[(&str, &str)]) -> Self {
        let log_path = directory.join(format!("process-{}.log", uuid::Uuid::new_v4()));
        let log = std::fs::File::create(&log_path).unwrap();
        let mut command = Command::new(env!("CARGO_BIN_EXE_oproxy"));
        // Do not inherit proxy, trust, or product configuration from the runner.
        for (name, _) in std::env::vars_os() {
            let upper = name.to_string_lossy().to_ascii_uppercase();
            if upper.starts_with("OPROXY_")
                || upper.ends_with("_PROXY")
                || upper.starts_with("SSL_CERT_")
                || upper == "RUST_LOG"
            {
                command.env_remove(name);
            }
        }
        let child = command
            .current_dir(directory)
            .envs(env.iter().copied())
            .env("OPROXY_CONFIG", directory.join("config.json"))
            .stdin(Stdio::null())
            .stdout(log.try_clone().unwrap())
            .stderr(log)
            .spawn()
            .unwrap();
        let mut app = Self {
            child,
            base: format!("http://127.0.0.1:{port}"),
            client: Client::builder()
                .no_proxy()
                .timeout(Duration::from_secs(3))
                .build()
                .unwrap(),
        };
        let deadline = tokio::time::Instant::now() + Duration::from_secs(20);
        loop {
            assert!(
                app.child.try_wait().unwrap().is_none(),
                "app exited: {}",
                std::fs::read_to_string(&log_path).unwrap()
            );
            if let Ok(response) = app.client.get(format!("{}/health", app.base)).send().await
                && response.status() == StatusCode::OK
            {
                return app;
            }
            assert!(tokio::time::Instant::now() < deadline, "startup timed out");
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    }

    /// The sessions, once there are `count` and all have ended. Recording happens in
    /// the background, so it can finish after the reply arrives.
    #[allow(dead_code, reason = "not every test that shares this file needs it")]
    pub async fn finished_sessions(&self, count: usize) -> Vec<Value> {
        let url = format!("{}/admin/sessions?include_bodies=true", self.base);
        let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        loop {
            let answer = self.client.get(&url).send().await.unwrap();
            let mut answer: Value = answer.json().await.unwrap();
            let sessions = answer["sessions"].as_array_mut().unwrap();
            if sessions.len() == count && sessions.iter().all(|s| s["metrics"].is_object()) {
                return std::mem::take(sessions);
            }
            assert!(tokio::time::Instant::now() < deadline, "{answer:#}");
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    }
}

impl Drop for Application {
    fn drop(&mut self) {
        if self.child.try_wait().ok().flatten().is_none() {
            let _ = self.child.kill();
            let _ = self.child.wait();
        }
    }
}
