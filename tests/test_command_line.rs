//! What the program says when it is not started as a proxy.

use std::process::{Command, Output};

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
