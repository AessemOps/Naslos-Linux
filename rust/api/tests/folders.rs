//! Package E4: Easy-mode Folders — transactional composition, classification,
//! typed-confirmation delete guards and RBAC/audit (FR-EASY-05…08).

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
use naslos_api::shares::{CreateShareRequest, Manager as SharesManager, Protocol, SambaUserStore};
use naslos_api::state::AppState;
use serde_json::{json, Value};
use std::collections::HashMap;
use std::net::SocketAddr;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::sync::Notify;
use tower::ServiceExt;

const SECRET: &str = "test-proxy-secret";

type OwnerTuple = (String, String, String);

#[derive(Clone)]
struct FakeAgent {
    base: String,
    datasets: Arc<Mutex<Vec<Value>>>,
    /// Live POSIX owner/group/mode per mountpoint, modelling a fresh
    /// `zfs create` root (root:root 0755) until the folder create provisions it.
    owners: Arc<Mutex<HashMap<String, OwnerTuple>>>,
    calls: Arc<Mutex<Vec<String>>>,
    acl_writes: Arc<Mutex<Vec<Value>>>,
    provisioned: Arc<Mutex<Vec<String>>>,
    fail_share_apply: Arc<AtomicBool>,
    fail_acl_put: Arc<AtomicBool>,
    fail_dataset_destroy: Arc<AtomicBool>,
    fail_dataset_owner: Arc<AtomicBool>,
    pause_acl_put: Arc<AtomicBool>,
    acl_paused: Arc<Notify>,
    acl_release: Arc<Notify>,
    pause_dataset_create: Arc<AtomicBool>,
    dataset_create_paused: Arc<Notify>,
    dataset_create_release: Arc<Notify>,
    wrong_mountpoint: Arc<AtomicBool>,
    pause_share_apply: Arc<AtomicBool>,
    share_apply_paused: Arc<Notify>,
    share_apply_release: Arc<Notify>,
    fail_list_after_share_apply: Arc<AtomicBool>,
    fail_list_from: Arc<Mutex<Option<usize>>>,
}

fn percent_decode(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            if let (Some(hi), Some(lo)) = (
                (bytes[i + 1] as char).to_digit(16),
                (bytes[i + 2] as char).to_digit(16),
            ) {
                out.push(((hi << 4) | lo) as u8);
                i += 3;
                continue;
            }
        }
        out.push(if bytes[i] == b'+' { b' ' } else { bytes[i] });
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn dataset_json_with_guid(name: &str, mountpoint: &str, guid: &str) -> Value {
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
        "guid": guid,
    })
}

fn dataset_json(name: &str, mountpoint: &str) -> Value {
    dataset_json_with_guid(name, mountpoint, &format!("guid-{name}"))
}

fn acl_view(path: &str, owner: &str, group: &str, mode: &str, access: Value) -> Value {
    json!({
        "path": path,
        "owner": owner,
        "group": group,
        "mode": mode,
        "isDirectory": true,
        "access": access,
        "acltype": "posix",
        "xattr": "sa",
        "aclSupported": true,
        "aclSupportError": ""
    })
}

async fn spawn_fake(initial_datasets: Vec<Value>) -> FakeAgent {
    let datasets = Arc::new(Mutex::new(initial_datasets));
    let owners = Arc::new(Mutex::new(HashMap::new()));
    for ds in datasets.lock().unwrap().iter() {
        if let Some(mp) = ds["mountpoint"].as_str() {
            owners.lock().unwrap().insert(
                mp.to_string(),
                ("0".to_string(), "0".to_string(), "0755".to_string()),
            );
        }
    }
    let calls = Arc::new(Mutex::new(Vec::new()));
    let acl_writes = Arc::new(Mutex::new(Vec::new()));
    let provisioned = Arc::new(Mutex::new(Vec::new()));
    let fail_share_apply = Arc::new(AtomicBool::new(false));
    let fail_acl_put = Arc::new(AtomicBool::new(false));
    let fail_dataset_destroy = Arc::new(AtomicBool::new(false));
    let fail_dataset_owner = Arc::new(AtomicBool::new(false));
    let pause_acl_put = Arc::new(AtomicBool::new(false));
    let acl_paused = Arc::new(Notify::new());
    let acl_release = Arc::new(Notify::new());
    let pause_dataset_create = Arc::new(AtomicBool::new(false));
    let dataset_create_paused = Arc::new(Notify::new());
    let dataset_create_release = Arc::new(Notify::new());
    let wrong_mountpoint = Arc::new(AtomicBool::new(false));
    let pause_share_apply = Arc::new(AtomicBool::new(false));
    let share_apply_paused = Arc::new(Notify::new());
    let share_apply_release = Arc::new(Notify::new());
    let fail_list_after_share_apply = Arc::new(AtomicBool::new(false));
    let list_calls = Arc::new(AtomicUsize::new(0));
    let fail_list_from = Arc::new(Mutex::new(None));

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
                let calls = calls.clone();
                let list_calls = list_calls.clone();
                let fail_list_from = fail_list_from.clone();
                move || {
                    let datasets = datasets.clone();
                    let calls = calls.clone();
                    let list_calls = list_calls.clone();
                    let fail_list_from = fail_list_from.clone();
                    async move {
                        let count = list_calls.fetch_add(1, Ordering::SeqCst) + 1;
                        calls
                            .lock()
                            .unwrap()
                            .push("GET /api/v1/datasets".to_string());
                        if let Some(from) = *fail_list_from.lock().unwrap() {
                            if count >= from {
                                return (
                                    StatusCode::INTERNAL_SERVER_ERROR,
                                    Json(json!({ "error": "dataset listing failed" })),
                                )
                                    .into_response();
                            }
                        }
                        Json(Value::Array(datasets.lock().unwrap().clone())).into_response()
                    }
                }
            }),
        )
        .route(
            "/api/v1/datasets/{*rest}",
            post({
                let datasets = datasets.clone();
                let owners = owners.clone();
                let calls = calls.clone();
                let pause = pause_dataset_create.clone();
                let paused = dataset_create_paused.clone();
                let release = dataset_create_release.clone();
                let wrong_mountpoint = wrong_mountpoint.clone();
                move |Path(pool): Path<String>, Json(body): Json<Value>| {
                    let datasets = datasets.clone();
                    let owners = owners.clone();
                    let calls = calls.clone();
                    let pause_flag = pause.clone();
                    let paused = paused.clone();
                    let release = release.clone();
                    let wrong_mountpoint = wrong_mountpoint.clone();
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
                        let mountpoint = if wrong_mountpoint.load(Ordering::SeqCst) {
                            format!("/var/mnt/{full}-wrong")
                        } else {
                            format!("/var/mnt/{full}")
                        };
                        {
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
                            list.push(dataset_json(&full, &mountpoint));
                            owners.lock().unwrap().insert(
                                mountpoint.clone(),
                                ("0".to_string(), "0".to_string(), "0755".to_string()),
                            );
                        }
                        if pause_flag.swap(false, Ordering::SeqCst) {
                            paused.notify_one();
                            release.notified().await;
                        }
                        (
                            StatusCode::CREATED,
                            Json(json!({ "status": "dataset created", "name": full })),
                        )
                            .into_response()
                    }
                }
            })
            .delete({
                let datasets = datasets.clone();
                let owners = owners.clone();
                let calls = calls.clone();
                let fail = fail_dataset_destroy.clone();
                move |Path(rest): Path<String>, req: Request<Body>| {
                    let datasets = datasets.clone();
                    let owners = owners.clone();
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
                        let params: HashMap<String, String> = query
                            .split('&')
                            .filter_map(|pair| pair.split_once('='))
                            .map(|(k, v)| (k.to_string(), percent_decode(v)))
                            .collect();
                        let recursive = params.get("recursive").map(String::as_str) == Some("true");
                        let expected_guid = params.get("guid").map(String::as_str);
                        let mut list = datasets.lock().unwrap();
                        let Some(target) = list
                            .iter()
                            .find(|d| d["name"].as_str() == Some(rest.as_str()))
                            .cloned()
                        else {
                            return (
                                StatusCode::NOT_FOUND,
                                Json(json!({ "error": format!("dataset {rest} does not exist") })),
                            )
                                .into_response();
                        };
                        if let Some(expected) = expected_guid {
                            if target["guid"].as_str() != Some(expected) {
                                return (
                                    StatusCode::CONFLICT,
                                    Json(json!({
                                        "error": format!(
                                            "dataset {rest} GUID mismatch; refusing to destroy the replacement"
                                        )
                                    })),
                                )
                                    .into_response();
                            }
                        }
                        let prefix = format!("{rest}/");
                        let has_children = list
                            .iter()
                            .any(|d| d["name"].as_str().is_some_and(|n| n.starts_with(&prefix)));
                        if has_children && !recursive {
                            return (
                                StatusCode::CONFLICT,
                                Json(json!({
                                    "error": format!("dataset {rest} has children; use recursive=true")
                                })),
                            )
                                .into_response();
                        }
                        list.retain(|d| {
                            let Some(name) = d["name"].as_str() else {
                                return true;
                            };
                            if name == rest {
                                return false;
                            }
                            if recursive && name.starts_with(&prefix) {
                                return false;
                            }
                            true
                        });
                        owners.lock().unwrap().retain(|mp, _| !mp.starts_with(&format!("/var/mnt/{prefix}")) && mp != &format!("/var/mnt/{rest}"));
                        Json(json!({ "status": "destroyed" })).into_response()
                    }
                }
            }),
        )
        .route(
            "/api/v1/shares/dataset-owner",
            post({
                let owners = owners.clone();
                let calls = calls.clone();
                let provisioned = provisioned.clone();
                let fail = fail_dataset_owner.clone();
                move |Json(body): Json<Value>| {
                    let owners = owners.clone();
                    let calls = calls.clone();
                    let provisioned = provisioned.clone();
                    let fail = fail.clone();
                    async move {
                        let path = body
                            .get("path")
                            .and_then(Value::as_str)
                            .unwrap_or_default()
                            .to_string();
                        calls
                            .lock()
                            .unwrap()
                            .push(format!("POST /api/v1/shares/dataset-owner {path}"));
                        if fail.load(Ordering::SeqCst) {
                            return (
                                StatusCode::INTERNAL_SERVER_ERROR,
                                Json(json!({ "error": "owner provisioning failed" })),
                            )
                                .into_response();
                        }
                        owners.lock().unwrap().insert(
                            path.clone(),
                            ("10001".to_string(), "10000".to_string(), "0770".to_string()),
                        );
                        provisioned.lock().unwrap().push(path.clone());
                        Json(json!({ "status": "dataset root ownership set", "path": path }))
                            .into_response()
                    }
                }
            }),
        )
        .route(
            "/api/v1/shares/config",
            put({
                let calls = calls.clone();
                let fail = fail_share_apply.clone();
                let pause = pause_share_apply.clone();
                let paused = share_apply_paused.clone();
                let release = share_apply_release.clone();
                let list_calls = list_calls.clone();
                let fail_list_from = fail_list_from.clone();
                let fail_list_after_share_apply = fail_list_after_share_apply.clone();
                move |Json(_body): Json<Value>| {
                    let calls = calls.clone();
                    let fail = fail.clone();
                    let pause_flag = pause.clone();
                    let paused = paused.clone();
                    let release = release.clone();
                    let list_calls = list_calls.clone();
                    let fail_list_from = fail_list_from.clone();
                    let fail_list_after_share_apply = fail_list_after_share_apply.clone();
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
                        if pause_flag.swap(false, Ordering::SeqCst) {
                            paused.notify_one();
                            release.notified().await;
                        }
                        if fail_list_after_share_apply.swap(false, Ordering::SeqCst) {
                            let next = list_calls.load(Ordering::SeqCst) + 1;
                            *fail_list_from.lock().unwrap() = Some(next);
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
                let owners = owners.clone();
                move |Query(query): Query<HashMap<String, String>>| {
                    let calls = calls.clone();
                    let owners = owners.clone();
                    async move {
                        calls
                            .lock()
                            .unwrap()
                            .push("GET /api/v1/shares/acl".to_string());
                        let path = query.get("path").cloned().unwrap_or_default();
                        let (owner, group, mode) = owners
                            .lock()
                            .unwrap()
                            .get(&path)
                            .cloned()
                            .unwrap_or_else(|| {
                                ("0".to_string(), "0".to_string(), "0755".to_string())
                            });
                        Json(acl_view(
                            &path,
                            &owner,
                            &group,
                            &mode,
                            json!([
                                {"tag": "user", "read": true, "write": true, "execute": true},
                                {"tag": "group", "read": true, "write": true, "execute": true},
                                {"tag": "mask", "read": true, "write": true, "execute": true},
                                {"tag": "other", "read": false, "write": false, "execute": false}
                            ]),
                        ))
                    }
                }
            })
            .put({
                let calls = calls.clone();
                let writes = acl_writes.clone();
                let owners = owners.clone();
                let fail = fail_acl_put.clone();
                let pause = pause_acl_put.clone();
                let paused = acl_paused.clone();
                let release = acl_release.clone();
                move |Json(body): Json<Value>| {
                    let calls = calls.clone();
                    let writes = writes.clone();
                    let owners = owners.clone();
                    let fail = fail.clone();
                    let pause_flag = pause.clone();
                    let paused = paused.clone();
                    let release = release.clone();
                    async move {
                        calls
                            .lock()
                            .unwrap()
                            .push("PUT /api/v1/shares/acl".to_string());
                        if pause_flag.swap(false, Ordering::SeqCst) {
                            paused.notify_one();
                            release.notified().await;
                        }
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
                        let (owner, group, mode) = owners
                            .lock()
                            .unwrap()
                            .get(&path)
                            .cloned()
                            .unwrap_or_else(|| {
                                ("0".to_string(), "0".to_string(), "0755".to_string())
                            });
                        let access = body.get("entries").cloned().unwrap_or_else(|| json!([]));
                        let mut view = acl_view(&path, &owner, &group, &mode, access);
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
        owners,
        calls,
        acl_writes,
        provisioned,
        fail_share_apply,
        fail_acl_put,
        fail_dataset_destroy,
        fail_dataset_owner,
        pause_acl_put,
        acl_paused,
        acl_release,
        pause_dataset_create,
        dataset_create_paused,
        dataset_create_release,
        wrong_mountpoint,
        pause_share_apply,
        share_apply_paused,
        share_apply_release,
        fail_list_after_share_apply,
        fail_list_from,
    }
}

fn state_with(fake: &FakeAgent) -> Arc<AppState> {
    let mut state = AppState::for_test(SECRET);
    state.agent = Some(Arc::new(AgentClient::new(&fake.base, "token", "").unwrap()));
    state.shares = Mutex::new(SharesManager::new("", "/var/mnt"));
    state.samba_users = Mutex::new(SambaUserStore::new(""));
    state.storage_schedules = Arc::new(StorageScheduleStore::new(""));
    Arc::new(state)
}

fn seed_share(state: &Arc<AppState>, name: &str, path: &str) {
    seed_share_full(state, name, path, Protocol::Smb, true, true, false);
}

#[allow(clippy::too_many_arguments)]
fn seed_share_full(
    state: &Arc<AppState>,
    name: &str,
    path: &str,
    protocol: Protocol,
    enabled: bool,
    browseable: bool,
    time_machine: bool,
) {
    state
        .shares
        .lock()
        .unwrap()
        .create(&CreateShareRequest {
            name: name.into(),
            path: path.into(),
            protocol,
            browseable: Some(browseable),
            enabled: Some(enabled),
            time_machine,
            ..Default::default()
        })
        .expect("seed share");
}

fn seed_schedule(state: &Arc<AppState>, id: &str, target: &str, keep: usize) {
    seed_schedule_full(state, id, target, keep, true);
}

fn seed_schedule_full(state: &Arc<AppState>, id: &str, target: &str, keep: usize, enabled: bool) {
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
            enabled,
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

fn dataset_guid(fake: &FakeAgent, name: &str) -> Option<String> {
    fake.datasets
        .lock()
        .unwrap()
        .iter()
        .find(|d| d["name"].as_str() == Some(name))
        .and_then(|d| d["guid"].as_str().map(str::to_string))
}

fn assert_no_new_mutations(fake: &FakeAgent, calls_before: &[String]) {
    let added: Vec<String> = fake.calls.lock().unwrap()[calls_before.len()..].to_vec();
    assert!(
        added.iter().all(|c| c == "GET /api/v1/datasets"),
        "preflight must only read state, not mutate: {added:?}"
    );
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
    assert!(!body["folder"].is_null());

    assert!(has_dataset(&fake, "tank/Documents"));
    assert_eq!(
        fake.provisioned.lock().unwrap().as_slice(),
        ["/var/mnt/tank/Documents"]
    );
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
    assert!(
        fake.calls
            .lock()
            .unwrap()
            .iter()
            .any(|c| c.starts_with("DELETE /api/v1/datasets/tank/Documents?")
                && c.contains("recursive=true")
                && c.contains("guid=guid-tank%2FDocuments")),
        "folder delete must destroy with the captured GUID and recursive=true: {:?}",
        fake.calls.lock().unwrap()
    );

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
async fn create_provisions_fresh_root_for_share_identity_before_acl() {
    // The fake starts the new dataset root as root:root 0755; if provisioning
    // were skipped, the ACL service-account guard would refuse every preset.
    let (fake, state) = setup_existing().await;
    let (status, body) = create_documents(state.clone()).await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    assert_eq!(
        fake.owners.lock().unwrap().get("/var/mnt/tank/Documents"),
        Some(&("10001".to_string(), "10000".to_string(), "0770".to_string()))
    );
    assert_eq!(fake.acl_writes.lock().unwrap().len(), 1);
}

#[tokio::test]
async fn create_owner_step_failure_rolls_back_dataset() {
    let (fake, state) = setup_existing().await;
    fake.fail_dataset_owner.store(true, Ordering::SeqCst);
    let (status, body) = create_documents(state.clone()).await;
    assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR, "{body}");
    assert_eq!(body["failedStep"], "owner");
    assert!(body["leftBehind"].as_array().unwrap().is_empty(), "{body}");
    assert!(!has_dataset(&fake, "tank/Documents"));
    assert!(state.shares.lock().unwrap().get("Documents").is_err());
    assert!(fake.acl_writes.lock().unwrap().is_empty());
    assert_preexisting_intact(&fake, &state);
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
    assert!(!body["folder"].is_null());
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
    seed_share_full(
        &state,
        "Photos",
        "/var/mnt/tank/Photos",
        Protocol::Smb,
        true,
        true,
        true,
    );
    seed_share(&state, "SubShare", "/var/mnt/tank/SubShare/child");
    seed_schedule(&state, "sched-docs", "tank/Documents", 5);

    let (status, body) = call(state, "GET", "/api/folders", None).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let folders = body["folders"].as_array().unwrap();
    let names: Vec<&str> = folders.iter().filter_map(|f| f["name"].as_str()).collect();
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
async fn classification_requires_exact_enabled_browseable_smb_share() {
    let fake = spawn_fake(vec![
        dataset_json("tank", "/var/mnt/tank"),
        dataset_json("tank/NfsRoot", "/var/mnt/tank/NfsRoot"),
        dataset_json("tank/Disabled", "/var/mnt/tank/Disabled"),
        dataset_json("tank/Hidden", "/var/mnt/tank/Hidden"),
        dataset_json("tank/Multi", "/var/mnt/tank/Multi"),
        dataset_json("tank/TankChild", "/var/mnt/tank/TankChild"),
    ])
    .await;
    let state = state_with(&fake);
    seed_share_full(
        &state,
        "NfsRoot",
        "/var/mnt/tank/NfsRoot",
        Protocol::Nfs,
        true,
        true,
        false,
    );
    seed_share_full(
        &state,
        "Disabled",
        "/var/mnt/tank/Disabled",
        Protocol::Smb,
        false,
        true,
        false,
    );
    seed_share_full(
        &state,
        "Hidden",
        "/var/mnt/tank/Hidden",
        Protocol::Smb,
        true,
        false,
        false,
    );
    seed_share(&state, "Zeta", "/var/mnt/tank/Multi");
    seed_share(&state, "Alpha", "/var/mnt/tank/Multi");
    // An ancestor share at the pool root classifies only the pool root; a
    // subfolder share under TankChild classifies nothing.
    seed_share(&state, "TankRoot", "/var/mnt/tank");
    seed_share(&state, "ChildSub", "/var/mnt/tank/TankChild/child");

    let (status, body) = call(state, "GET", "/api/folders", None).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let folders = body["folders"].as_array().unwrap();
    let names: Vec<&str> = folders.iter().filter_map(|f| f["name"].as_str()).collect();
    assert_eq!(names, vec!["TankRoot", "Alpha"]);
    let multi = folders.iter().find(|f| f["name"] == "Alpha").unwrap();
    assert_eq!(multi["dataset"], "tank/Multi");
    let advanced: Vec<&str> = body["advanced"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|d| d["name"].as_str())
        .collect();
    for name in [
        "tank/NfsRoot",
        "tank/Disabled",
        "tank/Hidden",
        "tank/TankChild",
    ] {
        assert!(advanced.contains(&name), "{name} must stay advanced");
    }
    assert!(!advanced.contains(&"tank/Multi"));
    assert!(!advanced.contains(&"tank"));
}

#[tokio::test]
async fn disabled_schedule_is_not_keep_versions() {
    let fake = spawn_fake(vec![
        dataset_json("tank", "/var/mnt/tank"),
        dataset_json("tank/Docs", "/var/mnt/tank/Docs"),
        dataset_json("tank/Docs2", "/var/mnt/tank/Docs2"),
    ])
    .await;
    let state = state_with(&fake);
    seed_share(&state, "Docs", "/var/mnt/tank/Docs");
    seed_share(&state, "Docs2", "/var/mnt/tank/Docs2");
    seed_schedule_full(&state, "a-disabled", "tank/Docs", 5, false);
    seed_schedule_full(&state, "b-disabled", "tank/Docs2", 5, false);
    seed_schedule_full(&state, "z-enabled", "tank/Docs2", 3, true);

    let (status, body) = call(state, "GET", "/api/folders", None).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let folders = body["folders"].as_array().unwrap();
    let docs = folders.iter().find(|f| f["name"] == "Docs").unwrap();
    assert_eq!(docs["keepVersions"], false);
    assert!(docs["schedule"].is_null());
    let docs2 = folders.iter().find(|f| f["name"] == "Docs2").unwrap();
    assert_eq!(docs2["keepVersions"], true);
    assert_eq!(docs2["schedule"]["id"], "z-enabled");
}

#[tokio::test]
async fn create_success_never_returns_null_folder_when_relist_fails() {
    let (fake, state) = setup_existing().await;
    // Calls after the preflight: dataset capture (2), share preflight (3),
    // share apply (4). The schedule validation's best-effort listing (5) is
    // allowed to fail; the response must still be built from created state.
    *fake.fail_list_from.lock().unwrap() = Some(5);
    let (status, body) = create_documents(state.clone()).await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    assert!(!body["folder"].is_null(), "{body}");
    assert_eq!(body["folder"]["name"], "Documents");
    assert_eq!(body["folder"]["dataset"], "tank/Documents");
    assert_eq!(body["folder"]["keepVersions"], true);
    assert_eq!(body["schedule"]["target"], "tank/Documents");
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
async fn failed_rollback_when_dataset_is_replaced_leaves_replacement_untouched() {
    let (fake, state) = setup_existing().await;
    fake.pause_acl_put.store(true, Ordering::SeqCst);
    fake.fail_acl_put.store(true, Ordering::SeqCst);
    let state_for_task = state.clone();
    let task = tokio::spawn(async move { create_documents(state_for_task).await });
    fake.acl_paused.notified().await;
    // Someone replaces the dataset under the same name with a new GUID.
    {
        let mut datasets = fake.datasets.lock().unwrap();
        datasets.retain(|d| d["name"].as_str() != Some("tank/Documents"));
        datasets.push(dataset_json_with_guid(
            "tank/Documents",
            "/var/mnt/tank/Documents",
            "guid-replacement",
        ));
    }
    fake.acl_release.notify_one();
    let (status, body) = task.await.unwrap();
    assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR, "{body}");
    assert_eq!(body["failedStep"], "acl");
    let left = body["leftBehind"].as_array().unwrap();
    assert_eq!(left.len(), 1, "{body}");
    assert_eq!(left[0]["kind"], "dataset");
    assert_eq!(left[0]["name"], "tank/Documents");
    assert!(
        left[0]["error"].as_str().unwrap().contains("recreated"),
        "{body}"
    );
    assert_eq!(
        dataset_guid(&fake, "tank/Documents").as_deref(),
        Some("guid-replacement"),
        "the replacement dataset must survive"
    );
    assert!(state.shares.lock().unwrap().get("Documents").is_err());
    assert!(
        !fake
            .calls
            .lock()
            .unwrap()
            .iter()
            .any(|c| c.starts_with("DELETE /api/v1/datasets/tank/Documents?")),
        "the replaced dataset must not be destroyed: {:?}",
        fake.calls.lock().unwrap()
    );
    assert_preexisting_intact(&fake, &state);
}

#[tokio::test]
async fn failed_rollback_when_share_is_replaced_leaves_replacement_and_dataset() {
    let (fake, state) = setup_existing().await;
    fake.pause_acl_put.store(true, Ordering::SeqCst);
    fake.fail_acl_put.store(true, Ordering::SeqCst);
    let state_for_task = state.clone();
    let task = tokio::spawn(async move { create_documents(state_for_task).await });
    fake.acl_paused.notified().await;
    // Someone replaces the share record under the same name with a new path.
    {
        let mut shares = state.shares.lock().unwrap();
        shares.delete("Documents").unwrap();
        shares
            .create(&CreateShareRequest {
                name: "Documents".into(),
                path: "/var/mnt/tank/Other".into(),
                protocol: Protocol::Smb,
                browseable: Some(true),
                enabled: Some(true),
                ..Default::default()
            })
            .unwrap();
    }
    fake.acl_release.notify_one();
    let (status, body) = task.await.unwrap();
    assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR, "{body}");
    assert_eq!(body["failedStep"], "acl");
    let left = body["leftBehind"].as_array().unwrap();
    assert_eq!(left.len(), 2, "{body}");
    let share_left = left
        .iter()
        .find(|e| e["kind"] == "share")
        .unwrap_or_else(|| panic!("replaced share must be reported: {body}"));
    assert_eq!(share_left["name"], "Documents");
    assert!(
        share_left["error"]
            .as_str()
            .unwrap()
            .contains("replaced or modified"),
        "{body}"
    );
    let dataset_left = left
        .iter()
        .find(|e| e["kind"] == "dataset")
        .unwrap_or_else(|| panic!("aborted dataset rollback must be reported: {body}"));
    assert!(
        dataset_left["error"]
            .as_str()
            .unwrap()
            .contains("share rollback failed"),
        "{body}"
    );
    let replacement = state.shares.lock().unwrap().get("Documents").unwrap();
    assert_eq!(replacement.path, "/var/mnt/tank/Other");
    assert!(has_dataset(&fake, "tank/Documents"));
    assert_preexisting_intact(&fake, &state);
}

#[tokio::test]
async fn create_preflight_rejects_existing_dataset_share_and_bad_preset() {
    let (fake, state) = setup_existing().await;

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
async fn create_preflight_rejects_overlapping_ancestor_and_descendant_shares() {
    let (fake, state) = setup_existing().await;
    seed_share(&state, "TankRoot", "/var/mnt/tank");
    let calls_before = fake.calls.lock().unwrap().clone();
    let (status, body) = call(
        state.clone(),
        "POST",
        "/api/folders",
        Some(json!({
            "name": "Documents",
            "pool": "tank",
            "preset": "private"
        })),
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    assert!(
        body["error"].as_str().unwrap().contains("overlaps"),
        "{body}"
    );
    assert!(!has_dataset(&fake, "tank/Documents"));
    assert_no_new_mutations(&fake, &calls_before);
    assert_preexisting_intact(&fake, &state);

    // A descendant share overlaps the new folder path too.
    let fake2 = spawn_fake(vec![
        dataset_json("tank", "/var/mnt/tank"),
        dataset_json("tank/Existing", "/var/mnt/tank/Existing"),
    ])
    .await;
    let state2 = state_with(&fake2);
    seed_share(&state2, "Existing", "/var/mnt/tank/Existing");
    seed_share(&state2, "Inside", "/var/mnt/tank/Documents/sub");
    let calls_before = fake2.calls.lock().unwrap().clone();
    let (status, body) = call(
        state2.clone(),
        "POST",
        "/api/folders",
        Some(json!({
            "name": "Documents",
            "pool": "tank",
            "preset": "private"
        })),
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    assert!(
        body["error"].as_str().unwrap().contains("overlaps"),
        "{body}"
    );
    assert!(!has_dataset(&fake2, "tank/Documents"));
    assert_no_new_mutations(&fake2, &calls_before);
}

#[tokio::test]
async fn create_preflight_rejects_unloaded_samba_users_store() {
    let (fake, state) = setup_existing().await;
    // An existing empty store file fails closed (SambaUserStore::new).
    *state.samba_users.lock().unwrap() = SambaUserStore::new("/dev/null");
    let calls_before = fake.calls.lock().unwrap().len();
    let (status, body) = create_documents(state.clone()).await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE, "{body}");
    assert!(
        body["error"]
            .as_str()
            .unwrap()
            .contains("SMB account store"),
        "{body}"
    );
    assert!(!has_dataset(&fake, "tank/Documents"));
    assert!(state.shares.lock().unwrap().get("Documents").is_err());
    assert_eq!(fake.calls.lock().unwrap().len(), calls_before);
    assert_preexisting_intact(&fake, &state);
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

    let calls_before = fake.calls.lock().unwrap().clone();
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
    assert!(
        body.get("failedStep").is_none() && body.get("rolledBack").is_none(),
        "the guard must fail in preflight, before any mutation: {body}"
    );
    assert_no_new_mutations(&fake, &calls_before);
    assert!(has_dataset(&fake, "tank/Documents"));
    assert!(state.shares.lock().unwrap().get("Documents").is_ok());
    assert!(state.storage_schedules.get(&schedule_id).is_some());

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

    let calls_before = fake.calls.lock().unwrap().clone();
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
    assert!(
        body.get("failedStep").is_none() && body.get("rolledBack").is_none(),
        "the guard must fail in preflight, before any mutation: {body}"
    );
    assert_no_new_mutations(&fake, &calls_before);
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
async fn delete_refuses_nfs_disabled_and_non_browseable_shares() {
    let fake = spawn_fake(vec![
        dataset_json("tank", "/var/mnt/tank"),
        dataset_json("tank/NfsRoot", "/var/mnt/tank/NfsRoot"),
        dataset_json("tank/Disabled", "/var/mnt/tank/Disabled"),
        dataset_json("tank/Hidden", "/var/mnt/tank/Hidden"),
    ])
    .await;
    let state = state_with(&fake);
    seed_share_full(
        &state,
        "NfsRoot",
        "/var/mnt/tank/NfsRoot",
        Protocol::Nfs,
        true,
        true,
        false,
    );
    seed_share_full(
        &state,
        "Disabled",
        "/var/mnt/tank/Disabled",
        Protocol::Smb,
        false,
        true,
        false,
    );
    seed_share_full(
        &state,
        "Hidden",
        "/var/mnt/tank/Hidden",
        Protocol::Smb,
        true,
        false,
        false,
    );
    for (name, dataset) in [
        ("NfsRoot", "tank/NfsRoot"),
        ("Disabled", "tank/Disabled"),
        ("Hidden", "tank/Hidden"),
    ] {
        let (status, body) = call(
            state.clone(),
            "DELETE",
            &format!("/api/folders/{name}?confirm={name}"),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::CONFLICT, "{name}: {body}");
        assert!(
            body["error"]
                .as_str()
                .unwrap()
                .contains("not an enabled, browseable SMB share"),
            "{body}"
        );
        assert!(has_dataset(&fake, dataset));
        assert!(state.shares.lock().unwrap().get(name).is_ok());
    }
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
async fn delete_is_recursive_and_destroys_child_datasets() {
    let (fake, state) = setup_existing().await;
    let (status, body) = create_documents(state.clone()).await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    fake.datasets.lock().unwrap().push(dataset_json(
        "tank/Documents/child",
        "/var/mnt/tank/Documents/child",
    ));
    assert!(has_dataset(&fake, "tank/Documents/child"));

    let (status, body) = call(
        state.clone(),
        "DELETE",
        "/api/folders/Documents?confirm=Documents",
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert!(!has_dataset(&fake, "tank/Documents"));
    assert!(
        !has_dataset(&fake, "tank/Documents/child"),
        "recursive destroy must remove child datasets"
    );
    assert!(
        fake.calls
            .lock()
            .unwrap()
            .iter()
            .any(|c| c.starts_with("DELETE /api/v1/datasets/tank/Documents?")
                && c.contains("recursive=true")),
        "recursive=true must be sent: {:?}",
        fake.calls.lock().unwrap()
    );
}

#[tokio::test]
async fn concurrent_double_delete_does_not_resurrect_schedule() {
    let (fake, state) = setup_existing().await;
    let (status, body) = create_documents(state.clone()).await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    let schedule_id = body["schedule"]["id"].as_str().unwrap().to_string();

    let (a, b) = tokio::join!(
        call(
            state.clone(),
            "DELETE",
            "/api/folders/Documents?confirm=Documents",
            None
        ),
        call(
            state.clone(),
            "DELETE",
            "/api/folders/Documents?confirm=Documents",
            None
        )
    );
    let mut statuses = [a.0, b.0];
    statuses.sort_by_key(|s| s.as_u16());
    assert_eq!(statuses, [StatusCode::OK, StatusCode::NOT_FOUND]);
    assert!(!has_dataset(&fake, "tank/Documents"));
    assert!(state.shares.lock().unwrap().get("Documents").is_err());
    assert!(
        state.storage_schedules.get(&schedule_id).is_none(),
        "the schedule must not be resurrected by the losing delete"
    );
    assert!(state
        .storage_schedules
        .list()
        .iter()
        .all(|s| s.target != "tank/Documents"));
    assert_preexisting_intact(&fake, &state);
}

#[tokio::test]
async fn folder_routes_are_admin_only() {
    let (fake, state) = setup_existing().await;
    // Plain users have no folder access.
    for (method, uri, body) in [
        ("GET", "/api/folders", None),
        ("POST", "/api/folders", Some(create_documents_body())),
        ("DELETE", "/api/folders/Existing?confirm=Existing", None),
    ] {
        let (status, _) = call_as(state.clone(), "naslos_users", method, uri, body).await;
        assert_eq!(status, StatusCode::FORBIDDEN, "naslos_users {method}");
    }
    // Read-only users can list folders, but cannot create or delete them.
    let (status, body) = call_as(
        state.clone(),
        "naslos_readonly",
        "GET",
        "/api/folders",
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "naslos_readonly GET: {body}");
    let (status, _) = call_as(
        state.clone(),
        "naslos_readonly",
        "POST",
        "/api/folders",
        Some(create_documents_body()),
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN, "naslos_readonly POST");
    let (status, _) = call_as(
        state.clone(),
        "naslos_readonly",
        "DELETE",
        "/api/folders/Existing?confirm=Existing",
        None,
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN, "naslos_readonly DELETE");

    // Operators can list folders, while destructive DELETE remains admin-only.
    let (status, body) = call_as(
        state.clone(),
        "naslos_operators",
        "GET",
        "/api/folders",
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "naslos_operators GET: {body}");
    let (status, _) = call_as(
        state.clone(),
        "naslos_operators",
        "DELETE",
        "/api/folders/Existing?confirm=Existing",
        None,
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN, "naslos_operators DELETE");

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

#[tokio::test]
async fn dataset_swap_between_create_and_capture_is_blocked_by_dataset_lock() {
    let (fake, state) = setup_existing().await;
    fake.pause_dataset_create.store(true, Ordering::SeqCst);
    let task_state = state.clone();
    let create_task = tokio::spawn(async move { create_documents(task_state).await });
    fake.dataset_create_paused.notified().await;

    // A concurrent direct destroy and replacement create must wait on the
    // dataset lock held by the folder create across create → capture →
    // provisioning → share creation.
    let delete_state = state.clone();
    let mut delete_task = tokio::spawn(async move {
        call(
            delete_state,
            "DELETE",
            "/api/datasets?name=tank/Documents&confirm=tank/Documents",
            None,
        )
        .await
    });
    let create_state = state.clone();
    let mut recreate_task = tokio::spawn(async move {
        call(
            create_state,
            "POST",
            "/api/datasets",
            Some(json!({ "pool": "tank", "name": "Documents" })),
        )
        .await
    });
    assert!(
        tokio::time::timeout(Duration::from_millis(200), &mut delete_task)
            .await
            .is_err(),
        "a concurrent destroy must block while the folder create holds the dataset lock"
    );
    assert!(
        tokio::time::timeout(Duration::from_millis(50), &mut recreate_task)
            .await
            .is_err(),
        "a concurrent replacement create must block while the folder create holds the dataset lock"
    );

    fake.dataset_create_release.notify_one();
    let (status, body) = create_task.await.unwrap();
    assert_eq!(status, StatusCode::CREATED, "{body}");
    let (delete_status, delete_body) = delete_task.await.unwrap();
    assert_eq!(delete_status, StatusCode::CONFLICT, "{delete_body}");
    let (recreate_status, recreate_body) = recreate_task.await.unwrap();
    assert_eq!(recreate_status, StatusCode::CONFLICT, "{recreate_body}");

    assert_eq!(
        fake.provisioned.lock().unwrap().as_slice(),
        ["/var/mnt/tank/Documents"],
        "only the original dataset is provisioned"
    );
    assert_eq!(
        dataset_guid(&fake, "tank/Documents").as_deref(),
        Some("guid-tank/Documents"),
        "no replacement dataset may be created"
    );
    assert_eq!(
        fake.datasets
            .lock()
            .unwrap()
            .iter()
            .filter(|d| d["name"].as_str() == Some("tank/Documents"))
            .count(),
        1,
        "a replacement dataset must not be created"
    );
    assert!(state.shares.lock().unwrap().get("Documents").is_ok());
    assert_preexisting_intact(&fake, &state);
}

#[tokio::test]
async fn create_rejects_vm_reserved_vms_name_before_any_mutation() {
    let (fake, state) = setup_existing().await;
    let calls_before = fake.calls.lock().unwrap().clone();
    let (status, body) = call(
        state.clone(),
        "POST",
        "/api/folders",
        Some(json!({
            "name": "vms",
            "pool": "tank",
            "preset": "private"
        })),
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    assert!(
        body["error"]
            .as_str()
            .unwrap()
            .contains("reserved for VM storage"),
        "{body}"
    );
    assert_eq!(
        *fake.calls.lock().unwrap(),
        calls_before,
        "a reserved name must be rejected before touching the agent"
    );
    assert!(!has_dataset(&fake, "tank/vms"));
    assert!(state.shares.lock().unwrap().get("vms").is_err());
    assert_preexisting_intact(&fake, &state);
}

#[tokio::test]
async fn create_rejects_a_mountpoint_mismatch_before_provisioning() {
    let (fake, state) = setup_existing().await;
    fake.wrong_mountpoint.store(true, Ordering::SeqCst);
    let (status, body) = create_documents(state.clone()).await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    assert_eq!(body["failedStep"], "mountpoint");
    assert!(
        fake.provisioned.lock().unwrap().is_empty(),
        "a dataset at the wrong mountpoint must not be provisioned"
    );
    assert!(!has_dataset(&fake, "tank/Documents"));
    assert!(state.shares.lock().unwrap().get("Documents").is_err());
    assert_preexisting_intact(&fake, &state);
}

#[tokio::test]
async fn delete_destroy_failure_after_dataset_replacement_does_not_restore() {
    let (fake, state) = setup_existing().await;
    let (status, body) = create_documents(state.clone()).await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    let schedule_id = body["schedule"]["id"].as_str().unwrap().to_string();
    fake.pause_share_apply.store(true, Ordering::SeqCst);
    let task_state = state.clone();
    let task = tokio::spawn(async move {
        call(
            task_state,
            "DELETE",
            "/api/folders/Documents?confirm=Documents",
            None,
        )
        .await
    });
    fake.share_apply_paused.notified().await;
    {
        let mut datasets = fake.datasets.lock().unwrap();
        datasets.retain(|d| d["name"].as_str() != Some("tank/Documents"));
        datasets.push(dataset_json_with_guid(
            "tank/Documents",
            "/var/mnt/tank/Documents",
            "guid-replacement",
        ));
    }
    fake.share_apply_release.notify_one();
    let (status, body) = task.await.unwrap();
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    assert_eq!(body["failedStep"], "destroy");
    let not_restored = body["notRestored"].as_array().unwrap();
    assert_eq!(not_restored.len(), 2, "{body}");
    assert!(not_restored
        .iter()
        .any(|e| e["kind"] == "share" && e["name"] == "Documents"));
    assert!(not_restored
        .iter()
        .any(|e| e["kind"] == "schedule" && e["name"] == schedule_id));
    assert!(body["leftBehind"].as_array().unwrap().is_empty());
    assert!(body["rolledBack"].as_array().unwrap().is_empty());
    assert!(body["error"].as_str().unwrap().contains("not restored"));
    assert_eq!(
        dataset_guid(&fake, "tank/Documents").as_deref(),
        Some("guid-replacement"),
        "the replacement dataset must stay untouched"
    );
    assert!(
        state.shares.lock().unwrap().get("Documents").is_err(),
        "the share must not be re-exported against the replacement dataset"
    );
    assert!(state.storage_schedules.get(&schedule_id).is_none());
    let records = audit_records(&state);
    let rollback = records
        .iter()
        .find(|r| r["action"]["name"] == "folders.rollback.failed")
        .unwrap_or_else(|| panic!("incomplete restore must be audited: {records:?}"));
    assert_eq!(
        rollback["action"]["params"]["notRestored"]
            .as_array()
            .unwrap()
            .len(),
        2
    );
    assert_preexisting_intact(&fake, &state);
}

#[tokio::test]
async fn delete_destroy_failure_after_dataset_disappears_does_not_restore() {
    let (fake, state) = setup_existing().await;
    let (status, body) = create_documents(state.clone()).await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    let schedule_id = body["schedule"]["id"].as_str().unwrap().to_string();
    fake.pause_share_apply.store(true, Ordering::SeqCst);
    let task_state = state.clone();
    let task = tokio::spawn(async move {
        call(
            task_state,
            "DELETE",
            "/api/folders/Documents?confirm=Documents",
            None,
        )
        .await
    });
    fake.share_apply_paused.notified().await;
    fake.datasets
        .lock()
        .unwrap()
        .retain(|d| d["name"].as_str() != Some("tank/Documents"));
    fake.share_apply_release.notify_one();
    let (status, body) = task.await.unwrap();
    assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
    assert_eq!(body["failedStep"], "destroy");
    let not_restored = body["notRestored"].as_array().unwrap();
    assert_eq!(not_restored.len(), 2, "{body}");
    assert!(not_restored
        .iter()
        .any(|e| e["kind"] == "share" && e["name"] == "Documents"));
    assert!(not_restored
        .iter()
        .any(|e| e["kind"] == "schedule" && e["name"] == schedule_id));
    assert!(!has_dataset(&fake, "tank/Documents"));
    assert!(state.shares.lock().unwrap().get("Documents").is_err());
    assert!(state.storage_schedules.get(&schedule_id).is_none());
    assert_preexisting_intact(&fake, &state);
}

#[tokio::test]
async fn delete_removes_disabled_schedules_and_restores_them_on_failure() {
    let (fake, state) = setup_existing().await;
    let (status, body) = create_documents(state.clone()).await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    let docs_schedule = body["schedule"]["id"].as_str().unwrap().to_string();
    seed_schedule_full(&state, "sched-disabled", "tank/Documents", 3, false);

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
    let restored: Vec<&str> = body["rolledBack"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(Value::as_str)
        .collect();
    assert!(restored.contains(&"share Documents"), "{body}");
    assert!(
        restored.iter().any(|r| r.contains(&docs_schedule)),
        "{body}"
    );
    assert!(restored.contains(&"schedule sched-disabled"), "{body}");
    assert!(state.storage_schedules.get(&docs_schedule).is_some());
    let disabled = state
        .storage_schedules
        .get("sched-disabled")
        .expect("disabled schedule restored");
    assert!(!disabled.enabled);
    assert!(has_dataset(&fake, "tank/Documents"));
    assert!(state.shares.lock().unwrap().get("Documents").is_ok());

    fake.fail_dataset_destroy.store(false, Ordering::SeqCst);
    let (status, body) = call(
        state.clone(),
        "DELETE",
        "/api/folders/Documents?confirm=Documents",
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let mut deleted: Vec<&str> = body["deletedSchedules"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(Value::as_str)
        .collect();
    deleted.sort_unstable();
    let mut expected = vec![docs_schedule.as_str(), "sched-disabled"];
    expected.sort_unstable();
    assert_eq!(deleted, expected, "{body}");
    assert!(state
        .storage_schedules
        .list()
        .iter()
        .all(|s| s.target != "tank/Documents"));
    assert!(!has_dataset(&fake, "tank/Documents"));
    assert_preexisting_intact(&fake, &state);
}

#[tokio::test]
async fn delete_reports_a_schedule_remove_save_failure() {
    let dir = tempfile::tempdir().unwrap();
    let store_dir = dir.path().join("schedules");
    std::fs::create_dir_all(&store_dir).unwrap();
    let store_path = store_dir.join("storage-schedules.json");
    let fake = spawn_fake(vec![
        dataset_json("tank", "/var/mnt/tank"),
        dataset_json("tank/Existing", "/var/mnt/tank/Existing"),
    ])
    .await;
    let mut app = AppState::for_test(SECRET);
    app.agent = Some(Arc::new(AgentClient::new(&fake.base, "token", "").unwrap()));
    app.shares = Mutex::new(SharesManager::new("", "/var/mnt"));
    app.samba_users = Mutex::new(SambaUserStore::new(""));
    app.storage_schedules = Arc::new(StorageScheduleStore::new(store_path.to_str().unwrap()));
    let state = Arc::new(app);
    seed_share(&state, "Existing", "/var/mnt/tank/Existing");
    let (status, body) = create_documents(state.clone()).await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    let schedule_id = body["schedule"]["id"].as_str().unwrap().to_string();

    // Make every future save fail deterministically (ENOTDIR even as root).
    std::fs::remove_dir_all(&store_dir).unwrap();
    std::fs::write(&store_dir, b"not a directory").unwrap();

    let (status, body) = call(
        state.clone(),
        "DELETE",
        "/api/folders/Documents?confirm=Documents",
        None,
    )
    .await;
    assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR, "{body}");
    assert_eq!(body["failedStep"], "schedule");
    let left = body["leftBehind"].as_array().unwrap();
    assert!(
        left.iter()
            .any(|e| e["kind"] == "schedule" && e["name"] == schedule_id),
        "{body}"
    );
    assert!(
        body["error"].as_str().unwrap().contains("remains"),
        "{body}"
    );
    assert!(state.storage_schedules.get(&schedule_id).is_some());
    assert!(has_dataset(&fake, "tank/Documents"));
    assert!(state.shares.lock().unwrap().get("Documents").is_ok());
    let records = audit_records(&state);
    assert!(
        records
            .iter()
            .any(|r| r["action"]["name"] == "folders.rollback.failed"),
        "a reported schedule leftover must be audited: {records:?}"
    );
}

#[tokio::test]
async fn delete_destroy_failure_with_unverifiable_generation_reports_why() {
    let (fake, state) = setup_existing().await;
    let (status, body) = create_documents(state.clone()).await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    let schedule_id = body["schedule"]["id"].as_str().unwrap().to_string();
    fake.fail_list_after_share_apply
        .store(true, Ordering::SeqCst);
    let (status, body) = call(
        state.clone(),
        "DELETE",
        "/api/folders/Documents?confirm=Documents",
        None,
    )
    .await;
    assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR, "{body}");
    assert_eq!(body["failedStep"], "destroy");
    let not_restored = body["notRestored"].as_array().unwrap();
    assert_eq!(not_restored.len(), 2, "{body}");
    for entry in not_restored {
        assert!(
            entry["error"]
                .as_str()
                .unwrap()
                .contains("could not verify the dataset generation"),
            "{body}"
        );
    }
    assert!(body["error"]
        .as_str()
        .unwrap()
        .contains("could not verify the dataset generation"));
    assert!(not_restored
        .iter()
        .any(|e| e["kind"] == "schedule" && e["name"] == schedule_id));
    assert!(state.shares.lock().unwrap().get("Documents").is_err());
    assert!(state.storage_schedules.get(&schedule_id).is_none());
    assert!(has_dataset(&fake, "tank/Documents"));
    let records = audit_records(&state);
    let rollback = records
        .iter()
        .find(|r| r["action"]["name"] == "folders.rollback.failed")
        .unwrap_or_else(|| panic!("incomplete restore must be audited: {records:?}"));
    let audited = rollback["action"]["params"]["notRestored"]
        .as_array()
        .unwrap();
    assert!(audited.iter().all(|e| e["error"]
        .as_str()
        .unwrap()
        .contains("could not verify the dataset generation")));
}
