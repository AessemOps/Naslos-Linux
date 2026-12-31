//! Internal broker routes for per-dataset extraction/indexing (FR-RAG).
//!
//! Only `naslos-api` calls these behind `FILES_TOKEN`; the public admin API
//! (`/api/ai/*`) and C3 search routes live in the API. Every handler checks the
//! quiesce gate and runs the blocking SQLite/walk work off the async runtime.

use super::error::{json_response, read_json, write_error, MAX_JSON_BODY_BYTES};
use super::AppState;
use crate::index::manager::IndexManager;
use crate::index::scan::{
    apply_vectors, dry_scan as run_dry_scan, pending_chunks, search as run_search, sync_dataset,
    DryScanRequest, PendingRequest, SearchRequest, SyncRequest, VectorsRequest,
};
use crate::index::DatasetIndexStatus;
use axum::body::Body;
use axum::extract::State;
use axum::http::StatusCode;
use axum::response::Response;
use serde::Deserialize;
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
    if let Err(resp) = validate_dataset(&req.dataset) {
        return resp;
    }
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

pub async fn search(State(state): State<Arc<AppState>>, body: Body) -> Response {
    let req: SearchRequest = match read_json(body, MAX_JSON_BODY_BYTES).await {
        Ok(req) => req,
        Err(resp) => return resp,
    };
    if let Err(resp) = validate_dataset(&req.dataset) {
        return resp;
    }
    match blocking(state.index.clone(), move |manager| {
        run_search(manager, &req)
    })
    .await
    {
        Ok(response) => json_response(StatusCode::OK, &response),
        Err(resp) => resp,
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
}
