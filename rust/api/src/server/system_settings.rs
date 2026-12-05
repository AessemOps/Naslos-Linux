//! API-owned node settings endpoints (D1 / `GET|PUT /api/system/settings`).
//!
//! Admin-only through the owner router and audited by the audit middleware like
//! every other unsafe `/api` request. The body never carries a host path: the
//! operator picks a ZFS dataset, the agent validates it (exists, mounted,
//! unencrypted) and hands it to the API user, and this handler maps the agent's
//! mountpoint onto the fixed read-write pools mount.

use axum::body::Body;
use axum::extract::State;
use axum::http::StatusCode;
use axum::response::Response;
use serde::Deserialize;
use std::sync::Arc;

use crate::json;
use crate::state::AppState;

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct UpdateRequest {
    buddy: BuddyUpdate,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct BuddyUpdate {
    #[serde(default)]
    receive_enabled: bool,
    #[serde(default)]
    receive_dataset: String,
}

/// The settings response. Paths are server-resolved and included for display;
/// only `receiveEnabled` and `receiveDataset` are declarative (and exported).
fn settings_document(state: &AppState) -> serde_json::Value {
    let buddy = state.node_settings.buddy();
    serde_json::json!({
        "schemaVersion": crate::node_settings::SCHEMA_VERSION,
        "buddy": {
            "receiveEnabled": buddy.receive_enabled,
            "receiveDataset": buddy.receive_dataset,
            "receivePath": buddy.receive_path,
            "configured": state.buddy.is_configured(),
            "poolHostRoot": state.node_settings.host_root(),
            "poolsMount": state.node_settings.mount_root(),
        }
    })
}

/// `GET /api/system/settings`
pub async fn settings_get(State(state): State<Arc<AppState>>) -> Response {
    if let Err(e) = state.node_settings.require_loaded() {
        return json(
            StatusCode::INTERNAL_SERVER_ERROR,
            serde_json::json!({ "error": e }),
        );
    }
    json(StatusCode::OK, settings_document(&state))
}

/// `PUT /api/system/settings`
pub async fn settings_put(State(state): State<Arc<AppState>>, body: Body) -> Response {
    if let Err(e) = state.node_settings.require_loaded() {
        return json(
            StatusCode::INTERNAL_SERVER_ERROR,
            serde_json::json!({ "error": e }),
        );
    }
    let request: UpdateRequest = match super::zfs::read_json(body).await {
        Ok(request) => request,
        Err(response) => return response,
    };
    match crate::server::buddy::apply_receive_setting(
        &state,
        request.buddy.receive_enabled,
        &request.buddy.receive_dataset,
        None,
    )
    .await
    {
        Ok(_) => json(StatusCode::OK, settings_document(&state)),
        Err((status, message)) => json(status, serde_json::json!({ "error": message })),
    }
}
