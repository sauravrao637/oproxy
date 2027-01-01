//! Decides which server gets a request, and how to reach it.

use super::{
    Ended, InFlight, Patience, ProxyEngine,
    clients::ClientSet,
    wire::{
        destination_origin, host_header, sanitize_forwarded_request_headers,
        unknown_transfer_coding, upstream_headers, upstream_path,
    },
};
use crate::middleware::{
    HeaderMap, RequestContext, plugins::dns_override::overridden, split_origin,
};
use crate::redaction::loggable_url;
use crate::session::{FlowStage, FlowTargetSource, RequestFlowEvent};
use axum::http::StatusCode;
use std::net::IpAddr;
use tokio::time::timeout_at;

pub(crate) struct PreparedUpstream {
    pub(crate) url: String,
    /// See [`needs_http1`](Self::needs_http1) about their `Host`.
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
    pub(crate) fn as_given(request: &RequestContext) -> Result<Self, Ended> {
        let method = parse_method(&request.method)
            .map_err(|(status, message)| Ended::with(status, message))?;
        let mut headers = request.headers.clone();
        sanitize_forwarded_request_headers(&mut headers);
        headers.remove("proxy-authorization");
        let headers = upstream_headers(&headers, &request.uri);
        Ok(Self {
            url: request.uri.clone(),
            headers,
            method,
            instead: None,
        })
    }

    /// Whether only HTTP/1 can carry the `Host` of this request.
    ///
    /// HTTP/2 names the server once, in a field that the HTTP library fills from the
    /// URL. Servers refuse a `Host` that says something else.
    pub(super) fn needs_http1(&self) -> bool {
        self.headers.contains_key(reqwest::header::HOST)
    }
}

impl ProxyEngine {
    /// Settles where the request goes, and strips what must not go there.
    pub(crate) async fn prepare_upstream(
        &self,
        exchange: &mut InFlight,
        patience: Patience,
    ) -> Result<PreparedUpstream, Ended> {
        let resolving = self.resolve(&mut exchange.request, exchange.is_bare);
        let resolved = match patience {
            Patience::Unlimited => resolving.await,
            Patience::Until(deadline) => {
                timeout_at(deadline, resolving).await.unwrap_or_else(|_| {
                    let message = "Proxy error: looking up the server took too long";
                    Err((StatusCode::BAD_GATEWAY, message.into()))
                })
            }
        };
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
        is_bare: bool,
    ) -> Result<PreparedUpstream, (StatusCode, String)> {
        if let Some(coding) = unknown_transfer_coding(&request.headers) {
            let message = format!("Bodies with the transfer coding {coding} are not supported");
            return Err((StatusCode::NOT_IMPLEMENTED, message));
        }
        let destination = request.destination.take();
        sanitize_forwarded_request_headers(&mut request.headers);
        let path = upstream_path(&request.uri);
        let (asked_for, _) = split_origin(&request.uri);
        let origin = match destination.as_deref() {
            Some(destination) => destination_origin(destination),
            None => format!("http://{}", request.host),
        };
        // Clients may call a server by another name. One that a rule chose is called
        // by its own.
        let is_rerouted = destination.is_some() && origin != asked_for;
        if is_rerouted && let Some(host) = host_header(&origin) {
            request.headers.insert("host", host);
        } else if !request.headers.contains_key("host") {
            request.headers.insert("host", request.host.clone());
        }
        let mut url = format!("{origin}{path}");
        self.keep_proxy_credentials_private(&url, &mut request.headers)
            .await;
        let mut headers = upstream_headers(&request.headers, &url);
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
        let is_as_asked = destination.is_none() && address.is_none();
        // Clients of a proxy send a full URL, so a bare path is for oproxy. Its `Host`
        // may be a name that leads here through a port mapping, which oproxy cannot
        // see: passing the request on would bring it back again and again.
        let is_for_oproxy = is_as_asked && is_bare;
        if is_for_oproxy || self.leads_back(&url, address).await {
            if is_as_asked {
                return Err((
                    StatusCode::NOT_FOUND,
                    format!(
                        "This is oproxy itself, which serves nothing at {path} under this address. \
                         Its UI opens at localhost on the machine it runs on, and on others once \
                         OPROXY_ALLOW_REMOTE_ADMIN and OPROXY_ADMIN_TOKEN are set. In a container, \
                         OPROXY_ADVERTISED_HOST tells it by which other name it is reached."
                    ),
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
            if let Some(Ok(host)) = host_header(url).map(|host| host.parse()) {
                headers.entry(reqwest::header::HOST).or_insert(host);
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

    /// The client to send a prepared request with, unless it opens a WebSocket.
    pub(super) async fn client_for(&self, upstream: &PreparedUpstream) -> reqwest::Client {
        let clients = self.clients_for(upstream).await;
        if upstream.needs_http1() {
            clients.http1
        } else {
            clients.streaming
        }
    }

    /// Who a connection for a prepared request is made to, in words for the client.
    pub(super) async fn next_hop(&self, instead: Option<&Override>) -> &'static str {
        if instead.is_none() && self.clients.read().await.uses_upstream_proxy() {
            "upstream proxy"
        } else {
            "upstream server"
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

    /// Whether a URL leads back to oproxy, at `address` if an override gives one.
    pub(crate) async fn leads_back(&self, url: &str, address: Option<IpAddr>) -> bool {
        let port = reqwest::Url::parse(url).ok();
        let port = port.and_then(|url| url.port_or_known_default());
        let (Some(host), Some(port)) = (host_of(url), port) else {
            return false;
        };
        if !self.own_address.uses_port(port) {
            return false;
        }
        let host = address.map_or(host, |address| address.to_string());
        // Not every resolver knows `localhost.`, which is the same name.
        tokio::net::lookup_host((host.trim_end_matches('.'), port))
            .await
            .is_ok_and(|mut found| found.any(|address| self.own_address.is_at(address)))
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
