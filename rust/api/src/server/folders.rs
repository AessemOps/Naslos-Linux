//! Easy-mode Folders (FR-EASY-05…08).
//!
//! A folder is a composed object: one ZFS dataset, one enabled/browseable SMB
//! share rooted at the dataset mountpoint (optionally flagged for Time
//! Machine), one ACL preset from the existing allow-list, and an optional
//! daily snapshot schedule ("Keep versions"). Creating one orchestrates the
//! existing dataset, share, ACL and storage-schedule handlers in order and
//! serialises the whole sequence under one per-folder lock; failures roll back
//! only what this request created, bound to the captured dataset GUID and share
//! identity.

use crate::agent::{AgentError, Dataset};
use crate::audit::Pending;
use crate::json;
use crate::server::storage_schedules::{ScheduleKind, StorageSchedule};
use crate::server::zfs::DestroyDatasetOptions;
use crate::server::{share_acl, shares, storage_schedules, zfs};
use crate::shares::acl::AclPreset;
use crate::shares::{clean_path, validate_share_name, Protocol, Share};
use crate::state::AppState;
use axum::body::Body;
use axum::extract::{Path, Query, State};
use axum::http::StatusCode;
use axum::response::Response;
use serde::Deserialize;
use serde_json::{json, Value};
use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex as StdMutex, OnceLock};

const DEFAULT_KEEP_VERSIONS: usize = 7;
const MAX_KEEP_VERSIONS: usize = 365;
const KEEP_VERSIONS_RUN_AT: &str = "02:00";

static FOLDER_LOCKS: OnceLock<StdMutex<HashMap<String, Arc<tokio::sync::Mutex<()>>>>> =
    OnceLock::new();

/// Serialize one folder's whole create/delete sequence under a single lock
/// keyed by the folder (share) name, so two creates or a create/delete race
/// cannot interleave their preflight, mutation and rollback steps.
async fn lock_folder(name: &str) -> tokio::sync::OwnedMutexGuard<()> {
    let lock = {
        let locks = FOLDER_LOCKS.get_or_init(|| StdMutex::new(HashMap::new()));
        let mut locks = locks.lock().unwrap();
        locks
            .entry(name.to_string())
            .or_insert_with(|| Arc::new(tokio::sync::Mutex::new(())))
            .clone()
    };
    lock.lock_owned().await
}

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

/// Identity of the dataset this request created, captured right after the
/// create so rollback can refuse to destroy a replacement with a new GUID.
#[derive(Debug, Clone)]
struct CreatedDataset {
    name: String,
    guid: String,
}

impl CreatedDataset {
    fn from_dataset(dataset: &Dataset) -> Self {
        Self {
            name: dataset.name.clone(),
            guid: dataset.guid.clone(),
        }
    }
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

fn agent_failure(err: &AgentError) -> Failure {
    let status = if err.status != 0 {
        StatusCode::from_u16(err.status).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR)
    } else {
        StatusCode::BAD_GATEWAY
    };
    let message = if err.status != 0 {
        err.message.clone()
    } else {
        err.to_string()
    };
    Failure { status, message }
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

/// E4 folder classification: an enabled, browseable SMB share rooted exactly
/// at the dataset mountpoint. NFS/disabled/non-browseable shares are advanced.
fn folder_share_eligible(share: &Share) -> bool {
    share.protocol == Protocol::Smb && share.enabled && share.browseable
}

fn folder_share_for(dataset: &Dataset, shares: &[Share]) -> Option<Share> {
    let mountpoint = clean_path(dataset.mountpoint.trim());
    if mountpoint.is_empty() || mountpoint == "." || mountpoint == "/" {
        return None;
    }
    let mut matches: Vec<Share> = shares
        .iter()
        .filter(|share| folder_share_eligible(share) && clean_path(&share.path) == mountpoint)
        .cloned()
        .collect();
    matches.sort_by(|a, b| a.name.cmp(&b.name));
    matches.into_iter().next()
}

/// The folder's Keep-versions schedule: an ENABLED exact-target snapshot
/// schedule. Disabled schedules do not count; if several exist (legacy store),
/// prefer the lexicographically first enabled one.
fn snapshot_schedule_for(dataset: &str, schedules: &[StorageSchedule]) -> Option<StorageSchedule> {
    schedules
        .iter()
        .filter(|schedule| {
            schedule.enabled
                && matches!(schedule.kind, ScheduleKind::Snapshot)
                && schedule.target == dataset
        })
        .min_by(|a, b| a.id.cmp(&b.id))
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

/// `GET /api/folders` — datasets with an enabled, browseable SMB share rooted
/// at their mountpoint are folders; every other dataset is an advanced item.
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
        "encryptRequired": share.encrypt_required,
        "recycleBin": share.recycle_bin,
        "enabled": share.enabled,
    })
}

#[allow(clippy::too_many_arguments)]
async fn record_rollback_event(
    state: &AppState,
    folder: &str,
    step: &str,
    status: StatusCode,
    cause: &str,
    rolled_back: &[String],
    left_behind: &[Value],
    not_restored: &[Value],
) {
    let mut params = json!({
        "folder": folder,
        "failedStep": step,
        "status": status.as_u16(),
        "cause": cause,
        "rolledBack": rolled_back,
        "leftBehind": left_behind,
    });
    if !not_restored.is_empty() {
        params["notRestored"] = json!(not_restored);
    }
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

#[allow(clippy::too_many_arguments)]
async fn record_rollback_failure(
    state: &AppState,
    folder: &str,
    step: &str,
    status: StatusCode,
    cause: &str,
    rolled_back: &[String],
    left_behind: &[Value],
) {
    record_rollback_event(
        state,
        folder,
        step,
        status,
        cause,
        rolled_back,
        left_behind,
        &[],
    )
    .await;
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

/// Remove schedules targeting a dataset that were not present before a create
/// step, used when a created schedule's response did not include a usable id.
fn remove_unknown_created_schedules(
    state: &AppState,
    target: &str,
    preexisting: &HashSet<String>,
) -> (Vec<String>, Vec<Value>) {
    let mut rolled_back = Vec::new();
    let mut left_behind = Vec::new();
    let created: Vec<StorageSchedule> = state
        .storage_schedules
        .list()
        .into_iter()
        .filter(|schedule| schedule.target == target && !preexisting.contains(&schedule.id))
        .collect();
    for schedule in created {
        match state.storage_schedules.remove(&schedule.id) {
            Ok(()) => rolled_back.push(format!("schedule {}", schedule.id)),
            Err(e) if e.contains("not found") => {}
            Err(e) => left_behind.push(json!({
                "kind": "schedule",
                "name": schedule.id,
                "error": e,
            })),
        }
    }
    (rolled_back, left_behind)
}

/// Roll back only what this create request made, in reverse order: schedule,
/// share, dataset. The ACL lives on the newly created dataset root, so
/// destroying the dataset removes it too. Dataset rollback is bound to the
/// captured GUID and aborted if the share rollback failed; the share rollback
/// is bound to the captured share identity.
#[allow(clippy::too_many_arguments)]
async fn rollback_create(
    state: &Arc<AppState>,
    folder: &str,
    step: &str,
    failure: Failure,
    dataset: Option<&CreatedDataset>,
    share: Option<&Share>,
    schedule: Option<&StorageSchedule>,
    mut extra_rolled_back: Vec<String>,
    mut extra_left_behind: Vec<Value>,
) -> Response {
    let mut rolled_back = Vec::new();
    rolled_back.append(&mut extra_rolled_back);
    let mut left_behind = Vec::new();
    left_behind.append(&mut extra_left_behind);

    if let Some(sched) = schedule {
        match state.storage_schedules.remove(&sched.id) {
            Ok(()) => rolled_back.push(format!("schedule {}", sched.id)),
            Err(e) if e.contains("not found") => {
                rolled_back.push(format!("schedule {} (already absent)", sched.id))
            }
            Err(e) => left_behind.push(json!({
                "kind": "schedule",
                "name": sched.id,
                "error": e,
            })),
        }
    }
    let mut share_rollback_failed = false;
    if let Some(created_share) = share {
        match shares::delete_share_if_unchanged(state, created_share).await {
            Ok(()) => rolled_back.push(format!("share {}", created_share.name)),
            Err(e) if e.kind == shares::ShareDeleteFailureKind::Missing => {
                rolled_back.push(format!("share {} (already absent)", created_share.name));
            }
            Err(e) => {
                left_behind.push(json!({
                    "kind": "share",
                    "name": created_share.name,
                    "error": e.message,
                }));
                share_rollback_failed = true;
            }
        }
    }
    if let Some(created_dataset) = dataset {
        if share_rollback_failed {
            left_behind.push(json!({
                "kind": "dataset",
                "name": created_dataset.name,
                "error": "dataset rollback aborted because the share rollback failed",
            }));
        } else if created_dataset.guid.is_empty() {
            left_behind.push(json!({
                "kind": "dataset",
                "name": created_dataset.name,
                "error": "dataset GUID could not be captured; refusing to destroy it",
            }));
        } else {
            let destroy = zfs::destroy_dataset_internal(
                state,
                &created_dataset.name,
                DestroyDatasetOptions {
                    recursive: false,
                    expected_guid: Some(&created_dataset.guid),
                    exclude_share: None,
                },
            )
            .await;
            match destroy {
                Ok(_) => rolled_back.push(format!("dataset {}", created_dataset.name)),
                Err((_, message)) => left_behind.push(json!({
                    "kind": "dataset",
                    "name": created_dataset.name,
                    "error": message,
                })),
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

/// `POST /api/folders` — create the dataset, root ownership, share, ACL preset
/// and optional keep-versions snapshot schedule transactionally.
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
    if req.name == "vms" {
        return json(
            StatusCode::CONFLICT,
            json!({
                "error": format!(
                    "folder name \"vms\" is reserved for VM storage ({}/vms)",
                    req.pool
                )
            }),
        );
    }

    // Hold one lock for the whole folder sequence (preflight, create steps,
    // rollback and response). Delete takes the same lock.
    let _folder_lock = lock_folder(&req.name).await;

    // Preflight before touching anything: the pool must exist, both share
    // stores must have loaded, the target dataset and share must not already
    // exist, and the path must not be served by an overlapping share.
    if let Err(resp) = zfs::require_pool(&state, &req.pool).await {
        return resp;
    }
    if let Some(resp) = shares::store_unavailable(&state) {
        return resp;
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
            if zfs::paths_overlap(&share.path, &path) {
                return json(
                    StatusCode::CONFLICT,
                    json!({
                        "error": format!(
                            "path {path} overlaps path {} served by share {:?}",
                            share.path, share.name
                        )
                    }),
                );
            }
        }
    }

    // 1. Dataset create, GUID capture and owner provisioning all run under
    // the same dataset lock so a concurrent delete/recreate cannot interleave
    // between them. The lock guard is kept through share creation too, so a
    // direct dataset delete cannot slip in before the share protects it.
    let dataset_guard = zfs::lock_dataset(&full).await;
    if let Err((status, message)) = zfs::create_dataset_locked(
        &state,
        &dataset_guard,
        &req.pool,
        &req.name,
        &HashMap::new(),
    )
    .await
    {
        drop(dataset_guard);
        return rollback_create(
            &state,
            &req.name,
            "dataset",
            Failure { status, message },
            None,
            None,
            None,
            Vec::new(),
            Vec::new(),
        )
        .await;
    }

    // Capture the created dataset generation (GUID) while still holding the
    // dataset lock; rollback is bound to this GUID so a replacement under the
    // same name is never touched.
    let created_dataset = match client.list_datasets().await {
        Ok(list) => match list.into_iter().find(|dataset| dataset.name == full) {
            Some(dataset) => dataset,
            None => {
                let failure = Failure {
                    status: StatusCode::INTERNAL_SERVER_ERROR,
                    message: format!(
                        "dataset {full} was created but is missing from the agent listing"
                    ),
                };
                let captured = CreatedDataset {
                    name: full.clone(),
                    guid: String::new(),
                };
                drop(dataset_guard);
                return rollback_create(
                    &state,
                    &req.name,
                    "dataset",
                    failure,
                    Some(&captured),
                    None,
                    None,
                    Vec::new(),
                    Vec::new(),
                )
                .await;
            }
        },
        Err(e) => {
            let failure = agent_failure(&e);
            let captured = CreatedDataset {
                name: full.clone(),
                guid: String::new(),
            };
            drop(dataset_guard);
            return rollback_create(
                &state,
                &req.name,
                "dataset",
                failure,
                Some(&captured),
                None,
                None,
                Vec::new(),
                Vec::new(),
            )
            .await;
        }
    };
    let created_identity = CreatedDataset::from_dataset(&created_dataset);

    // Verify the dataset exists at the exact path the share will export before
    // provisioning ownership. A mountpoint mismatch means this is not the
    // dataset we expected to create; never chown or export it.
    if clean_path(created_dataset.mountpoint.trim()) != clean_path(&path) {
        let failure = Failure {
            status: StatusCode::CONFLICT,
            message: format!(
                "dataset {full} mountpoint {:?} does not match the folder path {path:?}; refusing to provision it",
                created_dataset.mountpoint
            ),
        };
        drop(dataset_guard);
        return rollback_create(
            &state,
            &req.name,
            "mountpoint",
            failure,
            Some(&created_identity),
            None,
            None,
            Vec::new(),
            Vec::new(),
        )
        .await;
    }

    // 1b. Give the fresh dataset root the share service ownership/mode
    // (10001:10000, 02770) before the ACL guard reads its live owner, still
    // under the dataset lock.
    if let Err(e) = client.provision_dataset_root(&path).await {
        let failure = agent_failure(&e);
        drop(dataset_guard);
        return rollback_create(
            &state,
            &req.name,
            "owner",
            failure,
            Some(&created_identity),
            None,
            None,
            Vec::new(),
            Vec::new(),
        )
        .await;
    }

    // 2. SMB share rooted at the new dataset (still under the dataset lock).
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
    let created_share = match into_result(share_resp).await {
        Ok(value) => match serde_json::from_value::<Share>(value) {
            Ok(share) => share,
            Err(e) => {
                let fallback = state.shares.lock().unwrap().get(&req.name).ok();
                match fallback {
                    Some(share) => share,
                    None => {
                        let failure = Failure {
                            status: StatusCode::INTERNAL_SERVER_ERROR,
                            message: format!(
                                "share {:?} was created but its response could not be read: {e}",
                                req.name
                            ),
                        };
                        drop(dataset_guard);
                        return rollback_create(
                            &state,
                            &req.name,
                            "share",
                            failure,
                            Some(&created_identity),
                            None,
                            None,
                            Vec::new(),
                            Vec::new(),
                        )
                        .await;
                    }
                }
            }
        },
        Err(failure) => {
            drop(dataset_guard);
            return rollback_create(
                &state,
                &req.name,
                "share",
                failure,
                Some(&created_identity),
                None,
                None,
                Vec::new(),
                Vec::new(),
            )
            .await;
        }
    };
    drop(dataset_guard);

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
            Some(&created_identity),
            Some(&created_share),
            None,
            Vec::new(),
            Vec::new(),
        )
        .await;
    }

    // 4. Optional keep-versions snapshot schedule.
    let mut created_schedule: Option<StorageSchedule> = None;
    if req.keep_versions {
        let preexisting_ids: HashSet<String> = state
            .storage_schedules
            .list()
            .into_iter()
            .map(|schedule| schedule.id)
            .collect();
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
                let parsed = value
                    .get("schedule")
                    .cloned()
                    .map(serde_json::from_value::<StorageSchedule>);
                match parsed {
                    Some(Ok(schedule)) if !schedule.id.is_empty() => {
                        created_schedule = Some(schedule);
                    }
                    _ => {
                        let (extra_rolled, extra_left) =
                            remove_unknown_created_schedules(&state, &full, &preexisting_ids);
                        let failure = Failure {
                            status: StatusCode::INTERNAL_SERVER_ERROR,
                            message: format!(
                                "the schedule created for {full} could not be identified; the created schedule was removed"
                            ),
                        };
                        return rollback_create(
                            &state,
                            &req.name,
                            "schedule",
                            failure,
                            Some(&created_identity),
                            Some(&created_share),
                            None,
                            extra_rolled,
                            extra_left,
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
                    Some(&created_identity),
                    Some(&created_share),
                    None,
                    Vec::new(),
                    Vec::new(),
                )
                .await;
            }
        }
    }

    // Build the success folder view from the created data, never from a
    // fallible re-list, so a successful create can never return `folder: null`.
    let schedules_for_view: Vec<StorageSchedule> = created_schedule.iter().cloned().collect();
    let folder = folder_view(&created_dataset, created_share, &schedules_for_view);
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
            "schedule": created_schedule,
            "folder": folder,
        }),
    )
}

/// Restore removed schedules with the checked insert (preserving the
/// one-snapshot-schedule-per-tree invariant). Returns one entry per refused
/// restore for `leftBehind`.
fn restore_schedules_checked(state: &AppState, removed: &[StorageSchedule]) -> Vec<Value> {
    let mut left_behind = Vec::new();
    for schedule in removed {
        if let Err(e) = state.storage_schedules.put_checked(schedule.clone()) {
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

    let _folder_lock = lock_folder(&name).await;
    if let Some(resp) = shares::store_unavailable(&state) {
        return resp;
    }
    let share = match state.shares.lock().unwrap().get(&name) {
        Ok(share) => share,
        Err(e) => return json(StatusCode::NOT_FOUND, json!({ "error": e })),
    };
    if !folder_share_eligible(&share) {
        return json(
            StatusCode::CONFLICT,
            json!({
                "error": format!(
                    "share {name:?} is not an enabled, browseable SMB share, so it is not a managed folder"
                )
            }),
        );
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
    if target.guid.is_empty() {
        return json(
            StatusCode::CONFLICT,
            json!({ "error": format!("dataset {dataset} has no GUID; refusing to destroy it") }),
        );
    }
    if let Err((status, message)) =
        zfs::require_destroy_unblocked_excluding_share(&state, &dataset, &datasets, Some(&name))
    {
        return json(status, json!({ "error": message }));
    }

    // Remove every exact-target snapshot schedule first, regardless of
    // `enabled`: a disabled schedule would otherwise be left dangling once its
    // dataset is destroyed. Track only successful removals; "not found" means
    // another request already removed it and must not be restored.
    let schedules: Vec<StorageSchedule> = state
        .storage_schedules
        .list()
        .into_iter()
        .filter(|schedule| {
            matches!(schedule.kind, ScheduleKind::Snapshot) && schedule.target == dataset
        })
        .collect();
    let mut removed: Vec<StorageSchedule> = Vec::new();
    for schedule in &schedules {
        match state.storage_schedules.remove(&schedule.id) {
            Ok(()) => removed.push(schedule.clone()),
            Err(e) if e.contains("not found") => {}
            Err(e) => {
                let mut message = format!(
                    "folder delete failed removing snapshot schedule {}: {e}",
                    schedule.id
                );
                let mut left_behind = restore_schedules_checked(&state, &removed);
                left_behind.push(json!({
                    "kind": "schedule",
                    "name": schedule.id,
                    "error": format!("removing the schedule failed and it remains: {e}"),
                }));
                message.push_str(&format!(
                    "; left behind: {}",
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
                return json(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    json!({
                        "error": message,
                        "failedStep": "schedule",
                        "cause": e,
                        "leftBehind": left_behind,
                    }),
                );
            }
        }
    }

    // Compare-and-delete the exact share observed above, under APPLY_LOCK.
    if let Err(failure) = shares::delete_share_if_unchanged(&state, &share).await {
        let mut left = restore_schedules_checked(&state, &removed);
        let share_leftover = matches!(
            failure.kind,
            shares::ShareDeleteFailureKind::Replaced
                | shares::ShareDeleteFailureKind::ApplyFailedRecordMissing
                | shares::ShareDeleteFailureKind::StoreCorrupt
        );
        if share_leftover {
            left.push(json!({
                "kind": "share",
                "name": name,
                "error": failure.message,
            }));
        }
        let mut message = format!(
            "folder delete failed removing share {name:?}: {}",
            failure.message
        );
        if matches!(failure.kind, shares::ShareDeleteFailureKind::Missing) {
            message.push_str("; the share was already absent");
        }
        if !left.is_empty() {
            message.push_str(&format!("; left behind: {}", describe_left_behind(&left)));
            record_rollback_failure(
                &state,
                &name,
                "share",
                failure.status,
                &failure.message,
                &[],
                &left,
            )
            .await;
        }
        return json(
            failure.status,
            json!({
                "error": message,
                "failedStep": "share",
                "cause": failure.message,
                "leftBehind": left,
            }),
        );
    }

    // Destroy the dataset this folder was listed as, bound to its captured
    // GUID, recursively so its Keep-versions snapshots and child datasets are
    // removed with it.
    let destroy = zfs::destroy_dataset_internal(
        &state,
        &dataset,
        DestroyDatasetOptions {
            recursive: true,
            expected_guid: Some(&target.guid),
            exclude_share: None,
        },
    )
    .await;
    match destroy {
        Ok(_) => json(
            StatusCode::OK,
            json!({
                "status": "folder deleted",
                "name": name,
                "dataset": dataset,
                "deletedSchedules": removed.iter().map(|s| s.id.clone()).collect::<Vec<_>>(),
            }),
        ),
        Err((status, cause)) => {
            // Only restore the share and schedules if the dataset is still the
            // exact generation this folder targeted: restoring them after a
            // replacement or a disappearance would re-export a replacement
            // dataset or reattach schedules to something we did not create.
            let (still_same_generation, generation_problem) = match client.list_datasets().await {
                Ok(current) => {
                    let same = current.iter().any(|candidate| {
                        candidate.name == dataset
                            && candidate.guid == target.guid
                            && clean_path(candidate.mountpoint.trim())
                                == clean_path(target.mountpoint.trim())
                    });
                    (
                        same,
                        if same {
                            String::new()
                        } else {
                            "the dataset was replaced or is no longer present".to_string()
                        },
                    )
                }
                Err(e) => (
                    false,
                    format!("could not verify the dataset generation: {e}"),
                ),
            };
            if !still_same_generation {
                let reason = format!("not restored because {generation_problem}");
                let mut not_restored = vec![json!({
                    "kind": "share",
                    "name": name,
                    "error": reason,
                })];
                for schedule in &removed {
                    not_restored.push(json!({
                        "kind": "schedule",
                        "name": schedule.id,
                        "error": reason,
                    }));
                }
                record_rollback_event(
                    &state,
                    &name,
                    "destroy",
                    status,
                    &cause,
                    &[],
                    &[],
                    &not_restored,
                )
                .await;
                let message = format!(
                    "folder delete failed destroying dataset {dataset}: {cause}; share {name:?} and {} snapshot schedule(s) were removed but not restored because {generation_problem}",
                    removed.len()
                );
                return json(
                    status,
                    json!({
                        "error": message,
                        "failedStep": "destroy",
                        "cause": cause,
                        "rolledBack": [],
                        "leftBehind": [],
                        "notRestored": not_restored,
                    }),
                );
            }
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
            let schedule_left = restore_schedules_checked(&state, &removed);
            if schedule_left.is_empty() {
                for schedule in &removed {
                    rolled_back.push(format!("schedule {}", schedule.id));
                }
            } else {
                left_behind.extend(schedule_left);
            }
            if !left_behind.is_empty() {
                record_rollback_failure(
                    &state,
                    &name,
                    "destroy",
                    status,
                    &cause,
                    &rolled_back,
                    &left_behind,
                )
                .await;
            }
            let mut message = format!("folder delete failed destroying dataset {dataset}: {cause}");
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
                status,
                json!({
                    "error": message,
                    "failedStep": "destroy",
                    "cause": cause,
                    "rolledBack": rolled_back,
                    "leftBehind": left_behind,
                }),
            )
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::schedule::Cadence;
    use crate::server::storage_schedules::StorageScheduleStore;

    fn schedule(id: &str, target: &str) -> StorageSchedule {
        StorageSchedule {
            id: id.into(),
            kind: ScheduleKind::Snapshot,
            target: target.into(),
            cadence: Cadence::Daily,
            run_at: "02:00".into(),
            keep: 7,
            recursive: false,
            enabled: true,
            ..Default::default()
        }
    }

    fn test_state() -> AppState {
        let mut state = AppState::for_test("secret");
        state.storage_schedules = Arc::new(StorageScheduleStore::new(""));
        state
    }

    #[test]
    fn unknown_created_schedule_cleanup_removes_only_new_target_schedules() {
        let state = test_state();
        state
            .storage_schedules
            .put(schedule("pre", "tank/Docs"))
            .unwrap();
        state
            .storage_schedules
            .put(schedule("new", "tank/Docs"))
            .unwrap();
        state
            .storage_schedules
            .put(schedule("other", "tank/Other"))
            .unwrap();
        let preexisting: HashSet<String> = HashSet::from(["pre".to_string()]);
        let (rolled_back, left_behind) =
            remove_unknown_created_schedules(&state, "tank/Docs", &preexisting);
        assert_eq!(rolled_back, vec!["schedule new".to_string()]);
        assert!(left_behind.is_empty());
        let ids: Vec<String> = state
            .storage_schedules
            .list()
            .into_iter()
            .map(|schedule| schedule.id)
            .collect();
        assert_eq!(ids, vec!["other".to_string(), "pre".to_string()]);

        // A second pass finds nothing new and must not report absent entries.
        let (rolled_back, left_behind) =
            remove_unknown_created_schedules(&state, "tank/Docs", &preexisting);
        assert!(rolled_back.is_empty());
        assert!(left_behind.is_empty());
    }

    #[tokio::test]
    async fn delete_share_if_unchanged_reports_a_missing_share_as_missing() {
        let state = test_state();
        let expected = Share {
            name: "gone".into(),
            path: "/var/mnt/tank/gone".into(),
            protocol: Protocol::Smb,
            browseable: true,
            enabled: true,
            ..Default::default()
        };
        let failure = shares::delete_share_if_unchanged(&state, &expected)
            .await
            .unwrap_err();
        assert_eq!(failure.kind, shares::ShareDeleteFailureKind::Missing);
    }

    #[tokio::test]
    async fn delete_share_if_unchanged_reports_a_replaced_share() {
        let state = test_state();
        let expected = state
            .shares
            .lock()
            .unwrap()
            .create(&crate::shares::CreateShareRequest {
                name: "Docs".into(),
                path: "/var/mnt/tank/Docs".into(),
                protocol: Protocol::Smb,
                browseable: Some(true),
                enabled: Some(true),
                ..Default::default()
            })
            .unwrap();
        {
            let mut manager = state.shares.lock().unwrap();
            manager.delete("Docs").unwrap();
            manager
                .create(&crate::shares::CreateShareRequest {
                    name: "Docs".into(),
                    path: "/var/mnt/tank/Other".into(),
                    protocol: Protocol::Smb,
                    browseable: Some(true),
                    enabled: Some(true),
                    ..Default::default()
                })
                .unwrap();
        }
        let failure = shares::delete_share_if_unchanged(&state, &expected)
            .await
            .unwrap_err();
        assert_eq!(failure.kind, shares::ShareDeleteFailureKind::Replaced);
        assert_eq!(
            state.shares.lock().unwrap().get("Docs").unwrap().path,
            "/var/mnt/tank/Other",
            "the replacement share must be untouched"
        );
    }

    #[test]
    fn restore_schedules_checked_reports_a_refused_restore() {
        let state = test_state();
        let removed = schedule("removed", "tank/Docs");
        // A conflicting enabled schedule now covers the same dataset, so the
        // checked restore must refuse and report the schedule as left behind.
        state
            .storage_schedules
            .put(schedule("conflict", "tank/Docs"))
            .unwrap();
        let left_behind = restore_schedules_checked(&state, &[removed]);
        assert_eq!(left_behind.len(), 1, "{left_behind:?}");
        assert_eq!(left_behind[0]["kind"], "schedule");
        assert_eq!(left_behind[0]["name"], "removed");
        assert!(left_behind[0]["error"]
            .as_str()
            .unwrap()
            .contains("already has snapshot schedule"));
    }
}
