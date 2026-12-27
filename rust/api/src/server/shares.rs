//! Share handlers (port of `api/internal/server/shares.go`).

use crate::agent::SharesConfigRequest;
use crate::json;
use crate::logsafe;
use crate::shares::{CreateShareRequest, NssGroup, Share, UpdateShareRequest};
use crate::state::AppState;
use axum::body::Body;
use axum::extract::{Path, Query, State};
use axum::http::StatusCode;
use axum::response::Response;
use std::collections::HashMap;
use std::sync::Arc;

/// Serialises every share mutation and apply. Renders get a monotonic
/// revision, but two overlapping applies could otherwise reach the agent out
/// of order; taking this lock around "mutate then apply" keeps the node on the
/// newest state (R-054).
static APPLY_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

/// Acquire the share apply lock from synchronous code. Config import writes
/// share records from `spawn_blocking`, so it uses this blocking helper to
/// serialize with the async share/folder mutations that hold APPLY_LOCK.
pub(crate) fn lock_apply_blocking() -> tokio::sync::MutexGuard<'static, ()> {
    APPLY_LOCK.blocking_lock()
}

/// Acquire the share apply lock from async code (used by tests in this crate).
#[cfg(test)]
pub(crate) async fn lock_apply() -> tokio::sync::MutexGuard<'static, ()> {
    APPLY_LOCK.lock().await
}

/// The first persisted store that failed to load, if any. A corrupt store must
/// never be replaced with an empty one by a mutation (R-008).
fn stores_error(state: &AppState) -> Option<String> {
    if let Err(e) = state.shares.lock().unwrap().require_loaded() {
        return Some(e);
    }
    if let Err(e) = state.samba_users.lock().unwrap().require_loaded() {
        return Some(e);
    }
    None
}

/// 503 when either persisted store failed to load.
pub(crate) fn store_unavailable(state: &AppState) -> Option<Response> {
    stores_error(state).map(|e| {
        json(
            StatusCode::SERVICE_UNAVAILABLE,
            serde_json::json!({ "error": e }),
        )
    })
}

fn apply_failure_status(err: &str) -> StatusCode {
    if err.contains("stale revision") {
        StatusCode::CONFLICT
    } else {
        StatusCode::BAD_GATEWAY
    }
}

fn apply_failure(context: &str, err: String) -> Response {
    let status = apply_failure_status(&err);
    json(
        status,
        serde_json::json!({ "error": format!("{context}: {err}") }),
    )
}

/// Typed reason a compare-and-delete could not remove the expected share.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ShareDeleteFailureKind {
    /// A persisted share store failed to load; the store was not mutated.
    StoreCorrupt,
    /// The share was already gone from the store (nothing left behind).
    Missing,
    /// The share record is still present but is not the exact share observed.
    Replaced,
    /// Saving the deletion to the share store failed; the record remains.
    StoreWriteFailed,
    /// The apply failed and the previous share record was restored.
    ApplyFailedRecordRestored,
    /// The apply failed and restoring the previous share record also failed.
    ApplyFailedRecordMissing,
}

#[derive(Debug)]
pub(crate) struct ShareDeleteFailure {
    pub kind: ShareDeleteFailureKind,
    pub status: StatusCode,
    pub message: String,
}

/// Compare-and-delete one share under the shared apply lock: the get, the
/// unchanged check and the delete happen under one store lock so neither a
/// concurrent share mutation nor a config import can interleave. The current
/// record must still be the exact share the caller created/observed (ignoring
/// the transient `locked` reconcile flag), otherwise nothing changes and a
/// replaced/repointed share is reported. On an apply failure the previous
/// record is restored and a failed restore is surfaced, never ignored.
pub(crate) async fn delete_share_if_unchanged(
    state: &AppState,
    expected: &Share,
) -> Result<(), ShareDeleteFailure> {
    let _apply = APPLY_LOCK.lock().await;
    if let Some(error) = stores_error(state) {
        return Err(ShareDeleteFailure {
            kind: ShareDeleteFailureKind::StoreCorrupt,
            status: StatusCode::SERVICE_UNAVAILABLE,
            message: error,
        });
    }
    {
        let mut manager = state.shares.lock().unwrap();
        let current = match manager.get(&expected.name) {
            Ok(share) => share,
            Err(e) => {
                return Err(ShareDeleteFailure {
                    kind: ShareDeleteFailureKind::Missing,
                    status: StatusCode::CONFLICT,
                    message: format!("share {:?} is no longer present: {e}", expected.name),
                })
            }
        };
        if !share_unchanged(&current, expected) {
            return Err(ShareDeleteFailure {
                kind: ShareDeleteFailureKind::Replaced,
                status: StatusCode::CONFLICT,
                message: format!(
                    "share {:?} was replaced or modified; refusing to delete the replacement",
                    expected.name
                ),
            });
        }
        if let Err(e) = manager.delete(&expected.name) {
            return Err(ShareDeleteFailure {
                kind: ShareDeleteFailureKind::StoreWriteFailed,
                status: StatusCode::INTERNAL_SERVER_ERROR,
                message: format!("deleting share {:?} from the store: {e}", expected.name),
            });
        }
    }
    if let Err(e) = apply_shares_config_locked(state, None).await {
        let restore = state.shares.lock().unwrap().restore(expected.clone());
        match restore {
            Ok(()) => {
                return Err(ShareDeleteFailure {
                    kind: ShareDeleteFailureKind::ApplyFailedRecordRestored,
                    status: apply_failure_status(&e),
                    message: format!("share deletion was not applied to the node: {e}"),
                })
            }
            Err(restore_err) => {
                return Err(ShareDeleteFailure {
                    kind: ShareDeleteFailureKind::ApplyFailedRecordMissing,
                    status: StatusCode::INTERNAL_SERVER_ERROR,
                    message: format!(
                        "share deletion was not applied to the node: {e}; restoring the share record also failed: {restore_err}; the node may still serve the old config while the share is missing from the API store"
                    ),
                })
            }
        }
    }
    Ok(())
}

/// Compare share identity while ignoring the transient `locked` reconcile flag.
fn share_unchanged(current: &Share, expected: &Share) -> bool {
    let mut current = current.clone();
    let mut expected = expected.clone();
    current.locked = false;
    expected.locked = false;
    current == expected
}

#[allow(clippy::result_large_err)]
fn agent(state: &AppState) -> Result<Arc<crate::agent::Client>, Response> {
    state.agent.clone().ok_or_else(|| {
        json(
            StatusCode::BAD_GATEWAY,
            serde_json::json!({ "error": "agent client not configured" }),
        )
    })
}

pub async fn shares_get(State(state): State<Arc<AppState>>) -> Response {
    let shares = state.shares.lock().unwrap().list();
    json(StatusCode::OK, serde_json::to_value(shares).unwrap())
}

pub async fn shares_post(State(state): State<Arc<AppState>>, body: Body) -> Response {
    let req: CreateShareRequest = match super::zfs::read_json(body).await {
        Ok(r) => r,
        Err(resp) => return resp,
    };
    let _apply = APPLY_LOCK.lock().await;
    if let Some(resp) = store_unavailable(&state) {
        return resp;
    }
    if let Err(e) = require_dataset_path(&state, &req.path).await {
        return bad_request(&e);
    }
    if let Err(e) = require_share_path_exist(&state, &req.path) {
        return bad_request(&e);
    }
    let created = match state.shares.lock().unwrap().create(&req) {
        Ok(s) => s,
        Err(e) => return bad_request(&e),
    };
    if let Err(e) = apply_shares_config_locked(&state, None).await {
        // The node never got the new share: roll the record back so the next
        // create does not see a phantom share, and report the failure. A
        // failed record rollback is surfaced instead of ignored.
        match state.shares.lock().unwrap().delete(&created.name) {
            Ok(()) => return apply_failure("share was not applied to the node", e),
            Err(rollback_err) => {
                return json(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    serde_json::json!({
                        "error": format!(
                            "share was not applied to the node: {e}; removing the unapplied share record also failed: {rollback_err}"
                        )
                    }),
                )
            }
        }
    }
    json(StatusCode::CREATED, serde_json::to_value(created).unwrap())
}

pub async fn share_detail_get(
    State(state): State<Arc<AppState>>,
    Path(name): Path<String>,
) -> Response {
    match state.shares.lock().unwrap().get(&name) {
        Ok(s) => json(StatusCode::OK, serde_json::to_value(s).unwrap()),
        Err(e) => json(StatusCode::NOT_FOUND, serde_json::json!({ "error": e })),
    }
}

pub async fn share_detail_put(
    State(state): State<Arc<AppState>>,
    Path(name): Path<String>,
    body: Body,
) -> Response {
    let req: UpdateShareRequest = match super::zfs::read_json(body).await {
        Ok(r) => r,
        Err(resp) => return resp,
    };
    let _apply = APPLY_LOCK.lock().await;
    if let Some(resp) = store_unavailable(&state) {
        return resp;
    }
    if let Some(path) = &req.path {
        if let Err(e) = require_dataset_path(&state, path).await {
            return bad_request(&e);
        }
        if let Err(e) = require_share_path_exist(&state, path) {
            return bad_request(&e);
        }
    }
    let previous = state.shares.lock().unwrap().get(&name).ok();
    let updated = match state.shares.lock().unwrap().update(&name, &req) {
        Ok(s) => s,
        Err(e) => return bad_request(&e),
    };
    if let Err(e) = apply_shares_config_locked(&state, None).await {
        if let Some(previous) = previous {
            if let Err(restore_err) = state.shares.lock().unwrap().restore(previous) {
                return json(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    serde_json::json!({
                        "error": format!(
                            "share change was not applied to the node: {e}; restoring the previous share record also failed: {restore_err}"
                        )
                    }),
                );
            }
        }
        return apply_failure("share change was not applied to the node", e);
    }
    json(StatusCode::OK, serde_json::to_value(updated).unwrap())
}

pub async fn share_detail_delete(
    State(state): State<Arc<AppState>>,
    Path(name): Path<String>,
) -> Response {
    let _apply = APPLY_LOCK.lock().await;
    if let Some(resp) = store_unavailable(&state) {
        return resp;
    }
    let previous = match state.shares.lock().unwrap().get(&name) {
        Ok(share) => share,
        Err(e) => return json(StatusCode::NOT_FOUND, serde_json::json!({ "error": e })),
    };
    if let Err(e) = state.shares.lock().unwrap().delete(&name) {
        return json(StatusCode::NOT_FOUND, serde_json::json!({ "error": e }));
    }
    if let Err(e) = apply_shares_config_locked(&state, None).await {
        match state.shares.lock().unwrap().restore(previous) {
            Ok(()) => return apply_failure("share deletion was not applied to the node", e),
            Err(restore_err) => {
                return json(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    serde_json::json!({
                        "error": format!(
                            "share deletion was not applied to the node: {e}; restoring the share record also failed: {restore_err}; the node may still serve the old config while the share is missing from the API store"
                        )
                    }),
                )
            }
        }
    }
    json(
        StatusCode::OK,
        serde_json::json!({ "status": "share deleted", "name": name }),
    )
}

pub async fn share_paths_get(State(state): State<Arc<AppState>>) -> Response {
    match dataset_mountpoints(&state).await {
        Ok(paths) => {
            let base = state.shares.lock().unwrap().zfs_base().to_string();
            json(
                StatusCode::OK,
                serde_json::json!({ "base": base, "paths": paths }),
            )
        }
        Err(e) => json(
            StatusCode::SERVICE_UNAVAILABLE,
            serde_json::json!({ "error": format!("cannot list shareable datasets: {e}") }),
        ),
    }
}

pub async fn share_folders_get(
    State(state): State<Arc<AppState>>,
    Query(query): Query<HashMap<String, String>>,
) -> Response {
    let path = query.get("path").cloned().unwrap_or_default();
    if let Err(e) = require_dataset_path(&state, &path).await {
        return bad_request(&e);
    }
    let client = match agent(&state) {
        Ok(c) => c,
        Err(resp) => return resp,
    };
    match client.list_share_folders(&path).await {
        Ok(folders) => {
            let base = state.shares.lock().unwrap().zfs_base().to_string();
            json(
                StatusCode::OK,
                serde_json::json!({ "base": base, "path": path, "folders": folders }),
            )
        }
        Err(e) => json(
            StatusCode::BAD_GATEWAY,
            serde_json::json!({ "error": e.to_string() }),
        ),
    }
}

pub async fn share_folders_post(State(state): State<Arc<AppState>>, body: Body) -> Response {
    #[derive(serde::Deserialize, Default)]
    struct Req {
        #[serde(default)]
        path: String,
        #[serde(default)]
        name: String,
    }
    let req: Req = match super::zfs::read_json(body).await {
        Ok(r) => r,
        Err(resp) => return resp,
    };
    if let Err(e) = require_dataset_path(&state, &req.path).await {
        return bad_request(&e);
    }
    let client = match agent(&state) {
        Ok(c) => c,
        Err(resp) => return resp,
    };
    match client.create_share_folder(&req.path, &req.name).await {
        Ok(created) => json(StatusCode::CREATED, serde_json::json!({ "path": created })),
        Err(e) => bad_request(&e.to_string()),
    }
}

pub async fn share_folders_delete(
    State(state): State<Arc<AppState>>,
    Query(query): Query<HashMap<String, String>>,
) -> Response {
    let path = query.get("path").cloned().unwrap_or_default();
    if let Err(e) = require_dataset_path(&state, &path).await {
        return bad_request(&e);
    }
    let client = match agent(&state) {
        Ok(c) => c,
        Err(resp) => return resp,
    };
    match client.delete_share_folder(&path).await {
        Ok(()) => json(
            StatusCode::OK,
            serde_json::json!({ "status": "folder removed", "path": path }),
        ),
        Err(e) => bad_request(&e.to_string()),
    }
}

pub async fn shares_status_get(State(state): State<Arc<AppState>>) -> Response {
    let bundle = state.shares.lock().unwrap().render_config_bundle();
    let mut response = serde_json::json!({
        "revision": bundle.revision,
        "shareCount": bundle.share_count,
        "agent": serde_json::Value::Null,
        "agentError": "",
    });
    match agent(&state) {
        Ok(client) => match client.get_shares_status().await {
            Ok(status) => response["agent"] = serde_json::to_value(status).unwrap(),
            Err(e) => response["agentError"] = serde_json::Value::String(e.to_string()),
        },
        Err(_) => {
            response["agentError"] = serde_json::Value::String("agent client not configured".into())
        }
    }
    json(StatusCode::OK, response)
}

pub async fn shares_apply_post(State(state): State<Arc<AppState>>) -> Response {
    let _apply = APPLY_LOCK.lock().await;
    if let Some(resp) = store_unavailable(&state) {
        return resp;
    }
    match apply_shares_config_locked(&state, None).await {
        Ok(status) => json(StatusCode::OK, serde_json::to_value(status).unwrap()),
        Err(e) => apply_failure("failed to apply shares config", e),
    }
}

pub async fn samba_config_get(State(state): State<Arc<AppState>>) -> Response {
    let conf = state.shares.lock().unwrap().generate_samba_config();
    text(conf)
}

pub async fn nfs_config_get(State(state): State<Arc<AppState>>) -> Response {
    let conf = state.shares.lock().unwrap().generate_ganesha_config();
    text(conf)
}

fn text(body: String) -> Response {
    (
        StatusCode::OK,
        [(axum::http::header::CONTENT_TYPE, "text/plain")],
        body,
    )
        .into_response()
}

use axum::response::IntoResponse;

fn bad_request(msg: &str) -> Response {
    json(StatusCode::BAD_REQUEST, serde_json::json!({ "error": msg }))
}

/// The mountpoints of all datasets on the node.
async fn dataset_mountpoints(state: &AppState) -> Result<Vec<String>, String> {
    let client = state
        .agent
        .clone()
        .ok_or_else(|| "agent client not configured".to_string())?;
    let datasets = client.list_datasets().await.map_err(|e| e.to_string())?;
    let mut paths: Vec<String> = datasets
        .into_iter()
        .filter(|d| {
            crate::shares::path_on_dataset(&d.mountpoint, std::slice::from_ref(&d.mountpoint)).1
        })
        .map(|d| d.mountpoint)
        .collect();
    paths.sort();
    Ok(paths)
}

/// Reject a share path that is not on a ZFS dataset, or that is on (or beneath)
/// a locked encrypted dataset (FR-ENC-09).
///
/// A locked dataset has no mountpoint, so serving its path would expose an
/// empty directory on the parent dataset — silently accepting writes that
/// vanish when the key is loaded. The check fails closed: when the agent cannot
/// report dataset state, the share is refused rather than served blind.
async fn require_dataset_path(state: &AppState, path: &str) -> Result<(), String> {
    let client = state.agent.clone().ok_or_else(|| {
        format!("cannot verify that {path} is on a ZFS dataset (agent unavailable)")
    })?;
    let datasets = client.list_datasets().await.map_err(|e| {
        format!("cannot verify that {path} is on a ZFS dataset (agent unavailable): {e}")
    })?;
    // Remember the encrypted-dataset set this read observed, so a later apply
    // that cannot re-read the state still knows which paths to withdraw
    // (FR-ENC-09).
    state
        .shares
        .lock()
        .unwrap()
        .record_dataset_snapshot(&datasets);
    if let Some(locked) = crate::dataset_encryption::locked_dataset_for_path(path, &datasets) {
        return Err(format!(
            "{path} is on encrypted dataset {} which is locked. Unlock it (Encryption → Unlock) before creating or moving a share onto it; serving the path now would expose an empty mountpoint",
            locked.name
        ));
    }
    let mountpoints: Vec<String> = datasets.into_iter().map(|d| d.mountpoint).collect();
    if crate::shares::path_on_dataset(path, &mountpoints).1 {
        return Ok(());
    }
    Err(format!(
        "{path} is not on a ZFS dataset, so its data would live on the node's ephemeral partition (no snapshots, no redundancy, lost on upgrade). Create a dataset under one of {} first",
        mountpoints.join(", ")
    ))
}

/// Confirm the share path exists as a folder (skipped when the datasets mount is absent).
fn require_share_path_exist(state: &AppState, path: &str) -> Result<(), String> {
    let base = state.shares.lock().unwrap().zfs_base().to_string();
    if std::fs::metadata(&base).is_err() {
        return Ok(());
    }
    state.shares.lock().unwrap().validate_path(path)
}

/// Convert LDAP groups into the extrausers form (members reduced to uids).
///
/// A failed lookup is an error, not an empty list: rendering without the LDAP
/// groups would drop `naslos_admins`/`apps_user` from the node's extrausers
/// file and break every `valid users = @<group>` share.
async fn ldap_nss_groups(state: &AppState) -> Result<Vec<NssGroup>, String> {
    let Some(identity) = state.identity.clone() else {
        return Ok(Vec::new());
    };
    let groups = identity
        .list_groups()
        .await
        .map_err(|e| format!("reading LDAP groups for share access lists: {e}"))?;
    Ok(groups
        .into_iter()
        .map(|g| NssGroup {
            members: g
                .members
                .iter()
                .filter_map(|dn| {
                    let uid = extract_uid(dn);
                    if uid.is_empty() {
                        None
                    } else {
                        Some(uid)
                    }
                })
                .collect(),
            gid: crate::shares::group_gid(&g.cn),
            name: g.cn,
        })
        .collect())
}

/// Render the share configuration and push it to the agent.
///
/// Serialised with every mutation so an apply can never overtake a newer one.
pub async fn apply_shares_config(
    state: &AppState,
) -> Result<crate::agent::SharesConfigStatus, String> {
    apply_shares_config_with_snapshot(state, None).await
}

/// Like [`apply_shares_config`], but reuses an already-read dataset snapshot so
/// the periodic key-state reconcile reads the agent only once (FR-ENC-09).
pub async fn apply_shares_config_with_snapshot(
    state: &AppState,
    datasets: Option<&[crate::agent::Dataset]>,
) -> Result<crate::agent::SharesConfigStatus, String> {
    let _apply = APPLY_LOCK.lock().await;
    apply_shares_config_locked(state, datasets).await
}

/// The body of [`apply_shares_config`], for callers already holding the apply
/// lock (they must, otherwise two mutations can interleave with their apply).
/// `datasets` is a snapshot the caller already read; `None` reads it here.
async fn apply_shares_config_locked(
    state: &AppState,
    datasets: Option<&[crate::agent::Dataset]>,
) -> Result<crate::agent::SharesConfigStatus, String> {
    state.shares.lock().unwrap().require_loaded()?;
    state.samba_users.lock().unwrap().require_loaded()?;

    // Refresh which shares are on a locked dataset before rendering
    // (FR-ENC-09). A share on a locked path is skipped from the Samba/NFS
    // config, so it never serves an empty mountpoint; unlocking the dataset and
    // re-applying brings it back automatically.
    //
    // A failed dataset read must still fail closed. Leaving the running config
    // in place is NOT safe: the node keeps the last applied config, which
    // exported the shares as of the last good read. If that read saw a dataset
    // unlocked and it has been locked since, the share would still be exported
    // over the now-unmounted, empty path. So on a read failure we withdraw
    // every share whose path is under a known-encrypted dataset (from the last
    // successful read; encryption is a create-time property, so that set can
    // only be stale towards *more* encryption, never less) and push that
    // reduced config. Shares on known-plain paths keep serving. With no
    // successful read ever (cold start) every share's state is unknown, so
    // every share is withdrawn.
    let client = state
        .agent
        .clone()
        .ok_or_else(|| "agent client not configured".to_string())?;
    let mut read_failed = false;
    match datasets {
        Some(datasets) => {
            state
                .shares
                .lock()
                .unwrap()
                .record_dataset_snapshot(datasets);
            let locked = state.shares.lock().unwrap().apply_locked_state(datasets);
            if !locked.is_empty() {
                tracing::warn!(
                    "skipping shares on locked encrypted datasets: {}",
                    locked.join(", ")
                );
            }
        }
        None => match client.list_datasets().await {
            Ok(datasets) => {
                state
                    .shares
                    .lock()
                    .unwrap()
                    .record_dataset_snapshot(&datasets);
                let locked = state.shares.lock().unwrap().apply_locked_state(&datasets);
                if !locked.is_empty() {
                    tracing::warn!(
                        "skipping shares on locked encrypted datasets: {}",
                        locked.join(", ")
                    );
                }
            }
            Err(e) => {
                read_failed = true;
                let locked = state
                    .shares
                    .lock()
                    .unwrap()
                    .withdraw_on_unknown_lock_state();
                tracing::warn!(
                    "could not read dataset encryption state while applying shares; withdrawing {} share(s) whose lock state cannot be verified: {e}",
                    locked.len()
                );
            }
        },
    }

    let bundle = state.shares.lock().unwrap().render_config_bundle();

    // Resolve LDAP group membership BEFORE locking the account store: a
    // std::sync::MutexGuard must never be held across an await (the handler
    // future would stop being Send).
    let nss_groups = ldap_nss_groups(state).await?;
    let (samba_users, nss_passwd, nss_group, nss_shadow) = {
        let store = state.samba_users.lock().unwrap();
        (
            store.render_smbpasswd(),
            store.render_passwd(),
            store.render_group(&nss_groups),
            store.render_shadow(),
        )
    };

    let req = SharesConfigRequest {
        samba_conf: bundle.samba_conf,
        ganesha_conf: bundle.ganesha_conf,
        samba_users,
        nss_passwd,
        nss_group,
        nss_shadow,
        revision: bundle.revision.clone(),
        share_count: bundle.share_count,
    };

    // A failed dataset read re-renders the same fail-closed config every tick.
    // When that content is byte-for-byte the config the node already
    // acknowledged (and nothing is pending), skip the redundant push so a
    // persistently failing agent read does not re-apply an unchanged config
    // every 60 s (FR-ENC-09).
    let fingerprint = config_fingerprint(&req);
    if read_failed {
        let already = state
            .shares
            .lock()
            .unwrap()
            .applied_status_for(&fingerprint)
            .cloned();
        if let Some(status) = already {
            return Ok(status);
        }
    }

    match client.apply_shares_config(&req).await {
        Ok(status) => {
            // The node acknowledged the rendered config, so the locked flags
            // (and any fail-closed withdrawal) now match what it serves, and a
            // later identical fail-closed render can skip a re-push.
            state
                .shares
                .lock()
                .unwrap()
                .record_applied(fingerprint, status.clone());
            Ok(status)
        }
        Err(e) => {
            // Whatever caused the failure (startup, an explicit apply, a
            // mutation, or a lock-state push), keep the apply pending so the
            // periodic tick retries it until the node acknowledges a config
            // (FR-ENC-09). Relying on a locked-flag change alone would leave a
            // startup/explicit apply failure unretried.
            state.shares.lock().unwrap().mark_push_failed();
            tracing::warn!(
                "failed to apply shares config (revision {}): {e}",
                logsafe::field(&bundle.revision)
            );
            Err(e.to_string())
        }
    }
}

/// A stable content fingerprint of the pushed config, excluding the revision
/// (which changes on every render). A failed-read tick that re-renders the same
/// fail-closed config produces the same fingerprint, so an unchanged re-push
/// can be skipped (FR-ENC-09).
fn config_fingerprint(req: &SharesConfigRequest) -> String {
    use sha2::{Digest, Sha256};
    let mut h = Sha256::new();
    for part in [
        &req.samba_conf,
        &req.ganesha_conf,
        &req.samba_users,
        &req.nss_passwd,
        &req.nss_group,
        &req.nss_shadow,
    ] {
        h.update(part.as_bytes());
        h.update(b"\0");
    }
    h.update(req.share_count.to_le_bytes());
    let digest = h.finalize();
    digest.iter().map(|b| format!("{b:02x}")).collect()
}

/// Reduce a member reference (DN or plain uid) to a bare uid.
pub fn extract_uid(dn: &str) -> String {
    let dn = dn.trim();
    if dn.is_empty() {
        return String::new();
    }
    if !dn.contains('=') {
        return dn.to_string();
    }
    let first = dn.split(',').next().unwrap_or("");
    let mut value = first.strip_prefix("uid=").unwrap_or(first).to_string();
    value = value
        .replace("\\2C", ",")
        .replace("\\3D", "=")
        .replace("\\2c", ",")
        .replace("\\3d", "=");
    if let Some(idx) = value.rfind("uid=") {
        value = value[idx + 4..].to_string();
    }
    value.trim().to_string()
}

#[cfg(test)]
mod tests {
    use super::extract_uid;

    #[test]
    fn empty_and_plain_values_are_returned_as_is() {
        assert_eq!(extract_uid(""), "", "an empty DN should stay empty");
        assert_eq!(
            extract_uid("alice"),
            "alice",
            "a bare uid should be returned unchanged"
        );
    }

    #[test]
    fn a_leading_uid_rdn_is_reduced_to_the_uid() {
        assert_eq!(
            extract_uid("uid=alice,ou=people,dc=example,dc=test"),
            "alice",
            "the leading uid RDN should be extracted from a full DN"
        );
    }

    #[test]
    fn surrounding_whitespace_is_trimmed() {
        assert_eq!(
            extract_uid("  uid=alice,ou=people  "),
            "alice",
            "whitespace around a DN should be ignored"
        );
        assert_eq!(
            extract_uid(" alice "),
            "alice",
            "whitespace around a bare uid should be ignored"
        );
    }

    #[test]
    fn a_uid_inside_the_first_rdn_is_extracted() {
        assert_eq!(
            extract_uid("cn=uid=carol,ou=people"),
            "carol",
            "the rfind fallback should extract a uid embedded in the first RDN"
        );
    }

    #[test]
    fn a_cn_first_dn_keeps_the_first_rdn() {
        // Only the first comma-separated RDN is considered; a later uid is
        // not reached by the production contract.
        assert_eq!(
            extract_uid("cn=group,uid=carol,ou=people"),
            "cn=group",
            "a leading cn RDN is returned unchanged"
        );
    }

    #[test]
    fn escaped_dn_values_are_unescaped() {
        assert_eq!(
            extract_uid("uid=weird\\2Cname,ou=people"),
            "weird,name",
            "an escaped comma should be decoded"
        );
        assert_eq!(
            extract_uid("uid=weird\\3Dname,ou=people"),
            "weird=name",
            "an escaped equals sign should be decoded"
        );
        assert_eq!(
            extract_uid("uid=weird\\2cname,ou=people"),
            "weird,name",
            "a lowercase escaped comma should be decoded"
        );
        assert_eq!(
            extract_uid("uid=weird\\3dname,ou=people"),
            "weird=name",
            "a lowercase escaped equals sign should be decoded"
        );
    }
}
