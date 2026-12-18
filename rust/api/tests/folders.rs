//! Package E4: Easy-mode Folders — transactional composition, classification,
//! typed-confirmation delete guards and RBAC/audit (FR-EASY-05…07).

use axum::body::Body;
use axum::extract::{ConnectInfo, Path, Query};
use axum::http::{Request, StatusCode};
use axum::response::IntoResponse;
use axum::routing::{get, post, put};
use axum::{Json, Router};
use http_body_util::BodyExt;
use naslos_api::agent::Client as AgentClient;
use naslos_api::audit::AuditQuery;
use naslos_api::datasets::ManagedDataset;
use naslos_api::schedule::Cadence;
use naslos_api::server::build_router;
use naslos_api::server::storage_schedules::{ScheduleKind, StorageSchedule, StorageScheduleStore};
use naslos_api::shares::{CreateShareRequest, Manager as SharesManager, Protocol};
use naslos_api::state::AppState;
use serde_json::{json, Value};
use std::collections::HashMap;
use std::net::SocketAddr;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use tower::ServiceExt;

const SECRET: &str = "test-proxy-secret";

#[derive(Clone)]
struct FakeAgent {
    base: String,
    datasets: Arc<Mutex<Vec<Value>>>,
    calls: Arc<Mutex<Vec<String>>>,
    acl_writes: Arc<Mutex<Vec<Value>>>,
    fail_share_apply: Arc<AtomicBool>,
    fail_acl_put: Arc<AtomicBool>,
    fail_dataset_destroy: Arc<AtomicBool>,
}

fn dataset_json(name: &str, mountpoint: &str) -> Value {
    json!({
        "name": name,
        "used": "0",
        "avail": "1T",
        "refer": "0",
        "mountpoint": mountpoint,
        "mounted": true,
        "encryption": "off",
        "keystatus": "none",
        "acltype": "posix",
        "guid": format!("guid-{name}"),
    })
}

async fn spawn_fake(initial_datasets: Vec<Value>) -> FakeAgent {
    let datasets = Arc::new(Mutex::new(initial_datasets));
    let calls = Arc::new(Mutex::new(Vec::new()));
    let acl_writes = Arc::new(Mutex::new(Vec::new()));
    let fail_share_apply = Arc::new(AtomicBool::new(false));
    let fail_acl_put = Arc::new(AtomicBool::new(false));
    let fail_dataset_destroy = Arc::new(AtomicBool::new(false));

    let datasets_clone = datasets.clone();
    let app = Router::new()
        .route(
            "/api/v1/pools",
            get(|| async {
                Json(json!([{
                    "name": "tank",
                    "size": "1T",
                    "alloc": "0",
                    "free": "1T",
                    "health": "ONLINE"
                }]))
            }),
        )
        .route("/api/v1/zvols", get(|| async { Json(json!([])) }))
        .route(
            "/api/v1/datasets",
            get({
                let datasets = datasets.clone();
                move || {
                    let datasets = datasets.clone();
                    async move { Json(Value::Array(datasets.lock().unwrap().clone())) }
                }
            }),
        )
        .route(
            "/api/v1/datasets/{*rest}",
            post({
                let datasets = datasets.clone();
                let calls = calls.clone();
                move |Path(pool): Path<String>, Json(body): Json<Value>| {
                    let datasets = datasets.clone();
                    let calls = calls.clone();
                    async move {
                        let name = body
                            .get("name")
                            .and_then(Value::as_str)
                            .unwrap_or_default()
                            .to_string();
                        calls
                            .lock()
                            .unwrap()
                            .push(format!("POST /api/v1/datasets/{pool}"));
                        let full = format!("{pool}/{name}");
                        let mut list = datasets.lock().unwrap();
                        if list
                            .iter()
                            .any(|d| d["name"].as_str() == Some(full.as_str()))
                        {
                            return (
                                StatusCode::CONFLICT,
                                Json(json!({ "error": format!("dataset {full} already exists") })),
                            )
                                .into_response();
                        }
                        list.push(dataset_json(&full, &format!("/var/mnt/{full}")));
                        (
                            StatusCode::CREATED,
                            Json(json!({ "status": "dataset created", "name": full })),
                        )
                            .into_response()
                    }
                }
            })
            .delete({
                let datasets = datasets_clone;
                let calls = calls.clone();
                let fail = fail_dataset_destroy.clone();
                move |Path(rest): Path<String>, req: Request<Body>| {
                    let datasets = datasets.clone();
                    let calls = calls.clone();
                    let fail = fail.clone();
                    async move {
                        let query = req.uri().query().unwrap_or_default().to_string();
                        calls
                            .lock()
                            .unwrap()
                            .push(format!("DELETE /api/v1/datasets/{rest}?{query}"));
                        if fail.load(Ordering::SeqCst) {
                            return (
                                StatusCode::INTERNAL_SERVER_ERROR,
                                Json(json!({ "error": "destroy refused" })),
                            )
                                .into_response();
                        }
                        let mut list = datasets.lock().unwrap();
                        let before = list.len();
                        list.retain(|d| d["name"].as_str() != Some(rest.as_str()));
                        if list.len() == before {
                            return (
                                StatusCode::NOT_FOUND,
                                Json(json!({ "error": format!("dataset {rest} does not exist") })),
                            )
                                .into_response();
                        }
                        Json(json!({ "status": "destroyed" })).into_response()
                    }
                }
            }),
        )
        .route(
            "/api/v1/shares/config",
            put({
                let calls = calls.clone();
                let fail = fail_share_apply.clone();
                move |Json(_body): Json<Value>| {
                    let calls = calls.clone();
                    let fail = fail.clone();
                    async move {
                        calls
                            .lock()
                            .unwrap()
                            .push("PUT /api/v1/shares/config".to_string());
                        if fail.load(Ordering::SeqCst) {
                            return (
                                StatusCode::INTERNAL_SERVER_ERROR,
                                Json(json!({ "error": "shares apply failed" })),
                            )
                                .into_response();
                        }
                        Json(json!({
                            "applied": true,
                            "revision": "r1",
                            "sambaConfPath": "/var/lib/naslos/smb.conf",
                            "ganeshaConfPath": "/var/lib/naslos/ganesha.conf",
                            "smbShareCount": 1,
                            "nfsExportCount": 0
                        }))
                        .into_response()
                    }
                }
            }),
        )
        .route(
            "/api/v1/shares/acl",
            get({
                let calls = calls.clone();
                move |Query(query): Query<HashMap<String, String>>| {
                    let calls = calls.clone();
                    async move {
                        calls
                            .lock()
                            .unwrap()
                            .push("GET /api/v1/shares/acl".to_string());
                        let path = query.get("path").cloned().unwrap_or_default();
                        Json(json!({
                            "path": path,
                            "owner": "10001",
                            "group": "10000",
                            "mode": "0770",
                            "isDirectory": true,
                            "access": [
                                {"tag": "user", "read": true, "write": true, "execute": true},
                                {"tag": "group", "read": true, "write": true, "execute": true},
                                {"tag": "mask", "read": true, "write": true, "execute": true},
                                {"tag": "other", "read": false, "write": false, "execute": false}
                            ],
                            "acltype": "posix",
                            "xattr": "sa",
                            "aclSupported": true,
                            "aclSupportError": ""
                        }))
                    }
                }
            })
            .put({
                let calls = calls.clone();
                let writes = acl_writes.clone();
                let fail = fail_acl_put.clone();
                move |Json(body): Json<Value>| {
                    let calls = calls.clone();
                    let writes = writes.clone();
                    let fail = fail.clone();
                    async move {
                        calls
                            .lock()
                            .unwrap()
                            .push("PUT /api/v1/shares/acl".to_string());
                        if fail.load(Ordering::SeqCst) {
                            return (
                                StatusCode::INTERNAL_SERVER_ERROR,
                                Json(json!({ "error": "acl write failed" })),
                            )
                                .into_response();
                        }
                        writes.lock().unwrap().push(body.clone());
                        let path = body
                            .get("path")
                            .and_then(Value::as_str)
                            .unwrap_or_default()
                            .to_string();
                        let mut view = json!({
                            "path": path,
                            "owner": "10001",
                            "group": "10000",
                            "mode": "0770",
                            "isDirectory": true,
                            "access": body.get("entries").cloned().unwrap_or_else(|| json!([])),
                            "acltype": "posix",
                            "xattr": "sa",
                            "aclSupported": true,
                            "aclSupportError": ""
                        });
                        if let Some(default) = body.get("default").filter(|d| !d.is_null()) {
                            view["default"] = default.clone();
                        }
                        Json(view).into_response()
                    }
                }
            }),
        );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });
    FakeAgent {
        base: format!("http://{addr}"),
        datasets,
        calls,
        acl_writes,
        fail_share_apply,
        fail_acl_put,
        fail_dataset_destroy,
    }
}

fn state_with(fake: &FakeAgent) -> Arc<AppState> {
    let mut state = AppState::for_test(SECRET);
    state.agent = Some(Arc::new(AgentClient::new(&fake.base, "token", "").unwrap()));
    state.shares = Mutex::new(SharesManager::new("", "/var/mnt"));
    state.storage_schedules = Arc::new(StorageScheduleStore::new(""));
    Arc::new(state)
}

fn seed_share(state: &Arc<AppState>, name: &str, path: &str) {
    seed_share_with(state, name, path, false);
}

fn seed_share_with(state: &Arc<AppState>, name: &str, path: &str, time_machine: bool) {
    state
        .shares
        .lock()
        .unwrap()
        .create(&CreateShareRequest {
            name: name.into(),
            path: path.into(),
            protocol: Protocol::Smb,
            browseable: Some(true),
            enabled: Some(true),
            time_machine,
            ..Default::default()
        })
        .expect("seed share");
}

fn seed_schedule(state: &Arc<AppState>, id: &str, target: &str, keep: usize) {
    state
        .storage_schedules
        .put(StorageSchedule {
            id: id.into(),
            kind: ScheduleKind::Snapshot,
            target: target.into(),
            cadence: Cadence::Daily,
            run_at: "03:00".into(),
            keep,
            recursive: false,
            enabled: true,
            ..Default::default()
        })
        .expect("seed schedule");
}

async fn setup_existing() -> (FakeAgent, Arc<AppState>) {
    let fake = spawn_fake(vec![
        dataset_json("tank", "/var/mnt/tank"),
        dataset_json("tank/Existing", "/var/mnt/tank/Existing"),
    ])
    .await;
    let state = state_with(&fake);
    seed_share(&state, "Existing", "/var/mnt/tank/Existing");
    seed_schedule(&state, "sched-existing", "tank/Existing", 5);
    (fake, state)
}

async fn call_as(
    state: Arc<AppState>,
    groups: &str,
    method: &str,
    uri: &str,
    body: Option<Value>,
) -> (StatusCode, Value) {
    let mut b = Request::builder()
        .method(method)
        .uri(uri)
        .header("X-Naslos-Proxy-Secret", SECRET)
        .header("Remote-User", "admin")
        .header("Remote-Groups", groups);
    let mut req = match body {
        Some(v) => {
            b = b.header("content-type", "application/json");
            b.body(Body::from(v.to_string())).unwrap()
        }
        None => b.body(Body::empty()).unwrap(),
    };
    req.extensions_mut()
        .insert(ConnectInfo(SocketAddr::from(([127, 0, 0, 1], 40000))));
    let resp = build_router(state).oneshot(req).await.unwrap();
    let status = resp.status();
    let bytes = resp.into_body().collect().await.unwrap().to_bytes();
    let value = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
    (status, value)
}

async fn call(
    state: Arc<AppState>,
    method: &str,
    uri: &str,
    body: Option<Value>,
) -> (StatusCode, Value) {
    call_as(state, "naslos_admins", method, uri, body).await
}

fn create_documents_body() -> Value {
    json!({
        "name": "Documents",
        "pool": "tank",
        "preset": "group-read",
        "timeMachine": false,
        "keepVersions": true
    })
}

fn has_dataset(fake: &FakeAgent, name: &str) -> bool {
    fake.datasets
        .lock()
        .unwrap()
        .iter()
        .any(|d| d["name"].as_str() == Some(name))
}

fn audit_records(state: &AppState) -> Vec<Value> {
    state
        .audit
        .query(&AuditQuery::default())
        .expect("audit query")
        .records
}

fn assert_preexisting_intact(fake: &FakeAgent, state: &AppState) {
    assert!(
        has_dataset(fake, "tank/Existing"),
        "pre-existing dataset must survive"
    );
    assert!(
        state.shares.lock().unwrap().get("Existing").is_ok(),
        "pre-existing share must survive"
    );
    let existing = state
        .storage_schedules
        .get("sched-existing")
        .expect("pre-existing schedule must survive");
    assert_eq!(existing.target, "tank/Existing");
    assert_eq!(existing.keep, 5);
}

async fn create_documents(state: Arc<AppState>) -> (StatusCode, Value) {
    call(state, "POST", "/api/folders", Some(create_documents_body())).await
}

#[tokio::test]
async fn create_folder_composes_resources_audits_and_deletes() {
    let (fake, state) = setup_existing().await;
    let (status, body) = create_documents(state.clone()).await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    assert_eq!(body["name"], "Documents");
    assert_eq!(body["dataset"], "tank/Documents");
    assert_eq!(body["path"], "/var/mnt/tank/Documents");
    assert_eq!(body["preset"], "group-read");
    assert_eq!(body["keepVersions"], true);
    assert_eq!(body["schedule"]["target"], "tank/Documents");
    assert_eq!(body["schedule"]["keep"], 7);
    assert_eq!(body["schedule"]["cadence"], "daily");
    assert_eq!(body["schedule"]["runAt"], "02:00");
    assert_eq!(body["folder"]["name"], "Documents");
    assert_eq!(body["folder"]["keepVersions"], true);

    assert!(has_dataset(&fake, "tank/Documents"));
    let share = state
        .shares
        .lock()
        .unwrap()
        .get("Documents")
        .expect("share created");
    assert_eq!(share.path, "/var/mnt/tank/Documents");
    assert_eq!(share.protocol, Protocol::Smb);
    assert!(share.browseable);
    assert!(share.enabled);
    assert!(!share.time_machine);

    let acl_writes = fake.acl_writes.lock().unwrap().clone();
    assert_eq!(acl_writes.len(), 1, "{acl_writes:?}");
    assert_eq!(acl_writes[0]["path"], "/var/mnt/tank/Documents");
    let entries = acl_writes[0]["entries"].as_array().unwrap();
    let group_entry = entries
        .iter()
        .find(|entry| entry["tag"] == "group" && entry.get("id").is_none())
        .expect("group entry");
    assert_eq!(group_entry["read"], true);
    assert_eq!(group_entry["write"], false);
    assert_eq!(group_entry["execute"], true);

    let schedules = state.storage_schedules.list();
    assert_eq!(schedules.len(), 2, "{schedules:?}");
    let docs = schedules
        .iter()
        .find(|s| s.target == "tank/Documents")
        .expect("schedule");
    assert_eq!(docs.keep, 7);
    assert_eq!(docs.run_at, "02:00");
    assert!(matches!(docs.kind, ScheduleKind::Snapshot));
    assert!(docs.enabled);

    let records = audit_records(&state);
    assert!(
        records
            .iter()
            .any(|r| { r["action"]["name"] == "folders.create" && r["actor"]["name"] == "admin" }),
        "folder create must be audited: {records:?}"
    );
    assert!(
        records
            .iter()
            .any(|r| r["action"]["name"] == "shares.acl.set"),
        "the ACL preset must reuse the existing audited ACL path: {records:?}"
    );

    // The list classifies the new dataset as a folder, not an advanced item.
    let (status, list) = call(state.clone(), "GET", "/api/folders", None).await;
    assert_eq!(status, StatusCode::OK, "{list}");
    let folders = list["folders"].as_array().unwrap();
    assert_eq!(folders.len(), 2, "{list}");
    assert!(folders
        .iter()
        .any(|f| f["name"] == "Documents" && f["dataset"] == "tank/Documents"));
    let advanced: Vec<&str> = list["advanced"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|d| d["name"].as_str())
        .collect();
    assert!(advanced.contains(&"tank"));
    assert!(!advanced.contains(&"tank/Existing"));
    assert!(!advanced.contains(&"tank/Documents"));

    // Typed-confirmation delete removes all composed resources.
    let schedule_id = docs.id.clone();
    let (status, deleted) = call(
        state.clone(),
        "DELETE",
        "/api/folders/Documents?confirm=Documents",
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{deleted}");
    assert_eq!(deleted["deletedSchedules"], json!([schedule_id]));
    assert!(!has_dataset(&fake, "tank/Documents"));
    assert!(state.shares.lock().unwrap().get("Documents").is_err());
    assert!(state
        .storage_schedules
        .list()
        .iter()
        .all(|s| s.target != "tank/Documents"));
    assert_preexisting_intact(&fake, &state);

    let records = audit_records(&state);
    assert!(
        records.iter().any(|r| {
            r["action"]["name"] == "folders.delete"
                && r["action"]["target"] == "Documents"
                && r["actor"]["name"] == "admin"
        }),
        "folder delete must be audited with the folder target: {records:?}"
    );
}

#[tokio::test]
async fn create_folder_with_time_machine_and_no_versions() {
    let (fake, state) = setup_existing().await;
    let (status, body) = call(
        state.clone(),
        "POST",
        "/api/folders",
        Some(json!({
            "name": "TimeMachine",
            "pool": "tank",
            "preset": "private",
            "timeMachine": true,
            "keepVersions": false
        })),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    assert_eq!(body["timeMachine"], true);
    assert_eq!(body["keepVersions"], false);
    assert!(body["schedule"].is_null());
    assert_eq!(body["preset"], "private");
    assert!(has_dataset(&fake, "tank/TimeMachine"));

    let share = state
        .shares
        .lock()
        .unwrap()
        .get("TimeMachine")
        .expect("share");
    assert!(share.time_machine);
    assert!(state
        .storage_schedules
        .list()
        .iter()
        .all(|s| s.target != "tank/TimeMachine"));

    let writes = fake.acl_writes.lock().unwrap().clone();
    let entries = writes[0]["entries"].as_array().unwrap();
    let group_entry = entries
        .iter()
        .find(|entry| entry["tag"] == "group" && entry.get("id").is_none())
        .expect("group entry");
    assert_eq!(group_entry["read"], false);
    assert_eq!(group_entry["write"], false);
}

#[tokio::test]
async fn list_classifies_folders_and_advanced_items() {
    let fake = spawn_fake(vec![
        dataset_json("tank", "/var/mnt/tank"),
        dataset_json("tank/Documents", "/var/mnt/tank/Documents"),
        dataset_json("tank/Photos", "/var/mnt/tank/Photos"),
        dataset_json("tank/SubShare", "/var/mnt/tank/SubShare"),
        dataset_json("tank/Plain", "/var/mnt/tank/Plain"),
    ])
    .await;
    let state = state_with(&fake);
    seed_share(&state, "Documents", "/var/mnt/tank/Documents");
    seed_share_with(&state, "Photos", "/var/mnt/tank/Photos", true);
    seed_share(&state, "SubShare", "/var/mnt/tank/SubShare/child");
    seed_schedule(&state, "sched-docs", "tank/Documents", 5);

    let (status, body) = call(state, "GET", "/api/folders", None).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let folders = body["folders"].as_array().unwrap();
    let names: Vec<&str> = folders.iter().filter_map(|f| f["name"].as_str()).collect();
    // One folder per dataset (the lexicographically first share at the root).
    assert_eq!(names, vec!["Documents", "Photos"]);
    let docs = folders.iter().find(|f| f["name"] == "Documents").unwrap();
    assert_eq!(docs["dataset"], "tank/Documents");
    assert_eq!(docs["pool"], "tank");
    assert_eq!(docs["keepVersions"], true);
    assert_eq!(docs["schedule"]["id"], "sched-docs");
    assert_eq!(docs["timeMachine"], false);
    let photos = folders.iter().find(|f| f["name"] == "Photos").unwrap();
    assert_eq!(photos["timeMachine"], true);
    assert_eq!(photos["keepVersions"], false);
    assert!(photos["schedule"].is_null());

    let advanced: Vec<&str> = body["advanced"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|d| d["name"].as_str())
        .collect();
    assert!(advanced.contains(&"tank"));
    assert!(advanced.contains(&"tank/SubShare"));
    assert!(advanced.contains(&"tank/Plain"));
    assert!(!advanced.contains(&"tank/Documents"));
    assert!(!advanced.contains(&"tank/Photos"));
}

#[tokio::test]
async fn rollback_when_share_step_fails_leaves_nothing_behind() {
    let (fake, state) = setup_existing().await;
    fake.fail_share_apply.store(true, Ordering::SeqCst);
    let (status, body) = create_documents(state.clone()).await;
    assert_eq!(status, StatusCode::BAD_GATEWAY, "{body}");
    assert_eq!(body["failedStep"], "share");
    assert!(body["leftBehind"].as_array().unwrap().is_empty(), "{body}");
    assert!(
        body["rolledBack"]
            .as_array()
            .unwrap()
            .iter()
            .any(|r| r == "dataset tank/Documents"),
        "{body}"
    );
    assert!(!has_dataset(&fake, "tank/Documents"));
    assert!(state.shares.lock().unwrap().get("Documents").is_err());
    assert!(state
        .storage_schedules
        .list()
        .iter()
        .all(|s| s.target != "tank/Documents"));
    assert_preexisting_intact(&fake, &state);
}

#[tokio::test]
async fn rollback_when_acl_step_fails_removes_share_and_dataset() {
    let (fake, state) = setup_existing().await;
    fake.fail_acl_put.store(true, Ordering::SeqCst);
    let (status, body) = create_documents(state.clone()).await;
    assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR, "{body}");
    assert_eq!(body["failedStep"], "acl");
    assert!(body["leftBehind"].as_array().unwrap().is_empty(), "{body}");
    let rolled_back: Vec<&str> = body["rolledBack"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(Value::as_str)
        .collect();
    assert!(rolled_back.contains(&"share Documents"), "{body}");
    assert!(rolled_back.contains(&"dataset tank/Documents"), "{body}");
    assert!(!has_dataset(&fake, "tank/Documents"));
    assert!(state.shares.lock().unwrap().get("Documents").is_err());
    assert!(state
        .storage_schedules
        .list()
        .iter()
        .all(|s| s.target != "tank/Documents"));
    assert_preexisting_intact(&fake, &state);
}

#[tokio::test]
async fn rollback_when_schedule_step_fails_restores_share_and_dataset_only() {
    let (fake, state) = setup_existing().await;
    // A pre-existing overlapping schedule makes the schedule step fail; it must
    // survive untouched while the new folder's share and dataset are rolled back.
    seed_schedule(&state, "sched-overlap", "tank/Documents", 4);
    let (status, body) = create_documents(state.clone()).await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    assert_eq!(body["failedStep"], "schedule");
    assert!(body["leftBehind"].as_array().unwrap().is_empty(), "{body}");
    let rolled_back: Vec<&str> = body["rolledBack"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(Value::as_str)
        .collect();
    assert!(rolled_back.contains(&"share Documents"), "{body}");
    assert!(rolled_back.contains(&"dataset tank/Documents"), "{body}");
    assert!(!has_dataset(&fake, "tank/Documents"));
    assert!(state.shares.lock().unwrap().get("Documents").is_err());
    let overlap = state
        .storage_schedules
        .get("sched-overlap")
        .expect("pre-existing overlapping schedule must remain");
    assert_eq!(overlap.target, "tank/Documents");
    assert_eq!(overlap.keep, 4);
    assert_preexisting_intact(&fake, &state);
}

#[tokio::test]
async fn failed_rollback_reports_left_behind_and_audits() {
    let (fake, state) = setup_existing().await;
    fake.fail_acl_put.store(true, Ordering::SeqCst);
    fake.fail_dataset_destroy.store(true, Ordering::SeqCst);
    let (status, body) = create_documents(state.clone()).await;
    assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR, "{body}");
    assert_eq!(body["failedStep"], "acl");
    let left = body["leftBehind"].as_array().unwrap();
    assert_eq!(left.len(), 1, "{body}");
    assert_eq!(left[0]["kind"], "dataset");
    assert_eq!(left[0]["name"], "tank/Documents");
    assert!(
        body["error"].as_str().unwrap().contains("left behind"),
        "{body}"
    );
    assert!(has_dataset(&fake, "tank/Documents"));
    assert!(state.shares.lock().unwrap().get("Documents").is_err());
    assert_preexisting_intact(&fake, &state);

    let records = audit_records(&state);
    let rollback = records
        .iter()
        .find(|r| r["action"]["name"] == "folders.rollback.failed")
        .unwrap_or_else(|| panic!("failed rollback must be audited: {records:?}"));
    assert_eq!(rollback["action"]["target"], "Documents");
    assert_eq!(
        rollback["action"]["params"]["leftBehind"][0]["kind"],
        "dataset"
    );
    assert_eq!(
        rollback["action"]["params"]["leftBehind"][0]["name"],
        "tank/Documents"
    );
}

#[tokio::test]
async fn create_preflight_rejects_existing_dataset_share_and_bad_preset() {
    let (fake, state) = setup_existing().await;

    // Existing dataset name: refused before any mutation.
    let (status, body) = call(
        state.clone(),
        "POST",
        "/api/folders",
        Some(json!({
            "name": "Existing",
            "pool": "tank",
            "preset": "private"
        })),
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    assert!(body["error"].as_str().unwrap().contains("already exists"));
    assert_preexisting_intact(&fake, &state);

    // Existing share name at another path: refused before any dataset create.
    seed_share(&state, "Taken", "/var/mnt/tank/TakenPath");
    let (status, body) = call(
        state.clone(),
        "POST",
        "/api/folders",
        Some(json!({
            "name": "Taken",
            "pool": "tank",
            "preset": "private"
        })),
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    assert!(body["error"].as_str().unwrap().contains("already exists"));
    assert!(!has_dataset(&fake, "tank/Taken"));

    // Unknown preset is refused before touching the agent.
    let (status, body) = call(
        state.clone(),
        "POST",
        "/api/folders",
        Some(json!({
            "name": "BadPreset",
            "pool": "tank",
            "preset": "everyone-write"
        })),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    assert!(body["error"].as_str().unwrap().contains("unknown"));
    assert!(!has_dataset(&fake, "tank/BadPreset"));
}

#[tokio::test]
async fn delete_requires_typed_confirmation_and_preserves_resources() {
    let (fake, state) = setup_existing().await;
    let (status, body) = create_documents(state.clone()).await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    let schedule_id = body["schedule"]["id"].as_str().unwrap().to_string();

    for uri in [
        "/api/folders/Documents",
        "/api/folders/Documents?confirm=documents",
        "/api/folders/Documents?confirm=Other",
        "/api/folders/Documents?confirm=",
    ] {
        let (status, body) = call(state.clone(), "DELETE", uri, None).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{uri}: {body}");
        assert!(
            body["error"].as_str().unwrap().contains("confirm"),
            "{uri}: {body}"
        );
    }
    assert!(has_dataset(&fake, "tank/Documents"));
    assert!(state.shares.lock().unwrap().get("Documents").is_ok());
    assert!(state.storage_schedules.get(&schedule_id).is_some());
    assert!(
        fake.calls
            .lock()
            .unwrap()
            .iter()
            .all(|c| !c.starts_with("DELETE /api/v1/datasets/")),
        "a refused confirmation must not reach dataset destroy"
    );

    let (status, body) = call(
        state.clone(),
        "DELETE",
        "/api/folders/Documents?confirm=Documents",
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert!(!has_dataset(&fake, "tank/Documents"));
    assert!(state.shares.lock().unwrap().get("Documents").is_err());
    assert!(state.storage_schedules.get(&schedule_id).is_none());
    assert_preexisting_intact(&fake, &state);
}

#[tokio::test]
async fn delete_reuses_app_attached_dataset_guard() {
    let (fake, state) = setup_existing().await;
    let (status, body) = create_documents(state.clone()).await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    let schedule_id = body["schedule"]["id"].as_str().unwrap().to_string();

    state
        .datasets_registry
        .add(ManagedDataset {
            name: "documents".into(),
            host_path: "/var/mnt/tank/Documents".into(),
            shared: true,
            warning_acknowledged: true,
            created_at: None,
            attached_to: Vec::new(),
        })
        .expect("register dataset");
    state
        .datasets_registry
        .attach("documents", "demo")
        .expect("attach app");

    let (status, body) = call(
        state.clone(),
        "DELETE",
        "/api/folders/Documents?confirm=Documents",
        None,
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    assert!(
        body["error"]
            .as_str()
            .unwrap()
            .contains("attached to app(s) demo"),
        "{body}"
    );
    assert!(has_dataset(&fake, "tank/Documents"));
    assert!(state.shares.lock().unwrap().get("Documents").is_ok());
    assert!(state.storage_schedules.get(&schedule_id).is_some());
    assert!(
        fake.calls
            .lock()
            .unwrap()
            .iter()
            .all(|c| !c.starts_with("DELETE /api/v1/datasets/")),
        "the guard must block before dataset destroy"
    );

    // Detaching the app removes the blocker and the delete succeeds.
    state
        .datasets_registry
        .detach("documents", "demo")
        .expect("detach app");
    let (status, body) = call(
        state.clone(),
        "DELETE",
        "/api/folders/Documents?confirm=Documents",
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert!(!has_dataset(&fake, "tank/Documents"));
}

#[tokio::test]
async fn delete_reuses_other_share_guard() {
    let (fake, state) = setup_existing().await;
    let (status, body) = create_documents(state.clone()).await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    let schedule_id = body["schedule"]["id"].as_str().unwrap().to_string();
    seed_share(&state, "PhotosExtra", "/var/mnt/tank/Documents/child");

    let (status, body) = call(
        state.clone(),
        "DELETE",
        "/api/folders/Documents?confirm=Documents",
        None,
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    let error = body["error"].as_str().unwrap();
    assert!(
        error.contains("share \"PhotosExtra\"") || error.contains("PhotosExtra"),
        "{body}"
    );
    assert!(has_dataset(&fake, "tank/Documents"));
    assert!(state.shares.lock().unwrap().get("Documents").is_ok());
    assert!(state.shares.lock().unwrap().get("PhotosExtra").is_ok());
    assert!(state.storage_schedules.get(&schedule_id).is_some());
}

#[tokio::test]
async fn delete_refuses_a_share_that_is_not_a_dataset_root() {
    let fake = spawn_fake(vec![
        dataset_json("tank", "/var/mnt/tank"),
        dataset_json("tank/Media", "/var/mnt/tank/Media"),
    ])
    .await;
    let state = state_with(&fake);
    seed_share(&state, "Sub", "/var/mnt/tank/Media/child");

    let (status, body) = call(
        state.clone(),
        "DELETE",
        "/api/folders/Sub?confirm=Sub",
        None,
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    assert!(
        body["error"]
            .as_str()
            .unwrap()
            .contains("does not point at a dataset root"),
        "{body}"
    );
    assert!(has_dataset(&fake, "tank/Media"));
    assert!(state.shares.lock().unwrap().get("Sub").is_ok());
}

#[tokio::test]
async fn delete_restores_share_and_schedule_when_destroy_fails() {
    let (fake, state) = setup_existing().await;
    let (status, body) = create_documents(state.clone()).await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    let schedule_id = body["schedule"]["id"].as_str().unwrap().to_string();
    fake.fail_dataset_destroy.store(true, Ordering::SeqCst);

    let (status, body) = call(
        state.clone(),
        "DELETE",
        "/api/folders/Documents?confirm=Documents",
        None,
    )
    .await;
    assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR, "{body}");
    assert_eq!(body["failedStep"], "destroy");
    assert!(body["leftBehind"].as_array().unwrap().is_empty(), "{body}");
    let restored: Vec<&str> = body["rolledBack"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(Value::as_str)
        .collect();
    assert!(restored.contains(&"share Documents"), "{body}");
    assert!(restored.iter().any(|r| r.contains(&schedule_id)), "{body}");
    assert!(has_dataset(&fake, "tank/Documents"));
    assert!(state.shares.lock().unwrap().get("Documents").is_ok());
    assert!(state.storage_schedules.get(&schedule_id).is_some());
    assert_preexisting_intact(&fake, &state);
}

#[tokio::test]
async fn delete_reuses_share_delete_guard_and_keeps_schedule_on_apply_failure() {
    let (fake, state) = setup_existing().await;
    let (status, body) = create_documents(state.clone()).await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    let schedule_id = body["schedule"]["id"].as_str().unwrap().to_string();
    fake.fail_share_apply.store(true, Ordering::SeqCst);

    let (status, body) = call(
        state.clone(),
        "DELETE",
        "/api/folders/Documents?confirm=Documents",
        None,
    )
    .await;
    assert_eq!(status, StatusCode::BAD_GATEWAY, "{body}");
    assert_eq!(body["failedStep"], "share");
    assert!(body["leftBehind"].as_array().unwrap().is_empty(), "{body}");
    // The share handler restored its record; folder delete restored the schedule.
    assert!(state.shares.lock().unwrap().get("Documents").is_ok());
    assert!(state.storage_schedules.get(&schedule_id).is_some());
    assert!(has_dataset(&fake, "tank/Documents"));
    assert!(
        fake.calls
            .lock()
            .unwrap()
            .iter()
            .all(|c| !c.starts_with("DELETE /api/v1/datasets/")),
        "a failed share delete must not destroy the dataset"
    );
    assert_preexisting_intact(&fake, &state);
}

#[tokio::test]
async fn folder_routes_are_admin_only() {
    let (fake, state) = setup_existing().await;
    for groups in ["naslos_users", "naslos_operators", "naslos_readonly"] {
        let (status, _) = call_as(state.clone(), groups, "GET", "/api/folders", None).await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{groups} GET");
        let (status, _) = call_as(
            state.clone(),
            groups,
            "POST",
            "/api/folders",
            Some(create_documents_body()),
        )
        .await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{groups} POST");
        let (status, _) = call_as(
            state.clone(),
            groups,
            "DELETE",
            "/api/folders/Existing?confirm=Existing",
            None,
        )
        .await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{groups} DELETE");
    }
    // None of the denied calls mutated anything.
    assert_preexisting_intact(&fake, &state);
    assert!(!has_dataset(&fake, "tank/Documents"));

    let (status, body) = call(state, "GET", "/api/folders", None).await;
    assert_eq!(status, StatusCode::OK, "{body}");
}

#[tokio::test]
async fn schedule_steps_validate_keep_bounds() {
    let (_fake, state) = setup_existing().await;
    for keep in [0, 366] {
        let (status, body) = call(
            state.clone(),
            "POST",
            "/api/folders",
            Some(json!({
                "name": "Docs",
                "pool": "tank",
                "preset": "private",
                "keepVersions": true,
                "keep": keep
            })),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
        assert!(body["error"].as_str().unwrap().contains("keep"));
    }
}
