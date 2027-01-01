#[derive(Debug, thiserror::Error)]
pub enum StartupError {
    #[error(transparent)]
    Config(#[from] crate::config::ConfigError),
    #[error("Invalid bind address '{addr}': {source}")]
    InvalidAddr {
        addr: String,
        source: std::net::AddrParseError,
    },
    #[error("Failed to bind listener on {addr}: {source}")]
    BindFailed {
        addr: String,
        source: std::io::Error,
    },
    #[error("Failed to write logs to '{directory}': {source}")]
    LogDirectory {
        directory: String,
        source: tracing_appender::rolling::InitError,
    },
    #[error(
        "{0}. It comes from upstream_proxy.json in the storage directory or, without \
         that, from upstream_proxy in the config file"
    )]
    UpstreamProxy(String),
    #[error("Failed to initialise certificate authority: {0}")]
    CaInit(String),
}
