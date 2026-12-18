//! First-run setup state endpoints (FR-EASY-01/02).
//!
//! `GET /api/setup/state` is readable by every authenticated user so the shell
//! can redirect an admin and tell a non-admin that setup is in progress. The
//! writes are admin-only through the owner router and audited by the normal
//! audit middleware: record a step as done/skipped, mark setup complete (also
//! the wizard's "Skip setup"), and re-open the wizard from Settings.
//!
//! The destructive storage step itself belongs to E2/E3; this module only owns
//! the persisted state every step reads and writes.

use axum::body::Body;
use axum::extract::{Path, State};
use axum::http::StatusCode;
use axum::response::Response;
use serde::Deserialize;
use std::sync::Arc;

use crate::json;
use crate::node_settings::StepStatus;
use crate::state::AppState;

fn setup_document(state: &AppState) -> serde_json::Value {
    serde_json::to_value(state.node_settings.setup()).unwrap_or_default()
}

/// `GET /api/setup/state` (baseline: any authenticated user).
pub async fn setup_state_get(State(state): State<Arc<AppState>>) -> Response {
    if let Err(e) = state.node_settings.require_loaded() {
        return json(
            StatusCode::INTERNAL_SERVER_ERROR,
            serde_json::json!({ "error": e }),
        );
    }
    json(StatusCode::OK, setup_document(&state))
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct StepBody {
    status: StepStatus,
}

/// `PUT /api/setup/steps/{step}` — record a step's done/skipped state.
pub async fn setup_step_put(
    State(state): State<Arc<AppState>>,
    Path(step): Path<String>,
    body: Body,
) -> Response {
    if let Err(e) = state.node_settings.require_loaded() {
        return json(
            StatusCode::INTERNAL_SERVER_ERROR,
            serde_json::json!({ "error": e }),
        );
    }
    let request: StepBody = match super::zfs::read_json(body).await {
        Ok(request) => request,
        Err(response) => return response,
    };
    if let Err(e) = crate::node_settings::validate_step_name(&step) {
        return json(StatusCode::BAD_REQUEST, serde_json::json!({ "error": e }));
    }
    match state.node_settings.mark_setup_step(&step, request.status) {
        Ok(setup) => json(
            StatusCode::OK,
            serde_json::to_value(setup).unwrap_or_default(),
        ),
        Err(e) => json(
            StatusCode::INTERNAL_SERVER_ERROR,
            serde_json::json!({ "error": e }),
        ),
    }
}

/// `POST /api/setup/complete` — finish (or skip) the first-run wizard.
pub async fn setup_complete_post(State(state): State<Arc<AppState>>) -> Response {
    if let Err(e) = state.node_settings.require_loaded() {
        return json(
            StatusCode::INTERNAL_SERVER_ERROR,
            serde_json::json!({ "error": e }),
        );
    }
    match state.node_settings.complete_setup() {
        Ok(setup) => json(
            StatusCode::OK,
            serde_json::to_value(setup).unwrap_or_default(),
        ),
        Err(e) => json(
            StatusCode::INTERNAL_SERVER_ERROR,
            serde_json::json!({ "error": e }),
        ),
    }
}

/// `POST /api/setup/rerun` — re-open the wizard from Settings.
pub async fn setup_rerun_post(State(state): State<Arc<AppState>>) -> Response {
    if let Err(e) = state.node_settings.require_loaded() {
        return json(
            StatusCode::INTERNAL_SERVER_ERROR,
            serde_json::json!({ "error": e }),
        );
    }
    match state.node_settings.rerun_setup() {
        Ok(setup) => json(
            StatusCode::OK,
            serde_json::to_value(setup).unwrap_or_default(),
        ),
        Err(e) => json(
            StatusCode::INTERNAL_SERVER_ERROR,
            serde_json::json!({ "error": e }),
        ),
    }
}
