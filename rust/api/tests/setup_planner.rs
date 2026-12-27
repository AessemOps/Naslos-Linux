//! FR-SETUP contract tests: the read-only storage planner, consent-token
//! binding and expiry, existing-pool binding, erase consent by serial, the
//! empty-node and start-fresh existing pool guards, TOCTOU revalidation after
//! drive checks and before every step, optional SMART drive checks, import,
//! audit fail-closed, job history and RBAC on both routes.

use axum::body::Body;
use axum::extract::{Path, Query};
use axum::http::{Request, StatusCode};
use axum::routing::get;
use axum::{Json, Router};
use http_body_util::BodyExt;
use naslos_api::agent::Client as AgentClient;
use naslos_api::audit::AuditQuery;
use naslos_api::datasets::ManagedDataset;
use naslos_api::server::build_router;
use naslos_api::state::AppState;
use naslos_api::talos::{Disk, TalosClient};
use serde_json::{json, Value};
use std::collections::{HashMap, VecDeque};
use std::net::SocketAddr;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tower::ServiceExt;

const SECRET: &str = "test-proxy-secret";
const TB: u64 = 1_000_000_000_000;

type TalosMutation = (Arc<TalosClient>, Vec<Disk>, HashMap<String, Vec<String>>);

#[derive(Default)]
struct MockState {
    pools: Mutex<Value>,
    pool_list_queries: Mutex<Vec<Option<String>>>,
    fail_strict: Mutex<bool>,
    importable: Mutex<Value>,
    creates: Mutex<Vec<Value>>,
    deletes: Mutex<Vec<String>>,
    imports: Mutex<Vec<Value>>,
    selftest_start: Mutex<Value>,
    /// Response to a self-test log read before the test starts.
    selftest_log: Mutex<Value>,
    /// Response after a start (defaults to `selftest_log` when unset).
    selftest_post_log: Mutex<Option<Value>>,
    /// Optional finite sequence of log responses after the first in-progress
    /// poll; the last entry repeats when one remains.
    selftest_log_sequence: Mutex<VecDeque<Value>>,
    /// Per-device (started, polls-after-start).
    selftest_devices: Mutex<HashMap<String, (bool, u32)>>,
    selftest_gets: Mutex<usize>,
    on_selftest_start: Mutex<Option<TalosMutation>>,
    on_selftest_start_pools: Mutex<Option<Value>>,
    on_delete: Mutex<HashMap<String, TalosMutation>>,
    on_create: Mutex<HashMap<String, TalosMutation>>,
}

impl MockState {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            pools: Mutex::new(json!([])),
            pool_list_queries: Mutex::new(Vec::new()),
            fail_strict: Mutex::new(false),
            importable: Mutex::new(json!([])),
            creates: Mutex::new(Vec::new()),
            deletes: Mutex::new(Vec::new()),
            imports: Mutex::new(Vec::new()),
            selftest_start: Mutex::new(json!({ "started": false, "message": "not configured" })),
            selftest_log: Mutex::new(
                json!({ "available": true, "inProgress": false, "entries": [] }),
            ),
            selftest_post_log: Mutex::new(None),
            selftest_log_sequence: Mutex::new(VecDeque::new()),
            selftest_devices: Mutex::new(HashMap::new()),
            selftest_gets: Mutex::new(0),
            on_selftest_start: Mutex::new(None),
            on_selftest_start_pools: Mutex::new(None),
            on_delete: Mutex::new(HashMap::new()),
            on_create: Mutex::new(HashMap::new()),
        })
    }
}

async fn spawn_agent(state: Arc<MockState>) -> String {
    let app = Router::new()
        .route(
            "/api/v1/pools",
            get({
                let state = state.clone();
                move |Query(query): Query<HashMap<String, String>>| {
                    let state = state.clone();
                    async move {
                        let strict = query.get("strict").cloned();
                        state.pool_list_queries.lock().unwrap().push(strict.clone());
                        if strict.as_deref() == Some("true") && *state.fail_strict.lock().unwrap() {
                            return (
                                StatusCode::INTERNAL_SERVER_ERROR,
                                Json(json!({ "error": "strict status failed" })),
                            );
                        }
                        (StatusCode::OK, Json(state.pools.lock().unwrap().clone()))
                    }
                }
            })
            .post({
                let state = state.clone();
                move |body: Body| {
                    let state = state.clone();
                    async move {
                        let bytes = body.collect().await.unwrap().to_bytes();
                        let req: Value = serde_json::from_slice(&bytes).unwrap_or(json!({}));
                        state.creates.lock().unwrap().push(req.clone());
                        let name = req["name"].as_str().unwrap_or("tank").to_string();
                        let disks = req["disks"].clone();
                        let topology = req["topology"].as_str().unwrap_or("single").to_string();
                        {
                            let mut pools = state.pools.lock().unwrap();
                            let mut list = pools.as_array().cloned().unwrap_or_default();
                            list.push(json!({
                                "name": name,
                                "size": "4T",
                                "alloc": "0",
                                "free": "4T",
                                "health": "ONLINE",
                                "topology": topology,
                                "disks": disks,
                            }));
                            *pools = Value::Array(list);
                        }
                        let mutation = state.on_create.lock().unwrap().remove(&name);
                        if let Some((talos, disks, signatures)) = mutation {
                            talos.set_test_discovery(disks, signatures);
                        }
                        (
                            StatusCode::CREATED,
                            Json(json!({
                                "status": "pool created",
                                "name": name,
                                "partial": false,
                                "warnings": [],
                                "repair": [],
                            })),
                        )
                    }
                }
            }),
        )
        .route(
            "/api/v1/pools/import",
            get({
                let state = state.clone();
                move || {
                    let state = state.clone();
                    async move { Json(state.importable.lock().unwrap().clone()) }
                }
            })
            .post({
                let state = state.clone();
                move |body: Body| {
                    let state = state.clone();
                    async move {
                        let bytes = body.collect().await.unwrap().to_bytes();
                        let req: Value = serde_json::from_slice(&bytes).unwrap_or(json!({}));
                        state.imports.lock().unwrap().push(req.clone());
                        let name = req["name"].as_str().unwrap_or("old").to_string();
                        {
                            let mut importable = state.importable.lock().unwrap();
                            let mut list = importable.as_array().cloned().unwrap_or_default();
                            let removed: Vec<Value> = list
                                .iter()
                                .filter(|p| p["name"].as_str() == Some(name.as_str()))
                                .cloned()
                                .collect();
                            list.retain(|p| p["name"].as_str() != Some(name.as_str()));
                            *importable = Value::Array(list);
                            let mut pools = state.pools.lock().unwrap();
                            let mut pools_list = pools.as_array().cloned().unwrap_or_default();
                            for entry in removed {
                                // The real agent's active-pool shape carries
                                // the list columns and the parsed topology.
                                pools_list.push(json!({
                                    "name": entry["name"],
                                    "size": "4T",
                                    "alloc": "0",
                                    "free": "4T",
                                    "health": "ONLINE",
                                    "topology": entry["topology"],
                                    "disks": entry["disks"],
                                }));
                            }
                            *pools = Value::Array(pools_list);
                        }
                        (StatusCode::OK, Json(json!({ "status": "pool imported" })))
                    }
                }
            }),
        )
        .route(
            "/api/v1/pools/{pool}",
            get({
                let state = state.clone();
                move |Path(pool): Path<String>| {
                    let state = state.clone();
                    async move {
                        let _ = state;
                        Json(json!({
                            "name": pool,
                            "state": "ONLINE",
                            "scan": "",
                            "errors": "",
                            "config": [],
                            "ioStats": {},
                        }))
                    }
                }
            })
            .delete({
                let state = state.clone();
                move |Path(pool): Path<String>| {
                    let state = state.clone();
                    async move {
                        state.deletes.lock().unwrap().push(pool.clone());
                        let mutation = state.on_delete.lock().unwrap().remove(&pool);
                        {
                            let mut pools = state.pools.lock().unwrap();
                            let mut list = pools.as_array().cloned().unwrap_or_default();
                            list.retain(|p| p["name"].as_str() != Some(pool.as_str()));
                            *pools = Value::Array(list);
                        }
                        if let Some((talos, disks, signatures)) = mutation {
                            talos.set_test_discovery(disks, signatures);
                        }
                        (StatusCode::OK, Json(json!({ "status": "pool destroyed" })))
                    }
                }
            }),
        )
        .route(
            "/api/v1/disks/health",
            get(|| async { Json(json!({ "smartctlAvailable": false, "error": "", "disks": [] })) }),
        )
        .route(
            "/api/v1/disks/selftest",
            get({
                let state = state.clone();
                move |Query(query): Query<HashMap<String, String>>| {
                    let state = state.clone();
                    async move {
                        *state.selftest_gets.lock().unwrap() += 1;
                        let device = query.get("device").cloned().unwrap_or_default();
                        let phase = {
                            let mut devices = state.selftest_devices.lock().unwrap();
                            let entry = devices.entry(device).or_insert((false, 0));
                            if !entry.0 {
                                0
                            } else if entry.1 == 0 {
                                entry.1 = 1;
                                1
                            } else {
                                2
                            }
                        };
                        if phase == 0 {
                            return (
                                StatusCode::OK,
                                Json(state.selftest_log.lock().unwrap().clone()),
                            );
                        }
                        if phase == 1 {
                            let mut base = state
                                .selftest_post_log
                                .lock()
                                .unwrap()
                                .clone()
                                .unwrap_or_else(|| state.selftest_log.lock().unwrap().clone());
                            if let Some(object) = base.as_object_mut() {
                                object.insert("inProgress".to_string(), json!(true));
                            }
                            return (StatusCode::OK, Json(base));
                        }
                        {
                            let mut sequence = state.selftest_log_sequence.lock().unwrap();
                            if !sequence.is_empty() {
                                let next = if sequence.len() > 1 {
                                    sequence.pop_front().unwrap()
                                } else {
                                    sequence.front().unwrap().clone()
                                };
                                return (StatusCode::OK, Json(next));
                            }
                        }
                        let response = state
                            .selftest_post_log
                            .lock()
                            .unwrap()
                            .clone()
                            .unwrap_or_else(|| state.selftest_log.lock().unwrap().clone());
                        (StatusCode::OK, Json(response))
                    }
                }
            })
            .post({
                let state = state.clone();
                move |body: Body| {
                    let state = state.clone();
                    async move {
                        let bytes = body.collect().await.unwrap().to_bytes();
                        let req: Value = serde_json::from_slice(&bytes).unwrap_or(json!({}));
                        let device = req["device"].as_str().unwrap_or("").to_string();
                        state
                            .selftest_devices
                            .lock()
                            .unwrap()
                            .insert(device, (true, 0));
                        if let Some(pools) = state.on_selftest_start_pools.lock().unwrap().take() {
                            *state.pools.lock().unwrap() = pools;
                        }
                        if let Some((talos, disks, signatures)) =
                            state.on_selftest_start.lock().unwrap().take()
                        {
                            talos.set_test_discovery(disks, signatures);
                        }
                        (
                            StatusCode::OK,
                            Json(state.selftest_start.lock().unwrap().clone()),
                        )
                    }
                }
            }),
        )
        .route(
            "/api/v1/datasets/{*rest}",
            get(|| async { Json(json!([])) }),
        );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });
    format!("http://{addr}")
}

fn disk(device: &str, size: u64, serial: &str, kind: &str) -> Disk {
    Disk {
        device_name: device.to_string(),
        size,
        system_disk: false,
        model: "Test Disk".to_string(),
        serial: serial.to_string(),
        bus_path: String::new(),
        disk_type: kind.to_string(),
        rotational: kind == "HDD",
        cdrom: false,
    }
}

fn system_disk() -> Disk {
    Disk {
        device_name: "/dev/sda".to_string(),
        size: TB,
        system_disk: true,
        model: "System".to_string(),
        serial: "SYS".to_string(),
        bus_path: String::new(),
        disk_type: "SSD".to_string(),
        rotational: false,
        cdrom: false,
    }
}

fn hdd_pair() -> (Vec<Disk>, HashMap<String, Vec<String>>) {
    (
        vec![
            system_disk(),
            disk("/dev/sdb", 4 * TB, "H1", "HDD"),
            disk("/dev/sdc", 4 * TB, "H2", "HDD"),
        ],
        HashMap::new(),
    )
}

fn make_talos(disks: Vec<Disk>, signatures: HashMap<String, Vec<String>>) -> Arc<TalosClient> {
    Arc::new(TalosClient::for_test_discovery(disks, signatures))
}

fn make_state(agent_base: &str, talos: Arc<TalosClient>) -> Arc<AppState> {
    let mut state = AppState::for_test(SECRET);
    state.talos = Some(talos);
    state.agent = Some(Arc::new(AgentClient::new(agent_base, "token", "").unwrap()));
    Arc::new(state)
}

async fn call_as(
    state: Arc<AppState>,
    method: &str,
    uri: &str,
    body: Option<Value>,
    groups: &str,
) -> (StatusCode, Value) {
    let mut builder = Request::builder()
        .method(method)
        .uri(uri)
        .header("X-Naslos-Proxy-Secret", SECRET)
        .header("Remote-User", "admin")
        .header("Remote-Groups", groups);
    let req = match body {
        Some(value) => {
            builder = builder.header("content-type", "application/json");
            builder.body(Body::from(value.to_string())).unwrap()
        }
        None => builder.body(Body::empty()).unwrap(),
    };
    let mut req = req;
    req.extensions_mut()
        .insert(axum::extract::ConnectInfo(SocketAddr::from((
            [127, 0, 0, 1],
            40000,
        ))));
    let resp = build_router(state).oneshot(req).await.unwrap();
    let status = resp.status();
    let bytes = resp.into_body().collect().await.unwrap().to_bytes();
    (
        status,
        serde_json::from_slice(&bytes).unwrap_or(Value::Null),
    )
}

async fn call(
    state: Arc<AppState>,
    method: &str,
    uri: &str,
    body: Option<Value>,
) -> (StatusCode, Value) {
    call_as(state, method, uri, body, "naslos_admins").await
}

async fn plan_body(state: &Arc<AppState>, start_fresh: bool) -> Value {
    let (status, body) = call(
        state.clone(),
        "POST",
        "/api/setup/plan",
        Some(json!({ "startFresh": start_fresh })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    body
}

async fn plan_token(state: &Arc<AppState>, plan: &str, start_fresh: bool) -> (Value, String) {
    let body = plan_body(state, start_fresh).await;
    let token = body["plans"][plan]["consentToken"]
        .as_str()
        .unwrap()
        .to_string();
    (body, token)
}

async fn apply_create(
    state: &Arc<AppState>,
    plan: &str,
    token: &str,
    extra: Value,
) -> (StatusCode, Value) {
    let mut body = json!({
        "action": "create",
        "plan": plan,
        "poolName": "tank",
        "consentToken": token,
    });
    if let (Some(target), Some(source)) = (body.as_object_mut(), extra.as_object()) {
        for (key, value) in source {
            target.insert(key.clone(), value.clone());
        }
    }
    call(state.clone(), "POST", "/api/setup/apply", Some(body)).await
}

async fn wait_job(state: &Arc<AppState>, id: &str) -> Value {
    let mut last = Value::Null;
    for _ in 0..800 {
        let (status, body) =
            call(state.clone(), "GET", &format!("/api/setup/jobs/{id}"), None).await;
        assert_eq!(status, StatusCode::OK);
        if body["state"] != "running" {
            return body;
        }
        last = body;
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    panic!("setup job did not finish: {last}");
}

/// Serializes tests that change the process-wide drive-check env vars.
static DRIVE_ENV_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

async fn drive_env(timeout: &str, poll: &str) -> tokio::sync::MutexGuard<'static, ()> {
    let guard = DRIVE_ENV_LOCK.lock().await;
    std::env::set_var("SETUP_DRIVE_CHECK_TIMEOUT_SECONDS", timeout);
    std::env::set_var("SETUP_DRIVE_CHECK_POLL_SECONDS", poll);
    guard
}

fn clear_drive_env() {
    std::env::remove_var("SETUP_DRIVE_CHECK_TIMEOUT_SECONDS");
    std::env::remove_var("SETUP_DRIVE_CHECK_POLL_SECONDS");
}

#[tokio::test]
async fn plan_groups_kinds_and_sizes_and_lists_importable_contents() {
    let mock = MockState::new();
    *mock.importable.lock().unwrap() = json!([
        { "name": "oldpool", "state": "ONLINE", "topology": "mirror", "disks": ["/dev/sdf"] }
    ]);
    let base = spawn_agent(mock.clone()).await;
    let mut disks = vec![
        system_disk(),
        disk("/dev/sdb", 4 * TB, "H1", "HDD"),
        disk("/dev/sdc", 4 * TB, "H2", "HDD"),
        disk("/dev/sdd", 4 * TB, "H3", "HDD"),
        disk("/dev/sde", 2 * TB, "S1", "SSD"),
        disk("/dev/sdf", 2 * TB, "OLD1", "HDD"),
    ];
    disks[4].model = "NVMe".to_string();
    let talos = make_talos(disks, HashMap::new());
    let mut state = AppState::for_test(SECRET);
    state.talos = Some(talos);
    state.agent = Some(Arc::new(AgentClient::new(&base, "token", "").unwrap()));
    state
        .datasets_registry
        .add(ManagedDataset {
            name: "media".to_string(),
            host_path: "/var/mnt/oldpool/media".to_string(),
            shared: false,
            warning_acknowledged: false,
            created_at: None,
            attached_to: Vec::new(),
        })
        .unwrap();
    let state = Arc::new(state);

    let (status, body) = call(state.clone(), "POST", "/api/setup/plan", Some(json!({}))).await;
    assert_eq!(status, StatusCode::OK, "{body}");

    // HDDs (three similar 4 TB) and the single SSD (2 TB) never mix; the
    // importable pool's disk is unassigned.
    let groups = body["groups"].as_array().unwrap();
    assert_eq!(groups.len(), 2, "{groups:?}");
    assert_eq!(groups[0]["kind"], "HDD");
    assert_eq!(groups[0]["disks"].as_array().unwrap().len(), 3);
    assert_eq!(groups[1]["kind"], "SSD");
    assert_eq!(groups[1]["disks"].as_array().unwrap().len(), 1);

    let balanced = &body["plans"]["balanced"];
    assert_eq!(balanced["pools"][0]["topology"], "raidz1");
    assert_eq!(balanced["pools"][0]["usableBytes"], 8 * TB);
    assert_eq!(balanced["pools"][0]["toleratedFailures"], 1);
    assert_eq!(balanced["pools"][1]["topology"], "single");
    assert_eq!(balanced["pools"][1]["usableBytes"], 2 * TB);
    assert_eq!(balanced["pools"][1]["toleratedFailures"], 0);
    assert!(balanced["warnings"]
        .as_array()
        .unwrap()
        .iter()
        .any(|w| w["code"] == "single_disk"));
    assert!(balanced["consentToken"].as_str().is_some());
    assert!(body["plans"]["most-space"]["consentToken"]
        .as_str()
        .is_some());
    assert!(body["plans"]["most-protection"]["consentToken"]
        .as_str()
        .is_some());

    let space = &body["plans"]["most-space"];
    assert_eq!(space["pools"][0]["topology"], "single");
    assert_eq!(space["pools"][0]["usableBytes"], 12 * TB);
    assert_eq!(space["pools"][0]["toleratedFailures"], 0);

    let protection = &body["plans"]["most-protection"];
    assert_eq!(protection["pools"][0]["topology"], "mirror");
    assert_eq!(protection["pools"][0]["usableBytes"], 4 * TB);
    assert_eq!(protection["pools"][0]["toleratedFailures"], 2);

    let unassigned = body["unassigned"].as_array().unwrap();
    assert!(unassigned.iter().any(
        |u| u["device"] == "/dev/sda" && u["reason"].as_str().unwrap().contains("system disk")
    ));
    assert!(unassigned
        .iter()
        .any(|u| u["device"] == "/dev/sdf"
            && u["reason"].as_str().unwrap().contains("importable pool")));
    assert!(body["warnings"]
        .as_array()
        .unwrap()
        .iter()
        .any(|w| w["code"] == "mixed_kinds"));

    let importable = &body["importablePools"][0];
    assert_eq!(importable["name"], "oldpool");
    assert_eq!(importable["state"], "ONLINE");
    assert_eq!(importable["diskDetails"][0]["serial"], "OLD1");
    assert!(importable["consentToken"].as_str().is_some());
    assert_eq!(importable["contents"]["datasets"][0], "media");
    assert!(importable["contents"]["shares"].is_array());
    assert!(importable["contents"]["apps"].is_array());
    assert!(importable["contents"]["vms"].is_array());
}

#[tokio::test]
async fn apply_create_runs_the_job_with_step_progress_and_uses_the_create_path() {
    let mock = MockState::new();
    let base = spawn_agent(mock.clone()).await;
    let (disks, signatures) = hdd_pair();
    let talos = make_talos(disks, signatures);
    let state = make_state(&base, talos);
    let (_, token) = plan_token(&state, "balanced", false).await;

    let (status, accepted) = apply_create(&state, "balanced", &token, json!({})).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{accepted}");
    let job_id = accepted["jobId"].as_str().unwrap();
    let job = wait_job(&state, job_id).await;
    assert_eq!(job["state"], "succeeded", "{job}");
    assert_eq!(job["action"], "create");
    assert_eq!(job["poolNames"][0], "tank");
    assert_eq!(job["progress"]["completed"], job["progress"]["total"]);
    let step_ids: Vec<&str> = job["steps"]
        .as_array()
        .unwrap()
        .iter()
        .map(|s| s["id"].as_str().unwrap())
        .collect();
    assert_eq!(step_ids, vec!["preflight", "create-pool:tank"]);
    assert!(job["steps"]
        .as_array()
        .unwrap()
        .iter()
        .all(|s| s["state"] == "succeeded"));

    let creates = mock.creates.lock().unwrap().clone();
    assert_eq!(creates.len(), 1);
    assert_eq!(creates[0]["name"], "tank");
    assert_eq!(creates[0]["topology"], "mirror");
    assert_eq!(creates[0]["disks"], json!(["/dev/sdb", "/dev/sdc"]));
    let (status, jobs) = call(state.clone(), "GET", "/api/setup/jobs", None).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(jobs["jobs"][0]["id"], job_id);
}

#[tokio::test]
async fn apply_refuses_a_changed_plan_serial_or_tampered_token() {
    let mock = MockState::new();
    let base = spawn_agent(mock.clone()).await;
    let (disks, signatures) = hdd_pair();
    let talos = make_talos(disks, signatures);
    let state = make_state(&base, talos.clone());
    let (_, balanced) = plan_token(&state, "balanced", false).await;

    // Plan change: a balanced token cannot apply most-space.
    let (status, body) = apply_create(&state, "most-space", &balanced, json!({})).await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");

    // Tamper: a flipped token character is a 400.
    let mut tampered = balanced.clone();
    let last = tampered.pop().unwrap();
    tampered.push(if last == 'A' { 'B' } else { 'A' });
    let (status, body) = apply_create(&state, "balanced", &tampered, json!({})).await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    assert!(body["error"].as_str().unwrap().contains("token"));
    assert_eq!(body["code"], "consent_token_stale");

    // Serial change between plan and apply aborts with 409.
    talos.set_test_discovery(
        vec![
            system_disk(),
            disk("/dev/sdb", 4 * TB, "CHANGED", "HDD"),
            disk("/dev/sdc", 4 * TB, "H2", "HDD"),
        ],
        HashMap::new(),
    );
    let (status, body) = apply_create(&state, "balanced", &balanced, json!({})).await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    let error = body["error"].as_str().unwrap();
    assert!(error.contains("serial changed"), "{error}");

    // A new disk appearing after planning also aborts (the exact plan changed).
    talos.set_test_discovery(
        vec![
            system_disk(),
            disk("/dev/sdb", 4 * TB, "H1", "HDD"),
            disk("/dev/sdc", 4 * TB, "H2", "HDD"),
            disk("/dev/sdd", 4 * TB, "H3", "HDD"),
        ],
        HashMap::new(),
    );
    let (status, body) = apply_create(&state, "balanced", &balanced, json!({})).await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    assert!(mock.creates.lock().unwrap().is_empty());
}

#[tokio::test]
async fn erase_consent_must_name_the_data_disk_by_serial() {
    let mock = MockState::new();
    let base = spawn_agent(mock.clone()).await;
    let mut signatures = HashMap::new();
    signatures.insert("/dev/sdb".to_string(), vec!["ext4".to_string()]);
    let talos = make_talos(
        vec![
            system_disk(),
            disk("/dev/sdb", 4 * TB, "SER-DATA", "HDD"),
            disk("/dev/sdc", 4 * TB, "SER-CLEAN", "HDD"),
        ],
        signatures,
    );
    let state = make_state(&base, talos);
    let (plan, token) = plan_token(&state, "balanced", false).await;
    assert!(plan["warnings"]
        .as_array()
        .unwrap()
        .iter()
        .any(|w| w["code"] == "erase_required"));

    // Refused while the consent does not name the data disk's serial.
    let (status, body) = apply_create(&state, "balanced", &token, json!({})).await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    let error = body["error"].as_str().unwrap();
    assert!(error.contains("SER-DATA"), "{error}");

    // A device path is not a serial and does not satisfy the consent.
    let (status, _) = apply_create(
        &state,
        "balanced",
        &token,
        json!({ "eraseConsent": ["/dev/sdb"] }),
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT);

    // Naming the serial explicitly accepts the erase and the job runs.
    let (status, accepted) = apply_create(
        &state,
        "balanced",
        &token,
        json!({ "eraseConsent": ["SER-DATA"] }),
    )
    .await;
    assert_eq!(status, StatusCode::ACCEPTED, "{accepted}");
    let job = wait_job(&state, accepted["jobId"].as_str().unwrap()).await;
    assert_eq!(job["state"], "succeeded", "{job}");
    assert_eq!(mock.creates.lock().unwrap().len(), 1);
}

#[tokio::test]
async fn existing_pools_block_create_until_start_fresh_with_typed_confirmation() {
    let mock = MockState::new();
    *mock.pools.lock().unwrap() = json!([
        {
            "name": "Data",
            "size": "4T",
            "alloc": "0",
            "free": "4T",
            "health": "ONLINE",
            "topology": "mirror",
            "disks": ["/dev/sdb", "/dev/sdc"],
        }
    ]);
    let base = spawn_agent(mock.clone()).await;
    // Active pool members can still report a ZFS signature; start-fresh must
    // require erase consent for their serials and allow the create guard to
    // wipe the labels after destroying the pool.
    let mut signatures = HashMap::new();
    signatures.insert("/dev/sdb".to_string(), vec!["zfs_member".to_string()]);
    signatures.insert("/dev/sdc".to_string(), vec!["zfs_member".to_string()]);
    let talos = make_talos(
        vec![
            system_disk(),
            disk("/dev/sdb", 4 * TB, "H1", "HDD"),
            disk("/dev/sdc", 4 * TB, "H2", "HDD"),
            disk("/dev/sdd", 4 * TB, "H3", "HDD"),
            disk("/dev/sde", 4 * TB, "H4", "HDD"),
        ],
        signatures,
    );
    let state = make_state(&base, talos);

    // Normal plan uses only the free disks (D11), and apply refuses with 409
    // while a pool exists.
    let (plan, normal_token) = plan_token(&state, "balanced", false).await;
    assert_eq!(plan["existingPoolsPresent"], true);
    assert_eq!(plan["canCreate"], false);
    assert_eq!(plan["existingPools"][0]["name"], "Data");
    assert_eq!(
        plan["plans"]["balanced"]["pools"][0]["disks"][0]["device"],
        "/dev/sdd"
    );
    let (status, body) = apply_create(&state, "balanced", &normal_token, json!({})).await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    assert!(body["error"].as_str().unwrap().contains("already exists"));
    assert!(mock.deletes.lock().unwrap().is_empty());

    // Start fresh is a separate plan bound into the token, reusing the active
    // pool's disks after the existing pool is destroyed.
    let (fresh, fresh_token) = plan_token(&state, "balanced", true).await;
    assert_eq!(fresh["canCreate"], true);
    // Without startFresh the token cannot be replayed as a normal create.
    let (status, _) = apply_create(&state, "balanced", &fresh_token, json!({})).await;
    assert_eq!(status, StatusCode::CONFLICT);

    // Start fresh without the exact typed confirmation is refused.
    for confirm in [
        json!(null),
        json!(""),
        json!("Start fresh"),
        json!(" start fresh "),
    ] {
        let extra = match confirm {
            Value::Null => json!({ "startFresh": true }),
            other => json!({ "startFresh": true, "confirm": other }),
        };
        let (status, body) = apply_create(&state, "balanced", &fresh_token, extra).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
        assert!(mock.deletes.lock().unwrap().is_empty());
    }

    // The destroyed pool's labelled disks need their serials in eraseConsent.
    let (status, body) = apply_create(
        &state,
        "balanced",
        &fresh_token,
        json!({ "startFresh": true, "confirm": "start fresh" }),
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");

    let (status, accepted) = apply_create(
        &state,
        "balanced",
        &fresh_token,
        json!({
            "startFresh": true,
            "confirm": "start fresh",
            "eraseConsent": ["H1", "H2"],
        }),
    )
    .await;
    assert_eq!(status, StatusCode::ACCEPTED, "{accepted}");
    let job = wait_job(&state, accepted["jobId"].as_str().unwrap()).await;
    assert_eq!(job["state"], "succeeded", "{job}");
    let step_ids: Vec<&str> = job["steps"]
        .as_array()
        .unwrap()
        .iter()
        .map(|s| s["id"].as_str().unwrap())
        .collect();
    assert_eq!(
        step_ids,
        vec!["preflight", "destroy-existing", "create-pool:tank"]
    );
    assert_eq!(mock.deletes.lock().unwrap().as_slice(), ["Data"]);
    let creates = mock.creates.lock().unwrap();
    assert_eq!(creates.len(), 1);
    assert_eq!(creates[0]["topology"], "raidz1");
    assert_eq!(creates[0]["disks"].as_array().unwrap().len(), 4);
}

#[tokio::test]
async fn start_fresh_confirmation_is_required_even_with_no_existing_pools() {
    let mock = MockState::new();
    let base = spawn_agent(mock.clone()).await;
    let (disks, signatures) = hdd_pair();
    let talos = make_talos(disks, signatures);
    let state = make_state(&base, talos);
    let (_, token) = plan_token(&state, "balanced", true).await;

    for extra in [
        json!({ "startFresh": true }),
        json!({ "startFresh": true, "confirm": "" }),
        json!({ "startFresh": true, "confirm": "start fresh " }),
        json!({ "startFresh": true, "confirm": "START FRESH" }),
    ] {
        let (status, body) = apply_create(&state, "balanced", &token, extra).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
        assert!(mock.creates.lock().unwrap().is_empty());
    }

    let (status, accepted) = apply_create(
        &state,
        "balanced",
        &token,
        json!({ "startFresh": true, "confirm": "start fresh" }),
    )
    .await;
    assert_eq!(status, StatusCode::ACCEPTED, "{accepted}");
    let job = wait_job(&state, accepted["jobId"].as_str().unwrap()).await;
    assert_eq!(job["state"], "succeeded", "{job}");
    let step_ids: Vec<&str> = job["steps"]
        .as_array()
        .unwrap()
        .iter()
        .map(|s| s["id"].as_str().unwrap())
        .collect();
    assert_eq!(step_ids, vec!["preflight", "create-pool:tank"]);
    assert_eq!(mock.creates.lock().unwrap().len(), 1);
}

#[tokio::test]
async fn start_fresh_token_is_409_when_a_pool_appeared_after_planning() {
    let mock = MockState::new();
    let base = spawn_agent(mock.clone()).await;
    let (disks, signatures) = hdd_pair();
    let talos = make_talos(disks, signatures);
    let state = make_state(&base, talos);
    let (_, token) = plan_token(&state, "balanced", true).await;

    // An unbound pool appears before apply; it is NOT in the start-fresh
    // token, so the token is refused and nothing is destroyed.
    *mock.pools.lock().unwrap() = json!([
        {
            "name": "Precious",
            "size": "4T",
            "alloc": "0",
            "free": "4T",
            "health": "ONLINE",
            "topology": "mirror",
            "disks": ["/dev/sdb", "/dev/sdc"],
        }
    ]);
    let (status, body) = apply_create(
        &state,
        "balanced",
        &token,
        json!({ "startFresh": true, "confirm": "start fresh" }),
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    assert!(body["error"].as_str().unwrap().contains("existing pools"));
    assert!(mock.deletes.lock().unwrap().is_empty());
}

#[tokio::test]
async fn start_fresh_requires_erase_consent_for_in_pool_disks_even_without_signatures() {
    let mock = MockState::new();
    *mock.pools.lock().unwrap() = json!([
        {
            "name": "Data",
            "size": "4T",
            "alloc": "0",
            "free": "4T",
            "health": "ONLINE",
            "topology": "mirror",
            "disks": ["/dev/sdb", "/dev/sdc"],
        }
    ]);
    let base = spawn_agent(mock.clone()).await;
    let (disks, signatures) = hdd_pair();
    let talos = make_talos(disks, signatures);
    let state = make_state(&base, talos);
    let (_, token) = plan_token(&state, "balanced", true).await;
    let (status, body) = apply_create(
        &state,
        "balanced",
        &token,
        json!({ "startFresh": true, "confirm": "start fresh" }),
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    let error = body["error"].as_str().unwrap();
    assert!(error.contains("H1") || error.contains("H2"), "{error}");
    assert!(mock.deletes.lock().unwrap().is_empty());

    let (status, accepted) = apply_create(
        &state,
        "balanced",
        &token,
        json!({
            "startFresh": true,
            "confirm": "start fresh",
            "eraseConsent": ["H1", "H2"],
        }),
    )
    .await;
    assert_eq!(status, StatusCode::ACCEPTED, "{accepted}");
    let job = wait_job(&state, accepted["jobId"].as_str().unwrap()).await;
    assert_eq!(job["state"], "succeeded", "{job}");
}

#[tokio::test]
async fn start_fresh_refuses_a_free_consented_disk_that_gains_a_zfs_label() {
    let mock = MockState::new();
    *mock.pools.lock().unwrap() = json!([
        {
            "name": "Data",
            "size": "4T",
            "alloc": "0",
            "free": "4T",
            "health": "ONLINE",
            "topology": "mirror",
            "disks": ["/dev/sdb", "/dev/sdc"],
        }
    ]);
    let base = spawn_agent(mock.clone()).await;
    let mut signatures = HashMap::new();
    signatures.insert("/dev/sdd".to_string(), vec!["ext4".to_string()]);
    let talos = make_talos(
        vec![
            system_disk(),
            disk("/dev/sdb", 4 * TB, "H1", "HDD"),
            disk("/dev/sdc", 4 * TB, "H2", "HDD"),
            disk("/dev/sdd", 4 * TB, "E1", "HDD"),
            disk("/dev/sde", 4 * TB, "H4", "HDD"),
        ],
        signatures,
    );
    // When Data is destroyed, the free ext4 disk also shows a ZFS label.
    let mut after = HashMap::new();
    after.insert("/dev/sdb".to_string(), vec!["zfs_member".to_string()]);
    after.insert("/dev/sdc".to_string(), vec!["zfs_member".to_string()]);
    after.insert("/dev/sdd".to_string(), vec!["zfs_member".to_string()]);
    mock.on_delete.lock().unwrap().insert(
        "Data".to_string(),
        (
            talos.clone(),
            vec![
                system_disk(),
                disk("/dev/sdb", 4 * TB, "H1", "HDD"),
                disk("/dev/sdc", 4 * TB, "H2", "HDD"),
                disk("/dev/sdd", 4 * TB, "E1", "HDD"),
                disk("/dev/sde", 4 * TB, "H4", "HDD"),
            ],
            after,
        ),
    );
    let state = make_state(&base, talos);
    let (_, token) = plan_token(&state, "balanced", true).await;
    let (status, accepted) = apply_create(
        &state,
        "balanced",
        &token,
        json!({
            "startFresh": true,
            "confirm": "start fresh",
            "eraseConsent": ["H1", "H2", "E1"],
        }),
    )
    .await;
    assert_eq!(status, StatusCode::ACCEPTED, "{accepted}");
    let job = wait_job(&state, accepted["jobId"].as_str().unwrap()).await;
    assert_eq!(job["state"], "failed", "{job}");
    let error = job["error"].as_str().unwrap();
    assert!(
        error.contains("/dev/sdd") || error.contains("ZFS"),
        "{error}"
    );
    assert!(mock.creates.lock().unwrap().is_empty());
}

#[tokio::test]
async fn import_is_allowed_while_a_pool_exists_and_uses_the_import_path() {
    let mock = MockState::new();
    *mock.pools.lock().unwrap() = json!([
        {
            "name": "Data",
            "size": "4T",
            "alloc": "0",
            "free": "4T",
            "health": "ONLINE",
            "topology": "mirror",
            "disks": ["/dev/sdb", "/dev/sdc"],
        }
    ]);
    *mock.importable.lock().unwrap() = json!([
        {
            "name": "oldpool",
            "state": "ONLINE",
            "topology": "mirror",
            "disks": ["/dev/sdf"],
        }
    ]);
    let base = spawn_agent(mock.clone()).await;
    let talos = make_talos(
        vec![
            system_disk(),
            disk("/dev/sdb", 4 * TB, "H1", "HDD"),
            disk("/dev/sdc", 4 * TB, "H2", "HDD"),
            disk("/dev/sdf", 2 * TB, "OLD1", "HDD"),
        ],
        HashMap::new(),
    );
    let state = make_state(&base, talos);
    let plan = plan_body(&state, false).await;
    let token = plan["importablePools"][0]["consentToken"]
        .as_str()
        .unwrap()
        .to_string();

    let (status, accepted) = call(
        state.clone(),
        "POST",
        "/api/setup/apply",
        Some(json!({
            "action": "import",
            "importPools": [{ "name": "oldpool", "consentToken": token }],
        })),
    )
    .await;
    assert_eq!(status, StatusCode::ACCEPTED, "{accepted}");
    let job = wait_job(&state, accepted["jobId"].as_str().unwrap()).await;
    assert_eq!(job["state"], "succeeded", "{job}");
    assert_eq!(job["action"], "import");
    assert_eq!(job["poolNames"][0], "oldpool");
    let imports = mock.imports.lock().unwrap();
    assert_eq!(imports.len(), 1);
    assert_eq!(imports[0]["name"], "oldpool");
    assert_eq!(imports[0]["force"], false);
    assert!(mock.deletes.lock().unwrap().is_empty());
    assert!(mock.creates.lock().unwrap().is_empty());
}

#[tokio::test]
async fn import_refuses_a_changed_importable_pool() {
    let mock = MockState::new();
    *mock.importable.lock().unwrap() = json!([
        {
            "name": "oldpool",
            "state": "ONLINE",
            "topology": "mirror",
            "disks": ["/dev/sdf"],
        }
    ]);
    let base = spawn_agent(mock.clone()).await;
    let talos = make_talos(
        vec![system_disk(), disk("/dev/sdf", 2 * TB, "OLD1", "HDD")],
        HashMap::new(),
    );
    let state = make_state(&base, talos.clone());
    let plan = plan_body(&state, false).await;
    let token = plan["importablePools"][0]["consentToken"]
        .as_str()
        .unwrap()
        .to_string();
    // Serial changed after planning.
    talos.set_test_discovery(
        vec![system_disk(), disk("/dev/sdf", 2 * TB, "OLD2", "HDD")],
        HashMap::new(),
    );
    let (status, body) = call(
        state,
        "POST",
        "/api/setup/apply",
        Some(json!({
            "action": "import",
            "importPools": [{ "name": "oldpool", "consentToken": token }],
        })),
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    assert!(body["error"].as_str().unwrap().contains("serial changed"));
    assert!(mock.imports.lock().unwrap().is_empty());
}

#[tokio::test]
async fn check_drives_failure_blocks_apply_and_standby_is_skipped() {
    let mock = MockState::new();
    let base = spawn_agent(mock.clone()).await;
    let (disks, signatures) = hdd_pair();
    let talos = make_talos(disks, signatures);
    let state = make_state(&base, talos);
    let (_, token) = plan_token(&state, "balanced", false).await;
    let _env = drive_env("30", "1").await;

    // A failing short test stops the job before the pool is created.
    *mock.selftest_start.lock().unwrap() = json!({ "started": true });
    *mock.selftest_post_log.lock().unwrap() = Some(json!({
        "available": true,
        "inProgress": false,
        "entries": [{
            "kind": "short",
            "status": "completed",
            "passed": false,
            "hours": 10,
            "result": "read failure"
        }]
    }));
    let (status, accepted) =
        apply_create(&state, "balanced", &token, json!({ "checkDrives": true })).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{accepted}");
    let job = wait_job(&state, accepted["jobId"].as_str().unwrap()).await;
    assert_eq!(job["state"], "failed", "{job}");
    assert_eq!(job["steps"][1]["id"], "drive-check");
    assert_eq!(job["steps"][1]["state"], "failed");
    assert_eq!(job["steps"][2]["state"], "pending");
    assert_eq!(job["steps"][3]["state"], "pending");
    assert!(mock.creates.lock().unwrap().is_empty());

    // A standby disk is skipped without failing the apply.
    *mock.selftest_start.lock().unwrap() =
        json!({ "started": false, "skippedStandby": true, "message": "standby" });
    *mock.selftest_log.lock().unwrap() =
        json!({ "available": true, "inProgress": false, "entries": [] });
    *mock.selftest_post_log.lock().unwrap() = None;
    mock.selftest_log_sequence.lock().unwrap().clear();
    let (status, accepted) =
        apply_create(&state, "balanced", &token, json!({ "checkDrives": true })).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{accepted}");
    let job = wait_job(&state, accepted["jobId"].as_str().unwrap()).await;
    assert_eq!(job["state"], "succeeded", "{job}");
    assert_eq!(job["steps"][1]["state"], "skipped");
    assert_eq!(job["steps"][2]["state"], "succeeded");
    assert_eq!(mock.creates.lock().unwrap().len(), 1);
    clear_drive_env();
}

#[tokio::test]
async fn drive_check_timeout_fails_the_job_before_create() {
    let mock = MockState::new();
    let base = spawn_agent(mock.clone()).await;
    let (disks, signatures) = hdd_pair();
    let talos = make_talos(disks, signatures);
    let state = make_state(&base, talos);
    let (_, token) = plan_token(&state, "balanced", false).await;
    let _env = drive_env("1", "1").await;
    *mock.selftest_start.lock().unwrap() = json!({ "started": true });
    *mock.selftest_post_log.lock().unwrap() =
        Some(json!({ "available": true, "inProgress": true, "entries": [] }));
    let (status, accepted) =
        apply_create(&state, "balanced", &token, json!({ "checkDrives": true })).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{accepted}");
    let job = wait_job(&state, accepted["jobId"].as_str().unwrap()).await;
    assert_eq!(job["state"], "failed", "{job}");
    assert_eq!(job["steps"][1]["state"], "failed");
    assert!(job["steps"][1]["message"]
        .as_str()
        .unwrap()
        .contains("did not finish within 1s"));
    assert!(mock.creates.lock().unwrap().is_empty());
    clear_drive_env();
}

#[tokio::test]
async fn drive_check_ignores_a_stale_same_hour_entry_while_in_progress() {
    let mock = MockState::new();
    let base = spawn_agent(mock.clone()).await;
    let (disks, signatures) = hdd_pair();
    let talos = make_talos(disks, signatures);
    let state = make_state(&base, talos);
    let (_, token) = plan_token(&state, "balanced", false).await;
    let _env = drive_env("30", "1").await;
    let stale = json!({
        "kind": "short",
        "status": "completed",
        "passed": false,
        "hours": 10,
        "result": "old failure"
    });
    let new_pass = json!({
        "kind": "short",
        "status": "completed",
        "passed": true,
        "hours": 10,
        "result": "Completed without error"
    });
    *mock.selftest_log.lock().unwrap() = json!({
        "available": true,
        "inProgress": false,
        "entries": [stale.clone()]
    });
    *mock.selftest_post_log.lock().unwrap() = Some(json!({
        "available": true,
        "inProgress": false,
        "entries": [new_pass.clone(), stale.clone()]
    }));
    // After the first in-progress poll, expose only the old entry once (must
    // not be accepted as this run's result), then the new passing entry.
    let mut sequence = VecDeque::new();
    sequence.push_back(json!({
        "available": true,
        "inProgress": false,
        "entries": [stale.clone()]
    }));
    sequence.push_back(json!({
        "available": true,
        "inProgress": false,
        "entries": [new_pass.clone(), stale.clone()]
    }));
    *mock.selftest_log_sequence.lock().unwrap() = sequence;
    *mock.selftest_start.lock().unwrap() = json!({ "started": true });
    let (status, accepted) =
        apply_create(&state, "balanced", &token, json!({ "checkDrives": true })).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{accepted}");
    let job = wait_job(&state, accepted["jobId"].as_str().unwrap()).await;
    assert_eq!(job["state"], "succeeded", "{job}");
    assert_eq!(job["steps"][1]["state"], "succeeded");
    assert!(*mock.selftest_gets.lock().unwrap() >= 4);
    assert_eq!(mock.creates.lock().unwrap().len(), 1);
    clear_drive_env();
}

#[tokio::test]
async fn disk_change_during_drive_check_aborts_create_after_202() {
    let mock = MockState::new();
    let base = spawn_agent(mock.clone()).await;
    let (disks, signatures) = hdd_pair();
    let talos = make_talos(disks, signatures);
    let state = make_state(&base, talos.clone());
    let (_, token) = plan_token(&state, "balanced", false).await;
    let _env = drive_env("30", "1").await;
    *mock.selftest_start.lock().unwrap() = json!({ "started": true });
    *mock.selftest_post_log.lock().unwrap() = Some(json!({
        "available": true,
        "inProgress": false,
        "entries": [{
            "kind": "short",
            "status": "completed",
            "passed": true,
            "hours": 10,
            "result": "Completed without error"
        }]
    }));
    // Mutate discovery while the drive check runs, after the 202 response.
    *mock.on_selftest_start.lock().unwrap() = Some((
        talos.clone(),
        vec![
            system_disk(),
            disk("/dev/sdb", 4 * TB, "CHANGED", "HDD"),
            disk("/dev/sdc", 4 * TB, "H2", "HDD"),
        ],
        HashMap::new(),
    ));
    let (status, accepted) =
        apply_create(&state, "balanced", &token, json!({ "checkDrives": true })).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{accepted}");
    let job = wait_job(&state, accepted["jobId"].as_str().unwrap()).await;
    assert_eq!(job["state"], "failed", "{job}");
    let steps: Vec<&str> = job["steps"]
        .as_array()
        .unwrap()
        .iter()
        .map(|s| s["id"].as_str().unwrap())
        .collect();
    assert_eq!(
        steps,
        vec!["preflight", "drive-check", "revalidate", "create-pool:tank"]
    );
    assert_eq!(job["steps"][2]["state"], "failed");
    assert!(job["steps"][2]["message"]
        .as_str()
        .unwrap()
        .contains("serial changed"));
    assert!(mock.creates.lock().unwrap().is_empty());
    clear_drive_env();
}

#[tokio::test]
async fn disk_change_during_drive_check_aborts_import_after_202() {
    let mock = MockState::new();
    *mock.importable.lock().unwrap() = json!([
        {
            "name": "oldpool",
            "state": "ONLINE",
            "topology": "mirror",
            "disks": ["/dev/sdf"],
        }
    ]);
    let base = spawn_agent(mock.clone()).await;
    let talos = make_talos(
        vec![system_disk(), disk("/dev/sdf", 2 * TB, "OLD1", "HDD")],
        HashMap::new(),
    );
    let state = make_state(&base, talos.clone());
    let plan = plan_body(&state, false).await;
    let token = plan["importablePools"][0]["consentToken"]
        .as_str()
        .unwrap()
        .to_string();
    let _env = drive_env("30", "1").await;
    *mock.selftest_start.lock().unwrap() = json!({ "started": true });
    *mock.selftest_post_log.lock().unwrap() = Some(json!({
        "available": true,
        "inProgress": false,
        "entries": [{
            "kind": "short",
            "status": "completed",
            "passed": true,
            "hours": 10,
            "result": "Completed without error"
        }]
    }));
    *mock.on_selftest_start.lock().unwrap() = Some((
        talos.clone(),
        vec![system_disk(), disk("/dev/sdf", 2 * TB, "OLD2", "HDD")],
        HashMap::new(),
    ));
    let (status, accepted) = call(
        state.clone(),
        "POST",
        "/api/setup/apply",
        Some(json!({
            "action": "import",
            "importPools": [{ "name": "oldpool", "consentToken": token }],
            "checkDrives": true,
        })),
    )
    .await;
    assert_eq!(status, StatusCode::ACCEPTED, "{accepted}");
    let job = wait_job(&state, accepted["jobId"].as_str().unwrap()).await;
    assert_eq!(job["state"], "failed", "{job}");
    let steps: Vec<&str> = job["steps"]
        .as_array()
        .unwrap()
        .iter()
        .map(|s| s["id"].as_str().unwrap())
        .collect();
    assert_eq!(
        steps,
        vec![
            "preflight",
            "drive-check",
            "revalidate",
            "import-pool:oldpool"
        ]
    );
    assert_eq!(job["steps"][2]["state"], "failed");
    assert!(mock.imports.lock().unwrap().is_empty());
    clear_drive_env();
}

#[tokio::test]
async fn a_pool_appearing_during_drive_check_aborts_before_create() {
    let mock = MockState::new();
    let base = spawn_agent(mock.clone()).await;
    let (disks, signatures) = hdd_pair();
    let talos = make_talos(disks, signatures);
    let state = make_state(&base, talos);
    let (_, token) = plan_token(&state, "balanced", false).await;
    let _env = drive_env("30", "1").await;
    *mock.selftest_start.lock().unwrap() = json!({ "started": true });
    *mock.selftest_post_log.lock().unwrap() = Some(json!({
        "available": true,
        "inProgress": false,
        "entries": [{
            "kind": "short",
            "status": "completed",
            "passed": true,
            "hours": 10,
            "result": "Completed without error"
        }]
    }));
    *mock.on_selftest_start_pools.lock().unwrap() = Some(json!([
        {
            "name": "Intruder",
            "size": "4T",
            "alloc": "0",
            "free": "4T",
            "health": "ONLINE",
            "topology": "mirror",
            "disks": ["/dev/sdb", "/dev/sdc"],
        }
    ]));
    let (status, accepted) =
        apply_create(&state, "balanced", &token, json!({ "checkDrives": true })).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{accepted}");
    let job = wait_job(&state, accepted["jobId"].as_str().unwrap()).await;
    assert_eq!(job["state"], "failed", "{job}");
    assert_eq!(job["steps"][2]["state"], "failed");
    let message = job["steps"][2]["message"].as_str().unwrap();
    assert!(
        message.contains("pool set changed") || message.contains("plan changed"),
        "{message}"
    );
    assert!(mock.creates.lock().unwrap().is_empty());
    clear_drive_env();
}

#[tokio::test]
async fn apply_is_audited_and_a_degraded_audit_log_refuses_it() {
    let mock = MockState::new();
    let base = spawn_agent(mock.clone()).await;
    let (disks, signatures) = hdd_pair();
    let talos = make_talos(disks, signatures);
    let state = make_state(&base, talos);
    let (_, token) = plan_token(&state, "balanced", false).await;
    let (status, accepted) = apply_create(&state, "balanced", &token, json!({})).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{accepted}");
    let job = wait_job(&state, accepted["jobId"].as_str().unwrap()).await;
    assert_eq!(job["state"], "succeeded", "{job}");

    let records = state
        .audit
        .query(&AuditQuery::default())
        .expect("audit query")
        .records;
    let apply_records: Vec<&Value> = records
        .iter()
        .filter(|record| record["action"]["name"] == "setup.apply")
        .collect();
    assert_eq!(apply_records.len(), 2, "{apply_records:?}");
    assert_eq!(apply_records[0]["action"]["phase"], "begin");
    assert_eq!(apply_records[0]["actor"]["name"], "admin");
    assert_eq!(apply_records[0]["actor"]["role"], "admin");
    assert_eq!(apply_records[1]["action"]["phase"], "end");
    assert_eq!(apply_records[1]["outcome"]["httpStatus"], 202);

    state.audit.mark_degraded("simulated audit failure");
    let before = mock.creates.lock().unwrap().len();
    let (status, body) = apply_create(&state, "balanced", &token, json!({})).await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE, "{body}");
    assert!(body["error"].as_str().unwrap().contains("audit"));
    assert_eq!(mock.creates.lock().unwrap().len(), before);
}

#[tokio::test]
async fn strict_listing_failure_is_502_and_list_pools_strict_sends_strict_true() {
    let mock = MockState::new();
    *mock.pools.lock().unwrap() = json!([
        {
            "name": "Data",
            "size": "4T",
            "alloc": "0",
            "free": "4T",
            "health": "ONLINE",
            "topology": "mirror",
            "disks": ["/dev/sdb", "/dev/sdc"],
        }
    ]);
    let base = spawn_agent(mock.clone()).await;
    let talos = make_talos(
        vec![
            system_disk(),
            disk("/dev/sdb", 4 * TB, "H1", "HDD"),
            disk("/dev/sdc", 4 * TB, "H2", "HDD"),
            disk("/dev/sdd", 4 * TB, "H3", "HDD"),
            disk("/dev/sde", 4 * TB, "H4", "HDD"),
        ],
        HashMap::new(),
    );
    let state = make_state(&base, talos);
    let (_, token) = plan_token(&state, "balanced", true).await;
    assert!(
        mock.pool_list_queries
            .lock()
            .unwrap()
            .iter()
            .any(|q| q.as_deref() == Some("true")),
        "setup discovery must call GET /api/v1/pools?strict=true"
    );

    *mock.fail_strict.lock().unwrap() = true;
    let (status, body) = call(
        state.clone(),
        "POST",
        "/api/setup/plan",
        Some(json!({ "startFresh": true })),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_GATEWAY, "{body}");
    let error = body["error"].as_str().unwrap();
    assert!(
        error.contains("strict pool listing failed") && error.contains("strict status failed"),
        "{error}"
    );

    let (status, body) = apply_create(
        &state,
        "balanced",
        &token,
        json!({
            "startFresh": true,
            "confirm": "start fresh",
            "eraseConsent": ["H1", "H2", "H3", "H4"],
        }),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_GATEWAY, "{body}");
    assert!(mock.deletes.lock().unwrap().is_empty());
    assert!(mock.creates.lock().unwrap().is_empty());
}

#[tokio::test]
async fn two_group_create_apply_succeeds_without_erase_consent() {
    let mock = MockState::new();
    let base = spawn_agent(mock.clone()).await;
    let all_disks = vec![
        system_disk(),
        disk("/dev/sdb", 4 * TB, "H1", "HDD"),
        disk("/dev/sdc", 4 * TB, "H2", "HDD"),
        disk("/dev/nvme0n1", TB, "S1", "SSD"),
        disk("/dev/nvme1n1", TB, "S2", "SSD"),
    ];
    let talos = make_talos(all_disks.clone(), HashMap::new());
    let state = make_state(&base, talos.clone());
    let (plan, token) = plan_token(&state, "balanced", false).await;
    assert_eq!(
        plan["plans"]["balanced"]["pools"].as_array().unwrap().len(),
        2
    );
    let first_name = plan["plans"]["balanced"]["pools"][0]["name"]
        .as_str()
        .unwrap()
        .to_string();
    let second_name = plan["plans"]["balanced"]["pools"][1]["name"]
        .as_str()
        .unwrap()
        .to_string();
    // After the first pool is created, Talos discovery reports its disks as
    // zfs_member (and the mock's active-pool list owns them). Without the
    // `progress.created_pools` skip in check_erase_consent the second
    // preflight would refuse these "data" disks for lacking eraseConsent.
    let mut first_signatures = HashMap::new();
    for disk in plan["plans"]["balanced"]["pools"][0]["disks"]
        .as_array()
        .unwrap()
    {
        let device = disk["device"].as_str().unwrap().to_string();
        first_signatures.insert(device, vec!["zfs_member".to_string()]);
    }
    mock.on_create
        .lock()
        .unwrap()
        .insert(first_name.clone(), (talos, all_disks, first_signatures));

    let (status, accepted) = apply_create(&state, "balanced", &token, json!({})).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{accepted}");
    let job = wait_job(&state, accepted["jobId"].as_str().unwrap()).await;
    assert_eq!(job["state"], "succeeded", "{job}");
    let step_ids: Vec<&str> = job["steps"]
        .as_array()
        .unwrap()
        .iter()
        .map(|s| s["id"].as_str().unwrap())
        .collect();
    let expected = [
        "preflight".to_string(),
        format!("create-pool:{first_name}"),
        format!("create-pool:{second_name}"),
    ];
    assert_eq!(
        step_ids,
        expected.iter().map(String::as_str).collect::<Vec<_>>()
    );
    let creates = mock.creates.lock().unwrap().clone();
    assert_eq!(creates.len(), 2, "{creates:?}");
    assert_eq!(creates[0]["topology"], "mirror");
    assert_eq!(creates[1]["topology"], "mirror");
}

#[tokio::test]
async fn two_pool_import_apply_succeeds() {
    let mock = MockState::new();
    *mock.importable.lock().unwrap() = json!([
        {
            "name": "alpha",
            "state": "ONLINE",
            "topology": "mirror",
            "disks": ["/dev/sdf", "/dev/sde"]
        },
        {
            "name": "beta",
            "state": "ONLINE",
            "topology": "single",
            "disks": ["/dev/sdg"]
        }
    ]);
    let base = spawn_agent(mock.clone()).await;
    let talos = make_talos(
        vec![
            system_disk(),
            disk("/dev/sdf", 2 * TB, "A1", "HDD"),
            disk("/dev/sde", 2 * TB, "A2", "HDD"),
            disk("/dev/sdg", 2 * TB, "B1", "HDD"),
        ],
        HashMap::new(),
    );
    let state = make_state(&base, talos);
    let plan = plan_body(&state, false).await;
    let importable = plan["importablePools"].as_array().unwrap();
    let alpha_entry = importable.iter().find(|p| p["name"] == "alpha").unwrap();
    let beta_entry = importable.iter().find(|p| p["name"] == "beta").unwrap();
    assert_eq!(alpha_entry["topology"], "mirror");
    assert_eq!(beta_entry["topology"], "single");
    let alpha = alpha_entry["consentToken"].as_str().unwrap().to_string();
    let beta = beta_entry["consentToken"].as_str().unwrap().to_string();

    let (status, accepted) = call(
        state.clone(),
        "POST",
        "/api/setup/apply",
        Some(json!({
            "action": "import",
            "importPools": [
                { "name": "alpha", "consentToken": alpha },
                { "name": "beta", "consentToken": beta },
            ],
        })),
    )
    .await;
    assert_eq!(status, StatusCode::ACCEPTED, "{accepted}");
    let job = wait_job(&state, accepted["jobId"].as_str().unwrap()).await;
    assert_eq!(job["state"], "succeeded", "{job}");
    let step_ids: Vec<&str> = job["steps"]
        .as_array()
        .unwrap()
        .iter()
        .map(|s| s["id"].as_str().unwrap())
        .collect();
    assert_eq!(
        step_ids,
        vec!["preflight", "import-pool:alpha", "import-pool:beta"]
    );
    let imports = mock.imports.lock().unwrap();
    assert_eq!(imports.len(), 2, "{imports:?}");
    assert_eq!(imports[0]["name"], "alpha");
    assert_eq!(imports[1]["name"], "beta");
    assert!(mock.deletes.lock().unwrap().is_empty());
    assert!(mock.creates.lock().unwrap().is_empty());
}

#[tokio::test]
async fn real_shaped_two_pool_import_apply_succeeds() {
    // The two importable pools have the shape the real agent emits for the
    // captured OpenZFS `zpool import` output: a by-id-resolved two-disk mirror
    // and a kernel-named single-disk pool.
    let mock = MockState::new();
    *mock.importable.lock().unwrap() = json!([
        {
            "name": "fxmirror",
            "state": "ONLINE",
            "topology": "mirror",
            "disks": ["/dev/sdd", "/dev/sde"]
        },
        {
            "name": "fxsingle",
            "state": "ONLINE",
            "topology": "single",
            "disks": ["/dev/sdf"]
        }
    ]);
    let base = spawn_agent(mock.clone()).await;
    let talos = make_talos(
        vec![
            system_disk(),
            disk("/dev/sdd", 20 * TB, "H1", "HDD"),
            disk("/dev/sde", 20 * TB, "H2", "HDD"),
            disk("/dev/sdf", 20 * TB, "H3", "HDD"),
        ],
        HashMap::new(),
    );
    let state = make_state(&base, talos);
    let plan = plan_body(&state, false).await;
    let importable = plan["importablePools"].as_array().unwrap();
    assert_eq!(importable.len(), 2, "{importable:?}");
    let mirror_entry = importable.iter().find(|p| p["name"] == "fxmirror").unwrap();
    let single_entry = importable.iter().find(|p| p["name"] == "fxsingle").unwrap();
    assert_eq!(mirror_entry["topology"], "mirror");
    assert_eq!(mirror_entry["diskDetails"].as_array().unwrap().len(), 2);
    assert_eq!(single_entry["topology"], "single");
    assert_eq!(single_entry["diskDetails"].as_array().unwrap().len(), 1);
    let mirror_token = mirror_entry["consentToken"].as_str().unwrap().to_string();
    let single_token = single_entry["consentToken"].as_str().unwrap().to_string();

    let (status, accepted) = call(
        state.clone(),
        "POST",
        "/api/setup/apply",
        Some(json!({
            "action": "import",
            "importPools": [
                { "name": "fxmirror", "consentToken": mirror_token },
                { "name": "fxsingle", "consentToken": single_token },
            ],
        })),
    )
    .await;
    assert_eq!(status, StatusCode::ACCEPTED, "{accepted}");
    let job = wait_job(&state, accepted["jobId"].as_str().unwrap()).await;
    assert_eq!(job["state"], "succeeded", "{job}");
    let step_ids: Vec<&str> = job["steps"]
        .as_array()
        .unwrap()
        .iter()
        .map(|s| s["id"].as_str().unwrap())
        .collect();
    assert_eq!(
        step_ids,
        vec!["preflight", "import-pool:fxmirror", "import-pool:fxsingle"]
    );
    let imports = mock.imports.lock().unwrap();
    assert_eq!(imports.len(), 2, "{imports:?}");
    assert_eq!(imports[0]["name"], "fxmirror");
    assert_eq!(imports[1]["name"], "fxsingle");
}

#[tokio::test]
async fn start_fresh_destroys_multiple_bound_existing_pools() {
    let mock = MockState::new();
    *mock.pools.lock().unwrap() = json!([
        {
            "name": "Data1",
            "size": "4T",
            "alloc": "0",
            "free": "4T",
            "health": "ONLINE",
            "topology": "mirror",
            "disks": ["/dev/sdb", "/dev/sdc"],
        },
        {
            "name": "Data2",
            "size": "4T",
            "alloc": "0",
            "free": "4T",
            "health": "ONLINE",
            "topology": "mirror",
            "disks": ["/dev/sdd", "/dev/sde"],
        }
    ]);
    let base = spawn_agent(mock.clone()).await;
    let talos = make_talos(
        vec![
            system_disk(),
            disk("/dev/sdb", 4 * TB, "H1", "HDD"),
            disk("/dev/sdc", 4 * TB, "H2", "HDD"),
            disk("/dev/sdd", 4 * TB, "H3", "HDD"),
            disk("/dev/sde", 4 * TB, "H4", "HDD"),
        ],
        HashMap::new(),
    );
    let state = make_state(&base, talos);
    let (plan, token) = plan_token(&state, "balanced", true).await;
    let existing = plan["existingPools"].as_array().unwrap();
    assert_eq!(existing.len(), 2);
    assert_eq!(existing[0]["name"], "Data1");
    assert_eq!(existing[0]["topology"], "mirror");
    assert_eq!(existing[1]["name"], "Data2");

    let (status, accepted) = apply_create(
        &state,
        "balanced",
        &token,
        json!({
            "startFresh": true,
            "confirm": "start fresh",
            "eraseConsent": ["H1", "H2", "H3", "H4"],
        }),
    )
    .await;
    assert_eq!(status, StatusCode::ACCEPTED, "{accepted}");
    let job = wait_job(&state, accepted["jobId"].as_str().unwrap()).await;
    assert_eq!(job["state"], "succeeded", "{job}");
    let step_ids: Vec<&str> = job["steps"]
        .as_array()
        .unwrap()
        .iter()
        .map(|s| s["id"].as_str().unwrap())
        .collect();
    assert_eq!(
        step_ids,
        vec!["preflight", "destroy-existing", "create-pool:tank"]
    );
    assert_eq!(mock.deletes.lock().unwrap().as_slice(), ["Data1", "Data2"]);
    let creates = mock.creates.lock().unwrap().clone();
    assert_eq!(creates.len(), 1);
    assert_eq!(creates[0]["topology"], "raidz1");
}

#[tokio::test]
async fn strict_discovery_refuses_an_active_pool_with_no_readable_members() {
    let mock = MockState::new();
    *mock.pools.lock().unwrap() = json!([
        {
            "name": "Data",
            "size": "4T",
            "alloc": "0",
            "free": "4T",
            "health": "ONLINE",
            "topology": "mirror",
            "disks": ["/dev/sdb", "/dev/sdc"],
        }
    ]);
    let base = spawn_agent(mock.clone()).await;
    let talos = make_talos(
        vec![
            system_disk(),
            disk("/dev/sdb", 4 * TB, "H1", "HDD"),
            disk("/dev/sdc", 4 * TB, "H2", "HDD"),
            disk("/dev/sdd", 4 * TB, "H3", "HDD"),
            disk("/dev/sde", 4 * TB, "H4", "HDD"),
        ],
        HashMap::new(),
    );
    let state = make_state(&base, talos);
    let (_, token) = plan_token(&state, "balanced", true).await;

    for broken in [
        json!({
            "name": "Data",
            "size": "4T",
            "alloc": "0",
            "free": "4T",
            "health": "ONLINE",
            "topology": "mirror",
            "disks": null,
        }),
        json!({
            "name": "Data",
            "size": "4T",
            "alloc": "0",
            "free": "4T",
            "health": "ONLINE",
            "topology": "mirror",
        }),
        json!({
            "name": "Data",
            "size": "4T",
            "alloc": "0",
            "free": "4T",
            "health": "ONLINE",
            "topology": "",
            "disks": ["/dev/sdb", "/dev/sdc"],
        }),
        json!({
            "name": "Data",
            "size": "4T",
            "alloc": "0",
            "free": "4T",
            "health": "ONLINE",
            "disks": ["/dev/sdb", "/dev/sdc"],
        }),
    ] {
        *mock.pools.lock().unwrap() = json!([broken]);
        let (status, body) = call(
            state.clone(),
            "POST",
            "/api/setup/plan",
            Some(json!({ "startFresh": true })),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_GATEWAY, "{body}");
        let error = body["error"].as_str().unwrap();
        assert!(
            error.contains("no readable member disks") || error.contains("no readable topology"),
            "{error}"
        );

        let (status, body) = apply_create(
            &state,
            "balanced",
            &token,
            json!({
                "startFresh": true,
                "confirm": "start fresh",
                "eraseConsent": ["H1", "H2", "H3", "H4"],
            }),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_GATEWAY, "{body}");
        assert!(mock.deletes.lock().unwrap().is_empty());
        assert!(mock.creates.lock().unwrap().is_empty());
    }
}

#[tokio::test]
async fn setup_routes_are_admin_only() {
    let mock = MockState::new();
    let base = spawn_agent(mock).await;
    let (disks, signatures) = hdd_pair();
    let talos = make_talos(disks, signatures);
    let state = make_state(&base, talos);
    for (method, uri) in [("POST", "/api/setup/plan"), ("POST", "/api/setup/apply")] {
        let (status, _) =
            call_as(state.clone(), method, uri, Some(json!({})), "naslos_users").await;
        assert_eq!(
            status,
            StatusCode::FORBIDDEN,
            "{method} {uri} must be admin-only"
        );
    }
    let (status, _) = call_as(
        state.clone(),
        "GET",
        "/api/setup/jobs",
        None,
        "naslos_users",
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    let (status, _) = call_as(
        state,
        "GET",
        "/api/setup/jobs/unknown-job",
        None,
        "naslos_users",
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN);
}

#[tokio::test]
async fn setup_job_unknown_id_is_404() {
    let mock = MockState::new();
    let base = spawn_agent(mock).await;
    let (disks, signatures) = hdd_pair();
    let talos = make_talos(disks, signatures);
    let state = make_state(&base, talos);
    let (status, body) = call(state, "GET", "/api/setup/jobs/does-not-exist", None).await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
}

#[tokio::test]
async fn plan_rejects_an_invalid_pool_name() {
    let mock = MockState::new();
    let base = spawn_agent(mock).await;
    let talos = make_talos(vec![system_disk()], HashMap::new());
    let state = make_state(&base, talos);
    let (status, body) = call(
        state,
        "POST",
        "/api/setup/plan",
        Some(json!({ "poolName": "-bad" })),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    assert!(body["error"]
        .as_str()
        .unwrap()
        .contains("invalid pool name"));
}
