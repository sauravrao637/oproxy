use crate::core::forward::{BodyHint, BodyMode};
use crate::middleware::matcher::{Location, MatchTarget};
use crate::middleware::{
    Middleware, MiddlewareAction, RequestContext, ResponseContext, hint_for_rules,
};
use crate::session::{
    EDITED, FlowRuleKind, FlowShortCircuitReason, RequestFlowEvent, SessionEvent,
    SharedSessionManager,
};
use async_trait::async_trait;
use bytes::Bytes;
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;
use tokio::sync::{RwLock, oneshot};
use uuid::Uuid;

// Breakpoints auto-drop after this long so no request handler leaks if the UI is closed.
const BREAKPOINT_TIMEOUT: Duration = Duration::from_secs(300);

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum BreakpointType {
    Request,
    Response,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum BreakpointTier {
    /// Headers and metadata only. Safe for streams and tunnels.
    Head,
    /// Full request/response body editing. Compatible with buffered bodies only.
    #[default]
    Body,
    /// Frame/message-level pause for WebSocket frames or gRPC messages.
    Frame,
    /// SOCKS5/raw tunnel metadata pause only.
    Tunnel,
}

impl BreakpointTier {
    pub(crate) fn is_compatible_with_target(self, target: &MatchTarget) -> bool {
        use BodyMode::{Frames, StreamBytes, StreamMessages, Tunnel};
        let mode = target.request_body_mode();
        match self {
            BreakpointTier::Head => true,
            BreakpointTier::Body => {
                !matches!(mode, Some(Tunnel | Frames | StreamBytes | StreamMessages))
            }
            BreakpointTier::Frame => matches!(mode, Some(Frames | StreamMessages)),
            BreakpointTier::Tunnel => mode == Some(Tunnel),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BreakpointDiagnostic {
    pub at: DateTime<Utc>,
    pub rule_id: String,
    pub bp_type: BreakpointType,
    pub tier: BreakpointTier,
    pub reason: String,
    pub method: String,
    pub host: String,
    pub path: String,
    pub wire_protocol: Option<String>,
    pub application_protocol: Option<String>,
    pub body_mode: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BreakpointRule {
    #[serde(default)]
    pub id: String,
    /// Full Location-based matching (host, path, port, protocol, query, methods, mode).
    /// Leave all fields at default to match every request/response.
    pub location: Location,
    pub bp_type: BreakpointType,
    #[serde(default)]
    pub tier: BreakpointTier,
    pub enabled: bool,
}

pub struct PendingBreakpoint {
    pub id: String,
    pub bp_type: BreakpointType,
    pub context: BreakpointContext,
    pub tx: oneshot::Sender<BreakpointResolution>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum BreakpointContext {
    Request(Box<RequestContext>),
    Response(Box<ResponseContext>),
}

#[derive(Debug, Clone)]
pub enum BreakpointResolution {
    Continue,
    Modify(Box<BreakpointContext>),
    Drop,
}

pub struct BreakpointManager {
    pub rules: Arc<RwLock<Vec<BreakpointRule>>>,
    /// Exchanges on hold. The lock is never held for long.
    pending: Mutex<HashMap<String, PendingBreakpoint>>,
    diagnostics: Arc<RwLock<Vec<BreakpointDiagnostic>>>,
}

impl BreakpointManager {
    pub fn new() -> Self {
        Self {
            rules: Arc::new(RwLock::new(Vec::new())),
            pending: Mutex::default(),
            diagnostics: Arc::new(RwLock::new(Vec::new())),
        }
    }

    pub async fn add_rule(&self, rule: BreakpointRule) {
        self.rules.write().await.push(rule);
    }

    pub async fn resolve_breakpoint(
        &self,
        id: &str,
        resolution: BreakpointResolution,
    ) -> Result<(), String> {
        let held = self.pending().remove(id);
        if let Some(bp) = held {
            let _ = bp.tx.send(resolution);
            Ok(())
        } else {
            Err("Breakpoint not found".to_string())
        }
    }

    pub fn pending(&self) -> MutexGuard<'_, HashMap<String, PendingBreakpoint>> {
        self.pending.lock().unwrap_or_else(PoisonError::into_inner)
    }

    pub async fn list_rules(&self) -> Vec<BreakpointRule> {
        self.rules.read().await.clone()
    }

    pub async fn list_diagnostics(&self) -> Vec<BreakpointDiagnostic> {
        self.diagnostics.read().await.clone()
    }

    async fn record_diagnostic(
        &self,
        rule: &BreakpointRule,
        target: &MatchTarget,
        reason: impl Into<String>,
    ) {
        let mut diagnostics = self.diagnostics.write().await;
        diagnostics.push(BreakpointDiagnostic {
            at: Utc::now(),
            rule_id: rule.id.clone(),
            bp_type: rule.bp_type.clone(),
            tier: rule.tier,
            reason: reason.into(),
            method: target.method.clone(),
            host: target.host.clone(),
            path: target.path.clone(),
            wire_protocol: target.wire_protocol.clone(),
            application_protocol: target
                .application_protocols
                .first()
                .map(|protocol| protocol.match_value().to_string()),
            body_mode: target
                .request_body_mode()
                .map(|mode| mode.match_value().to_string()),
        });
        const MAX_DIAGNOSTICS: usize = 50;
        if diagnostics.len() > MAX_DIAGNOSTICS {
            let drain = diagnostics.len() - MAX_DIAGNOSTICS;
            diagnostics.drain(0..drain);
        }
    }

    pub async fn delete_rule(&self, id: &str) {
        self.rules.write().await.retain(|r| r.id != id);
    }

    pub async fn update_rule(&self, id: &str, updated: BreakpointRule) -> bool {
        let mut rules = self.rules.write().await;
        let Some(rule) = rules.iter_mut().find(|rule| rule.id == id) else {
            return false;
        };
        let mut updated = updated;
        updated.id = id.to_string();
        *rule = updated;
        true
    }

    /// Returns the first matching enabled rule and records diagnostics for
    /// enabled rules whose Location matched but whose tier cannot run for the
    /// target protocol/body mode.
    pub async fn first_match(
        &self,
        bp_type_filter: impl Fn(&BreakpointType) -> bool,
        target: &MatchTarget,
    ) -> Option<BreakpointRule> {
        // Match under the read lock without cloning the whole rule set (this runs
        // per request); only matching/incompatible rules are cloned out, and
        // diagnostics are recorded after the lock is released.
        let (matched, incompatible) = {
            let rules = self.rules.read().await;
            let mut matched = None;
            let mut incompatible = Vec::new();
            for rule in rules
                .iter()
                .filter(|r| r.enabled && bp_type_filter(&r.bp_type))
            {
                if !rule.location.matches(target) {
                    continue;
                }
                if rule.tier.is_compatible_with_target(target) {
                    if matched.is_none() {
                        matched = Some(rule.clone());
                    }
                } else {
                    incompatible.push(rule.clone());
                }
            }
            (matched, incompatible)
        };
        for rule in &incompatible {
            self.record_diagnostic(
                rule,
                target,
                format!(
                    "{:?} breakpoint is incompatible with body mode {:?}",
                    rule.tier,
                    target.request_body_mode().map(BodyMode::match_value)
                ),
            )
            .await;
        }
        matched
    }

    /// Cheap fast path for per-frame callers: `true` when any enabled Frame-tier
    /// rule exists. Lets the WS relay and gRPC observer skip building a
    /// `MatchTarget` + breakpoint context for every frame when no frame
    /// breakpoints are configured (the overwhelmingly common case).
    pub async fn has_frame_rules(&self) -> bool {
        self.rules
            .read()
            .await
            .iter()
            .any(|r| r.enabled && r.tier == BreakpointTier::Frame)
    }

    /// The rule of this tier that holds an exchange.
    async fn pausing_rule(
        &self,
        tier: BreakpointTier,
        context: &BreakpointContext,
    ) -> Option<BreakpointRule> {
        let (target, bp_type) = match context {
            BreakpointContext::Request(ctx) => {
                (MatchTarget::from_request(ctx), BreakpointType::Request)
            }
            BreakpointContext::Response(ctx) => {
                (MatchTarget::from_response(ctx), BreakpointType::Response)
            }
        };
        let rules = self.rules.read().await;
        let pausing = rules.iter().find(|rule| {
            rule.enabled
                && rule.bp_type == bp_type
                && rule.tier == tier
                && rule.tier.is_compatible_with_target(&target)
                && rule.location.matches(&target)
        });
        pausing.cloned()
    }

    pub async fn pauses(&self, tier: BreakpointTier, context: &BreakpointContext) -> bool {
        self.pausing_rule(tier, context).await.is_some()
    }

    /// Holds a tunnel, a frame or a message if a rule of its tier says so. One that
    /// nobody decides about is dropped.
    pub async fn pause(
        &self,
        sessions: &SharedSessionManager,
        session_id: &str,
        tier: BreakpointTier,
        context: BreakpointContext,
    ) -> BreakpointResolution {
        if !self.pauses(tier, &context).await {
            return BreakpointResolution::Continue;
        }
        self.hold(sessions, Some(session_id), context)
            .await
            .unwrap_or(BreakpointResolution::Drop)
    }

    /// Waits for the user's decision. Returns nothing if it takes too long.
    async fn hold(
        &self,
        sessions: &SharedSessionManager,
        session_id: Option<&str>,
        context: BreakpointContext,
    ) -> Option<BreakpointResolution> {
        let id = Uuid::new_v4().to_string();
        if let Some(session_id) = session_id {
            let breakpoint_id = id.clone();
            let event = SessionEvent::BreakpointPaused { breakpoint_id };
            sessions.mark_paused(session_id);
            sessions.append_event(session_id, event);
        }
        let bp_type = match context {
            BreakpointContext::Request(_) => BreakpointType::Request,
            BreakpointContext::Response(_) => BreakpointType::Response,
        };
        let (tx, decision) = oneshot::channel();
        let held = PendingBreakpoint {
            id: id.clone(),
            bp_type,
            context,
            tx,
        };
        self.pending().insert(id.clone(), held);
        let _release = Release {
            manager: self,
            sessions,
            session_id,
            id: &id,
        };
        let decision = tokio::time::timeout(BREAKPOINT_TIMEOUT, decision).await;
        if decision.is_err() {
            tracing::warn!(%id, "Nobody decided about a breakpoint in time");
        }
        decision.ok()?.ok()
    }
}

#[cfg(test)]
impl BreakpointManager {
    /// Waits until something is on hold.
    pub(crate) async fn next_held(&self) -> (String, BreakpointContext) {
        loop {
            let held = self
                .pending()
                .iter()
                .next()
                .map(|(id, held)| (id.clone(), held.context.clone()));
            if let Some(held) = held {
                return held;
            }
            tokio::time::sleep(Duration::from_millis(2)).await;
        }
    }
}

/// Ends the hold on an exchange, also if its client gives up.
struct Release<'a> {
    manager: &'a BreakpointManager,
    sessions: &'a SharedSessionManager,
    session_id: Option<&'a str>,
    id: &'a str,
}

impl Drop for Release<'_> {
    fn drop(&mut self) {
        self.manager.pending().remove(self.id);
        if let Some(session_id) = self.session_id {
            self.sessions.clear_paused(session_id);
        }
    }
}

impl Default for BreakpointManager {
    fn default() -> Self {
        Self::new()
    }
}

pub struct BreakpointMiddleware {
    pub manager: Arc<BreakpointManager>,
    pub session_manager: crate::session::SharedSessionManager,
}

impl BreakpointMiddleware {
    pub fn new(
        manager: Arc<BreakpointManager>,
        session_manager: crate::session::SharedSessionManager,
    ) -> Self {
        Self {
            manager,
            session_manager,
        }
    }

    /// Returns the first matching enabled rule of the given type.
    async fn first_match(
        &self,
        bp_type_filter: impl Fn(&BreakpointType) -> bool,
        target: &MatchTarget,
    ) -> Option<BreakpointRule> {
        self.manager.first_match(bp_type_filter, target).await
    }
}

#[async_trait]
impl Middleware for BreakpointMiddleware {
    fn name(&self) -> &str {
        "BreakpointMiddleware"
    }

    fn body_hint(&self, head: &RequestContext) -> BodyHint {
        // They are being edited right now, so assume that one applies.
        let Ok(rules) = self.manager.rules.try_read() else {
            return BodyHint::FullBody;
        };
        // Other tiers hold a head, or one message at a time.
        let body = BreakpointTier::Body;
        let has_body = body.is_compatible_with_target(&MatchTarget::from_request(head));
        let enabled = rules.iter().filter(|rule| rule.enabled);
        hint_for_rules(
            head,
            enabled.map(|rule| {
                let holds_request = rule.bp_type == BreakpointType::Request && rule.tier == body;
                (&rule.location, holds_request && has_body)
            }),
        )
    }

    async fn wants_response_body(&self, head: &ResponseContext) -> bool {
        let target = MatchTarget::from_response(head);
        self.manager.rules.read().await.iter().any(|rule| {
            rule.enabled
                && matches!(rule.bp_type, BreakpointType::Response)
                && rule.tier == BreakpointTier::Body
                && rule.tier.is_compatible_with_target(&target)
                && rule.location.matches(&target)
        })
    }

    async fn on_request(&self, ctx: &mut RequestContext) -> MiddlewareAction {
        let target = MatchTarget::from_request(ctx);
        let Some(rule) = self
            .first_match(|t| matches!(t, BreakpointType::Request), &target)
            .await
        else {
            return MiddlewareAction::Continue;
        };

        let session_id = ctx
            .session_id
            .as_ref()
            .cloned()
            .unwrap_or_else(|| uuid::Uuid::new_v4().to_string());
        // Write back so InspectionMiddleware reuses the same ID rather than
        // generating a fresh one and creating a duplicate ghost session.
        ctx.session_id = Some(session_id.clone());

        let flow_rule_name = "breakpoint".to_string();
        ctx.push_flow(RequestFlowEvent::RuleMatched {
            rule_kind: FlowRuleKind::Breakpoint,
            rule_id: rule.id.clone(),
            rule_name: flow_rule_name.clone(),
        });
        ctx.push_flow(RequestFlowEvent::RuleApplied {
            rule_kind: FlowRuleKind::Breakpoint,
            rule_id: rule.id.clone(),
            rule_name: flow_rule_name.clone(),
            summary: "paused request".to_string(),
        });

        // Record the request immediately so it appears in the sessions list as paused
        self.session_manager.record_request_with_source(
            session_id.clone(),
            ctx.clone(),
            crate::session::SessionSource::Proxy,
        );
        let _ = ctx.take_flow();

        let held = BreakpointContext::Request(Box::new(ctx.clone()));
        let decision = self
            .manager
            .hold(&self.session_manager, Some(&session_id), held)
            .await;
        let applied = |summary: &str| RequestFlowEvent::RuleApplied {
            rule_kind: FlowRuleKind::Breakpoint,
            rule_id: rule.id.clone(),
            rule_name: flow_rule_name.clone(),
            summary: summary.to_string(),
        };
        match decision {
            Some(BreakpointResolution::Continue) => {
                ctx.push_flow(applied("continued request"));
                MiddlewareAction::Continue
            }
            Some(BreakpointResolution::Modify(edited)) => {
                let BreakpointContext::Request(edited) = *edited else {
                    return MiddlewareAction::StopAndReturn;
                };
                ctx.apply_edits(*edited);
                ctx.push_flow(applied(EDITED));
                MiddlewareAction::Continue
            }
            Some(BreakpointResolution::Drop) => MiddlewareAction::StopAndReturn,
            None => {
                let mut headers = crate::middleware::HeaderMap::new();
                headers.insert("content-type".to_string(), "text/plain".to_string());
                ctx.mock_response = Some(crate::middleware::InterceptedResponse {
                    status: 504,
                    headers,
                    body: Bytes::from_static(b"Breakpoint timed out"),
                    ..Default::default()
                });
                ctx.push_flow(RequestFlowEvent::ShortCircuited {
                    reason: FlowShortCircuitReason::BreakpointTimeout,
                    status: 504,
                    rule_id: Some(rule.id),
                    rule_name: Some(flow_rule_name),
                });
                MiddlewareAction::StopAndReturn
            }
        }
    }

    async fn on_response(&self, ctx: &mut ResponseContext) -> MiddlewareAction {
        let target = MatchTarget::from_response(ctx);
        let rule = self
            .first_match(|t| matches!(t, BreakpointType::Response), &target)
            .await;
        let Some(rule) = rule else {
            return MiddlewareAction::Continue;
        };

        let held = BreakpointContext::Response(Box::new(ctx.clone()));
        let decision = self
            .manager
            .hold(&self.session_manager, ctx.session_id.as_deref(), held)
            .await;
        match decision {
            Some(BreakpointResolution::Continue) => MiddlewareAction::Continue,
            Some(BreakpointResolution::Modify(edited)) => {
                let BreakpointContext::Response(edited) = *edited else {
                    return MiddlewareAction::StopAndReturn;
                };
                ctx.apply_edits(*edited);
                ctx.push_flow(RequestFlowEvent::ResponseModified {
                    rule_kind: FlowRuleKind::Breakpoint,
                    rule_id: rule.id,
                    rule_name: "breakpoint".to_string(),
                    summary: "modified response and continued".to_string(),
                });
                MiddlewareAction::Continue
            }
            Some(BreakpointResolution::Drop) | None => MiddlewareAction::StopAndReturn,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::middleware::matcher::{Location, MatchMode};
    use crate::middleware::{
        HeaderMap, Middleware, MiddlewareAction, RequestContext, ResponseContext,
    };
    use std::sync::Arc;

    fn req(uri: &str, _body: &str) -> RequestContext {
        RequestContext {
            method: "GET".to_string(),
            uri: uri.to_string(),
            headers: HeaderMap::new(),
            body: Bytes::from(_body.to_string()),
            host: "localhost".to_string(),
            ..Default::default()
        }
    }

    fn tunnel_req(uri: &str) -> RequestContext {
        let mut ctx = req(uri, "");
        ctx.protocol_context = Some(crate::core::forward::ProtocolContext {
            downstream: crate::core::forward::WireProtocol::Socks5,
            upstream: None,
            application: crate::core::forward::ApplicationProtocol::Binary,
            body_mode: crate::core::forward::BodyMode::Tunnel,
            scheme: "socks5".to_string(),
            connection_id: None,
            stream_id: None,
        });
        ctx
    }

    fn ws_frame_req(uri: &str, body: &str) -> RequestContext {
        let mut ctx = req(uri, body);
        ctx.method = "WS".to_string();
        ctx.protocol_context = Some(crate::core::forward::ProtocolContext {
            downstream: crate::core::forward::WireProtocol::WebSocket,
            upstream: None,
            application: crate::core::forward::ApplicationProtocol::Http,
            body_mode: crate::core::forward::BodyMode::Frames,
            scheme: "ws".to_string(),
            connection_id: None,
            stream_id: None,
        });
        ctx
    }

    fn grpc_message_req(uri: &str, body: &str) -> RequestContext {
        let mut ctx = req(uri, body);
        ctx.method = "POST".to_string();
        ctx.protocol_context = Some(crate::core::forward::ProtocolContext {
            downstream: crate::core::forward::WireProtocol::Http2,
            upstream: None,
            application: crate::core::forward::ApplicationProtocol::Grpc,
            body_mode: crate::core::forward::BodyMode::StreamMessages,
            scheme: "https".to_string(),
            connection_id: None,
            stream_id: None,
        });
        ctx
    }

    fn res(uri: &str, _body: &str) -> ResponseContext {
        ResponseContext {
            status: 200,
            headers: HeaderMap::new(),
            body: Bytes::from(_body.to_string()),
            request_uri: uri.to_string(),
            ..Default::default()
        }
    }

    /// Build a Request breakpoint rule matching a path regex.
    fn req_rule(path: &str, enabled: bool) -> BreakpointRule {
        BreakpointRule {
            id: uuid::Uuid::new_v4().to_string(),
            location: Location {
                path: if path.is_empty() || path == ".*" {
                    None
                } else {
                    Some(path.to_string())
                },
                mode: MatchMode::Regex,
                ..Default::default()
            },
            bp_type: BreakpointType::Request,
            tier: BreakpointTier::Body,
            enabled,
        }
    }

    /// Build a Response breakpoint rule matching a path regex.
    fn res_rule(path: &str, enabled: bool) -> BreakpointRule {
        BreakpointRule {
            id: uuid::Uuid::new_v4().to_string(),
            location: Location {
                path: if path.is_empty() || path == ".*" {
                    None
                } else {
                    Some(path.to_string())
                },
                mode: MatchMode::Regex,
                ..Default::default()
            },
            bp_type: BreakpointType::Response,
            tier: BreakpointTier::Body,
            enabled,
        }
    }

    /// Spawns a task that polls for the first pending breakpoint and resolves it.
    async fn auto_resolve(manager: Arc<BreakpointManager>, resolution: BreakpointResolution) {
        let m = manager.clone();
        tokio::spawn(async move {
            let (id, _) = m.next_held().await;
            let _ = m.resolve_breakpoint(&id, resolution).await;
        });
    }

    fn session_manager_for_tests() -> crate::session::SharedSessionManager {
        Arc::new(crate::session::SessionManager::new(100))
    }

    #[tokio::test]
    async fn no_rules_returns_continue() {
        let mw = BreakpointMiddleware::new(
            Arc::new(BreakpointManager::new()),
            session_manager_for_tests(),
        );
        assert_eq!(
            mw.on_request(&mut req("/", "")).await,
            MiddlewareAction::Continue
        );
    }

    #[tokio::test]
    async fn disabled_rule_not_triggered_on_request() {
        let manager = Arc::new(BreakpointManager::new());
        manager.add_rule(req_rule(r"/secret", false)).await;
        let mw = BreakpointMiddleware::new(manager, session_manager_for_tests());
        assert_eq!(
            mw.on_request(&mut req("/secret", "")).await,
            MiddlewareAction::Continue
        );
    }

    #[tokio::test]
    async fn non_matching_rule_passes_through() {
        let manager = Arc::new(BreakpointManager::new());
        manager.add_rule(req_rule(r"^/admin", true)).await;
        let mw = BreakpointMiddleware::new(manager, session_manager_for_tests());
        assert_eq!(
            mw.on_request(&mut req("/api/users", "")).await,
            MiddlewareAction::Continue
        );
    }

    #[tokio::test]
    async fn body_breakpoint_does_not_pause_raw_tunnel() {
        let manager = Arc::new(BreakpointManager::new());
        manager.add_rule(req_rule(r"/tunnel", true)).await;
        let mw = BreakpointMiddleware::new(manager, session_manager_for_tests());
        assert_eq!(
            mw.on_request(&mut tunnel_req("/tunnel")).await,
            MiddlewareAction::Continue
        );
    }

    #[tokio::test]
    async fn incompatible_tier_records_diagnostic() {
        let manager = Arc::new(BreakpointManager::new());
        manager.add_rule(req_rule(r"/tunnel", true)).await;
        let mw = BreakpointMiddleware::new(manager.clone(), session_manager_for_tests());

        assert_eq!(
            mw.on_request(&mut tunnel_req("/tunnel")).await,
            MiddlewareAction::Continue
        );

        let diagnostics = manager.list_diagnostics().await;
        assert_eq!(diagnostics.len(), 1);
        assert_eq!(diagnostics[0].tier, BreakpointTier::Body);
        assert_eq!(diagnostics[0].body_mode.as_deref(), Some("tunnel"));
    }

    #[test]
    fn old_breakpoint_json_defaults_to_body_tier() {
        let rule: BreakpointRule = serde_json::from_value(serde_json::json!({
            "id": "old",
            "location": {},
            "bp_type": "Request",
            "enabled": true
        }))
        .unwrap();

        assert_eq!(rule.tier, BreakpointTier::Body);
    }

    #[tokio::test]
    async fn head_breakpoint_can_pause_raw_tunnel_metadata() {
        let manager = Arc::new(BreakpointManager::new());
        let mut rule = req_rule(r"/tunnel", true);
        rule.tier = BreakpointTier::Head;
        manager.add_rule(rule).await;
        auto_resolve(manager.clone(), BreakpointResolution::Continue).await;
        let mw = BreakpointMiddleware::new(manager, session_manager_for_tests());
        assert_eq!(
            mw.on_request(&mut tunnel_req("/tunnel")).await,
            MiddlewareAction::Continue
        );
    }

    #[tokio::test]
    async fn tunnel_breakpoint_can_pause_raw_tunnel_metadata() {
        let manager = Arc::new(BreakpointManager::new());
        let mut rule = req_rule(r"/tunnel", true);
        rule.tier = BreakpointTier::Tunnel;
        manager.add_rule(rule).await;
        auto_resolve(manager.clone(), BreakpointResolution::Continue).await;
        let mw = BreakpointMiddleware::new(manager.clone(), session_manager_for_tests());

        assert_eq!(
            mw.on_request(&mut tunnel_req("/tunnel")).await,
            MiddlewareAction::Continue
        );
        assert!(manager.list_diagnostics().await.is_empty());
    }

    #[tokio::test]
    async fn head_breakpoint_can_pause_stream_message_metadata() {
        let manager = Arc::new(BreakpointManager::new());
        let mut rule = req_rule(r"/grpc.Service/Call", true);
        rule.tier = BreakpointTier::Head;
        manager.add_rule(rule).await;
        auto_resolve(manager.clone(), BreakpointResolution::Continue).await;
        let mw = BreakpointMiddleware::new(manager.clone(), session_manager_for_tests());

        assert_eq!(
            mw.on_request(&mut grpc_message_req("/grpc.Service/Call", "message"))
                .await,
            MiddlewareAction::Continue
        );
        assert!(manager.list_diagnostics().await.is_empty());
    }

    #[tokio::test]
    async fn frame_breakpoint_can_pause_frame_context() {
        let manager = Arc::new(BreakpointManager::new());
        let mut rule = req_rule(r"/socket", true);
        rule.tier = BreakpointTier::Frame;
        manager.add_rule(rule).await;
        auto_resolve(manager.clone(), BreakpointResolution::Continue).await;
        let sm = session_manager_for_tests();

        let resolution = manager
            .pause(
                &sm,
                "sess-1",
                BreakpointTier::Frame,
                BreakpointContext::Request(Box::new(ws_frame_req("/socket", "hello"))),
            )
            .await;

        assert!(matches!(resolution, BreakpointResolution::Continue));
        assert!(manager.pending().is_empty());
    }

    #[tokio::test]
    async fn frame_breakpoint_drop_resolution_is_returned_to_frame_handler() {
        let manager = Arc::new(BreakpointManager::new());
        let mut rule = req_rule(r"/socket", true);
        rule.tier = BreakpointTier::Frame;
        manager.add_rule(rule).await;
        auto_resolve(manager.clone(), BreakpointResolution::Drop).await;
        let sm = session_manager_for_tests();

        let resolution = manager
            .pause(
                &sm,
                "sess-drop",
                BreakpointTier::Frame,
                BreakpointContext::Request(Box::new(ws_frame_req("/socket", "drop me"))),
            )
            .await;

        assert!(matches!(resolution, BreakpointResolution::Drop));
        assert!(manager.pending().is_empty());
    }

    #[tokio::test]
    async fn frame_breakpoint_modify_resolution_preserves_modified_frame_context() {
        let manager = Arc::new(BreakpointManager::new());
        let mut rule = req_rule(r"/socket", true);
        rule.tier = BreakpointTier::Frame;
        manager.add_rule(rule).await;
        let resolver = manager.clone();
        tokio::spawn(async move {
            let (id, mut context) = resolver.next_held().await;
            if let BreakpointContext::Request(request) = &mut context {
                request.set_body_text("modified-frame");
            }
            let edited = BreakpointResolution::Modify(Box::new(context));
            let _ = resolver.resolve_breakpoint(&id, edited).await;
        });
        let sm = session_manager_for_tests();

        let resolution = manager
            .pause(
                &sm,
                "sess-modify",
                BreakpointTier::Frame,
                BreakpointContext::Request(Box::new(ws_frame_req("/socket", "original-frame"))),
            )
            .await;

        match resolution {
            BreakpointResolution::Modify(context) => match *context {
                BreakpointContext::Request(request) => {
                    assert_eq!(request.body_text(), "modified-frame");
                }
                BreakpointContext::Response(_) => panic!("expected modified request frame"),
            },
            _ => panic!("expected modified frame resolution"),
        }
        assert!(manager.pending().is_empty());
    }

    #[tokio::test]
    async fn matching_request_rule_resolved_continue() {
        let manager = Arc::new(BreakpointManager::new());
        manager.add_rule(req_rule(r"/secret", true)).await;
        auto_resolve(manager.clone(), BreakpointResolution::Continue).await;
        let mw = BreakpointMiddleware::new(manager, session_manager_for_tests());
        assert_eq!(
            mw.on_request(&mut req("/secret", "")).await,
            MiddlewareAction::Continue
        );
    }

    #[tokio::test]
    async fn matching_request_rule_resolved_drop_returns_stop() {
        let manager = Arc::new(BreakpointManager::new());
        manager.add_rule(req_rule(r"/drop-me", true)).await;
        auto_resolve(manager.clone(), BreakpointResolution::Drop).await;
        let mw = BreakpointMiddleware::new(manager, session_manager_for_tests());
        assert_eq!(
            mw.on_request(&mut req("/drop-me", "")).await,
            MiddlewareAction::StopAndReturn
        );
    }

    #[tokio::test]
    async fn matching_request_rule_resolved_modify_updates_context() {
        let manager = Arc::new(BreakpointManager::new());
        manager.add_rule(req_rule(r"/modify", true)).await;
        let m = manager.clone();
        tokio::spawn(async move {
            let (id, mut context) = m.next_held().await;
            if let BreakpointContext::Request(request) = &mut context {
                request.set_body_text("modified-body");
            }
            let edited = BreakpointResolution::Modify(Box::new(context));
            let _ = m.resolve_breakpoint(&id, edited).await;
        });
        let mw = BreakpointMiddleware::new(manager, session_manager_for_tests());
        let mut ctx = req("/modify", "original");
        let action = mw.on_request(&mut ctx).await;
        assert_eq!(action, MiddlewareAction::Continue);
        assert_eq!(ctx.body_text(), "modified-body");
        assert_eq!(ctx.flow.last().unwrap().tag(), Some("edited"));
    }

    /// What the browser sends back: the JSON it was given, with edits.
    fn edited<T: Serialize + serde::de::DeserializeOwned>(
        original: &T,
        edit: impl FnOnce(&mut serde_json::Value),
    ) -> T {
        let mut json = serde_json::to_value(original).unwrap();
        edit(&mut json);
        serde_json::from_value(json).unwrap()
    }

    #[test]
    fn editing_a_request_keeps_its_route_and_session() {
        let mut ctx = req("/modify", "");
        ctx.body = Bytes::from_static(&[0x89, 0xff, 0x00]);
        ctx.destination = Some("https://staging.example.com".into());
        ctx.session_id = Some("session".into());

        let edited = edited(&ctx, |json| json["headers"]["x-edit"] = "yes".into());
        ctx.apply_edits(edited);

        assert_eq!(ctx.headers.get("x-edit").unwrap(), "yes");
        assert_eq!(&ctx.body[..], [0x89, 0xff, 0x00]);
        assert_eq!(
            ctx.destination.as_deref(),
            Some("https://staging.example.com")
        );
        assert_eq!(ctx.session_id.as_deref(), Some("session"));
    }

    #[test]
    fn editing_the_address_moves_the_request() {
        for (uri, host, expected_uri, expected_route) in [
            ("/new?a=1", "a.example", "https://a.example/new?a=1", None),
            (
                "https://b.example/new",
                "a.example",
                "https://b.example/new",
                Some("https://b.example"),
            ),
            (
                "http://a.example/",
                "a.example",
                "http://a.example/",
                Some("http://a.example"),
            ),
            (
                "https://a.example/old",
                "b.example",
                "https://b.example/old",
                Some("https://b.example"),
            ),
        ] {
            let mut ctx = req("https://a.example/old", "");
            ctx.host = "a.example".into();
            ctx.destination = Some("https://staging.example".into());
            let edited = edited(&ctx, |json| {
                json["uri"] = uri.into();
                json["host"] = host.into();
            });
            ctx.apply_edits(edited);
            assert_eq!(ctx.uri, expected_uri);
            // Only a new address overrides where a rule already sends it.
            let route = expected_route.unwrap_or("https://staging.example");
            assert_eq!(ctx.destination.as_deref(), Some(route), "{uri}");
        }
    }

    #[test]
    fn editing_a_response_keeps_repeated_headers_and_corrects_the_length() {
        let mut ctx = res("/modify", "short");
        ctx.headers.insert("content-length", "5");
        ctx.headers.insert("x-remove", "me");
        ctx.headers.append("set-cookie", "a=1");
        ctx.headers.append("set-cookie", "b=2");

        let edited = edited(&ctx, |json| {
            json["body"] = "much longer".into();
            json["headers"].as_object_mut().unwrap().remove("x-remove");
        });
        ctx.apply_edits(edited);

        assert_eq!(ctx.headers.get("content-length").unwrap(), "11");
        assert_eq!(ctx.headers.get_all("set-cookie").count(), 2);
        assert!(!ctx.headers.contains_key("x-remove"));
    }

    #[tokio::test]
    async fn response_rule_does_not_fire_on_request() {
        let manager = Arc::new(BreakpointManager::new());
        manager.add_rule(res_rule(r"/res-only", true)).await;
        let mw = BreakpointMiddleware::new(manager, session_manager_for_tests());
        assert_eq!(
            mw.on_request(&mut req("/res-only", "")).await,
            MiddlewareAction::Continue
        );
    }

    #[tokio::test]
    async fn matching_response_rule_resolved_continue() {
        let manager = Arc::new(BreakpointManager::new());
        manager.add_rule(res_rule(r"/watch", true)).await;
        auto_resolve(manager.clone(), BreakpointResolution::Continue).await;
        let mw = BreakpointMiddleware::new(manager, session_manager_for_tests());
        assert_eq!(
            mw.on_response(&mut res("/watch", "body")).await,
            MiddlewareAction::Continue
        );
    }

    #[tokio::test]
    async fn invalid_regex_path_does_not_panic() {
        let manager = Arc::new(BreakpointManager::new());
        // Invalid regex — Location::matches() returns false safely.
        manager.add_rule(req_rule("[invalid", true)).await;
        let mw = BreakpointMiddleware::new(manager, session_manager_for_tests());
        assert_eq!(
            mw.on_request(&mut req("/anything", "")).await,
            MiddlewareAction::Continue
        );
    }

    #[tokio::test]
    async fn resolve_nonexistent_breakpoint_returns_err() {
        let manager = BreakpointManager::new();
        assert!(
            manager
                .resolve_breakpoint("no-such-id", BreakpointResolution::Continue)
                .await
                .is_err()
        );
    }

    #[tokio::test]
    async fn pending_queue_contains_context_until_resolved() {
        let manager = Arc::new(BreakpointManager::new());
        manager.add_rule(req_rule(r"/hold", true)).await;
        let sessions = session_manager_for_tests();
        let mw = BreakpointMiddleware::new(manager.clone(), sessions.clone());
        let mut ctx = req("/hold", "payload");

        let task = tokio::spawn(async move { mw.on_request(&mut ctx).await });

        let (pending_id, held) = manager.next_held().await;
        assert!(matches!(held, BreakpointContext::Request(request) if request.uri == "/hold"));
        sessions.flush().await;
        assert!(sessions.get_all_sessions()[0].paused_at.is_some());

        manager
            .resolve_breakpoint(&pending_id, BreakpointResolution::Continue)
            .await
            .unwrap();
        assert_eq!(task.await.unwrap(), MiddlewareAction::Continue);
        assert!(
            manager.pending().is_empty(),
            "resolved breakpoints must leave the pending queue"
        );
    }

    #[tokio::test]
    async fn a_client_that_gives_up_releases_its_request() {
        let manager = Arc::new(BreakpointManager::new());
        manager.add_rule(req_rule(r"/hold", true)).await;
        let sessions = session_manager_for_tests();
        let mw = BreakpointMiddleware::new(manager.clone(), sessions.clone());

        let client = tokio::spawn(async move { mw.on_request(&mut req("/hold", "")).await });
        manager.next_held().await;
        client.abort();
        client.await.unwrap_err();

        assert!(manager.pending().is_empty());
        sessions.flush().await;
        assert!(sessions.get_all_sessions()[0].paused_at.is_none());
    }
}
