//! What rules and settings must satisfy before they are stored.
//!
//! A rule that cannot work would otherwise do nothing, or break the traffic it
//! matches. Each check says in words what is wrong, for people as well as for the
//! assistant.

use axum::Json;
use axum::extract::{FromRequest, Request};
use axum::http::uri::Authority;
use axum::http::{HeaderName, HeaderValue, Method, StatusCode};
use axum::response::{IntoResponse, Response};
use base64::Engine as _;
use regex::Regex;
use serde::de::DeserializeOwned;
use std::net::IpAddr;

use crate::middleware::matcher::{Location, MatchMode};
use crate::middleware::plugins::access_control::AccessRule;
use crate::middleware::plugins::breakpoints::BreakpointRule;
use crate::middleware::plugins::capture_filter::{CaptureFilterConfig, FilterMode};
use crate::middleware::plugins::dns_override::DnsOverrides;
use crate::middleware::plugins::lua_engine::{LuaScript, check_syntax};
use crate::middleware::plugins::map_local::MapLocalRule;
use crate::middleware::plugins::map_remote::MapRemoteRule;
use crate::middleware::plugins::mock::{MockBehavior, MockResponse, MockRule};
use crate::middleware::plugins::routing::ThrottlingConfig;
use crate::middleware::plugins::rules::{RewriteAction, RewriteRuleSet};
use crate::webhooks::WebhookConfig;

use super::forward::ForwardWsReq;

/// A rule that is off may be unfinished, and one that broke can always be turned off.
pub(super) trait Validate {
    fn validate(&self) -> Result<(), String> {
        Ok(())
    }
}

impl Validate for ForwardWsReq {}
impl Validate for ThrottlingConfig {}
impl Validate for WebhookConfig {}

/// A JSON body that satisfies its checks. Others are answered with `422`.
pub(super) struct Valid<T>(pub(super) T);

impl<S: Send + Sync, T: DeserializeOwned + Validate> FromRequest<S> for Valid<T> {
    type Rejection = Response;

    async fn from_request(request: Request, state: &S) -> Result<Self, Response> {
        let body = Json::<T>::from_request(request, state).await;
        let Json(value) = body.map_err(IntoResponse::into_response)?;
        value.validate().map_err(unprocessable)?;
        Ok(Self(value))
    }
}

pub(super) fn unprocessable(error: String) -> Response {
    let body = Json(serde_json::json!({ "error": error }));
    (StatusCode::UNPROCESSABLE_ENTITY, body).into_response()
}

impl Validate for CaptureFilterConfig {
    fn validate(&self) -> Result<(), String> {
        if self.mode == FilterMode::Disabled {
            return Ok(());
        }
        let unusable = |host: &&String| host.is_empty() || host.contains(['/', ' ']);
        match self.hosts.iter().find(unusable) {
            Some(host) => Err(format!("{host:?} is not a host name, or a part of one")),
            None => Ok(()),
        }
    }
}

impl Validate for DnsOverrides {
    fn validate(&self) -> Result<(), String> {
        for (host, entry) in self.iter().filter(|(_, entry)| entry.enabled) {
            if !names_a_host(host) {
                return Err(format!(
                    "{host:?} is not a host name. Leave out the scheme, port and path; wildcards do not work here"
                ));
            }
            if !names_a_host(&entry.ip) {
                return Err(format!(
                    "{:?} is neither an IP address nor a host name",
                    entry.ip
                ));
            }
        }
        Ok(())
    }
}

/// An IP address or a host name. A name cannot end in a number, so `999.1.1.1` is neither.
fn names_a_host(value: &str) -> bool {
    if value.parse::<IpAddr>().is_ok() {
        return true;
    }
    // A complete name may end in the dot of the DNS root.
    let value = value.strip_suffix('.').unwrap_or(value);
    let is_label = |label: &str| {
        let allowed = |c: char| c.is_ascii_alphanumeric() || matches!(c, '-' | '_');
        !label.is_empty() && label.chars().all(allowed)
    };
    let last = value.rsplit('.').next().unwrap_or_default();
    let numeric = last.bytes().all(|byte| byte.is_ascii_digit());
    !numeric && value.split('.').all(is_label)
}

impl Validate for Location {
    fn validate(&self) -> Result<(), String> {
        for method in &self.methods {
            if Method::from_bytes(method.as_bytes()).is_err() {
                return Err(format!("{method:?} is not a method"));
            }
        }
        for (part, pattern) in [
            ("host", &self.host),
            ("path", &self.path),
            ("query", &self.query),
        ] {
            let Some(pattern) = pattern else { continue };
            match self.mode {
                MatchMode::Regex => check_regex(part, pattern)?,
                MatchMode::Glob if part == "host" && pattern.contains('/') => {
                    let example = "such as api.example.com";
                    return Err(format!("The host must be a name alone, {example}"));
                }
                MatchMode::Glob => {}
            }
        }
        Ok(())
    }
}

impl Validate for RewriteRuleSet {
    fn validate(&self) -> Result<(), String> {
        if !self.enabled {
            return Ok(());
        }
        self.location.validate()?;
        if self.actions.is_empty() {
            return Err("A rule needs at least one action".into());
        }
        self.actions.iter().try_for_each(Validate::validate)
    }
}

impl Validate for RewriteAction {
    fn validate(&self) -> Result<(), String> {
        match self {
            Self::SetHeader { name, value } | Self::AppendHeader { name, value } => {
                check_header(name, value)
            }
            Self::RemoveHeader { name } => check_header(name, ""),
            Self::SetQueryParam { name, .. } | Self::RemoveQueryParam { name } => {
                if name.is_empty() {
                    return Err("The query parameter needs a name".into());
                }
                Ok(())
            }
            Self::SetHost { value } => match value.parse::<Authority>() {
                Ok(host) if !host.as_str().contains('@') => Ok(()),
                _ => Err(format!("{value:?} is not a host, with or without a port")),
            },
            Self::SetPath { pattern, .. } => check_regex("path", &pattern.pattern),
            Self::ReplaceBody { pattern, .. } => check_body_regex(&pattern.pattern),
            Self::SetStatus { code } => check_status(*code),
            Self::Block { status } => check_status(*status),
            Self::Redirect { status, location } => {
                if !(300..400).contains(status) {
                    return Err(format!("{status} is not a redirect. Use 300 to 399"));
                }
                if location.is_empty() {
                    return Err("The redirect needs a location".into());
                }
                check_header("location", location)
            }
        }
    }
}

impl Validate for MapRemoteRule {
    fn validate(&self) -> Result<(), String> {
        if !self.enabled {
            return Ok(());
        }
        self.location.validate()?;
        let destination = &self.destination;
        let url = reqwest::Url::parse(destination).ok();
        let url = url.filter(|url| matches!(url.scheme(), "http" | "https") && url.has_host());
        let Some(url) = url else {
            let example = "such as https://staging.example.com";
            return Err(format!("{destination:?} is not an HTTP address, {example}"));
        };
        if url.query().is_some() || url.fragment().is_some() {
            return Err("The destination cannot have a query. Requests keep their own".into());
        }
        Ok(())
    }
}

impl Validate for MapLocalRule {
    fn validate(&self) -> Result<(), String> {
        if !self.enabled {
            return Ok(());
        }
        self.location.validate()
    }
}

impl Validate for AccessRule {
    fn validate(&self) -> Result<(), String> {
        if !self.enabled {
            return Ok(());
        }
        self.location.validate()
    }
}

impl Validate for BreakpointRule {
    fn validate(&self) -> Result<(), String> {
        if !self.enabled {
            return Ok(());
        }
        self.location.validate()
    }
}

impl Validate for MockRule {
    fn validate(&self) -> Result<(), String> {
        if !self.enabled {
            return Ok(());
        }
        self.location.validate()?;
        match &self.behavior {
            None => check_mock_responses(&self.responses),
            Some(MockBehavior::HttpResponse { responses }) => check_mock_responses(responses),
            Some(MockBehavior::WebSocketScript { frames }) => frames.iter().try_for_each(|frame| {
                if matches!(frame.opcode, 1 | 2 | 8..=10) {
                    return Ok(());
                }
                Err(format!("{} is not a WebSocket opcode", frame.opcode))
            }),
            Some(MockBehavior::GrpcScript { messages, trailers }) => {
                for message in messages {
                    let payload = &message.payload_base64;
                    let decoded = base64::engine::general_purpose::STANDARD.decode(payload);
                    decoded.map_err(|error| format!("A message is not valid Base64: {error}"))?;
                }
                for (name, value) in trailers {
                    check_header(name, value)?;
                }
                Ok(())
            }
            Some(MockBehavior::TunnelDecision { .. }) => Ok(()),
        }
    }
}

fn check_mock_responses(responses: &[MockResponse]) -> Result<(), String> {
    if responses.is_empty() {
        return Err("A mock needs at least one response".into());
    }
    responses.iter().try_for_each(|response| {
        check_status(response.status)?;
        let mut headers = response.headers.iter();
        headers.try_for_each(|(name, value)| check_header(name, value))
    })
}

impl Validate for LuaScript {
    fn validate(&self) -> Result<(), String> {
        if !self.enabled {
            return Ok(());
        }
        check_syntax(&self.code)
    }
}

/// Informational statuses would leave the client waiting for a real one.
fn check_status(status: u16) -> Result<(), String> {
    if (200..1000).contains(&status) {
        return Ok(());
    }
    Err(format!("{status} is not a status that ends a request"))
}

fn check_header(name: &str, value: &str) -> Result<(), String> {
    if HeaderName::from_bytes(name.as_bytes()).is_err() {
        return Err(format!("{name:?} is not a header name"));
    }
    if HeaderValue::from_bytes(value.as_bytes()).is_err() {
        return Err(format!("The value of {name} contains control characters"));
    }
    Ok(())
}

/// Bodies may hold any bytes, and so may patterns for them.
fn check_body_regex(pattern: &str) -> Result<(), String> {
    regex::bytes::Regex::new(pattern)
        .map(|_| ())
        .map_err(|error| format!("The body pattern is not a valid regex: {error}"))
}

fn check_regex(part: &str, pattern: &str) -> Result<(), String> {
    Regex::new(pattern)
        .map(|_| ())
        .map_err(|error| format!("The {part} pattern is not a valid regex: {error}"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::engine::check_upstream_proxy;
    use serde_json::{Value, json};

    fn check<T: DeserializeOwned + Validate>(value: Value) -> Result<(), String> {
        serde_json::from_value::<T>(value).unwrap().validate()
    }

    #[test]
    fn overrides_need_a_plain_host_and_an_address() {
        let one = |host: &str, ip: &str| check::<DnsOverrides>(json!({host: {"ip": ip}}));
        for (host, ip) in [
            ("a.test", "10.0.0.1"),
            ("a.test", "::1"),
            ("a.test", "db_1"),
            ("10.1.1.1", "localhost"),
            ("a.test.", "b.test."),
        ] {
            one(host, ip).unwrap();
        }
        for (host, ip) in [
            ("*.a.test", "10.0.0.1"),
            ("http://a.test/", "10.0.0.1"),
            ("a.test:80", "10.0.0.1"),
            ("a.test", "999.1.1.1"),
            ("a.test..", "10.0.0.1"),
            (".", "10.0.0.1"),
            ("a.test", "http://10.0.0.1"),
            ("", "10.0.0.1"),
            ("a.test", ""),
        ] {
            one(host, ip).unwrap_err();
        }
        check::<DnsOverrides>(json!({"*": {"ip": "", "enabled": false}})).unwrap();
    }

    #[test]
    fn capture_filters_list_hosts_not_addresses() {
        let check =
            |host: &str| check::<CaptureFilterConfig>(json!({"mode": "denylist", "hosts": [host]}));
        check("*.a.test:8443").unwrap();
        check("cdn.").unwrap();
        check("https://a.test/").unwrap_err();
        check("").unwrap_err();
        let off = json!({"mode": "disabled", "hosts": ["https://a.test/"]});
        self::check::<CaptureFilterConfig>(off).unwrap();
    }

    #[test]
    fn rules_that_cannot_work_are_refused() {
        let rule = |location: Value, action: Value| {
            check::<RewriteRuleSet>(json!({
                "name": "r", "enabled": true, "location": location, "actions": [action],
            }))
        };
        let fine = json!({"type": "set_status", "code": 418});
        for location in [
            json!({"host": "https://a.test/"}),
            json!({"path": "(", "mode": "regex"}),
            json!({"methods": ["GE T"]}),
        ] {
            rule(location, fine.clone()).unwrap_err();
        }
        for location in [
            json!({"host": "*.a.test:8443", "path": "(", "methods": ["PROPFIND"]}),
            json!({"host": "^a", "mode": "regex"}),
        ] {
            rule(location, fine.clone()).unwrap();
        }
        for (action, works) in [
            (
                json!({"type": "set_header", "name": "x-a", "value": "ü"}),
                true,
            ),
            (
                json!({"type": "set_header", "name": "x a", "value": ""}),
                false,
            ),
            (
                json!({"type": "set_header", "name": "x-a", "value": "a\nb"}),
                false,
            ),
            (json!({"type": "remove_header", "name": ""}), false),
            (
                json!({"type": "set_query_param", "name": "", "value": ""}),
                false,
            ),
            (json!({"type": "set_host", "value": "b.test:81"}), true),
            (json!({"type": "set_host", "value": "http://b.test"}), false),
            (
                json!({"type": "set_path", "pattern": "[", "replacement": ""}),
                false,
            ),
            (json!({"type": "set_status", "code": 0}), false),
            (json!({"type": "block", "status": 100}), false),
            (
                json!({"type": "redirect", "status": 302, "location": "/b"}),
                true,
            ),
            (
                json!({"type": "redirect", "status": 200, "location": "/b"}),
                false,
            ),
        ] {
            assert_eq!(rule(json!({}), action.clone()).is_ok(), works, "{action}");
        }
        let empty =
            |enabled: bool| check::<RewriteRuleSet>(json!({"name": "r", "enabled": enabled}));
        empty(true).unwrap_err();
        empty(false).unwrap();
    }

    #[test]
    fn destinations_and_proxies_must_be_addresses() {
        for (destination, works) in [
            ("https://a.test:9000", true),
            ("http://a.test/base", true),
            ("a.test", false),
            ("ftp://a.test", false),
            ("https://a.test/?x=1", false),
        ] {
            let rule = json!({"name": "r", "enabled": true, "destination": destination});
            assert_eq!(check::<MapRemoteRule>(rule).is_ok(), works, "{destination}");
        }
        for (proxy, works) in [
            ("http://user:pw@proxy.test:3128", true),
            ("garbage", false),
            ("ftp://x", false),
            ("socks5://x:1080", false),
        ] {
            assert_eq!(check_upstream_proxy(proxy).is_ok(), works, "{proxy}");
        }
    }

    #[test]
    fn mocks_and_scripts_must_be_complete() {
        let mock = |responses: Value, behavior: Value| {
            check::<MockRule>(json!({
                "name": "m", "enabled": true, "location": {},
                "responses": responses, "behavior": behavior,
            }))
        };
        let reply = |status: u16| json!([{"status": status, "headers": {}, "body": ""}]);
        mock(reply(200), Value::Null).unwrap();
        mock(reply(0), Value::Null).unwrap_err();
        mock(json!([]), Value::Null).unwrap_err();
        let grpc = |payload: &str| {
            let messages = json!([{"payload_base64": payload}]);
            json!({"type": "grpc_script", "messages": messages, "trailers": {"grpc-status": "0"}})
        };
        mock(json!([]), grpc("CgE=")).unwrap();
        mock(json!([]), grpc("not base64")).unwrap_err();

        let script =
            |code: &str| check::<LuaScript>(json!({"name": "s", "code": code, "enabled": true}));
        script("if request then request.method = 'PUT' end").unwrap();
        let error = script("x = 1\nif then").unwrap_err();
        assert!(error.starts_with("line 2: "), "{error}");
    }

    #[test]
    fn body_patterns_may_match_bytes() {
        let set = |pattern: &str| {
            check::<RewriteRuleSet>(json!({
                "id": "", "name": "x", "enabled": true, "applies_to": "response",
                "location": {"mode": "glob"},
                "actions": [{"type": "replace_body", "pattern": pattern, "replacement": ""}],
            }))
        };
        set(r"(?-u:\xFF)").unwrap();
        set("(").unwrap_err();
    }
}
