//! Decides which server gets a request, and how to reach it.

use super::{
    Ended, InFlight, ProxyEngine,
    clients::ClientSet,
    wire::{sanitize_forwarded_request_headers, target_url, upstream_headers, upstream_path},
};
use crate::middleware::{HeaderMap, RequestContext, plugins::dns_override::overridden};
use crate::redaction::loggable_url;
use crate::session::{FlowStage, FlowTargetSource, RequestFlowEvent};
use axum::http::StatusCode;
use std::net::IpAddr;

pub(crate) struct PreparedUpstream {
    pub(crate) url: String,
    pub(crate) headers: reqwest::header::HeaderMap,
    pub(crate) method: reqwest::Method,
    pub(crate) instead: Option<Override>,
}

/// Where to connect for a host, as a DNS override says.
pub(crate) struct Override {
    /// The host that the client asked for. The server's certificate must name it.
    host: String,
    pub(crate) address: IpAddr,
}

impl PreparedUpstream {
    /// Sends the request to the server in its URL, whatever the settings say.
    #[allow(
        dead_code,
        reason = "only the control plane, in the binary, sends these"
    )]
    pub(crate) fn as_given(request: &RequestContext) -> Result<Self, Ended> {
        let method = parse_method(&request.method)
            .map_err(|(status, message)| Ended::with(status, message))?;
        let mut headers = request.headers.clone();
        sanitize_forwarded_request_headers(&mut headers);
        headers.remove("content-length");
        headers.remove("proxy-authorization");
        Ok(Self {
            url: request.uri.clone(),
            headers: headers.to_http(),
            method,
            instead: None,
        })
    }
}

impl ProxyEngine {
    /// Settles where the request goes, and strips what must not go there.
    pub(crate) async fn prepare_upstream(
        &self,
        exchange: &mut InFlight,
    ) -> Result<PreparedUpstream, Ended> {
        let resolved = self.resolve(&mut exchange.request).await;
        if let Some(guard) = &mut exchange.guard {
            guard.follow(&exchange.request);
        }
        let upstream = resolved.map_err(|(status, message)| {
            if let Some(guard) = &mut exchange.guard {
                guard.fail(status, FlowStage::TargetResolution, &message);
            }
            Ended::with(status, message)
        })?;
        exchange.request.push_flow(RequestFlowEvent::Forwarded {
            target: upstream.url.clone(),
        });
        if let Some(guard) = &mut exchange.guard {
            guard.follow(&exchange.request);
        }
        Ok(upstream)
    }

    async fn resolve(
        &self,
        request: &mut RequestContext,
    ) -> Result<PreparedUpstream, (StatusCode, String)> {
        let destination = request.destination.take();
        sanitize_forwarded_request_headers(&mut request.headers);
        let path = upstream_path(&request.uri);
        let mut url = target_url(
            destination.as_deref(),
            &request.host,
            &path,
            &mut request.headers,
        );
        self.keep_proxy_credentials_private(&url, &mut request.headers)
            .await;
        let mut headers = upstream_headers(&request.headers);
        let bad_gateway = |message| (StatusCode::BAD_GATEWAY, message);
        let instead = self
            .apply_dns_override(&mut url, &mut headers)
            .await
            .map_err(bad_gateway)?;
        let address = instead.as_ref().map(|instead| instead.address);
        let selected = match address {
            Some(address) => Some((FlowTargetSource::DnsOverride, address.to_string())),
            None if destination.is_none() => Some((FlowTargetSource::OriginalHost, url.clone())),
            None => None,
        };
        if let Some((source, target)) = selected {
            request.push_flow(RequestFlowEvent::TargetSelected {
                source,
                target,
                rule_id: None,
                rule_name: None,
            });
        }
        if self.is_self_proxy(&url, address) {
            if destination.is_none() && address.is_none() {
                return Err((
                    StatusCode::NOT_FOUND,
                    format!("This is oproxy itself, which has no page at {path}. Its UI is at /."),
                ));
            }
            tracing::warn!(url = %loggable_url(&url), "Proxy loop detected");
            return Err(bad_gateway(
                "Proxy error: Proxy loop detected (request forwarded to the proxy itself)".into(),
            ));
        }
        let method = parse_method(&request.method)?;
        Ok(PreparedUpstream {
            url,
            headers,
            method,
            instead,
        })
    }

    /// Credentials for a proxy are not for the server. They stay if the next proxy
    /// may want them, which sees nothing of HTTPS.
    pub(super) async fn keep_proxy_credentials_private(&self, url: &str, headers: &mut HeaderMap) {
        let is_for_next_proxy =
            url.starts_with("http://") && self.clients.read().await.uses_upstream_proxy();
        if !is_for_next_proxy {
            headers.remove("proxy-authorization");
        }
    }

    /// What a DNS override says about the host of a URL, if there is one.
    pub(super) async fn apply_dns_override(
        &self,
        url: &mut String,
        headers: &mut reqwest::header::HeaderMap,
    ) -> Result<Option<Override>, String> {
        let Some(host) = host_of(url) else {
            return Ok(None);
        };
        let Some(address) = self.overridden_address(&host).await? else {
            return Ok(None);
        };
        // Clients do not look up a host that is an address already.
        if let Ok(mut parsed) = reqwest::Url::parse(url)
            && parsed.domain().is_none()
        {
            if let Ok(host) = parsed.authority().parse() {
                headers.insert(reqwest::header::HOST, host);
            }
            if parsed.set_ip_host(address).is_ok() {
                *url = parsed.into();
            }
        }
        Ok(Some(Override { host, address }))
    }

    /// The clients to send a prepared request with.
    pub(super) async fn clients_for(&self, upstream: &PreparedUpstream) -> ClientSet {
        let Some(Override { host, address }) = &upstream.instead else {
            return self.clients.read().await.default.clone();
        };
        let known = self.clients.read().await.known(host, *address);
        match known {
            Some(set) => set,
            None => self.clients.write().await.connecting_to(host, *address),
        }
    }

    /// The address that a DNS override gives for `host`.
    async fn overridden_address(&self, host: &str) -> Result<Option<IpAddr>, String> {
        let Some(value) = overridden(&self.dns_overrides, host).await else {
            return Ok(None);
        };
        if let Ok(address) = value.parse() {
            return Ok(Some(address));
        }
        let mut found = tokio::net::lookup_host((value.as_str(), 0)).await.ok();
        match found.as_mut().and_then(Iterator::next) {
            Some(found) => Ok(Some(found.ip())),
            None => Err(format!(
                "Proxy error: the DNS override for {host} is '{value}', which is not an address"
            )),
        }
    }

    /// Whether a URL leads back to oproxy.
    pub(crate) fn is_self_proxy(&self, target_url: &str, address: Option<IpAddr>) -> bool {
        let Ok(url) = reqwest::Url::parse(target_url) else {
            return false;
        };
        let Some(host) = url.host_str() else {
            return false;
        };
        let host_clean = address.map_or_else(|| host.to_ascii_lowercase(), |ip| ip.to_string());

        let target_port = url
            .port()
            .unwrap_or_else(|| if url.scheme() == "https" { 443 } else { 80 });

        if target_port != self.bind_port {
            return false;
        }

        // 1. Loopback and wildcard hosts
        if matches!(
            host_clean.as_str(),
            "localhost" | "127.0.0.1" | "::1" | "0.0.0.0" | "[::]"
        ) {
            return true;
        }

        // 2. Direct match with configured bind_host
        let bind_host_clean = self
            .bind_host
            .split(':')
            .next()
            .unwrap_or(&self.bind_host)
            .trim()
            .to_ascii_lowercase();
        if host_clean == bind_host_clean {
            return true;
        }
        // 3. If bound to wildcard, check matching LAN hosts
        if matches!(bind_host_clean.as_str(), "0.0.0.0" | "::" | "[::]")
            && self.self_lan_hosts.contains(&host_clean)
        {
            return true;
        }

        false
    }
}

fn parse_method(method: &str) -> Result<reqwest::Method, (StatusCode, String)> {
    reqwest::Method::from_bytes(method.as_bytes()).map_err(|error| {
        tracing::warn!(%method, %error, "rejecting invalid HTTP method");
        (StatusCode::BAD_REQUEST, "invalid HTTP method".to_string())
    })
}

/// The host in a URL, as an override would name it.
fn host_of(url: &str) -> Option<String> {
    let url = reqwest::Url::parse(url).ok()?;
    Some(url.host_str()?.trim_matches(['[', ']']).to_string())
}
