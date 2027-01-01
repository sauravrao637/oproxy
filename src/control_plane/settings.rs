use axum::{extract::State, response::IntoResponse};
use std::sync::Arc;

use crate::AppState;
use crate::core::engine::check_upstream_proxy;
use crate::storage::{self, HotConfig};

use super::storage_error_response;
use super::validate::unprocessable;

/// Changes the settings that are given and remembers them. Without any, reads the
/// config file again.
pub(super) async fn reload_config(
    State(state): State<Arc<AppState>>,
    body: Option<axum::Json<HotConfig>>,
) -> impl IntoResponse {
    let mut changes = body.map(|body| body.0).unwrap_or_default();
    let saved = storage::load_hot_config(&state.storage_path);
    if changes.max_body_bytes.is_none() && changes.allow_private_admin_egress.is_none() {
        let config = match crate::config::Config::load() {
            Ok(config) => config,
            Err(error) => return unprocessable(error.to_string()),
        };
        changes.max_body_bytes = Some(config.max_body_bytes);
        changes.allow_private_admin_egress =
            (saved.allow_private_admin_egress).or(Some(config.allow_private_admin_egress));
    } else {
        let merged = HotConfig {
            max_body_bytes: changes.max_body_bytes.or(saved.max_body_bytes),
            allow_private_admin_egress: changes
                .allow_private_admin_egress
                .or(saved.allow_private_admin_egress),
        };
        if let Err(error) = storage::save_hot_config(&state.storage_path, &merged).await {
            return storage_error_response(error);
        }
    }
    if let Some(limit) = changes.max_body_bytes {
        state.proxy_engine.set_max_body_bytes(limit);
    }
    if let Some(allow) = changes.allow_private_admin_egress {
        state.egress_policy.allow_private_targets(allow);
    }
    let max_body_bytes = state.proxy_engine.max_body_bytes();
    let allow_private_admin_egress = state.egress_policy.allows_private_targets();
    tracing::info!(
        max_body_bytes,
        allow_private_admin_egress,
        "Config hot-reloaded"
    );
    axum::Json(serde_json::json!({
        "reloaded": true,
        "max_body_bytes": max_body_bytes,
        "allow_private_admin_egress": allow_private_admin_egress,
        "note": "timeout_secs and pool settings require restart to take effect",
    }))
    .into_response()
}

pub(super) async fn get_ca_cert(State(state): State<Arc<AppState>>) -> impl IntoResponse {
    match &state.proxy_engine.ca {
        Some(ca) => {
            let cert = ca.get_root_cert_pem();
            (
                axum::http::StatusCode::OK,
                [
                    ("Content-Type", "application/x-pem-file"),
                    (
                        "Content-Disposition",
                        "attachment; filename=\"oproxy-ca.pem\"",
                    ),
                ],
                cert,
            )
                .into_response()
        }
        None => axum::http::StatusCode::NOT_FOUND.into_response(),
    }
}

/// SVG QR code encoding the LAN-reachable certificate download URL
/// (`http://<lan-ip>:<port>/admin/ca`). Phone cameras can only act on real
/// URLs — they cannot extract a file from a QR (iOS rejects `data:` URIs,
/// Android shows them as text) — so the QR points a phone on the same network
/// at the download. The phone does not need to be configured to use the proxy,
/// only to be able to reach this host's IP. The encoded URL matches the
/// `ca_url` reported by `/admin/network`.
pub(super) async fn get_ca_qr(State(state): State<Arc<AppState>>) -> impl IntoResponse {
    if state.proxy_engine.ca.is_none() {
        return axum::http::StatusCode::NOT_FOUND.into_response();
    }
    let remote_ip = crate::setup::advertised_lan_ip(state.config.advertised_host.as_deref())
        .unwrap_or_else(|| "127.0.0.1".to_string());
    let url = format!("http://{}:{}/admin/ca", remote_ip, state.config.port);

    match qrcode::QrCode::new(url.as_bytes()) {
        Ok(code) => {
            let svg = code
                .render::<qrcode::render::svg::Color>()
                .min_dimensions(220, 220)
                .quiet_zone(true)
                .build();
            (
                axum::http::StatusCode::OK,
                [
                    ("Content-Type", "image/svg+xml"),
                    ("Cache-Control", "no-store"),
                ],
                svg,
            )
                .into_response()
        }
        Err(_) => axum::http::StatusCode::INTERNAL_SERVER_ERROR.into_response(),
    }
}

pub(super) async fn get_config(State(state): State<Arc<AppState>>) -> impl IntoResponse {
    let uptime = state.started_at.elapsed().as_secs();
    axum::Json(serde_json::json!({
        "port": state.config.port,
        "https_port": state.config.https_port,
        "http3_port": state.config.http3_port.filter(|_| state.config.http3_enabled && cfg!(feature = "http3")),
        "bind_host": state.config.bind_host,
        "mitm_enabled": state.config.mitm.enabled,
        "max_body_bytes": state.proxy_engine.max_body_bytes(),
        "max_sessions": state.config.max_sessions,
        "max_retained_body_bytes": state.config.max_retained_body_bytes,
        "max_connections": state.config.max_connections,
        "lua_timeout_ms": state.config.lua_timeout_ms,
        "lua_memory_limit_mb": state.config.lua_memory_limit_mb,
        "timeout_secs": state.config.timeout_secs,
        "connect_timeout_secs": state.config.connect_timeout_secs,
        "handshake_timeout_secs": state.config.handshake_timeout_secs,
        "idle_timeout_secs": state.config.idle_timeout_secs,
        "shutdown_grace_secs": state.config.shutdown_grace_secs,
        "inspect_ws_frames": state.config.inspect_ws_frames,
        "allow_remote_admin": state.config.allow_remote_admin,
        "allow_private_admin_egress": state.egress_policy.allows_private_targets(),
        "admin_auth_enabled": state.config.admin_token.as_deref().is_some_and(|token| !token.trim().is_empty()),
        "storage_path": state.storage_path.display().to_string(),
        "uptime_secs": uptime,
    }))
}

pub(super) async fn get_upstream_proxy(State(state): State<Arc<AppState>>) -> impl IntoResponse {
    let url = storage::load_upstream_proxy(&state.storage_path)
        .or_else(|| state.config.upstream_proxy.clone());
    axum::Json(serde_json::json!({ "upstream_proxy": url }))
}

#[derive(serde::Deserialize)]
pub(super) struct UpstreamProxyBody {
    /// Empty string or null to disable. Valid URL to enable.
    upstream_proxy: Option<String>,
}

pub(super) async fn set_upstream_proxy_handler(
    State(state): State<Arc<AppState>>,
    axum::extract::Json(body): axum::extract::Json<UpstreamProxyBody>,
) -> impl IntoResponse {
    let url = body.upstream_proxy.filter(|s| !s.is_empty());
    if let Some(url) = &url
        && let Err(error) = check_upstream_proxy(url)
    {
        return unprocessable(error);
    }
    if let Err(e) = storage::save_upstream_proxy(&state.storage_path, &url).await {
        return storage_error_response(e);
    }
    state.proxy_engine.set_upstream_proxy(url.as_deref()).await;
    axum::Json(serde_json::json!({ "ok": true, "upstream_proxy": url })).into_response()
}

pub(super) async fn get_socks5_status(State(state): State<Arc<AppState>>) -> impl IntoResponse {
    let enabled = state
        .socks5_bound
        .load(std::sync::atomic::Ordering::Relaxed);
    let mitm_active = enabled && state.proxy_engine.mitm_enabled;
    axum::Json(serde_json::json!({
        "enabled": enabled,
        "port": state.config.socks5_port,
        "mode": if mitm_active { "mitm" } else { "tunnel-only" },
        "captures_sessions": mitm_active,
    }))
}

#[cfg(test)]
mod tests {
    /// Locks the QR rendering used by `get_ca_qr`: the LAN CA download URL
    /// encodes to a self-contained SVG (what the Root CA tab embeds via `<img>`).
    #[test]
    fn ca_url_renders_to_svg_qr() {
        let url = "http://192.168.1.10:8080/admin/ca";
        let code = qrcode::QrCode::new(url.as_bytes()).expect("url encodes to a QR");
        let svg = code
            .render::<qrcode::render::svg::Color>()
            .min_dimensions(220, 220)
            .quiet_zone(true)
            .build();
        assert!(svg.starts_with("<?xml") || svg.contains("<svg"));
        assert!(svg.contains("</svg>"));
    }
}
