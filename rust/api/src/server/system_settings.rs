//! API-owned node settings endpoints (D1 / `GET|PUT /api/system/settings`) and
//! the disaster-recovery config-backup surface (FR-CFG-08).
//!
//! Admin-only through the owner router and audited by the audit middleware like
//! every other unsafe `/api` request. The body never carries a host path: the
//! operator picks a ZFS dataset, the agent validates it (exists, mounted,
//! unencrypted) and hands it to the API user, and this handler maps the agent's
//! mountpoint onto the fixed read-write pools mount.
//!
//! DR routes:
//! - `POST /api/system/dr/backup` — run every configured target now;
//! - `GET /api/system/dr/backups` — list remote config backups (no plaintext);
//! - `POST /api/system/dr/restore` — fetch + unseal one and feed the existing
//!   config import dry-run/apply flow;
//! - `PUT /api/system/dr/ack` — mark an escrow-checklist item acknowledged.
//!
//! Every route validates the whole request before persisting a section (or
//! reading a Secret), so a rejected request changes nothing.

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
    /// Additive: an older client sends only `buddy`.
    #[serde(default)]
    buddy: Option<BuddyUpdate>,
    /// Additive: the disaster-recovery schedule/targets.
    #[serde(default)]
    dr: Option<DrUpdate>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct BuddyUpdate {
    #[serde(default)]
    receive_enabled: bool,
    #[serde(default)]
    receive_dataset: String,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct DrUpdate {
    #[serde(default)]
    enabled: bool,
    #[serde(default)]
    cloud_destinations: Vec<String>,
    #[serde(default)]
    buddy_receivers: Vec<String>,
    #[serde(default)]
    cadence: crate::schedule::Cadence,
    #[serde(default)]
    run_at: String,
    #[serde(default)]
    keep: Option<usize>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct AckRequest {
    item: String,
    #[serde(default)]
    acknowledged: bool,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct RestoreRequest {
    target: String,
    #[serde(default)]
    chain: String,
    /// `true` applies the unsealed document; the default is a dry run.
    #[serde(default)]
    apply: bool,
    /// Required with `apply: true`, mirroring `/api/system/config/import`.
    #[serde(default)]
    confirm: String,
}

/// The settings response. Paths are server-resolved and included for display;
/// only the declarative values are exported (`FR-CFG-07`/`FR-CFG-08`).
fn settings_document(state: &AppState) -> serde_json::Value {
    let buddy = state.node_settings.buddy();
    let dr = state.node_settings.dr();
    let escrow: Vec<serde_json::Value> = crate::dr::ESCROW_ITEMS
        .iter()
        .map(|(id, label)| {
            serde_json::json!({
                "id": id,
                "label": label,
                "acknowledgedAt": dr.acknowledged.get(*id),
            })
        })
        .collect();
    serde_json::json!({
        "schemaVersion": crate::node_settings::SCHEMA_VERSION,
        "buddy": {
            "receiveEnabled": buddy.receive_enabled,
            "receiveDataset": buddy.receive_dataset,
            "receivePath": buddy.receive_path,
            "configured": state.buddy.is_configured(),
            "poolHostRoot": state.node_settings.host_root(),
            "poolsMount": state.node_settings.mount_root(),
        },
        "dr": {
            "enabled": dr.enabled,
            "cloudDestinations": dr.cloud_destinations,
            "buddyReceivers": dr.buddy_receivers,
            "targets": dr.targets(),
            "cadence": dr.cadence,
            "runAt": dr.run_at,
            "keep": dr.keep,
            "lastRun": dr.last_run,
            "lastResult": dr.last_result,
            "lastError": dr.last_error,
            "lastTargets": dr.last_targets,
            "lastManual": dr.last_manual,
            "nextRun": dr.next_run,
            "escrow": escrow,
            "warnings": crate::dr::warnings(state, &dr),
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

    // Validate every section before persisting any of them, so a 400 or 503
    // changes nothing.
    let dr = match request.dr {
        Some(update) => {
            let current = state.node_settings.dr();
            let dr = crate::node_settings::DrSettings {
                enabled: update.enabled,
                cloud_destinations: update.cloud_destinations,
                buddy_receivers: update.buddy_receivers,
                cadence: update.cadence,
                run_at: if update.run_at.trim().is_empty() {
                    current.run_at
                } else {
                    update.run_at
                },
                keep: update.keep.unwrap_or(current.keep),
                // Run state and acknowledgements are not client-writable.
                ..current
            };
            if let Err(e) = crate::dr::validate_settings(&state, &dr) {
                return json(StatusCode::BAD_REQUEST, serde_json::json!({ "error": e }));
            }
            Some(dr)
        }
        None => None,
    };

    if let Some(buddy) = request.buddy {
        if let Err((status, message)) = crate::server::buddy::apply_receive_setting(
            &state,
            buddy.receive_enabled,
            &buddy.receive_dataset,
            None,
        )
        .await
        {
            return json(status, serde_json::json!({ "error": message }));
        }
    }

    if let Some(dr) = dr {
        if let Err(e) = state.node_settings.update_dr(dr) {
            return json(
                StatusCode::INTERNAL_SERVER_ERROR,
                serde_json::json!({ "error": e }),
            );
        }
    }

    json(StatusCode::OK, settings_document(&state))
}

/// `POST /api/system/dr/backup` — run the configured targets now.
pub async fn dr_backup_now(State(state): State<Arc<AppState>>) -> Response {
    if let Err(e) = state.node_settings.require_loaded() {
        return json(
            StatusCode::INTERNAL_SERVER_ERROR,
            serde_json::json!({ "error": e }),
        );
    }
    let now = chrono::Utc::now();
    // Manual runs bypass the schedule slot; a disabled schedule is a clear 409.
    let outcomes = match crate::dr::run_manual(&state, now).await {
        Ok(outcomes) => outcomes,
        Err(e) => return json(StatusCode::CONFLICT, serde_json::json!({ "error": e })),
    };
    let failed = outcomes.values().any(|v| v != "ok");
    let status = if failed {
        StatusCode::BAD_GATEWAY
    } else {
        StatusCode::OK
    };
    let failing: Vec<&String> = outcomes
        .iter()
        .filter(|(_, v)| *v != "ok")
        .map(|(k, _)| k)
        .collect();
    let error = if failed {
        format!(
            "failed targets: {}",
            failing
                .iter()
                .map(|s| s.as_str())
                .collect::<Vec<_>>()
                .join(", ")
        )
    } else {
        String::new()
    };
    json(
        status,
        serde_json::json!({
            "result": if failed { "failed" } else { "ok" },
            "error": error,
            "targets": outcomes,
            "settings": settings_document(&state)["dr"],
        }),
    )
}

/// `GET /api/system/dr/backups` — list remote config backups.
pub async fn dr_backups_get(State(state): State<Arc<AppState>>) -> Response {
    if let Err(e) = state.node_settings.require_loaded() {
        return json(
            StatusCode::INTERNAL_SERVER_ERROR,
            serde_json::json!({ "error": e }),
        );
    }
    let dr = state.node_settings.dr();
    match crate::dr::list_remote(&state, &dr).await {
        Ok(backups) => json(StatusCode::OK, serde_json::json!({ "backups": backups })),
        Err(e) => json(StatusCode::BAD_GATEWAY, serde_json::json!({ "error": e })),
    }
}

/// `POST /api/system/dr/restore` — unseal a remote config backup and feed the
/// config import dry-run/apply flow.
pub async fn dr_restore_post(State(state): State<Arc<AppState>>, body: Body) -> Response {
    if let Err(e) = state.node_settings.require_loaded() {
        return json(
            StatusCode::INTERNAL_SERVER_ERROR,
            serde_json::json!({ "error": e }),
        );
    }
    let request: RestoreRequest = match super::zfs::read_json(body).await {
        Ok(request) => request,
        Err(response) => return response,
    };
    if request.apply && request.confirm.trim() != "apply" {
        return json(
            StatusCode::BAD_REQUEST,
            serde_json::json!({ "error": "apply requires the explicit confirmation confirm=apply" }),
        );
    }
    let dr = state.node_settings.dr();
    let target = match crate::dr::parse_targets(&dr) {
        Ok(targets) => targets
            .into_iter()
            .find(|target| target.key() == request.target),
        Err(e) => {
            return json(StatusCode::CONFLICT, serde_json::json!({ "error": e }));
        }
    };
    let Some(target) = target else {
        return json(
            StatusCode::NOT_FOUND,
            serde_json::json!({ "error": format!("{} is not a configured DR target", request.target) }),
        );
    };
    let plaintext = match crate::dr::fetch_remote(&state, &dr, &target, &request.chain).await {
        Ok(plaintext) => plaintext,
        Err(e) => return json(StatusCode::BAD_GATEWAY, serde_json::json!({ "error": e })),
    };
    let query = crate::server::config_import::ImportQuery {
        apply: Some(if request.apply { "true" } else { "false" }.to_string()),
        confirm: if request.apply {
            "apply".to_string()
        } else {
            String::new()
        },
    };
    crate::server::config_import::import_bytes(&state, &query, &plaintext).await
}

/// `PUT /api/system/dr/ack` — mark an escrow-checklist item acknowledged.
pub async fn dr_ack_put(State(state): State<Arc<AppState>>, body: Body) -> Response {
    if let Err(e) = state.node_settings.require_loaded() {
        return json(
            StatusCode::INTERNAL_SERVER_ERROR,
            serde_json::json!({ "error": e }),
        );
    }
    let request: AckRequest = match super::zfs::read_json(body).await {
        Ok(request) => request,
        Err(response) => return response,
    };
    if !crate::dr::ESCROW_ITEMS
        .iter()
        .any(|(id, _)| *id == request.item)
    {
        return json(
            StatusCode::BAD_REQUEST,
            serde_json::json!({ "error": format!("unknown escrow item {:?}", request.item) }),
        );
    }
    if let Err(e) = state
        .node_settings
        .set_dr_acknowledged(&request.item, request.acknowledged)
    {
        return json(
            StatusCode::INTERNAL_SERVER_ERROR,
            serde_json::json!({ "error": e }),
        );
    }
    json(
        StatusCode::OK,
        serde_json::json!({ "dr": settings_document(&state)["dr"] }),
    )
}
