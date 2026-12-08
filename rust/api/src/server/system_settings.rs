//! API-owned node settings endpoints (D1 / `GET|PUT /api/system/settings`).
//!
//! Admin-only through the owner router and audited by the audit middleware like
//! every other unsafe `/api` request. The body never carries a host path: the
//! operator picks a ZFS dataset, the agent validates it (exists, mounted,
//! unencrypted) and hands it to the API user, and this handler maps the agent's
//! mountpoint onto the fixed read-write pools mount.
//!
//! The SMART self-test section (FR-DHK-07) is flat: `enabled`, the weekly and
//! monthly `runAt` values, and the standby/scrub guards. It is validated here
//! (a bad `runAt` is a 400) and written through the node-settings store.

use axum::body::Body;
use axum::extract::State;
use axum::http::StatusCode;
use axum::response::Response;
use serde::Deserialize;
use std::sync::Arc;

use crate::json;
use crate::node_settings::SmartSelfTestSettings;
use crate::state::AppState;

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct UpdateRequest {
    // A partial update: each section is optional, so the UPS/settings packages
    // can add their own sections without changing this envelope. An absent
    // section is left untouched.
    #[serde(default)]
    buddy: Option<BuddyUpdate>,
    #[serde(default, rename = "smartSelfTests")]
    smart_selftests: Option<SmartSelfTestUpdate>,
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
struct SmartSelfTestUpdate {
    enabled: bool,
    short_run_at: String,
    long_run_at: String,
    #[serde(default = "default_true")]
    skip_standby: bool,
    #[serde(default = "default_true")]
    skip_during_scrub: bool,
}

fn default_true() -> bool {
    true
}

/// The settings response. Paths are server-resolved and included for display;
/// only `receiveEnabled` and `receiveDataset` are declarative (and exported).
fn settings_document(state: &AppState) -> serde_json::Value {
    let buddy = state.node_settings.buddy();
    let smart = state.node_settings.smart_selftests();
    let disks = state.smart_selftests.list();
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
        "smartSelfTests": {
            "enabled": smart.enabled,
            "shortRunAt": smart.short_run_at,
            "longRunAt": smart.long_run_at,
            "skipStandby": smart.skip_standby,
            "skipDuringScrub": smart.skip_during_scrub,
            "disks": disks,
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
    // Validate/normalize every section BEFORE persisting any, so a 400 on one
    // section leaves the other unchanged.
    let smart = match request.smart_selftests {
        Some(smart) => {
            let settings = SmartSelfTestSettings {
                enabled: smart.enabled,
                short_run_at: smart.short_run_at,
                long_run_at: smart.long_run_at,
                skip_standby: smart.skip_standby,
                skip_during_scrub: smart.skip_during_scrub,
            };
            match settings.normalize() {
                Ok(settings) => Some(settings),
                Err(e) => return json(StatusCode::BAD_REQUEST, serde_json::json!({ "error": e })),
            }
        }
        None => None,
    };
    // Buddy receive needs an agent round-trip, so it is applied after the pure
    // SMART validation; a bad SMART body never reaches this point.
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
    if let Some(settings) = smart {
        if let Err(e) = state.node_settings.update_smart_selftests(settings) {
            return json(StatusCode::BAD_REQUEST, serde_json::json!({ "error": e }));
        }
    }
    json(StatusCode::OK, settings_document(&state))
}
