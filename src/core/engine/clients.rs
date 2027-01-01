//! The HTTP clients that connect to upstream servers.

use super::{certified_for, insecure_upstream_enabled};
use crate::core::forward::{MAX_HTTP1_HEADERS, MAX_HTTP2_HEADER_BYTES};
use reqwest::{Client, ClientBuilder, redirect::Policy};
use std::{borrow::Cow, collections::HashMap, net::IpAddr, time::Duration};

#[derive(Clone)]
pub(crate) struct ClientSet {
    /// Gives up after the configured timeout. For requests that oproxy makes.
    pub(crate) timed: Client,
    /// Waits as long as the client does. For proxied requests, such as large
    /// downloads and event streams.
    pub(crate) streaming: Client,
    /// Speaks HTTP/1.1 alone, and waits as long. WebSockets start with it.
    pub(crate) http1: Client,
}

/// Settings that stay the same while oproxy runs.
pub(super) struct ClientSettings {
    pub(super) timeout: Option<Duration>,
    pub(super) max_idle_per_host: usize,
    pub(super) idle_timeout: Duration,
}

pub(super) struct UpstreamClients {
    settings: ClientSettings,
    pub(super) default: ClientSet,
    has_upstream_proxy: bool,
    /// Clients for hosts with a DNS override, and the address they connect to.
    /// They are separate so that a changed override never reuses a connection
    /// to the previous address.
    overridden: HashMap<String, (IpAddr, ClientSet)>,
}

impl UpstreamClients {
    pub(super) fn new(settings: ClientSettings, upstream_proxy: Option<String>) -> Self {
        Self {
            has_upstream_proxy: upstream_proxy.is_some(),
            default: build(&settings, Route::Usual { upstream_proxy }),
            settings,
            overridden: HashMap::new(),
        }
    }

    pub(super) fn set_upstream_proxy(&mut self, upstream_proxy: Option<String>) {
        self.has_upstream_proxy = upstream_proxy.is_some();
        self.default = build(&self.settings, Route::Usual { upstream_proxy });
    }

    pub(super) fn timeout(&self) -> Option<Duration> {
        self.settings.timeout
    }

    pub(super) fn uses_upstream_proxy(&self) -> bool {
        self.has_upstream_proxy
    }

    pub(super) fn known(&self, host: &str, address: IpAddr) -> Option<ClientSet> {
        let (known, set) = self.overridden.get(host)?;
        (*known == address).then(|| set.clone())
    }

    /// Clients that connect to `address` for `host`.
    pub(super) fn connecting_to(&mut self, host: &str, address: IpAddr) -> ClientSet {
        self.known(host, address).unwrap_or_else(|| {
            let set = build(&self.settings, Route::Direct { host, address });
            self.overridden
                .insert(host.to_string(), (address, set.clone()));
            set
        })
    }
}

enum Route<'a> {
    /// Through the upstream proxy if there is one, and by DNS.
    Usual { upstream_proxy: Option<String> },
    /// Straight to an address. A proxy would look up the host itself.
    Direct { host: &'a str, address: IpAddr },
}

fn build(settings: &ClientSettings, route: Route<'_>) -> ClientSet {
    // Skips upstream TLS verification, for debugging servers with self-signed
    // certificates.
    let insecure = insecure_upstream_enabled();
    if insecure {
        tracing::warn!(
            "OPROXY_INSECURE_UPSTREAM is set: upstream TLS certificate verification is DISABLED"
        );
    }
    let builder = |protocols: &[&str]| {
        // Else `HTTP_PROXY` and its like decide where traffic goes, without anyone
        // telling oproxy. They may even name it, which makes every request a loop.
        let builder = Client::builder()
            .no_proxy()
            .pool_max_idle_per_host(settings.max_idle_per_host)
            .pool_idle_timeout(settings.idle_timeout)
            .redirect(Policy::none())
            .http1_max_headers(MAX_HTTP1_HEADERS)
            .http2_max_header_list_size(MAX_HTTP2_HEADER_BYTES)
            .danger_accept_invalid_certs(insecure)
            .no_gzip()
            .no_deflate()
            .no_brotli()
            .no_zstd();
        // Else a server may leave a connection or an upload unread for 30 seconds only.
        #[cfg(target_os = "linux")]
        let builder = builder.tcp_user_timeout(None);
        match &route {
            Route::Usual { upstream_proxy } => {
                let Some(proxy) = upstream_proxy else {
                    return builder;
                };
                match parse_upstream_proxy(proxy) {
                    Ok(proxy) => builder.proxy(proxy),
                    Err(error) => {
                        tracing::error!("Sending requests without an upstream proxy: {error}");
                        builder
                    }
                }
            }
            // Port 0 stands for the port in the URL.
            Route::Direct { host, address } => {
                let builder = builder.resolve(host, (*address, 0).into());
                // The URL has the new address then, but not the server's certificate.
                match host.parse() {
                    Ok(asked_for) if !insecure => {
                        match certified_for::tls_config(asked_for, protocols) {
                            Ok(config) => builder.tls_backend_preconfigured(config),
                            Err(error) => {
                                tracing::error!(%error, "Certificates must name the new address");
                                builder
                            }
                        }
                    }
                    _ => builder,
                }
            }
        }
    };
    let mut timed = builder(&["h2", "http/1.1"]);
    if let Some(limit) = settings.timeout {
        timed = timed.timeout(limit);
    }
    ClientSet {
        timed: finish(timed),
        streaming: finish(builder(&["h2", "http/1.1"])),
        http1: finish(builder(&["http/1.1"]).http1_only()),
    }
}

fn finish(builder: ClientBuilder) -> Client {
    builder.build().unwrap_or_else(|error| {
        tracing::error!(
            %error,
            "failed to build an HTTP client with the configured settings; falling back to the \
             default client, without the timeout, pool and upstream-proxy settings"
        );
        Client::new()
    })
}

/// Configurations may name a proxy as `proxy.test:3128`, which older versions also saved.
fn with_scheme(proxy: &str) -> Cow<'_, str> {
    if proxy.contains("://") {
        proxy.into()
    } else {
        format!("http://{proxy}").into()
    }
}

/// The upstream proxy that the settings name, or why it cannot be used.
pub(crate) fn parse_upstream_proxy(proxy: &str) -> Result<reqwest::Proxy, String> {
    let proxy = with_scheme(proxy);
    check_upstream_proxy(&proxy)?;
    reqwest::Proxy::all(&*proxy).map_err(|error| error.to_string())
}

/// Accepts what the HTTP client can use as an upstream proxy.
pub fn check_upstream_proxy(proxy: &str) -> Result<(), String> {
    let url = reqwest::Url::parse(proxy).ok();
    match url.filter(|url| matches!(url.scheme(), "http" | "https") && url.has_host()) {
        Some(_) => Ok(()),
        None => Err(
            "The upstream proxy must be an address such as http://proxy.example.com:3128".into(),
        ),
    }
}
