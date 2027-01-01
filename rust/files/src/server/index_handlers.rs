//! Internal broker routes for per-dataset extraction/indexing (FR-RAG).
//!
//! Only `naslos-api` calls these behind `FILES_TOKEN`; the public admin API
//! (`/api/ai/*`) and C3 search routes live in the API. Every handler checks the
//! quiesce gate and runs the blocking SQLite/walk work off the async runtime.

use super::error::{json_response, read_json, write_error, MAX_JSON_BODY_BYTES};
use super::file_handlers::{exec_json, resolve_identity};
use super::AppState;
use crate::index::manager::IndexManager;
use crate::index::scan::{
    apply_vectors, dry_scan as run_dry_scan, pending_chunks, search as run_search, sync_dataset,
    DryScanRequest, PendingRequest, SearchRequest, SyncRequest, VectorsRequest,
};
use crate::index::{DatasetIndexStatus, SearchHit};
use crate::ops::WorkerOp;
use axum::body::Body;
use axum::extract::State;
use axum::http::StatusCode;
use axum::response::Response;
use serde::Deserialize;
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Arc;

#[derive(Default, Deserialize)]
struct DatasetBody {
    #[serde(default)]
    dataset: String,
}

#[derive(Default, Deserialize)]
#[serde(rename_all = "camelCase")]
struct BuildStartBody {
    #[serde(default)]
    dataset: String,
    #[serde(default)]
    signature: String,
    #[serde(default)]
    dimension: u32,
}

#[derive(Default, Deserialize)]
#[serde(rename_all = "camelCase")]
struct BuildBody {
    #[serde(default)]
    dataset: String,
    #[serde(default)]
    build_id: String,
}

fn status_for_error(message: &str) -> StatusCode {
    if message.contains("quiesced")
        || message.contains("another indexing job")
        || message.contains("read-only")
        || message.contains("embedding model changed")
        || message.contains("no such index build")
    {
        StatusCode::CONFLICT
    } else if message.contains("not found") || message.contains("does not exist") {
        StatusCode::NOT_FOUND
    } else {
        StatusCode::BAD_REQUEST
    }
}

/// RAII guard releasing the one-dataset-at-a-time active marker even when the
/// handler future is cancelled (for example by an API client timeout).
struct ActiveGuard {
    index: Arc<IndexManager>,
    dataset: String,
}

impl ActiveGuard {
    fn acquire(index: Arc<IndexManager>, dataset: &str) -> Option<Self> {
        if index.begin_active(dataset) {
            Some(Self {
                index,
                dataset: dataset.to_string(),
            })
        } else {
            None
        }
    }
}

impl Drop for ActiveGuard {
    fn drop(&mut self) {
        self.index.end_active(&self.dataset);
    }
}

fn validate_dataset(dataset: &str) -> Result<String, Response> {
    let trimmed = dataset.trim();
    if trimmed.is_empty() {
        return Err(write_error(StatusCode::BAD_REQUEST, "dataset is required"));
    }
    if let Err(e) = crate::path::validate_dataset_name(trimmed) {
        return Err(write_error(StatusCode::BAD_REQUEST, e.to_string()));
    }
    if super::is_reserved_dataset(trimmed) {
        return Err(write_error(StatusCode::NOT_FOUND, "dataset not found"));
    }
    Ok(trimmed.to_string())
}

async fn blocking<T: Send + 'static>(
    manager: Arc<IndexManager>,
    f: impl FnOnce(&IndexManager) -> Result<T, String> + Send + 'static,
) -> Result<T, Response> {
    tokio::task::spawn_blocking(move || f(&manager))
        .await
        .map_err(|e| write_error(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?
        .map_err(|e| write_error(status_for_error(&e), e))
}

fn write_scan_error(message: String) -> Response {
    write_error(status_for_error(&message), message)
}

pub async fn dry_scan(State(state): State<Arc<AppState>>, body: Body) -> Response {
    let req: DryScanRequest = match read_json(body, MAX_JSON_BODY_BYTES).await {
        Ok(req) => req,
        Err(resp) => return resp,
    };
    let dataset = match validate_dataset(&req.dataset) {
        Ok(dataset) => dataset,
        Err(resp) => return resp,
    };
    let _activity = match state.index.begin_activity(&dataset).await {
        Ok(guard) => guard,
        Err(e) => return write_scan_error(e),
    };
    let root = state.datasets_root.clone();
    match tokio::task::spawn_blocking(move || run_dry_scan(&root, &req)).await {
        Ok(Ok(report)) => json_response(StatusCode::OK, &report),
        Ok(Err(e)) => write_error(status_for_error(&e), e),
        Err(e) => write_error(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()),
    }
}

pub async fn sync(State(state): State<Arc<AppState>>, body: Body) -> Response {
    let req: SyncRequest = match read_json(body, MAX_JSON_BODY_BYTES).await {
        Ok(req) => req,
        Err(resp) => return resp,
    };
    let dataset = match validate_dataset(&req.dataset) {
        Ok(dataset) => dataset,
        Err(resp) => return resp,
    };
    {
        let quiesced = state.quiesced.lock().await;
        if super::dataset_quiesced(&quiesced, &dataset) || state.index.is_quiesced(&dataset) {
            return write_error(
                StatusCode::CONFLICT,
                format!("dataset {dataset} is quiesced for maintenance"),
            );
        }
    }
    let Some(_active) = ActiveGuard::acquire(state.index.clone(), &dataset) else {
        return write_error(
            StatusCode::CONFLICT,
            format!("another indexing job is already active for {dataset}"),
        );
    };
    let result = sync_dataset(&state.index, &state.extractor, &req).await;
    match result {
        Ok(report) => json_response(StatusCode::OK, &report),
        Err(e) => write_scan_error(e),
    }
}

pub async fn pending(State(state): State<Arc<AppState>>, body: Body) -> Response {
    let req: PendingRequest = match read_json(body, MAX_JSON_BODY_BYTES).await {
        Ok(req) => req,
        Err(resp) => return resp,
    };
    if let Err(resp) = validate_dataset(&req.dataset) {
        return resp;
    }
    match blocking(state.index.clone(), move |manager| {
        pending_chunks(manager, &req)
    })
    .await
    {
        Ok(response) => json_response(StatusCode::OK, &response),
        Err(resp) => resp,
    }
}

pub async fn vectors(State(state): State<Arc<AppState>>, body: Body) -> Response {
    let req: VectorsRequest = match read_json(body, MAX_JSON_BODY_BYTES).await {
        Ok(req) => req,
        Err(resp) => return resp,
    };
    if let Err(resp) = validate_dataset(&req.dataset) {
        return resp;
    }
    match blocking(state.index.clone(), move |manager| {
        apply_vectors(manager, &req)
    })
    .await
    {
        Ok(response) => json_response(StatusCode::OK, &response),
        Err(resp) => resp,
    }
}

pub async fn status(State(state): State<Arc<AppState>>, body: Body) -> Response {
    let req: DatasetBody = match read_json(body, MAX_JSON_BODY_BYTES).await {
        Ok(req) => req,
        Err(resp) => return resp,
    };
    let dataset = match validate_dataset(&req.dataset) {
        Ok(dataset) => dataset,
        Err(resp) => return resp,
    };
    match blocking(state.index.clone(), move |manager| manager.status(&dataset)).await {
        Ok(status) => {
            let mut status: DatasetIndexStatus = status;
            if state.index.is_quiesced(&status.dataset) {
                status.keyword_available = false;
                status.semantic_available = false;
                status.fallback =
                    Some("dataset is quiesced for maintenance; indexing paused".to_string());
            }
            json_response(StatusCode::OK, &status)
        }
        Err(resp) => resp,
    }
}

// Aligned with the public API caps (offset 0..=400, page up to 500) so
// `offset + limit + 1` always fits inside the broker candidate ceiling.
const MAX_SEARCH_PAGE: usize = 500;
const MAX_SEARCH_OFFSET: usize = 400;
const MAX_SEARCH_CANDIDATES: usize = 2000;

async fn hit_readable(
    state: &Arc<AppState>,
    identity: &crate::identity::WorkerIdentity,
    dataset: &str,
    hit: &SearchHit,
) -> Result<bool, Response> {
    #[cfg(test)]
    if let Some(check) = &state.readable_override {
        return Ok(check(identity, dataset, &hit.path));
    }
    let op = WorkerOp::CheckRead {
        dataset: dataset.to_string(),
        path: hit.path.clone(),
        expected_inode: Some(hit.inode),
        expected_size: Some(hit.size),
        expected_mtime: Some(hit.mtime),
        // ctime changes on a legitimate chmod/ACL update, which must take
        // effect without reindexing; inode/size/mtime bind the file identity.
        expected_ctime: None,
    };
    match exec_json(state, identity, op).await {
        Ok(value) => Ok(value
            .get("readable")
            .and_then(serde_json::Value::as_bool)
            .unwrap_or(false)),
        // The entry is unreadable, vanished, crossed a dataset boundary or is a
        // symlink: treat it as hidden, never as an error that reveals it exists.
        Err(e) if matches!(e.status, 400 | 403 | 404 | 409) => Ok(false),
        Err(e) => Err(write_error(
            StatusCode::from_u16(e.status).unwrap_or(StatusCode::BAD_GATEWAY),
            e.error,
        )),
    }
}

/// `POST /api/v1/index/search` — merged keyword/vector search (RRF per
/// dataset) with a live per-user worker permission check on every hit before
/// its name, passage or count is returned. The page fills from further
/// candidates when hits are hidden; hidden-hit counts are never exposed.
pub async fn search(State(state): State<Arc<AppState>>, body: Body) -> Response {
    let req: SearchRequest = match read_json(body, MAX_JSON_BODY_BYTES).await {
        Ok(req) => req,
        Err(resp) => return resp,
    };
    let dataset = match validate_dataset(&req.dataset) {
        Ok(dataset) => dataset,
        Err(resp) => return resp,
    };
    if req.uid.trim().is_empty() {
        return write_error(StatusCode::BAD_REQUEST, "uid is required");
    }
    if req.query.chars().count() > 1024 {
        return write_error(StatusCode::BAD_REQUEST, "query is too long");
    }
    let identity = match resolve_identity(&state, &req.uid).await {
        Ok(identity) => identity,
        Err(resp) => return resp,
    };
    if req.offset > MAX_SEARCH_OFFSET {
        return write_error(
            StatusCode::BAD_REQUEST,
            format!("offset must be between 0 and {MAX_SEARCH_OFFSET}"),
        );
    }
    let offset = req.offset;
    let limit = match req.limit {
        None => 10,
        Some(limit) if (1..=MAX_SEARCH_PAGE).contains(&limit) => limit,
        Some(_) => {
            return write_error(
                StatusCode::BAD_REQUEST,
                format!("limit must be between 1 and {MAX_SEARCH_PAGE}"),
            )
        }
    };
    let target = offset.saturating_add(limit).saturating_add(1);
    if target > MAX_SEARCH_CANDIDATES {
        return write_error(
            StatusCode::BAD_REQUEST,
            "the requested page window is too large",
        );
    }
    let mut candidate_limit = offset
        .saturating_add(limit)
        .saturating_mul(4)
        .clamp(50, MAX_SEARCH_CANDIDATES);
    let _activity = state.index.begin_activity(&dataset).await.ok();
    let mut decisions: HashMap<String, bool> = HashMap::new();
    loop {
        let raw_request = SearchRequest {
            dataset: dataset.clone(),
            query: req.query.clone(),
            vector: req.vector.clone(),
            limit: Some(candidate_limit),
            offset: 0,
            uid: String::new(),
        };
        let mut response = match blocking(state.index.clone(), move |manager| {
            run_search(manager, &raw_request)
        })
        .await
        {
            Ok(response) => response,
            Err(resp) => return resp,
        };
        let raw_has_more = response.has_more;
        let mut permitted: Vec<SearchHit> = Vec::new();
        for hit in &response.hits {
            let allowed = match decisions.get(&hit.path) {
                Some(allowed) => *allowed,
                None => match hit_readable(&state, &identity, &dataset, hit).await {
                    Ok(allowed) => {
                        decisions.insert(hit.path.clone(), allowed);
                        allowed
                    }
                    Err(resp) => return resp,
                },
            };
            if allowed {
                permitted.push(hit.clone());
                if permitted.len() >= target {
                    break;
                }
            }
        }
        let exhausted = !raw_has_more || candidate_limit >= MAX_SEARCH_CANDIDATES;
        if permitted.len() >= target || exhausted {
            let has_more = permitted.len() > offset.saturating_add(limit);
            response.has_more = has_more;
            response.hits = if offset >= permitted.len() {
                Vec::new()
            } else {
                permitted.into_iter().skip(offset).take(limit).collect()
            };
            return json_response(StatusCode::OK, &response);
        }
        candidate_limit = (candidate_limit.saturating_mul(2)).min(MAX_SEARCH_CANDIDATES);
    }
}

pub async fn delete(State(state): State<Arc<AppState>>, body: Body) -> Response {
    let req: DatasetBody = match read_json(body, MAX_JSON_BODY_BYTES).await {
        Ok(req) => req,
        Err(resp) => return resp,
    };
    let dataset = match validate_dataset(&req.dataset) {
        Ok(dataset) => dataset,
        Err(resp) => return resp,
    };
    match blocking(state.index.clone(), move |manager| {
        manager.delete_index(&dataset)
    })
    .await
    {
        Ok(()) => json_response(
            StatusCode::OK,
            &serde_json::json!({ "deleted": true, "dataset": req.dataset }),
        ),
        Err(resp) => resp,
    }
}

pub async fn build_start(State(state): State<Arc<AppState>>, body: Body) -> Response {
    let req: BuildStartBody = match read_json(body, MAX_JSON_BODY_BYTES).await {
        Ok(req) => req,
        Err(resp) => return resp,
    };
    let dataset = match validate_dataset(&req.dataset) {
        Ok(dataset) => dataset,
        Err(resp) => return resp,
    };
    if req.signature.trim().is_empty() {
        return write_error(StatusCode::BAD_REQUEST, "signature is required");
    }
    match blocking(state.index.clone(), move |manager| {
        manager.start_build(&dataset, &req.signature, req.dimension)
    })
    .await
    {
        Ok(build_id) => json_response(StatusCode::OK, &serde_json::json!({ "buildId": build_id })),
        Err(resp) => resp,
    }
}

pub async fn build_swap(State(state): State<Arc<AppState>>, body: Body) -> Response {
    let req: BuildBody = match read_json(body, MAX_JSON_BODY_BYTES).await {
        Ok(req) => req,
        Err(resp) => return resp,
    };
    let dataset = match validate_dataset(&req.dataset) {
        Ok(dataset) => dataset,
        Err(resp) => return resp,
    };
    match blocking(state.index.clone(), move |manager| {
        manager.swap_build(&dataset, &req.build_id)
    })
    .await
    {
        Ok(status) => json_response(StatusCode::OK, &status),
        Err(resp) => resp,
    }
}

pub async fn build_discard(State(state): State<Arc<AppState>>, body: Body) -> Response {
    let req: BuildBody = match read_json(body, MAX_JSON_BODY_BYTES).await {
        Ok(req) => req,
        Err(resp) => return resp,
    };
    let dataset = match validate_dataset(&req.dataset) {
        Ok(dataset) => dataset,
        Err(resp) => return resp,
    };
    match blocking(state.index.clone(), move |manager| {
        manager.discard_build(&dataset, &req.build_id)
    })
    .await
    {
        Ok(()) => json_response(StatusCode::OK, &serde_json::json!({ "discarded": true })),
        Err(resp) => resp,
    }
}

// Keep PathBuf used for documentation/tests import compatibility.
#[allow(dead_code)]
fn _unused(_: PathBuf) {}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::server::{Options, Server};
    use axum::body::Body;
    use axum::http::Request;
    use tower::ServiceExt;

    #[test]
    fn active_guard_releases_on_drop() {
        let dir = tempfile::tempdir().unwrap();
        let manager = Arc::new(IndexManager::new(
            dir.path().to_path_buf(),
            unsafe { libc::geteuid() },
            unsafe { libc::getegid() },
        ));
        let guard = ActiveGuard::acquire(manager.clone(), "tank/docs").unwrap();
        assert!(manager.is_active("tank/docs"));
        assert!(ActiveGuard::acquire(manager.clone(), "tank/docs").is_none());
        drop(guard);
        assert!(!manager.is_active("tank/docs"));
        let guard = ActiveGuard::acquire(manager.clone(), "tank/docs").unwrap();
        drop(guard);
    }

    #[tokio::test]
    async fn cancelled_sync_releases_the_active_marker() {
        let dir = tempfile::tempdir().unwrap();
        let dataset_root = dir.path().join("tank/docs");
        std::fs::create_dir_all(&dataset_root).unwrap();
        std::fs::write(dataset_root.join("a.txt"), b"slow extraction").unwrap();
        // A listening socket with no responder keeps the extractor request open
        // until the client future is aborted.
        let socket = dir.path().join("extract.sock");
        let _listener = std::os::unix::net::UnixListener::bind(&socket).unwrap();
        let server = Server::new(
            "127.0.0.1:0",
            Options {
                auth_token: "token".into(),
                datasets_root: dir.path().to_path_buf(),
                index_owner: Some((unsafe { libc::geteuid() }, unsafe { libc::getegid() })),
                extractor_socket: Some(socket),
                ..Default::default()
            },
        );
        let index = server.index_manager();
        let request = Request::builder()
            .method("POST")
            .uri("/api/v1/index/sync")
            .header("authorization", "Bearer token")
            .header("content-type", "application/json")
            .body(Body::from(
                serde_json::json!({
                    "dataset": "tank/docs",
                    "settings": {
                        "maxFileBytes": 1024 * 1024,
                        "ocrLanguages": ["eng"],
                        "dimension": 4,
                        "signature": "m:4"
                    }
                })
                .to_string(),
            ))
            .unwrap();
        let handle = tokio::spawn(server.router().oneshot(request));
        tokio::time::sleep(std::time::Duration::from_millis(150)).await;
        assert!(
            index.is_active("tank/docs"),
            "sync should be in flight before abort"
        );
        handle.abort();
        let _ = handle.await;
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        assert!(
            !index.is_active("tank/docs"),
            "cancelling the sync future must clear the active marker"
        );
    }

    use crate::identity::{IdentityBackend, IdentityResolver};
    use crate::index::{FileRecord, SqliteVectorStore, VectorStore};
    use crate::server::ReadableOverride;
    use std::os::unix::fs::{MetadataExt, PermissionsExt};
    use std::sync::Mutex as StdMutex;
    use std::time::Duration;

    struct TestIdentity {
        enabled: bool,
        ids: (i32, i32),
        groups: StdMutex<Vec<String>>,
    }

    #[async_trait::async_trait]
    impl IdentityBackend for TestIdentity {
        async fn posix_ids(&self, _uid: &str) -> Result<(i32, i32), String> {
            Ok(self.ids)
        }
        async fn person(&self, uid: &str) -> Result<naslos_identity::Person, String> {
            Ok(naslos_identity::Person {
                uid: uid.to_string(),
                display_name: uid.to_string(),
                enabled: self.enabled,
                groups: self.groups.lock().unwrap().clone(),
                ..Default::default()
            })
        }
    }

    fn test_identity(enabled: bool) -> Arc<TestIdentity> {
        Arc::new(TestIdentity {
            enabled,
            ids: (10042, 10000),
            groups: StdMutex::new(Vec::new()),
        })
    }

    fn test_server(root: &std::path::Path, identity: Arc<TestIdentity>, ttl: Duration) -> Server {
        let resolver = IdentityResolver::new(identity, ttl);
        Server::new(
            "127.0.0.1:0",
            Options {
                auth_token: "token".into(),
                datasets_root: root.to_path_buf(),
                identity: Arc::new(resolver),
                in_process_ops: true,
                index_owner: Some((unsafe { libc::geteuid() }, unsafe { libc::getegid() })),
                ..Default::default()
            },
        )
    }

    fn seed_index(
        manager: &IndexManager,
        root: &std::path::Path,
        dataset: &str,
        files: &[(&str, &str)],
    ) {
        let ds_root = root.join(dataset);
        std::fs::create_dir_all(&ds_root).unwrap();
        let paths = manager.ensure_index_dir(dataset).unwrap();
        let mut store = SqliteVectorStore::open(&paths.index_dir.join("index.sqlite"), 3).unwrap();
        store.set_signature("m:model:3", 3).unwrap();
        for (rel, text) in files {
            let path = ds_root.join(rel);
            if let Some(parent) = path.parent() {
                std::fs::create_dir_all(parent).unwrap();
            }
            if !path
                .symlink_metadata()
                .is_ok_and(|m| m.file_type().is_symlink())
            {
                std::fs::write(&path, text).unwrap();
            }
            let md = std::fs::symlink_metadata(&path).unwrap();
            let mtime = md.mtime().saturating_mul(1_000_000_000) + md.mtime_nsec();
            let ctime = md.ctime().saturating_mul(1_000_000_000) + md.ctime_nsec();
            let id = store
                .upsert_file(&FileRecord {
                    path: (*rel).to_string(),
                    inode: md.ino() as i64,
                    size: md.size() as i64,
                    mtime,
                    ctime,
                    content_hash: format!("hash-{rel}"),
                    kind: "text".into(),
                    status: "indexed".into(),
                    ..Default::default()
                })
                .unwrap();
            store
                .replace_chunks(id, rel, &[((*text).to_string(), 1)])
                .unwrap();
        }
        store.flush().unwrap();
    }

    async fn broker_search(
        server: &Server,
        uid: &str,
        query: &str,
        limit: usize,
        offset: usize,
    ) -> (StatusCode, serde_json::Value) {
        let request = Request::builder()
            .method("POST")
            .uri("/api/v1/index/search")
            .header("authorization", "Bearer token")
            .header("content-type", "application/json")
            .body(Body::from(
                serde_json::json!({
                    "dataset": "tank/docs",
                    "uid": uid,
                    "query": query,
                    "limit": limit,
                    "offset": offset
                })
                .to_string(),
            ))
            .unwrap();
        let resp = server.router().oneshot(request).await.unwrap();
        let status = resp.status();
        let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
            .await
            .unwrap();
        (
            status,
            serde_json::from_slice(&bytes).unwrap_or(serde_json::Value::Null),
        )
    }

    #[tokio::test]
    async fn search_hides_acl_denied_hits_and_fills_the_page_from_more_candidates() {
        let dir = tempfile::tempdir().unwrap();
        let identity = test_identity(true);
        let server = test_server(dir.path(), identity, Duration::from_secs(60));
        let index = server.index_manager();
        seed_index(
            &index,
            dir.path(),
            "tank/docs",
            &[
                ("a-secret.txt", "needle hidden one"),
                ("b-secret.txt", "needle hidden two"),
                ("c-public.txt", "needle visible"),
            ],
        );
        let secret_a = dir.path().join("tank/docs/a-secret.txt");
        let secret_b = dir.path().join("tank/docs/b-secret.txt");
        std::fs::set_permissions(&secret_a, std::fs::Permissions::from_mode(0o000)).unwrap();
        std::fs::set_permissions(&secret_b, std::fs::Permissions::from_mode(0o000)).unwrap();

        // Direct ACL change: the index is untouched, but hidden hits are skipped
        // and the page still fills from the next readable candidate.
        let (status, body) = broker_search(&server, "alice", "needle", 1, 0).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body["hits"].as_array().unwrap().len(), 1);
        assert_eq!(body["hits"][0]["path"], "c-public.txt");
        assert_eq!(body["hasMore"], false);
        let text = body.to_string();
        assert!(!text.contains("secret"), "hidden names leaked: {text}");
        assert!(
            body.get("total").is_none(),
            "hidden-hit count must never be returned"
        );

        // Restoring the ACL makes the files visible again without reindexing.
        std::fs::set_permissions(&secret_a, std::fs::Permissions::from_mode(0o644)).unwrap();
        std::fs::set_permissions(&secret_b, std::fs::Permissions::from_mode(0o644)).unwrap();
        let (status, body) = broker_search(&server, "alice", "needle", 10, 0).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body["hits"].as_array().unwrap().len(), 3);
        assert_eq!(body["hasMore"], false);
    }

    #[tokio::test]
    async fn replaced_file_is_hidden_from_search_results() {
        let dir = tempfile::tempdir().unwrap();
        let server = test_server(dir.path(), test_identity(true), Duration::from_secs(60));
        let index = server.index_manager();
        seed_index(
            &index,
            dir.path(),
            "tank/docs",
            &[("secret.txt", "needle indexed secret")],
        );
        let (status, body) = broker_search(&server, "alice", "needle", 10, 0).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body["hits"].as_array().unwrap().len(), 1);

        // Replace the indexed file with a user-readable file whose inode,
        // size and mtime differ: the old snippet must stay hidden.
        let path = dir.path().join("tank/docs/secret.txt");
        let replacement = dir.path().join("tank/docs/replacement.tmp");
        std::fs::write(&replacement, b"needle replacement content with new size").unwrap();
        std::fs::rename(&replacement, &path).unwrap();
        let (status, body) = broker_search(&server, "alice", "needle", 10, 0).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body["hits"].as_array().unwrap().len(), 0);
        assert!(!body.to_string().contains("secret"));
    }

    #[tokio::test]
    async fn reserved_vm_and_app_datasets_are_refused_on_index_routes() {
        let dir = tempfile::tempdir().unwrap();
        let server = test_server(dir.path(), test_identity(true), Duration::from_secs(60));
        for dataset in ["tank/vms", "tank/apps"] {
            for route in [
                "/api/v1/index/search",
                "/api/v1/index/status",
                "/api/v1/index/sync",
            ] {
                let request = Request::builder()
                    .method("POST")
                    .uri(route)
                    .header("authorization", "Bearer token")
                    .header("content-type", "application/json")
                    .body(Body::from(
                        serde_json::json!({"dataset": dataset, "uid": "alice", "query": "x"})
                            .to_string(),
                    ))
                    .unwrap();
                let resp = server.router().oneshot(request).await.unwrap();
                assert_eq!(resp.status(), StatusCode::NOT_FOUND, "{route} {dataset}");
            }
        }
    }

    #[tokio::test]
    async fn search_refuses_disabled_users_without_results() {
        let dir = tempfile::tempdir().unwrap();
        let server = test_server(dir.path(), test_identity(false), Duration::from_secs(60));
        let index = server.index_manager();
        seed_index(&index, dir.path(), "tank/docs", &[("a.txt", "needle")]);
        let (status, body) = broker_search(&server, "alice", "needle", 10, 0).await;
        assert_eq!(status, StatusCode::FORBIDDEN);
        assert!(!body.to_string().contains("a.txt"));
        assert!(body.get("hits").is_none());
    }

    #[tokio::test]
    async fn group_change_takes_effect_without_reindexing() {
        let dir = tempfile::tempdir().unwrap();
        let identity = test_identity(true);
        let server = test_server(dir.path(), identity.clone(), Duration::from_millis(5));
        let index = server.index_manager();
        seed_index(
            &index,
            dir.path(),
            "tank/docs",
            &[("team.txt", "needle team")],
        );
        let mut server = server;
        let target_gid = naslos_identity::canonical_group_gid("group10042") as u32;
        let readable_override: ReadableOverride = Arc::new(move |identity, _dataset, _path| {
            identity.supplementary_gids.contains(&target_gid)
        });
        // Test hook is only compiled into test builds.
        Arc::get_mut(&mut server.state)
            .expect("unique state")
            .readable_override = Some(readable_override);

        let (status, body) = broker_search(&server, "alice", "needle", 10, 0).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body["hits"].as_array().unwrap().len(), 0);

        identity
            .groups
            .lock()
            .unwrap()
            .push("group10042".to_string());
        tokio::time::sleep(Duration::from_millis(25)).await;
        let (status, body) = broker_search(&server, "alice", "needle", 10, 0).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body["hits"].as_array().unwrap().len(), 1);
        assert_eq!(body["hits"][0]["path"], "team.txt");
    }

    #[tokio::test]
    async fn symlinks_nested_paths_and_odd_names_are_confined() {
        let dir = tempfile::tempdir().unwrap();
        let server = test_server(dir.path(), test_identity(true), Duration::from_secs(60));
        let index = server.index_manager();
        let odd = "odd name (1) [x] — ü.txt";
        seed_index(
            &index,
            dir.path(),
            "tank/docs",
            &[
                (odd, "needle odd file"),
                ("link.txt", "needle symlink hit"),
                ("child/secret.txt", "needle nested"),
                ("../escape.txt", "needle escape"),
            ],
        );
        let ds = dir.path().join("tank/docs");
        // The symlink path is in the index by hand; the worker must refuse it.
        let _ = std::fs::remove_file(ds.join("link.txt"));
        std::os::unix::fs::symlink(ds.join(odd), ds.join("link.txt")).unwrap();
        // A nested dataset path is never reachable through the parent worker.
        let child = ds.join("child");
        std::fs::set_permissions(&child, std::fs::Permissions::from_mode(0o000)).unwrap();

        let (status, body) = broker_search(&server, "alice", "needle", 10, 0).await;
        assert_eq!(status, StatusCode::OK);
        let hits = body["hits"].as_array().unwrap();
        assert_eq!(hits.len(), 1, "{body}");
        assert_eq!(hits[0]["path"], odd);
        let text = body.to_string();
        assert!(!text.contains("link.txt"));
        assert!(!text.contains("secret.txt"));
        assert!(!text.contains("escape.txt"));
        let _ = std::fs::set_permissions(&child, std::fs::Permissions::from_mode(0o755));
    }

    #[tokio::test]
    async fn search_dedupes_chunks_before_limiting_and_still_fills_the_page() {
        let dir = tempfile::tempdir().unwrap();
        let server = test_server(dir.path(), test_identity(true), Duration::from_secs(60));
        let index = server.index_manager();
        seed_index(
            &index,
            dir.path(),
            "tank/docs",
            &[
                ("a-secret.txt", "needle hidden"),
                ("b-public.txt", "needle visible"),
            ],
        );
        // Replace the hidden file with 60 higher-ranked matching chunks so a
        // SQL LIMIT applied before path dedupe would hide the visible file.
        let paths = index.ensure_index_dir("tank/docs").unwrap();
        let mut store = SqliteVectorStore::open(&paths.index_dir.join("index.sqlite"), 3).unwrap();
        let id = store
            .upsert_file(&FileRecord {
                path: "a-secret.txt".into(),
                content_hash: "many".into(),
                kind: "text".into(),
                status: "indexed".into(),
                ..Default::default()
            })
            .unwrap();
        let chunks: Vec<(String, u64)> = (0..60)
            .map(|i| (format!("needle needle needle hidden {i}"), 1))
            .collect();
        store.replace_chunks(id, "a-secret.txt", &chunks).unwrap();
        store.flush().unwrap();
        drop(store);

        let secret = dir.path().join("tank/docs/a-secret.txt");
        std::fs::set_permissions(&secret, std::fs::Permissions::from_mode(0o000)).unwrap();
        let (status, body) = broker_search(&server, "alice", "needle", 1, 0).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["hits"].as_array().unwrap().len(), 1, "{body}");
        assert_eq!(body["hits"][0]["path"], "b-public.txt");
        assert_eq!(body["hasMore"], false);
        let _ = std::fs::set_permissions(&secret, std::fs::Permissions::from_mode(0o644));
    }

    #[tokio::test]
    async fn search_rejects_paging_beyond_aligned_limits() {
        let dir = tempfile::tempdir().unwrap();
        let server = test_server(dir.path(), test_identity(true), Duration::from_secs(60));
        let index = server.index_manager();
        seed_index(&index, dir.path(), "tank/docs", &[("a.txt", "needle")]);
        for (offset, limit) in [(401usize, 10usize), (0, 0), (0, 501)] {
            let request = Request::builder()
                .method("POST")
                .uri("/api/v1/index/search")
                .header("authorization", "Bearer token")
                .header("content-type", "application/json")
                .body(Body::from(
                    serde_json::json!({
                        "dataset": "tank/docs",
                        "uid": "alice",
                        "query": "needle",
                        "limit": limit,
                        "offset": offset
                    })
                    .to_string(),
                ))
                .unwrap();
            let resp = server.router().oneshot(request).await.unwrap();
            assert_eq!(
                resp.status(),
                StatusCode::BAD_REQUEST,
                "offset={offset} limit={limit}"
            );
        }
        // The aligned maximum window is accepted.
        let request = Request::builder()
            .method("POST")
            .uri("/api/v1/index/search")
            .header("authorization", "Bearer token")
            .header("content-type", "application/json")
            .body(Body::from(
                serde_json::json!({
                    "dataset": "tank/docs",
                    "uid": "alice",
                    "query": "needle",
                    "limit": 500,
                    "offset": 400
                })
                .to_string(),
            ))
            .unwrap();
        let resp = server.router().oneshot(request).await.unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
    }

    #[tokio::test]
    async fn search_pages_permitted_hits_without_leaking_hidden_counts() {
        let dir = tempfile::tempdir().unwrap();
        let server = test_server(dir.path(), test_identity(true), Duration::from_secs(60));
        let index = server.index_manager();
        seed_index(
            &index,
            dir.path(),
            "tank/docs",
            &[
                ("a.txt", "needle one"),
                ("b.txt", "needle two"),
                ("c.txt", "needle three"),
            ],
        );
        let (status, first) = broker_search(&server, "alice", "needle", 2, 0).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(first["hits"].as_array().unwrap().len(), 2);
        assert_eq!(first["hasMore"], true);
        let (status, second) = broker_search(&server, "alice", "needle", 2, 2).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(second["hits"].as_array().unwrap().len(), 1);
        assert_eq!(second["hasMore"], false);
    }
}
