//! Unified rewrite-rule engine — the single replacement for the former
//! `RewriteMiddleware`, `HeaderMapMiddleware`, and `ModificationMiddleware`.
//!
//! A [`RewriteRuleSet`] couples a [`Location`] (multi-criteria matcher) with
//! an ordered list of [`RewriteAction`]s and an [`AppliesTo`] selector.
//! Rules are evaluated in insertion order; all enabled rules whose location
//! matches are applied (not first-match). Within a rule, actions are applied
//! in Vec order. If a `Block` or `Redirect` action fires it short-circuits the
//! rest of the chain for that request.

use crate::core::forward::BodyHint;
use crate::middleware::matcher::{Location, MatchTarget};
use crate::middleware::{
    HeaderMap, InterceptedResponse, Middleware, MiddlewareAction, RequestContext, ResponseContext,
    append_header, header_value, hint_for_rules, path_of, remove_header, remove_query_param,
    set_header, set_query_param, split_origin,
};
use crate::session::{FlowRuleKind, FlowShortCircuitReason, RequestFlowEvent};
use async_trait::async_trait;
use bytes::Bytes;
use encoding_rs::{Encoding, UTF_8};
use regex::Regex;
use serde::{Deserialize, Serialize};
use std::sync::{Arc, OnceLock};
use tokio::sync::RwLock;
use uuid::Uuid;

/// A regex pattern that compiles once on first use and caches the result.
/// Serialises/deserialises as a plain string for JSON compatibility.
#[derive(Debug)]
pub struct CompiledPattern {
    pub pattern: String,
    regex: OnceLock<Option<Arc<Regex>>>,
    bytes_regex: OnceLock<Option<Arc<regex::bytes::Regex>>>,
}

impl CompiledPattern {
    pub fn new(pattern: impl Into<String>) -> Self {
        Self {
            pattern: pattern.into(),
            regex: OnceLock::new(),
            bytes_regex: OnceLock::new(),
        }
    }

    /// Replaces matches in a body and leaves every other byte alone, text or
    /// not. Returns `None` when nothing changed.
    fn replace_in_body(
        &self,
        body: &Bytes,
        headers: &HeaderMap,
        replacement: &str,
    ) -> Option<Bytes> {
        // Some bytes have no text that leads back to them, and some patterns are for
        // bytes alone.
        if let Some(charset) = legacy_charset(headers)
            && let Some(regex) = self.regex()
            && let Some(text) = charset.decode_without_bom_handling_and_without_replacement(body)
            && charset.encode(&text).0 == body.as_ref()
        {
            let replaced = regex.replace_all(&text, replacement);
            return (replaced != text).then(|| charset.encode(&replaced).0.into_owned().into());
        }
        let regex = self
            .bytes_regex
            .get_or_init(|| regex::bytes::Regex::new(&self.pattern).ok().map(Arc::new))
            .as_deref()?;
        let replaced = regex.replace_all(body, replacement.as_bytes());
        (replaced != body.as_ref()).then(|| Bytes::from(replaced.into_owned()))
    }

    pub fn regex(&self) -> Option<&Regex> {
        self.regex
            .get_or_init(|| Regex::new(&self.pattern).ok().map(Arc::new))
            .as_deref()
    }
}

/// The charset of a text, unless it is UTF-8 like patterns and replacements.
fn legacy_charset(headers: &HeaderMap) -> Option<&'static Encoding> {
    let content_type = header_value(headers, "content-type")?;
    let mut parameters = content_type
        .split(';')
        .filter_map(|part| part.split_once('='));
    let (_, label) = parameters.find(|(name, _)| name.trim().eq_ignore_ascii_case("charset"))?;
    let charset = Encoding::for_label(label.trim().trim_matches('"').as_bytes())?;
    // Text in UTF-16 cannot be encoded again, and is rare.
    (charset != UTF_8 && charset.output_encoding() == charset).then_some(charset)
}

impl Clone for CompiledPattern {
    fn clone(&self) -> Self {
        Self::new(self.pattern.clone())
    }
}

impl PartialEq for CompiledPattern {
    fn eq(&self, other: &Self) -> bool {
        self.pattern == other.pattern
    }
}

impl Serialize for CompiledPattern {
    fn serialize<S: serde::Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        self.pattern.serialize(s)
    }
}

impl<'de> Deserialize<'de> for CompiledPattern {
    fn deserialize<D: serde::Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        Ok(Self::new(String::deserialize(d)?))
    }
}

impl From<String> for CompiledPattern {
    fn from(s: String) -> Self {
        Self::new(s)
    }
}

impl From<&str> for CompiledPattern {
    fn from(s: &str) -> Self {
        Self::new(s)
    }
}

// ── Data model ────────────────────────────────────────────────────────────────

/// Which side of the exchange a rule applies to.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "lowercase")]
pub enum AppliesTo {
    /// Modify the outgoing request before forwarding.
    Request,
    /// Modify the incoming response before returning to the client.
    Response,
    /// Apply to both the request and the response.
    #[default]
    Both,
}

/// A single transformation to apply when a rule matches.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum RewriteAction {
    // ── Header mutations (request + response) ─────────────────────────────
    /// Set (overwrite) a header to a fixed value. Creates it if absent.
    SetHeader { name: String, value: String },
    /// Append a value to an existing header (CSV). Creates it if absent.
    AppendHeader { name: String, value: String },
    /// Remove a header entirely. No-op if absent.
    RemoveHeader { name: String },

    // ── Query-param mutations (request only) ──────────────────────────────
    /// Add or overwrite a query parameter.
    SetQueryParam { name: String, value: String },
    /// Remove a query parameter by name.
    RemoveQueryParam { name: String },

    // ── URL-part rewrites (request only) ─────────────────────────────────
    /// Replace the request's `Host` header value and internal host field.
    SetHost { value: String },
    /// Regex find-and-replace on the request path (not including query string).
    SetPath {
        pattern: CompiledPattern,
        replacement: String,
    },

    // ── Response status (response only) ──────────────────────────────────
    /// Override the HTTP response status code.
    SetStatus { code: u16 },

    // ── Body mutations (request + response) ──────────────────────────────
    /// Regex find-and-replace on the body text. Silently skips binary bodies.
    ReplaceBody {
        pattern: CompiledPattern,
        replacement: String,
    },

    // ── Short-circuit responses (request only) ────────────────────────────
    /// Return a redirect response immediately, bypassing the upstream.
    Redirect { status: u16, location: String },
    /// Return an error response immediately, bypassing the upstream.
    Block { status: u16 },
}

/// A named, ordered rule: when `location` matches and `applies_to` is
/// satisfied, every action in `actions` is applied in order.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RewriteRuleSet {
    #[serde(default)]
    pub id: String,
    pub name: String,
    #[serde(default = "default_true")]
    pub enabled: bool,
    #[serde(default)]
    pub location: Location,
    #[serde(default)]
    pub applies_to: AppliesTo,
    #[serde(default)]
    pub actions: Vec<RewriteAction>,
}

fn default_true() -> bool {
    true
}

impl RewriteRuleSet {
    pub fn new_id() -> String {
        Uuid::new_v4().to_string()
    }
}

/// Shared handle to the live rule list — cloned into every handler that needs it.
pub type SharedRuleSets = Arc<RwLock<Vec<RewriteRuleSet>>>;

// ── Middleware ────────────────────────────────────────────────────────────────

impl RewriteRuleSet {
    fn changes_body(&self) -> bool {
        self.actions
            .iter()
            .any(|action| matches!(action, RewriteAction::ReplaceBody { .. }))
    }
}

pub struct UnifiedRewriteMiddleware {
    pub rules: SharedRuleSets,
}

impl UnifiedRewriteMiddleware {
    pub fn new(rules: Vec<RewriteRuleSet>) -> Self {
        Self {
            rules: Arc::new(RwLock::new(rules)),
        }
    }
}

#[async_trait]
impl Middleware for UnifiedRewriteMiddleware {
    fn name(&self) -> &str {
        "UnifiedRewriteMiddleware"
    }

    fn body_hint(&self, head: &RequestContext) -> BodyHint {
        // They are being edited right now, so assume that one applies.
        let Ok(rules) = self.rules.try_read() else {
            return BodyHint::FullBody;
        };
        let enabled = rules.iter().filter(|rule| rule.enabled);
        hint_for_rules(
            head,
            enabled.map(|rule| {
                let changes_request = rule.applies_to != AppliesTo::Response;
                (&rule.location, changes_request && rule.changes_body())
            }),
        )
    }

    fn preview(&self, head: &mut RequestContext) {
        if let Ok(rules) = self.rules.try_read() {
            apply_to_request(&rules, head);
        }
    }

    async fn wants_response_body(&self, head: &ResponseContext) -> bool {
        let target = MatchTarget::from_response(head);
        self.rules.read().await.iter().any(|rule| {
            rule.enabled
                && rule.applies_to != AppliesTo::Request
                && rule.changes_body()
                && rule.location.matches(&target)
        })
    }

    async fn on_request(&self, ctx: &mut RequestContext) -> MiddlewareAction {
        apply_to_request(&self.rules.read().await, ctx)
    }

    async fn on_response(&self, ctx: &mut ResponseContext) -> MiddlewareAction {
        let rules = self.rules.read().await;
        let target = MatchTarget::from_response(ctx);
        for rule in rules.iter().filter(|r| r.enabled) {
            if !matches!(rule.applies_to, AppliesTo::Request) && rule.location.matches(&target) {
                ctx.push_flow(RequestFlowEvent::RuleMatched {
                    rule_kind: FlowRuleKind::Rewrite,
                    rule_id: rule.id.clone(),
                    rule_name: rule.name.clone(),
                });
                apply_response_actions(rule, ctx);
            }
        }
        MiddlewareAction::Continue
    }
}

// ── Request action application ────────────────────────────────────────────────

fn apply_to_request(rules: &[RewriteRuleSet], ctx: &mut RequestContext) -> MiddlewareAction {
    let target = MatchTarget::from_request(ctx);
    for rule in rules.iter().filter(|r| r.enabled) {
        if !matches!(rule.applies_to, AppliesTo::Response) && rule.location.matches(&target) {
            ctx.push_flow(RequestFlowEvent::RuleMatched {
                rule_kind: FlowRuleKind::Rewrite,
                rule_id: rule.id.clone(),
                rule_name: rule.name.clone(),
            });
            if let Some(action) = apply_request_actions(rule, ctx) {
                return action;
            }
        }
    }
    MiddlewareAction::Continue
}

/// Apply all actions in a rule to the request context.
/// Returns `Some(StopAndReturn)` if a short-circuit action fires; otherwise `None`.
fn apply_request_actions(
    rule: &RewriteRuleSet,
    ctx: &mut RequestContext,
) -> Option<MiddlewareAction> {
    let mut summaries = Vec::new();
    for action in &rule.actions {
        match action {
            RewriteAction::SetHeader { name, value } => {
                set_header(&mut ctx.headers, name, value.clone());
                ctx.rewritten = true;
                summaries.push(format!("request header '{name}' set"));
            }
            RewriteAction::AppendHeader { name, value } => {
                append_header(&mut ctx.headers, name, value);
                ctx.rewritten = true;
                summaries.push(format!("request header '{name}' appended"));
            }
            RewriteAction::RemoveHeader { name } => {
                remove_header(&mut ctx.headers, name);
                ctx.rewritten = true;
                summaries.push(format!("request header '{name}' removed"));
            }
            RewriteAction::SetQueryParam { name, value } => {
                ctx.uri = set_query_param(&ctx.uri, name, value);
                ctx.rewritten = true;
                summaries.push(format!("query parameter '{name}' set"));
            }
            RewriteAction::RemoveQueryParam { name } => {
                ctx.uri = remove_query_param(&ctx.uri, name);
                ctx.rewritten = true;
                summaries.push(format!("query parameter '{name}' removed"));
            }
            RewriteAction::SetHost { value } => {
                ctx.set_host(value);
                ctx.rewritten = true;
                summaries.push("host changed".to_string());
            }
            RewriteAction::SetPath {
                pattern,
                replacement,
            } => {
                if let Some(re) = pattern.regex() {
                    let (origin, target) = split_origin(&ctx.uri);
                    let query = target.find('?').map_or("", |start| &target[start..]);
                    let path = re.replace_all(path_of(&ctx.uri), replacement.as_str());
                    ctx.uri = format!("{origin}{path}{query}");
                    ctx.rewritten = true;
                    summaries.push("path changed".to_string());
                }
            }
            RewriteAction::ReplaceBody {
                pattern,
                replacement,
            } => {
                if ctx.shows_body()
                    && let Some(new_body) =
                        pattern.replace_in_body(&ctx.body, &ctx.headers, replacement)
                {
                    ctx.body = new_body;
                    remove_header(&mut ctx.headers, "content-length");
                    ctx.rewritten = true;
                    summaries.push("request body changed".to_string());
                }
            }
            RewriteAction::Redirect { status, location } => {
                let mut headers = crate::middleware::HeaderMap::new();
                headers.insert("Location".to_string(), location.clone());
                ctx.mock_response = Some(InterceptedResponse {
                    status: *status,
                    headers,
                    body: Bytes::new(),
                    tags: vec!["rewrite".to_string()],
                    ..Default::default()
                });
                ctx.push_flow(RequestFlowEvent::ShortCircuited {
                    reason: FlowShortCircuitReason::RewriteRedirect,
                    status: *status,
                    rule_id: Some(rule.id.clone()),
                    rule_name: Some(rule.name.clone()),
                });
                return Some(MiddlewareAction::StopAndReturn);
            }
            RewriteAction::Block { status } => {
                ctx.mock_response = Some(InterceptedResponse {
                    status: *status,
                    headers: crate::middleware::HeaderMap::new(),
                    body: Bytes::new(),
                    tags: vec!["rewrite".to_string()],
                    ..Default::default()
                });
                ctx.push_flow(RequestFlowEvent::ShortCircuited {
                    reason: FlowShortCircuitReason::RewriteBlock,
                    status: *status,
                    rule_id: Some(rule.id.clone()),
                    rule_name: Some(rule.name.clone()),
                });
                return Some(MiddlewareAction::StopAndReturn);
            }
            // Response-only actions are silently skipped on request.
            RewriteAction::SetStatus { .. } => {}
        }
    }
    if !summaries.is_empty() {
        ctx.push_flow(RequestFlowEvent::RuleApplied {
            rule_kind: FlowRuleKind::Rewrite,
            rule_id: rule.id.clone(),
            rule_name: rule.name.clone(),
            summary: summaries.join(", "),
        });
    }
    None
}

// ── Response action application ───────────────────────────────────────────────

/// Add `tag` to `tags` unless it's already present (response tags are read
/// once by `InspectionMiddleware::on_response`, so avoid piling up duplicate
/// "rewrite" entries when several rules or actions touch the same response).
fn push_tag_once(tags: &mut Vec<String>, tag: &str) {
    if !tags.iter().any(|existing| existing == tag) {
        tags.push(tag.to_string());
    }
}

fn apply_response_actions(rule: &RewriteRuleSet, ctx: &mut ResponseContext) {
    let mut summaries = Vec::new();
    for action in &rule.actions {
        match action {
            RewriteAction::SetHeader { name, value } => {
                set_header(&mut ctx.headers, name, value.clone());
                push_tag_once(&mut ctx.tags, "rewrite");
                summaries.push(format!("response header '{name}' set"));
            }
            RewriteAction::AppendHeader { name, value } => {
                append_header(&mut ctx.headers, name, value);
                push_tag_once(&mut ctx.tags, "rewrite");
                summaries.push(format!("response header '{name}' appended"));
            }
            RewriteAction::RemoveHeader { name } => {
                remove_header(&mut ctx.headers, name);
                push_tag_once(&mut ctx.tags, "rewrite");
                summaries.push(format!("response header '{name}' removed"));
            }
            RewriteAction::SetStatus { code } => {
                ctx.status = *code;
                push_tag_once(&mut ctx.tags, "rewrite");
                summaries.push(format!("status changed to {code}"));
            }
            RewriteAction::ReplaceBody {
                pattern,
                replacement,
            } => {
                if ctx.shows_body()
                    && let Some(new_body) =
                        pattern.replace_in_body(&ctx.body, &ctx.headers, replacement)
                {
                    ctx.body = new_body;
                    remove_header(&mut ctx.headers, "content-length");
                    push_tag_once(&mut ctx.tags, "rewrite");
                    summaries.push("response body changed".to_string());
                }
            }
            // Request-only actions are silently skipped on response.
            RewriteAction::SetQueryParam { .. }
            | RewriteAction::RemoveQueryParam { .. }
            | RewriteAction::SetHost { .. }
            | RewriteAction::SetPath { .. }
            | RewriteAction::Redirect { .. }
            | RewriteAction::Block { .. } => {}
        }
    }
    if !summaries.is_empty() {
        ctx.push_flow(RequestFlowEvent::ResponseModified {
            rule_kind: FlowRuleKind::Rewrite,
            rule_id: rule.id.clone(),
            rule_name: rule.name.clone(),
            summary: summaries.join(", "),
        });
    }
}

// ── Tests ─────────────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;
    use crate::middleware::matcher::MatchMode;
    use crate::middleware::{
        HeaderMap, Middleware, MiddlewareAction, RequestContext, ResponseContext,
    };
    use bytes::Bytes;

    fn req(method: &str, host: &str, uri: &str, body: &str) -> RequestContext {
        RequestContext {
            method: method.into(),
            host: host.into(),
            uri: uri.into(),
            body: Bytes::from(body.to_string()),
            headers: HeaderMap::new(),
            ..Default::default()
        }
    }

    fn res(host: &str, method: &str, uri: &str, status: u16) -> ResponseContext {
        ResponseContext {
            status,
            request_uri: uri.into(),
            request_host: host.into(),
            request_method: method.into(),
            headers: HeaderMap::new(),
            body: Bytes::from("hello world"),
            ..Default::default()
        }
    }

    fn rule_set(
        location: Location,
        applies_to: AppliesTo,
        actions: Vec<RewriteAction>,
    ) -> RewriteRuleSet {
        RewriteRuleSet {
            id: "test".into(),
            name: "test rule".into(),
            enabled: true,
            location,
            applies_to,
            actions,
        }
    }

    fn host_loc(host: &str) -> Location {
        Location {
            host: Some(host.into()),
            ..Default::default()
        }
    }

    fn path_loc(path: &str) -> Location {
        Location {
            path: Some(path.into()),
            ..Default::default()
        }
    }

    fn path_regex_loc(path: &str) -> Location {
        Location {
            path: Some(path.into()),
            mode: MatchMode::Regex,
            ..Default::default()
        }
    }

    // ── disabled rule ──────────────────────────────────────────────────────

    #[tokio::test]
    async fn disabled_rule_is_skipped() {
        let mut rs = rule_set(
            host_loc("example.com"),
            AppliesTo::Request,
            vec![RewriteAction::SetHeader {
                name: "x-test".into(),
                value: "1".into(),
            }],
        );
        rs.enabled = false;
        let mw = UnifiedRewriteMiddleware::new(vec![rs]);
        let mut ctx = req("GET", "example.com", "/", "");
        mw.on_request(&mut ctx).await;
        assert!(!ctx.headers.contains_key("x-test"));
    }

    // ── SetHeader / AppendHeader / RemoveHeader ────────────────────────────

    #[tokio::test]
    async fn set_header_creates_and_overwrites() {
        let mw = UnifiedRewriteMiddleware::new(vec![rule_set(
            Location::default(),
            AppliesTo::Request,
            vec![RewriteAction::SetHeader {
                name: "X-Foo".into(),
                value: "bar".into(),
            }],
        )]);
        let mut ctx = req("GET", "h", "/", "");
        ctx.headers.insert("x-foo", "old");
        mw.on_request(&mut ctx).await;
        assert_eq!(ctx.headers.get("x-foo").map(String::as_str), Some("bar"));
    }

    #[tokio::test]
    async fn append_header_joins_with_comma() {
        let mw = UnifiedRewriteMiddleware::new(vec![rule_set(
            Location::default(),
            AppliesTo::Request,
            vec![RewriteAction::AppendHeader {
                name: "Accept".into(),
                value: "text/html".into(),
            }],
        )]);
        let mut ctx = req("GET", "h", "/", "");
        ctx.headers.insert("accept", "application/json");
        mw.on_request(&mut ctx).await;
        assert_eq!(
            ctx.headers.get("accept").map(String::as_str),
            Some("application/json, text/html")
        );
    }

    #[tokio::test]
    async fn remove_header_case_insensitive() {
        let mw = UnifiedRewriteMiddleware::new(vec![rule_set(
            Location::default(),
            AppliesTo::Request,
            vec![RewriteAction::RemoveHeader {
                name: "Authorization".into(),
            }],
        )]);
        let mut ctx = req("GET", "h", "/", "");
        ctx.headers.insert("authorization", "Bearer s");
        mw.on_request(&mut ctx).await;
        assert!(!ctx.headers.contains_key("authorization"));
    }

    // ── Query param mutations ──────────────────────────────────────────────

    #[tokio::test]
    async fn set_query_param_adds_new() {
        let mw = UnifiedRewriteMiddleware::new(vec![rule_set(
            Location::default(),
            AppliesTo::Request,
            vec![RewriteAction::SetQueryParam {
                name: "debug".into(),
                value: "true".into(),
            }],
        )]);
        let mut ctx = req("GET", "h", "/api/users?x=1", "");
        mw.on_request(&mut ctx).await;
        assert!(ctx.uri.contains("debug=true"), "uri={}", ctx.uri);
        assert!(ctx.uri.contains("x=1"), "original param preserved");
    }

    #[tokio::test]
    async fn set_query_param_overwrites_existing() {
        let mw = UnifiedRewriteMiddleware::new(vec![rule_set(
            Location::default(),
            AppliesTo::Request,
            vec![RewriteAction::SetQueryParam {
                name: "page".into(),
                value: "2".into(),
            }],
        )]);
        let mut ctx = req("GET", "h", "/x?page=1", "");
        mw.on_request(&mut ctx).await;
        assert_eq!(ctx.uri, "/x?page=2");
    }

    #[tokio::test]
    async fn remove_query_param_drops_it() {
        let mw = UnifiedRewriteMiddleware::new(vec![rule_set(
            Location::default(),
            AppliesTo::Request,
            vec![RewriteAction::RemoveQueryParam {
                name: "debug".into(),
            }],
        )]);
        let mut ctx = req("GET", "h", "/x?x=1&debug=true&y=2", "");
        mw.on_request(&mut ctx).await;
        assert!(!ctx.uri.contains("debug"), "uri={}", ctx.uri);
        assert!(ctx.uri.contains("x=1") && ctx.uri.contains("y=2"));
    }

    // ── SetHost / SetPath ──────────────────────────────────────────────────

    #[tokio::test]
    async fn set_host_updates_host_and_header() {
        let mw = UnifiedRewriteMiddleware::new(vec![rule_set(
            host_loc("old.host"),
            AppliesTo::Request,
            vec![RewriteAction::SetHost {
                value: "new.host".into(),
            }],
        )]);
        let mut ctx = req("GET", "old.host", "/", "");
        mw.on_request(&mut ctx).await;
        assert_eq!(ctx.host, "new.host");
        assert_eq!(
            ctx.headers.get("host").map(String::as_str),
            Some("new.host")
        );
        assert!(
            ctx.destination.is_none(),
            "destination cleared for re-resolve"
        );
    }

    #[tokio::test]
    async fn set_path_regex_replace() {
        let mw = UnifiedRewriteMiddleware::new(vec![rule_set(
            Location::default(),
            AppliesTo::Request,
            vec![RewriteAction::SetPath {
                pattern: r"^/v1/(.+)".into(),
                replacement: "/v2/$1".into(),
            }],
        )]);
        let mut ctx = req("GET", "h", "/v1/users?page=1", "");
        mw.on_request(&mut ctx).await;
        assert!(ctx.uri.starts_with("/v2/users"), "uri={}", ctx.uri);
        assert!(ctx.uri.contains("page=1"), "query preserved");
        assert!(ctx.flow.iter().any(|event| matches!(
            event,
            crate::session::RequestFlowEvent::RuleApplied {
                rule_kind: crate::session::FlowRuleKind::Rewrite,
                rule_id,
                rule_name,
                summary,
            } if rule_id == "test" && rule_name == "test rule" && summary == "path changed"
        )));
    }

    #[test]
    fn query_edits_leave_other_parameters_as_written() {
        let uri = "http://h/x?empty=&flag&u=http://a/b&page=1";
        assert_eq!(
            set_query_param(uri, "page", "2"),
            "http://h/x?empty=&flag&u=http://a/b&page=2"
        );
        assert_eq!(
            remove_query_param(uri, "page"),
            "http://h/x?empty=&flag&u=http://a/b"
        );
        assert_eq!(set_query_param("http://h", "a", "1"), "http://h?a=1");
        assert_eq!(remove_query_param("/x?a=1", "a"), "/x");
        assert_eq!(set_query_param("/x", "q", "a&b=c d"), "/x?q=a%26b%3Dc%20d");
        assert_eq!(set_query_param("/x", "q", "a%26b"), "/x?q=a%26b");
        assert_eq!(set_query_param("/x?a%5B%5D=1", "a[]", "2"), "/x?a[]=2");
    }

    #[test]
    fn replacements_use_the_charset_of_the_text() {
        let pattern = CompiledPattern::new("ü");
        let replace = |mime: &str, body: &'static [u8]| {
            let headers = [("content-type".to_string(), mime.to_string())];
            pattern.replace_in_body(&body.into(), &headers.into_iter().collect(), "é")
        };
        let latin1 = replace("text/html; charset=ISO-8859-1", b"gr\xfcn").unwrap();
        assert_eq!(latin1.as_ref(), b"gr\xe9n");
        let utf8 = replace("text/html", "grün".as_bytes()).unwrap();
        assert_eq!(utf8, "grén");
        assert_eq!(replace("text/html; charset=latin1", b"green"), None);

        // These bytes have no text that leads back to them, so they stay.
        let shift_jis = [(
            "content-type".to_string(),
            "text/html; charset=shift_jis".to_string(),
        )];
        let body = Bytes::from_static(b"\xf0\x40 \x87\x90 cat");
        let replaced = CompiledPattern::new("cat").replace_in_body(
            &body,
            &shift_jis.clone().into_iter().collect(),
            "dog",
        );
        assert_eq!(replaced.unwrap().as_ref(), b"\xf0\x40 \x87\x90 dog");
        let byte = CompiledPattern::new(r"(?-u:\x82)");
        let body = Bytes::from_static(b"\x82\xa0");
        let replaced = byte.replace_in_body(&body, &shift_jis.into_iter().collect(), "!");
        assert_eq!(replaced.unwrap().as_ref(), b"!\xa0");
        assert_eq!(replace("image/png", b"gr\xfcn"), None);
    }

    // ── ReplaceBody ────────────────────────────────────────────────────────

    #[tokio::test]
    async fn replace_body_regex_and_clears_content_length() {
        let mw = UnifiedRewriteMiddleware::new(vec![rule_set(
            Location::default(),
            AppliesTo::Request,
            vec![RewriteAction::ReplaceBody {
                pattern: "secret".into(),
                replacement: "REDACTED".into(),
            }],
        )]);
        let mut ctx = req("POST", "h", "/", "my secret data");
        ctx.headers.insert("content-length", "14");
        mw.on_request(&mut ctx).await;
        assert_eq!(ctx.body_text(), "my REDACTED data");
        assert!(!ctx.headers.contains_key("content-length"));
    }

    #[tokio::test]
    async fn replace_body_leaves_the_other_bytes_alone() {
        let mw = UnifiedRewriteMiddleware::new(vec![rule_set(
            Location::default(),
            AppliesTo::Request,
            vec![RewriteAction::ReplaceBody {
                pattern: "old".into(),
                replacement: "new".into(),
            }],
        )]);
        let mut ctx = req("POST", "h", "/", "");
        ctx.body = Bytes::from_static(b"\x00\xff\xfeold\x80\r\n\x00");
        mw.on_request(&mut ctx).await;
        assert_eq!(&ctx.body[..], b"\x00\xff\xfenew\x80\r\n\x00");
    }

    // ── Request rewrite tagging ───────────────────────────────────────────

    #[tokio::test]
    async fn request_mutation_sets_rewritten_flag() {
        let mw = UnifiedRewriteMiddleware::new(vec![rule_set(
            Location::default(),
            AppliesTo::Request,
            vec![RewriteAction::SetHeader {
                name: "x-test".into(),
                value: "1".into(),
            }],
        )]);
        let mut ctx = req("GET", "h", "/", "");
        assert!(!ctx.rewritten, "must start false");
        mw.on_request(&mut ctx).await;
        assert!(
            ctx.rewritten,
            "a request header mutation must set the rewritten flag so the \
             engine can tag the recorded exchange"
        );
    }

    #[tokio::test]
    async fn request_replace_body_no_match_does_not_set_rewritten_flag() {
        let mw = UnifiedRewriteMiddleware::new(vec![rule_set(
            Location::default(),
            AppliesTo::Request,
            vec![RewriteAction::ReplaceBody {
                pattern: "nomatch".into(),
                replacement: "x".into(),
            }],
        )]);
        let mut ctx = req("POST", "h", "/", "unrelated body");
        mw.on_request(&mut ctx).await;
        assert!(
            !ctx.rewritten,
            "a no-op ReplaceBody (pattern never matched) must not falsely \
             claim the request was rewritten"
        );
    }

    // ── Redirect / Block ───────────────────────────────────────────────────

    #[tokio::test]
    async fn redirect_action_returns_stop_and_return() {
        let mw = UnifiedRewriteMiddleware::new(vec![rule_set(
            Location::default(),
            AppliesTo::Request,
            vec![RewriteAction::Redirect {
                status: 302,
                location: "https://new.example.com".into(),
            }],
        )]);
        let mut ctx = req("GET", "h", "/", "");
        let action = mw.on_request(&mut ctx).await;
        assert_eq!(action, MiddlewareAction::StopAndReturn);
        let mock = ctx.mock_response.unwrap();
        assert_eq!(mock.status, 302);
        assert_eq!(
            mock.headers.get("Location").map(String::as_str),
            Some("https://new.example.com")
        );
        assert_eq!(
            mock.tags,
            vec!["rewrite".to_string()],
            "a rule-triggered redirect is itself a rewrite and should be tagged"
        );
    }

    #[tokio::test]
    async fn block_action_returns_stop_and_return() {
        let mw = UnifiedRewriteMiddleware::new(vec![rule_set(
            path_loc("/admin/*"),
            AppliesTo::Request,
            vec![RewriteAction::Block { status: 403 }],
        )]);
        let mut ctx = req("GET", "h", "/admin/secret", "");
        let action = mw.on_request(&mut ctx).await;
        assert_eq!(action, MiddlewareAction::StopAndReturn);
        let mock = ctx.mock_response.unwrap();
        assert_eq!(mock.status, 403);
        assert_eq!(mock.tags, vec!["rewrite".to_string()]);
    }

    // ── multi-criteria Location ────────────────────────────────────────────

    #[tokio::test]
    async fn host_and_path_both_required() {
        let loc = Location {
            host: Some("api.example.com".into()),
            path: Some("/v2/*".into()),
            ..Default::default()
        };
        let mw = UnifiedRewriteMiddleware::new(vec![rule_set(
            loc,
            AppliesTo::Request,
            vec![RewriteAction::SetHeader {
                name: "x-hit".into(),
                value: "1".into(),
            }],
        )]);
        // host matches, path doesn't
        let mut ctx = req("GET", "api.example.com", "/v1/users", "");
        mw.on_request(&mut ctx).await;
        assert!(!ctx.headers.contains_key("x-hit"));
        // both match
        let mut ctx2 = req("GET", "api.example.com", "/v2/users", "");
        mw.on_request(&mut ctx2).await;
        assert!(ctx2.headers.contains_key("x-hit"));
    }

    // ── AppliesTo ──────────────────────────────────────────────────────────

    #[tokio::test]
    async fn request_only_rule_does_not_run_on_response() {
        let mw = UnifiedRewriteMiddleware::new(vec![rule_set(
            Location::default(),
            AppliesTo::Request,
            vec![RewriteAction::SetHeader {
                name: "x-req".into(),
                value: "1".into(),
            }],
        )]);
        let mut ctx = res("h", "GET", "/", 200);
        mw.on_response(&mut ctx).await;
        assert!(!ctx.headers.contains_key("x-req"));
    }

    #[tokio::test]
    async fn response_only_rule_does_not_run_on_request() {
        let mw = UnifiedRewriteMiddleware::new(vec![rule_set(
            Location::default(),
            AppliesTo::Response,
            vec![RewriteAction::SetHeader {
                name: "x-res".into(),
                value: "1".into(),
            }],
        )]);
        let mut ctx = req("GET", "h", "/", "");
        mw.on_request(&mut ctx).await;
        assert!(!ctx.headers.contains_key("x-res"));
    }

    #[tokio::test]
    async fn both_rule_runs_on_request_and_response() {
        let mw = UnifiedRewriteMiddleware::new(vec![rule_set(
            Location::default(),
            AppliesTo::Both,
            vec![RewriteAction::SetHeader {
                name: "x-both".into(),
                value: "1".into(),
            }],
        )]);
        let mut req_ctx = req("GET", "h", "/", "");
        mw.on_request(&mut req_ctx).await;
        assert!(req_ctx.headers.contains_key("x-both"));

        let mut res_ctx = res("h", "GET", "/", 200);
        mw.on_response(&mut res_ctx).await;
        assert!(res_ctx.headers.contains_key("x-both"));
    }

    // ── Response-side actions ──────────────────────────────────────────────

    #[tokio::test]
    async fn set_status_on_response() {
        let mw = UnifiedRewriteMiddleware::new(vec![rule_set(
            Location::default(),
            AppliesTo::Response,
            vec![RewriteAction::SetStatus { code: 201 }],
        )]);
        let mut ctx = res("h", "GET", "/", 200);
        mw.on_response(&mut ctx).await;
        assert_eq!(ctx.status, 201);
        assert!(ctx.flow.iter().any(|event| matches!(
            event,
            crate::session::RequestFlowEvent::ResponseModified {
                rule_kind: crate::session::FlowRuleKind::Rewrite,
                rule_id,
                rule_name,
                summary,
            } if rule_id == "test" && rule_name == "test rule" && summary == "status changed to 201"
        )));
    }

    #[tokio::test]
    async fn replace_body_on_response() {
        let mw = UnifiedRewriteMiddleware::new(vec![rule_set(
            Location::default(),
            AppliesTo::Response,
            vec![RewriteAction::ReplaceBody {
                pattern: "hello".into(),
                replacement: "goodbye".into(),
            }],
        )]);
        let mut ctx = res("h", "GET", "/", 200);
        ctx.headers.insert("content-length", "11");
        mw.on_response(&mut ctx).await;
        assert_eq!(ctx.body_text(), "goodbye world");
        assert!(!ctx.headers.contains_key("content-length"));
    }

    #[tokio::test]
    async fn response_mutation_tags_exchange_rewritten_once() {
        let mw = UnifiedRewriteMiddleware::new(vec![rule_set(
            Location::default(),
            AppliesTo::Response,
            vec![
                RewriteAction::SetHeader {
                    name: "x-a".into(),
                    value: "1".into(),
                },
                RewriteAction::SetHeader {
                    name: "x-b".into(),
                    value: "2".into(),
                },
            ],
        )]);
        let mut ctx = res("h", "GET", "/", 200);
        mw.on_response(&mut ctx).await;
        assert_eq!(
            ctx.tags,
            vec!["rewrite".to_string()],
            "two mutating actions in the same response must not produce \
             duplicate \"rewritten\" tags"
        );
    }

    #[tokio::test]
    async fn response_replace_body_no_match_does_not_tag_rewritten() {
        let mw = UnifiedRewriteMiddleware::new(vec![rule_set(
            Location::default(),
            AppliesTo::Response,
            vec![RewriteAction::ReplaceBody {
                pattern: "nomatch".into(),
                replacement: "x".into(),
            }],
        )]);
        let mut ctx = res("h", "GET", "/", 200);
        mw.on_response(&mut ctx).await;
        assert!(
            ctx.tags.is_empty(),
            "a no-op ReplaceBody must not falsely tag the response as rewritten"
        );
    }

    // ── Response host/method matching ─────────────────────────────────────

    #[tokio::test]
    async fn response_matches_by_request_host() {
        let mw = UnifiedRewriteMiddleware::new(vec![rule_set(
            host_loc("api.example.com"),
            AppliesTo::Response,
            vec![RewriteAction::SetHeader {
                name: "x-host-hit".into(),
                value: "1".into(),
            }],
        )]);
        let mut ctx = res("api.example.com", "GET", "/", 200);
        mw.on_response(&mut ctx).await;
        assert!(ctx.headers.contains_key("x-host-hit"));

        let mut ctx2 = res("other.com", "GET", "/", 200);
        mw.on_response(&mut ctx2).await;
        assert!(!ctx2.headers.contains_key("x-host-hit"));
    }

    #[tokio::test]
    async fn response_matches_by_request_path() {
        let mw = UnifiedRewriteMiddleware::new(vec![rule_set(
            path_regex_loc(r"^/api/"),
            AppliesTo::Response,
            vec![RewriteAction::SetHeader {
                name: "x-api".into(),
                value: "1".into(),
            }],
        )]);
        let mut hit = res("h", "GET", "/api/users", 200);
        mw.on_response(&mut hit).await;
        assert!(hit.headers.contains_key("x-api"));

        let mut miss = res("h", "GET", "/static/img.png", 200);
        mw.on_response(&mut miss).await;
        assert!(!miss.headers.contains_key("x-api"));
    }

    // ── Multiple rules all applied ─────────────────────────────────────────

    #[tokio::test]
    async fn multiple_matching_rules_all_applied() {
        let mw = UnifiedRewriteMiddleware::new(vec![
            rule_set(
                Location::default(),
                AppliesTo::Request,
                vec![RewriteAction::SetHeader {
                    name: "x-first".into(),
                    value: "1".into(),
                }],
            ),
            rule_set(
                Location::default(),
                AppliesTo::Request,
                vec![RewriteAction::SetHeader {
                    name: "x-second".into(),
                    value: "2".into(),
                }],
            ),
        ]);
        let mut ctx = req("GET", "h", "/", "");
        mw.on_request(&mut ctx).await;
        assert!(ctx.headers.contains_key("x-first"));
        assert!(ctx.headers.contains_key("x-second"));
    }

    #[test]
    fn query_helpers() {
        assert_eq!(set_query_param("/p?a=1&b=2", "b", "99"), "/p?a=1&b=99");
        assert_eq!(set_query_param("/p", "x", "1"), "/p?x=1");
        assert_eq!(remove_query_param("/p?a=1&b=2&c=3", "b"), "/p?a=1&c=3");
        assert_eq!(remove_query_param("/p?only=1", "only"), "/p");
        assert_eq!(remove_query_param("/p", "x"), "/p");
    }

    #[test]
    fn replacing_in_a_binary_body_changes_only_the_match() {
        let body = Bytes::from_static(&[0x89, b'P', b'N', b'G', 0xff]);
        let pattern = CompiledPattern::new("PNG");
        let replaced = pattern
            .replace_in_body(&body, &HeaderMap::new(), "GIF")
            .unwrap();
        assert_eq!(&replaced[..], &[0x89, b'G', b'I', b'F', 0xff]);
        assert!(
            pattern
                .replace_in_body(&replaced, &HeaderMap::new(), "GIF")
                .is_none()
        );
    }

    #[test]
    fn grpc_calls_wait_for_their_body_only_if_a_rule_changes_it() {
        use crate::core::forward::BodyHint;
        let mut call = RequestContext {
            uri: "/echo.Echo/Chat".into(),
            ..Default::default()
        };
        call.headers.insert("content-type", "application/grpc");
        let hint = |action, path: &str, enabled| {
            let rule = RewriteRuleSet {
                id: "r".into(),
                name: "r".into(),
                enabled,
                location: Location {
                    path: Some(path.into()),
                    ..Default::default()
                },
                applies_to: AppliesTo::Both,
                actions: vec![action],
            };
            UnifiedRewriteMiddleware::new(vec![rule]).body_hint(&call)
        };
        let replace = || RewriteAction::ReplaceBody {
            pattern: CompiledPattern::new("a"),
            replacement: "b".into(),
        };
        let header = RewriteAction::RemoveHeader { name: "x".into() };

        assert_eq!(hint(replace(), "/echo*", true), BodyHint::FullBody);
        for streamed in [
            hint(replace(), "/echo*", false),
            hint(replace(), "/other", true),
            hint(header, "/echo*", true),
        ] {
            assert!(matches!(streamed, BodyHint::StreamingInspect { .. }));
        }
    }
}
