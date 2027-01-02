//! HTTP handlers (port of the Go `internal/server` handlers).

use super::error::{
    json_response, read_json, sanitize_reason, write_client_error, write_error,
    MAX_JSON_BODY_BYTES, MAX_STREAM_BODY_BYTES,
};
use super::AppState;
use crate::shares::Config;
use crate::zfs::encryption::KeyMaterial;
use crate::zfs::quota::QuotaKind;
use crate::zfs::validation::ZfsError;
use crate::zfs::{
    validate_pool_name, DiskHealth, DiskHealthReport, PoolConfig, SendStreamOptions, SmartInfo,
};
use axum::body::Body;
use axum::extract::{Path, Query, State};
use axum::http::{header, HeaderMap, StatusCode};
use axum::response::Response;
use futures::StreamExt;
use serde::Deserialize;
use serde_json::json;
use std::collections::HashMap;
use std::sync::Arc;
use tokio::io::AsyncWriteExt;

type QueryMap = HashMap<String, String>;

/// Header carrying the raw dataset key for a raw (encrypted) receive. The value
/// is 64 lowercase hex characters and travels only over the authenticated,
/// cluster-internal API→agent channel: never a URL, argv or log line.
pub const RECEIVE_UNLOCK_HEADER: &str = "x-naslos-unlock-key";

/// Decode the 32-byte raw key carried in [`RECEIVE_UNLOCK_HEADER`].
fn decode_key_hex(value: &str) -> Option<Vec<u8>> {
    let bytes = value.as_bytes();
    if bytes.len() != 64 {
        return None;
    }
    let mut key = Vec::with_capacity(32);
    for pair in bytes.chunks(2) {
        let hi = (pair[0] as char).to_digit(16)?;
        let lo = (pair[1] as char).to_digit(16)?;
        key.push(((hi << 4) | lo) as u8);
    }
    Some(key)
}

/// Zeroes raw key bytes on every handler exit path, including early returns.
struct KeyBuffer(Vec<u8>);

impl Drop for KeyBuffer {
    fn drop(&mut self) {
        self.0.fill(0);
    }
}

fn zfs_unavailable() -> Response {
    write_error(
        StatusCode::SERVICE_UNAVAILABLE,
        "ZFS is not available on this node (agent running in degraded mode)",
    )
}

fn backup_unavailable() -> Response {
    write_error(
        StatusCode::SERVICE_UNAVAILABLE,
        "ZFS streaming is not available on this node (agent running in degraded mode)",
    )
}

fn shares_unavailable(what: &str) -> Response {
    write_error(
        StatusCode::SERVICE_UNAVAILABLE,
        format!("{what} is not available on this node (agent running in degraded mode)"),
    )
}

pub async fn health() -> Response {
    json_response(StatusCode::OK, &json!({ "status": "ok" }))
}

// ---- Pools ---------------------------------------------------------------

pub async fn pools_get(
    State(state): State<Arc<AppState>>,
    Query(query): Query<QueryMap>,
) -> Response {
    let Some(zfs) = state.zfs.as_ref() else {
        return zfs_unavailable();
    };
    let strict = match query.get("strict") {
        None => false,
        Some(value) => match value.trim().to_ascii_lowercase().as_str() {
            "true" | "1" | "yes" => true,
            "false" | "0" | "no" => false,
            _ => {
                return write_error(
                    StatusCode::BAD_REQUEST,
                    "strict must be one of true, 1, yes, false, 0 or no",
                );
            }
        },
    };
    let result = if strict {
        zfs.pools_strict().await
    } else {
        zfs.pools().await
    };
    match result {
        Ok(pools) => json_response(StatusCode::OK, &pools),
        Err(e) if strict => {
            let reason = sanitize_reason(&e);
            tracing::error!(error = %e, "strict pool listing failed");
            write_error(StatusCode::BAD_GATEWAY, reason)
        }
        Err(e) => write_client_error(&e),
    }
}

pub async fn pools_post(State(state): State<Arc<AppState>>, body: Body) -> Response {
    let Some(zfs) = state.zfs.as_ref() else {
        return zfs_unavailable();
    };
    let cfg: PoolConfig = match read_json(body, MAX_JSON_BODY_BYTES).await {
        Ok(cfg) => cfg,
        Err(resp) => return resp,
    };
    match zfs.create_pool(&cfg).await {
        Ok(report) => {
            let status = if report.partial {
                "pool created with warnings"
            } else {
                "pool created"
            };
            json_response(
                StatusCode::CREATED,
                &json!({
                    "status": status,
                    "name": cfg.name,
                    "partial": report.partial,
                    "warnings": report.warnings,
                    "repair": report.repair,
                }),
            )
        }
        Err(e) => write_client_error(&e),
    }
}

pub async fn pool_import_get(State(state): State<Arc<AppState>>) -> Response {
    let Some(zfs) = state.zfs.as_ref() else {
        return zfs_unavailable();
    };
    match zfs.list_importable().await {
        Ok(pools) => json_response(StatusCode::OK, &pools),
        Err(e) => write_client_error(&e),
    }
}

#[derive(Default, Deserialize)]
struct ImportRequest {
    #[serde(default)]
    name: String,
    #[serde(default)]
    all: bool,
    /// Explicit confirmation for `zpool import -f`.
    #[serde(default)]
    force: bool,
    /// Must repeat the pool name (or `all`) when `force` is set.
    #[serde(default)]
    confirm: String,
}

pub async fn pool_import_post(State(state): State<Arc<AppState>>, body: Body) -> Response {
    let Some(zfs) = state.zfs.as_ref() else {
        return zfs_unavailable();
    };
    // A malformed body must not degrade to "import every pool": that runs
    // `zpool import -f` across all disks. Import-all is an explicit
    // {"all": true}; a named import is {"name": "<pool>"}.
    let req: ImportRequest = match read_json(body, MAX_JSON_BODY_BYTES).await {
        Ok(req) => req,
        Err(resp) => return resp,
    };
    if req.name.trim().is_empty() && !req.all {
        return write_error(
            StatusCode::BAD_REQUEST,
            "name is required (or set \"all\": true to import every importable pool)",
        );
    }
    if req.force {
        let expected = if req.name.trim().is_empty() {
            "all"
        } else {
            req.name.trim()
        };
        if req.confirm != expected {
            return write_error(
                StatusCode::BAD_REQUEST,
                "a forced import requires confirm=<pool name> (or confirm=all); it can take over a pool another node still serves",
            );
        }
    }
    match zfs.import_pool(&req.name, req.force).await {
        Ok(()) => {
            if req.name.is_empty() {
                json_response(StatusCode::OK, &json!({ "status": "all pools imported" }))
            } else {
                json_response(
                    StatusCode::OK,
                    &json!({ "status": "pool imported", "name": req.name }),
                )
            }
        }
        Err(e) => write_client_error(&e),
    }
}

pub async fn pool_detail_get(
    State(state): State<Arc<AppState>>,
    Path(pool): Path<String>,
) -> Response {
    let Some(zfs) = state.zfs.as_ref() else {
        return zfs_unavailable();
    };
    match zfs.pool_health(&pool).await {
        Ok(health) => json_response(StatusCode::OK, &health),
        Err(e) => write_client_error(&e),
    }
}

pub async fn pool_detail_delete(
    State(state): State<Arc<AppState>>,
    Path(pool): Path<String>,
    Query(query): Query<QueryMap>,
) -> Response {
    let Some(zfs) = state.zfs.as_ref() else {
        return zfs_unavailable();
    };
    // A path parameter is easy to hit by mistake; require the operator to
    // repeat the pool name, and keep `-f` for an explicit force request only.
    if query.get("confirm").map(String::as_str) != Some(pool.as_str()) {
        return write_error(
            StatusCode::BAD_REQUEST,
            "destroying a pool requires confirm=<pool name>",
        );
    }
    let force = query.get("force").map(|v| v == "true").unwrap_or(false);
    match zfs.destroy_pool(&pool, force).await {
        Ok(()) => json_response(
            StatusCode::OK,
            &json!({ "status": "pool destroyed", "name": pool }),
        ),
        Err(e) => write_client_error(&e),
    }
}

#[derive(Default, Deserialize)]
struct PoolDevicesRequest {
    #[serde(default)]
    disks: Vec<String>,
    #[serde(default)]
    topology: String,
    #[serde(default)]
    force: bool,
}

pub async fn pool_devices_get(
    State(state): State<Arc<AppState>>,
    Path(pool): Path<String>,
) -> Response {
    let Some(zfs) = state.zfs.as_ref() else {
        return zfs_unavailable();
    };
    if let Err(e) = validate_pool_name(&pool) {
        return write_error(StatusCode::BAD_REQUEST, e.to_string());
    }
    match zfs.free_disks().await {
        // Go marshalled a nil slice as `null`; an empty list must serialize the
        // same way, so wrap it in an Option.
        Ok(disks) => {
            let disks = if disks.is_empty() { None } else { Some(disks) };
            json_response(StatusCode::OK, &json!({ "pool": pool, "disks": disks }))
        }
        Err(e) => write_client_error(&e),
    }
}

pub async fn pool_devices_post(
    State(state): State<Arc<AppState>>,
    Path(pool): Path<String>,
    body: Body,
) -> Response {
    let Some(zfs) = state.zfs.as_ref() else {
        return zfs_unavailable();
    };
    if let Err(e) = validate_pool_name(&pool) {
        return write_error(StatusCode::BAD_REQUEST, e.to_string());
    }
    let req: PoolDevicesRequest = match read_json(body, MAX_JSON_BODY_BYTES).await {
        Ok(req) => req,
        Err(resp) => return resp,
    };
    match zfs
        .add_vdev(&pool, &req.topology, &req.disks, req.force)
        .await
    {
        Ok(()) => {
            tracing::info!(
                "added {} disk(s) to pool {} (topology {:?}, force {})",
                req.disks.len(),
                pool,
                req.topology,
                req.force
            );
            json_response(
                StatusCode::CREATED,
                &json!({
                    "status": "vdev added",
                    "pool": pool,
                    "topology": req.topology,
                    "disks": req.disks,
                }),
            )
        }
        // The Go handler answers 400 for every AddVDev failure.
        Err(e) => write_error(StatusCode::BAD_REQUEST, e.to_string()),
    }
}

/// `POST /api/v1/pools/{pool}/scrub` — start a scrub. The API refuses when a
/// scrub/resilver is already running; the agent only validates the pool name
/// and runs `zpool scrub`.
pub async fn pool_scrub_post(
    State(state): State<Arc<AppState>>,
    Path(pool): Path<String>,
) -> Response {
    let Some(zfs) = state.zfs.as_ref() else {
        return zfs_unavailable();
    };
    if let Err(e) = validate_pool_name(&pool) {
        return write_error(StatusCode::BAD_REQUEST, e.to_string());
    }
    match zfs.scrub_pool(&pool).await {
        Ok(()) => {
            tracing::info!("started scrub on pool {}", pool);
            json_response(
                StatusCode::ACCEPTED,
                &json!({ "status": "scrub started", "pool": pool }),
            )
        }
        Err(e) => write_client_error(&e),
    }
}

// ---- Topology changes (FR-STO-12/13/14) ---------------------------------

#[derive(Default, Deserialize)]
struct RaidzExpandRequest {
    #[serde(default)]
    vdev: String,
    #[serde(default)]
    disk: String,
    #[serde(default)]
    force: bool,
}

/// `POST /api/v1/pools/{pool}/raidz/expand` — attach one disk to an existing
/// top-level RAIDZ vdev. The API enforces the typed confirmation; the agent
/// re-checks the vdev exists and no scrub/resilver/expansion is running.
pub async fn pool_raidz_expand_post(
    State(state): State<Arc<AppState>>,
    Path(pool): Path<String>,
    body: Body,
) -> Response {
    let Some(zfs) = state.zfs.as_ref() else {
        return zfs_unavailable();
    };
    if let Err(e) = validate_pool_name(&pool) {
        return write_error(StatusCode::BAD_REQUEST, e.to_string());
    }
    let req: RaidzExpandRequest = match read_json(body, MAX_JSON_BODY_BYTES).await {
        Ok(req) => req,
        Err(resp) => return resp,
    };
    match zfs
        .expand_raidz_vdev(&pool, &req.vdev, &req.disk, req.force)
        .await
    {
        Ok(()) => {
            tracing::info!(
                "started raidz expansion of {} in pool {} with {}",
                req.vdev,
                pool,
                req.disk
            );
            json_response(
                StatusCode::ACCEPTED,
                &json!({ "status": "raidz expansion started", "pool": pool, "vdev": req.vdev }),
            )
        }
        Err(e) => write_client_error(&e),
    }
}

#[derive(Default, Deserialize)]
struct SpareRequest {
    #[serde(default)]
    disk: String,
    #[serde(default)]
    force: bool,
}

/// `POST /api/v1/pools/{pool}/spares` — add a hot spare.
pub async fn pool_spare_post(
    State(state): State<Arc<AppState>>,
    Path(pool): Path<String>,
    body: Body,
) -> Response {
    let Some(zfs) = state.zfs.as_ref() else {
        return zfs_unavailable();
    };
    if let Err(e) = validate_pool_name(&pool) {
        return write_error(StatusCode::BAD_REQUEST, e.to_string());
    }
    let req: SpareRequest = match read_json(body, MAX_JSON_BODY_BYTES).await {
        Ok(req) => req,
        Err(resp) => return resp,
    };
    match zfs.add_spare(&pool, &req.disk, req.force).await {
        Ok(()) => {
            tracing::info!("added spare {} to pool {}", req.disk, pool);
            json_response(
                StatusCode::CREATED,
                &json!({
                    "status": "spare added",
                    "pool": pool,
                    "disk": req.disk,
                    // No ZED service runs on Talos; the API health watcher
                    // consumes a spare only when the pool opted in (FR-STO-13).
                    "autoActivated": false
                }),
            )
        }
        Err(e) => write_client_error(&e),
    }
}

/// `DELETE /api/v1/pools/{pool}/spares` — remove an idle hot spare.
pub async fn pool_spare_delete(
    State(state): State<Arc<AppState>>,
    Path(pool): Path<String>,
    body: Body,
) -> Response {
    let Some(zfs) = state.zfs.as_ref() else {
        return zfs_unavailable();
    };
    if let Err(e) = validate_pool_name(&pool) {
        return write_error(StatusCode::BAD_REQUEST, e.to_string());
    }
    let req: SpareRequest = match read_json(body, MAX_JSON_BODY_BYTES).await {
        Ok(req) => req,
        Err(resp) => return resp,
    };
    match zfs.remove_spare(&pool, &req.disk).await {
        Ok(()) => {
            tracing::info!("removed spare {} from pool {}", req.disk, pool);
            json_response(
                StatusCode::OK,
                &json!({ "status": "spare removed", "pool": pool, "disk": req.disk }),
            )
        }
        Err(e) => write_client_error(&e),
    }
}

/// `POST /api/v1/pools/{pool}/cache` — add an L2ARC cache device.
pub async fn pool_cache_post(
    State(state): State<Arc<AppState>>,
    Path(pool): Path<String>,
    body: Body,
) -> Response {
    let Some(zfs) = state.zfs.as_ref() else {
        return zfs_unavailable();
    };
    if let Err(e) = validate_pool_name(&pool) {
        return write_error(StatusCode::BAD_REQUEST, e.to_string());
    }
    let req: SpareRequest = match read_json(body, MAX_JSON_BODY_BYTES).await {
        Ok(req) => req,
        Err(resp) => return resp,
    };
    match zfs.add_cache(&pool, &req.disk, req.force).await {
        Ok(()) => {
            tracing::info!("added cache device {} to pool {}", req.disk, pool);
            json_response(
                StatusCode::CREATED,
                &json!({ "status": "cache added", "pool": pool, "disk": req.disk }),
            )
        }
        Err(e) => write_client_error(&e),
    }
}

/// `DELETE /api/v1/pools/{pool}/cache` — remove an L2ARC cache device.
pub async fn pool_cache_delete(
    State(state): State<Arc<AppState>>,
    Path(pool): Path<String>,
    body: Body,
) -> Response {
    let Some(zfs) = state.zfs.as_ref() else {
        return zfs_unavailable();
    };
    if let Err(e) = validate_pool_name(&pool) {
        return write_error(StatusCode::BAD_REQUEST, e.to_string());
    }
    let req: SpareRequest = match read_json(body, MAX_JSON_BODY_BYTES).await {
        Ok(req) => req,
        Err(resp) => return resp,
    };
    match zfs.remove_cache(&pool, &req.disk).await {
        Ok(()) => {
            tracing::info!("removed cache device {} from pool {}", req.disk, pool);
            json_response(
                StatusCode::OK,
                &json!({ "status": "cache removed", "pool": pool, "disk": req.disk }),
            )
        }
        Err(e) => write_client_error(&e),
    }
}

#[derive(Deserialize)]
struct ArcMaxRequest {
    #[serde(rename = "maxBytes")]
    max_bytes: u64,
}

/// `GET /api/v1/zfs/arc` — read ZFS ARC size, current max, and configured limit.
pub async fn zfs_arc_get(State(state): State<Arc<AppState>>) -> Response {
    let Some(zfs) = state.zfs.as_ref() else {
        return zfs_unavailable();
    };
    match zfs.read_arc_limits() {
        Ok(limits) => json_response(StatusCode::OK, &limits),
        Err(e) => write_client_error(&e),
    }
}

/// `PUT /api/v1/zfs/arc` — set `/sys/module/zfs/parameters/zfs_arc_max`.
pub async fn zfs_arc_put(State(state): State<Arc<AppState>>, body: Body) -> Response {
    let Some(zfs) = state.zfs.as_ref() else {
        return zfs_unavailable();
    };
    let req: ArcMaxRequest = match read_json(body, MAX_JSON_BODY_BYTES).await {
        Ok(req) => req,
        Err(resp) => return resp,
    };
    match zfs.set_arc_max(req.max_bytes) {
        Ok(limits) => {
            tracing::info!("updated zfs_arc_max to {} bytes", req.max_bytes);
            json_response(StatusCode::OK, &limits)
        }
        Err(e) => write_client_error(&e),
    }
}

/// `GET /api/v1/pools/{pool}/spare-autoreplace` — read a pool's opt-in flag
/// (FR-STO-13). A pool with no property reads as OFF.
pub async fn pool_spare_autoreplace_get(
    State(state): State<Arc<AppState>>,
    Path(pool): Path<String>,
) -> Response {
    let Some(zfs) = state.zfs.as_ref() else {
        return zfs_unavailable();
    };
    if let Err(e) = validate_pool_name(&pool) {
        return write_error(StatusCode::BAD_REQUEST, e.to_string());
    }
    match zfs.spare_autoreplace_property(&pool).await {
        Ok(value) => {
            let enabled = crate::zfs::operations::parse_spare_autoreplace(value.as_deref());
            json_response(
                StatusCode::OK,
                &json!({
                    "pool": pool,
                    "property": crate::zfs::operations::SPARE_AUTOREPLACE_PROPERTY,
                    "enabled": enabled,
                    "value": value.unwrap_or_default(),
                }),
            )
        }
        Err(e) => write_client_error(&e),
    }
}

#[derive(Deserialize)]
struct SpareAutoreplaceRequest {
    // Required: a missing or mistyped field must not silently disable
    // auto-replace with `200 {"enabled":false}`.
    enabled: bool,
}

/// `PUT /api/v1/pools/{pool}/spare-autoreplace` — set a pool's opt-in flag.
pub async fn pool_spare_autoreplace_put(
    State(state): State<Arc<AppState>>,
    Path(pool): Path<String>,
    body: Body,
) -> Response {
    let Some(zfs) = state.zfs.as_ref() else {
        return zfs_unavailable();
    };
    if let Err(e) = validate_pool_name(&pool) {
        return write_error(StatusCode::BAD_REQUEST, e.to_string());
    }
    let req: SpareAutoreplaceRequest = match read_json(body, MAX_JSON_BODY_BYTES).await {
        Ok(req) => req,
        Err(resp) => return resp,
    };
    match zfs.set_spare_autoreplace_property(&pool, req.enabled).await {
        Ok(()) => {
            tracing::info!("set spare auto-replace on pool {} to {}", pool, req.enabled);
            json_response(
                StatusCode::OK,
                &json!({
                    "pool": pool,
                    "property": crate::zfs::operations::SPARE_AUTOREPLACE_PROPERTY,
                    "enabled": req.enabled,
                }),
            )
        }
        Err(e) => write_client_error(&e),
    }
}

#[derive(Default, Deserialize)]
struct SpecialRequest {
    #[serde(default)]
    disks: Vec<String>,
    #[serde(default)]
    confirm: String,
}

/// `POST /api/v1/pools/{pool}/special` — add a mirrored special vdev.
pub async fn pool_special_post(
    State(state): State<Arc<AppState>>,
    Path(pool): Path<String>,
    body: Body,
) -> Response {
    let Some(zfs) = state.zfs.as_ref() else {
        return zfs_unavailable();
    };
    if let Err(e) = validate_pool_name(&pool) {
        return write_error(StatusCode::BAD_REQUEST, e.to_string());
    }
    let req: SpecialRequest = match read_json(body, MAX_JSON_BODY_BYTES).await {
        Ok(req) => req,
        Err(resp) => return resp,
    };
    match zfs.add_special_vdev(&pool, &req.disks, &req.confirm).await {
        Ok(()) => {
            tracing::info!("added a special mirror to pool {}", pool);
            json_response(
                StatusCode::CREATED,
                &json!({
                    "status": "special vdev added",
                    "pool": pool,
                    "disks": req.disks
                }),
            )
        }
        Err(e) => write_client_error(&e),
    }
}

#[derive(Default, Deserialize)]
struct LogRequest {
    #[serde(default)]
    disk: String,
    #[serde(default)]
    force: bool,
}

/// `POST /api/v1/pools/{pool}/log` — add one disk as a separate log (SLOG/ZIL)
/// vdev (`zpool add <pool> log <disk>`, FR-STO-15).
pub async fn pool_log_post(
    State(state): State<Arc<AppState>>,
    Path(pool): Path<String>,
    body: Body,
) -> Response {
    let Some(zfs) = state.zfs.as_ref() else {
        return zfs_unavailable();
    };
    if let Err(e) = validate_pool_name(&pool) {
        return write_error(StatusCode::BAD_REQUEST, e.to_string());
    }
    let req: LogRequest = match read_json(body, MAX_JSON_BODY_BYTES).await {
        Ok(req) => req,
        Err(resp) => return resp,
    };
    match zfs.add_log_vdev(&pool, &req.disk, req.force).await {
        Ok(()) => {
            tracing::info!("added log vdev {} to pool {}", req.disk, pool);
            json_response(
                StatusCode::CREATED,
                &json!({ "status": "log vdev added", "pool": pool, "disk": req.disk }),
            )
        }
        Err(e) => write_client_error(&e),
    }
}

/// `DELETE /api/v1/pools/{pool}/log` — remove a plain (unmirrored) log vdev.
pub async fn pool_log_delete(
    State(state): State<Arc<AppState>>,
    Path(pool): Path<String>,
    body: Body,
) -> Response {
    let Some(zfs) = state.zfs.as_ref() else {
        return zfs_unavailable();
    };
    if let Err(e) = validate_pool_name(&pool) {
        return write_error(StatusCode::BAD_REQUEST, e.to_string());
    }
    let req: LogRequest = match read_json(body, MAX_JSON_BODY_BYTES).await {
        Ok(req) => req,
        Err(resp) => return resp,
    };
    match zfs.remove_log_vdev(&pool, &req.disk).await {
        Ok(()) => {
            tracing::info!("removed log vdev {} from pool {}", req.disk, pool);
            json_response(
                StatusCode::OK,
                &json!({ "status": "log vdev removed", "pool": pool, "disk": req.disk }),
            )
        }
        Err(e) => write_client_error(&e),
    }
}

#[derive(Default, Deserialize)]
struct BuddyStoreRequest {
    #[serde(default)]
    dataset: String,
}

/// `POST /api/v1/buddy/store`: validate a receive dataset and hand its root to
/// the API user. The API maps the returned relative path onto its fixed
/// read-write pools mount; no client-supplied host path is ever accepted.
pub async fn buddy_store_post(State(state): State<Arc<AppState>>, body: Body) -> Response {
    let Some(zfs) = state.zfs.as_ref() else {
        return zfs_unavailable();
    };
    let req: BuddyStoreRequest = match read_json(body, MAX_JSON_BODY_BYTES).await {
        Ok(req) => req,
        Err(resp) => return resp,
    };
    if req.dataset.trim().is_empty() {
        return write_error(StatusCode::BAD_REQUEST, "dataset is required");
    }
    match zfs.prepare_buddy_store(&req.dataset).await {
        Ok(store) => {
            tracing::info!(
                "prepared Buddy receive dataset {} ({})",
                store.dataset,
                store.mountpoint
            );
            json_response(StatusCode::OK, &store)
        }
        Err(e) => write_client_error(&e),
    }
}

// ---- Disk replacement and per-vdev lifecycle (FR-STO-16) ------------------

#[derive(Default, Deserialize)]
struct ReplaceRequest {
    #[serde(default)]
    old: String,
    #[serde(default)]
    new: String,
    #[serde(default)]
    force: bool,
}

/// `POST /api/v1/pools/{pool}/replace` — replace a failed member with a whole
/// disk (or itself in place). The API enforces the typed pool-name
/// confirmation; the agent re-checks the member and the new disk guards.
pub async fn pool_replace_post(
    State(state): State<Arc<AppState>>,
    Path(pool): Path<String>,
    body: Body,
) -> Response {
    let Some(zfs) = state.zfs.as_ref() else {
        return zfs_unavailable();
    };
    if let Err(e) = validate_pool_name(&pool) {
        return write_error(StatusCode::BAD_REQUEST, e.to_string());
    }
    let req: ReplaceRequest = match read_json(body, MAX_JSON_BODY_BYTES).await {
        Ok(req) => req,
        Err(resp) => return resp,
    };
    match zfs.replace_disk(&pool, &req.old, &req.new, req.force).await {
        Ok(()) => {
            tracing::info!(
                "started replacement of {} in pool {} with {:?}",
                req.old,
                pool,
                req.new
            );
            json_response(
                StatusCode::ACCEPTED,
                &json!({
                    "status": "replacement started", "pool": pool,
                    "old": req.old, "new": req.new
                }),
            )
        }
        Err(e) => write_client_error(&e),
    }
}

#[derive(Default, Deserialize)]
struct OfflineRequest {
    #[serde(default)]
    disk: String,
    #[serde(default)]
    temporary: bool,
}

/// `POST /api/v1/pools/{pool}/offline` — take a member offline.
pub async fn pool_offline_post(
    State(state): State<Arc<AppState>>,
    Path(pool): Path<String>,
    body: Body,
) -> Response {
    let Some(zfs) = state.zfs.as_ref() else {
        return zfs_unavailable();
    };
    if let Err(e) = validate_pool_name(&pool) {
        return write_error(StatusCode::BAD_REQUEST, e.to_string());
    }
    let req: OfflineRequest = match read_json(body, MAX_JSON_BODY_BYTES).await {
        Ok(req) => req,
        Err(resp) => return resp,
    };
    match zfs.offline_disk(&pool, &req.disk, req.temporary).await {
        Ok(()) => {
            tracing::info!("took {} offline in pool {}", req.disk, pool);
            json_response(
                StatusCode::OK,
                &json!({ "status": "disk offline", "pool": pool, "disk": req.disk }),
            )
        }
        Err(e) => write_client_error(&e),
    }
}

#[derive(Default, Deserialize)]
struct OnlineRequest {
    #[serde(default)]
    disk: String,
    #[serde(default)]
    expand: bool,
}

/// `POST /api/v1/pools/{pool}/online` — bring a member online.
pub async fn pool_online_post(
    State(state): State<Arc<AppState>>,
    Path(pool): Path<String>,
    body: Body,
) -> Response {
    let Some(zfs) = state.zfs.as_ref() else {
        return zfs_unavailable();
    };
    if let Err(e) = validate_pool_name(&pool) {
        return write_error(StatusCode::BAD_REQUEST, e.to_string());
    }
    let req: OnlineRequest = match read_json(body, MAX_JSON_BODY_BYTES).await {
        Ok(req) => req,
        Err(resp) => return resp,
    };
    match zfs.online_disk(&pool, &req.disk, req.expand).await {
        Ok(()) => {
            tracing::info!("brought {} online in pool {}", req.disk, pool);
            json_response(
                StatusCode::OK,
                &json!({ "status": "disk online", "pool": pool, "disk": req.disk }),
            )
        }
        Err(e) => write_client_error(&e),
    }
}

#[derive(Default, Deserialize)]
struct AttachRequest {
    #[serde(default)]
    vdev: String,
    #[serde(default)]
    disk: String,
    #[serde(default)]
    force: bool,
}

/// `POST /api/v1/pools/{pool}/attach` — attach a disk to a mirror vdev.
pub async fn pool_attach_post(
    State(state): State<Arc<AppState>>,
    Path(pool): Path<String>,
    body: Body,
) -> Response {
    let Some(zfs) = state.zfs.as_ref() else {
        return zfs_unavailable();
    };
    if let Err(e) = validate_pool_name(&pool) {
        return write_error(StatusCode::BAD_REQUEST, e.to_string());
    }
    let req: AttachRequest = match read_json(body, MAX_JSON_BODY_BYTES).await {
        Ok(req) => req,
        Err(resp) => return resp,
    };
    match zfs
        .attach_disk(&pool, &req.vdev, &req.disk, req.force)
        .await
    {
        Ok(()) => {
            tracing::info!("attached {} to {} in pool {}", req.disk, req.vdev, pool);
            json_response(
                StatusCode::ACCEPTED,
                &json!({
                    "status": "disk attached", "pool": pool,
                    "vdev": req.vdev, "disk": req.disk
                }),
            )
        }
        Err(e) => write_client_error(&e),
    }
}

#[derive(Default, Deserialize)]
struct DetachRequest {
    #[serde(default)]
    disk: String,
}

/// `POST /api/v1/pools/{pool}/detach` — detach a disk from a mirror vdev.
pub async fn pool_detach_post(
    State(state): State<Arc<AppState>>,
    Path(pool): Path<String>,
    body: Body,
) -> Response {
    let Some(zfs) = state.zfs.as_ref() else {
        return zfs_unavailable();
    };
    if let Err(e) = validate_pool_name(&pool) {
        return write_error(StatusCode::BAD_REQUEST, e.to_string());
    }
    let req: DetachRequest = match read_json(body, MAX_JSON_BODY_BYTES).await {
        Ok(req) => req,
        Err(resp) => return resp,
    };
    match zfs.detach_disk(&pool, &req.disk).await {
        Ok(()) => {
            tracing::info!("detached {} from pool {}", req.disk, pool);
            json_response(
                StatusCode::OK,
                &json!({ "status": "disk detached", "pool": pool, "disk": req.disk }),
            )
        }
        Err(e) => write_client_error(&e),
    }
}

// ---- Datasets ------------------------------------------------------------
pub async fn datasets_all_get(State(state): State<Arc<AppState>>) -> Response {
    let Some(zfs) = state.zfs.as_ref() else {
        return zfs_unavailable();
    };
    match zfs.all_datasets().await {
        Ok(datasets) => json_response(StatusCode::OK, &datasets),
        Err(e) => write_client_error(&e),
    }
}

pub async fn datasets_get(
    State(state): State<Arc<AppState>>,
    Path(rest): Path<String>,
) -> Response {
    let Some(zfs) = state.zfs.as_ref() else {
        return zfs_unavailable();
    };
    if rest.is_empty() {
        return write_error(StatusCode::BAD_REQUEST, "pool name required");
    }
    match zfs.datasets(&rest).await {
        Ok(datasets) => json_response(StatusCode::OK, &datasets),
        Err(e) => write_client_error(&e),
    }
}

/// `/api/v1/datasets/` (empty pool segment): Go's prefix mux matched it and
/// returned 400 `pool name required` before any ZFS-availability check.
pub async fn datasets_get_empty() -> Response {
    write_error(StatusCode::BAD_REQUEST, "pool name required")
}

#[derive(Default, Deserialize)]
struct DatasetCreateRequest {
    #[serde(default)]
    name: String,
    #[serde(default)]
    options: HashMap<String, String>,
    /// Raw key bytes for an encrypted create. Never logged or echoed; the
    /// handler zeroes it after the ZFS call.
    #[serde(default)]
    key: Option<Vec<u8>>,
    /// One-time passphrase for a `keyformat=passphrase` create. Never
    /// persisted, logged or echoed; fed to `zfs create` on stdin.
    #[serde(default)]
    passphrase: Option<String>,
}

pub async fn datasets_post(
    State(state): State<Arc<AppState>>,
    Path(rest): Path<String>,
    body: Body,
) -> Response {
    let Some(zfs) = state.zfs.as_ref() else {
        return zfs_unavailable();
    };
    let mut req: DatasetCreateRequest = match read_json(body, MAX_JSON_BODY_BYTES).await {
        Ok(req) => req,
        Err(resp) => return resp,
    };
    let key = KeyBuffer(req.key.take().unwrap_or_default());
    let passphrase = KeyBuffer(
        req.passphrase
            .take()
            .map(String::into_bytes)
            .unwrap_or_default(),
    );
    let secret = if !key.0.is_empty() && !passphrase.0.is_empty() {
        return write_error(
            StatusCode::BAD_REQUEST,
            "supply either a key or a passphrase, not both",
        );
    } else if !key.0.is_empty() {
        Some(KeyMaterial::Raw(key.0.as_slice()))
    } else if !passphrase.0.is_empty() {
        Some(KeyMaterial::Passphrase(passphrase.0.as_slice()))
    } else {
        None
    };
    let dataset_name = format!("{rest}/{}", req.name);
    let result = zfs
        .create_dataset_with_secret(&dataset_name, &req.options, secret)
        .await;
    match result {
        Ok(()) => {
            tracing::info!("created dataset {}", dataset_name);
            json_response(
                StatusCode::CREATED,
                &json!({ "status": "dataset created", "name": dataset_name }),
            )
        }
        Err(e) => write_client_error(&e),
    }
}

/// `/api/v1/datasets/` POST with an empty pool segment.
pub async fn datasets_post_empty() -> Response {
    write_error(StatusCode::BAD_REQUEST, "pool name required")
}

pub async fn datasets_delete(
    State(state): State<Arc<AppState>>,
    Path(rest): Path<String>,
    Query(query): Query<QueryMap>,
) -> Response {
    let Some(zfs) = state.zfs.as_ref() else {
        return zfs_unavailable();
    };
    let recursive = query.get("recursive").map(|v| v == "true").unwrap_or(false);
    let guid = query
        .get("guid")
        .map(|g| g.trim())
        .filter(|g| !g.is_empty());
    match zfs.destroy_dataset_with_guid(&rest, recursive, guid).await {
        Ok(()) => {
            tracing::info!("destroyed dataset {} (recursive={})", rest, recursive);
            json_response(
                StatusCode::OK,
                &json!({ "status": "dataset destroyed", "name": rest }),
            )
        }
        Err(e) => write_client_error(&e),
    }
}

// ---- Dataset encryption (FR-ENC) -----------------------------------------

pub async fn encryption_status_get(
    State(state): State<Arc<AppState>>,
    Path(dataset): Path<String>,
) -> Response {
    let Some(zfs) = state.zfs.as_ref() else {
        return zfs_unavailable();
    };
    match zfs.encryption_status(&dataset).await {
        Ok(status) => json_response(StatusCode::OK, &status),
        Err(e) => write_client_error(&e),
    }
}

pub async fn encryption_status_get_empty() -> Response {
    write_error(StatusCode::BAD_REQUEST, "dataset is required")
}

#[derive(Default, Deserialize)]
struct EncryptionUnlockRequest {
    #[serde(default)]
    dataset: String,
    /// Raw key bytes. Never logged or echoed.
    #[serde(default)]
    key: Vec<u8>,
    /// One-time passphrase for a passphrase-keyed dataset. Never logged or
    /// echoed; fed to `zfs load-key` on stdin.
    #[serde(default)]
    passphrase: Option<String>,
}

pub async fn encryption_unlock_post(State(state): State<Arc<AppState>>, body: Body) -> Response {
    let Some(zfs) = state.zfs.as_ref() else {
        return zfs_unavailable();
    };
    let mut req: EncryptionUnlockRequest = match read_json(body, MAX_JSON_BODY_BYTES).await {
        Ok(req) => req,
        Err(resp) => return resp,
    };
    let key = KeyBuffer(std::mem::take(&mut req.key));
    let passphrase = KeyBuffer(
        req.passphrase
            .take()
            .map(String::into_bytes)
            .unwrap_or_default(),
    );
    if req.dataset.trim().is_empty() {
        return write_error(StatusCode::BAD_REQUEST, "dataset is required");
    }
    let secret = if !key.0.is_empty() && !passphrase.0.is_empty() {
        return write_error(
            StatusCode::BAD_REQUEST,
            "supply either a key or a passphrase, not both",
        );
    } else if !key.0.is_empty() {
        KeyMaterial::Raw(key.0.as_slice())
    } else if !passphrase.0.is_empty() {
        KeyMaterial::Passphrase(passphrase.0.as_slice())
    } else {
        return write_error(
            StatusCode::BAD_REQUEST,
            "an unlock needs its key or passphrase",
        );
    };
    let dataset = req.dataset.trim().to_string();
    let result = zfs.unlock_dataset(&dataset, secret).await;
    match result {
        Ok(status) => {
            tracing::info!("unlocked dataset {}", dataset);
            json_response(
                StatusCode::OK,
                &json!({ "status": "unlocked", "name": status.name, "keystatus": status.keystatus }),
            )
        }
        Err(e) => write_client_error(&e),
    }
}

#[derive(Default, Deserialize)]
struct EncryptionLockRequest {
    #[serde(default)]
    dataset: String,
}

pub async fn encryption_lock_post(State(state): State<Arc<AppState>>, body: Body) -> Response {
    let Some(zfs) = state.zfs.as_ref() else {
        return zfs_unavailable();
    };
    let req: EncryptionLockRequest = match read_json(body, MAX_JSON_BODY_BYTES).await {
        Ok(req) => req,
        Err(resp) => return resp,
    };
    if req.dataset.trim().is_empty() {
        return write_error(StatusCode::BAD_REQUEST, "dataset is required");
    }
    let dataset = req.dataset.trim().to_string();
    match zfs.lock_dataset(&dataset).await {
        Ok(status) => {
            tracing::info!("locked dataset {}", dataset);
            json_response(
                StatusCode::OK,
                &json!({ "status": "locked", "name": status.name, "keystatus": status.keystatus }),
            )
        }
        Err(e) => write_client_error(&e),
    }
}

#[derive(Default, Deserialize)]
struct EncryptionChangeKeyRequest {
    #[serde(default)]
    dataset: String,
    /// Target key format: `raw` or `passphrase`.
    #[serde(default)]
    keyformat: String,
    /// A new raw key (32 bytes) for a `raw` target. Never logged or echoed.
    #[serde(default)]
    key: Vec<u8>,
    /// A new passphrase for a `passphrase` target. Never logged or echoed;
    /// fed to `zfs change-key` on stdin.
    #[serde(default)]
    passphrase: Option<String>,
}

/// `POST /api/v1/encryption/change-key` — rotate an encryption root's key.
///
/// The API mints the new material (a fresh raw key or the operator's
/// passphrase) and sends it once. A raw key is written to a 0600 tmpfs file; a
/// passphrase is fed to `zfs change-key` on stdin. Neither is logged, echoed or
/// placed in argv. `zfs change-key` rewraps the key without re-encrypting data.
pub async fn encryption_change_key_post(
    State(state): State<Arc<AppState>>,
    body: Body,
) -> Response {
    let Some(zfs) = state.zfs.as_ref() else {
        return zfs_unavailable();
    };
    let mut req: EncryptionChangeKeyRequest = match read_json(body, MAX_JSON_BODY_BYTES).await {
        Ok(req) => req,
        Err(resp) => return resp,
    };
    if req.dataset.trim().is_empty() {
        return write_error(StatusCode::BAD_REQUEST, "dataset is required");
    }
    let dataset = req.dataset.trim().to_string();
    let key = KeyBuffer(std::mem::take(&mut req.key));
    let passphrase = KeyBuffer(
        req.passphrase
            .take()
            .map(String::into_bytes)
            .unwrap_or_default(),
    );
    let key_format = req.keyformat.trim();
    let secret = match key_format {
        "raw" if !key.0.is_empty() && passphrase.0.is_empty() => KeyMaterial::Raw(key.0.as_slice()),
        "passphrase" if !passphrase.0.is_empty() && key.0.is_empty() => {
            KeyMaterial::Passphrase(passphrase.0.as_slice())
        }
        "raw" | "passphrase" => {
            return write_error(
                StatusCode::BAD_REQUEST,
                "supply exactly the key material that matches keyformat",
            )
        }
        _ => {
            return write_error(
                StatusCode::BAD_REQUEST,
                "keyformat must be raw or passphrase",
            )
        }
    };
    match zfs.change_key(&dataset, secret).await {
        Ok(status) => {
            tracing::info!(
                "changed the key of dataset {} to keyformat={}",
                dataset,
                status.key_format
            );
            json_response(
                StatusCode::OK,
                &json!({
                    "status": "key rotated",
                    "name": status.name,
                    // camelCase to match EncryptionStatus's serde rename; the
                    // API deserializes this into `keyFormat`.
                    "keyFormat": status.key_format,
                    "keystatus": status.keystatus
                }),
            )
        }
        Err(e) => write_client_error(&e),
    }
}

// ---- zvols ---------------------------------------------------------------

pub async fn zvols_get(
    State(state): State<Arc<AppState>>,
    Query(query): Query<QueryMap>,
) -> Response {
    let Some(zfs) = state.zfs.as_ref() else {
        return zfs_unavailable();
    };
    let pool = query.get("pool").map(|p| p.trim()).unwrap_or_default();
    let result = if pool.is_empty() {
        zfs.all_zvols().await
    } else {
        zfs.zvols(pool).await
    };
    match result {
        Ok(zvols) => json_response(StatusCode::OK, &zvols),
        Err(e) => write_client_error(&e),
    }
}

#[derive(Default, Deserialize)]
struct ZvolCreateRequest {
    #[serde(default)]
    name: String,
    #[serde(default)]
    size: String,
    #[serde(default)]
    options: HashMap<String, String>,
}

pub async fn zvols_post(State(state): State<Arc<AppState>>, body: Body) -> Response {
    let Some(zfs) = state.zfs.as_ref() else {
        return zfs_unavailable();
    };
    let req: ZvolCreateRequest = match read_json(body, MAX_JSON_BODY_BYTES).await {
        Ok(req) => req,
        Err(resp) => return resp,
    };
    match zfs.create_zvol(&req.name, &req.size, &req.options).await {
        Ok(()) => {
            tracing::info!("created zvol {}", req.name);
            json_response(
                StatusCode::CREATED,
                &json!({ "status": "zvol created", "name": req.name }),
            )
        }
        Err(e) => write_client_error(&e),
    }
}

#[derive(Default, Deserialize)]
struct ZvolResizeRequest {
    #[serde(default)]
    size: String,
}

pub async fn zvols_resize(
    State(state): State<Arc<AppState>>,
    Query(query): Query<QueryMap>,
    body: Body,
) -> Response {
    let Some(zfs) = state.zfs.as_ref() else {
        return zfs_unavailable();
    };
    let name = query.get("name").map(String::as_str).unwrap_or_default();
    if name.trim().is_empty() {
        return write_error(StatusCode::BAD_REQUEST, "zvol name is required");
    }
    let req: ZvolResizeRequest = match read_json(body, MAX_JSON_BODY_BYTES).await {
        Ok(req) => req,
        Err(resp) => return resp,
    };
    match zfs.resize_zvol(name, &req.size).await {
        Ok(()) => {
            tracing::info!("resized zvol {} to {}", name, req.size.trim());
            json_response(
                StatusCode::OK,
                &json!({ "status": "zvol resized", "name": name, "size": req.size.trim() }),
            )
        }
        Err(e) => write_client_error(&e),
    }
}

pub async fn zvols_delete(
    State(state): State<Arc<AppState>>,
    Query(query): Query<QueryMap>,
) -> Response {
    let Some(zfs) = state.zfs.as_ref() else {
        return zfs_unavailable();
    };
    let name = query.get("name").map(String::as_str).unwrap_or_default();
    if name.trim().is_empty() {
        return write_error(StatusCode::BAD_REQUEST, "zvol name is required");
    }
    if query.get("confirm").map(String::as_str) != Some(name) {
        return write_error(
            StatusCode::BAD_REQUEST,
            "destroying a zvol requires confirm=<zvol name>",
        );
    }
    match zfs.destroy_zvol(name).await {
        Ok(()) => {
            tracing::info!("destroyed zvol {}", name);
            json_response(
                StatusCode::OK,
                &json!({ "status": "zvol destroyed", "name": name }),
            )
        }
        Err(e) => write_client_error(&e),
    }
}

// ---- Snapshots -----------------------------------------------------------

pub async fn snapshots_get(
    State(state): State<Arc<AppState>>,
    Path(dataset): Path<String>,
    Query(query): Query<QueryMap>,
) -> Response {
    let Some(zfs) = state.zfs.as_ref() else {
        return zfs_unavailable();
    };
    if query.get("paths").map(String::as_str) == Some("true") {
        // Retention planning needs the full `pool/ds@snap` paths so a
        // recursive snapshot's child entries are visible.
        return match zfs.snapshot_paths(&dataset).await {
            Ok(paths) => json_response(StatusCode::OK, &paths),
            Err(e) => write_client_error(&e),
        };
    }
    match zfs.snapshots(&dataset).await {
        Ok(snaps) => json_response(StatusCode::OK, &snaps),
        Err(e) => write_client_error(&e),
    }
}

/// `/api/v1/snapshots/` (empty dataset segment): Go validated the empty path
/// and returned 400.
pub async fn snapshots_get_empty() -> Response {
    write_error(StatusCode::BAD_REQUEST, "dataset path is required")
}

#[derive(Default, Deserialize)]
struct SnapshotRequest {
    #[serde(default)]
    name: String,
    /// Snapshot child datasets too (`zfs snapshot -r`). Scheduled snapshot
    /// tasks use it; a manual snapshot keeps the default (non-recursive).
    #[serde(default)]
    recursive: bool,
    /// Delete snapshots newer than the target (`zfs rollback -r`). Only the
    /// legacy VM/Buddy recovery callers set it; the dataset rollback route
    /// requires an explicit typed confirmation and passes it only then.
    #[serde(default, rename = "destroyNewer")]
    destroy_newer: bool,
    /// Owning storage schedule when this is a scheduled snapshot. It is
    /// recorded atomically with the snapshot (FR-STO-10/19).
    #[serde(default)]
    schedule: Option<String>,
    /// Explicit acknowledgement that an enabled share serves the dataset
    /// (FR-STO-19). The agent has no share store, so the API enforces the
    /// guard; the field is accepted explicitly for wire compatibility and
    /// audit logging instead of being silently ignored during deserialization.
    #[serde(default, rename = "acknowledgeWriters")]
    acknowledge_writers: bool,
}

#[derive(Default, Deserialize)]
struct DatasetPropertiesRequest {
    #[serde(default)]
    options: HashMap<String, String>,
}

#[derive(Default, Deserialize)]
struct DatasetNameRequest {
    #[serde(default)]
    dataset: String,
}

pub async fn snapshots_post(
    State(state): State<Arc<AppState>>,
    Path(dataset): Path<String>,
    body: Body,
) -> Response {
    let Some(zfs) = state.zfs.as_ref() else {
        return zfs_unavailable();
    };
    let req: SnapshotRequest = match read_json(body, MAX_JSON_BODY_BYTES).await {
        Ok(req) => req,
        Err(resp) => return resp,
    };
    match zfs
        .snapshot_with_schedule(&dataset, &req.name, req.recursive, req.schedule.as_deref())
        .await
    {
        Ok(()) => json_response(
            StatusCode::CREATED,
            &json!({ "status": "snapshot created" }),
        ),
        Err(e) => write_client_error(&e),
    }
}

/// `/api/v1/snapshots/` POST with an empty dataset segment.
pub async fn snapshots_post_empty() -> Response {
    write_error(StatusCode::BAD_REQUEST, "dataset path is required")
}

#[derive(Default, Deserialize)]
struct SnapshotScheduleRequest {
    name: String,
    schedule: String,
    /// Tag the descendant snapshots a recursive snapshot created too.
    #[serde(default)]
    recursive: bool,
}

/// `GET /api/v1/snapshot-properties/{dataset}` — every snapshot under the
/// dataset with its owning storage schedule (`user:naslos:schedule`).
pub async fn snapshot_properties_get(
    State(state): State<Arc<AppState>>,
    Path(dataset): Path<String>,
) -> Response {
    let Some(zfs) = state.zfs.as_ref() else {
        return zfs_unavailable();
    };
    match zfs.snapshot_schedules(&dataset).await {
        Ok(snapshots) => json_response(StatusCode::OK, &snapshots),
        Err(e) => write_client_error(&e),
    }
}

/// `/api/v1/snapshot-properties/` (empty dataset segment).
pub async fn snapshot_properties_get_empty() -> Response {
    write_error(StatusCode::BAD_REQUEST, "dataset path is required")
}

/// `PUT /api/v1/snapshot-properties/{dataset}` — record the owning schedule on
/// one snapshot (or a recursive snapshot's descendants). Only the fixed
/// `user:naslos:schedule` property can be written.
pub async fn snapshot_properties_put(
    State(state): State<Arc<AppState>>,
    Path(dataset): Path<String>,
    body: Body,
) -> Response {
    let Some(zfs) = state.zfs.as_ref() else {
        return zfs_unavailable();
    };
    let req: SnapshotScheduleRequest = match read_json(body, MAX_JSON_BODY_BYTES).await {
        Ok(req) => req,
        Err(resp) => return resp,
    };
    match zfs
        .set_snapshot_schedule(&dataset, &req.name, &req.schedule, req.recursive)
        .await
    {
        Ok(()) => json_response(
            StatusCode::OK,
            &json!({
                "status": "snapshot schedule recorded",
                "dataset": dataset,
                "name": req.name,
                "schedule": req.schedule,
            }),
        ),
        Err(e) => write_client_error(&e),
    }
}

/// `DELETE /api/v1/snapshots/{dataset}?name=<snap>` — destroy one snapshot.
/// The API's retention scheduler is the only caller, and it only passes names
/// it generated (`naslos-*`; legacy `naslos-auto-*` while that compatibility
/// window is open).
pub async fn snapshots_delete(
    State(state): State<Arc<AppState>>,
    Path(dataset): Path<String>,
    Query(query): Query<QueryMap>,
) -> Response {
    let Some(zfs) = state.zfs.as_ref() else {
        return zfs_unavailable();
    };
    let name = query
        .get("name")
        .map(|s| s.trim().to_string())
        .unwrap_or_default();
    if name.is_empty() {
        return write_error(StatusCode::BAD_REQUEST, "name is required");
    }
    match zfs.destroy_snapshot(&dataset, &name).await {
        Ok(()) => json_response(
            StatusCode::OK,
            &json!({ "status": "snapshot destroyed", "dataset": dataset, "name": name }),
        ),
        Err(e) => write_client_error(&e),
    }
}

/// `PUT /api/v1/datasets/{dataset}` — set the editable dataset properties
/// (FR-STO-17). The agent validates the same allow-list as create, so a
/// bypassing caller cannot reach `zfs set` with an arbitrary property.
pub async fn dataset_properties_put(
    State(state): State<Arc<AppState>>,
    Path(dataset): Path<String>,
    body: Body,
) -> Response {
    let Some(zfs) = state.zfs.as_ref() else {
        return zfs_unavailable();
    };
    let req: DatasetPropertiesRequest = match read_json(body, MAX_JSON_BODY_BYTES).await {
        Ok(req) => req,
        Err(resp) => return resp,
    };
    match zfs.set_dataset_properties(&dataset, &req.options).await {
        Ok(()) => json_response(
            StatusCode::OK,
            &json!({ "status": "dataset properties updated", "dataset": dataset }),
        ),
        Err(e) => write_client_error(&e),
    }
}

/// `GET /api/v1/snapshot-details/{dataset}` — snapshots with exact sizes,
/// holds, clones and schedule ownership (FR-STO-18/19).
pub async fn snapshot_details_get(
    State(state): State<Arc<AppState>>,
    Path(dataset): Path<String>,
) -> Response {
    let Some(zfs) = state.zfs.as_ref() else {
        return zfs_unavailable();
    };
    match zfs.snapshot_details(&dataset).await {
        Ok(details) => json_response(StatusCode::OK, &details),
        Err(e) => write_client_error(&e),
    }
}

#[derive(Default, Deserialize)]
struct SnapshotHoldRequest {
    #[serde(default)]
    dataset: String,
    #[serde(default)]
    name: String,
    #[serde(default)]
    tag: String,
}

/// `POST /api/v1/snapshot-holds` — hold a snapshot (FR-STO-18).
pub async fn snapshot_hold_post(State(state): State<Arc<AppState>>, body: Body) -> Response {
    let Some(zfs) = state.zfs.as_ref() else {
        return zfs_unavailable();
    };
    let req: SnapshotHoldRequest = match read_json(body, MAX_JSON_BODY_BYTES).await {
        Ok(req) => req,
        Err(resp) => return resp,
    };
    match zfs.hold_snapshot(&req.dataset, &req.name, &req.tag).await {
        Ok(()) => json_response(
            StatusCode::OK,
            &json!({ "status": "snapshot held", "dataset": req.dataset, "name": req.name, "tag": req.tag }),
        ),
        Err(e) => write_client_error(&e),
    }
}

/// `DELETE /api/v1/snapshot-holds?dataset=&name=&tag=` — release a hold.
pub async fn snapshot_release_delete(
    State(state): State<Arc<AppState>>,
    Query(query): Query<QueryMap>,
) -> Response {
    let Some(zfs) = state.zfs.as_ref() else {
        return zfs_unavailable();
    };
    let dataset = query.get("dataset").cloned().unwrap_or_default();
    let name = query.get("name").cloned().unwrap_or_default();
    let tag = query.get("tag").cloned().unwrap_or_default();
    match zfs.release_snapshot(&dataset, &name, &tag).await {
        Ok(()) => json_response(
            StatusCode::OK,
            &json!({ "status": "snapshot released", "dataset": dataset, "name": name, "tag": tag }),
        ),
        Err(e) => write_client_error(&e),
    }
}

#[derive(Default, Deserialize)]
struct CloneRequest {
    #[serde(default)]
    dataset: String,
    #[serde(default)]
    name: String,
    #[serde(default)]
    target: String,
}

/// `POST /api/v1/snapshot-clone` — clone a snapshot to a new dataset in the
/// same pool (FR-STO-20).
pub async fn snapshot_clone_post(State(state): State<Arc<AppState>>, body: Body) -> Response {
    let Some(zfs) = state.zfs.as_ref() else {
        return zfs_unavailable();
    };
    let req: CloneRequest = match read_json(body, MAX_JSON_BODY_BYTES).await {
        Ok(req) => req,
        Err(resp) => return resp,
    };
    match zfs
        .clone_snapshot(&req.dataset, &req.name, &req.target)
        .await
    {
        Ok(()) => json_response(
            StatusCode::CREATED,
            &json!({ "status": "clone created", "dataset": req.dataset, "name": req.name, "target": req.target }),
        ),
        Err(e) => write_client_error(&e),
    }
}

/// `POST /api/v1/dataset-promote` — promote a clone (FR-STO-20).
pub async fn dataset_promote_post(State(state): State<Arc<AppState>>, body: Body) -> Response {
    let Some(zfs) = state.zfs.as_ref() else {
        return zfs_unavailable();
    };
    let req: DatasetNameRequest = match read_json(body, MAX_JSON_BODY_BYTES).await {
        Ok(req) => req,
        Err(resp) => return resp,
    };
    match zfs.promote_dataset(&req.dataset).await {
        Ok(()) => json_response(
            StatusCode::OK,
            &json!({ "status": "clone promoted", "dataset": req.dataset }),
        ),
        Err(e) => write_client_error(&e),
    }
}

/// `POST /api/v1/rollback/{dataset}` — roll a dataset back to a snapshot
/// (FR-STO-19). `destroyNewer` keeps the legacy `zfs rollback -r` behaviour
/// used by the VM and Buddy recovery paths; without it, newer snapshots are a
/// refusal rather than a silent deletion.
pub async fn rollback_post(
    State(state): State<Arc<AppState>>,
    Path(dataset): Path<String>,
    body: Body,
) -> Response {
    let Some(zfs) = state.zfs.as_ref() else {
        return zfs_unavailable();
    };
    let req: SnapshotRequest = match read_json(body, MAX_JSON_BODY_BYTES).await {
        Ok(req) => req,
        Err(resp) => return resp,
    };
    // `acknowledgeWriters` is validated by the API against its share store; the
    // agent has no share view and only records that the caller acknowledged it.
    tracing::debug!(
        dataset = %dataset,
        acknowledge_writers = req.acknowledge_writers,
        "rollback requested"
    );
    match zfs.rollback(&dataset, &req.name, req.destroy_newer).await {
        Ok(()) => {
            tracing::info!("rolled back {} to snapshot {}", dataset, req.name);
            json_response(
                StatusCode::OK,
                &json!({ "status": "rolled back", "dataset": dataset, "name": req.name }),
            )
        }
        Err(e) => write_client_error(&e),
    }
}

/// `/api/v1/rollback/` POST with an empty dataset segment.
pub async fn rollback_post_empty() -> Response {
    write_error(StatusCode::BAD_REQUEST, "dataset path is required")
}

// ---- Shares --------------------------------------------------------------

#[derive(Default, Deserialize)]
struct SharesConfigRequest {
    #[serde(rename = "sambaConf", default)]
    samba_conf: String,
    #[serde(rename = "ganeshaConf", default)]
    ganesha_conf: String,
    #[serde(rename = "sambaUsers", default)]
    samba_users: String,
    #[serde(rename = "nssPasswd", default)]
    nss_passwd: String,
    #[serde(rename = "nssGroup", default)]
    nss_group: String,
    #[serde(rename = "nssShadow", default)]
    nss_shadow: String,
    #[serde(default)]
    revision: String,
    #[serde(rename = "shareCount", default)]
    share_count: i32,
}

pub async fn shares_config(State(state): State<Arc<AppState>>, body: Body) -> Response {
    let Some(shares) = state.shares.as_ref() else {
        return shares_unavailable("share configuration");
    };
    let req: SharesConfigRequest = match read_json(body, MAX_JSON_BODY_BYTES).await {
        Ok(req) => req,
        Err(resp) => return resp,
    };
    let cfg = Config {
        samba_conf: req.samba_conf,
        ganesha_conf: req.ganesha_conf,
        samba_users: req.samba_users,
        nss_passwd: req.nss_passwd,
        nss_group: req.nss_group,
        nss_shadow: req.nss_shadow,
        revision: req.revision,
        share_count: req.share_count,
    };
    let revision = cfg.revision.clone();
    let share_count = cfg.share_count;
    // shares.apply does synchronous host-filesystem I/O (including fsync);
    // run it off the async worker threads.
    let shares = shares.clone();
    let result = tokio::task::spawn_blocking(move || shares.apply(&cfg)).await;
    match result {
        Ok(Ok(status)) => {
            tracing::info!(
                "applied shares config revision {} ({} enabled shares, {} smb sections, {} nfs exports)",
                revision,
                share_count,
                status.smb_share_count,
                status.nfs_export_count
            );
            json_response(StatusCode::OK, &status)
        }
        Ok(Err(msg)) => write_client_error(&ZfsError::Other(msg)),
        Err(e) => write_client_error(&ZfsError::Other(format!("apply task failed: {e}"))),
    }
}

pub async fn shares_status(State(state): State<Arc<AppState>>) -> Response {
    let Some(shares) = state.shares.as_ref() else {
        return shares_unavailable("share configuration");
    };
    let shares = shares.clone();
    match tokio::task::spawn_blocking(move || shares.status()).await {
        Ok(Ok(status)) => json_response(StatusCode::OK, &status),
        Ok(Err(msg)) => write_client_error(&ZfsError::Other(msg)),
        Err(e) => write_client_error(&ZfsError::Other(format!("status task failed: {e}"))),
    }
}

#[derive(Default, Deserialize)]
struct ShareFolderRequest {
    #[serde(default)]
    path: String,
    #[serde(default)]
    name: String,
}

pub async fn shares_folders_get(
    State(state): State<Arc<AppState>>,
    Query(query): Query<QueryMap>,
) -> Response {
    let Some(shares) = state.shares.as_ref() else {
        return shares_unavailable("share folders");
    };
    let path = query.get("path").cloned().unwrap_or_default();
    let shares = shares.clone();
    let path_for_task = path.clone();
    match tokio::task::spawn_blocking(move || shares.list_folders(&path_for_task)).await {
        Ok(Ok(folders)) => {
            json_response(StatusCode::OK, &json!({ "path": path, "folders": folders }))
        }
        Ok(Err(msg)) => write_error(StatusCode::NOT_FOUND, msg),
        Err(e) => write_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            format!("task failed: {e}"),
        ),
    }
}

pub async fn shares_folders_post(State(state): State<Arc<AppState>>, body: Body) -> Response {
    let Some(shares) = state.shares.as_ref() else {
        return shares_unavailable("share folders");
    };
    let req: ShareFolderRequest = match read_json(body, MAX_JSON_BODY_BYTES).await {
        Ok(req) => req,
        Err(resp) => return resp,
    };
    let shares = shares.clone();
    match tokio::task::spawn_blocking(move || shares.create_folder(&req.path, &req.name)).await {
        Ok(Ok(created)) => {
            tracing::info!("created share folder {}", created);
            json_response(StatusCode::CREATED, &json!({ "path": created }))
        }
        Ok(Err(msg)) => write_error(StatusCode::BAD_REQUEST, msg),
        Err(e) => write_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            format!("task failed: {e}"),
        ),
    }
}

pub async fn shares_folders_delete(
    State(state): State<Arc<AppState>>,
    Query(query): Query<QueryMap>,
) -> Response {
    let Some(shares) = state.shares.as_ref() else {
        return shares_unavailable("share folders");
    };
    let path = query.get("path").cloned().unwrap_or_default();
    let shares = shares.clone();
    let path_for_task = path.clone();
    match tokio::task::spawn_blocking(move || shares.delete_folder(&path_for_task)).await {
        Ok(Ok(())) => {
            tracing::info!("removed share folder {}", path);
            json_response(
                StatusCode::OK,
                &json!({ "status": "folder removed", "path": path }),
            )
        }
        Ok(Err(msg)) => write_error(StatusCode::BAD_REQUEST, msg),
        Err(e) => write_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            format!("task failed: {e}"),
        ),
    }
}

#[derive(Default, Deserialize)]
struct ShareOwnerRequest {
    #[serde(default)]
    path: String,
}

pub async fn shares_dataset_owner_post(State(state): State<Arc<AppState>>, body: Body) -> Response {
    let Some(shares) = state.shares.as_ref() else {
        return shares_unavailable("share folders");
    };
    let req: ShareOwnerRequest = match read_json(body, MAX_JSON_BODY_BYTES).await {
        Ok(req) => req,
        Err(resp) => return resp,
    };
    let shares = shares.clone();
    let path = req.path.clone();
    match tokio::task::spawn_blocking(move || shares.provision_dataset_root(&path)).await {
        Ok(Ok(())) => json_response(
            StatusCode::OK,
            &json!({ "status": "dataset root ownership set", "path": req.path }),
        ),
        Ok(Err(msg)) => write_error(StatusCode::BAD_REQUEST, msg),
        Err(e) => write_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            format!("task failed: {e}"),
        ),
    }
}

#[derive(Default, Deserialize)]
struct AclRequest {
    #[serde(default)]
    path: String,
    #[serde(default)]
    entries: Vec<crate::shares::acl::AclEntry>,
    #[serde(default, rename = "default")]
    default_entries: Option<Vec<crate::shares::acl::AclEntry>>,
    #[serde(default)]
    recursive: bool,
}

pub async fn shares_acl_get(
    State(state): State<Arc<AppState>>,
    Query(query): Query<QueryMap>,
) -> Response {
    let Some(shares) = state.shares.as_ref() else {
        return shares_unavailable("share ACLs");
    };
    let path = query.get("path").cloned().unwrap_or_default();
    // The ACL read awaits host commands; the only blocking std::fs call is a
    // single `symlink_metadata`, so it runs on the handler task directly.
    match shares.read_acl(&path).await {
        Ok(view) => json_response(StatusCode::OK, &view),
        Err(msg) => write_error(StatusCode::BAD_REQUEST, msg),
    }
}

pub async fn shares_acl_put(State(state): State<Arc<AppState>>, body: Body) -> Response {
    let Some(shares) = state.shares.as_ref() else {
        return shares_unavailable("share ACLs");
    };
    let req: AclRequest = match read_json(body, MAX_JSON_BODY_BYTES).await {
        Ok(req) => req,
        Err(resp) => return resp,
    };
    if req.path.trim().is_empty() {
        return write_error(StatusCode::BAD_REQUEST, "path is required");
    }
    let recursive = req.recursive;
    match shares
        .write_acl(
            &req.path,
            &req.entries,
            req.default_entries.as_deref(),
            recursive,
        )
        .await
    {
        Ok(view) => {
            tracing::info!(path = %view.path, recursive, "applied an ACL preset");
            json_response(StatusCode::OK, &view)
        }
        Err(msg) => write_error(StatusCode::BAD_REQUEST, msg),
    }
}

/// `GET /api/v1/shares/acltype?path=…` — read the dataset's ACL type and the
/// descendants a recursive migration would touch (FR-ACL-08). Read-only.
pub async fn shares_acltype_get(
    State(state): State<Arc<AppState>>,
    Query(query): Query<QueryMap>,
) -> Response {
    let Some(shares) = state.shares.as_ref() else {
        return shares_unavailable("share ACLs");
    };
    let path = query.get("path").cloned().unwrap_or_default();
    match shares.read_dataset_acltype(&path).await {
        Ok(view) => json_response(StatusCode::OK, &view),
        Err(msg) => write_error(StatusCode::BAD_REQUEST, msg),
    }
}

#[derive(Default, Deserialize)]
struct AclTypeMigrationRequest {
    #[serde(default)]
    path: String,
    #[serde(default)]
    target: String,
    #[serde(default)]
    recursive: bool,
    /// Optional snapshot name; created before the change so a rollback can
    /// restore the exact prior ACLs.
    #[serde(default)]
    snapshot: String,
}

/// `PUT /api/v1/shares/acltype` — explicitly change a dataset's `acltype`
/// (FR-ACL-08). The caller (API) has already confirmed the conversion limits;
/// the agent still refuses `nfsv4` and an unchanged type, and takes a snapshot
/// for the documented rollback.
pub async fn shares_acltype_put(State(state): State<Arc<AppState>>, body: Body) -> Response {
    let Some(shares) = state.shares.as_ref() else {
        return shares_unavailable("share ACLs");
    };
    let req: AclTypeMigrationRequest = match read_json(body, MAX_JSON_BODY_BYTES).await {
        Ok(req) => req,
        Err(resp) => return resp,
    };
    if req.path.trim().is_empty() {
        return write_error(StatusCode::BAD_REQUEST, "path is required");
    }
    if req.target.trim().is_empty() {
        return write_error(StatusCode::BAD_REQUEST, "target acltype is required");
    }
    match shares
        .migrate_dataset_acltype(&req.path, &req.target, req.recursive, &req.snapshot)
        .await
    {
        Ok(result) => {
            tracing::info!(
                dataset = %result.dataset,
                previous = %result.previous_acltype,
                target = %result.acltype,
                recursive = result.recursive,
                "migrated a dataset ACL type"
            );
            json_response(StatusCode::OK, &result)
        }
        Err(msg) => write_error(StatusCode::BAD_REQUEST, msg),
    }
}

// ---- Backup streams ------------------------------------------------------

pub async fn zfs_send(
    State(state): State<Arc<AppState>>,
    Path(dataset): Path<String>,
    Query(query): Query<QueryMap>,
) -> Response {
    let Some(zfs) = state.zfs.as_ref() else {
        return backup_unavailable();
    };

    let opts = SendStreamOptions {
        dataset,
        to: query.get("to").cloned().unwrap_or_default(),
        from: query.get("from").cloned().unwrap_or_default(),
        raw: query.get("raw").map(|v| v != "false").unwrap_or(true),
        recursive: query.get("recursive").map(|v| v == "true").unwrap_or(false),
    };
    if opts.to.is_empty() {
        return write_error(
            StatusCode::BAD_REQUEST,
            "to is required (the snapshot to send, without the dataset@ prefix)",
        );
    }

    if query.get("estimate").map(|v| v == "true").unwrap_or(false) {
        return match zfs.estimate_send(&opts).await {
            Ok(bytes) => json_response(
                StatusCode::OK,
                &json!({
                    "dataset": opts.dataset,
                    "to": opts.to,
                    "from": opts.from,
                    "raw": opts.raw,
                    "bytes": bytes,
                }),
            ),
            Err(e) => write_error(StatusCode::BAD_REQUEST, e.to_string()),
        };
    }

    let permit = match state.stream_slots.clone().try_acquire_owned() {
        Ok(permit) => permit,
        Err(_) => {
            return write_error(
                StatusCode::SERVICE_UNAVAILABLE,
                "too many concurrent zfs streams; retry when one finishes",
            )
        }
    };

    let (read, wait) = match zfs.send_stream(&opts).await {
        Ok(pair) => pair,
        Err(e) => return write_error(StatusCode::BAD_REQUEST, e.to_string()),
    };

    // 128 KiB chunks instead of the 4 KiB default: the send path streams
    // potentially terabytes and Go used a 32 KiB copy buffer.
    let reader = tokio_util::io::ReaderStream::with_capacity(read, 128 * 1024);
    let mut wait = Some(wait);
    let stream = reader.chain(futures::stream::once(async move {
        if let Some(w) = wait.take() {
            if let Err(e) = w.await {
                tracing::error!("zfs send failed after streaming: {e}");
            }
        }
        Ok::<bytes::Bytes, std::io::Error>(bytes::Bytes::new())
    }));
    // Hold the stream permit until the body is dropped, not just until this
    // handler returns.
    let stream = stream.map(move |item| {
        let _held = &permit;
        item
    });

    Response::builder()
        .status(StatusCode::OK)
        .header(header::CONTENT_TYPE, "application/octet-stream")
        .body(Body::from_stream(stream))
        .expect("response builds")
}

pub async fn zfs_receive(
    State(state): State<Arc<AppState>>,
    Path(dataset): Path<String>,
    Query(query): Query<QueryMap>,
    headers: HeaderMap,
    body: Body,
) -> Response {
    let Some(zfs) = state.zfs.as_ref() else {
        return backup_unavailable();
    };
    let force = query.get("force").map(|v| v == "true").unwrap_or(false);
    let raw = query.get("raw").map(|v| v == "true").unwrap_or(false);
    if force && query.get("confirm").map(String::as_str) != Some(dataset.as_str()) {
        return write_error(
            StatusCode::BAD_REQUEST,
            "a forced receive (-F) requires confirm=<dataset name>; it can replace the destination's contents",
        );
    }
    // A raw (encrypted) receive may carry the dataset key so the agent can load
    // it before finalize/mount; the key is validated here, before any ZFS call,
    // and zeroed on every exit path.
    let unlock_key = match headers.get(RECEIVE_UNLOCK_HEADER) {
        Some(value) => {
            if !raw {
                return write_error(
                    StatusCode::BAD_REQUEST,
                    "an unlock key requires raw=true: only a raw stream can be encrypted",
                );
            }
            if force {
                return write_error(
                    StatusCode::BAD_REQUEST,
                    "a forced receive (-F) cannot be combined with an unlock key; a raw stream never replaces an existing dataset",
                );
            }
            let value = match value.to_str() {
                Ok(value) => value.trim(),
                Err(_) => {
                    return write_error(
                        StatusCode::BAD_REQUEST,
                        "invalid unlock key header: expected 64 hex characters",
                    )
                }
            };
            let key = match decode_key_hex(value) {
                Some(key) => key,
                None => {
                    return write_error(
                        StatusCode::BAD_REQUEST,
                        "invalid unlock key header: expected 64 hex characters",
                    )
                }
            };
            if let Err(e) = crate::zfs::encryption::validate_raw_key(&key) {
                return write_error(StatusCode::BAD_REQUEST, e.to_string());
            }
            Some(KeyBuffer(key))
        }
        None => None,
    };
    let _permit = match state.stream_slots.clone().try_acquire_owned() {
        Ok(permit) => permit,
        Err(_) => {
            return write_error(
                StatusCode::SERVICE_UNAVAILABLE,
                "too many concurrent zfs streams; retry when one finishes",
            )
        }
    };
    // Hold the dataset lock until the last byte is written and the mountpoint
    // is set; a create/destroy/rollback of the same name must wait.
    let _dataset_guard = zfs.lock_dataset_mutation(&dataset).await;

    let (mut stdin, wait) = match zfs.receive_stream(&dataset, force).await {
        Ok(pair) => pair,
        Err(e) => return write_client_error(&e),
    };

    let mut written: u64 = 0;
    let mut stream = body.into_data_stream();
    let idle = super::stream_idle_timeout();
    loop {
        let next = match tokio::time::timeout(idle, stream.next()).await {
            Ok(next) => next,
            Err(_) => {
                let _ = stdin.shutdown().await;
                let _ = wait.await;
                // A stalled stream leaves a partially received dataset (and
                // possibly a %recv snapshot); discard it so a retry starts
                // from a known state.
                zfs.abort_receive(&dataset).await;
                return write_error(
                    StatusCode::GATEWAY_TIMEOUT,
                    "restore stream stalled (no data within the idle deadline)",
                );
            }
        };
        let Some(chunk) = next else { break };
        let chunk = match chunk {
            Ok(chunk) => chunk,
            Err(e) => {
                let _ = stdin.shutdown().await;
                let _ = wait.await;
                zfs.abort_receive(&dataset).await;
                return write_error(
                    StatusCode::BAD_REQUEST,
                    format!("reading the restore stream: {e}"),
                );
            }
        };
        written += chunk.len() as u64;
        if written > MAX_STREAM_BODY_BYTES {
            let _ = stdin.shutdown().await;
            let _ = wait.await;
            zfs.abort_receive(&dataset).await;
            return write_error(
                StatusCode::BAD_REQUEST,
                "reading the restore stream: request body too large",
            );
        }
        if let Err(e) = stdin.write_all(&chunk).await {
            let _ = stdin.shutdown().await;
            let _ = wait.await;
            zfs.abort_receive(&dataset).await;
            return write_error(
                StatusCode::BAD_REQUEST,
                format!("reading the restore stream: {e}"),
            );
        }
    }

    if let Err(e) = stdin.shutdown().await {
        let _ = wait.await;
        zfs.abort_receive(&dataset).await;
        return write_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            format!("closing the restore stream: {e}"),
        );
    }

    match wait.await {
        Ok(()) => {
            // A raw receive leaves the dataset locked (keylocation=prompt). Load
            // the replicated key before finalize so the following mount works;
            // a failed unlock keeps the received data and reports the error.
            if let Some(key) = unlock_key.as_ref() {
                if let Err(e) = zfs.unlock_dataset(&dataset, KeyMaterial::Raw(&key.0)).await {
                    tracing::warn!("received {dataset} but could not unlock it: {}", e);
                    return write_error(
                        StatusCode::UNPROCESSABLE_ENTITY,
                        format!("received {dataset} but could not unlock it: {e}"),
                    );
                }
            }
            let (mountpoint, warnings) = match zfs.finalize_receive(&dataset).await {
                Ok(done) => (done.mountpoint, done.warnings),
                Err(e) => (String::new(), vec![e.to_string()]),
            };
            tracing::info!(
                "zfs receive {dataset} restored {written} bytes (force={force}, raw={raw}, mountpoint={mountpoint:?})"
            );
            json_response(
                StatusCode::OK,
                &json!({
                    "status": "received",
                    "dataset": dataset,
                    "bytes": written,
                    "force": force,
                    "raw": raw,
                    "unlocked": unlock_key.is_some(),
                    "mountpoint": mountpoint,
                    "warnings": warnings,
                }),
            )
        }
        Err(e) => {
            zfs.abort_receive(&dataset).await;
            write_error(StatusCode::UNPROCESSABLE_ENTITY, e)
        }
    }
}

// ---- Per-user / per-group quotas (FR-QUO) --------------------------------

#[derive(Default, Deserialize)]
struct QuotaMutationRequest {
    /// `user` or `group`.
    #[serde(default)]
    kind: String,
    /// Numeric POSIX id. Names are resolved by the API, never here.
    #[serde(default)]
    id: u32,
    /// Exact quota in bytes. Omitted, `null` or `0` is refused; clear a quota
    /// with DELETE instead.
    #[serde(default)]
    bytes: Option<u64>,
}

/// `GET /api/v1/quotas/{*dataset}` — per-user and per-group usage/quotas.
pub async fn quotas_get(
    State(state): State<Arc<AppState>>,
    Path(dataset): Path<String>,
) -> Response {
    let Some(zfs) = state.zfs.as_ref() else {
        return zfs_unavailable();
    };
    match zfs.all_quotas(&dataset).await {
        Ok((users, groups)) => json_response(
            StatusCode::OK,
            &json!({ "dataset": dataset, "users": users, "groups": groups }),
        ),
        Err(e) => write_client_error(&e),
    }
}

/// `PUT /api/v1/quotas/{*dataset}` — set a numeric quota.
pub async fn quotas_put(
    State(state): State<Arc<AppState>>,
    Path(dataset): Path<String>,
    body: Body,
) -> Response {
    let Some(zfs) = state.zfs.as_ref() else {
        return zfs_unavailable();
    };
    let req: QuotaMutationRequest = match read_json(body, MAX_JSON_BODY_BYTES).await {
        Ok(req) => req,
        Err(resp) => return resp,
    };
    let Some(kind) = QuotaKind::parse(&req.kind) else {
        return write_error(
            StatusCode::BAD_REQUEST,
            "kind must be \"user\" or \"group\"",
        );
    };
    let Some(bytes) = req.bytes.filter(|b| *b > 0) else {
        return write_error(
            StatusCode::BAD_REQUEST,
            "bytes must be a positive quota; use DELETE to clear it",
        );
    };
    match zfs.set_quota(&dataset, kind, req.id, bytes).await {
        Ok(()) => json_response(
            StatusCode::OK,
            &json!({
                "status": "quota set",
                "dataset": dataset,
                "kind": kind.as_str(),
                "id": req.id,
                "bytes": bytes,
            }),
        ),
        Err(e) => write_client_error(&e),
    }
}

/// `DELETE /api/v1/quotas/{*dataset}?kind=user&id=<uid>` — clear a quota.
pub async fn quotas_delete(
    State(state): State<Arc<AppState>>,
    Path(dataset): Path<String>,
    Query(query): Query<QueryMap>,
) -> Response {
    let Some(zfs) = state.zfs.as_ref() else {
        return zfs_unavailable();
    };
    let Some(kind) = query.get("kind").and_then(|k| QuotaKind::parse(k)) else {
        return write_error(
            StatusCode::BAD_REQUEST,
            "kind must be \"user\" or \"group\"",
        );
    };
    let Some(Ok(id)) = query.get("id").map(|v| v.trim().parse::<u32>()) else {
        return write_error(StatusCode::BAD_REQUEST, "id must be a numeric POSIX id");
    };
    match zfs.clear_quota(&dataset, kind, id).await {
        Ok(()) => json_response(
            StatusCode::OK,
            &json!({
                "status": "quota cleared",
                "dataset": dataset,
                "kind": kind.as_str(),
                "id": id,
            }),
        ),
        Err(e) => write_client_error(&e),
    }
}

/// `/api/v1/quotas/` (empty dataset segment).
pub async fn quotas_empty() -> Response {
    write_error(StatusCode::BAD_REQUEST, "dataset is required")
}

pub async fn zfs_snapshots(
    State(state): State<Arc<AppState>>,
    Path(dataset): Path<String>,
    Query(query): Query<QueryMap>,
) -> Response {
    let Some(zfs) = state.zfs.as_ref() else {
        return backup_unavailable();
    };
    // Default stays recursive (buddy send/restore rely on it); replication
    // asks for `recursive=false` to compare one dataset's own snapshots.
    let recursive = query.get("recursive").map(|v| v != "false").unwrap_or(true);
    match zfs.snapshots_with_guid(&dataset, recursive).await {
        Ok(snapshots) => json_response(StatusCode::OK, &snapshots),
        Err(e) => write_error(StatusCode::BAD_REQUEST, e.to_string()),
    }
}

/// `/api/v1/zfs/send/` (empty dataset segment).
pub async fn zfs_send_empty() -> Response {
    write_error(StatusCode::BAD_REQUEST, "dataset is required")
}

/// `/api/v1/zfs/receive/` (empty dataset segment).
pub async fn zfs_receive_empty() -> Response {
    write_error(StatusCode::BAD_REQUEST, "dataset is required")
}

/// `/api/v1/zfs/snapshots/` (empty dataset segment).
pub async fn zfs_snapshots_empty() -> Response {
    write_error(StatusCode::BAD_REQUEST, "dataset is required")
}

/// `GET /api/v1/system/disk` — the host EPHEMERAL partition's usage. The API
/// cannot statvfs the host filesystem from its own namespace, so the agent
/// reports it (the dashboard's disk widget used the Talos machinery Mounts API
/// in the Go implementation, which `talosctl` does not expose).
pub async fn disk_usage() -> Response {
    let path = std::ffi::CString::new("/host/var").expect("static path");
    // SAFETY: statvfs writes into a caller-owned struct; the path is valid.
    let stat = unsafe {
        let mut stat: libc::statvfs = std::mem::zeroed();
        if libc::statvfs(path.as_ptr(), &mut stat) != 0 {
            return write_error(
                StatusCode::INTERNAL_SERVER_ERROR,
                format!("statvfs /host/var: {}", std::io::Error::last_os_error()),
            );
        }
        stat
    };
    let bsize = stat.f_bsize as u128;
    let total = (stat.f_blocks as u128).saturating_mul(bsize);
    let free = (stat.f_bavail as u128).saturating_mul(bsize);
    let used = total.saturating_sub(free);
    let usage = if total > 0 {
        used as f64 / total as f64 * 100.0
    } else {
        0.0
    };
    json_response(
        StatusCode::OK,
        &json!({
            "total": total.min(i64::MAX as u128) as i64,
            "free": free.min(i64::MAX as u128) as i64,
            "used": used.min(i64::MAX as u128) as i64,
            "usagePercent": usage,
        }),
    )
}

/// `POST /api/v1/system/sync` — flush the host filesystems before a UPS
/// power-off (FR-UPS-04).
///
/// The agent shares the host kernel, so `sync(2)` flushes the page cache for
/// every mounted host filesystem. This is deliberately not a host binary call
/// (a minimal Talos root need not ship `sync`), and it never exports a pool:
/// Talos owns the pool lifecycle across a power-off.
pub async fn system_sync() -> Response {
    // SAFETY: `sync(2)` takes no arguments and cannot fail in a way that is
    // reportable here; it is the same call `sync` runs.
    unsafe { libc::sync() };
    json_response(StatusCode::OK, &json!({ "status": "synced" }))
}

/// `GET /api/v1/disks/health` — SMART per whole disk merged with the ZFS vdev
/// state. SMART being unavailable is a normal 200: the VM's virtio disks have
/// no SMART, and the page must still show the ZFS half.
pub async fn disks_health(State(state): State<Arc<AppState>>) -> Response {
    let report = match state.smart.as_ref() {
        Some(smart) => smart.scan().await,
        None => DiskHealthReport {
            smartctl_available: false,
            error: "SMART health is not configured on this agent".to_string(),
            disks: Vec::new(),
        },
    };

    let mut zfs = match state.zfs.as_ref() {
        Some(zfs) => zfs.disk_health().await,
        None => std::collections::HashMap::new(),
    };

    let mut disks: std::collections::BTreeMap<String, DiskHealth> = report
        .disks
        .into_iter()
        .map(|disk| (disk.device.clone(), disk))
        .collect();

    for disk in disks.values_mut() {
        disk.zfs = zfs.remove(&disk.device);
    }
    for (device, health) in zfs {
        let message = if report.smartctl_available {
            "SMART data was not reported for this disk".to_string()
        } else if report.error.is_empty() {
            "SMART is unavailable on this node".to_string()
        } else {
            report.error.clone()
        };
        disks.insert(
            device.clone(),
            DiskHealth {
                device,
                smart: SmartInfo {
                    available: false,
                    message,
                    ..Default::default()
                },
                zfs: Some(health),
            },
        );
    }

    json_response(
        StatusCode::OK,
        &DiskHealthReport {
            smartctl_available: report.smartctl_available,
            error: report.error,
            disks: disks.into_values().collect(),
        },
    )
}

/// `POST /api/v1/disks/selftest` — start a SMART self-test.
///
/// The kind is a closed enum and the device is validated as an existing whole
/// disk; a caller can never supply a free-form `smartctl` argument. A sleeping
/// disk is skipped by default (`skipStandby:true`) so the scheduler does not
/// spin up a parked drive.
#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct SelfTestRequest {
    device: String,
    #[serde(default)]
    kind: String,
    #[serde(default = "default_skip_standby")]
    skip_standby: bool,
}

fn default_skip_standby() -> bool {
    true
}

pub async fn disks_selftest_post(State(state): State<Arc<AppState>>, body: Body) -> Response {
    let req: SelfTestRequest = match read_json(body, MAX_JSON_BODY_BYTES).await {
        Ok(req) => req,
        Err(resp) => return resp,
    };
    let Some(kind) = crate::zfs::SelfTestKind::parse(&req.kind) else {
        return write_error(
            StatusCode::BAD_REQUEST,
            "kind must be \"short\" or \"long\"",
        );
    };
    let Some(smart) = state.smart.as_ref() else {
        return write_error(
            StatusCode::SERVICE_UNAVAILABLE,
            "SMART is not available on this node",
        );
    };
    match smart
        .start_self_test(&req.device, kind, req.skip_standby)
        .await
    {
        Ok(result) => json_response(StatusCode::OK, &result),
        Err(message) => write_error(StatusCode::BAD_REQUEST, message),
    }
}

/// `GET /api/v1/disks/selftest?device=/dev/sda` — read the self-test log.
pub async fn disks_selftest_get(
    State(state): State<Arc<AppState>>,
    Query(query): Query<QueryMap>,
) -> Response {
    let device = query.get("device").map(String::as_str).unwrap_or("");
    let Some(smart) = state.smart.as_ref() else {
        return write_error(
            StatusCode::SERVICE_UNAVAILABLE,
            "SMART is not available on this node",
        );
    };
    match smart.self_test_log(device).await {
        Ok(log) => json_response(StatusCode::OK, &log),
        Err(message) => write_error(StatusCode::BAD_REQUEST, message),
    }
}
