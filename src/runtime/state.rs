use std::sync::Arc;
use std::time::Duration;

use tokio::sync::RwLock;

use crate::api::ApiHandler;
use crate::control_plane;
use crate::core::engine::{ProxyEngine, ProxyEngineConfig, parse_upstream_proxy};
use crate::middleware::chain::MiddlewareChain;
use crate::middleware::plugins::access_control::{AccessControlMiddleware, SharedAccessRules};
use crate::middleware::plugins::breakpoints::{BreakpointManager, BreakpointMiddleware};
use crate::middleware::plugins::capture_filter::{CaptureFilterConfig, CaptureFilterMiddleware};
use crate::middleware::plugins::dns_override::SharedDnsOverrides;
use crate::middleware::plugins::graphql_inspector::GraphQLInspectorMiddleware;
use crate::middleware::plugins::grpc_inspector::GrpcInspectorMiddleware;
use crate::middleware::plugins::inspection::InspectionMiddleware;
use crate::middleware::plugins::jwt_inspector::JwtInspectorMiddleware;
use crate::middleware::plugins::lua_engine::{LuaEngineMiddleware, LuaLimits, ScriptOutput};
use crate::middleware::plugins::map_local::{MapLocalMiddleware, SharedMapLocalRules};
use crate::middleware::plugins::map_remote::{MapRemoteMiddleware, SharedMapRemoteRules};
use crate::middleware::plugins::mock::MockMiddleware;
use crate::middleware::plugins::routing::{ThrottlingConfig, ThrottlingMiddleware};
use crate::middleware::plugins::rules::{SharedRuleSets, UnifiedRewriteMiddleware};
use crate::storage;

use super::StartupError;

// Shared state threaded through every axum handler and the proxy engine.
pub(crate) struct AppState {
    /// Whether the SOCKS5 listener actually bound at startup (distinct from being configured).
    /// Set to true in spawn_runtime_listeners once we know the bind succeeded.
    pub(crate) socks5_bound: std::sync::atomic::AtomicBool,
    pub(crate) proxy_engine: Arc<ProxyEngine>,
    pub(crate) middleware_chain: Arc<RwLock<MiddlewareChain>>,
    pub(crate) throttling_config: Arc<RwLock<ThrottlingConfig>>,
    pub(crate) dns_overrides: SharedDnsOverrides,
    pub(crate) capture_filter: Arc<RwLock<CaptureFilterConfig>>,
    pub(crate) session_manager: crate::session::SharedSessionManager,
    pub(crate) breakpoint_manager: Arc<BreakpointManager>,
    pub(crate) api_handler: Arc<ApiHandler>,
    pub(crate) storage_path: std::path::PathBuf,
    pub(crate) started_at: std::time::Instant,
    pub(crate) endpoint_metrics: crate::control_plane::SharedEndpointMetrics,
    pub(crate) assistant: crate::control_plane::SharedAssistantState,
    pub(crate) workspace: crate::control_plane::SharedWorkspaceState,
    pub(crate) update_status: crate::control_plane::SharedUpdateStatus,
    pub(crate) config: crate::config::Config,
    pub(crate) egress_policy: crate::security::AdminEgressPolicy,
    pub(crate) webhooks: crate::webhooks::SharedWebhooks,
    pub(crate) mock_rules: crate::middleware::plugins::mock::SharedMockRules,
    pub(crate) lua_scripts: crate::middleware::plugins::lua_engine::SharedLuaScripts,
    pub(crate) script_output: ScriptOutput,
    /// Live rule-set list — shared between the middleware and the control-plane API.
    pub(crate) rule_sets: SharedRuleSets,
    pub(crate) map_local_rules: SharedMapLocalRules,
    pub(crate) map_remote_rules: SharedMapRemoteRules,
    pub(crate) access_rules: SharedAccessRules,
}

pub(super) struct RuntimeServices {
    pub(super) state: Arc<AppState>,
    pub(super) ca: Arc<crate::certs::CertificateAuthority>,
}

struct RuntimeComponents {
    throttling: Arc<RwLock<ThrottlingConfig>>,
    dns: SharedDnsOverrides,
    capture_filter: Arc<RwLock<CaptureFilterConfig>>,
    access_rules: SharedAccessRules,
    rule_sets: SharedRuleSets,
    map_local_rules: SharedMapLocalRules,
    map_remote_rules: SharedMapRemoteRules,
    breakpoints: Arc<BreakpointManager>,
}

impl RuntimeComponents {
    async fn load(storage_path: &std::path::Path) -> Self {
        let breakpoints = Arc::new(BreakpointManager::new());
        for rule in storage::load_breakpoints(storage_path) {
            breakpoints.add_rule(rule).await;
        }
        Self {
            throttling: Arc::new(RwLock::new(storage::load_throttle(storage_path))),
            dns: Arc::new(RwLock::new(storage::load_dns_overrides(storage_path))),
            capture_filter: Arc::new(RwLock::new(storage::load_capture_filter(storage_path))),
            access_rules: Arc::new(RwLock::new(storage::load_access_rules(storage_path))),
            rule_sets: Arc::new(RwLock::new(storage::load_rule_sets(storage_path))),
            map_local_rules: Arc::new(RwLock::new(storage::load_map_local_rules(storage_path))),
            map_remote_rules: Arc::new(RwLock::new(storage::load_map_remote_rules(storage_path))),
            breakpoints,
        }
    }

    fn build_request_chain(
        &self,
        session_manager: crate::session::SharedSessionManager,
    ) -> MiddlewareChain {
        let mut chain = MiddlewareChain::new();

        // It comes first, because it also decides whether a blocked request is shown.
        chain.add_middleware(Arc::new(CaptureFilterMiddleware::new(
            self.capture_filter.clone(),
        )));
        let mut access = AccessControlMiddleware::new(vec![]);
        access.rules = self.access_rules.clone();
        chain.add_middleware(Arc::new(access));
        let mut map_remote = MapRemoteMiddleware::new(vec![]);
        map_remote.rules = self.map_remote_rules.clone();
        chain.add_middleware(Arc::new(map_remote));
        chain.add_middleware(Arc::new(ThrottlingMiddleware {
            config: self.throttling.clone(),
        }));

        let mut rewrite = UnifiedRewriteMiddleware::new(vec![]);
        rewrite.rules = self.rule_sets.clone();
        chain.add_middleware(Arc::new(rewrite));
        chain.add_middleware(Arc::new(BreakpointMiddleware::new(
            self.breakpoints.clone(),
            session_manager.clone(),
        )));
        chain.add_middleware(Arc::new(JwtInspectorMiddleware));
        chain.add_middleware(Arc::new(GraphQLInspectorMiddleware));
        chain.add_middleware(Arc::new(GrpcInspectorMiddleware {
            session_manager: session_manager.clone(),
            breakpoint_manager: self.breakpoints.clone(),
        }));
        chain.add_middleware(Arc::new(InspectionMiddleware::new(session_manager)));
        chain
    }
}

fn prepare_storage(storage_path: &std::path::Path) {
    for (path, purpose) in [
        (
            storage_path.to_path_buf(),
            "configuration changes will not persist across restarts",
        ),
        (
            storage_path.join("map-local"),
            "Map Local file uploads will not work",
        ),
    ] {
        if let Err(error) = std::fs::create_dir_all(&path) {
            eprintln!(
                "WARN: could not create directory '{}': {error}; {purpose}.",
                path.display()
            );
        }
    }
}

async fn build_proxy_engine(
    config: &crate::config::Config,
    bind_ports: Vec<u16>,
    storage_path: &std::path::Path,
    middleware_chain: Arc<RwLock<MiddlewareChain>>,
    ca: Arc<crate::certs::CertificateAuthority>,
    session_manager: crate::session::SharedSessionManager,
    dns_overrides: SharedDnsOverrides,
) -> Result<Arc<ProxyEngine>, StartupError> {
    let hot_config = storage::load_hot_config(storage_path);
    let max_body_bytes = hot_config.max_body_bytes.unwrap_or(config.max_body_bytes);
    let stored_proxy = storage::load_upstream_proxy(storage_path);
    let upstream_proxy = (stored_proxy.or_else(|| config.upstream_proxy.clone()))
        .filter(|proxy| !proxy.trim().is_empty());
    if let Some(proxy) = &upstream_proxy {
        // Traffic that should take a proxy must not go out directly instead.
        parse_upstream_proxy(proxy).map_err(StartupError::UpstreamProxy)?;
    }
    if upstream_proxy.is_none()
        && let Some(variable) = proxy_variable(|name| std::env::var_os(name).is_some())
    {
        tracing::info!(
            "{variable} is set, but oproxy connects to servers directly. To send traffic \
             through another proxy, set the upstream proxy in the config file or in Settings"
        );
    }
    let engine = Arc::new(ProxyEngine::new(ProxyEngineConfig {
        middleware_chain,
        ca: Some(ca),
        mitm_enabled: config.mitm.enabled,
        bind_ports,
        bind_host: config.bind_host.clone(),
        timeout_secs: config.timeout_secs,
        max_body_bytes,
        stream_threshold_bytes: config.stream_threshold_bytes,
        pool_max_idle_per_host: config.pool_max_idle_per_host,
        pool_idle_timeout_secs: config.pool_idle_timeout_secs,
        upstream_proxy,
        dns_overrides,
    }));
    engine
        .set_short_circuit_session_manager(session_manager)
        .await;
    if config.http3_enabled
        && let Some(port) = config.http3_port
    {
        engine.set_alt_svc_header(format!("h3=\":{port}\"; ma=86400"));
    }
    Ok(engine)
}

/// The variable, if any, that tells other programs to use a proxy.
fn proxy_variable(is_set: impl Fn(&str) -> bool) -> Option<&'static str> {
    const NAMES: [&str; 6] = [
        "HTTPS_PROXY",
        "https_proxy",
        "HTTP_PROXY",
        "http_proxy",
        "ALL_PROXY",
        "all_proxy",
    ];
    NAMES.into_iter().find(|name| is_set(name))
}

async fn add_short_circuit_middlewares(
    chain: &Arc<RwLock<MiddlewareChain>>,
    config: &crate::config::Config,
    storage_path: &std::path::Path,
    map_local_rules: SharedMapLocalRules,
    mock_rules: crate::middleware::plugins::mock::SharedMockRules,
    lua: LuaEngineMiddleware,
    session_manager: crate::session::SharedSessionManager,
) {
    let mut chain = chain.write().await;
    let mut map_local = MapLocalMiddleware::with_dirs(
        vec![],
        config.map_local_base_path.clone(),
        Some(storage_path.join("map-local")),
    );
    map_local.rules = map_local_rules;
    chain.add_middleware(Arc::new(map_local));
    chain.add_middleware(Arc::new(MockMiddleware::new(mock_rules)));
    chain.add_middleware(Arc::new(lua));
    chain.add_middleware(Arc::new(InspectionMiddleware::new_response_pass(
        session_manager,
    )));
}

fn lua_limits(config: &crate::config::Config) -> LuaLimits {
    LuaLimits {
        time: (config.lua_timeout_ms > 0).then(|| Duration::from_millis(config.lua_timeout_ms)),
        memory: (config.lua_memory_limit_mb > 0)
            .then(|| config.lua_memory_limit_mb.saturating_mul(1024 * 1024)),
    }
}

pub(super) async fn build_runtime_services(
    config: &crate::config::Config,
    bind_ports: Vec<u16>,
) -> Result<RuntimeServices, StartupError> {
    let session_manager = Arc::new(crate::session::SessionManager::with_body_budget(
        config.max_sessions,
        config.max_retained_body_bytes,
    ));

    let storage_path = config.storage_path.clone();

    prepare_storage(&storage_path);

    crate::examples::seed_first_run_examples(&storage_path).await;

    let components = RuntimeComponents::load(&storage_path).await;
    let middleware_chain = Arc::new(RwLock::new(
        components.build_request_chain(session_manager.clone()),
    ));

    let ca = Arc::new(
        crate::certs::CertificateAuthority::new(&config.mitm.root_ca_path)
            .await
            .map_err(|e| StartupError::CaInit(e.to_string()))?,
    );

    let proxy_engine = build_proxy_engine(
        config,
        bind_ports,
        &storage_path,
        middleware_chain.clone(),
        ca.clone(),
        session_manager.clone(),
        components.dns.clone(),
    )
    .await?;

    let api_handler = Arc::new(ApiHandler::new(
        session_manager.clone(),
        components.breakpoints.clone(),
    ));

    let egress_policy = crate::security::AdminEgressPolicy::new(
        config.allow_remote_admin,
        storage::load_hot_config(&storage_path)
            .allow_private_admin_egress
            .unwrap_or(config.allow_private_admin_egress),
    );
    let webhooks_shared = {
        let hooks = storage::load_webhooks(&storage_path);
        let shared = Arc::new(tokio::sync::RwLock::new(hooks));
        let dispatcher = crate::webhooks::WebhookDispatcher::new(
            shared.clone(),
            proxy_engine.clone(),
            egress_policy.clone(),
        );
        dispatcher.spawn(session_manager.subscribe(), session_manager.clone());
        shared
    };
    let mock_rules_shared = Arc::new(tokio::sync::RwLock::new(storage::load_mock_rules(
        &storage_path,
    )));
    let lua_scripts_shared = Arc::new(tokio::sync::RwLock::new(storage::load_lua_scripts(
        &storage_path,
    )));
    let script_output = ScriptOutput::default();
    let lua = LuaEngineMiddleware::new(
        lua_scripts_shared.clone(),
        script_output.clone(),
        lua_limits(config),
    );

    add_short_circuit_middlewares(
        &middleware_chain,
        config,
        &storage_path,
        components.map_local_rules.clone(),
        mock_rules_shared.clone(),
        lua,
        session_manager.clone(),
    )
    .await;

    let state = Arc::new(AppState {
        socks5_bound: std::sync::atomic::AtomicBool::new(false),
        proxy_engine,
        middleware_chain,
        throttling_config: components.throttling,
        dns_overrides: components.dns,
        capture_filter: components.capture_filter,
        session_manager,
        breakpoint_manager: components.breakpoints,
        api_handler,
        storage_path,
        started_at: std::time::Instant::now(),
        endpoint_metrics: control_plane::new_endpoint_metrics(),
        assistant: control_plane::new_assistant_state(),
        workspace: control_plane::new_workspace_state(),
        update_status: control_plane::new_update_status(),
        config: config.clone(),
        egress_policy,
        webhooks: webhooks_shared,
        mock_rules: mock_rules_shared,
        lua_scripts: lua_scripts_shared,
        script_output,
        rule_sets: components.rule_sets,
        map_local_rules: components.map_local_rules,
        map_remote_rules: components.map_remote_rules,
        access_rules: components.access_rules,
    });

    Ok(RuntimeServices { state, ca })
}

#[cfg(test)]
impl AppState {
    /// The state of a whole program that stores its files in `directory`.
    pub(crate) async fn for_tests(directory: &std::path::Path) -> Arc<Self> {
        let mut config = crate::config::Config {
            storage_path: directory.join("storage"),
            ..Default::default()
        };
        config.mitm.root_ca_path = directory.join("certs");
        let services = build_runtime_services(&config, Vec::new()).await;
        services.unwrap_or_else(|error| panic!("{error}")).state
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_variable_meant_for_other_programs_is_found() {
        assert_eq!(proxy_variable(|_| false), None);
        for name in ["http_proxy", "ALL_PROXY"] {
            assert_eq!(proxy_variable(|asked| asked == name), Some(name));
        }
    }
}
