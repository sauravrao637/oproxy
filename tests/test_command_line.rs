//! What the program says when it is not started as a proxy.

use std::process::{Command, Output, Stdio};
use std::time::{Duration, Instant};

fn oproxy(argument: &str) -> (Output, String, String) {
    let run = Command::new(env!("CARGO_BIN_EXE_oproxy"))
        .arg(argument)
        // Makes it stop at once if it starts as a proxy after all.
        .env("OPROXY_CONFIG", "no-such-file.yaml")
        .output();
    let output = run.unwrap();
    let text = |bytes: &[u8]| String::from_utf8(bytes.to_vec()).unwrap();
    let (out, err) = (text(&output.stdout), text(&output.stderr));
    (output, out, err)
}

#[test]
fn it_explains_itself() {
    for option in ["--help", "-h"] {
        let (output, out, _) = oproxy(option);
        assert!(output.status.success());
        assert!(out.contains("Usage: oproxy"), "{out}");
        assert!(out.contains("OPROXY_PORT"), "{out}");
    }
    for option in ["--version", "-V"] {
        let (output, out, _) = oproxy(option);
        assert!(output.status.success());
        assert_eq!(out.trim(), concat!("oproxy ", env!("CARGO_PKG_VERSION")));
    }
}

/// Starting anyway would hide that it did not do what was asked.
#[test]
fn it_refuses_options_that_it_does_not_have() {
    let (output, _, err) = oproxy("--port=9000");
    assert_eq!(output.status.code(), Some(2));
    assert!(
        err.starts_with("oproxy has no option --port=9000."),
        "{err}"
    );
}

/// People read this in the log of a container that does not start.
#[test]
fn it_says_why_it_cannot_start() {
    let taken = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let port = taken.local_addr().unwrap().port().to_string();
    let directory = std::env::temp_dir().join(format!("oproxy-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&directory).unwrap();
    std::fs::write(directory.join("a-file"), "").unwrap();
    std::fs::write(
        directory.join("upstream_proxy.json"),
        r#""socks5://proxy.test""#,
    )
    .unwrap();
    for (name, value, reason) in [
        ("OPROXY_CONFIG", "no-such-file.yaml", "no-such-file.yaml"),
        (
            "OPROXY_PORT",
            "many",
            "OPROXY_PORT has invalid value 'many'",
        ),
        ("OPROXY_BIND_HOST", "my house", "Invalid bind address"),
        ("OPROXY_PORT", &port, "Failed to bind listener"),
        (
            "OPROXY_LOG_DIR",
            "a-file",
            "Failed to write logs to 'a-file'",
        ),
        ("OPROXY_STORAGE_PATH", ".", "from upstream_proxy.json"),
    ] {
        let mut command = Command::new(env!("CARGO_BIN_EXE_oproxy"));
        for (name, _) in std::env::vars_os() {
            if name.to_string_lossy().starts_with("OPROXY_") {
                command.env_remove(name);
            }
        }
        command.current_dir(&directory);
        // The default port may be in use.
        command.env("OPROXY_PORT", "0").env(name, value);
        command.stdout(Stdio::null()).stderr(Stdio::piped());
        let mut run = command.spawn().unwrap();
        let deadline = Instant::now() + Duration::from_secs(20);
        while run.try_wait().unwrap().is_none() {
            if Instant::now() > deadline {
                run.kill().unwrap();
                panic!("it started with {name}={value}");
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        let output = run.wait_with_output().unwrap();
        assert_eq!(output.status.code(), Some(1), "{name}={value}");
        let err = String::from_utf8(output.stderr).unwrap();
        assert!(err.starts_with("oproxy could not start: "), "{err}");
        assert!(err.contains(reason), "{err}");
        assert_eq!(err.lines().count(), 1, "{err}");
    }
    let _ = std::fs::remove_dir_all(directory);
}
