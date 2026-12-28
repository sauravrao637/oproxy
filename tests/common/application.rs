//! Runs the real `oproxy` program for tests.

use reqwest::{Client, StatusCode};
use std::{
    path::Path,
    process::{Child, Command, Stdio},
    time::Duration,
};

pub struct Application {
    pub child: Child,
    pub base: String,
    pub client: Client,
}

impl Application {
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
}

impl Drop for Application {
    fn drop(&mut self) {
        if self.child.try_wait().ok().flatten().is_none() {
            let _ = self.child.kill();
            let _ = self.child.wait();
        }
    }
}
