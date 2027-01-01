use chrono::{DateTime, Utc};
use hmac::{Hmac, KeyInit, Mac};
use serde::{Deserialize, Serialize};
use sha2::Sha256;
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::{RwLock, broadcast};
use tracing::{info, warn};

use crate::core::engine::ProxyEngine;
use crate::session::{SessionChange, SessionChangeKind, SessionManager};

type HmacSha256 = Hmac<Sha256>;
const WEBHOOK_ATTEMPTS: u32 = 3;
/// How long a receiver may take to answer.
const WEBHOOK_TIMEOUT: Duration = Duration::from_secs(10);
const WEBHOOK_RETRY_BASE: Duration = Duration::from_millis(200);

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, Hash)]
#[serde(rename_all = "snake_case")]
pub enum WebhookEvent {
    RequestCaptured,
    ResponseCaptured,
    // Legacy config values retained only so older webhooks.json files deserialize.
    // These session changes are not dispatched as webhooks.
    BreakpointHit,
    Error,
}

impl WebhookEvent {
    pub fn is_dispatchable(&self) -> bool {
        matches!(self, Self::RequestCaptured | Self::ResponseCaptured)
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WebhookConfig {
    // Default missing IDs so create handlers can assign them.
    #[serde(default)]
    pub id: String,
    #[serde(default)]
    pub name: Option<String>,
    pub url: String,
    pub events: Vec<WebhookEvent>,
    pub enabled: bool,
    pub secret: Option<String>,
    /// How the last attempt to call it went, as seen by the dispatcher.
    #[serde(skip_deserializing, skip_serializing_if = "Option::is_none")]
    pub last_delivery: Option<Delivery>,
}

impl WebhookConfig {
    /// Takes over other settings for the same webhook.
    pub fn change_to(&mut self, settings: Self) {
        *self = Self {
            id: std::mem::take(&mut self.id),
            last_delivery: self.last_delivery.take(),
            ..settings
        };
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct Delivery {
    pub at: DateTime<Utc>,
    #[serde(flatten)]
    pub outcome: DeliveryOutcome,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum DeliveryOutcome {
    /// The receiver answered with this status.
    Status(u16),
    Error(String),
}

pub fn sanitize_webhook_events(events: &mut Vec<WebhookEvent>) {
    let mut seen = std::collections::HashSet::new();
    events.retain(WebhookEvent::is_dispatchable);
    events.retain(|event| seen.insert(event.clone()));
}

pub type SharedWebhooks = Arc<RwLock<Vec<WebhookConfig>>>;

fn hmac_sha256_hex(key: &str, data: &str) -> String {
    let mut mac = HmacSha256::new_from_slice(key.as_bytes()).expect("HMAC accepts any key length");
    mac.update(data.as_bytes());
    mac.finalize()
        .into_bytes()
        .iter()
        .map(|b| format!("{:02x}", b))
        .collect()
}

pub struct WebhookDispatcher {
    configs: SharedWebhooks,
    engine: Arc<ProxyEngine>,
    egress_policy: crate::security::AdminEgressPolicy,
}

impl WebhookDispatcher {
    pub fn new(
        configs: SharedWebhooks,
        engine: Arc<ProxyEngine>,
        egress_policy: crate::security::AdminEgressPolicy,
    ) -> Self {
        Self {
            configs,
            engine,
            egress_policy,
        }
    }

    pub fn spawn(self, mut change_rx: broadcast::Receiver<SessionChange>, sm: Arc<SessionManager>) {
        let configs = self.configs.clone();
        let engine = self.engine.clone();
        let egress_policy = self.egress_policy;
        tokio::spawn(async move {
            loop {
                match change_rx.recv().await {
                    Ok(change) => {
                        let event = match change.kind {
                            SessionChangeKind::RequestCaptured => WebhookEvent::RequestCaptured,
                            SessionChangeKind::ResponseCaptured => WebhookEvent::ResponseCaptured,
                            _ => continue,
                        };
                        let Some(session_id) = change.session_id else {
                            continue;
                        };
                        let Some(session) = sm.get_session(&session_id) else {
                            continue;
                        };

                        let hooks: Vec<WebhookConfig> = configs.read().await.clone();
                        for hook in hooks.iter().filter(|h| h.enabled) {
                            if !hook.events.contains(&event) {
                                continue;
                            }
                            let payload = serde_json::json!({
                                "event": serde_json::to_value(&event).unwrap_or_default(),
                                "session_id": session.id,
                                "timestamp": session.timestamp.to_rfc3339(),
                                "request": {
                                    "method": session.request.method,
                                    "uri": session.request.uri,
                                    "status": session.response.as_ref().map(|r| r.status),
                                }
                            });
                            let payload_str = payload.to_string();
                            let url = hook.url.clone();
                            let sig = hook
                                .secret
                                .as_deref()
                                .map(|s| hmac_sha256_hex(s, &payload_str));
                            // It changes with the upstream proxy.
                            let client = engine.http_client().await;
                            let id = hook.id.clone();
                            let configs = configs.clone();
                            let policy = egress_policy.clone();
                            tokio::spawn(async move {
                                let sig = sig.as_deref();
                                let outcome =
                                    fire_webhook(&client, &policy, &url, &payload_str, sig).await;
                                let mut hooks = configs.write().await;
                                if let Some(hook) = hooks.iter_mut().find(|hook| hook.id == id) {
                                    let at = Utc::now();
                                    hook.last_delivery = Some(Delivery { at, outcome });
                                }
                            });
                        }
                    }
                    Err(broadcast::error::RecvError::Lagged(_)) => continue,
                    Err(broadcast::error::RecvError::Closed) => break,
                }
            }
        });
    }
}

async fn fire_webhook(
    client: &reqwest::Client,
    policy: &crate::security::AdminEgressPolicy,
    url: &str,
    payload: &str,
    signature: Option<&str>,
) -> DeliveryOutcome {
    let mut attempt = 1;
    loop {
        // The choice to allow private addresses can change between attempts.
        if let Err(error) = validate_webhook_destination(url, policy).await {
            warn!("webhook {url} skipped: {error}");
            return DeliveryOutcome::Error(error);
        }
        match send_webhook(client, url, payload, signature).await {
            Ok(resp) => {
                info!("webhook {url} fired, status {}", resp.status());
                return DeliveryOutcome::Status(resp.status().as_u16());
            }
            Err(error) if attempt == WEBHOOK_ATTEMPTS => {
                warn!("webhook {url} failed after {WEBHOOK_ATTEMPTS} attempts: {error}");
                let reason = if error.is_timeout() {
                    "it did not answer in time"
                } else if error.is_connect() {
                    "it could not be reached"
                } else {
                    "the call broke off"
                };
                return DeliveryOutcome::Error(reason.into());
            }
            Err(_) => tokio::time::sleep(WEBHOOK_RETRY_BASE * (1 << attempt)).await,
        }
        attempt += 1;
    }
}

async fn validate_webhook_destination(
    url: &str,
    policy: &crate::security::AdminEgressPolicy,
) -> Result<(), String> {
    let parsed = reqwest::Url::parse(url).map_err(|error| format!("invalid URL: {error}"))?;
    crate::security::enforce_admin_egress_policy(&parsed, policy).await
}

async fn send_webhook(
    client: &reqwest::Client,
    url: &str,
    payload: &str,
    signature: Option<&str>,
) -> Result<reqwest::Response, reqwest::Error> {
    let mut request = client
        .post(url)
        .timeout(WEBHOOK_TIMEOUT)
        .header("content-type", "application/json");
    if let Some(signature) = signature {
        request = request.header("x-oproxy-signature", signature);
    }
    request.body(payload.to_string()).send().await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hmac_sha256_produces_deterministic_output() {
        let sig1 = hmac_sha256_hex("secret", "payload");
        let sig2 = hmac_sha256_hex("secret", "payload");
        assert_eq!(sig1, sig2);
        assert_eq!(sig1.len(), 64);
    }

    #[test]
    fn hmac_sha256_different_keys_produce_different_sigs() {
        let sig1 = hmac_sha256_hex("key1", "payload");
        let sig2 = hmac_sha256_hex("key2", "payload");
        assert_ne!(sig1, sig2);
    }

    #[test]
    fn hmac_sha256_different_data_produce_different_sigs() {
        let sig1 = hmac_sha256_hex("key", "data1");
        let sig2 = hmac_sha256_hex("key", "data2");
        assert_ne!(sig1, sig2);
    }

    #[test]
    fn webhook_config_deserializes_without_id() {
        let json = serde_json::json!({
            "url": "https://example.com/hook",
            "events": ["request_captured"],
            "enabled": true,
            "secret": null
        });
        let hook: WebhookConfig = serde_json::from_value(json).expect("id must be optional");
        assert_eq!(hook.id, "");
    }

    #[tokio::test]
    async fn the_last_delivery_is_kept_when_a_webhook_is_edited() {
        let new_hook = |url: &str| -> WebhookConfig {
            let forged = serde_json::json!({ "at": Utc::now(), "status": 200 });
            serde_json::from_value(serde_json::json!({
                "id": "hook", "url": url, "events": ["request_captured"], "enabled": true,
                "last_delivery": forged,
            }))
            .unwrap()
        };
        let client = reqwest::Client::new();
        let policy = crate::security::AdminEgressPolicy::new(false, false);
        let outcome = fire_webhook(&client, &policy, "http://127.0.0.1:1/", "{}", None).await;
        assert_eq!(
            outcome,
            DeliveryOutcome::Error("it could not be reached".into())
        );

        let mut hook = new_hook("http://a.test/");
        assert!(hook.last_delivery.is_none(), "clients cannot set it");
        let at = Utc::now();
        hook.last_delivery = Some(Delivery { at, outcome });
        hook.change_to(new_hook("http://b.test/"));
        assert_eq!(hook.url, "http://b.test/");
        let shown = serde_json::to_value(&hook).unwrap();
        assert_eq!(shown["last_delivery"]["error"], "it could not be reached");
    }

    #[test]
    fn webhook_config_serializes_roundtrip() {
        let hook = WebhookConfig {
            id: "abc".to_string(),
            name: Some("test hook".to_string()),
            url: "http://example.com/hook".to_string(),
            events: vec![
                WebhookEvent::ResponseCaptured,
                WebhookEvent::RequestCaptured,
            ],
            enabled: true,
            secret: Some("s3cr3t".to_string()),
            last_delivery: None,
        };
        let json = serde_json::to_string(&hook).unwrap();
        let decoded: WebhookConfig = serde_json::from_str(&json).unwrap();
        assert_eq!(decoded.id, "abc");
        assert_eq!(decoded.events.len(), 2);
        assert_eq!(decoded.secret.as_deref(), Some("s3cr3t"));
    }

    #[tokio::test]
    async fn retries_stop_once_private_addresses_are_off() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}/", listener.local_addr().unwrap());
        let policy = crate::security::AdminEgressPolicy::new(true, true);
        let refuse = async {
            drop(listener.accept().await.unwrap());
            policy.allow_private_targets(false);
            listener.accept().await
        };
        let client = reqwest::Client::new();
        let outcome = tokio::select! {
            outcome = fire_webhook(&client, &policy, &url, "{}", None) => outcome,
            _ = refuse => panic!("it was called again"),
        };
        let DeliveryOutcome::Error(reason) = outcome else {
            panic!("{outcome:?}");
        };
        assert!(reason.contains("private"), "{reason}");
    }

    #[tokio::test]
    async fn webhooks_hear_of_the_events_they_asked_for() {
        use axum::http::{HeaderMap, Uri};
        let (heard, mut calls) = tokio::sync::mpsc::unbounded_channel();
        let receiver = axum::Router::new().fallback(
            async move |uri: Uri, headers: HeaderMap, body: String| {
                let signature = headers.get("x-oproxy-signature");
                let signature = signature.map(|value| value.to_str().unwrap().to_string());
                heard
                    .send((uri.path().to_string(), signature, body))
                    .unwrap();
            },
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, receiver).await });

        let hook = |path: &str, event: &str, enabled: bool, secret: Option<&str>| {
            serde_json::from_value(serde_json::json!({
                "id": path, "url": format!("http://{address}{path}"), "events": [event],
                "enabled": enabled, "secret": secret,
            }))
            .unwrap()
        };
        let hooks: SharedWebhooks = Arc::new(RwLock::new(vec![
            hook("/off", "response_captured", false, None),
            hook("/replies", "response_captured", true, Some("key")),
            hook("/requests", "request_captured", true, None),
        ]));
        let policy = crate::security::AdminEgressPolicy::new(false, false);
        let sessions = Arc::new(SessionManager::new(10));
        let engine = Arc::new(ProxyEngine::new(Default::default()));
        WebhookDispatcher::new(hooks.clone(), engine, policy)
            .spawn(sessions.subscribe(), sessions.clone());

        sessions.record_request("a".into(), Default::default());
        let reply = crate::middleware::ResponseContext {
            status: 404,
            ..Default::default()
        };
        sessions.record_response("a".into(), reply, Default::default());

        let limit = Duration::from_secs(5);
        let both = async { [calls.recv().await.unwrap(), calls.recv().await.unwrap()] };
        let mut heard =
            (tokio::time::timeout(limit, both).await).expect("a webhook was not called");
        heard.sort();
        let [
            (replies, signature, reply),
            (requests, no_signature, request),
        ] = heard;
        assert_eq!([&*replies, &*requests], ["/replies", "/requests"]);
        assert_eq!(signature, Some(hmac_sha256_hex("key", &reply)));
        assert_eq!(no_signature, None);
        let reply: serde_json::Value = serde_json::from_str(&reply).unwrap();
        assert_eq!(reply["event"], "response_captured");
        assert_eq!(reply["session_id"], "a");
        assert_eq!(reply["request"]["status"], 404);
        assert!(request.contains("request_captured"), "{request}");
        let more = tokio::time::timeout(Duration::from_millis(200), calls.recv()).await;
        assert!(more.is_err(), "{more:?}");

        let delivered = async {
            loop {
                let outcomes: Vec<_> = (hooks.read().await.iter())
                    .map(|hook| hook.last_delivery.as_ref().map(|last| last.outcome.clone()))
                    .collect();
                if outcomes.iter().flatten().count() == 2 {
                    break outcomes;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        };
        let outcomes = (tokio::time::timeout(limit, delivered).await).expect("no outcome was kept");
        let answered = Some(DeliveryOutcome::Status(200));
        assert_eq!(outcomes, [None, answered.clone(), answered]);
    }

    #[test]
    fn webhook_event_serializes_as_snake_case() {
        let ev = WebhookEvent::ResponseCaptured;
        let s = serde_json::to_string(&ev).unwrap();
        assert_eq!(s, "\"response_captured\"");
    }

    #[test]
    fn sanitize_webhook_events_removes_never_dispatched_events() {
        let mut events = vec![
            WebhookEvent::BreakpointHit,
            WebhookEvent::RequestCaptured,
            WebhookEvent::Error,
            WebhookEvent::RequestCaptured,
            WebhookEvent::ResponseCaptured,
        ];

        sanitize_webhook_events(&mut events);

        assert_eq!(
            events,
            vec![
                WebhookEvent::RequestCaptured,
                WebhookEvent::ResponseCaptured
            ]
        );
    }
}
