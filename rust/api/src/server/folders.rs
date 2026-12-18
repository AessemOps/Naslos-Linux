//! Easy-mode Folders (FR-EASY-05…07).
//!
//! A folder is a composed object: one ZFS dataset, one SMB share rooted at the
//! dataset mountpoint (optionally flagged for Time Machine), one ACL preset
//! from the existing allow-list, and an optional daily snapshot schedule
//! ("Keep versions"). Creating one orchestrates the existing dataset, share,
//! ACL and storage-schedule handlers in order; every step after the first
//! records what this request created so a failure rolls back only those
//! resources in reverse order.

use crate::agent::Dataset;
use crate::audit::Pending;
use crate::json;
use crate::server::storage_schedules::{ScheduleKind, StorageSchedule};
use crate::server::{share_acl, shares, storage_schedules, zfs};
use crate::shares::acl::AclPreset;
use crate::shares::{clean_path, validate_share_name, Share};
use crate::state::AppState;
use axum::body::Body;
use axum::extract::{Path, Query, State};
use axum::http::StatusCode;
use axum::response::Response;
use serde::Deserialize;
use serde_json::{json, Value};
use std::collections::HashMap;
use std::sync::Arc;

const DEFAULT_KEEP_VERSIONS: usize = 7;
const MAX_KEEP_VERSIONS: usize = 365;
const KEEP_VERSIONS_RUN_AT: &str = "02:00";

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct CreateFolderBody {
    #[serde(default)]
    name: String,
    #[serde(default)]
    pool: String,
    #[serde(default)]
    preset: String,
    #[serde(default)]
    time_machine: bool,
    #[serde(default)]
    keep_versions: bool,
    #[serde(default)]
    keep: Option<usize>,
}

/// One folder as listed by `GET /api/folders`.
#[derive(Debug, serde::Serialize)]
#[serde(rename_all = "camelCase")]
struct FolderView {
    /// The share name, which is also the folder name used for typed deletion.
    name: String,
    dataset: String,
    pool: String,
    path: String,
    used: String,
    avail: String,
    share: Share,
    time_machine: bool,
    keep_versions: bool,
    schedule: Option<StorageSchedule>,
}

struct Failure {
    status: StatusCode,
    message: String,
}

fn bad_request(message: impl Into<String>) -> Response {
    json(StatusCode::BAD_REQUEST, json!({ "error": message.into() }))
}

#[allow(clippy::result_large_err)]
async fn into_result(resp: Response) -> Result<Value, Failure> {
    let status = resp.status();
    let bytes = axum::body::to_bytes(resp.into_body(), 1 << 20)
        .await
        .map_err(|e| Failure {
            status: StatusCode::INTERNAL_SERVER_ERROR,
            message: format!("reading the response body: {e}"),
        })?;
    let value: Value = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
    if status.is_success() {
        Ok(value)
    } else {
        let message = value
            .get("error")
            .and_then(Value::as_str)
            .map(str::to_string)
            .unwrap_or_else(|| format!("HTTP {}", status.as_u16()));
        Err(Failure { status, message })
    }
}

/// The share record associated with a dataset as a folder: one rooted exactly
/// at the dataset mountpoint. Shares pointed at subfolders are advanced share
/// configurations and do not classify the dataset as a folder.
fn folder_share_for(dataset: &Dataset, shares: &[Share]) -> Option<Share> {
    let mountpoint = clean_path(dataset.mountpoint.trim());
    if mountpoint.is_empty() || mountpoint == "." || mountpoint == "/" {
        return None;
    }
    let mut matches: Vec<Share> = shares
        .iter()
        .filter(|share| clean_path(&share.path) == mountpoint)
        .cloned()
        .collect();
    matches.sort_by(|a, b| a.name.cmp(&b.name));
    matches.into_iter().next()
}

fn snapshot_schedule_for(dataset: &str, schedules: &[StorageSchedule]) -> Option<StorageSchedule> {
    schedules
        .iter()
        .find(|schedule| {
            matches!(schedule.kind, ScheduleKind::Snapshot) && schedule.target == dataset
        })
        .cloned()
}

fn folder_view(dataset: &Dataset, share: Share, schedules: &[StorageSchedule]) -> FolderView {
    let schedule = snapshot_schedule_for(&dataset.name, schedules);
    let pool = dataset
        .name
        .split('/')
        .next()
        .unwrap_or_default()
        .to_string();
    FolderView {
        name: share.name.clone(),
        dataset: dataset.name.clone(),
        pool,
        path: share.path.clone(),
        used: dataset.used.clone(),
        avail: dataset.avail.clone(),
        time_machine: share.time_machine,
        share,
        keep_versions: schedule.is_some(),
        schedule,
    }
}

/// `GET /api/folders` — datasets with a share rooted at their mountpoint are
/// folders; every other dataset is returned as an advanced item.
pub async fn folders_get(State(state): State<Arc<AppState>>) -> Response {
    if let Err(e) = state.shares.lock().unwrap().require_loaded() {
        return json(StatusCode::SERVICE_UNAVAILABLE, json!({ "error": e }));
    }
    let Some(client) = state.agent.clone() else {
        return json(
            StatusCode::BAD_GATEWAY,
            json!({ "error": "agent client not configured" }),
        );
    };
    let datasets = match client.list_datasets().await {
        Ok(datasets) => datasets,
        Err(e) => return zfs::write_agent_error(&e),
    };
    let shares = state.shares.lock().unwrap().list();
    let schedules = state.storage_schedules.list();

    let mut datasets = datasets;
    datasets.sort_by(|a, b| a.name.cmp(&b.name));
    let mut folders = Vec::new();
    let mut advanced = Vec::new();
    for dataset in datasets {
        if let Some(share) = folder_share_for(&dataset, &shares) {
            folders.push(folder_view(&dataset, share, &schedules));
        } else {
            advanced.push(dataset);
        }
    }
    json(
        StatusCode::OK,
        json!({ "folders": folders, "advanced": advanced }),
    )
}

fn share_body(share: &Share) -> Value {
    json!({
        "name": share.name,
        "path": share.path,
        "protocol": share.protocol.as_str(),
        "description": share.description,
        "readOnly": share.read_only,
        "browseable": share.browseable,
        "allowedHosts": share.allowed_hosts,
        "validUsers": share.valid_users,
        "validGroups": share.valid_groups,
        "timeMachine": share.time_machine,
        "noRootSquash": share.no_root_squash,
        "shadowCopies": share.shadow_copies,
        "audit": share.audit,
        "enabled": share.enabled,
    })
}

async fn record_rollback_failure(
    state: &AppState,
    folder: &str,
    step: &str,
    status: StatusCode,
    cause: &str,
    rolled_back: &[String],
    left_behind: &[Value],
) {
    let params = json!({
        "folder": folder,
        "failedStep": step,
        "status": status.as_u16(),
        "cause": cause,
        "rolledBack": rolled_back,
        "leftBehind": left_behind,
    });
    let pending = Pending::system(
        "folders",
        "folders.rollback.failed",
        Some(folder.to_string()),
        params,
    );
    if let Err(e) = state
        .audit
        .record_once_async(&pending, status.as_u16())
        .await
    {
        state.audit.mark_degraded(&e);
        tracing::error!(error = %e, "failed to record the folder rollback failure in the audit log");
    }
}

fn describe_left_behind(left_behind: &[Value]) -> String {
    left_behind
        .iter()
        .map(|entry| {
            format!(
                "{} {} ({})",
                entry
                    .get("kind")
                    .and_then(Value::as_str)
                    .unwrap_or("resource"),
                entry.get("name").and_then(Value::as_str).unwrap_or(""),
                entry
                    .get("error")
                    .and_then(Value::as_str)
                    .unwrap_or("unknown error")
            )
        })
        .collect::<Vec<_>>()
        .join(", ")
}

/// Roll back only what this create request made, in reverse order: schedule,
/// share, dataset. The ACL has no standalone resource (it lives on the newly
/// created dataset root), so destroying the dataset removes it too.
async fn rollback_create(
    state: &Arc<AppState>,
    folder: &str,
    step: &str,
    failure: Failure,
    dataset: Option<&str>,
    share: Option<&str>,
    schedule: Option<&str>,
) -> Response {
    let mut rolled_back = Vec::new();
    let mut left_behind = Vec::new();

    if let Some(id) = schedule {
        let query = HashMap::from([("id".to_string(), id.to_string())]);
        let resp = storage_schedules::schedules_delete(State(state.clone()), Query(query)).await;
        match into_result(resp).await {
            Ok(_) => rolled_back.push(format!("schedule {id}")),
            Err(e) => {
                left_behind.push(json!({ "kind": "schedule", "name": id, "error": e.message }))
            }
        }
    }
    if let Some(name) = share {
        let resp = shares::share_detail_delete(State(state.clone()), Path(name.to_string())).await;
        match into_result(resp).await {
            Ok(_) => rolled_back.push(format!("share {name}")),
            Err(e) => {
                left_behind.push(json!({ "kind": "share", "name": name, "error": e.message }))
            }
        }
    }
    if let Some(name) = dataset {
        // Non-recursive: the dataset was created empty by this request, so a
        // child that appeared meanwhile was not created here and must not be
        // destroyed with it.
        let query = HashMap::from([
            ("name".to_string(), name.to_string()),
            ("confirm".to_string(), name.to_string()),
        ]);
        let resp = zfs::datasets_delete(State(state.clone()), Query(query)).await;
        match into_result(resp).await {
            Ok(_) => rolled_back.push(format!("dataset {name}")),
            Err(e) => {
                left_behind.push(json!({ "kind": "dataset", "name": name, "error": e.message }))
            }
        }
    }

    if !left_behind.is_empty() {
        record_rollback_failure(
            state,
            folder,
            step,
            failure.status,
            &failure.message,
            &rolled_back,
            &left_behind,
        )
        .await;
    }

    let mut message = format!("folder creation failed at {step}: {}", failure.message);
    if !rolled_back.is_empty() {
        message.push_str(&format!("; rolled back {}", rolled_back.join(", ")));
    }
    if !left_behind.is_empty() {
        message.push_str(&format!(
            "; rollback failed and left behind: {}",
            describe_left_behind(&left_behind)
        ));
    }
    json(
        failure.status,
        json!({
            "error": message,
            "failedStep": step,
            "cause": failure.message,
            "rolledBack": rolled_back,
            "leftBehind": left_behind,
        }),
    )
}

/// `POST /api/folders` — create the dataset, share, ACL preset and optional
/// keep-versions snapshot schedule transactionally.
pub async fn folders_post(State(state): State<Arc<AppState>>, body: Body) -> Response {
    let req: CreateFolderBody = match zfs::read_json(body).await {
        Ok(req) => req,
        Err(resp) => return resp,
    };
    if let Err(e) = validate_share_name(&req.name) {
        return bad_request(e);
    }
    if let Err(e) = zfs::validate_dataset_name(&req.name) {
        return bad_request(e);
    }
    if !zfs::is_valid_pool_name(&req.pool) {
        return bad_request(format!("invalid pool name {:?}", req.pool));
    }
    let preset: AclPreset = match req.preset.trim().parse() {
        Ok(preset) => preset,
        Err(e) => return bad_request(e.to_string()),
    };
    let keep = req.keep.unwrap_or(DEFAULT_KEEP_VERSIONS);
    if req.keep_versions && (keep == 0 || keep > MAX_KEEP_VERSIONS) {
        return bad_request(format!("keep must be between 1 and {MAX_KEEP_VERSIONS}"));
    }
    if !req.keep_versions && req.keep.is_some() {
        return bad_request("keep is only valid when keepVersions is true");
    }

    // Preflight before touching anything: the pool must exist, the target
    // dataset and share must not already exist, and the path must not already
    // be served. This guarantees a rollback can only ever delete resources
    // this request created.
    if let Err(resp) = zfs::require_pool(&state, &req.pool).await {
        return resp;
    }
    let Some(client) = state.agent.clone() else {
        return json(
            StatusCode::BAD_GATEWAY,
            json!({ "error": "agent client not configured" }),
        );
    };
    if let Err(e) = state.shares.lock().unwrap().require_loaded() {
        return json(StatusCode::SERVICE_UNAVAILABLE, json!({ "error": e }));
    }
    let datasets = match client.list_datasets().await {
        Ok(datasets) => datasets,
        Err(e) => return zfs::write_agent_error(&e),
    };
    let full = format!("{}/{}", req.pool, req.name);
    if datasets.iter().any(|d| d.name == full) {
        return json(
            StatusCode::CONFLICT,
            json!({ "error": format!("dataset {full} already exists") }),
        );
    }
    let zfs_base = state
        .shares
        .lock()
        .unwrap()
        .zfs_base()
        .trim_end_matches('/')
        .to_string();
    let path = format!("{zfs_base}/{full}");
    {
        let shares = state.shares.lock().unwrap();
        for share in shares.list() {
            if share.name == req.name {
                return json(
                    StatusCode::CONFLICT,
                    json!({ "error": format!("share {:?} already exists", req.name) }),
                );
            }
            if clean_path(&share.path) == clean_path(&path) {
                return json(
                    StatusCode::CONFLICT,
                    json!({
                        "error": format!(
                            "path {path} is already served by share {:?}",
                            share.name
                        )
                    }),
                );
            }
        }
    }

    // 1. Dataset.
    let dataset_body = json!({
        "pool": req.pool,
        "name": req.name,
        "options": {},
    });
    let dataset_resp =
        zfs::datasets_post(State(state.clone()), Body::from(dataset_body.to_string())).await;
    if let Err(failure) = into_result(dataset_resp).await {
        return rollback_create(&state, &req.name, "dataset", failure, None, None, None).await;
    }

    // 2. SMB share rooted at the new dataset.
    let share_req_body = json!({
        "name": req.name,
        "path": path,
        "protocol": "smb",
        "browseable": true,
        "enabled": true,
        "timeMachine": req.time_machine,
    });
    let share_resp =
        shares::shares_post(State(state.clone()), Body::from(share_req_body.to_string())).await;
    if let Err(failure) = into_result(share_resp).await {
        return rollback_create(&state, &req.name, "share", failure, Some(&full), None, None).await;
    }

    // 3. ACL preset through the existing share ACL handler and its guards.
    let acl_body = json!({ "preset": preset.as_str(), "inherit": true });
    let acl_resp = share_acl::share_acl_put(
        State(state.clone()),
        Path(req.name.clone()),
        Body::from(acl_body.to_string()),
    )
    .await;
    if let Err(failure) = into_result(acl_resp).await {
        return rollback_create(
            &state,
            &req.name,
            "acl",
            failure,
            Some(&full),
            Some(&req.name),
            None,
        )
        .await;
    }

    // 4. Optional keep-versions snapshot schedule.
    let mut schedule_id: Option<String> = None;
    if req.keep_versions {
        let schedule_body = json!({
            "kind": "snapshot",
            "target": full,
            "cadence": "daily",
            "runAt": KEEP_VERSIONS_RUN_AT,
            "keep": keep,
            "enabled": true,
        });
        let schedule_resp = storage_schedules::schedules_post(
            State(state.clone()),
            Body::from(schedule_body.to_string()),
        )
        .await;
        match into_result(schedule_resp).await {
            Ok(value) => {
                let id = value
                    .get("schedule")
                    .and_then(|s| s.get("id"))
                    .and_then(Value::as_str)
                    .map(str::to_string);
                match id {
                    Some(id) if !id.is_empty() => schedule_id = Some(id),
                    _ => {
                        let failure = Failure {
                            status: StatusCode::INTERNAL_SERVER_ERROR,
                            message: "the schedule response did not include an id".to_string(),
                        };
                        return rollback_create(
                            &state,
                            &req.name,
                            "schedule",
                            failure,
                            Some(&full),
                            Some(&req.name),
                            None,
                        )
                        .await;
                    }
                }
            }
            Err(failure) => {
                return rollback_create(
                    &state,
                    &req.name,
                    "schedule",
                    failure,
                    Some(&full),
                    Some(&req.name),
                    None,
                )
                .await;
            }
        }
    }

    let share = state.shares.lock().unwrap().get(&req.name).ok();
    let schedule = schedule_id
        .as_deref()
        .and_then(|id| state.storage_schedules.get(id));
    let created = {
        let datasets = client.list_datasets().await.ok().unwrap_or_default();
        datasets.into_iter().find(|d| d.name == full)
    };
    let folder = match (created, share) {
        (Some(dataset), Some(share)) => Some(folder_view(
            &dataset,
            share,
            &schedule.clone().into_iter().collect::<Vec<_>>(),
        )),
        _ => None,
    };
    json(
        StatusCode::CREATED,
        json!({
            "status": "folder created",
            "name": req.name,
            "dataset": full,
            "path": path,
            "preset": preset.as_str(),
            "timeMachine": req.time_machine,
            "keepVersions": req.keep_versions,
            "schedule": schedule,
            "folder": folder,
        }),
    )
}

fn restore_schedules(state: &AppState, schedules: &[StorageSchedule]) -> Vec<Value> {
    let mut left_behind = Vec::new();
    for schedule in schedules {
        if let Err(e) = state.storage_schedules.put(schedule.clone()) {
            left_behind.push(json!({
                "kind": "schedule",
                "name": schedule.id,
                "error": e,
            }));
        }
    }
    left_behind
}

/// `DELETE /api/folders/{name}?confirm=<folder name>` — typed confirmation,
/// share-delete guards and dataset-destroy guards (with this folder's own share
/// excluded from the preflight, since it is removed as part of the delete).
pub async fn folder_delete(
    State(state): State<Arc<AppState>>,
    Path(name): Path<String>,
    Query(query): Query<HashMap<String, String>>,
) -> Response {
    if let Err(e) = validate_share_name(&name) {
        return bad_request(e);
    }
    if query.get("confirm").map(String::as_str) != Some(name.as_str()) {
        return bad_request(
            "deleting a folder requires confirm=<folder name>; its data and snapshots are irrecoverable",
        );
    }
    if let Err(e) = state.shares.lock().unwrap().require_loaded() {
        return json(StatusCode::SERVICE_UNAVAILABLE, json!({ "error": e }));
    }
    let share = match state.shares.lock().unwrap().get(&name) {
        Ok(share) => share,
        Err(e) => return json(StatusCode::NOT_FOUND, json!({ "error": e })),
    };
    let Some(client) = state.agent.clone() else {
        return json(
            StatusCode::BAD_GATEWAY,
            json!({ "error": "agent client not configured" }),
        );
    };
    let datasets = match client.list_datasets().await {
        Ok(datasets) => datasets,
        Err(e) => return zfs::write_agent_error(&e),
    };
    let share_path = clean_path(&share.path);
    let Some(target) = datasets
        .iter()
        .find(|dataset| clean_path(&dataset.mountpoint) == share_path)
        .cloned()
    else {
        return json(
            StatusCode::CONFLICT,
            json!({
                "error": format!(
                    "share {name:?} at {} does not point at a dataset root, so it is not a managed folder",
                    share.path
                )
            }),
        );
    };
    let dataset = target.name.clone();
    if let Err(e) = zfs::validate_dataset_path(&dataset) {
        return bad_request(e);
    }
    if let Err((status, message)) =
        zfs::require_destroy_unblocked_excluding_share(&state, &dataset, &datasets, Some(&name))
    {
        return json(status, json!({ "error": message }));
    }

    // Remove the folder's snapshot schedule(s) first, restoring them if the
    // delete fails later so the folder is never left half-removed.
    let schedules: Vec<StorageSchedule> = state
        .storage_schedules
        .list()
        .into_iter()
        .filter(|schedule| {
            matches!(schedule.kind, ScheduleKind::Snapshot) && schedule.target == dataset
        })
        .collect();
    let mut removed_ids: Vec<String> = Vec::new();
    for schedule in &schedules {
        if let Err(e) = state.storage_schedules.remove(&schedule.id) {
            let mut message = format!(
                "folder delete failed removing snapshot schedule {}: {e}",
                schedule.id
            );
            let left_behind = restore_schedules(&state, &schedules);
            if !left_behind.is_empty() {
                message.push_str(&format!(
                    "; could not restore: {}",
                    describe_left_behind(&left_behind)
                ));
                record_rollback_failure(
                    &state,
                    &name,
                    "schedule",
                    StatusCode::INTERNAL_SERVER_ERROR,
                    &message,
                    &[],
                    &left_behind,
                )
                .await;
            }
            return json(
                StatusCode::INTERNAL_SERVER_ERROR,
                json!({ "error": message, "leftBehind": left_behind }),
            );
        }
        removed_ids.push(schedule.id.clone());
    }

    let share_resp = shares::share_detail_delete(State(state.clone()), Path(name.clone())).await;
    if let Err(failure) = into_result(share_resp).await {
        let left_behind = restore_schedules(&state, &schedules);
        if !left_behind.is_empty() {
            record_rollback_failure(
                &state,
                &name,
                "share",
                failure.status,
                &failure.message,
                &[],
                &left_behind,
            )
            .await;
        }
        let mut message = format!(
            "folder delete failed removing share {name:?}: {}",
            failure.message
        );
        if !left_behind.is_empty() {
            message.push_str(&format!(
                "; could not restore: {}",
                describe_left_behind(&left_behind)
            ));
        }
        return json(
            failure.status,
            json!({
                "error": message,
                "failedStep": "share",
                "cause": failure.message,
                "leftBehind": left_behind,
            }),
        );
    }

    // Recursive destroy covers the folder's own snapshots (Keep versions) and
    // child datasets, after the same guards checked above.
    let destroy_query = HashMap::from([
        ("name".to_string(), dataset.clone()),
        ("recursive".to_string(), "true".to_string()),
        ("confirm".to_string(), dataset.clone()),
    ]);
    let destroy_resp = zfs::datasets_delete(State(state.clone()), Query(destroy_query)).await;
    match into_result(destroy_resp).await {
        Ok(_) => json(
            StatusCode::OK,
            json!({
                "status": "folder deleted",
                "name": name,
                "dataset": dataset,
                "deletedSchedules": removed_ids,
            }),
        ),
        Err(failure) => {
            let mut rolled_back = Vec::new();
            let mut left_behind = Vec::new();
            let restore_share = shares::shares_post(
                State(state.clone()),
                Body::from(share_body(&share).to_string()),
            )
            .await;
            match into_result(restore_share).await {
                Ok(_) => rolled_back.push(format!("share {name}")),
                Err(e) => left_behind.push(json!({
                    "kind": "share",
                    "name": name,
                    "error": e.message,
                })),
            }
            let schedule_left = restore_schedules(&state, &schedules);
            if schedule_left.is_empty() {
                for id in &removed_ids {
                    rolled_back.push(format!("schedule {id}"));
                }
            } else {
                left_behind.extend(schedule_left);
            }
            if !left_behind.is_empty() {
                record_rollback_failure(
                    &state,
                    &name,
                    "destroy",
                    failure.status,
                    &failure.message,
                    &rolled_back,
                    &left_behind,
                )
                .await;
            }
            let mut message = format!(
                "folder delete failed destroying dataset {dataset}: {}",
                failure.message
            );
            if !rolled_back.is_empty() {
                message.push_str(&format!("; restored {}", rolled_back.join(", ")));
            }
            if !left_behind.is_empty() {
                message.push_str(&format!(
                    "; rollback failed and left behind: {}",
                    describe_left_behind(&left_behind)
                ));
            }
            json(
                failure.status,
                json!({
                    "error": message,
                    "failedStep": "destroy",
                    "cause": failure.message,
                    "rolledBack": rolled_back,
                    "leftBehind": left_behind,
                }),
            )
        }
    }
}
