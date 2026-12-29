use axum::{extract::State, response::IntoResponse};
use std::sync::Arc;

use crate::AppState;
use crate::middleware::plugins::breakpoints::{
    BreakpointContext, BreakpointResolution, BreakpointRule,
};
use crate::storage;

use super::storage_error_response;
use super::validate::Valid;

pub(super) async fn list_bp_rules(State(state): State<Arc<AppState>>) -> impl IntoResponse {
    axum::Json(state.api_handler.list_breakpoint_rules().await)
}

pub(super) async fn add_bp_rule(
    State(state): State<Arc<AppState>>,
    Valid(mut rule): Valid<BreakpointRule>,
) -> impl IntoResponse {
    rule.id = uuid::Uuid::new_v4().to_string();
    let saved = rule.clone();
    state.api_handler.add_breakpoint_rule(rule).await;
    let rules = state.api_handler.list_breakpoint_rules().await;
    if let Err(e) = storage::save_breakpoints(&state.storage_path, &rules).await {
        return storage_error_response(e);
    }
    (axum::http::StatusCode::CREATED, axum::Json(saved)).into_response()
}

pub(super) async fn delete_bp_rule(
    State(state): State<Arc<AppState>>,
    axum::extract::Path(id): axum::extract::Path<String>,
) -> impl IntoResponse {
    state.api_handler.delete_breakpoint_rule(&id).await;
    let rules = state.api_handler.list_breakpoint_rules().await;
    if let Err(e) = storage::save_breakpoints(&state.storage_path, &rules).await {
        return storage_error_response(e);
    }
    axum::http::StatusCode::OK.into_response()
}

pub(super) async fn update_bp_rule(
    State(state): State<Arc<AppState>>,
    axum::extract::Path(id): axum::extract::Path<String>,
    Valid(rule): Valid<BreakpointRule>,
) -> impl IntoResponse {
    if !state.api_handler.update_breakpoint_rule(&id, rule).await {
        return axum::http::StatusCode::NOT_FOUND.into_response();
    }
    let rules = state.api_handler.list_breakpoint_rules().await;
    if let Err(e) = storage::save_breakpoints(&state.storage_path, &rules).await {
        return storage_error_response(e);
    }
    axum::http::StatusCode::OK.into_response()
}

pub(super) async fn list_pending_bp(State(state): State<Arc<AppState>>) -> impl IntoResponse {
    axum::Json(state.api_handler.list_pending().await)
}

pub(super) async fn list_bp_diagnostics(State(state): State<Arc<AppState>>) -> impl IntoResponse {
    axum::Json(state.api_handler.list_breakpoint_diagnostics().await)
}

#[derive(serde::Deserialize)]
pub(super) struct ResolutionRequest {
    action: String,
    context: Option<BreakpointContext>,
}

pub(super) async fn resolve_bp(
    State(state): State<Arc<AppState>>,
    axum::extract::Path(id): axum::extract::Path<String>,
    axum::extract::Json(req): axum::extract::Json<ResolutionRequest>,
) -> impl IntoResponse {
    let resolution = match req.action.as_str() {
        "drop" => BreakpointResolution::Drop,
        "modify" => req
            .context
            .map(|bc| BreakpointResolution::Modify(Box::new(bc)))
            .unwrap_or(BreakpointResolution::Continue),
        _ => BreakpointResolution::Continue,
    };
    match state.api_handler.resolve_breakpoint(id, resolution).await {
        Ok(_) => axum::http::StatusCode::OK.into_response(),
        Err(e) => (axum::http::StatusCode::NOT_FOUND, e).into_response(),
    }
}
