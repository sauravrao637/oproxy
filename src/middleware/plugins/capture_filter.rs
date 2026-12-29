use crate::middleware::matcher::glob_match;
use crate::middleware::{Middleware, MiddlewareAction, RequestContext};
use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use std::sync::Arc;
use tokio::sync::RwLock;

#[derive(Debug, Clone, Serialize, Deserialize, Default, PartialEq)]
#[serde(rename_all = "lowercase")]
pub enum FilterMode {
    #[default]
    Disabled, // Record all traffic
    Allowlist, // Only record hosts in the list
    Denylist,  // Record everything except listed hosts
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct CaptureFilterConfig {
    pub mode: FilterMode,
    /// Parts of host names, or globs for whole ones. Case-insensitive.
    pub hosts: Vec<String>,
}

impl CaptureFilterConfig {
    pub fn should_skip(&self, host: &str) -> bool {
        let host = host.to_lowercase();
        let listed = || self.hosts.iter().any(|pattern| names(pattern, &host));
        match self.mode {
            FilterMode::Disabled => false,
            FilterMode::Allowlist => !listed(),
            FilterMode::Denylist => listed(),
        }
    }
}

fn names(pattern: &str, host: &str) -> bool {
    let pattern = pattern.to_lowercase();
    if !pattern.contains(['*', '?']) {
        return host.contains(&pattern);
    }
    let without_port = host.rsplit_once(':').map_or(host, |(name, _)| name);
    glob_match(&pattern, host) || glob_match(&pattern, without_port)
}

pub struct CaptureFilterMiddleware {
    pub config: Arc<RwLock<CaptureFilterConfig>>,
}

impl CaptureFilterMiddleware {
    pub fn new(config: Arc<RwLock<CaptureFilterConfig>>) -> Self {
        Self { config }
    }
}

#[async_trait]
impl Middleware for CaptureFilterMiddleware {
    fn name(&self) -> &str {
        "CaptureFilterMiddleware"
    }

    fn body_hint(
        &self,
        _head: &crate::middleware::RequestContext,
    ) -> crate::core::forward::BodyHint {
        crate::core::forward::BodyHint::StreamingInspect {
            granularity: crate::core::forward::Granularity::Bytes,
        }
    }

    async fn on_request(&self, ctx: &mut RequestContext) -> MiddlewareAction {
        let cfg = self.config.read().await;
        if cfg.should_skip(&ctx.host) {
            ctx.skip_recording = true;
        }
        // Always continue — we never block proxying, only toggle recording.
        MiddlewareAction::Continue
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::middleware::{Middleware, MiddlewareAction, RequestContext, ResponseContext};

    fn cfg(mode: FilterMode, hosts: &[&str]) -> Arc<RwLock<CaptureFilterConfig>> {
        Arc::new(RwLock::new(CaptureFilterConfig {
            mode,
            hosts: hosts.iter().map(|s| s.to_string()).collect(),
        }))
    }

    fn req_ctx(host: &str) -> RequestContext {
        RequestContext {
            method: "GET".to_string(),
            uri: format!("http://{}/", host),
            headers: crate::middleware::HeaderMap::new(),
            body: bytes::Bytes::new(),
            host: host.to_string(),
            ..Default::default()
        }
    }

    #[tokio::test]
    async fn disabled_mode_does_not_inject_skip_header() {
        let mw = CaptureFilterMiddleware::new(cfg(FilterMode::Disabled, &[]));
        let mut ctx = req_ctx("api.example.com");
        mw.on_request(&mut ctx).await;
        assert!(!ctx.skip_recording);
    }

    #[tokio::test]
    async fn allowlist_matching_host_not_skipped() {
        let mw = CaptureFilterMiddleware::new(cfg(FilterMode::Allowlist, &["example.com"]));
        let mut ctx = req_ctx("api.example.com");
        mw.on_request(&mut ctx).await;
        assert!(!ctx.skip_recording);
    }

    #[tokio::test]
    async fn allowlist_non_matching_host_is_skipped() {
        let mw = CaptureFilterMiddleware::new(cfg(FilterMode::Allowlist, &["example.com"]));
        let mut ctx = req_ctx("cdn.other.net");
        mw.on_request(&mut ctx).await;
        assert!(ctx.skip_recording);
    }

    #[tokio::test]
    async fn allowlist_empty_list_skips_everything() {
        let mw = CaptureFilterMiddleware::new(cfg(FilterMode::Allowlist, &[]));
        let mut ctx = req_ctx("anything.com");
        mw.on_request(&mut ctx).await;
        assert!(ctx.skip_recording);
    }

    #[tokio::test]
    async fn denylist_listed_host_is_skipped() {
        let mw = CaptureFilterMiddleware::new(cfg(FilterMode::Denylist, &["analytics."]));
        let mut ctx = req_ctx("analytics.google.com");
        mw.on_request(&mut ctx).await;
        assert!(ctx.skip_recording);
    }

    #[tokio::test]
    async fn denylist_non_listed_host_not_skipped() {
        let mw = CaptureFilterMiddleware::new(cfg(FilterMode::Denylist, &["analytics."]));
        let mut ctx = req_ctx("api.example.com");
        mw.on_request(&mut ctx).await;
        assert!(!ctx.skip_recording);
    }

    #[tokio::test]
    async fn filter_is_case_insensitive() {
        let mw = CaptureFilterMiddleware::new(cfg(FilterMode::Denylist, &["ANALYTICS"]));
        let mut ctx = req_ctx("Analytics.Google.Com");
        mw.on_request(&mut ctx).await;
        assert!(ctx.skip_recording);
    }

    #[tokio::test]
    async fn on_response_always_returns_continue() {
        let mw = CaptureFilterMiddleware::new(cfg(FilterMode::Denylist, &["x.com"]));
        let mut ctx = ResponseContext::default();
        assert_eq!(mw.on_response(&mut ctx).await, MiddlewareAction::Continue);
    }

    #[tokio::test]
    async fn on_request_always_returns_continue_even_when_skipping() {
        let mw = CaptureFilterMiddleware::new(cfg(FilterMode::Allowlist, &["example.com"]));
        let mut ctx = req_ctx("other.net");
        let action = mw.on_request(&mut ctx).await;
        assert_eq!(action, MiddlewareAction::Continue);
    }

    #[test]
    fn globs_match_whole_hosts_on_any_port() {
        let filter = CaptureFilterConfig {
            mode: FilterMode::Denylist,
            hosts: vec!["*.Example.com".into()],
        };
        assert!(filter.should_skip("api.example.com"));
        assert!(filter.should_skip("api.example.com:8443"));
        assert!(!filter.should_skip("example.com"));
        assert!(!filter.should_skip("api.example.com.evil.net"));
    }

    #[test]
    fn should_skip_disabled_always_false() {
        let cfg = CaptureFilterConfig {
            mode: FilterMode::Disabled,
            hosts: vec!["anything".to_string()],
        };
        assert!(!cfg.should_skip("anything.com"));
    }

    #[test]
    fn should_skip_allowlist_match() {
        let cfg = CaptureFilterConfig {
            mode: FilterMode::Allowlist,
            hosts: vec!["api.".to_string()],
        };
        assert!(!cfg.should_skip("api.example.com")); // match → don't skip
        assert!(cfg.should_skip("cdn.example.com")); // no match → skip
    }

    #[test]
    fn should_skip_denylist_match() {
        let cfg = CaptureFilterConfig {
            mode: FilterMode::Denylist,
            hosts: vec!["cdn.".to_string()],
        };
        assert!(cfg.should_skip("cdn.example.com")); // match → skip
        assert!(!cfg.should_skip("api.example.com")); // no match → don't skip
    }
}
