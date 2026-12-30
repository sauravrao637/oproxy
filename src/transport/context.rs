use std::sync::Arc;
use std::time::Duration;

use tokio::sync::RwLock;

use crate::core::engine::ProxyEngine;
use crate::middleware::plugins::access_control::SharedAccessRules;
use crate::middleware::plugins::breakpoints::BreakpointManager;
use crate::middleware::plugins::capture_filter::CaptureFilterConfig;
use crate::middleware::plugins::dns_override::SharedDnsOverrides;
use crate::middleware::plugins::mock::SharedMockRules;
use crate::session::SharedSessionManager;
use crate::transport::lifecycle::ConnectionSupervisor;

/// What tunnels and WebSockets need, as they do not go through the middleware chain.
#[derive(Clone)]
pub struct TransportContext {
    pub session_manager: SharedSessionManager,
    pub breakpoint_manager: Arc<BreakpointManager>,
    pub mock_rules: SharedMockRules,
    pub access_rules: SharedAccessRules,
    pub capture_filter: Arc<RwLock<CaptureFilterConfig>>,
    pub engine: Arc<ProxyEngine>,
    pub dns_overrides: SharedDnsOverrides,
    pub connections: ConnectionSupervisor,
    pub inspect_ws_frames: bool,
    /// Without a limit, the operating system decides.
    pub connect_timeout: Option<Duration>,
    pub handshake_timeout: Option<Duration>,
}

impl TransportContext {
    /// Whether the capture filter lets sessions of this host be recorded.
    pub async fn records(&self, host: &str) -> bool {
        !self.capture_filter.read().await.should_skip(host)
    }
}

#[cfg(test)]
impl TransportContext {
    /// Without any rules, for an engine that does not read tunnels.
    pub fn for_tests() -> Self {
        let engine = ProxyEngine::new(crate::core::engine::ProxyEngineConfig::default());
        Self {
            session_manager: Arc::new(crate::session::SessionManager::new(100)),
            breakpoint_manager: Arc::default(),
            mock_rules: Arc::default(),
            access_rules: Arc::default(),
            capture_filter: Arc::default(),
            engine: Arc::new(engine),
            dns_overrides: Arc::default(),
            connections: ConnectionSupervisor::new(100),
            inspect_ws_frames: true,
            connect_timeout: Some(Duration::from_secs(5)),
            handshake_timeout: Some(Duration::from_millis(50)),
        }
    }
}
