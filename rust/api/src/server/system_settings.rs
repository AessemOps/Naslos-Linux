//! API-owned node settings endpoints (D1 / `GET|PUT /api/system/settings`)
//! and the UPS test-connection probe (FR-UPS-02).
//!
//! Admin-only through the owner router and audited by the audit middleware like
//! every other unsafe `/api` request. The request body never carries a host
//! path: for Buddy the operator picks a ZFS dataset and the agent validates it;
//! for UPS the operator picks a network target and the API tests it. UPS
//! credentials are write-only and land in the `naslos-ups-credentials` Secret,
//! never in the settings JSON and never in the config export.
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
use crate::node_settings::{ShareLinksSettings, SmartSelfTestSettings};
use crate::state::AppState;

/// The settings response. Paths are server-resolved and included for display;
/// only `receiveEnabled` and `receiveDataset` are declarative (and exported).
fn settings_document(state: &AppState) -> serde_json::Value {
    let buddy = state.node_settings.buddy();
    let ups = state.node_settings.ups();
    let smart = state.node_settings.smart_selftests();
    let dr = state.node_settings.dr();
    let setup = state.node_settings.setup();
    let server = state.node_settings.server();
    let remote_access = state.node_settings.remote_access();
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
    let disks = state.smart_selftests.list();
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
        },
        "smartSelfTests": {
            "enabled": smart.enabled,
            "shortRunAt": smart.short_run_at,
            "longRunAt": smart.long_run_at,
            "skipStandby": smart.skip_standby,
            "skipDuringScrub": smart.skip_during_scrub,
            "disks": disks,
        },
        "setup": setup,
        "server": {
            "displayName": server.display_name,
            "timezone": server.timezone,
        },
        "remoteAccess": {
            "enabled": remote_access.enabled,
            "managementUrl": remote_access.management_url,
            "lastApply": remote_access.last_apply,
        },
        "shareLinks": crate::server::share_links::settings_view(state),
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

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct UpdateRequest {
    // A partial update: each section is optional, so a body can carry Buddy,
    // UPS and SMART together or any subset; an absent section is untouched.
    #[serde(default)]
    buddy: Option<BuddyUpdate>,
    #[serde(default)]
    ups: Option<UpsUpdate>,
    #[serde(default, rename = "smartSelfTests")]
    smart_selftests: Option<SmartSelfTestUpdate>,
    #[serde(default)]
    dr: Option<DrUpdate>,
    #[serde(default)]
    server: Option<ServerUpdate>,
    #[serde(default, rename = "shareLinks")]
    share_links: Option<ShareLinksUpdate>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct ShareLinksUpdate {
    #[serde(default)]
    enabled: Option<bool>,
    #[serde(default)]
    public_reach: Option<bool>,
    #[serde(default)]
    max_expiry_days: Option<u32>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct ServerUpdate {
    #[serde(default)]
    display_name: Option<String>,
    #[serde(default)]
    timezone: Option<String>,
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
    #[serde(default = "default_skip_guard")]
    skip_standby: bool,
    #[serde(default = "default_skip_guard")]
    skip_during_scrub: bool,
}

fn default_skip_guard() -> bool {
    true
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
    if request.buddy.is_none()
        && request.ups.is_none()
        && request.smart_selftests.is_none()
        && request.dr.is_none()
        && request.server.is_none()
        && request.share_links.is_none()
    {
        return json(
            StatusCode::BAD_REQUEST,
            serde_json::json!({ "error": "expected a buddy, ups, smartSelfTests, dr, server or shareLinks section" }),
        );
    }
    // Validate/normalize the server display name/timezone before any section
    // is applied, so a bad value never lets a combined body change Buddy.
    let prepared_server = match request.server {
        Some(update) => {
            let current = state.node_settings.server();
            let candidate = crate::node_settings::ServerSettings {
                display_name: update.display_name.unwrap_or(current.display_name),
                timezone: update.timezone.unwrap_or(current.timezone),
            };
            match candidate.normalize() {
                Ok(server) => Some(server),
                Err(e) => return json(StatusCode::BAD_REQUEST, serde_json::json!({ "error": e })),
            }
        }
        None => None,
    };
    // Validate the share-link section before persisting any section. Public
    // reach requires a managed domain with public app records and no installed
    // app using the reserved `share` host label (FR-LINK-02/03).
    let prepared_share_links = match request.share_links {
        Some(update) => {
            let current = state.node_settings.share_links();
            let enabled = update.enabled.unwrap_or(current.enabled);
            // Turning the feature off always withdraws public reach too,
            // even when the body only sends `enabled: false`; an explicit
            // `publicReach: true` with `enabled: false` is a validation error.
            let public_reach = if enabled {
                update.public_reach.unwrap_or(current.public_reach)
            } else {
                update.public_reach == Some(true)
            };
            let candidate = ShareLinksSettings {
                enabled,
                public_reach,
                max_expiry_days: update.max_expiry_days.unwrap_or(current.max_expiry_days),
            };
            let candidate = match candidate.normalize() {
                Ok(settings) => settings,
                Err(e) => return json(StatusCode::BAD_REQUEST, serde_json::json!({ "error": e })),
            };
            if candidate.public_reach {
                if let Some(app) = crate::server::share_links::share_label_app(&state) {
                    return json(
                        StatusCode::CONFLICT,
                        serde_json::json!({
                            "error": format!("public reach cannot be enabled: installed app {app:?} uses the reserved share host label")
                        }),
                    );
                }
                if crate::server::share_links::select_public_share_domain(&state.domains.list())
                    .is_none()
                {
                    return json(
                        StatusCode::BAD_REQUEST,
                        serde_json::json!({
                            "error": "public reach requires a managed domain with public app records enabled (appRecordsDdnsEntry)"
                        }),
                    );
                }
            }
            Some(candidate)
        }
        None => None,
    };
    // Validate the DR section before persisting any section, so a 400 (or a
    // 409 from a rejected target) changes nothing. The route never reads a
    // cloud Secret; `validate_settings` only checks the shape and target ids.
    let prepared_dr = match request.dr {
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
    // Validate/normalize every section BEFORE persisting any, so a 400 on one
    // section leaves the others unchanged (a bad `runAt` never reaches Buddy).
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
    // Validate every supplied section before applying any of them, so a
    // combined body that fails validation changes nothing (not just the UPS
    // part). Buddy's own dataset validation needs the agent, so it still runs
    // in `apply_receive_setting`; its cheap shape check is here.
    let prepared_ups = match request.ups {
        Some(update) => match prepare_ups(&state, update) {
            Ok(prepared) => Some(prepared),
            Err(response) => return response,
        },
        None => None,
    };
    if let Some(buddy) = &request.buddy {
        if buddy.receive_enabled && buddy.receive_dataset.trim().is_empty() {
            return json(
                StatusCode::BAD_REQUEST,
                serde_json::json!({
                    "error": "receiveDataset is required when receive is enabled"
                }),
            );
        }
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
    if let Some(prepared) = prepared_ups {
        if let Err(response) = apply_ups(&state, prepared).await {
            return response;
        }
    }
    if let Some(settings) = smart {
        if let Err(e) = state.node_settings.update_smart_selftests(settings) {
            return json(StatusCode::BAD_REQUEST, serde_json::json!({ "error": e }));
        }
    }
    if let Some(dr) = prepared_dr {
        if let Err(e) = state.node_settings.update_dr(dr) {
            return json(
                StatusCode::INTERNAL_SERVER_ERROR,
                serde_json::json!({ "error": e }),
            );
        }
    }
    if let Some(server) = prepared_server {
        if let Err(e) = state.node_settings.update_server(server) {
            return json(
                StatusCode::INTERNAL_SERVER_ERROR,
                serde_json::json!({ "error": e }),
            );
        }
    }
    let share_links_changed = prepared_share_links.is_some();
    if let Some(settings) = prepared_share_links {
        if let Err(e) = state.node_settings.update_share_links(settings) {
            return json(
                StatusCode::INTERNAL_SERVER_ERROR,
                serde_json::json!({ "error": e }),
            );
        }
    }
    if share_links_changed {
        if let Err(e) = crate::server::share_links::reconcile_public_reach(&state).await {
            return json(
                StatusCode::BAD_GATEWAY,
                serde_json::json!({
                    "error": format!("share links settings were saved, but public reach reconcile failed: {e}")
                }),
            );
        }
    }
    json(StatusCode::OK, settings_document(&state))
}

/// A validated UPS update: the merged candidate section plus the classified
/// credential change. Validation happens here, before the Buddy section is
/// applied, so a rejected combined body leaves everything untouched.
struct PreparedUps {
    settings: crate::node_settings::UpsSettings,
    /// `None` keeps the Secret, `Some(None)` clears it, `Some(Some((u, p)))`
    /// rotates it.
    credential_change: Option<Option<(String, String)>>,
}

#[allow(clippy::result_large_err)]
fn prepare_ups(state: &AppState, update: UpsUpdate) -> Result<PreparedUps, Response> {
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

    // Classify the credentials request and check it before anything is
    // written. `None` keeps the current Secret, `Some((u, p))` rotates it, and
    // an explicit empty password clears it.
    let credential_change = match (update.username.as_deref(), update.password.as_deref()) {
        (None, None) => None,
        (Some(""), _) | (_, Some("")) => Some(None),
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
            // Reject control characters before they reach the NUT stream.
            if username
                .chars()
                .any(|c| c.is_whitespace() || c.is_control())
                || password.chars().any(char::is_control)
            {
                return Err(json(
                    StatusCode::BAD_REQUEST,
                    serde_json::json!({
                        "error": "the UPS username must be a single word and the password must not contain control characters"
                    }),
                ));
            }
            Some(Some((username.to_string(), password.to_string())))
        }
    };

    if let Err(e) = state.node_settings.validate_ups(settings.clone()) {
        return Err(json(
            StatusCode::BAD_REQUEST,
            serde_json::json!({ "error": e.0 }),
        ));
    }
    Ok(PreparedUps {
        settings,
        credential_change,
    })
}

/// Persist an already-validated UPS section and (when supplied) rotate the
/// credential Secret.
///
/// Order matters: `prepare_ups` validated the candidate *first* so a rejected
/// PUT changes nothing, then the Secret is written, then the section is
/// persisted with the credential flag reflecting the Secret that was actually
/// written. That keeps `credentials_set` truthful even if the Kubernetes write
/// fails.
#[allow(clippy::result_large_err)]
async fn apply_ups(state: &Arc<AppState>, prepared: PreparedUps) -> Result<(), Response> {
    let PreparedUps {
        mut settings,
        credential_change,
    } = prepared;

    // Apply the credential change. `credentials_set` follows the write: a
    // failed Secret write leaves the flag unchanged and the request fails.
    match credential_change {
        None => {}
        Some(None) => {
            if let Err(message) = delete_credentials(state).await {
                return Err(json(
                    StatusCode::BAD_GATEWAY,
                    serde_json::json!({ "error": message }),
                ));
            }
            settings.credentials_set = false;
        }
        Some(Some((username, password))) => {
            if let Err(message) = write_credentials(state, &username, &password).await {
                return Err(json(
                    StatusCode::BAD_GATEWAY,
                    serde_json::json!({ "error": message }),
                ));
            }
            settings.credentials_set = true;
        }
    }

    if let Err(e) = state.node_settings.update_ups(settings) {
        return Err(json(
            StatusCode::CONFLICT,
            serde_json::json!({ "error": e }),
        ));
    }
    let restore = state.ups.sync_settings(state.node_settings.ups());
    for action in restore {
        crate::ups_runtime::execute(state, action).await;
    }
    Ok(())
}

/// The namespace holding the UPS credential Secret. It must be the dataset
/// key-custody namespace (the chart's `datasetEncryption.keysNamespace`, default
/// `naslos-keys`), the only namespace where `naslos-api` holds Secret RBAC. The
/// API has no Secret write access in the `naslos` namespace.
fn ups_secret_namespace() -> String {
    crate::dataset_encryption::keys_namespace()
}

/// Write the UPS credential Secret through the Kubernetes client.
async fn write_credentials(state: &AppState, username: &str, password: &str) -> Result<(), String> {
    let Some(kube) = state.kube.as_ref() else {
        return Err("the Kubernetes client is unavailable; cannot store UPS credentials".into());
    };
    let namespace = ups_secret_namespace();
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

/// Remove the UPS credential Secret (ignoring an already-absent one).
async fn delete_credentials(state: &AppState) -> Result<(), String> {
    let Some(kube) = state.kube.as_ref() else {
        return Err("the Kubernetes client is unavailable; cannot clear UPS credentials".into());
    };
    kube.delete(
        "secret",
        crate::node_settings::UPS_CREDENTIALS_SECRET,
        &ups_secret_namespace(),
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
    let namespace = ups_secret_namespace();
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

/// An unsaved probe body for the Test button. Every field is optional so an
/// empty body still tests the persisted target.
#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct TestRequest {
    #[serde(default)]
    host: Option<String>,
    #[serde(default)]
    port: Option<u16>,
    #[serde(default)]
    ups_name: Option<String>,
    #[serde(default)]
    username: Option<String>,
    #[serde(default)]
    password: Option<String>,
}

/// `POST /api/system/ups/test` — connect to a NUT server and read its
/// variables. With a JSON body it probes the **form** values (validated with
/// the same `normalize` as a save) so Test works before saving; with an empty
/// body it probes the persisted settings. A probe never changes a setting and
/// never drives the policy machine.
pub async fn ups_test(State(state): State<Arc<AppState>>, body: Body) -> Response {
    let raw = match axum::body::to_bytes(body, 64 * 1024).await {
        Ok(bytes) => bytes,
        Err(_) => {
            return json(
                StatusCode::PAYLOAD_TOO_LARGE,
                serde_json::json!({ "error": "test request body is too large" }),
            )
        }
    };
    let request: TestRequest = if raw.iter().all(u8::is_ascii_whitespace) {
        TestRequest::default()
    } else {
        match serde_json::from_slice(&raw) {
            Ok(request) => request,
            Err(e) => {
                return json(
                    StatusCode::BAD_REQUEST,
                    serde_json::json!({ "error": format!("invalid test request: {e}") }),
                )
            }
        }
    };

    let persisted = state.node_settings.ups();
    let probing_form = request.host.is_some()
        || request.port.is_some()
        || request.ups_name.is_some()
        || request.username.is_some()
        || request.password.is_some();

    // Build the candidate from the form where supplied, else the persisted
    // settings, and validate it exactly as a save would.
    let mut candidate = persisted.clone();
    if let Some(host) = request.host {
        candidate.host = host;
    }
    if let Some(port) = request.port {
        candidate.port = if port == 0 { default_port() } else { port };
    }
    if let Some(name) = request.ups_name {
        candidate.ups_name = name;
    }
    // A probe must be able to test a target before it is enabled, so it always
    // validates the connection fields.
    candidate.enabled = true;
    let candidate = match state.node_settings.validate_ups(candidate) {
        Ok(candidate) => candidate,
        Err(e) => return json(StatusCode::BAD_REQUEST, serde_json::json!({ "error": e.0 })),
    };

    // Credentials: the form pair wins; otherwise the stored Secret.
    let (username, password) = match (request.username, request.password) {
        (Some(user), Some(pass)) => {
            if user.chars().any(|c| c.is_whitespace() || c.is_control())
                || pass.chars().any(char::is_control)
            {
                return json(
                    StatusCode::BAD_REQUEST,
                    serde_json::json!({
                        "error": "the UPS username must be a single word and the password must not contain control characters"
                    }),
                );
            }
            (user, pass)
        }
        (None, None) => match read_credentials(&state).await {
            Ok(pair) => pair,
            Err(message) => {
                return json(
                    StatusCode::BAD_GATEWAY,
                    serde_json::json!({ "error": message }),
                )
            }
        },
        _ => {
            return json(
                StatusCode::BAD_REQUEST,
                serde_json::json!({
                    "error": "supply both username and password, or neither"
                }),
            )
        }
    };

    let target = crate::ups::NutTarget::from_settings(&candidate, &username, &password);
    match crate::ups::fetch_reading(&target, crate::ups::NUT_TIMEOUT).await {
        Ok(reading) => {
            // Only a probe of the *persisted* target updates the live status;
            // probing unsaved values must not overwrite the dashboard.
            if !probing_form {
                state.ups.record_reading(&reading);
            }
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
            if !probing_form {
                state.ups.record_error(&e.0);
            }
            json(StatusCode::BAD_GATEWAY, serde_json::json!({ "error": e.0 }))
        }
    }
}

/// `POST /api/system/ups/cancel` — abort a live shutdown (FR-UPS-04). An admin
/// must always be able to stop a false-trigger shutdown before the node powers
/// off; this runs the same restore path a power-return cancel does.
pub async fn ups_cancel(State(state): State<Arc<AppState>>) -> Response {
    if !state.ups.shutting_down() {
        return json(
            StatusCode::CONFLICT,
            serde_json::json!({ "error": "no UPS shutdown is in progress" }),
        );
    }
    let actions = state.ups.cancel();
    for action in actions {
        crate::ups_runtime::execute(&state, action).await;
    }
    json(
        StatusCode::OK,
        serde_json::json!({ "status": "shutdown cancelled" }),
    )
}

/// `GET /api/system/ups/status` — the secret-free live status for the
/// dashboard card. Returns the same shape nested under `ups.status` on the
/// settings read, so the card and the settings panel stay consistent.
pub async fn ups_status(State(state): State<Arc<AppState>>) -> Response {
    json(StatusCode::OK, state.ups.status().view())
}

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

#[cfg(test)]
mod tests {
    use super::{settings_document, ups_secret_namespace};

    #[test]
    fn ups_credentials_use_the_dataset_keys_namespace() {
        assert_eq!(
            ups_secret_namespace(),
            crate::dataset_encryption::keys_namespace(),
            "UPS credentials must use the same namespace as dataset keys (naslos-api has no Secret RBAC in naslos)"
        );
        assert_ne!(ups_secret_namespace(), "naslos");
    }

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
        // Both master's SMART section and this branch's UPS section survive.
        assert_eq!(document["smartSelfTests"]["enabled"], true);
    }
}
