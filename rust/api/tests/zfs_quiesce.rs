//! Regression tests for paired files::quiesce / files::resume hooks and the
//! dataset rollback lock/GUID safety checks.

use axum::body::Body;
use axum::extract::{Path, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::routing::{delete, get, post};
use axum::{Json, Router};
use naslos_api::agent::Client as AgentClient;
use naslos_api::files::Client as FilesClient;
use naslos_api::state::{AppState, Cidr};
use serde_json::{json, Value};
use std::collections::VecDeque;
use std::sync::{Arc, Mutex};

const SECRET: &str = "test-proxy-secret";

struct AgentState {
    datasets: Mutex<VecDeque<Value>>,
    calls: Arc<Mutex<Vec<String>>>,
    rollback_status: u16,
    promote_status: u16,
    delete_status: u16,
    lock_status: u16,
    delay_rollback: Mutex<Option<tokio::sync::oneshot::Receiver<()>>>,
}

impl AgentState {
    fn next_datasets(&self) -> Value {
        let mut guard = self.datasets.lock().unwrap();
        if guard.len() > 1 {
            guard.pop_front().unwrap()
        } else {
            guard.front().cloned().unwrap_or_else(|| json!([]))
        }
    }
}

async fn spawn_agent(
    datasets: Vec<Value>,
    rollback_status: u16,
    promote_status: u16,
    delete_status: u16,
    lock_status: u16,
    delay_rollback: Option<tokio::sync::oneshot::Receiver<()>>,
) -> (String, Arc<Mutex<Vec<String>>>) {
    let calls = Arc::new(Mutex::new(Vec::new()));
    let state = Arc::new(AgentState {
        datasets: Mutex::new(datasets.into()),
        calls: calls.clone(),
        rollback_status,
        promote_status,
        delete_status,
        lock_status,
        delay_rollback: Mutex::new(delay_rollback),
    });
    let app = Router::new()
        .route(
            "/api/v1/pools",
            get(|| async {
                Json(json!([{
                    "name": "tank", "size": "10T", "alloc": "1T", "free": "9T", "health": "ONLINE"
                }]))
            }),
        )
        .route(
            "/api/v1/datasets",
            get({
                let state = state.clone();
                move || {
                    let state = state.clone();
                    async move { Json(state.next_datasets()) }
                }
            }),
        )
        .route("/api/v1/zvols", get(|| async { Json(json!([])) }))
        .route(
            "/api/v1/encryption/status/{*rest}",
            get(|Path(name): Path<String>| async move {
                let available = name.contains("still-available") || name.contains("child");
                let root = if name.contains("child") {
                    "tank/root".to_string()
                } else {
                    name.clone()
                };
                Json(json!({
                    "name": name,
                    "keystatus": if available { "available" } else { "unavailable" },
                    "encryption": "aes-256-gcm",
                    "encryptionRoot": root,
                    "keyFormat": "raw"
                }))
            }),
        )
        .route(
            "/api/v1/encryption/lock",
            post({
                let state = state.clone();
                move || {
                    let state = state.clone();
                    async move {
                        state.calls.lock().unwrap().push("lock".into());
                        let status = StatusCode::from_u16(state.lock_status).unwrap();
                        (status, Json(json!({ "error": "simulated lock failure" }))).into_response()
                    }
                }
            }),
        )
        .route(
            "/api/v1/rollback/{*rest}",
            post({
                let state = state.clone();
                move |Path(rest): Path<String>| {
                    let state = state.clone();
                    async move {
                        state.calls.lock().unwrap().push(format!("rollback:{rest}"));
                        let release = state.delay_rollback.lock().unwrap().take();
                        if let Some(release) = release {
                            let _ = release.await;
                        }
                        let status = StatusCode::from_u16(state.rollback_status).unwrap();
                        if status.is_success() {
                            Json(json!({ "status": "rolled back" })).into_response()
                        } else {
                            (
                                status,
                                Json(json!({ "error": "simulated rollback failure" })),
                            )
                                .into_response()
                        }
                    }
                }
            }),
        )
        .route(
            "/api/v1/dataset-promote",
            post({
                let state = state.clone();
                move || {
                    let state = state.clone();
                    async move {
                        state.calls.lock().unwrap().push("promote".into());
                        let status = StatusCode::from_u16(state.promote_status).unwrap();
                        if status.is_success() {
                            Json(json!({ "status": "promoted" })).into_response()
                        } else {
                            (
                                status,
                                Json(json!({ "error": "simulated promote failure" })),
                            )
                                .into_response()
                        }
                    }
                }
            }),
        )
        .route(
            "/api/v1/datasets/{*rest}",
            delete({
                let state = state.clone();
                move |Path(rest): Path<String>| {
                    let state = state.clone();
                    async move {
                        state.calls.lock().unwrap().push(format!("destroy:{rest}"));
                        let status = StatusCode::from_u16(state.delete_status).unwrap();
                        if status.is_success() {
                            Json(json!({ "status": "destroyed" })).into_response()
                        } else {
                            (
                                status,
                                Json(json!({ "error": "simulated destroy failure" })),
                            )
                                .into_response()
                        }
                    }
                }
            }),
        );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });
    (format!("http://{addr}"), calls)
}

async fn spawn_files() -> (String, Arc<Mutex<Vec<String>>>) {
    let calls = Arc::new(Mutex::new(Vec::new()));
    async fn handle(
        label: &'static str,
        calls: Arc<Mutex<Vec<String>>>,
        body: Body,
    ) -> Json<Value> {
        let bytes = axum::body::to_bytes(body, 4096).await.unwrap();
        let value: Value = serde_json::from_slice(&bytes).unwrap_or_default();
        calls.lock().unwrap().push(format!(
            "{label}:{}:{}",
            value["dataset"].as_str().unwrap_or_default(),
            value["operation"].as_str().unwrap_or_default()
        ));
        Json(json!({ "status": "ok" }))
    }
    let app = Router::new()
        .route(
            "/api/v1/quiesce",
            post({
                let calls = calls.clone();
                move |body: Body| {
                    let calls = calls.clone();
                    async move { handle("quiesce", calls, body).await }
                }
            }),
        )
        .route(
            "/api/v1/resume",
            post({
                let calls = calls.clone();
                move |body: Body| {
                    let calls = calls.clone();
                    async move { handle("resume", calls, body).await }
                }
            }),
        );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });
    (format!("http://{addr}"), calls)
}

fn state(agent_base: &str, files_base: &str) -> Arc<AppState> {
    let mut state = AppState::for_test(SECRET);
    state.trusted_cidrs = vec![Cidr::parse("0.0.0.0/0").unwrap()];
    state.agent = Some(Arc::new(AgentClient::new(agent_base, "token", "").unwrap()));
    state.files = Some(Arc::new(FilesClient::new(files_base, "token", "").unwrap()));
    Arc::new(state)
}

async fn body_json(response: Response) -> (StatusCode, Value) {
    let status = response.status();
    let bytes = axum::body::to_bytes(response.into_body(), 65536)
        .await
        .unwrap();
    (
        status,
        serde_json::from_slice(&bytes).unwrap_or(Value::Null),
    )
}

fn plain(name: &str, guid: &str) -> Value {
    json!({
        "name": name,
        "guid": guid,
        "mountpoint": format!("/var/mnt/{name}"),
        "encryption": "off",
        "keystatus": "none",
        "origin": "-"
    })
}

#[tokio::test]
async fn rollback_resumes_file_workers_after_success_and_failure() {
    for status in [200u16, 500u16] {
        let (agent_base, calls) = spawn_agent(
            vec![json!([plain("tank/data", "42")])],
            status,
            200,
            200,
            200,
            None,
        )
        .await;
        let (files_base, files_calls) = spawn_files().await;
        let state = state(&agent_base, &files_base);
        let response = naslos_api::server::zfs::datasets_rollback_post(
            State(state),
            Path("tank/data".to_string()),
            Body::from(json!({ "snapshot": "s1", "confirm": "s1" }).to_string()),
        )
        .await;
        let (code, body) = body_json(response).await;
        let recorded = files_calls.lock().unwrap().clone();
        assert_eq!(
            recorded,
            vec![
                "quiesce:tank/data:rollback".to_string(),
                "resume:tank/data:rollback".to_string()
            ],
            "files calls: {recorded:?}"
        );
        if status == 200 {
            assert_eq!(code, StatusCode::OK, "{body}");
            assert_eq!(calls.lock().unwrap().as_slice(), ["rollback:tank/data"]);
        } else {
            assert_eq!(code, StatusCode::from_u16(status).unwrap(), "{body}");
            assert_eq!(calls.lock().unwrap().as_slice(), ["rollback:tank/data"]);
        }
    }
}

#[tokio::test]
async fn rollback_guid_change_is_refused_and_resumes_file_workers() {
    let (agent_base, calls) = spawn_agent(
        vec![
            json!([plain("tank/data", "42")]),
            json!([plain("tank/data", "42")]),
            json!([plain("tank/data", "42")]),
            json!([plain("tank/data", "43")]),
        ],
        200,
        200,
        200,
        200,
        None,
    )
    .await;
    let (files_base, files_calls) = spawn_files().await;
    let state = state(&agent_base, &files_base);
    let response = naslos_api::server::zfs::datasets_rollback_post(
        State(state),
        Path("tank/data".to_string()),
        Body::from(json!({ "snapshot": "s1", "confirm": "s1" }).to_string()),
    )
    .await;
    let (code, body) = body_json(response).await;
    assert_eq!(code, StatusCode::CONFLICT, "{body}");
    assert!(
        body["error"].as_str().unwrap().contains("changed"),
        "{body}"
    );
    assert!(
        calls.lock().unwrap().is_empty(),
        "the rollback must not reach the agent after the GUID changed"
    );
    assert_eq!(
        files_calls.lock().unwrap().clone(),
        vec![
            "quiesce:tank/data:rollback".to_string(),
            "resume:tank/data:rollback".to_string()
        ]
    );
}

#[tokio::test]
async fn promote_resumes_file_workers_on_success_and_failure() {
    for (status, expected_status) in [
        (200u16, StatusCode::OK),
        (500u16, StatusCode::INTERNAL_SERVER_ERROR),
    ] {
        let (agent_base, calls) = spawn_agent(
            vec![json!([{
                "name": "tank/clone",
                "guid": "7",
                "mountpoint": "/var/mnt/tank/clone",
                "encryption": "off",
                "keystatus": "none",
                "origin": "tank/base@s1"
            }])],
            status,
            status,
            200,
            200,
            None,
        )
        .await;
        let (files_base, files_calls) = spawn_files().await;
        let state = state(&agent_base, &files_base);
        let response = naslos_api::server::zfs::datasets_promote_post(
            State(state),
            Path("tank/clone".to_string()),
        )
        .await;
        let (code, body) = body_json(response).await;
        assert_eq!(code, expected_status, "{body}");
        assert_eq!(
            files_calls.lock().unwrap().clone(),
            vec![
                "quiesce:tank/clone:promote".to_string(),
                "resume:tank/clone:promote".to_string()
            ]
        );
        assert_eq!(calls.lock().unwrap().as_slice(), ["promote"]);
    }
}

#[tokio::test]
async fn failed_lock_resumes_file_workers() {
    let (agent_base, calls) = spawn_agent(
        vec![json!([{
            "name": "tank/enc",
            "guid": "9",
            "mountpoint": "/var/mnt/tank/enc",
            "encryption": "aes-256-gcm",
            "keystatus": "available",
            "encryptionRoot": "tank/enc"
        }])],
        200,
        200,
        200,
        500,
        None,
    )
    .await;
    let (files_base, files_calls) = spawn_files().await;
    let state = state(&agent_base, &files_base);
    let response = naslos_api::server::zfs::datasets_lock_post(
        State(state),
        Body::from(json!({ "name": "tank/enc" }).to_string()),
    )
    .await;
    let (code, body) = body_json(response).await;
    assert_eq!(code, StatusCode::INTERNAL_SERVER_ERROR, "{body}");
    assert_eq!(calls.lock().unwrap().as_slice(), ["lock"]);
    assert_eq!(
        files_calls.lock().unwrap().clone(),
        vec!["quiesce:tank/enc:lock".to_string()],
        "a failed lock whose re-check still reports unavailable leaves the lock quiesced"
    );
}

#[tokio::test]
async fn failed_lock_resumes_when_the_dataset_is_still_available() {
    let (agent_base, calls) = spawn_agent(
        vec![json!([{
            "name": "tank/still-available",
            "guid": "9",
            "mountpoint": "/var/mnt/tank/still-available",
            "encryption": "aes-256-gcm",
            "keystatus": "available",
            "encryptionRoot": "tank/still-available"
        }])],
        200,
        200,
        200,
        500,
        None,
    )
    .await;
    let (files_base, files_calls) = spawn_files().await;
    let state = state(&agent_base, &files_base);
    let response = naslos_api::server::zfs::datasets_lock_post(
        State(state),
        Body::from(json!({ "name": "tank/still-available" }).to_string()),
    )
    .await;
    let (code, body) = body_json(response).await;
    assert_eq!(code, StatusCode::INTERNAL_SERVER_ERROR, "{body}");
    assert_eq!(calls.lock().unwrap().as_slice(), ["lock"]);
    assert_eq!(
        files_calls.lock().unwrap().clone(),
        vec![
            "quiesce:tank/still-available:lock".to_string(),
            "resume:tank/still-available:lock".to_string()
        ],
        "a failed lock that left the dataset available must resume it"
    );
}

#[tokio::test]
async fn already_unlocked_child_resumes_the_encryption_root() {
    let (agent_base, _calls) = spawn_agent(vec![json!([])], 200, 200, 200, 200, None).await;
    let (files_base, files_calls) = spawn_files().await;
    let state = state(&agent_base, &files_base);
    let response = naslos_api::server::zfs::datasets_unlock_post(
        State(state),
        Body::from(json!({ "name": "tank/child" }).to_string()),
    )
    .await;
    let (code, body) = body_json(response).await;
    assert_eq!(code, StatusCode::OK, "{body}");
    assert_eq!(body["alreadyUnlocked"], true, "{body}");
    assert_eq!(
        files_calls.lock().unwrap().clone(),
        vec!["resume:tank/root:unlock".to_string()],
        "the already-unlocked path must clear the encryption root, not the child name"
    );
}

#[tokio::test]
async fn destroy_resumes_file_workers_on_success_and_failure() {
    for (status, expected_status) in [
        (200u16, StatusCode::OK),
        (500u16, StatusCode::INTERNAL_SERVER_ERROR),
    ] {
        let (agent_base, calls) = spawn_agent(
            vec![json!([plain("tank/data", "42")])],
            200,
            200,
            status,
            200,
            None,
        )
        .await;
        let (files_base, files_calls) = spawn_files().await;
        let state = state(&agent_base, &files_base);
        let response = naslos_api::server::zfs::datasets_delete(
            State(state),
            axum::extract::Query(std::collections::HashMap::from([
                ("name".to_string(), "tank/data".to_string()),
                ("confirm".to_string(), "tank/data".to_string()),
            ])),
        )
        .await;
        let (code, body) = body_json(response).await;
        assert_eq!(code, expected_status, "{body}");
        assert_eq!(
            files_calls.lock().unwrap().clone(),
            vec![
                "quiesce:tank/data:destroy".to_string(),
                "resume:tank/data:destroy".to_string()
            ],
            "destroy must resume even after success so a reused name starts clean"
        );
        assert_eq!(calls.lock().unwrap().as_slice(), ["destroy:tank/data"]);
    }
}
