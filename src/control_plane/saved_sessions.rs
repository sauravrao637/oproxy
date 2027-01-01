//! Sessions saved to files in the storage directory.
//!
//! `save` and `load` accept any path there. The UI keeps its files in the
//! [`SAVED_DIR`] folder, which can also be listed and cleaned up.

use std::sync::Arc;

use axum::Json;
use axum::extract::{Path, State};
use axum::http::StatusCode;
use chrono::{DateTime, Utc};

use super::error::ApiError;
use super::storage_paths::{resolve_storage_file_for_read, resolve_storage_file_for_write};
use crate::AppState;
use crate::api::SessionFileRequest;

const SAVED_DIR: &str = "sessions";
const EXTENSION: &str = ".json";

#[derive(serde::Serialize)]
pub(super) struct SavedSessions {
    name: String,
    size_bytes: u64,
    saved_at: DateTime<Utc>,
}

pub(super) async fn save_sessions(
    State(state): State<Arc<AppState>>,
    Json(req): Json<SessionFileRequest>,
) -> Result<StatusCode, ApiError> {
    let path = resolve_storage_file_for_write(&state.storage_path, &req.path)
        .map_err(ApiError::BadRequest)?;
    state
        .api_handler
        .save_session(path.to_string_lossy().into_owned())
        .await
        .map_err(ApiError::Internal)?;
    Ok(StatusCode::OK)
}

pub(super) async fn load_sessions(
    State(state): State<Arc<AppState>>,
    Json(req): Json<SessionFileRequest>,
) -> Result<StatusCode, ApiError> {
    let path = resolve_storage_file_for_read(&state.storage_path, &req.path)
        .map_err(ApiError::BadRequest)?;
    state
        .api_handler
        .load_session(path.to_string_lossy().into_owned())
        .await
        .map_err(ApiError::Internal)?;
    Ok(StatusCode::OK)
}

/// Newest first.
pub(super) async fn list_saved_sessions(
    State(state): State<Arc<AppState>>,
) -> Json<Vec<SavedSessions>> {
    let mut saved = Vec::new();
    // The folder appears with the first save.
    if let Ok(mut entries) = tokio::fs::read_dir(state.storage_path.join(SAVED_DIR)).await {
        while let Ok(Some(entry)) = entries.next_entry().await {
            let file_name = entry.file_name();
            let name = file_name.to_str().and_then(|n| n.strip_suffix(EXTENSION));
            let (Some(name), Ok(metadata)) = (name, entry.metadata().await) else {
                continue;
            };
            if let (true, Ok(modified)) = (metadata.is_file(), metadata.modified()) {
                saved.push(SavedSessions {
                    name: name.to_owned(),
                    size_bytes: metadata.len(),
                    saved_at: modified.into(),
                });
            }
        }
    }
    saved.sort_by_key(|file| std::cmp::Reverse(file.saved_at));
    Json(saved)
}

pub(super) async fn delete_saved_sessions(
    State(state): State<Arc<AppState>>,
    Path(name): Path<String>,
) -> Result<StatusCode, ApiError> {
    let file = format!("{SAVED_DIR}/{name}{EXTENSION}");
    let path =
        resolve_storage_file_for_read(&state.storage_path, &file).map_err(ApiError::NotFound)?;
    tokio::fs::remove_file(path)
        .await
        .map_err(|error| ApiError::Internal(error.to_string()))?;
    Ok(StatusCode::OK)
}
