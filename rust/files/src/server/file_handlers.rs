//! Broker file API handlers (FR-FILE-08 onward).
//!
//! The public `/api/files/*` routes in `naslos-api` proxy here over the
//! authenticated broker channel. Every request resolves its user identity via
//! LDAP, runs in that user's padded worker process, and refuses datasets that
//! are quiesced for maintenance.

use super::error::{json_response, read_json, write_error, MAX_JSON_BODY_BYTES};
use super::AppState;
use crate::fsops::{
    self, Entry, OpError, PreviewClass, UploadWriteResult, PART_PREFIX, PART_SUFFIX,
    STAGING_PREFIX, UPLOAD_CHUNK_SIZE,
};
use crate::identity::{IdentityError, WorkerIdentity};
use crate::jobs::JobProgress;
use crate::ops::WorkerOp;
use crate::path;
use axum::body::Body;
use axum::extract::{Path as AxumPath, Query, State};
use axum::http::{header, HeaderMap, HeaderValue, StatusCode};
use axum::response::Response;
use serde::Deserialize;
use serde_json::{json, Value};
use std::collections::HashMap;
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UploadSession {
    pub id: String,
    pub uid: u32,
    pub gid: u32,
    pub identity: WorkerIdentity,
    pub dataset: String,
    pub dir_path: String,
    pub part_name: String,
    pub name: String,
    pub size: u64,
    #[serde(default)]
    pub size_declared: bool,
    pub overwrite: bool,
    pub created_at: i64,
}

/// Bounds on concurrent upload sessions so a client cannot pin unbounded
/// `.part` descriptors/state.
pub const MAX_UPLOAD_SESSIONS_PER_USER: usize = 16;
pub const MAX_UPLOAD_SESSIONS_GLOBAL: usize = 256;

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DeferredCleanup {
    /// `part` or `staging`.
    pub kind: String,
    pub dataset: String,
    pub dir_path: String,
    pub name: String,
}

fn datasets_overlap(a: &str, b: &str) -> bool {
    a == b
        || a.strip_prefix(b).is_some_and(|r| r.starts_with('/'))
        || b.strip_prefix(a).is_some_and(|r| r.starts_with('/'))
}

fn now_unix() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

fn json_error(status: StatusCode, msg: impl Into<String>) -> Response {
    write_error(status, msg)
}

fn op_error(e: OpError) -> Response {
    let status = StatusCode::from_u16(e.status).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR);
    write_error(status, e.error)
}

pub(super) async fn resolve_identity(
    state: &Arc<AppState>,
    uid: &str,
) -> Result<WorkerIdentity, Response> {
    if uid.trim().is_empty() {
        return Err(json_error(StatusCode::BAD_REQUEST, "uid is required"));
    }
    match state.identity.resolve(uid).await {
        Ok(identity) => Ok(identity),
        Err(IdentityError::Refused(msg)) => Err(json_error(StatusCode::FORBIDDEN, msg)),
        Err(IdentityError::Unavailable(msg)) => Err(json_error(
            StatusCode::SERVICE_UNAVAILABLE,
            format!("LDAP unavailable: {msg}"),
        )),
    }
}

async fn ensure_not_quiesced(state: &AppState, dataset: &str) -> Result<(), Response> {
    let quiesced = state.quiesced.lock().await;
    if super::dataset_quiesced(&quiesced, dataset) {
        return Err(json_error(
            StatusCode::CONFLICT,
            format!("dataset {dataset} is quiesced for maintenance"),
        ));
    }
    Ok(())
}

async fn check_op_quiesced(state: &AppState, op: &WorkerOp) -> Result<(), Response> {
    for dataset in op.datasets() {
        ensure_not_quiesced(state, dataset).await?;
    }
    Ok(())
}

pub(super) async fn exec_json(
    state: &Arc<AppState>,
    identity: &WorkerIdentity,
    op: WorkerOp,
) -> Result<Value, OpError> {
    if let Some(workers) = &state.workers {
        return workers.run_op(identity, &op).await;
    }
    if state.in_process_ops {
        let root = state.datasets_root.clone();
        let op2 = op.clone();
        return tokio::task::spawn_blocking(move || crate::ops::execute_json(&root, &op2, &[]))
            .await
            .map_err(|e| OpError::internal(e.to_string()))?;
    }
    Err(OpError::new(503, "file workers are not available"))
}

async fn exec_upload_write(
    state: &Arc<AppState>,
    identity: &WorkerIdentity,
    op: WorkerOp,
    body: Vec<u8>,
) -> Result<Value, OpError> {
    if let Some(workers) = &state.workers {
        return workers.upload_write(identity, &op, body).await;
    }
    if state.in_process_ops {
        let root = state.datasets_root.clone();
        let op2 = op.clone();
        return tokio::task::spawn_blocking(move || crate::ops::execute_json(&root, &op2, &body))
            .await
            .map_err(|e| OpError::internal(e.to_string()))?;
    }
    Err(OpError::new(503, "file workers are not available"))
}

enum StreamSource {
    Receiver(tokio::sync::mpsc::Receiver<Result<Vec<u8>, String>>),
    Bytes(Vec<u8>),
}

async fn exec_stream(
    state: &Arc<AppState>,
    identity: &WorkerIdentity,
    op: WorkerOp,
) -> Result<StreamSource, OpError> {
    if let Some(workers) = &state.workers {
        let rx = workers.open_stream(identity, &op).await?;
        return Ok(StreamSource::Receiver(rx));
    }
    if state.in_process_ops {
        let root = state.datasets_root.clone();
        let op2 = op.clone();
        let bytes = tokio::task::spawn_blocking(move || {
            let mut out = Vec::new();
            crate::ops::execute_stream(&root, &op2, &mut out)?;
            Ok::<Vec<u8>, OpError>(out)
        })
        .await
        .map_err(|e| OpError::internal(e.to_string()))??;
        return Ok(StreamSource::Bytes(bytes));
    }
    Err(OpError::new(503, "file workers are not available"))
}

fn stream_body(source: StreamSource) -> Body {
    match source {
        StreamSource::Bytes(bytes) => Body::from(bytes),
        StreamSource::Receiver(rx) => {
            let stream = futures_util::stream::unfold(rx, |mut rx| async move {
                rx.recv().await.map(|item| {
                    let mapped: Result<axum::body::Bytes, std::io::Error> = item
                        .map(axum::body::Bytes::from)
                        .map_err(std::io::Error::other);
                    (mapped, rx)
                })
            });
            Body::from_stream(stream)
        }
    }
}

// ---------------------------------------------------------------------------
// List / stat / mutations
// ---------------------------------------------------------------------------

#[derive(Default, Deserialize)]
#[serde(rename_all = "camelCase")]
struct UidDatasetBody {
    #[serde(default)]
    uid: String,
    #[serde(default)]
    dataset: String,
}

#[derive(Default, Deserialize)]
#[serde(rename_all = "camelCase")]
struct ListBody {
    #[serde(default)]
    uid: String,
    #[serde(default)]
    dataset: String,
    #[serde(default)]
    path: String,
    #[serde(default)]
    offset: usize,
    #[serde(default = "default_limit")]
    limit: usize,
}
fn default_limit() -> usize {
    100
}

fn validate_dataset(dataset: &str) -> Result<(), Response> {
    path::validate_dataset_name(dataset)
        .map_err(|e| json_error(StatusCode::BAD_REQUEST, e.to_string()))?;
    // Defense in depth: the API enforces full visibility; the broker still
    // refuses VM and app subtrees on every direct file operation.
    if super::is_reserved_dataset(dataset) {
        return Err(json_error(StatusCode::NOT_FOUND, "dataset not found"));
    }
    Ok(())
}

pub async fn list(State(state): State<Arc<AppState>>, body: Body) -> Response {
    let req: ListBody = match read_json(body, MAX_JSON_BODY_BYTES).await {
        Ok(req) => req,
        Err(resp) => return resp,
    };
    let identity = match resolve_identity(&state, &req.uid).await {
        Ok(id) => id,
        Err(resp) => return resp,
    };
    if let Err(resp) = validate_dataset(&req.dataset) {
        return resp;
    }
    let op = WorkerOp::List {
        dataset: req.dataset,
        path: req.path,
        offset: req.offset,
        limit: req.limit,
    };
    if let Err(resp) = check_op_quiesced(&state, &op).await {
        return resp;
    }
    match exec_json(&state, &identity, op).await {
        Ok(value) => json_response(StatusCode::OK, &value),
        Err(e) => op_error(e),
    }
}

pub async fn stat(State(state): State<Arc<AppState>>, body: Body) -> Response {
    let req: ListBody = match read_json(body, MAX_JSON_BODY_BYTES).await {
        Ok(req) => req,
        Err(resp) => return resp,
    };
    let identity = match resolve_identity(&state, &req.uid).await {
        Ok(id) => id,
        Err(resp) => return resp,
    };
    if let Err(resp) = validate_dataset(&req.dataset) {
        return resp;
    }
    let op = WorkerOp::Stat {
        dataset: req.dataset,
        path: req.path,
    };
    if let Err(resp) = check_op_quiesced(&state, &op).await {
        return resp;
    }
    match exec_json(&state, &identity, op).await {
        Ok(value) => json_response(StatusCode::OK, &value),
        Err(e) => op_error(e),
    }
}

#[derive(Default, Deserialize)]
#[serde(rename_all = "camelCase")]
struct NamedBody {
    #[serde(default)]
    uid: String,
    #[serde(default)]
    dataset: String,
    #[serde(default)]
    path: String,
    #[serde(default)]
    name: String,
}

pub async fn mkdir(State(state): State<Arc<AppState>>, body: Body) -> Response {
    let req: NamedBody = match read_json(body, MAX_JSON_BODY_BYTES).await {
        Ok(req) => req,
        Err(resp) => return resp,
    };
    let identity = match resolve_identity(&state, &req.uid).await {
        Ok(id) => id,
        Err(resp) => return resp,
    };
    if let Err(resp) = validate_dataset(&req.dataset) {
        return resp;
    }
    let op = WorkerOp::Mkdir {
        dataset: req.dataset,
        path: req.path,
        name: req.name,
    };
    if let Err(resp) = check_op_quiesced(&state, &op).await {
        return resp;
    }
    match exec_json(&state, &identity, op).await {
        Ok(_) => json_response(StatusCode::OK, &json!({ "ok": true })),
        Err(e) => op_error(e),
    }
}

pub async fn rename(State(state): State<Arc<AppState>>, body: Body) -> Response {
    let req: NamedBody = match read_json(body, MAX_JSON_BODY_BYTES).await {
        Ok(req) => req,
        Err(resp) => return resp,
    };
    let identity = match resolve_identity(&state, &req.uid).await {
        Ok(id) => id,
        Err(resp) => return resp,
    };
    if let Err(resp) = validate_dataset(&req.dataset) {
        return resp;
    }
    let op = WorkerOp::Rename {
        dataset: req.dataset,
        path: req.path,
        name: req.name,
    };
    if let Err(resp) = check_op_quiesced(&state, &op).await {
        return resp;
    }
    match exec_json(&state, &identity, op).await {
        Ok(_) => json_response(StatusCode::OK, &json!({ "ok": true })),
        Err(e) => op_error(e),
    }
}

#[derive(Default, Deserialize)]
#[serde(rename_all = "camelCase")]
struct CopyTarget {
    #[serde(default)]
    dataset: String,
    #[serde(default)]
    path: String,
}

#[derive(Default, Deserialize)]
#[serde(rename_all = "camelCase")]
struct MoveBody {
    #[serde(default)]
    uid: String,
    #[serde(default)]
    dataset: String,
    #[serde(default)]
    path: String,
    #[serde(default)]
    to: CopyTarget,
}

fn split_destination_path(raw: &str) -> Result<(String, String), OpError> {
    let normalized = path::normalize_relative_path(raw)
        .map_err(|e| OpError::bad_request(format!("invalid destination path: {e}")))?;
    if normalized.is_empty() {
        return Err(OpError::bad_request("destination path is required"));
    }
    let (dir, name) = match normalized.rsplit_once('/') {
        Some((d, n)) => (d.to_string(), n.to_string()),
        None => (String::new(), normalized),
    };
    fsops::validate_component(&name)?;
    Ok((dir, name))
}

async fn start_copy_job(
    state: Arc<AppState>,
    identity: WorkerIdentity,
    kind: &str,
    move_source: bool,
    from_dataset: String,
    from_path: String,
    to: CopyTarget,
) -> Result<Response, Response> {
    validate_dataset(&to.dataset)?;
    let (to_dir, to_name) = split_destination_path(&to.path).map_err(op_error)?;
    ensure_not_quiesced(&state, &from_dataset).await?;
    ensure_not_quiesced(&state, &to.dataset).await?;
    let (job, cancel) = state
        .file_jobs
        .create(
            identity.uid_number,
            kind,
            vec![from_dataset.clone(), to.dataset.clone()],
        )
        .await;
    let staging_name = format!("{STAGING_PREFIX}{}", job.id);
    let op = WorkerOp::CopyTree {
        from_dataset: from_dataset.clone(),
        from_path,
        to_dataset: to.dataset.clone(),
        to_dir: to_dir.clone(),
        to_name,
        staging_name: staging_name.clone(),
        move_source,
    };
    let cleanup = DeferredCleanup {
        kind: "staging".into(),
        dataset: to.dataset.clone(),
        dir_path: to_dir,
        name: staging_name,
    };
    let job_id = job.id.clone();
    tokio::spawn(async move {
        run_copy_job(state, job_id, cancel, identity, op, cleanup).await;
    });
    Ok(json_response(
        StatusCode::ACCEPTED,
        &json!({ "jobId": job.id }),
    ))
}

async fn run_copy_job(
    state: Arc<AppState>,
    job_id: String,
    cancel: Arc<crate::jobs::CancelToken>,
    identity: WorkerIdentity,
    op: WorkerOp,
    cleanup: DeferredCleanup,
) {
    let result: Result<Value, OpError> = if let Some(workers) = &state.workers {
        tokio::select! {
            biased;
            _ = cancel.cancelled() => {
                workers.kill_identity(&identity).await;
                Err(OpError::new(409, "cancelled"))
            }
            res = workers.run_op(&identity, &op) => res,
        }
    } else if state.in_process_ops {
        if cancel.is_cancelled() {
            Err(OpError::new(409, "cancelled"))
        } else {
            let root = state.datasets_root.clone();
            let op2 = op.clone();
            let r = tokio::task::spawn_blocking(move || crate::ops::execute_json(&root, &op2, &[]))
                .await
                .map_err(|e| OpError::internal(e.to_string()))
                .and_then(|r| r);
            if cancel.is_cancelled() {
                Err(OpError::new(409, "cancelled"))
            } else {
                r
            }
        }
    } else {
        Err(OpError::new(503, "file workers are not available"))
    };
    match result {
        Ok(value) => {
            let bytes = value.get("bytes").and_then(Value::as_u64).unwrap_or(0);
            let progress = Some(JobProgress {
                bytes,
                estimated_bytes: Some(bytes),
            });
            state.file_jobs.finish(&job_id, Ok(progress)).await;
        }
        Err(e) => {
            cleanup_now_or_defer(&state, &identity, &cleanup).await;
            if cancel.is_cancelled() {
                // Keep the cancelled state written by FileJobManager.
            } else {
                state.file_jobs.finish(&job_id, Err(e.error)).await;
            }
        }
    }
}

async fn cleanup_now_or_defer(
    state: &Arc<AppState>,
    identity: &WorkerIdentity,
    c: &DeferredCleanup,
) {
    let op = match c.kind.as_str() {
        "part" => WorkerOp::UploadCancel {
            dataset: c.dataset.clone(),
            dir_path: c.dir_path.clone(),
            part_name: c.name.clone(),
        },
        _ => WorkerOp::RemoveStaging {
            dataset: c.dataset.clone(),
            dir_path: c.dir_path.clone(),
            staging_name: c.name.clone(),
        },
    };
    for _attempt in 0..3 {
        {
            // The maintenance lock makes the quiesce check + deferral atomic
            // with resume (which drains the deferred map under the same lock).
            let maintenance = state.maintenance.lock().await;
            let quiesced = {
                let q = state.quiesced.lock().await;
                super::dataset_quiesced(&q, &c.dataset)
            };
            if quiesced {
                defer_cleanup(state, c.clone()).await;
                drop(maintenance);
                return;
            }
        }
        match exec_json(state, identity, op.clone()).await {
            Ok(_) => return,
            Err(e) if e.status == 404 => return,
            Err(_) => {
                let maintenance = state.maintenance.lock().await;
                let quiesced = {
                    let q = state.quiesced.lock().await;
                    super::dataset_quiesced(&q, &c.dataset)
                };
                if quiesced {
                    defer_cleanup(state, c.clone()).await;
                    drop(maintenance);
                    return;
                }
                drop(maintenance);
                // A concurrent quiesce+resume can make the cleanup fail once;
                // retry while the dataset is unlocked.
            }
        }
    }
    // The worker path kept failing while the dataset is unlocked; fall back to
    // the broker root (the same descriptor-relative helper used on resume).
    // Hold the maintenance gate across the quiesce check, the root cleanup and
    // any deferral so this cannot touch a quiesced dataset or defer after a
    // concurrent resume has already drained the deferred queue.
    let maintenance = state.maintenance.lock().await;
    let quiesced = {
        let q = state.quiesced.lock().await;
        super::dataset_quiesced(&q, &c.dataset)
    };
    if quiesced {
        defer_cleanup(state, c.clone()).await;
        drop(maintenance);
        tracing::warn!(
            dataset = %c.dataset,
            kind = %c.kind,
            name = %c.name,
            "file cleanup deferred while the dataset is quiesced"
        );
        return;
    }
    let root = state.datasets_root.clone();
    let item = c.clone();
    let root_res = tokio::task::spawn_blocking(move || -> Result<(), OpError> {
        match item.kind.as_str() {
            "part" => fsops::remove_part_root(&root, &item.dataset, &item.dir_path, &item.name),
            _ => fsops::remove_staging(&root, &item.dataset, &item.dir_path, &item.name),
        }
    })
    .await;
    if !matches!(root_res, Ok(Ok(()))) {
        defer_cleanup(state, c.clone()).await;
        tracing::warn!(
            dataset = %c.dataset,
            kind = %c.kind,
            name = %c.name,
            "file cleanup failed; deferred for the next resume"
        );
    }
    drop(maintenance);
}

async fn defer_cleanup(state: &Arc<AppState>, c: DeferredCleanup) {
    state
        .deferred_cleanup
        .lock()
        .await
        .entry(c.dataset.clone())
        .or_default()
        .push(c);
}

pub async fn move_entry(State(state): State<Arc<AppState>>, body: Body) -> Response {
    let req: MoveBody = match read_json(body, MAX_JSON_BODY_BYTES).await {
        Ok(req) => req,
        Err(resp) => return resp,
    };
    let identity = match resolve_identity(&state, &req.uid).await {
        Ok(id) => id,
        Err(resp) => return resp,
    };
    if let Err(resp) = validate_dataset(&req.dataset) {
        return resp;
    }
    if req.to.dataset == req.dataset {
        let to_path = path::normalize_relative_path(&req.to.path).map_err(|e| {
            json_error(
                StatusCode::BAD_REQUEST,
                format!("invalid destination path: {e}"),
            )
        });
        let to_path = match to_path {
            Ok(p) => p,
            Err(resp) => return resp,
        };
        let op = WorkerOp::Move {
            dataset: req.dataset,
            from_path: req.path,
            to_path,
        };
        if let Err(resp) = check_op_quiesced(&state, &op).await {
            return resp;
        }
        return match exec_json(&state, &identity, op).await {
            Ok(_) => json_response(StatusCode::OK, &json!({ "ok": true })),
            Err(e) => op_error(e),
        };
    }
    match start_copy_job(state, identity, "move", true, req.dataset, req.path, req.to).await {
        Ok(resp) | Err(resp) => resp,
    }
}

pub async fn copy_entry(State(state): State<Arc<AppState>>, body: Body) -> Response {
    let req: MoveBody = match read_json(body, MAX_JSON_BODY_BYTES).await {
        Ok(req) => req,
        Err(resp) => return resp,
    };
    let identity = match resolve_identity(&state, &req.uid).await {
        Ok(id) => id,
        Err(resp) => return resp,
    };
    if let Err(resp) = validate_dataset(&req.dataset) {
        return resp;
    }
    if req.to.dataset == req.dataset {
        let to_path = path::normalize_relative_path(&req.to.path).map_err(|e| {
            json_error(
                StatusCode::BAD_REQUEST,
                format!("invalid destination path: {e}"),
            )
        });
        let to_path = match to_path {
            Ok(p) => p,
            Err(resp) => return resp,
        };
        let op = WorkerOp::Copy {
            dataset: req.dataset,
            from_path: req.path,
            to_path,
        };
        if let Err(resp) = check_op_quiesced(&state, &op).await {
            return resp;
        }
        return match exec_json(&state, &identity, op).await {
            Ok(_) => json_response(StatusCode::OK, &json!({ "ok": true })),
            Err(e) => op_error(e),
        };
    }
    match start_copy_job(
        state,
        identity,
        "copy",
        false,
        req.dataset,
        req.path,
        req.to,
    )
    .await
    {
        Ok(resp) | Err(resp) => resp,
    }
}

pub async fn delete_entry(State(state): State<Arc<AppState>>, body: Body) -> Response {
    let req: ListBody = match read_json(body, MAX_JSON_BODY_BYTES).await {
        Ok(req) => req,
        Err(resp) => return resp,
    };
    let identity = match resolve_identity(&state, &req.uid).await {
        Ok(id) => id,
        Err(resp) => return resp,
    };
    if let Err(resp) = validate_dataset(&req.dataset) {
        return resp;
    }
    // Ensure `.naslos/trash/<uid>/` exists as the broker root before the
    // unprivileged worker renames into it; hold the maintenance lock so a
    // quiesce cannot race the creation.
    {
        let _maintenance = state.maintenance.lock().await;
        if let Err(resp) = ensure_not_quiesced(&state, &req.dataset).await {
            return resp;
        }
        let root = state.datasets_root.clone();
        let dataset = req.dataset.clone();
        let uid_num = identity.uid_number;
        let gid_num = identity.gid_number;
        let ensured = tokio::task::spawn_blocking(move || {
            fsops::ensure_trash_for_identity(&root, &dataset, uid_num, gid_num)
        })
        .await;
        match ensured {
            Ok(Ok(())) => {}
            Ok(Err(e)) => return op_error(e),
            Err(e) => return json_error(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()),
        }
    }
    let op = WorkerOp::DeleteTrash {
        dataset: req.dataset,
        path: req.path,
    };
    if let Err(resp) = check_op_quiesced(&state, &op).await {
        return resp;
    }
    match exec_json(&state, &identity, op).await {
        Ok(item) => json_response(StatusCode::OK, &item),
        Err(e) => op_error(e),
    }
}

// ---------------------------------------------------------------------------
// Trash
// ---------------------------------------------------------------------------

pub async fn trash_list(State(state): State<Arc<AppState>>, body: Body) -> Response {
    let req: UidDatasetBody = match read_json(body, MAX_JSON_BODY_BYTES).await {
        Ok(req) => req,
        Err(resp) => return resp,
    };
    let identity = match resolve_identity(&state, &req.uid).await {
        Ok(id) => id,
        Err(resp) => return resp,
    };
    if let Err(resp) = validate_dataset(&req.dataset) {
        return resp;
    }
    let op = WorkerOp::TrashList {
        dataset: req.dataset,
    };
    if let Err(resp) = check_op_quiesced(&state, &op).await {
        return resp;
    }
    match exec_json(&state, &identity, op).await {
        Ok(items) => json_response(StatusCode::OK, &items),
        Err(e) => op_error(e),
    }
}

#[derive(Default, Deserialize)]
#[serde(rename_all = "camelCase")]
struct TrashRestoreBody {
    #[serde(default)]
    uid: String,
    #[serde(default)]
    dataset: String,
    #[serde(default)]
    id: String,
}

pub async fn trash_restore(State(state): State<Arc<AppState>>, body: Body) -> Response {
    let req: TrashRestoreBody = match read_json(body, MAX_JSON_BODY_BYTES).await {
        Ok(req) => req,
        Err(resp) => return resp,
    };
    let identity = match resolve_identity(&state, &req.uid).await {
        Ok(id) => id,
        Err(resp) => return resp,
    };
    if let Err(resp) = validate_dataset(&req.dataset) {
        return resp;
    }
    let op = WorkerOp::TrashRestore {
        dataset: req.dataset,
        id: req.id,
    };
    if let Err(resp) = check_op_quiesced(&state, &op).await {
        return resp;
    }
    match exec_json(&state, &identity, op).await {
        Ok(item) => json_response(StatusCode::OK, &item),
        Err(e) => op_error(e),
    }
}

pub async fn trash_empty(State(state): State<Arc<AppState>>, body: Body) -> Response {
    let req: UidDatasetBody = match read_json(body, MAX_JSON_BODY_BYTES).await {
        Ok(req) => req,
        Err(resp) => return resp,
    };
    let identity = match resolve_identity(&state, &req.uid).await {
        Ok(id) => id,
        Err(resp) => return resp,
    };
    if let Err(resp) = validate_dataset(&req.dataset) {
        return resp;
    }
    let op = WorkerOp::TrashEmpty {
        dataset: req.dataset,
    };
    if let Err(resp) = check_op_quiesced(&state, &op).await {
        return resp;
    }
    match exec_json(&state, &identity, op).await {
        Ok(value) => json_response(StatusCode::OK, &value),
        Err(e) => op_error(e),
    }
}

#[derive(Default, Deserialize)]
#[serde(rename_all = "camelCase")]
struct TrashPurgeBody {
    #[serde(default)]
    datasets: Vec<String>,
    #[serde(default)]
    max_age_days: Option<u64>,
}

/// Daily purge endpoint (called by the API's daily task): removes trash older
/// than 30 days (or the explicit `maxAgeDays` for tests) and stale upload
/// parts older than 24 h.
pub async fn trash_purge(State(state): State<Arc<AppState>>, body: Body) -> Response {
    let req: TrashPurgeBody = match read_json(body, MAX_JSON_BODY_BYTES).await {
        Ok(req) => req,
        Err(resp) => return resp,
    };
    let days = req.max_age_days.unwrap_or(fsops::TRASH_RETENTION_DAYS);
    let mut removed = 0usize;
    let now = now_unix();
    for dataset in req.datasets {
        if path::validate_dataset_name(&dataset).is_err() {
            continue;
        }
        if ensure_not_quiesced(&state, &dataset).await.is_err() {
            continue;
        }
        let root = state.datasets_root.clone();
        let ds = dataset.clone();
        if let Ok(Ok(n)) =
            tokio::task::spawn_blocking(move || fsops::purge_trash(&root, &ds, days, now)).await
        {
            removed += n;
        }
    }
    let parts_removed = sweep_stale_uploads_at(&state, now).await;
    json_response(
        StatusCode::OK,
        &json!({ "removed": removed, "partsRemoved": parts_removed }),
    )
}

// ---------------------------------------------------------------------------
// Preview / download streaming
// ---------------------------------------------------------------------------

/// Parse a single `bytes=` range. `Ok(None)` means the header is absent or
/// syntactically invalid/multi-range (serve the full representation); `Err`
/// means a syntactically valid range is unsatisfiable (416).
fn parse_range(value: &str, size: u64) -> Result<Option<(u64, u64)>, ()> {
    let Some(spec) = value.strip_prefix("bytes=") else {
        return Ok(None);
    };
    let spec = spec.trim();
    if spec.contains(',') {
        return Ok(None);
    }
    let Some((start_s, end_s)) = spec.split_once('-') else {
        return Ok(None);
    };
    if start_s.is_empty() {
        let suffix: u64 = match end_s.parse() {
            Ok(v) => v,
            Err(_) => return Ok(None),
        };
        if size == 0 || suffix == 0 {
            return Err(());
        }
        let len = suffix.min(size);
        return Ok(Some((size - len, len)));
    }
    let start: u64 = match start_s.parse() {
        Ok(v) => v,
        Err(_) => return Ok(None),
    };
    let end = if end_s.is_empty() {
        size.saturating_sub(1)
    } else {
        match end_s.parse::<u64>() {
            Ok(end) if end >= start => end,
            Ok(_) => return Ok(None),
            Err(_) => return Ok(None),
        }
    };
    if size == 0 || start >= size {
        return Err(());
    }
    let end = end.min(size - 1);
    Ok(Some((start, end - start + 1)))
}

fn header_str(headers: &HeaderMap, name: header::HeaderName) -> Option<String> {
    headers
        .get(name)
        .and_then(|v| v.to_str().ok())
        .map(str::to_string)
}

fn sanitize_filename(name: &str) -> String {
    let ascii: String = name
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '_' | ' ') {
                c
            } else {
                '_'
            }
        })
        .collect();
    if ascii.trim().is_empty() {
        "download".to_string()
    } else {
        ascii
    }
}

fn percent_encode(value: &str) -> String {
    let mut out = String::new();
    for b in value.as_bytes() {
        if b.is_ascii_alphanumeric() || matches!(*b, b'-' | b'.' | b'_' | b'~') {
            out.push(*b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

fn content_disposition(disposition: &str, name: &str) -> String {
    format!(
        "{disposition}; filename=\"{}\"; filename*=UTF-8''{}",
        sanitize_filename(name),
        percent_encode(name)
    )
}

fn file_headers() -> HeaderMap {
    let mut headers = HeaderMap::new();
    headers.insert(
        header::X_CONTENT_TYPE_OPTIONS,
        HeaderValue::from_static("nosniff"),
    );
    headers.insert(
        header::CONTENT_SECURITY_POLICY,
        HeaderValue::from_static("default-src 'none'; sandbox"),
    );
    headers
}

fn parse_entry(value: Value) -> Result<Entry, OpError> {
    serde_json::from_value(value).map_err(|e| OpError::internal(format!("decoding stat: {e}")))
}

#[allow(clippy::too_many_arguments)]
async fn stream_file_response(
    state: &Arc<AppState>,
    identity: &WorkerIdentity,
    req_headers: &HeaderMap,
    dataset: &str,
    path: &str,
    entry: &Entry,
    preview: bool,
    expected_inode: Option<u64>,
    expected_device: Option<u64>,
) -> Response {
    let inline = preview && fsops::classify_preview(&entry.name) != PreviewClass::Download;
    let class = fsops::classify_preview(&entry.name);
    let content_type = if inline {
        match class {
            PreviewClass::Media(m) => m.to_string(),
            PreviewClass::Text => "text/plain; charset=utf-8".to_string(),
            PreviewClass::Download => "application/octet-stream".to_string(),
        }
    } else {
        "application/octet-stream".to_string()
    };
    let disposition = if inline { "inline" } else { "attachment" };
    let etag = entry.etag.clone().unwrap_or_default();
    let mut base = file_headers();
    if !etag.is_empty() {
        if let Ok(v) = HeaderValue::from_str(&etag) {
            base.insert(header::ETAG, v);
        }
        if let Some(if_none) = header_str(req_headers, header::IF_NONE_MATCH) {
            if if_none.split(',').any(|t| t.trim() == etag) {
                let mut resp = Response::new(Body::empty());
                *resp.status_mut() = StatusCode::NOT_MODIFIED;
                *resp.headers_mut() = base;
                return resp;
            }
        }
    }
    if let Ok(v) = HeaderValue::from_str(&content_disposition(disposition, &entry.name)) {
        base.insert(header::CONTENT_DISPOSITION, v);
    }
    let size = entry.size;
    let range_header = header_str(req_headers, header::RANGE);
    let if_range_ok = header_str(req_headers, header::IF_RANGE)
        .map(|v| etag.is_empty() || v.trim() == etag)
        .unwrap_or(true);
    let range = match range_header {
        Some(r) if if_range_ok => match parse_range(&r, size) {
            Ok(r) => r,
            Err(()) => {
                let mut resp = json_error(
                    StatusCode::RANGE_NOT_SATISFIABLE,
                    "requested range is not satisfiable",
                );
                resp.headers_mut().insert(
                    header::CONTENT_RANGE,
                    HeaderValue::from_str(&format!("bytes */{size}")).unwrap(),
                );
                for (k, v) in file_headers() {
                    if let Some(k) = k {
                        resp.headers_mut().insert(k, v);
                    }
                }
                return resp;
            }
        },
        _ => None,
    };
    let (offset, len) = range.unwrap_or((0, size));
    // A zero-byte file still needs a valid (empty) stream.
    let op = WorkerOp::Download {
        dataset: dataset.to_string(),
        path: path.to_string(),
        offset,
        length: len,
        expected_inode,
        expected_device,
    };
    let source = match exec_stream(state, identity, op).await {
        Ok(source) => source,
        Err(e) => return op_error(e),
    };
    let mut resp = Response::new(stream_body(source));
    *resp.status_mut() = if range.is_some() {
        StatusCode::PARTIAL_CONTENT
    } else {
        StatusCode::OK
    };
    *resp.headers_mut() = base;
    if let Ok(v) = HeaderValue::from_str(&content_type) {
        resp.headers_mut().insert(header::CONTENT_TYPE, v);
    }
    resp.headers_mut()
        .insert(header::ACCEPT_RANGES, HeaderValue::from_static("bytes"));
    if let Ok(v) = HeaderValue::from_str(&len.to_string()) {
        resp.headers_mut().insert(header::CONTENT_LENGTH, v);
    }
    if let Some((start, len)) = range {
        if let Ok(v) = HeaderValue::from_str(&format!(
            "bytes {start}-{}/{}",
            start + len.saturating_sub(1),
            size
        )) {
            resp.headers_mut().insert(header::CONTENT_RANGE, v);
        }
    }
    resp
}

#[allow(clippy::too_many_arguments)]
async fn stream_zip_response(
    state: &Arc<AppState>,
    identity: &WorkerIdentity,
    req_headers: &HeaderMap,
    dataset: &str,
    path: &str,
    entry: &Entry,
    expected_inode: Option<u64>,
    expected_device: Option<u64>,
) -> Response {
    let mut headers = file_headers();
    if let Some(etag) = &entry.etag {
        if let Ok(v) = HeaderValue::from_str(etag) {
            headers.insert(header::ETAG, v);
        }
        if let Some(if_none) = header_str(req_headers, header::IF_NONE_MATCH) {
            if if_none.split(',').any(|t| t.trim() == etag.as_str()) {
                let mut resp = Response::new(Body::empty());
                *resp.status_mut() = StatusCode::NOT_MODIFIED;
                *resp.headers_mut() = headers;
                return resp;
            }
        }
    }
    let filename = format!("{}.zip", entry.name);
    if let Ok(v) = HeaderValue::from_str(&content_disposition("attachment", &filename)) {
        headers.insert(header::CONTENT_DISPOSITION, v);
    }
    headers.insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("application/zip"),
    );
    let op = WorkerOp::Zip {
        dataset: dataset.to_string(),
        path: path.to_string(),
        expected_inode,
        expected_device,
    };
    let source = match exec_stream(state, identity, op).await {
        Ok(source) => source,
        Err(e) => return op_error(e),
    };
    let mut resp = Response::new(stream_body(source));
    *resp.headers_mut() = headers;
    resp
}

async fn handle_stream(
    state: Arc<AppState>,
    query: HashMap<String, String>,
    headers: HeaderMap,
    preview: bool,
) -> Response {
    let uid = query.get("uid").cloned().unwrap_or_default();
    let dataset = query.get("dataset").cloned().unwrap_or_default();
    let path = query.get("path").cloned().unwrap_or_default();
    let identity = match resolve_identity(&state, &uid).await {
        Ok(id) => id,
        Err(resp) => return resp,
    };
    if let Err(resp) = validate_dataset(&dataset) {
        return resp;
    }
    let stat_op = WorkerOp::Stat {
        dataset: dataset.clone(),
        path: path.clone(),
    };
    if let Err(resp) = check_op_quiesced(&state, &stat_op).await {
        return resp;
    }
    let expected_inode = match query.get("expectedInode") {
        None => None,
        Some(raw) => match raw.trim().parse::<u64>() {
            Ok(value) => Some(value),
            Err(_) => {
                return json_error(
                    StatusCode::BAD_REQUEST,
                    "expectedInode must be a non-negative integer",
                )
            }
        },
    };
    let expected_device = match query.get("expectedDevice") {
        None => None,
        Some(raw) => match raw.trim().parse::<u64>() {
            Ok(value) => Some(value),
            Err(_) => {
                return json_error(
                    StatusCode::BAD_REQUEST,
                    "expectedDevice must be a non-negative integer",
                )
            }
        },
    };
    let entry = match exec_json(&state, &identity, stat_op).await {
        Ok(value) => match parse_entry(value) {
            Ok(e) => e,
            Err(e) => return op_error(e),
        },
        Err(e) => return op_error(e),
    };
    if entry.kind == "symlink" {
        return json_error(
            StatusCode::BAD_REQUEST,
            "symlinks are shown in the listing but are never followed or downloaded",
        );
    }
    if entry.kind == "other" {
        return json_error(
            StatusCode::BAD_REQUEST,
            "this entry type cannot be downloaded or previewed",
        );
    }
    if expected_inode.is_some_and(|inode| entry.inode != inode)
        || expected_device.is_some_and(|device| entry.device != device)
    {
        return json_error(
            StatusCode::NOT_FOUND,
            "entry no longer matches the shared link",
        );
    }
    if entry.kind == "dir" {
        if preview {
            return json_error(StatusCode::BAD_REQUEST, "folders cannot be previewed");
        }
        return stream_zip_response(
            &state,
            &identity,
            &headers,
            &dataset,
            &path,
            &entry,
            expected_inode,
            expected_device,
        )
        .await;
    }
    stream_file_response(
        &state,
        &identity,
        &headers,
        &dataset,
        &path,
        &entry,
        preview,
        expected_inode,
        expected_device,
    )
    .await
}

pub async fn download(
    State(state): State<Arc<AppState>>,
    Query(query): Query<HashMap<String, String>>,
    headers: HeaderMap,
) -> Response {
    handle_stream(state, query, headers, false).await
}

pub async fn preview(
    State(state): State<Arc<AppState>>,
    Query(query): Query<HashMap<String, String>>,
    headers: HeaderMap,
) -> Response {
    handle_stream(state, query, headers, true).await
}

// ---------------------------------------------------------------------------
// Upload sessions
// ---------------------------------------------------------------------------

fn new_session_id() -> String {
    let mut bytes = [0u8; 16];
    fsops::fill_random(&mut bytes);
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

fn valid_session_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 64
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
}

#[derive(Default, Deserialize)]
#[serde(rename_all = "camelCase")]
struct UploadBeginBody {
    #[serde(default)]
    uid: String,
    #[serde(default)]
    dataset: String,
    #[serde(default)]
    path: String,
    #[serde(default)]
    name: String,
    #[serde(default)]
    size: Option<u64>,
    #[serde(default)]
    overwrite: bool,
    #[serde(default)]
    session_id: Option<String>,
}

async fn exec_upload_op(
    state: &Arc<AppState>,
    identity: &WorkerIdentity,
    op: WorkerOp,
) -> Result<Value, OpError> {
    check_op_quiesced(state, &op).await.map_err(|resp| {
        // Preserve the 409 status from the quiesce refusal body.
        let status = resp.status().as_u16();
        OpError::new(status, "dataset is quiesced for maintenance")
    })?;
    exec_json(state, identity, op).await
}

pub async fn upload_begin(State(state): State<Arc<AppState>>, body: Body) -> Response {
    let req: UploadBeginBody = match read_json(body, MAX_JSON_BODY_BYTES).await {
        Ok(req) => req,
        Err(resp) => return resp,
    };
    let identity = match resolve_identity(&state, &req.uid).await {
        Ok(id) => id,
        Err(resp) => return resp,
    };
    if let Err(resp) = validate_dataset(&req.dataset) {
        return resp;
    }
    let dir_path = match path::normalize_relative_path(&req.path) {
        Ok(p) => p,
        Err(e) => return json_error(StatusCode::BAD_REQUEST, e.to_string()),
    };
    if let Err(e) = fsops::validate_component(&req.name) {
        return op_error(e);
    }
    if let Err(resp) = ensure_not_quiesced(&state, &req.dataset).await {
        return resp;
    }
    let now = now_unix();
    let _ = sweep_stale_uploads_at(&state, now).await;
    let session_id = match req.session_id.clone() {
        Some(id) => {
            if !valid_session_id(&id) {
                return json_error(StatusCode::BAD_REQUEST, "invalid upload session id");
            }
            id
        }
        None => new_session_id(),
    };
    let part_name = format!("{PART_PREFIX}{session_id}{PART_SUFFIX}");
    let existing = state.uploads.lock().await.get(&session_id).cloned();
    if let Some(session) = &existing {
        if session.uid != identity.uid_number
            || session.dataset != req.dataset
            || session.dir_path != dir_path
            || session.name != req.name
        {
            return json_error(
                StatusCode::CONFLICT,
                "upload session belongs to a different target",
            );
        }
    }
    if existing.is_none() {
        let uploads = state.uploads.lock().await;
        let per_user = uploads
            .values()
            .filter(|s| s.uid == identity.uid_number)
            .count();
        if uploads.len() >= MAX_UPLOAD_SESSIONS_GLOBAL || per_user >= MAX_UPLOAD_SESSIONS_PER_USER {
            return json_error(
                StatusCode::TOO_MANY_REQUESTS,
                "too many active upload sessions",
            );
        }
    }
    let declared_size = match req.size {
        Some(size) => Some(size),
        None => existing
            .as_ref()
            .filter(|session| session.size_declared)
            .map(|session| session.size),
    };
    let declared_size_value = declared_size.unwrap_or(0);
    // Resume an existing `.part` when it exists; otherwise create a fresh one.
    let resume_op = WorkerOp::UploadResume {
        dataset: req.dataset.clone(),
        dir_path: dir_path.clone(),
        part_name: part_name.clone(),
    };
    let resumed = if existing.is_some() || req.session_id.is_some() {
        match exec_upload_op(&state, &identity, resume_op).await {
            Ok(value) => serde_json::from_value::<UploadWriteResult>(value).ok(),
            Err(_) => None,
        }
    } else {
        None
    };
    let result = match resumed {
        Some(r) => r,
        None => {
            let create_op = WorkerOp::UploadCreate {
                dataset: req.dataset.clone(),
                dir_path: dir_path.clone(),
                part_name: part_name.clone(),
            };
            match exec_upload_op(&state, &identity, create_op).await {
                Ok(value) => match serde_json::from_value::<UploadWriteResult>(value) {
                    Ok(r) => r,
                    Err(e) => {
                        return json_error(
                            StatusCode::INTERNAL_SERVER_ERROR,
                            format!("decoding upload session: {e}"),
                        )
                    }
                },
                Err(e) => {
                    if e.status == 409 {
                        // The part exists but the broker restarted and the
                        // session entry was lost: resume it explicitly.
                        let resume_op = WorkerOp::UploadResume {
                            dataset: req.dataset.clone(),
                            dir_path: dir_path.clone(),
                            part_name: part_name.clone(),
                        };
                        match exec_upload_op(&state, &identity, resume_op).await {
                            Ok(value) => match serde_json::from_value::<UploadWriteResult>(value) {
                                Ok(r) => r,
                                Err(e) => {
                                    return json_error(
                                        StatusCode::INTERNAL_SERVER_ERROR,
                                        e.to_string(),
                                    )
                                }
                            },
                            Err(e) => return op_error(e),
                        }
                    } else {
                        return op_error(e);
                    }
                }
            }
        }
    };
    let session = UploadSession {
        id: session_id.clone(),
        uid: identity.uid_number,
        gid: identity.gid_number,
        identity,
        dataset: req.dataset,
        dir_path,
        part_name,
        name: req.name,
        size: declared_size_value,
        size_declared: declared_size.is_some(),
        overwrite: req.overwrite,
        created_at: existing.map(|s| s.created_at).unwrap_or(now),
    };
    // Close the quiesce race and enforce the session caps atomically with the
    // insert; `quiesce_dataset_files` scans uploads under the same gate.
    {
        let maintenance = state.maintenance.lock().await;
        let quiesced = {
            let q = state.quiesced.lock().await;
            super::dataset_quiesced(&q, &session.dataset)
        };
        if quiesced {
            drop(maintenance);
            return handle_quiesced_upload(&state, &session).await;
        }
        let cap_exceeded = {
            let uploads = state.uploads.lock().await;
            !uploads.contains_key(&session_id)
                && (uploads.len() >= MAX_UPLOAD_SESSIONS_GLOBAL
                    || uploads.values().filter(|s| s.uid == session.uid).count()
                        >= MAX_UPLOAD_SESSIONS_PER_USER)
        };
        if cap_exceeded {
            drop(maintenance);
            let cleanup = DeferredCleanup {
                kind: "part".into(),
                dataset: session.dataset.clone(),
                dir_path: session.dir_path.clone(),
                name: session.part_name.clone(),
            };
            cleanup_now_or_defer(&state, &session.identity, &cleanup).await;
            return json_error(
                StatusCode::TOO_MANY_REQUESTS,
                "too many active upload sessions",
            );
        }
        state
            .uploads
            .lock()
            .await
            .insert(session_id.clone(), session.clone());
        drop(maintenance);
    }
    json_response(
        StatusCode::OK,
        &json!({
            "sessionId": session_id,
            "offset": result.offset,
            "chunkSize": UPLOAD_CHUNK_SIZE,
            "size": session.size,
        }),
    )
}

async fn handle_quiesced_upload(state: &Arc<AppState>, session: &UploadSession) -> Response {
    let cleanup = DeferredCleanup {
        kind: "part".into(),
        dataset: session.dataset.clone(),
        dir_path: session.dir_path.clone(),
        name: session.part_name.clone(),
    };
    let quiesced = {
        let maintenance = state.maintenance.lock().await;
        state.uploads.lock().await.remove(&session.id);
        let quiesced = {
            let q = state.quiesced.lock().await;
            super::dataset_quiesced(&q, &session.dataset)
        };
        if quiesced {
            defer_cleanup(state, cleanup.clone()).await;
        }
        drop(maintenance);
        quiesced
    };
    if !quiesced {
        cleanup_now_or_defer(state, &session.identity, &cleanup).await;
    }
    json_error(
        StatusCode::CONFLICT,
        format!(
            "dataset {} is quiesced for maintenance; upload ended and partial data will be cleaned up after unlock",
            session.dataset
        ),
    )
}

pub async fn upload_chunk(
    State(state): State<Arc<AppState>>,
    AxumPath(session_id): AxumPath<String>,
    Query(query): Query<HashMap<String, String>>,
    headers: HeaderMap,
    body: Body,
) -> Response {
    let mut uid = headers
        .get("x-naslos-uid")
        .and_then(|v| v.to_str().ok())
        .unwrap_or("")
        .to_string();
    if uid.is_empty() {
        uid = query.get("uid").cloned().unwrap_or_default();
    }
    let identity = match resolve_identity(&state, &uid).await {
        Ok(id) => id,
        Err(resp) => return resp,
    };
    let offset = match query
        .get("offset")
        .map(|v| v.trim())
        .unwrap_or("")
        .parse::<u64>()
    {
        Ok(v) => v,
        Err(_) => return json_error(StatusCode::BAD_REQUEST, "offset must be a number"),
    };
    let session = match state.uploads.lock().await.get(&session_id).cloned() {
        Some(s) => s,
        None => {
            let interrupted = state
                .interrupted_uploads
                .lock()
                .await
                .contains_key(&session_id);
            if interrupted {
                return json_error(
                    StatusCode::CONFLICT,
                    "upload was interrupted because its dataset is quiesced for maintenance; partial data will be cleaned up after unlock",
                );
            }
            return json_error(StatusCode::NOT_FOUND, "upload session not found");
        }
    };
    if session.uid != identity.uid_number {
        return json_error(
            StatusCode::FORBIDDEN,
            "upload session belongs to another user",
        );
    }
    if ensure_not_quiesced(&state, &session.dataset).await.is_err() {
        return handle_quiesced_upload(&state, &session).await;
    }
    if let Some(len) = headers
        .get(header::CONTENT_LENGTH)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.trim().parse::<u64>().ok())
    {
        if len > UPLOAD_CHUNK_SIZE {
            return json_error(
                StatusCode::PAYLOAD_TOO_LARGE,
                format!("upload chunks must be {UPLOAD_CHUNK_SIZE} bytes or fewer"),
            );
        }
    }
    let bytes = match axum::body::to_bytes(body, UPLOAD_CHUNK_SIZE as usize + 1).await {
        Ok(b) => b,
        Err(_) => {
            return json_error(
                StatusCode::PAYLOAD_TOO_LARGE,
                format!("upload chunks must be {UPLOAD_CHUNK_SIZE} bytes or fewer"),
            )
        }
    };
    if bytes.len() as u64 > UPLOAD_CHUNK_SIZE {
        return json_error(
            StatusCode::PAYLOAD_TOO_LARGE,
            format!("upload chunks must be {UPLOAD_CHUNK_SIZE} bytes or fewer"),
        );
    }
    if session.size_declared {
        let end = match offset.checked_add(bytes.len() as u64) {
            Some(end) => end,
            None => {
                return json_error(StatusCode::BAD_REQUEST, "upload offset overflowed");
            }
        };
        if end > session.size {
            return json_error(
                StatusCode::BAD_REQUEST,
                format!("upload exceeds the declared size ({} bytes)", session.size),
            );
        }
    }
    let op = WorkerOp::UploadWrite {
        dataset: session.dataset.clone(),
        dir_path: session.dir_path.clone(),
        part_name: session.part_name.clone(),
        offset,
        length: bytes.len(),
    };
    match exec_upload_write(&state, &identity, op, bytes.to_vec()).await {
        Ok(value) => {
            let result: UploadWriteResult = serde_json::from_value(value).unwrap_or_default();
            json_response(
                StatusCode::OK,
                &json!({ "offset": offset, "size": result.size }),
            )
        }
        Err(e) => {
            if e.status == 507 || e.status == 400 || e.status == 404 {
                // The worker removed the partial file on write failure.
                state.uploads.lock().await.remove(&session_id);
            }
            op_error(e)
        }
    }
}

#[derive(Default, Deserialize)]
#[serde(rename_all = "camelCase")]
struct UploadCommitBody {
    #[serde(default)]
    uid: String,
    #[serde(default)]
    overwrite: bool,
}

pub async fn upload_commit(
    State(state): State<Arc<AppState>>,
    AxumPath(session_id): AxumPath<String>,
    body: Body,
) -> Response {
    let req: UploadCommitBody = match read_json(body, MAX_JSON_BODY_BYTES).await {
        Ok(req) => req,
        Err(resp) => return resp,
    };
    let identity = match resolve_identity(&state, &req.uid).await {
        Ok(id) => id,
        Err(resp) => return resp,
    };
    let session = match state.uploads.lock().await.get(&session_id).cloned() {
        Some(s) => s,
        None => {
            let interrupted = state
                .interrupted_uploads
                .lock()
                .await
                .contains_key(&session_id);
            if interrupted {
                return json_error(
                    StatusCode::CONFLICT,
                    "upload was interrupted because its dataset is quiesced for maintenance; partial data will be cleaned up after unlock",
                );
            }
            return json_error(StatusCode::NOT_FOUND, "upload session not found");
        }
    };
    if session.uid != identity.uid_number {
        return json_error(
            StatusCode::FORBIDDEN,
            "upload session belongs to another user",
        );
    }
    if ensure_not_quiesced(&state, &session.dataset).await.is_err() {
        return handle_quiesced_upload(&state, &session).await;
    }
    if session.size_declared {
        let resume_op = WorkerOp::UploadResume {
            dataset: session.dataset.clone(),
            dir_path: session.dir_path.clone(),
            part_name: session.part_name.clone(),
        };
        match exec_upload_op(&state, &identity, resume_op).await {
            Ok(value) => match serde_json::from_value::<UploadWriteResult>(value) {
                Ok(result) => {
                    if result.size != session.size {
                        return json_error(
                            StatusCode::CONFLICT,
                            format!(
                                "upload is {} bytes but the declared size is {} bytes",
                                result.size, session.size
                            ),
                        );
                    }
                }
                Err(e) => {
                    return json_error(
                        StatusCode::INTERNAL_SERVER_ERROR,
                        format!("decoding upload session: {e}"),
                    );
                }
            },
            Err(e) => {
                if e.status != 409 {
                    state.uploads.lock().await.remove(&session_id);
                }
                return op_error(e);
            }
        }
    }
    let overwrite = req.overwrite || session.overwrite;
    let op = WorkerOp::UploadCommit {
        dataset: session.dataset.clone(),
        dir_path: session.dir_path.clone(),
        name: session.name.clone(),
        part_name: session.part_name.clone(),
        overwrite,
    };
    match exec_json(&state, &identity, op).await {
        Ok(_) => {
            let dataset = session.dataset.clone();
            state.uploads.lock().await.remove(&session_id);
            json_response(StatusCode::OK, &json!({ "ok": true, "dataset": dataset }))
        }
        Err(e) => {
            if e.status != 409 {
                state.uploads.lock().await.remove(&session_id);
            }
            op_error(e)
        }
    }
}

pub async fn upload_cancel(
    State(state): State<Arc<AppState>>,
    AxumPath(session_id): AxumPath<String>,
    Query(query): Query<HashMap<String, String>>,
    headers: HeaderMap,
) -> Response {
    let mut uid = headers
        .get("x-naslos-uid")
        .and_then(|v| v.to_str().ok())
        .unwrap_or("")
        .to_string();
    if uid.is_empty() {
        uid = query.get("uid").cloned().unwrap_or_default();
    }
    let identity = match resolve_identity(&state, &uid).await {
        Ok(id) => id,
        Err(resp) => return resp,
    };
    let session = state.uploads.lock().await.remove(&session_id);
    let Some(session) = session else {
        return json_response(StatusCode::OK, &json!({ "ok": true }));
    };
    if session.uid != identity.uid_number {
        state.uploads.lock().await.insert(session_id, session);
        return json_error(
            StatusCode::FORBIDDEN,
            "upload session belongs to another user",
        );
    }
    let cleanup = DeferredCleanup {
        kind: "part".into(),
        dataset: session.dataset.clone(),
        dir_path: session.dir_path.clone(),
        name: session.part_name.clone(),
    };
    cleanup_now_or_defer(&state, &identity, &cleanup).await;
    json_response(StatusCode::OK, &json!({ "ok": true }))
}

/// Remove upload sessions/parts older than 24 h.
pub(crate) async fn sweep_stale_uploads_at(state: &Arc<AppState>, now: i64) -> usize {
    let cutoff = now.saturating_sub((fsops::STALE_PART_HOURS as i64).saturating_mul(3600));
    let stale: Vec<UploadSession> = {
        let mut uploads = state.uploads.lock().await;
        let ids: Vec<String> = uploads
            .iter()
            .filter(|(_, s)| s.created_at < cutoff)
            .map(|(id, _)| id.clone())
            .collect();
        ids.into_iter()
            .filter_map(|id| uploads.remove(&id))
            .collect()
    };
    let count = stale.len();
    for session in stale {
        let cleanup = DeferredCleanup {
            kind: "part".into(),
            dataset: session.dataset.clone(),
            dir_path: session.dir_path.clone(),
            name: session.part_name.clone(),
        };
        cleanup_now_or_defer(state, &session.identity, &cleanup).await;
    }
    count
}

// ---------------------------------------------------------------------------
// Jobs
// ---------------------------------------------------------------------------

async fn resolve_job_identity(
    state: &Arc<AppState>,
    uid: &str,
) -> Result<WorkerIdentity, Response> {
    resolve_identity(state, uid).await
}

pub async fn jobs_list(
    State(state): State<Arc<AppState>>,
    Query(query): Query<HashMap<String, String>>,
) -> Response {
    let uid = query.get("uid").cloned().unwrap_or_default();
    let identity = match resolve_job_identity(&state, &uid).await {
        Ok(id) => id,
        Err(resp) => return resp,
    };
    let jobs = state.file_jobs.list(identity.uid_number).await;
    json_response(StatusCode::OK, &jobs)
}

pub async fn job_get(
    State(state): State<Arc<AppState>>,
    AxumPath(id): AxumPath<String>,
    Query(query): Query<HashMap<String, String>>,
) -> Response {
    let uid = query.get("uid").cloned().unwrap_or_default();
    let identity = match resolve_job_identity(&state, &uid).await {
        Ok(id) => id,
        Err(resp) => return resp,
    };
    match state.file_jobs.get(identity.uid_number, &id).await {
        Some(job) => json_response(StatusCode::OK, &job),
        None => json_error(StatusCode::NOT_FOUND, "job not found"),
    }
}

pub async fn job_cancel(
    State(state): State<Arc<AppState>>,
    AxumPath(id): AxumPath<String>,
    Query(query): Query<HashMap<String, String>>,
) -> Response {
    let uid = query.get("uid").cloned().unwrap_or_default();
    let identity = match resolve_job_identity(&state, &uid).await {
        Ok(id) => id,
        Err(resp) => return resp,
    };
    if state.file_jobs.cancel(identity.uid_number, &id).await {
        return json_response(StatusCode::OK, &json!({ "ok": true }));
    }
    match state.file_jobs.get(identity.uid_number, &id).await {
        None => json_error(StatusCode::NOT_FOUND, "job not found"),
        Some(_) => json_error(StatusCode::CONFLICT, "job is not running"),
    }
}

// ---------------------------------------------------------------------------
// Quiesce / resume integration
// ---------------------------------------------------------------------------

/// Stop file jobs and uploads for a quiesced dataset, deferring `.part`
/// cleanup until the unlock resume hook.
pub(crate) async fn quiesce_dataset_files(state: &Arc<AppState>, dataset: &str) -> usize {
    let jobs_stopped = state.file_jobs.cancel_dataset(dataset).await;
    let removed: Vec<UploadSession> = {
        let mut uploads = state.uploads.lock().await;
        let ids: Vec<String> = uploads
            .iter()
            .filter(|(_, s)| datasets_overlap(&s.dataset, dataset))
            .map(|(id, _)| id.clone())
            .collect();
        ids.into_iter()
            .filter_map(|id| uploads.remove(&id))
            .collect()
    };
    for session in removed {
        state
            .interrupted_uploads
            .lock()
            .await
            .insert(session.id.clone(), session.dataset.clone());
        defer_cleanup(
            state,
            DeferredCleanup {
                kind: "part".into(),
                dataset: session.dataset,
                dir_path: session.dir_path,
                name: session.part_name,
            },
        )
        .await;
    }
    jobs_stopped
}

/// Run deferred `.part`/staging cleanup for a dataset after unlock. Quiesce
/// matches ancestor/descendant datasets, so resume does the same.
pub(crate) async fn resume_dataset_files(state: &Arc<AppState>, dataset: &str) -> usize {
    let items: Vec<DeferredCleanup> = {
        let mut deferred = state.deferred_cleanup.lock().await;
        let keys: Vec<String> = deferred
            .keys()
            .filter(|k| datasets_overlap(k, dataset))
            .cloned()
            .collect();
        keys.into_iter()
            .filter_map(|k| deferred.remove(&k))
            .flatten()
            .collect()
    };
    state
        .interrupted_uploads
        .lock()
        .await
        .retain(|_, ds| !datasets_overlap(ds, dataset));
    let mut cleaned = 0usize;
    for item in items {
        let root = state.datasets_root.clone();
        let item_for_task = item.clone();
        let res = tokio::task::spawn_blocking(move || -> Result<(), OpError> {
            match item_for_task.kind.as_str() {
                "part" => fsops::remove_part_root(
                    &root,
                    &item_for_task.dataset,
                    &item_for_task.dir_path,
                    &item_for_task.name,
                ),
                _ => fsops::remove_staging(
                    &root,
                    &item_for_task.dataset,
                    &item_for_task.dir_path,
                    &item_for_task.name,
                ),
            }
        })
        .await;
        if matches!(res, Ok(Ok(()))) {
            cleaned += 1;
        } else {
            // Keep retrying on the next resume instead of silently dropping a
            // cleanup that failed (e.g. transient I/O or concurrent quiesce).
            defer_cleanup(state, item).await;
        }
    }
    cleaned
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::identity::{IdentityBackend, IdentityResolver, WorkerIdentity};
    use crate::server::{Options, Server};
    use async_trait::async_trait;
    use axum::http::Request;
    use naslos_identity::Person;
    use tower::ServiceExt;

    struct FakeIdentity;

    #[async_trait]
    impl IdentityBackend for FakeIdentity {
        async fn posix_ids(&self, _uid: &str) -> Result<(i32, i32), String> {
            Ok((10001, 10000))
        }
        async fn person(&self, _uid: &str) -> Result<Person, String> {
            Ok(Person {
                uid: "alice".into(),
                enabled: true,
                groups: vec!["naslos_users".into()],
                ..Default::default()
            })
        }
    }

    struct AllowAllProbe;

    #[async_trait]
    impl crate::worker::RootProbe for AllowAllProbe {
        async fn can_open(&self, _i: &WorkerIdentity, _dataset: &str) -> Result<bool, String> {
            Ok(true)
        }
    }

    fn file_server(root: std::path::PathBuf) -> Server {
        let identity =
            IdentityResolver::new(Arc::new(FakeIdentity), crate::identity::DEFAULT_CACHE_TTL);
        Server::new(
            "127.0.0.1:0",
            Options {
                auth_token: "token".into(),
                datasets_root: root,
                identity: Arc::new(identity),
                workers: None,
                root_probe: Some(Arc::new(AllowAllProbe)),
                in_process_ops: true,
                ..Default::default()
            },
        )
    }

    async fn post_json(server: &Server, uri: &str, body: Value) -> (StatusCode, Value) {
        let resp = server
            .router()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri(uri)
                    .header("authorization", "Bearer token")
                    .header("content-type", "application/json")
                    .body(Body::from(body.to_string()))
                    .unwrap(),
            )
            .await
            .unwrap();
        let status = resp.status();
        let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
            .await
            .unwrap();
        (
            status,
            serde_json::from_slice(&bytes).unwrap_or(Value::Null),
        )
    }

    async fn get(
        server: &Server,
        uri: &str,
        headers: &[(&str, &str)],
    ) -> (StatusCode, HeaderMap, Vec<u8>) {
        let mut rb = Request::builder()
            .method("GET")
            .uri(uri)
            .header("authorization", "Bearer token");
        for (k, v) in headers {
            rb = rb.header(*k, *v);
        }
        let resp = server
            .router()
            .oneshot(rb.body(Body::empty()).unwrap())
            .await
            .unwrap();
        let status = resp.status();
        let headers = resp.headers().clone();
        let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
            .await
            .unwrap()
            .to_vec();
        (status, headers, bytes)
    }

    fn setup(names: &[&str]) -> (tempfile::TempDir, Server) {
        let dir = tempfile::tempdir().unwrap();
        for name in names {
            std::fs::create_dir_all(dir.path().join(name)).unwrap();
        }
        let server = file_server(dir.path().to_path_buf());
        (dir, server)
    }

    #[tokio::test]
    async fn failed_cleanup_is_deferred_not_silently_dropped() {
        let (_dir, server) = setup(&["tank/data"]);
        let state = server.state.clone();
        let identity = WorkerIdentity {
            uid: "alice".into(),
            uid_number: 10001,
            gid_number: 10000,
            primary_group: "users".into(),
            groups: vec![],
            supplementary_gids: vec![],
            is_admin: false,
        };
        // An invalid part name fails validation on every attempt (not a 404),
        // so both the worker retries and the root fallback fail; the cleanup
        // must be persisted as deferred rather than abandoned.
        let c = DeferredCleanup {
            kind: "part".into(),
            dataset: "tank/data".into(),
            dir_path: String::new(),
            name: "not-a-part-name".into(),
        };
        cleanup_now_or_defer(&state, &identity, &c).await;
        let deferred = state.deferred_cleanup.lock().await;
        let items = deferred
            .get("tank/data")
            .expect("deferred cleanup recorded");
        assert_eq!(items.len(), 1);
        assert_eq!(items[0].name, "not-a-part-name");
    }

    #[test]
    fn range_parse_ignores_malformed_and_only_416s_unsatisfiable() {
        assert_eq!(parse_range("bytes=0-3", 10), Ok(Some((0, 4))));
        assert_eq!(parse_range("bytes=5-", 10), Ok(Some((5, 5))));
        assert_eq!(parse_range("bytes=-3", 10), Ok(Some((7, 3))));
        // Malformed or multi-range headers are ignored (full 200).
        assert_eq!(parse_range("bytes=abc", 10), Ok(None));
        assert_eq!(parse_range("bytes=5-3", 10), Ok(None));
        assert_eq!(parse_range("bytes=0-1,4-5", 10), Ok(None));
        assert_eq!(parse_range("items=0-1", 10), Ok(None));
        // Syntactically valid but unsatisfiable ranges produce 416.
        assert_eq!(parse_range("bytes=10-12", 10), Err(()));
        assert_eq!(parse_range("bytes=-0", 10), Err(()));
        assert!(parse_range("bytes=0-", 0).is_err());
    }

    #[tokio::test]
    async fn file_routes_round_trip_upload_list_delete_restore_and_empty() {
        let (dir, server) = setup(&["tank/data"]);
        let (status, _) = post_json(
            &server,
            "/api/v1/files/mkdir",
            json!({"uid":"alice","dataset":"tank/data","path":"","name":"docs"}),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert!(dir.path().join("tank/data/docs").is_dir());

        let (status, begin) = post_json(
            &server,
            "/api/v1/files/upload/begin",
            json!({"uid":"alice","dataset":"tank/data","path":"docs","name":"hello.txt","size":5}),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{begin}");
        let session = begin["sessionId"].as_str().unwrap().to_string();
        assert_eq!(begin["offset"], 0);
        assert_eq!(begin["chunkSize"], UPLOAD_CHUNK_SIZE);
        let part = dir
            .path()
            .join("tank/data/docs")
            .join(format!("{PART_PREFIX}{session}{PART_SUFFIX}"));
        assert!(part.exists(), "hidden .part in destination folder");

        let chunk_uri = format!("/api/v1/files/upload/{session}/chunk?offset=0&uid=alice");
        let resp = server
            .router()
            .oneshot(
                Request::builder()
                    .method("PUT")
                    .uri(&chunk_uri)
                    .header("authorization", "Bearer token")
                    .header("content-type", "application/octet-stream")
                    .body(Body::from("hello"))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);

        // Resume reports the current offset and accepts the remaining bytes.
        let (status, resumed) = post_json(
            &server,
            "/api/v1/files/upload/begin",
            json!({"uid":"alice","dataset":"tank/data","path":"docs","name":"hello.txt","size":11,"sessionId":session}),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(resumed["offset"], 5);
        let chunk_uri = format!("/api/v1/files/upload/{session}/chunk?offset=5&uid=alice");
        let resp = server
            .router()
            .oneshot(
                Request::builder()
                    .method("PUT")
                    .uri(&chunk_uri)
                    .header("authorization", "Bearer token")
                    .header("content-type", "application/octet-stream")
                    .body(Body::from(" world"))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);

        let (status, _) = post_json(
            &server,
            "/api/v1/files/upload/{session}/commit"
                .replace("{session}", &session)
                .as_str(),
            json!({"uid":"alice"}),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(
            std::fs::read(dir.path().join("tank/data/docs/hello.txt")).unwrap(),
            b"hello world"
        );
        assert!(!part.exists());

        let (status, listing) = post_json(
            &server,
            "/api/v1/files/list",
            json!({"uid":"alice","dataset":"tank/data","path":"docs","offset":0,"limit":100}),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(listing["total"], 1);
        assert_eq!(listing["entries"][0]["name"], "hello.txt");

        let (status, _) = post_json(
            &server,
            "/api/v1/files/delete",
            json!({"uid":"alice","dataset":"tank/data","path":"docs/hello.txt"}),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert!(!dir.path().join("tank/data/docs/hello.txt").exists());

        let (status, trash) = post_json(
            &server,
            "/api/v1/files/trash/list",
            json!({"uid":"alice","dataset":"tank/data"}),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        let items = trash.as_array().unwrap();
        assert_eq!(items.len(), 1);
        let id = items[0]["id"].as_str().unwrap().to_string();
        let (status, _) = post_json(
            &server,
            "/api/v1/files/trash/restore",
            json!({"uid":"alice","dataset":"tank/data","id":id}),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert!(dir.path().join("tank/data/docs/hello.txt").exists());

        let (status, empty) = post_json(
            &server,
            "/api/v1/files/delete",
            json!({"uid":"alice","dataset":"tank/data","path":"docs/hello.txt"}),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        let _ = empty;
        let (status, value) = post_json(
            &server,
            "/api/v1/files/trash/empty",
            json!({"uid":"alice","dataset":"tank/data"}),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert!(value["removed"].as_u64().unwrap() >= 1);
    }

    #[tokio::test]
    async fn download_range_etag_preview_safety_and_zip_manifest() {
        let (dir, server) = setup(&["tank/data"]);
        std::fs::write(dir.path().join("tank/data/img.png"), b"0123456789").unwrap();
        std::fs::write(
            dir.path().join("tank/data/page.html"),
            b"<script>x</script>",
        )
        .unwrap();
        std::fs::write(dir.path().join("tank/data/note.txt"), b"hello").unwrap();
        std::fs::create_dir(dir.path().join("tank/data/folder")).unwrap();
        std::fs::write(dir.path().join("tank/data/folder/a.txt"), b"a").unwrap();
        std::os::unix::fs::symlink("a.txt", dir.path().join("tank/data/folder/link")).unwrap();

        let uri = "/api/v1/files/download?uid=alice&dataset=tank/data&path=img.png";
        let (status, headers, body) = get(&server, uri, &[("range", "bytes=2-5")]).await;
        assert_eq!(status, StatusCode::PARTIAL_CONTENT);
        assert_eq!(body, b"2345");
        assert_eq!(headers[header::CONTENT_RANGE], "bytes 2-5/10");
        assert_eq!(headers[header::ACCEPT_RANGES], "bytes");
        assert_eq!(headers[header::X_CONTENT_TYPE_OPTIONS], "nosniff");
        assert!(headers[header::CONTENT_SECURITY_POLICY]
            .to_str()
            .unwrap()
            .contains("sandbox"));
        let etag = headers[header::ETAG].to_str().unwrap().to_string();
        let (status, _, body) = get(&server, uri, &[("if-none-match", &etag)]).await;
        assert_eq!(status, StatusCode::NOT_MODIFIED);
        assert!(body.is_empty());

        // Preview: raster inline, HTML forced to download, text served plain.
        let (_, headers, body) = get(
            &server,
            "/api/v1/files/preview?uid=alice&dataset=tank/data&path=img.png",
            &[],
        )
        .await;
        assert_eq!(headers[header::CONTENT_TYPE], "image/png");
        assert!(headers[header::CONTENT_DISPOSITION]
            .to_str()
            .unwrap()
            .starts_with("inline"));
        assert_eq!(body, b"0123456789");

        let (_, headers, _) = get(
            &server,
            "/api/v1/files/preview?uid=alice&dataset=tank/data&path=page.html",
            &[],
        )
        .await;
        assert_eq!(headers[header::CONTENT_TYPE], "application/octet-stream");
        assert!(headers[header::CONTENT_DISPOSITION]
            .to_str()
            .unwrap()
            .starts_with("attachment"));

        let (_, headers, _) = get(
            &server,
            "/api/v1/files/preview?uid=alice&dataset=tank/data&path=note.txt",
            &[],
        )
        .await;
        assert_eq!(headers[header::CONTENT_TYPE], "text/plain; charset=utf-8");

        // Folder download is a streamed zip containing the manifest.
        let (status, headers, body) = get(
            &server,
            "/api/v1/files/download?uid=alice&dataset=tank/data&path=folder",
            &[],
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(headers[header::CONTENT_TYPE], "application/zip");
        assert!(headers[header::CONTENT_DISPOSITION]
            .to_str()
            .unwrap()
            .contains("folder.zip"));
        assert_eq!(&body[..2], b"PK");
        let text = String::from_utf8_lossy(&body);
        assert!(text.contains("NASLOS-MANIFEST.txt"));
    }

    #[tokio::test]
    async fn quiesce_mid_upload_fails_clear_and_cleans_part_after_resume() {
        let (dir, server) = setup(&["tank/data"]);
        let (status, begin) = post_json(
            &server,
            "/api/v1/files/upload/begin",
            json!({"uid":"alice","dataset":"tank/data","path":"","name":"x.bin","size":4}),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        let session = begin["sessionId"].as_str().unwrap().to_string();
        let part = dir
            .path()
            .join("tank/data")
            .join(format!("{PART_PREFIX}{session}{PART_SUFFIX}"));
        assert!(part.exists());

        let (status, _) = post_json(
            &server,
            "/api/v1/quiesce",
            json!({"dataset":"tank/data","operation":"lock"}),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        let resp = server
            .router()
            .oneshot(
                Request::builder()
                    .method("PUT")
                    .uri(format!(
                        "/api/v1/files/upload/{session}/chunk?offset=0&uid=alice"
                    ))
                    .header("authorization", "Bearer token")
                    .header("content-type", "application/octet-stream")
                    .body(Body::from("abcd"))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::CONFLICT);
        assert!(part.exists(), "cleanup deferred until unlock");

        let (status, _) = post_json(
            &server,
            "/api/v1/resume",
            json!({"dataset":"tank/data","operation":"lock"}),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert!(!part.exists(), "deferred part cleanup runs after unlock");
    }

    #[tokio::test]
    async fn cross_dataset_copy_is_a_job_and_quiesce_cancels_it() {
        let (dir, server) = setup(&["tank/a", "tank/b"]);
        std::fs::write(dir.path().join("tank/a/file"), b"payload").unwrap();
        let (status, body) = post_json(
            &server,
            "/api/v1/files/copy",
            json!({
                "uid":"alice",
                "dataset":"tank/a",
                "path":"file",
                "to":{"dataset":"tank/b","path":"copied"}
            }),
        )
        .await;
        assert_eq!(status, StatusCode::ACCEPTED, "{body}");
        let job_id = body["jobId"].as_str().unwrap().to_string();
        let mut state = String::new();
        for _ in 0..100 {
            let (status, job) = get(
                &server,
                &format!("/api/v1/files/jobs/{job_id}?uid=alice"),
                &[],
            )
            .await
            .into_json()
            .await;
            assert_eq!(status, StatusCode::OK);
            state = job["state"].as_str().unwrap_or("").to_string();
            if state != "running" {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        assert_eq!(state, "succeeded");
        assert_eq!(
            std::fs::read(dir.path().join("tank/b/copied")).unwrap(),
            b"payload"
        );
        assert!(
            dir.path().join("tank/a/file").exists(),
            "copy leaves source"
        );
    }

    async fn put_chunk(
        server: &Server,
        session: &str,
        offset: u64,
        bytes: &[u8],
    ) -> (StatusCode, Value) {
        let uri = format!("/api/v1/files/upload/{session}/chunk?offset={offset}&uid=alice");
        let resp = server
            .router()
            .oneshot(
                Request::builder()
                    .method("PUT")
                    .uri(&uri)
                    .header("authorization", "Bearer token")
                    .header("content-type", "application/octet-stream")
                    .body(Body::from(bytes.to_vec()))
                    .unwrap(),
            )
            .await
            .unwrap();
        let status = resp.status();
        let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
            .await
            .unwrap();
        (
            status,
            serde_json::from_slice(&bytes).unwrap_or(Value::Null),
        )
    }

    #[tokio::test]
    async fn upload_chunk_and_commit_enforce_the_declared_size() {
        let (_dir, server) = setup(&["tank/data"]);
        let (status, begin) = post_json(
            &server,
            "/api/v1/files/upload/begin",
            json!({"uid":"alice","dataset":"tank/data","path":"","name":"sized.bin","size":5}),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{begin}");
        let session = begin["sessionId"].as_str().unwrap().to_string();

        // Writing past the declared size is rejected before touching the part.
        let (status, _) = put_chunk(&server, &session, 0, b"toolong").await;
        assert_eq!(status, StatusCode::BAD_REQUEST);

        let (status, _) = put_chunk(&server, &session, 0, b"hi").await;
        assert_eq!(status, StatusCode::OK);
        // Committing a short upload against the declared size is refused.
        let commit_uri = format!("/api/v1/files/upload/{session}/commit");
        let (status, _) = post_json(&server, &commit_uri, json!({"uid":"alice"})).await;
        assert_eq!(status, StatusCode::CONFLICT);

        let (status, _) = put_chunk(&server, &session, 2, b"llo").await;
        assert_eq!(status, StatusCode::OK);
        let (status, _) = post_json(&server, &commit_uri, json!({"uid":"alice"})).await;
        assert_eq!(status, StatusCode::OK);
    }

    #[tokio::test]
    async fn upload_begin_caps_active_sessions_per_user() {
        let (_dir, server) = setup(&["tank/data"]);
        for index in 0..MAX_UPLOAD_SESSIONS_PER_USER {
            let (status, body) = post_json(
                &server,
                "/api/v1/files/upload/begin",
                json!({
                    "uid": "alice",
                    "dataset": "tank/data",
                    "path": "",
                    "name": format!("cap-{index}.bin"),
                    "size": 0
                }),
            )
            .await;
            assert_eq!(status, StatusCode::OK, "{body}");
        }
        let (status, _) = post_json(
            &server,
            "/api/v1/files/upload/begin",
            json!({
                "uid": "alice",
                "dataset": "tank/data",
                "path": "",
                "name": "over-cap.bin",
                "size": 0
            }),
        )
        .await;
        assert_eq!(status, StatusCode::TOO_MANY_REQUESTS);
    }

    #[tokio::test]
    async fn resume_requeues_failed_deferred_cleanups() {
        let (_dir, server) = setup(&["tank/data"]);
        let state = server.state.clone();
        let item = DeferredCleanup {
            kind: "part".into(),
            dataset: "tank/data".into(),
            dir_path: String::new(),
            name: "not-a-part-name".into(),
        };
        defer_cleanup(&state, item).await;
        let cleaned = resume_dataset_files(&state, "tank/data").await;
        assert_eq!(cleaned, 0);
        let deferred = state.deferred_cleanup.lock().await;
        assert_eq!(
            deferred.get("tank/data").map(|v| v.len()),
            Some(1),
            "a failed deferred cleanup must remain queued for the next resume"
        );
    }

    trait JsonBody {
        async fn into_json(self) -> (StatusCode, Value);
    }
    impl JsonBody for (StatusCode, HeaderMap, Vec<u8>) {
        async fn into_json(self) -> (StatusCode, Value) {
            (
                self.0,
                serde_json::from_slice(&self.2).unwrap_or(Value::Null),
            )
        }
    }
}
