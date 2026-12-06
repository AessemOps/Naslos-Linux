//! API-owned node settings endpoints (D1 / `GET|PUT /api/system/settings`)
//! and the UPS test-connection probe (FR-UPS-02).
//!
//! Admin-only through the owner router and audited by the audit middleware like
//! every other unsafe `/api` request. The request body never carries a host
//! path: for Buddy the operator picks a ZFS dataset and the agent validates it;
//! for UPS the operator picks a network target and the API tests it. UPS
//! credentials are write-only and land in the `naslos-ups-credentials` Secret,
//! never in the settings JSON and never in the config export.

use axum::body::Body;
use axum::extract::State;
use axum::http::StatusCode;
use axum::response::Response;
use serde::Deserialize;
use std::sync::Arc;

use crate::json;
use crate::state::AppState;

/// The settings response. Paths are server-resolved and included for display;
/// only `receiveEnabled` and `receiveDataset` are declarative (and exported).
fn settings_document(state: &AppState) -> serde_json::Value {
    let buddy = state.node_settings.buddy();
    let ups = state.node_settings.ups();
    let status = state.ups.status();
    // F1: the seeded 0.7.79 receive path sits under a share, so the receiver is
    // refused and stays 503. Surface the reason so the UI can explain it and
    // ask for another dataset instead of looking like a broken upgrade.
    let receive_refusal = crate::server::buddy_refusal::receive_refusal(state, &buddy);
    serde_json::json!({
        "schemaVersion": crate::node_settings::SCHEMA_VERSION,
        "buddy": {
            "receiveEnabled": buddy.receive_enabled,
            "receiveDataset": buddy.receive_dataset,
            "receivePath": buddy.receive_path,
            "receiveHostPath": buddy.receive_host_path,
            "configured": state.buddy.is_configured(),
            "receiveRefusedReason": receive_refusal,
            "poolHostRoot": state.node_settings.host_root(),
            "poolsMount": state.node_settings.mount_root(),
        },
        "ups": {
            "enabled": ups.enabled,
            "host": ups.host,
            "port": ups.port,
            "upsName": ups.ups_name,
            "credentialsSet": ups.credentials_set,
            "shutdownTrigger": ups.shutdown_trigger,
            "batteryPercent": ups.battery_percent,
            "onBatterySeconds": ups.on_battery_seconds,
            "gracefulVmTimeoutSeconds": ups.graceful_vm_timeout_seconds,
            "status": status.view(),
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

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct UpdateRequest {
    #[serde(default)]
    buddy: Option<BuddyUpdate>,
    #[serde(default)]
    ups: Option<UpsUpdate>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct BuddyUpdate {
    #[serde(default)]
    receive_enabled: bool,
    #[serde(default)]
    receive_dataset: String,
}

/// The declarative UPS fields. Credentials are a separate, write-only body so
/// they never round-trip through a settings read.
#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct UpsUpdate {
    #[serde(default)]
    enabled: bool,
    #[serde(default)]
    host: String,
    #[serde(default = "default_port")]
    port: u16,
    #[serde(default)]
    ups_name: String,
    #[serde(default)]
    shutdown_trigger: crate::node_settings::ShutdownTrigger,
    #[serde(default = "default_battery")]
    battery_percent: u8,
    #[serde(default = "default_on_battery")]
    on_battery_seconds: u64,
    #[serde(default = "default_vm_timeout")]
    graceful_vm_timeout_seconds: u64,
    /// `None` keeps the current Secret, `Some("")` clears it, `Some(v)` writes
    /// it. It is never echoed back.
    #[serde(default)]
    username: Option<String>,
    #[serde(default)]
    password: Option<String>,
}

fn default_port() -> u16 {
    3493
}
fn default_battery() -> u8 {
    20
}
fn default_on_battery() -> u64 {
    300
}
fn default_vm_timeout() -> u64 {
    120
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
    if request.buddy.is_none() && request.ups.is_none() {
        return json(
            StatusCode::BAD_REQUEST,
            serde_json::json!({ "error": "expected a buddy or ups section" }),
        );
    }
    if let Some(buddy) = &request.buddy {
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
    if let Some(update) = request.ups {
        if let Err(response) = apply_ups(&state, update).await {
            return response;
        }
    }
    json(StatusCode::OK, settings_document(&state))
}

/// Persist the UPS section and (when supplied) rotate the credential Secret.
#[allow(clippy::result_large_err)]
async fn apply_ups(state: &AppState, update: UpsUpdate) -> Result<(), Response> {
    let mut settings = state.node_settings.ups();
    settings.enabled = update.enabled;
    settings.host = update.host;
    settings.port = if update.port == 0 {
        default_port()
    } else {
        update.port
    };
    settings.ups_name = update.ups_name;
    settings.shutdown_trigger = update.shutdown_trigger;
    settings.battery_percent = update.battery_percent;
    settings.on_battery_seconds = update.on_battery_seconds;
    settings.graceful_vm_timeout_seconds = update.graceful_vm_timeout_seconds;

    // Credentials: write the Secret before the settings so the stored flag is
    // truthful. A supplied-but-empty password clears the Secret.
    match (update.username.as_deref(), update.password.as_deref()) {
        (None, None) => {}
        (Some(""), _) | (_, Some("")) => {
            settings.credentials_set = false;
            if let Err(message) = write_credentials(state, "", "").await {
                return Err(json(
                    StatusCode::BAD_GATEWAY,
                    serde_json::json!({ "error": message }),
                ));
            }
        }
        (user, pass) => {
            let username = user.unwrap_or_default();
            let password = pass.unwrap_or_default();
            if username.is_empty() || password.is_empty() {
                return Err(json(
                    StatusCode::BAD_REQUEST,
                    serde_json::json!({
                        "error": "both username and password are required to set UPS credentials"
                    }),
                ));
            }
            if let Err(message) = write_credentials(state, username, password).await {
                return Err(json(
                    StatusCode::BAD_GATEWAY,
                    serde_json::json!({ "error": message }),
                ));
            }
            settings.credentials_set = true;
        }
    }

    if let Err(e) = state.node_settings.update_ups(settings) {
        let status = if e.contains("required") || e.contains("must be") {
            StatusCode::BAD_REQUEST
        } else {
            StatusCode::INTERNAL_SERVER_ERROR
        };
        return Err(json(status, serde_json::json!({ "error": e })));
    }
    state
        .ups
        .sync_settings(state.node_settings.ups(), state.node_settings.generation());
    Ok(())
}

/// Write the UPS credential Secret through the Kubernetes client.
async fn write_credentials(state: &AppState, username: &str, password: &str) -> Result<(), String> {
    let Some(kube) = state.kube.as_ref() else {
        return Err("the Kubernetes client is unavailable; cannot store UPS credentials".into());
    };
    let namespace = std::env::var("NASLOS_NAMESPACE").unwrap_or_else(|_| "naslos".to_string());
    let mut data = std::collections::HashMap::new();
    data.insert("username".to_string(), username.to_string());
    data.insert("password".to_string(), password.to_string());
    kube.write_secret(
        &namespace,
        crate::node_settings::UPS_CREDENTIALS_SECRET,
        &data,
    )
    .await
}

/// Read the UPS credential Secret's username/password for a poll or a test.
/// Returns `("", "")` when the Secret is absent.
pub async fn read_credentials(state: &AppState) -> Result<(String, String), String> {
    // Read-only NUT variables need no login: skip the Secret round trip (a
    // `kubectl` exec) on every poll when none was ever set.
    if !state.node_settings.ups().credentials_set {
        return Ok((String::new(), String::new()));
    }
    let Some(kube) = state.kube.as_ref() else {
        return Ok((String::new(), String::new()));
    };
    let namespace = std::env::var("NASLOS_NAMESPACE").unwrap_or_else(|_| "naslos".to_string());
    let Some(secret) = kube
        .get_json(
            "secret",
            crate::node_settings::UPS_CREDENTIALS_SECRET,
            &namespace,
        )
        .await?
    else {
        return Ok((String::new(), String::new()));
    };
    let decode = |key: &str| -> Result<String, String> {
        let Some(encoded) = secret
            .get("data")
            .and_then(|d| d.get(key))
            .and_then(|v| v.as_str())
        else {
            return Ok(String::new());
        };
        use base64::Engine as _;
        let bytes = base64::engine::general_purpose::STANDARD
            .decode(encoded)
            .map_err(|_| format!("the UPS credential Secret field {key} is not valid base64"))?;
        String::from_utf8(bytes)
            .map_err(|_| format!("the UPS credential Secret field {key} is not valid UTF-8"))
    };
    Ok((decode("username")?, decode("password")?))
}

/// `POST /api/system/ups/test` — connect to the configured NUT server and read
/// its variables. Does not change any setting.
pub async fn ups_test(State(state): State<Arc<AppState>>) -> Response {
    let settings = state.node_settings.ups();
    if settings.host.is_empty() || settings.ups_name.is_empty() {
        return json(
            StatusCode::BAD_REQUEST,
            serde_json::json!({ "error": "set a UPS host and name before testing" }),
        );
    }
    let (username, password) = match read_credentials(&state).await {
        Ok(pair) => pair,
        Err(message) => {
            state.ups.record_error(&message);
            return json(
                StatusCode::BAD_GATEWAY,
                serde_json::json!({ "error": message }),
            );
        }
    };
    let target = crate::ups::NutTarget::from_settings(&settings, &username, &password);
    match crate::ups::fetch_reading(&target, crate::ups::NUT_TIMEOUT).await {
        Ok(reading) => {
            state.ups.record_reading(&reading);
            json(
                StatusCode::OK,
                serde_json::json!({
                    "connected": true,
                    "status": reading.summary(),
                    "batteryPercent": reading.battery_percent,
                    "runtimeSeconds": reading.runtime_seconds,
                    "onBattery": reading.on_battery(),
                    "lowBattery": reading.low_battery(),
                }),
            )
        }
        Err(e) => {
            state.ups.record_error(&e.0);
            json(StatusCode::BAD_GATEWAY, serde_json::json!({ "error": e.0 }))
        }
    }
}

/// `GET /api/system/ups/status` — the secret-free live status for the
/// dashboard card. Returns the same shape nested under `ups.status` on the
/// settings read, so the card and the settings panel stay consistent.
pub async fn ups_status(State(state): State<Arc<AppState>>) -> Response {
    json(StatusCode::OK, state.ups.status().view())
}

#[cfg(test)]
mod tests {
    use super::settings_document;

    #[test]
    fn settings_document_carries_ups_fields_without_secrets() {
        let state = crate::state::AppState::for_test("test-secret");
        let document = settings_document(&state);
        assert_eq!(document["ups"]["port"], 3493);
        assert_eq!(document["ups"]["batteryPercent"], 20);
        assert_eq!(document["ups"]["credentialsSet"], false);
        let text = document.to_string();
        assert!(!text.contains("password"), "{text}");
        assert!(!text.contains("username"), "{text}");
    }
}
