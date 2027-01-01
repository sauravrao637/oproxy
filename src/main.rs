use std::process::ExitCode;

const HELP: &str = "\
Shows, records and changes the HTTP traffic that passes through it.

Usage: oproxy [--help | --version]

Settings come from environment variables and a YAML file:
  OPROXY_CONFIG       the file (default: ./configs/default.yaml)
  OPROXY_PORT         port of the proxy and its web UI (default: 8080)
  OPROXY_BIND_HOST    address to listen on (default: 127.0.0.1)
  OPROXY_ADMIN_TOKEN  password of the web UI and the admin API

All of them: https://github.com/sauravrao637/oproxy/blob/master/docs/configuration.md";

#[tokio::main]
async fn main() -> ExitCode {
    let argument = std::env::args_os().nth(1);
    match argument.as_ref().map(|argument| argument.to_string_lossy()) {
        None => {
            if let Err(error) = oproxy::run().await {
                eprintln!("oproxy could not start: {error}");
                return ExitCode::FAILURE;
            }
        }
        Some(argument) => match &*argument {
            "-h" | "--help" => println!("oproxy {}\n{HELP}", env!("CARGO_PKG_VERSION")),
            "-V" | "--version" => println!("oproxy {}", env!("CARGO_PKG_VERSION")),
            unknown => {
                eprintln!("oproxy has no option {unknown}.\n\n{HELP}");
                return ExitCode::from(2);
            }
        },
    }
    ExitCode::SUCCESS
}
