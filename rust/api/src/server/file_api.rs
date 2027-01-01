//! Public `/api/files/*` routes (FR-FILE-08 onward).
//!
//! The handlers authenticate the caller through the normal proxy/role path
//! (signed-in baseline, MCP tokens refused), resolve the public dataset GUID
//! against the agent's authoritative dataset list, and proxy the operation to
//! the `naslos-files` broker. Every mutation is audited by the generic audit
//! middleware (the chunk route is deliberately exempt: begin/commit/cancel are
//! the audited upload events, FR-FILE-11).

use crate::auth::UserInfo;
use crate::files::FilesError;
use crate::json;
use crate::state::AppState;
use axum::body::Body;
use axum::extract::{Extension, Path as AxumPath, Query, State};
use axum::http::{header, HeaderMap, HeaderValue, StatusCode};
use axum::response::Response;
use futures::TryStreamExt;
use serde::Deserialize;
use serde_json::{json as j, Value};
use std::collections::HashMap;
use std::sync::Arc;

fn err(status: StatusCode, msg: impl Into<String>) -> Response {
    json(status, j!({ "error": msg.into() }))
}

fn bad_request(msg: impl Into<String>) -> Response {
    err(StatusCode::BAD_REQUEST, msg)
}

async fn read_json<T: serde::de::DeserializeOwned>(body: Body) -> Result<T, Response> {
    let bytes = axum::body::to_bytes(body, 4 << 20)
        .await
        .map_err(|e| bad_request(e.to_string()))?;
    serde_json::from_slice(&bytes).map_err(|e| bad_request(e.to_string()))
}

/// MCP tokens have no POSIX identity and are refused on every file route.
pub(crate) fn check_user(user: &UserInfo) -> Result<(), Response> {
    if user.username.starts_with("mcp:") {
        return Err(err(
            StatusCode::FORBIDDEN,
            "MCP tokens have no POSIX identity and cannot access files",
        ));
    }
    Ok(())
}

pub(crate) fn files_client(state: &AppState) -> Result<Arc<crate::files::Client>, Response> {
    if let Some(client) = &state.files {
        return Ok(client.clone());
    }
    if let Some(problem) = &state.files_config_error {
        return Err(err(
            StatusCode::SERVICE_UNAVAILABLE,
            format!("files service is unavailable (misconfigured): {problem}"),
        ));
    }
    Err(err(
        StatusCode::SERVICE_UNAVAILABLE,
        "files service is unavailable",
    ))
}

/// FR-FILE-17: a broker outage is a clear 503 for files only; SMB/NFS and the
/// rest of the UI are unaffected because only these routes use this client.
pub(crate) fn broker_error(e: FilesError) -> Response {
    if e.status == 0 {
        return err(
            StatusCode::SERVICE_UNAVAILABLE,
            format!("files service is unavailable: {}", e.message),
        );
    }
    let status = StatusCode::from_u16(e.status).unwrap_or(StatusCode::BAD_GATEWAY);
    // A 401 from the broker is an API<->broker credential problem, not the
    // user's authentication; surface it as a gateway error.
    let status = if status == StatusCode::UNAUTHORIZED || status == StatusCode::FORBIDDEN {
        // Permission denials from the worker are 403 and meaningful to the user;
        // only the broker's own bearer-token refusal is a 401.
        if e.status == 401 {
            StatusCode::BAD_GATEWAY
        } else {
            status
        }
    } else {
        status
    };
    err(status, e.message)
}

pub(crate) fn agent_client(state: &AppState) -> Result<Arc<crate::agent::Client>, Response> {
    state.agent.clone().ok_or_else(|| {
        err(
            StatusCode::SERVICE_UNAVAILABLE,
            "the agent is unavailable; datasets cannot be resolved",
        )
    })
}

pub(crate) async fn list_datasets(
    state: &AppState,
) -> Result<Vec<crate::agent::Dataset>, Response> {
    let client = agent_client(state)?;
    client.list_datasets().await.map_err(|e| {
        err(
            StatusCode::SERVICE_UNAVAILABLE,
            format!("the agent is unavailable; datasets cannot be resolved: {e}"),
        )
    })
}

pub(crate) fn dataset_id(dataset: &crate::agent::Dataset) -> String {
    if dataset.guid.trim().is_empty() {
        dataset.name.clone()
    } else {
        dataset.guid.clone()
    }
}

fn share_targets(state: &AppState) -> Vec<String> {
    let shares = state.shares.lock().unwrap();
    shares
        .list()
        .into_iter()
        .map(|s| s.path.trim().trim_end_matches('/').to_string())
        .filter(|p| !p.is_empty())
        .collect()
}

fn buddy_receive_dataset(state: &AppState, datasets: &[crate::agent::Dataset]) -> Option<String> {
    let buddy = state.node_settings.buddy();
    if !buddy.receive_enabled {
        return None;
    }
    let host = buddy.receive_host_path.trim();
    if host.is_empty() {
        return None;
    }
    crate::node_settings::dataset_for_mountpoint(datasets, host)
}

/// Apply the broker's static visibility rules on the API side for single-file
/// operations. The broker enforces the same rules again for visibility and
/// worker probes; this rejects hidden/locked datasets early with a 404/409.
pub(crate) fn validate_visible_dataset(
    state: &AppState,
    datasets: &[crate::agent::Dataset],
    dataset: &crate::agent::Dataset,
) -> Result<(), Response> {
    let name = dataset.name.as_str();
    let parts: Vec<&str> = name.split('/').collect();
    if parts.is_empty() || name.trim().is_empty() {
        return Err(err(StatusCode::NOT_FOUND, "dataset not found"));
    }
    if parts.iter().any(|p| *p == ".zfs" || *p == ".naslos")
        || name.contains('\0')
        || name.contains('\\')
    {
        return Err(err(StatusCode::NOT_FOUND, "dataset not found"));
    }
    if parts.len() >= 2 && matches!(parts[1], "vms" | "apps") {
        return Err(err(StatusCode::NOT_FOUND, "dataset not found"));
    }
    if parts.len() == 1 {
        let is_share = share_targets(state)
            .iter()
            .any(|target| target == name || target == dataset.mountpoint.trim_end_matches('/'));
        if !is_share {
            return Err(err(StatusCode::NOT_FOUND, "dataset not found"));
        }
    }
    if let Some(buddy) = buddy_receive_dataset(state, datasets) {
        if name == buddy || name.starts_with(&format!("{buddy}/")) {
            return Err(err(StatusCode::NOT_FOUND, "dataset not found"));
        }
    }
    let encrypted =
        !dataset.encryption.is_empty() && dataset.encryption != "off" && dataset.encryption != "-";
    let lock_state = if !encrypted {
        match dataset.keystatus.as_str() {
            "" | "-" | "none" | "available" => 0,
            _ => 1,
        }
    } else {
        match dataset.keystatus.as_str() {
            "available" => 0,
            "unavailable" => 2,
            _ => 1,
        }
    };
    match lock_state {
        0 => Ok(()),
        2 => Err(err(
            StatusCode::CONFLICT,
            format!("dataset {name} is locked; unlock it to access files"),
        )),
        _ => Err(err(
            StatusCode::CONFLICT,
            format!("dataset {name} lock state is unknown; refusing access"),
        )),
    }
}

pub(crate) async fn resolve_dataset(
    state: &AppState,
    id: &str,
) -> Result<crate::agent::Dataset, Response> {
    if id.trim().is_empty() {
        return Err(bad_request("dataset is required"));
    }
    let datasets = list_datasets(state).await?;
    let dataset = datasets
        .iter()
        .find(|d| dataset_id(d) == id || d.name == id)
        .cloned()
        .ok_or_else(|| err(StatusCode::NOT_FOUND, "dataset not found"))?;
    validate_visible_dataset(state, &datasets, &dataset)?;
    Ok(dataset)
}

// ---------------------------------------------------------------------------
// Roots
// ---------------------------------------------------------------------------

#[derive(serde::Serialize)]
#[serde(rename_all = "camelCase")]
struct BrokerDatasetMeta {
    name: String,
    guid: String,
    mountpoint: String,
    kind: String,
    encryption: String,
    keystatus: String,
    mounted: bool,
}

fn broker_meta(datasets: &[crate::agent::Dataset]) -> Vec<BrokerDatasetMeta> {
    datasets
        .iter()
        .map(|d| BrokerDatasetMeta {
            name: d.name.clone(),
            guid: dataset_id(d),
            mountpoint: d.mountpoint.clone(),
            kind: "filesystem".to_string(),
            encryption: d.encryption.clone(),
            keystatus: d.keystatus.clone(),
            mounted: d.mounted,
        })
        .collect()
}

pub(crate) async fn visible_roots(
    state: &AppState,
    user: &UserInfo,
) -> Result<Vec<Value>, Response> {
    let client = files_client(state)?;
    let datasets = list_datasets(state).await?;
    let buddy = buddy_receive_dataset(state, &datasets);
    let body = j!({
        "uid": user.username,
        "datasets": broker_meta(&datasets),
        "shareTargets": share_targets(state),
        "buddyReceive": buddy,
    });
    let value = client
        .post_json_value("/api/v1/datasets/visible", &body)
        .await
        .map_err(broker_error)?;
    Ok(value
        .get("roots")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default())
}

pub async fn roots_get(
    State(state): State<Arc<AppState>>,
    Extension(user): Extension<Arc<UserInfo>>,
) -> Response {
    if let Err(resp) = check_user(&user) {
        return resp;
    }
    let roots = match visible_roots(&state, &user).await {
        Ok(roots) => roots,
        Err(resp) => return resp,
    };
    let shares = state.shares.lock().unwrap().list();
    let out: Vec<Value> = roots
        .into_iter()
        .map(|root| {
            let name = root
                .get("dataset")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string();
            let guid = root
                .get("guid")
                .and_then(Value::as_str)
                .filter(|g| !g.is_empty())
                .map(str::to_string)
                .unwrap_or_else(|| name.clone());
            let mountpoint = root.get("mountpoint").and_then(Value::as_str).unwrap_or("");
            let locked = root.get("locked").and_then(Value::as_bool).unwrap_or(false);
            let accessible = root
                .get("accessible")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let display = shares
                .iter()
                .find(|s| {
                    !s.path.trim().is_empty()
                        && (s.path.trim().trim_end_matches('/') == mountpoint.trim_end_matches('/')
                            || s.path.trim().trim_end_matches('/') == name)
                })
                .map(|s| s.name.clone())
                .or_else(|| name.rsplit('/').next().map(str::to_string))
                .unwrap_or_else(|| name.clone());
            let index = state.node_settings.ai();
            let index_settings = index
                .datasets
                .iter()
                .find(|entry| entry.dataset == guid || entry.dataset == name);
            let scope = index_settings
                .and_then(|settings| {
                    index
                        .connections
                        .iter()
                        .find(|connection| connection.id == settings.embedding_connection_id)
                })
                .map(|connection| {
                    crate::rag::connection_scope_with_config(connection, &state.ai_net)
                });
            let indexing_enabled = index_settings.is_some_and(|settings| settings.enabled);
            let (ask_available, ask_consent_required, ask_unavailable_reason) = if !indexing_enabled
            {
                (false, false, Some("indexing_disabled"))
            } else {
                match index_settings {
                    None => (false, false, Some("no_answer_model")),
                    Some(settings) if settings.answer_connection_id.trim().is_empty() => {
                        (false, false, Some("no_answer_model"))
                    }
                    Some(settings) => match index
                        .connections
                        .iter()
                        .find(|connection| connection.id == settings.answer_connection_id)
                    {
                        None => (false, false, Some("no_answer_model")),
                        Some(connection) if !connection.enabled => {
                            (false, false, Some("answer_provider_unavailable"))
                        }
                        Some(connection) => {
                            let model = if settings.answer_model.trim().is_empty() {
                                connection.answer_model.trim()
                            } else {
                                settings.answer_model.trim()
                            };
                            if model.is_empty() {
                                (false, false, Some("no_answer_model"))
                            } else if !crate::rag::answer_connection_consent_ok_with_config(
                                settings,
                                connection,
                                &guid,
                                &name,
                                &state.ai_net,
                            ) {
                                (false, true, Some("consent_required"))
                            } else {
                                (true, false, None)
                            }
                        }
                    },
                }
            };
            let mut root = j!({
                "dataset": guid,
                "name": display,
                "datasetName": name,
                "locked": locked,
                "writable": accessible,
                "indexingEnabled": indexing_enabled,
                "askAvailable": ask_available,
                "askConsentRequired": ask_consent_required,
                "askUnavailableReason": ask_unavailable_reason,
            });
            if let Some(scope) = scope {
                root["scope"] = Value::String(scope);
            }
            root
        })
        .collect();
    json(StatusCode::OK, Value::Array(out))
}

// ---------------------------------------------------------------------------
// List / stat
// ---------------------------------------------------------------------------

pub async fn list_get(
    State(state): State<Arc<AppState>>,
    Extension(user): Extension<Arc<UserInfo>>,
    Query(query): Query<HashMap<String, String>>,
) -> Response {
    if let Err(resp) = check_user(&user) {
        return resp;
    }
    let dataset_id = query.get("dataset").cloned().unwrap_or_default();
    let dataset = match resolve_dataset(&state, &dataset_id).await {
        Ok(d) => d,
        Err(resp) => return resp,
    };
    let client = match files_client(&state) {
        Ok(c) => c,
        Err(resp) => return resp,
    };
    let offset = query
        .get("offset")
        .and_then(|v| v.parse::<usize>().ok())
        .unwrap_or(0);
    let limit = query
        .get("limit")
        .and_then(|v| v.parse::<usize>().ok())
        .unwrap_or(100);
    let path = query.get("path").cloned().unwrap_or_default();
    let body = j!({
        "uid": user.username,
        "dataset": dataset.name,
        "path": path,
        "offset": offset,
        "limit": limit,
    });
    match client.post_json_value("/api/v1/files/list", &body).await {
        Ok(value) => json(StatusCode::OK, value),
        Err(e) => broker_error(e),
    }
}

pub async fn stat_get(
    State(state): State<Arc<AppState>>,
    Extension(user): Extension<Arc<UserInfo>>,
    Query(query): Query<HashMap<String, String>>,
) -> Response {
    if let Err(resp) = check_user(&user) {
        return resp;
    }
    let dataset_id = query.get("dataset").cloned().unwrap_or_default();
    let dataset = match resolve_dataset(&state, &dataset_id).await {
        Ok(d) => d,
        Err(resp) => return resp,
    };
    let client = match files_client(&state) {
        Ok(c) => c,
        Err(resp) => return resp,
    };
    let body = j!({
        "uid": user.username,
        "dataset": dataset.name,
        "path": query.get("path").cloned().unwrap_or_default(),
    });
    match client.post_json_value("/api/v1/files/stat", &body).await {
        Ok(value) => json(StatusCode::OK, value),
        Err(e) => broker_error(e),
    }
}

// ---------------------------------------------------------------------------
// Mutations
// ---------------------------------------------------------------------------

#[derive(Default, Deserialize)]
struct MkdirRequest {
    #[serde(default)]
    dataset: String,
    #[serde(default)]
    path: String,
    #[serde(default)]
    name: String,
}

pub async fn mkdir_post(
    State(state): State<Arc<AppState>>,
    Extension(user): Extension<Arc<UserInfo>>,
    body: Body,
) -> Response {
    if let Err(resp) = check_user(&user) {
        return resp;
    }
    let req: MkdirRequest = match read_json(body).await {
        Ok(r) => r,
        Err(resp) => return resp,
    };
    let dataset = match resolve_dataset(&state, &req.dataset).await {
        Ok(d) => d,
        Err(resp) => return resp,
    };
    let client = match files_client(&state) {
        Ok(c) => c,
        Err(resp) => return resp,
    };
    let body = j!({
        "uid": user.username,
        "dataset": dataset.name,
        "path": req.path,
        "name": req.name,
    });
    match client.post_json_value("/api/v1/files/mkdir", &body).await {
        Ok(_) => {
            crate::rag::notify_browser_change(&state, &dataset.name);
            json(StatusCode::OK, j!({ "ok": true }))
        }
        Err(e) => broker_error(e),
    }
}

pub async fn rename_post(
    State(state): State<Arc<AppState>>,
    Extension(user): Extension<Arc<UserInfo>>,
    body: Body,
) -> Response {
    if let Err(resp) = check_user(&user) {
        return resp;
    }
    let req: MkdirRequest = match read_json(body).await {
        Ok(r) => r,
        Err(resp) => return resp,
    };
    let dataset = match resolve_dataset(&state, &req.dataset).await {
        Ok(d) => d,
        Err(resp) => return resp,
    };
    let client = match files_client(&state) {
        Ok(c) => c,
        Err(resp) => return resp,
    };
    let body = j!({
        "uid": user.username,
        "dataset": dataset.name,
        "path": req.path,
        "name": req.name,
    });
    match client.post_json_value("/api/v1/files/rename", &body).await {
        Ok(_) => {
            crate::rag::notify_browser_change(&state, &dataset.name);
            json(StatusCode::OK, j!({ "ok": true }))
        }
        Err(e) => broker_error(e),
    }
}

#[derive(Default, Deserialize)]
struct ToTarget {
    #[serde(default)]
    dataset: String,
    #[serde(default)]
    path: String,
}

#[derive(Default, Deserialize)]
struct MoveRequest {
    #[serde(default)]
    dataset: String,
    #[serde(default)]
    path: String,
    #[serde(default)]
    to: ToTarget,
}

async fn copy_or_move(
    state: Arc<AppState>,
    user: Arc<UserInfo>,
    req: MoveRequest,
    endpoint: &str,
) -> Response {
    if let Err(resp) = check_user(&user) {
        return resp;
    }
    let from = match resolve_dataset(&state, &req.dataset).await {
        Ok(d) => d,
        Err(resp) => return resp,
    };
    let to = match resolve_dataset(&state, &req.to.dataset).await {
        Ok(d) => d,
        Err(resp) => return resp,
    };
    let client = match files_client(&state) {
        Ok(c) => c,
        Err(resp) => return resp,
    };
    let body = j!({
        "uid": user.username,
        "dataset": from.name,
        "path": req.path,
        "to": { "dataset": to.name, "path": req.to.path },
    });
    match client.post_json_value(endpoint, &body).await {
        Ok(value) => {
            crate::rag::notify_browser_change(&state, &from.name);
            if to.name != from.name {
                crate::rag::notify_browser_change(&state, &to.name);
            }
            if value.get("jobId").is_some() {
                json(StatusCode::ACCEPTED, value)
            } else {
                json(StatusCode::OK, value)
            }
        }
        Err(e) => broker_error(e),
    }
}

pub async fn move_post(
    State(state): State<Arc<AppState>>,
    Extension(user): Extension<Arc<UserInfo>>,
    body: Body,
) -> Response {
    let req: MoveRequest = match read_json(body).await {
        Ok(r) => r,
        Err(resp) => return resp,
    };
    copy_or_move(state, user, req, "/api/v1/files/move").await
}

pub async fn copy_post(
    State(state): State<Arc<AppState>>,
    Extension(user): Extension<Arc<UserInfo>>,
    body: Body,
) -> Response {
    let req: MoveRequest = match read_json(body).await {
        Ok(r) => r,
        Err(resp) => return resp,
    };
    copy_or_move(state, user, req, "/api/v1/files/copy").await
}

#[derive(Default, Deserialize)]
struct DatasetPathRequest {
    #[serde(default)]
    dataset: String,
    #[serde(default)]
    path: String,
}

pub async fn delete_post(
    State(state): State<Arc<AppState>>,
    Extension(user): Extension<Arc<UserInfo>>,
    body: Body,
) -> Response {
    if let Err(resp) = check_user(&user) {
        return resp;
    }
    let req: DatasetPathRequest = match read_json(body).await {
        Ok(r) => r,
        Err(resp) => return resp,
    };
    let dataset = match resolve_dataset(&state, &req.dataset).await {
        Ok(d) => d,
        Err(resp) => return resp,
    };
    let client = match files_client(&state) {
        Ok(c) => c,
        Err(resp) => return resp,
    };
    let body = j!({
        "uid": user.username,
        "dataset": dataset.name,
        "path": req.path,
    });
    match client.post_json_value("/api/v1/files/delete", &body).await {
        Ok(item) => {
            crate::rag::notify_browser_change(&state, &dataset.name);
            json(StatusCode::OK, j!({ "ok": true, "item": item }))
        }
        Err(e) => broker_error(e),
    }
}

// ---------------------------------------------------------------------------
// Trash
// ---------------------------------------------------------------------------

pub async fn trash_get(
    State(state): State<Arc<AppState>>,
    Extension(user): Extension<Arc<UserInfo>>,
) -> Response {
    if let Err(resp) = check_user(&user) {
        return resp;
    }
    let client = match files_client(&state) {
        Ok(c) => c,
        Err(resp) => return resp,
    };
    let roots = match visible_roots(&state, &user).await {
        Ok(r) => r,
        Err(resp) => return resp,
    };
    let datasets = match list_datasets(&state).await {
        Ok(d) => d,
        Err(resp) => return resp,
    };
    let mut items = Vec::new();
    for root in roots {
        let name = root
            .get("dataset")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        let locked = root.get("locked").and_then(Value::as_bool).unwrap_or(false);
        let accessible = root
            .get("accessible")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        if name.is_empty() || locked || !accessible {
            continue;
        }
        let guid = datasets
            .iter()
            .find(|d| d.name == name)
            .map(dataset_id)
            .unwrap_or_else(|| name.clone());
        let body = j!({ "uid": user.username, "dataset": name });
        match client
            .post_json_value("/api/v1/files/trash/list", &body)
            .await
        {
            Ok(Value::Array(list)) => {
                for mut item in list {
                    if let Some(obj) = item.as_object_mut() {
                        obj.insert("dataset".into(), Value::String(guid.clone()));
                    }
                    items.push(item);
                }
            }
            Ok(_) => {}
            Err(e) => return broker_error(e),
        }
    }
    json(StatusCode::OK, Value::Array(items))
}

#[derive(Default, Deserialize)]
struct TrashRestoreRequest {
    #[serde(default)]
    dataset: String,
    #[serde(default)]
    id: String,
}

pub async fn trash_restore_post(
    State(state): State<Arc<AppState>>,
    Extension(user): Extension<Arc<UserInfo>>,
    body: Body,
) -> Response {
    if let Err(resp) = check_user(&user) {
        return resp;
    }
    let req: TrashRestoreRequest = match read_json(body).await {
        Ok(r) => r,
        Err(resp) => return resp,
    };
    let dataset = match resolve_dataset(&state, &req.dataset).await {
        Ok(d) => d,
        Err(resp) => return resp,
    };
    let client = match files_client(&state) {
        Ok(c) => c,
        Err(resp) => return resp,
    };
    let body = j!({
        "uid": user.username,
        "dataset": dataset.name,
        "id": req.id,
    });
    match client
        .post_json_value("/api/v1/files/trash/restore", &body)
        .await
    {
        Ok(_) => {
            crate::rag::notify_browser_change(&state, &dataset.name);
            json(StatusCode::OK, j!({ "ok": true }))
        }
        Err(e) => broker_error(e),
    }
}

#[derive(Default, Deserialize)]
struct TrashEmptyRequest {
    #[serde(default)]
    dataset: Option<String>,
}

pub async fn trash_empty_post(
    State(state): State<Arc<AppState>>,
    Extension(user): Extension<Arc<UserInfo>>,
    body: Body,
) -> Response {
    if let Err(resp) = check_user(&user) {
        return resp;
    }
    let req: TrashEmptyRequest = match read_json(body).await {
        Ok(r) => r,
        Err(resp) => return resp,
    };
    let client = match files_client(&state) {
        Ok(c) => c,
        Err(resp) => return resp,
    };
    let mut names = Vec::new();
    match req.dataset {
        Some(id) => {
            if id.trim().is_empty() {
                return bad_request("dataset must not be empty");
            }
            let dataset = match resolve_dataset(&state, &id).await {
                Ok(d) => d,
                Err(resp) => return resp,
            };
            names.push(dataset.name);
        }
        None => {
            let roots = match visible_roots(&state, &user).await {
                Ok(r) => r,
                Err(resp) => return resp,
            };
            for root in roots {
                let locked = root.get("locked").and_then(Value::as_bool).unwrap_or(false);
                let accessible = root
                    .get("accessible")
                    .and_then(Value::as_bool)
                    .unwrap_or(false);
                if locked || !accessible {
                    continue;
                }
                if let Some(name) = root.get("dataset").and_then(Value::as_str) {
                    if !name.is_empty() {
                        names.push(name.to_string());
                    }
                }
            }
        }
    }
    let mut removed = 0u64;
    for name in names {
        let body = j!({ "uid": user.username, "dataset": name });
        match client
            .post_json_value("/api/v1/files/trash/empty", &body)
            .await
        {
            Ok(value) => {
                removed += value.get("removed").and_then(Value::as_u64).unwrap_or(0);
                crate::rag::notify_browser_change(&state, &name);
            }
            Err(e) => return broker_error(e),
        }
    }
    json(StatusCode::OK, j!({ "ok": true, "removed": removed }))
}

// ---------------------------------------------------------------------------
// Uploads
// ---------------------------------------------------------------------------

#[derive(Default, Deserialize)]
struct UploadBeginRequest {
    #[serde(default)]
    dataset: String,
    #[serde(default)]
    path: String,
    #[serde(default)]
    name: String,
    #[serde(default)]
    size: u64,
    #[serde(default)]
    overwrite: bool,
    #[serde(default, rename = "sessionId")]
    session_id: Option<String>,
}

pub async fn upload_begin_post(
    State(state): State<Arc<AppState>>,
    Extension(user): Extension<Arc<UserInfo>>,
    body: Body,
) -> Response {
    if let Err(resp) = check_user(&user) {
        return resp;
    }
    let req: UploadBeginRequest = match read_json(body).await {
        Ok(r) => r,
        Err(resp) => return resp,
    };
    let dataset = match resolve_dataset(&state, &req.dataset).await {
        Ok(d) => d,
        Err(resp) => return resp,
    };
    let client = match files_client(&state) {
        Ok(c) => c,
        Err(resp) => return resp,
    };
    let body = j!({
        "uid": user.username,
        "dataset": dataset.name,
        "path": req.path,
        "name": req.name,
        "size": req.size,
        "overwrite": req.overwrite,
        "sessionId": req.session_id,
    });
    match client
        .post_json_value("/api/v1/files/upload/begin", &body)
        .await
    {
        Ok(value) => json(StatusCode::OK, value),
        Err(e) => broker_error(e),
    }
}

pub async fn upload_chunk_put(
    State(state): State<Arc<AppState>>,
    Extension(user): Extension<Arc<UserInfo>>,
    AxumPath(session_id): AxumPath<String>,
    Query(query): Query<HashMap<String, String>>,
    body: Body,
) -> Response {
    if let Err(resp) = check_user(&user) {
        return resp;
    }
    if !valid_path_id(&session_id) {
        return bad_request("invalid upload session id");
    }
    let offset = match query
        .get("offset")
        .map(|v| v.trim())
        .unwrap_or("")
        .parse::<u64>()
    {
        Ok(v) => v,
        Err(_) => return bad_request("offset must be a number"),
    };
    let client = match files_client(&state) {
        Ok(c) => c,
        Err(resp) => return resp,
    };
    let path = format!(
        "/api/v1/files/upload/{}/chunk?offset={offset}&uid={}",
        percent_encode_component(&session_id),
        percent_encode_component(&user.username)
    );
    // Stream the request body through to the broker (8 MiB chunks by default).
    let stream = body.into_data_stream().map_err(std::io::Error::other);
    let req_body = reqwest::Body::wrap_stream(stream);
    match client.put_stream(&path, req_body).await {
        Ok(value) => json(StatusCode::OK, value),
        Err(e) => broker_error(e),
    }
}

pub(crate) fn percent_encode_component(value: &str) -> String {
    let mut out = String::new();
    for b in value.as_bytes() {
        if b.is_ascii_alphanumeric() || matches!(*b, b'-' | b'_' | b'~' | b':') {
            out.push(*b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

/// Validate a path parameter (upload session id / job id) before inserting
/// it into a broker URL so dot segments or slashes cannot escape the route.
fn valid_path_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 128
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
}

#[derive(Default, Deserialize)]
struct UploadCommitRequest {
    #[serde(default)]
    overwrite: bool,
}

pub async fn upload_commit_post(
    State(state): State<Arc<AppState>>,
    Extension(user): Extension<Arc<UserInfo>>,
    AxumPath(session_id): AxumPath<String>,
    body: Body,
) -> Response {
    if let Err(resp) = check_user(&user) {
        return resp;
    }
    if !valid_path_id(&session_id) {
        return bad_request("invalid upload session id");
    }
    let req: UploadCommitRequest = match read_json(body).await {
        Ok(r) => r,
        Err(resp) => return resp,
    };
    let client = match files_client(&state) {
        Ok(c) => c,
        Err(resp) => return resp,
    };
    let path = format!(
        "/api/v1/files/upload/{}/commit",
        percent_encode_component(&session_id)
    );
    let body = j!({
        "uid": user.username,
        "overwrite": req.overwrite,
    });
    match client.post_json_value(&path, &body).await {
        Ok(value) => {
            if let Some(dataset) = value.get("dataset").and_then(Value::as_str) {
                crate::rag::notify_browser_change(&state, dataset);
            }
            json(StatusCode::OK, j!({ "ok": true }))
        }
        Err(e) => broker_error(e),
    }
}

pub async fn upload_cancel_delete(
    State(state): State<Arc<AppState>>,
    Extension(user): Extension<Arc<UserInfo>>,
    AxumPath(session_id): AxumPath<String>,
) -> Response {
    if let Err(resp) = check_user(&user) {
        return resp;
    }
    if !valid_path_id(&session_id) {
        return bad_request("invalid upload session id");
    }
    let client = match files_client(&state) {
        Ok(c) => c,
        Err(resp) => return resp,
    };
    let path = format!(
        "/api/v1/files/upload/{}?uid={}",
        percent_encode_component(&session_id),
        percent_encode_component(&user.username)
    );
    match client.delete_json_value(&path).await {
        Ok(_) => json(StatusCode::OK, j!({ "ok": true })),
        Err(e) => broker_error(e),
    }
}

// ---------------------------------------------------------------------------
// Jobs
// ---------------------------------------------------------------------------

pub async fn jobs_get(
    State(state): State<Arc<AppState>>,
    Extension(user): Extension<Arc<UserInfo>>,
) -> Response {
    if let Err(resp) = check_user(&user) {
        return resp;
    }
    let client = match files_client(&state) {
        Ok(c) => c,
        Err(resp) => return resp,
    };
    let path = format!(
        "/api/v1/files/jobs?uid={}",
        percent_encode_component(&user.username)
    );
    match client.get_json_value(&path).await {
        Ok(value) => json(StatusCode::OK, value),
        Err(e) => broker_error(e),
    }
}

pub async fn job_get(
    State(state): State<Arc<AppState>>,
    Extension(user): Extension<Arc<UserInfo>>,
    AxumPath(id): AxumPath<String>,
) -> Response {
    if let Err(resp) = check_user(&user) {
        return resp;
    }
    if !valid_path_id(&id) {
        return bad_request("invalid job id");
    }
    let client = match files_client(&state) {
        Ok(c) => c,
        Err(resp) => return resp,
    };
    let path = format!(
        "/api/v1/files/jobs/{}?uid={}",
        percent_encode_component(&id),
        percent_encode_component(&user.username)
    );
    match client.get_json_value(&path).await {
        Ok(value) => json(StatusCode::OK, value),
        Err(e) => broker_error(e),
    }
}

pub async fn job_delete(
    State(state): State<Arc<AppState>>,
    Extension(user): Extension<Arc<UserInfo>>,
    AxumPath(id): AxumPath<String>,
) -> Response {
    if let Err(resp) = check_user(&user) {
        return resp;
    }
    if !valid_path_id(&id) {
        return bad_request("invalid job id");
    }
    let client = match files_client(&state) {
        Ok(c) => c,
        Err(resp) => return resp,
    };
    let path = format!(
        "/api/v1/files/jobs/{}?uid={}",
        percent_encode_component(&id),
        percent_encode_component(&user.username)
    );
    match client.delete_json_value(&path).await {
        Ok(_) => json(StatusCode::OK, j!({ "ok": true })),
        Err(e) => broker_error(e),
    }
}

// ---------------------------------------------------------------------------
// Download / preview streaming
// ---------------------------------------------------------------------------

async fn stream_file(
    state: Arc<AppState>,
    user: Arc<UserInfo>,
    query: HashMap<String, String>,
    headers: HeaderMap,
    preview: bool,
) -> Response {
    if let Err(resp) = check_user(&user) {
        return resp;
    }
    let dataset_id = query.get("dataset").cloned().unwrap_or_default();
    let dataset = match resolve_dataset(&state, &dataset_id).await {
        Ok(d) => d,
        Err(resp) => return resp,
    };
    let client = match files_client(&state) {
        Ok(c) => c,
        Err(resp) => return resp,
    };
    let path = query.get("path").cloned().unwrap_or_default();
    let endpoint = if preview {
        "/api/v1/files/preview"
    } else {
        "/api/v1/files/download"
    };
    let url_path = format!(
        "{endpoint}?uid={}&dataset={}&path={}",
        percent_encode_component(&user.username),
        percent_encode_component(&dataset.name),
        percent_encode_component(&path)
    );
    let mut forward: Vec<(&str, &str)> = Vec::new();
    let mut values = Vec::new();
    for (name, header_name) in [
        ("range", header::RANGE),
        ("if-none-match", header::IF_NONE_MATCH),
        ("if-range", header::IF_RANGE),
    ] {
        if let Some(v) = headers.get(&header_name).and_then(|v| v.to_str().ok()) {
            values.push((name, v.to_string()));
        }
    }
    for (name, value) in &values {
        forward.push((name, value.as_str()));
    }
    let resp = match client.stream_get(&url_path, &forward).await {
        Ok(r) => r,
        Err(e) => return broker_error(e),
    };
    let status = StatusCode::from_u16(resp.status().as_u16()).unwrap_or(StatusCode::BAD_GATEWAY);
    let mut out = Response::new(Body::empty());
    *out.status_mut() = status;
    for name in [
        header::CONTENT_TYPE,
        header::CONTENT_LENGTH,
        header::CONTENT_RANGE,
        header::CONTENT_DISPOSITION,
        header::ACCEPT_RANGES,
        header::ETAG,
    ] {
        if let Some(value) = resp.headers().get(&name) {
            out.headers_mut().insert(name, value.clone());
        }
    }
    out.headers_mut().insert(
        header::X_CONTENT_TYPE_OPTIONS,
        HeaderValue::from_static("nosniff"),
    );
    out.headers_mut().insert(
        header::CONTENT_SECURITY_POLICY,
        HeaderValue::from_static("default-src 'none'; sandbox"),
    );
    if status != StatusCode::NOT_MODIFIED {
        let stream = resp.bytes_stream();
        *out.body_mut() = Body::from_stream(stream);
    }
    out
}

pub async fn download_get(
    State(state): State<Arc<AppState>>,
    Extension(user): Extension<Arc<UserInfo>>,
    Query(query): Query<HashMap<String, String>>,
    headers: HeaderMap,
) -> Response {
    stream_file(state, user, query, headers, false).await
}

pub async fn preview_get(
    State(state): State<Arc<AppState>>,
    Extension(user): Extension<Arc<UserInfo>>,
    Query(query): Query<HashMap<String, String>>,
    headers: HeaderMap,
) -> Response {
    stream_file(state, user, query, headers, true).await
}

/// Daily purge loop: removes >30-day trash and stale upload parts for every
/// dataset the agent reports. Failures are logged; the next run retries.
pub async fn run_trash_purge_loop(state: Arc<AppState>) {
    loop {
        if let (Some(client), Some(agent)) = (state.files.clone(), state.agent.clone()) {
            match agent.list_datasets().await {
                Ok(datasets) => {
                    let names: Vec<String> = datasets.into_iter().map(|d| d.name).collect();
                    if !names.is_empty() {
                        if let Err(e) = client.purge_trash(&names).await {
                            tracing::warn!("daily trash/part purge failed: {e}");
                        }
                    }
                }
                Err(e) => tracing::warn!("daily trash purge skipped; agent unavailable: {e}"),
            }
        }
        tokio::time::sleep(std::time::Duration::from_secs(24 * 3600)).await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::auth::PROXY_SECRET_HEADER;
    use crate::server::{build_router, internal_router};
    use axum::extract::ConnectInfo;
    use axum::http::Request;
    use axum::routing::{get, post, put};
    use axum::{Json, Router};
    use serde_json::json;
    use std::net::SocketAddr;
    use std::sync::Mutex as StdMutex;
    use tower::ServiceExt;

    #[derive(Clone, Default)]
    struct BrokerLog {
        calls: Arc<StdMutex<Vec<(String, Value)>>>,
    }

    impl BrokerLog {
        fn push(&self, name: &str, value: Value) {
            self.calls.lock().unwrap().push((name.to_string(), value));
        }
        fn last(&self, name: &str) -> Value {
            self.calls
                .lock()
                .unwrap()
                .iter()
                .rev()
                .find(|(n, _)| n == name)
                .map(|(_, v)| v.clone())
                .unwrap_or(Value::Null)
        }
    }

    async fn spawn_router(router: Router) -> String {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let _ = axum::serve(listener, router).await;
        });
        format!("http://{addr}")
    }

    async fn mock_agent() -> String {
        let router = Router::new().route(
            "/api/v1/datasets",
            get(|| async {
                Json(json!([{
                    "name": "tank/data",
                    "guid": "g-1",
                    "mountpoint": "/var/mnt/tank/data",
                    "mounted": true,
                    "encryption": "off",
                    "keystatus": "none"
                }]))
            }),
        );
        spawn_router(router).await
    }

    async fn mock_broker(log: BrokerLog) -> String {
        let router = Router::new()
            .route(
                "/api/v1/datasets/visible",
                post(|State(log): State<BrokerLog>, Json(body): Json<Value>| async move {
                    log.push("visible", body.clone());
                    if body["uid"] == "down" {
                        return (
                            StatusCode::SERVICE_UNAVAILABLE,
                            Json(json!({"error":"LDAP unavailable: directory down"})),
                        );
                    }
                    (
                        StatusCode::OK,
                        Json(json!({"roots":[{
                            "dataset":"tank/data",
                            "guid":"g-1",
                            "mountpoint":"/var/mnt/tank/data",
                            "locked":false,
                            "accessible":true
                        }]})),
                    )
                }),
            )
            .route(
                "/api/v1/files/list",
                post(|State(log): State<BrokerLog>, Json(body): Json<Value>| async move {
                    log.push("list", body);
                    Json(json!({
                        "entries":[{
                            "name":"a.txt","path":"docs/a.txt","kind":"file","size":1,
                            "mtime":"2026-01-01T00:00:00Z","mime":"text/plain","previewable":true
                        }],
                        "total":1,"offset":0,"limit":100
                    }))
                }),
            )
            .route(
                "/api/v1/files/download",
                get(
                    |State(log): State<BrokerLog>,
                     Query(query): Query<HashMap<String, String>>,
                     headers: HeaderMap| async move {
                        log.push(
                            "download",
                            j!({
                                "query": query,
                                "range": headers.get("range").and_then(|v| v.to_str().ok()),
                            }),
                        );
                        if query.get("path").map(String::as_str) == Some("big.txt") {
                            let mut resp = Response::new(Body::from(
                                "{\"error\":\"requested range is not satisfiable\"}",
                            ));
                            *resp.status_mut() = StatusCode::RANGE_NOT_SATISFIABLE;
                            resp.headers_mut().insert(
                                header::CONTENT_RANGE,
                                HeaderValue::from_static("bytes */100"),
                            );
                            resp.headers_mut().insert(
                                header::CONTENT_TYPE,
                                HeaderValue::from_static("application/json"),
                            );
                            return resp;
                        }
                        let mut resp = Response::new(Body::from("234"));
                        *resp.status_mut() = StatusCode::PARTIAL_CONTENT;
                        resp.headers_mut().insert(
                            header::CONTENT_TYPE,
                            HeaderValue::from_static("application/octet-stream"),
                        );
                        resp.headers_mut().insert(
                            header::ETAG,
                            HeaderValue::from_static("\"e1\""),
                        );
                        resp.headers_mut().insert(
                            header::CONTENT_RANGE,
                            HeaderValue::from_static("bytes 0-2/10"),
                        );
                        resp.headers_mut().insert(
                            header::CONTENT_DISPOSITION,
                            HeaderValue::from_static("attachment; filename=\"file.txt\""),
                        );
                        resp
                    },
                ),
            )
            .route(
                "/api/v1/files/upload/begin",
                post(|State(log): State<BrokerLog>, Json(body): Json<Value>| async move {
                    log.push("begin", body);
                    Json(json!({"sessionId":"s1","offset":0,"chunkSize":8388608,"size":3}))
                }),
            )
            .route(
                "/api/v1/files/upload/{session}/chunk",
                put(
                    |State(log): State<BrokerLog>,
                     AxumPath(session): AxumPath<String>,
                     Query(query): Query<HashMap<String, String>>,
                     headers: HeaderMap,
                     body: Body| async move {
                        let bytes = axum::body::to_bytes(body, 1 << 20).await.unwrap();
                        log.push(
                            "chunk",
                            j!({
                                "session": session,
                                "query": query,
                                "contentType": headers.get("content-type").and_then(|v| v.to_str().ok()),
                                "body": String::from_utf8_lossy(&bytes).to_string(),
                            }),
                        );
                        Json(json!({"offset":0,"size":3}))
                    },
                ),
            )
            .route(
                "/api/v1/files/upload/{session}/commit",
                post(
                    |State(log): State<BrokerLog>,
                     AxumPath(session): AxumPath<String>,
                     Json(body): Json<Value>| async move {
                        log.push("commit", j!({"session": session, "body": body}));
                        Json(json!({"ok":true}))
                    },
                ),
            )
            .route(
                "/api/v1/files/trash/list",
                post(|State(log): State<BrokerLog>, Json(body): Json<Value>| async move {
                    log.push("trash", body);
                    Json(json!([{
                        "id":"t1","dataset":"tank/data","name":"x.txt",
                        "originalPath":"docs/x.txt","kind":"file","size":1,
                        "deletedAt":"2026-01-01T00:00:00Z"
                    }]))
                }),
            )
            .route(
                "/api/v1/files/jobs",
                get(|| async { Json(json!([])) }),
            )
            .with_state(log);
        spawn_router(router).await
    }

    fn signed(method: &str, uri: &str, content_type: Option<&str>, body: &str) -> Request<Body> {
        let mut builder = Request::builder()
            .method(method)
            .uri(uri)
            .extension(ConnectInfo(SocketAddr::from(([127, 0, 0, 1], 5555u16))))
            .header(PROXY_SECRET_HEADER, "test-secret")
            .header("Remote-User", "alice")
            .header("Remote-Groups", "naslos_users");
        if let Some(ct) = content_type {
            builder = builder.header("content-type", ct);
        }
        builder.body(Body::from(body.to_string())).unwrap()
    }

    async fn test_state(agent_url: &str, broker_url: &str) -> Arc<AppState> {
        let mut state = AppState::for_test("test-secret");
        state.agent = Some(Arc::new(
            crate::agent::Client::new(agent_url, "token", "").unwrap(),
        ));
        state.files = Some(Arc::new(
            crate::files::Client::new(broker_url, "token", "").unwrap(),
        ));
        Arc::new(state)
    }

    async fn body_json(resp: Response) -> Value {
        let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
            .await
            .unwrap();
        serde_json::from_slice(&bytes).unwrap_or(Value::Null)
    }

    #[tokio::test]
    async fn file_api_maps_guid_proxies_streams_and_audits_upload_events() {
        let log = BrokerLog::default();
        let agent = mock_agent().await;
        let broker = mock_broker(log.clone()).await;
        let state = test_state(&agent, &broker).await;
        let app = build_router(state.clone());

        // Roots maps the public dataset GUID and preserves the display fields.
        let resp = app
            .clone()
            .oneshot(signed("GET", "/api/files/roots", None, ""))
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let roots = body_json(resp).await;
        assert_eq!(roots[0]["dataset"], "g-1");
        assert_eq!(roots[0]["datasetName"], "tank/data");
        assert_eq!(roots[0]["writable"], true);
        let visible = log.last("visible");
        assert_eq!(visible["uid"], "alice");
        assert_eq!(visible["datasets"][0]["name"], "tank/data");

        // List resolves the GUID to the broker dataset name and keeps paging.
        let resp = app
            .clone()
            .oneshot(signed(
                "GET",
                "/api/files/list?dataset=g-1&path=docs&offset=2&limit=10",
                None,
                "",
            ))
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let listing = body_json(resp).await;
        assert_eq!(listing["total"], 1);
        let listed = log.last("list");
        assert_eq!(listed["dataset"], "tank/data");
        assert_eq!(listed["uid"], "alice");
        assert_eq!(listed["offset"], 2);
        assert_eq!(listed["limit"], 10);

        // Download streams the broker response with headers and CSP intact.
        let resp = app
            .clone()
            .oneshot(signed(
                "GET",
                "/api/files/download?dataset=g-1&path=file.txt",
                None,
                "",
            ))
            .await
            .unwrap();
        // No Range forwarded by this request, but the mock still answers 206.
        assert_eq!(resp.status(), StatusCode::PARTIAL_CONTENT);
        assert_eq!(resp.headers()[header::ETAG], "\"e1\"");
        assert_eq!(resp.headers()[header::X_CONTENT_TYPE_OPTIONS], "nosniff");
        assert!(resp.headers()[header::CONTENT_SECURITY_POLICY]
            .to_str()
            .unwrap()
            .contains("sandbox"));
        assert_eq!(
            resp.headers()[header::CONTENT_DISPOSITION],
            "attachment; filename=\"file.txt\""
        );
        let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
            .await
            .unwrap();
        assert_eq!(&bytes[..], b"234");
        let dl = log.last("download");
        assert_eq!(dl["query"]["dataset"], "tank/data");
        assert_eq!(dl["query"]["uid"], "alice");
        assert_eq!(dl["query"]["path"], "file.txt");

        // Range header is forwarded.
        let resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("GET")
                    .uri("/api/files/download?dataset=g-1&path=file.txt")
                    .extension(ConnectInfo(SocketAddr::from(([127, 0, 0, 1], 5555u16))))
                    .header(PROXY_SECRET_HEADER, "test-secret")
                    .header("Remote-User", "alice")
                    .header("Remote-Groups", "naslos_users")
                    .header("range", "bytes=0-2")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::PARTIAL_CONTENT);
        assert_eq!(log.last("download")["range"], "bytes=0-2");

        // Broker 416 keeps its Content-Range header.
        let resp = app
            .clone()
            .oneshot(signed(
                "GET",
                "/api/files/download?dataset=g-1&path=big.txt",
                None,
                "",
            ))
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::RANGE_NOT_SATISFIABLE);
        assert_eq!(resp.headers()[header::CONTENT_RANGE], "bytes */100");
        let _ = axum::body::to_bytes(resp.into_body(), usize::MAX).await;

        // A blank explicit dataset must not widen trash-empty to every root.
        let resp = app
            .clone()
            .oneshot(signed(
                "POST",
                "/api/files/trash/empty",
                Some("application/json"),
                r#"{"dataset":""}"#,
            ))
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::BAD_REQUEST);

        // Invalid/dot-only session ids are rejected before hitting the broker.
        let resp = app
            .clone()
            .oneshot(signed(
                "PUT",
                "/api/files/upload/..%2Fbad/chunk?offset=0",
                Some("application/octet-stream"),
                "abc",
            ))
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::BAD_REQUEST);

        // Upload begin/chunk/commit; the chunk bypasses the JSON audit trail.
        let resp = app
            .clone()
            .oneshot(signed(
                "POST",
                "/api/files/upload/begin",
                Some("application/json"),
                r#"{"dataset":"g-1","path":"docs","name":"a.txt","size":3}"#,
            ))
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        assert_eq!(log.last("begin")["dataset"], "tank/data");

        let resp = app
            .clone()
            .oneshot(signed(
                "PUT",
                "/api/files/upload/s1/chunk?offset=0",
                Some("application/octet-stream"),
                "abc",
            ))
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let chunk = log.last("chunk");
        assert_eq!(chunk["query"]["uid"], "alice");
        assert_eq!(chunk["query"]["offset"], "0");
        assert_eq!(chunk["body"], "abc");
        assert_eq!(chunk["contentType"], "application/octet-stream");

        let resp = app
            .clone()
            .oneshot(signed(
                "POST",
                "/api/files/upload/s1/commit",
                Some("application/json"),
                r#"{"overwrite":false}"#,
            ))
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        assert_eq!(log.last("commit")["body"]["uid"], "alice");

        let records = state
            .audit
            .query(&crate::audit::AuditQuery::default())
            .unwrap()
            .records;
        assert!(
            records
                .iter()
                .any(|r| r["action"]["name"] == "files.upload.begin"),
            "begin audited"
        );
        assert!(
            records
                .iter()
                .any(|r| r["action"]["name"] == "files.upload.commit"),
            "commit audited"
        );
        assert!(
            !records
                .iter()
                .any(|r| r["source"]["route"] == "/api/files/upload/{sessionId}/chunk"),
            "chunk must not be audited: {records:?}"
        );

        // Trash items merge datasets and expose the public GUID.
        let resp = app
            .clone()
            .oneshot(signed("GET", "/api/files/trash", None, ""))
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let trash = body_json(resp).await;
        assert_eq!(trash[0]["dataset"], "g-1");

        // LDAP refusal from the broker stays a 503 with the clear reason.
        let resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("GET")
                    .uri("/api/files/roots")
                    .extension(ConnectInfo(SocketAddr::from(([127, 0, 0, 1], 5555u16))))
                    .header(PROXY_SECRET_HEADER, "test-secret")
                    .header("Remote-User", "down")
                    .header("Remote-Groups", "naslos_users")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::SERVICE_UNAVAILABLE);
        let body = body_json(resp).await;
        assert!(body["error"].as_str().unwrap().contains("LDAP unavailable"));
    }

    #[tokio::test]
    async fn mcp_tokens_are_refused_on_file_routes() {
        let state = Arc::new(AppState::for_test("test-secret"));
        let app = internal_router(state);
        let request = Request::builder()
            .uri("/api/files/roots")
            .extension(Arc::new(crate::auth::UserInfo {
                username: "mcp:probe".into(),
                groups: vec!["naslos_admins".into()],
                email: String::new(),
                display_name: String::new(),
            }))
            .body(Body::empty())
            .unwrap();
        let resp = app.oneshot(request).await.unwrap();
        assert_eq!(resp.status(), StatusCode::FORBIDDEN);
        let body = body_json(resp).await;
        assert!(body["error"].as_str().unwrap().contains("MCP"));
    }

    #[tokio::test]
    async fn broker_outage_is_a_clear_503_for_files_only() {
        let mut state = AppState::for_test("test-secret");
        state.files = Some(Arc::new(
            crate::files::Client::new("http://127.0.0.1:1", "token", "").unwrap(),
        ));
        let app = build_router(Arc::new(state));
        let resp = app
            .oneshot(signed("GET", "/api/files/jobs", None, ""))
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::SERVICE_UNAVAILABLE);
        let body = body_json(resp).await;
        assert!(body["error"]
            .as_str()
            .unwrap()
            .contains("files service is unavailable"));

        // Non-file baseline routes still work while files are down.
        let state = Arc::new(AppState::for_test("test-secret"));
        let app = build_router(state);
        let resp = app
            .oneshot(signed("GET", "/api/dashboard", None, ""))
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
    }

    #[tokio::test]
    async fn degraded_audit_refuses_file_mutations_fail_closed() {
        let state = Arc::new(AppState::for_test("test-secret"));
        state.audit.fail_next_append();
        let app = build_router(state);
        let resp = app
            .oneshot(signed(
                "POST",
                "/api/files/mkdir",
                Some("application/json"),
                r#"{"dataset":"g-1","path":"","name":"x"}"#,
            ))
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::SERVICE_UNAVAILABLE);
        let body = body_json(resp).await;
        assert!(body["error"]
            .as_str()
            .unwrap()
            .contains("audit unavailable"));
    }

    #[tokio::test]
    async fn roots_scope_and_answer_consent_follow_the_configured_ai_net_policy() {
        let log = BrokerLog::default();
        let agent = mock_agent().await;
        let broker = mock_broker(log).await;
        let mut state = AppState::for_test("test-secret");
        state.agent = Some(Arc::new(
            crate::agent::Client::new(&agent, "token", "").unwrap(),
        ));
        state.files = Some(Arc::new(
            crate::files::Client::new(&broker, "token", "").unwrap(),
        ));
        state.ai_net = crate::ai::AiNetConfig {
            app_namespaces: vec!["custom-apps".into()],
            cluster_domain: "custom.local".into(),
            ..crate::ai::AiNetConfig::default()
        };
        let connection = crate::node_settings::AiConnection {
            id: "aic-custom".into(),
            name: "custom".into(),
            provider: crate::node_settings::AiProvider::Custom,
            base_url: "http://ollama.custom-apps:11434/v1".into(),
            embedding_model: "embed".into(),
            embedding_dimension: Some(3),
            answer_model: "answer".into(),
            private_network: true,
            enabled: true,
            has_api_key: false,
        };
        state
            .node_settings
            .update_ai(crate::node_settings::AiSettings {
                connections: vec![connection],
                datasets: Vec::new(),
            })
            .unwrap();
        state
            .node_settings
            .update_ai_dataset(crate::node_settings::DatasetIndexSettings {
                dataset: "g-1".into(),
                enabled: true,
                embedding_connection_id: "aic-custom".into(),
                answer_connection_id: "aic-custom".into(),
                answer_model: "answer".into(),
                ..Default::default()
            })
            .unwrap();
        let state = Arc::new(state);
        let app = build_router(state.clone());

        // The two-label Service is local only under the configured namespace.
        let resp = app
            .clone()
            .oneshot(signed("GET", "/api/files/roots", None, ""))
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let roots = body_json(resp).await;
        assert_eq!(roots[0]["scope"], "local");
        assert_eq!(roots[0]["askAvailable"], true);
        assert_eq!(roots[0]["askConsentRequired"], false);

        // A public hostname is cloud and gates Ask behind consent.
        let mut ai = state.node_settings.ai();
        ai.connections[0].base_url = "https://svc.example.com/v1".into();
        state.node_settings.update_ai(ai).unwrap();
        let resp = app
            .oneshot(signed("GET", "/api/files/roots", None, ""))
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let roots = body_json(resp).await;
        assert_eq!(roots[0]["scope"], "cloud");
        assert_eq!(roots[0]["askAvailable"], false);
        assert_eq!(roots[0]["askConsentRequired"], true);
    }

    #[tokio::test]
    async fn unsupported_methods_and_unknown_file_paths_do_not_escape_auth() {
        let state = Arc::new(AppState::for_test("test-secret"));
        let app = build_router(state);
        let resp = app
            .oneshot(
                Request::builder()
                    .method("GET")
                    .uri("/api/files/nope")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);
    }
}
