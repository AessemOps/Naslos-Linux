//! S2 contract tests: the ZFS/datasets handlers pass through to the agent and
//! map agent errors to the right HTTP status. A mock agent (a small axum
//! server) stands in for the DaemonSet.

use axum::body::Body;
use axum::extract::{ConnectInfo, Path, Query};
use axum::http::{Request, StatusCode};
use axum::routing::{get, post, put};
use axum::{Json, Router};
use http_body_util::BodyExt;
use naslos_api::agent::Client as AgentClient;
use naslos_api::metrics::Manager;
use naslos_api::schedule::Cadence;
use naslos_api::server::build_router;
use naslos_api::server::storage_schedules::{run_due_schedules, ScheduleKind, StorageSchedule};
use naslos_api::shares::{Manager as SharesManager, SambaUserStore};
use naslos_api::state::{AppState, Cidr};
use serde_json::{json, Value};
use std::collections::HashMap;
use std::net::SocketAddr;
use std::sync::Arc;
use tower::ServiceExt;

const SECRET: &str = "test-proxy-secret";

/// A mock agent. `default` answers every path; `pools` overrides
/// `GET /api/v1/pools` when set.
struct MockAgent {
    default: (u16, Value),
    pools: Option<(u16, Value)>,
}

async fn spawn_mock(mock: MockAgent) -> String {
    let default = Arc::new(mock.default);
    let pools = mock.pools.map(Arc::new);
    let app = Router::new()
        .route(
            "/api/v1/pools",
            get({
                let default = default.clone();
                let pools = pools.clone();
                move || {
                    let (status, body) = pools
                        .as_ref()
                        .map(|p| (**p).clone())
                        .unwrap_or_else(|| (*default).clone());
                    async move { (StatusCode::from_u16(status).unwrap(), Json(body)) }
                }
            }),
        )
        .route(
            "/api/v1/pools/import",
            get({
                let default = default.clone();
                move || {
                    let (status, body) = (*default).clone();
                    async move { (StatusCode::from_u16(status).unwrap(), Json(body)) }
                }
            }),
        )
        .route(
            "/api/v1/disks/health",
            get({
                let default = default.clone();
                move || {
                    let (status, body) = (*default).clone();
                    async move { (StatusCode::from_u16(status).unwrap(), Json(body)) }
                }
            }),
        )
        .route(
            "/api/v1/datasets",
            get({
                let default = default.clone();
                move || {
                    let (status, body) = (*default).clone();
                    async move { (StatusCode::from_u16(status).unwrap(), Json(body)) }
                }
            }),
        )
        .route(
            "/api/v1/pools/{pool}",
            get({
                let default = default.clone();
                move || {
                    let (status, body) = (*default).clone();
                    async move { (StatusCode::from_u16(status).unwrap(), Json(body)) }
                }
            })
            .delete({
                let default = default.clone();
                move || {
                    let (status, body) = (*default).clone();
                    async move { (StatusCode::from_u16(status).unwrap(), Json(body)) }
                }
            }),
        )
        .route(
            "/api/v1/pools/{pool}/devices",
            post({
                let default = default.clone();
                move || {
                    let (status, body) = (*default).clone();
                    async move { (StatusCode::from_u16(status).unwrap(), Json(body)) }
                }
            }),
        )
        .route(
            "/api/v1/pools/{pool}/scrub",
            post({
                let default = default.clone();
                move || {
                    let (status, body) = (*default).clone();
                    async move { (StatusCode::from_u16(status).unwrap(), Json(body)) }
                }
            }),
        )
        .route(
            "/api/v1/datasets/{*rest}",
            post({
                let default = default.clone();
                move || {
                    let (status, body) = (*default).clone();
                    async move { (StatusCode::from_u16(status).unwrap(), Json(body)) }
                }
            })
            .delete({
                let default = default.clone();
                move || {
                    let (status, body) = (*default).clone();
                    async move { (StatusCode::from_u16(status).unwrap(), Json(body)) }
                }
            }),
        );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });
    format!("http://{addr}")
}

fn state_with_agent(base_url: &str) -> Arc<AppState> {
    let agent = AgentClient::new(base_url, "token", "").unwrap();
    Arc::new(AppState {
        proxy_secret: SECRET.to_string(),
        trusted_cidrs: vec![Cidr::parse("0.0.0.0/0").unwrap()],
        audit: naslos_api::audit::AuditLog::for_test(),
        metrics: Manager::new(),
        talos: None,
        agent: Some(Arc::new(agent)),
        vmd: None,
        files: None,
        files_config_error: None,
        vms: std::sync::Arc::new(naslos_api::virt::Store::new("")),
        shares: std::sync::Mutex::new(SharesManager::new("", "/var/mnt")),
        samba_users: std::sync::Mutex::new(SambaUserStore::new("")),
        charts: None,
        catalog: std::sync::Arc::new(naslos_api::state::CatalogHolder::new()),
        app_manager: None,
        app_jobs: std::sync::Arc::new(naslos_api::server::app_jobs::AppJobManager::new()),
        base_domain: String::new(),
        providers: std::sync::Arc::new(naslos_api::providers::Registry::load("")),
        domains: std::sync::Arc::new(naslos_api::certs::Store::new("")),
        certs: None,
        sso: None,
        kube: None,
        sso_domains: Vec::new(),
        apps_namespace: "naslos-apps".to_string(),
        ddns: None,
        notifications: std::sync::Arc::new(naslos_api::notifications::Manager::new("")),
        webhook: std::sync::Arc::new(naslos_api::webhook::Manager::new("")),
        smtp: std::sync::Arc::new(naslos_api::smtp::Manager::new("")),
        syslog: std::sync::Arc::new(naslos_api::syslog::Manager::new("")),
        alert_policy: std::sync::Arc::new(naslos_api::alert_policy::Store::new("")),
        spare_autoreplace: std::sync::Arc::new(naslos_api::spare_autoreplace::Store::new("")),
        network: naslos_api::network::Manager::new(
            "",
            std::sync::Arc::new(naslos_api::network::UnavailableNode),
        ),
        datasets_registry: std::sync::Arc::new(naslos_api::datasets::Registry::new("", "")),
        node_settings: std::sync::Arc::new(naslos_api::node_settings::Store::new("")),
        ai_net: naslos_api::ai::AiNetConfig::default(),
        rag: Arc::new(naslos_api::rag::RagManager::new()),
        remote_access: naslos_api::remote_access::Manager::unavailable(),
        account_preferences: std::sync::Arc::new(
            naslos_api::account_preferences::Preferences::new(""),
        ),
        ups: std::sync::Arc::new(naslos_api::ups::Runtime::new(
            naslos_api::node_settings::UpsSettings::default(),
        )),
        smart_selftests: std::sync::Arc::new(naslos_api::smart_selftest_schedule::Store::new("")),
        buddy: std::sync::Arc::new(naslos_api::server::buddy::BuddyManager::new(None)),
        buddy_jobs: std::sync::Arc::new(naslos_api::server::buddy_send::BuddyJobManager::new()),
        buddy_schedules: std::sync::Arc::new(
            naslos_api::server::buddy_schedules::ScheduleStore::new(""),
        ),
        cloud: Some(std::sync::Arc::new(naslos_api::cloud::Cloud::for_test())),
        storage_schedules: std::sync::Arc::new(
            naslos_api::server::storage_schedules::StorageScheduleStore::new(""),
        ),
        replication_jobs: std::sync::Arc::new(
            naslos_api::server::replication::ReplicationJobManager::new(),
        ),
        identity: None,
        account_guard: Default::default(),
        external_directory: naslos_api::directory::Store::disabled(),
        system: naslos_api::system::Config::default(),
        updates: None,
        mcp: naslos_api::mcp::McpState::for_test(),
        reporting: Arc::new(naslos_api::reporting::Reporter::disabled()),
        setup: Arc::new(naslos_api::server::setup::SetupState::for_test()),
        share_links: Arc::new(naslos_api::share_links::Store::for_test()),
        share_runtime: Arc::new(naslos_api::share_links::Runtime::for_test()),
        search_runtime: Arc::new(naslos_api::search::SearchRuntime::for_test()),
    })
}

fn state_with_agent_and_vmd(agent_base: &str, vmd_base: &str) -> Arc<AppState> {
    let mut state = state_with_agent(agent_base);
    let vmd = naslos_api::vmd::Client::new(vmd_base, "token", "").unwrap();
    Arc::get_mut(&mut state).expect("a fresh state").vmd = Some(Arc::new(vmd));
    state
}

async fn call(
    state: Arc<AppState>,
    method: &str,
    uri: &str,
    body: Option<Value>,
) -> (StatusCode, Value) {
    let mut b = Request::builder()
        .method(method)
        .uri(uri)
        .header("X-Naslos-Proxy-Secret", SECRET)
        .header("Remote-User", "admin")
        .header("Remote-Groups", "naslos_admins");
    let req = match body {
        Some(v) => {
            b = b.header("content-type", "application/json");
            b.body(Body::from(v.to_string())).unwrap()
        }
        None => b.body(Body::empty()).unwrap(),
    };
    let mut req = req;
    req.extensions_mut()
        .insert(ConnectInfo(SocketAddr::from(([127, 0, 0, 1], 40000))));
    let resp = build_router(state).oneshot(req).await.unwrap();
    let status = resp.status();
    let bytes = resp.into_body().collect().await.unwrap().to_bytes();
    (
        status,
        serde_json::from_slice(&bytes).unwrap_or(Value::Null),
    )
}

#[tokio::test]
async fn list_pools_passes_through() {
    let base = spawn_mock(MockAgent {
        default: (
            200,
            json!([{ "name": "tank", "size": "10G", "alloc": "1G", "free": "9G", "health": "ONLINE", "disks": ["/dev/vdb"] }]),
        ),
        pools: None,
    })
    .await;
    let (status, body) = call(state_with_agent(&base), "GET", "/api/volumes/zfs", None).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body[0]["name"], "tank");
    assert_eq!(body[0]["health"], "ONLINE");
}

#[tokio::test]
async fn degraded_agent_503_is_forwarded() {
    let base = spawn_mock(MockAgent {
        default: (503, json!({ "error": "ZFS is not available on this node" })),
        pools: None,
    })
    .await;
    let (status, body) = call(state_with_agent(&base), "GET", "/api/volumes/zfs", None).await;
    assert_eq!(
        status,
        StatusCode::SERVICE_UNAVAILABLE,
        "503 must be forwarded, not 500"
    );
    assert_eq!(body["error"], "ZFS is not available on this node");
}

#[tokio::test]
async fn agent_validation_400_is_forwarded() {
    // The pool must exist for create-dataset to reach the agent call.
    let base = spawn_mock(MockAgent {
        default: (400, json!({ "error": "invalid disk path" })),
        pools: Some((
            200,
            json!([{ "name": "tank", "size": "10G", "alloc": "1G", "free": "9G", "health": "ONLINE", "topology": "", "disks": [], "mountpoint": "" }]),
        )),
    })
    .await;
    let (status, body) = call(
        state_with_agent(&base),
        "POST",
        "/api/datasets",
        Some(json!({ "pool": "tank", "name": "media" })),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(body["error"], "invalid disk path");
}

#[tokio::test]
async fn bad_pool_name_fails_fast_without_contacting_the_agent() {
    let base = spawn_mock(MockAgent {
        default: (200, json!([])),
        pools: None,
    })
    .await;
    let (status, body) = call(
        state_with_agent(&base),
        "POST",
        "/api/volumes/zfs",
        Some(json!({ "name": "-f", "disks": ["/dev/vdb"] })),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert!(body["error"]
        .as_str()
        .unwrap()
        .contains("invalid pool name"));
}

#[tokio::test]
async fn datasets_delete_validates_path() {
    let base = spawn_mock(MockAgent {
        default: (200, json!([])),
        pools: None,
    })
    .await;
    let (status, _b) = call(
        state_with_agent(&base),
        "DELETE",
        "/api/datasets?name=media",
        None,
    )
    .await;
    assert_eq!(
        status,
        StatusCode::BAD_REQUEST,
        "a bare name must be <pool>/<name>"
    );
}

#[tokio::test]
async fn no_agent_configured_is_502() {
    let state = Arc::new(AppState {
        proxy_secret: SECRET.to_string(),
        trusted_cidrs: vec![Cidr::parse("0.0.0.0/0").unwrap()],
        audit: naslos_api::audit::AuditLog::for_test(),
        metrics: Manager::new(),
        talos: None,
        agent: None,
        vmd: None,
        files: None,
        files_config_error: None,
        vms: std::sync::Arc::new(naslos_api::virt::Store::new("")),
        shares: std::sync::Mutex::new(SharesManager::new("", "/var/mnt")),
        samba_users: std::sync::Mutex::new(SambaUserStore::new("")),
        charts: None,
        catalog: std::sync::Arc::new(naslos_api::state::CatalogHolder::new()),
        app_manager: None,
        app_jobs: std::sync::Arc::new(naslos_api::server::app_jobs::AppJobManager::new()),
        base_domain: String::new(),
        providers: std::sync::Arc::new(naslos_api::providers::Registry::load("")),
        domains: std::sync::Arc::new(naslos_api::certs::Store::new("")),
        certs: None,
        sso: None,
        kube: None,
        sso_domains: Vec::new(),
        apps_namespace: "naslos-apps".to_string(),
        ddns: None,
        notifications: std::sync::Arc::new(naslos_api::notifications::Manager::new("")),
        webhook: std::sync::Arc::new(naslos_api::webhook::Manager::new("")),
        smtp: std::sync::Arc::new(naslos_api::smtp::Manager::new("")),
        syslog: std::sync::Arc::new(naslos_api::syslog::Manager::new("")),
        alert_policy: std::sync::Arc::new(naslos_api::alert_policy::Store::new("")),
        spare_autoreplace: std::sync::Arc::new(naslos_api::spare_autoreplace::Store::new("")),
        network: naslos_api::network::Manager::new(
            "",
            std::sync::Arc::new(naslos_api::network::UnavailableNode),
        ),
        datasets_registry: std::sync::Arc::new(naslos_api::datasets::Registry::new("", "")),
        node_settings: std::sync::Arc::new(naslos_api::node_settings::Store::new("")),
        ai_net: naslos_api::ai::AiNetConfig::default(),
        rag: Arc::new(naslos_api::rag::RagManager::new()),
        remote_access: naslos_api::remote_access::Manager::unavailable(),
        account_preferences: std::sync::Arc::new(
            naslos_api::account_preferences::Preferences::new(""),
        ),
        ups: std::sync::Arc::new(naslos_api::ups::Runtime::new(
            naslos_api::node_settings::UpsSettings::default(),
        )),
        smart_selftests: std::sync::Arc::new(naslos_api::smart_selftest_schedule::Store::new("")),
        buddy: std::sync::Arc::new(naslos_api::server::buddy::BuddyManager::new(None)),
        buddy_jobs: std::sync::Arc::new(naslos_api::server::buddy_send::BuddyJobManager::new()),
        buddy_schedules: std::sync::Arc::new(
            naslos_api::server::buddy_schedules::ScheduleStore::new(""),
        ),
        cloud: Some(std::sync::Arc::new(naslos_api::cloud::Cloud::for_test())),
        storage_schedules: std::sync::Arc::new(
            naslos_api::server::storage_schedules::StorageScheduleStore::new(""),
        ),
        replication_jobs: std::sync::Arc::new(
            naslos_api::server::replication::ReplicationJobManager::new(),
        ),
        identity: None,
        account_guard: Default::default(),
        external_directory: naslos_api::directory::Store::disabled(),
        system: naslos_api::system::Config::default(),
        updates: None,
        mcp: naslos_api::mcp::McpState::for_test(),
        reporting: Arc::new(naslos_api::reporting::Reporter::disabled()),
        setup: Arc::new(naslos_api::server::setup::SetupState::for_test()),
        share_links: Arc::new(naslos_api::share_links::Store::for_test()),
        share_runtime: Arc::new(naslos_api::share_links::Runtime::for_test()),
        search_runtime: Arc::new(naslos_api::search::SearchRuntime::for_test()),
    });
    let (status, _b) = call(state, "GET", "/api/volumes/zfs", None).await;
    assert_eq!(status, StatusCode::BAD_GATEWAY);
}

#[tokio::test]
async fn disk_health_merges_the_agent_report() {
    let base = spawn_mock(MockAgent {
        default: (
            200,
            json!({
                "smartctlAvailable": true,
                "error": "",
                "disks": [{
                    "device": "/dev/sda",
                    "smart": {
                        "available": true,
                        "enabled": true,
                        "health": "PASSED",
                        "temperatureC": 34,
                        "powerOnHours": 1234
                    },
                    "zfs": {
                        "pool": "tank",
                        "vdev": "mirror-0",
                        "state": "ONLINE",
                        "readErrors": 0,
                        "writeErrors": 0,
                        "cksumErrors": 0
                    }
                }]
            }),
        ),
        pools: None,
    })
    .await;
    let (status, body) = call(state_with_agent(&base), "GET", "/api/disks/health", None).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["smartctlAvailable"], true);
    let disks = body["disks"].as_array().unwrap();
    assert_eq!(disks.len(), 1);
    assert_eq!(disks[0]["device"], "/dev/sda");
    assert_eq!(disks[0]["smart"]["health"], "PASSED");
    assert_eq!(disks[0]["inPool"], "tank");
    assert_eq!(disks[0]["zfs"]["vdev"], "mirror-0");
}

#[tokio::test]
async fn disk_health_fills_the_pool_when_the_agent_omits_membership() {
    // An older agent reports SMART without the ZFS half. The partition member
    // (/dev/sdb1) must still surface the pool on its whole disk (/dev/sdb).
    let base = spawn_mock(MockAgent {
        default: (
            200,
            json!({
                "smartctlAvailable": true,
                "error": "",
                "disks": [{
                    "device": "/dev/sdb",
                    "smart": { "available": true, "enabled": true, "health": "PASSED" }
                }]
            }),
        ),
        pools: Some((
            200,
            json!([{
                "name": "Data", "size": "11T", "alloc": "1T", "free": "10T",
                "health": "ONLINE", "disks": ["/dev/sdb1"]
            }]),
        )),
    })
    .await;
    let (status, body) = call(state_with_agent(&base), "GET", "/api/disks/health", None).await;
    assert_eq!(status, StatusCode::OK);
    let disks = body["disks"].as_array().unwrap();
    assert_eq!(disks.len(), 1);
    assert_eq!(disks[0]["device"], "/dev/sdb");
    assert_eq!(disks[0]["inPool"], "Data");
    assert!(disks[0].get("zfs").is_none());
}

#[tokio::test]
async fn disk_health_is_non_fatal_when_the_agent_fails() {
    let base = spawn_mock(MockAgent {
        default: (503, json!({ "error": "ZFS is not available on this node" })),
        pools: None,
    })
    .await;
    let (status, body) = call(state_with_agent(&base), "GET", "/api/disks/health", None).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["smartctlAvailable"], false);
    assert!(body["error"]
        .as_str()
        .unwrap()
        .contains("ZFS is not available"));
    assert!(body["disks"].is_array());
}

// ---- VM delete (FR-VMT support) -------------------------------------------

#[tokio::test]
async fn vm_delete_fails_closed_when_vmd_is_absent() {
    // R-019: no vmd means no live report, so a delete must be refused before
    // it reaches the agent. The old code fell through to the dataset destroy.
    let uris: Arc<std::sync::Mutex<Vec<String>>> = Arc::new(std::sync::Mutex::new(Vec::new()));
    let recorder = uris.clone();
    let app = Router::new().route(
        "/api/v1/datasets/{*rest}",
        axum::routing::delete(move |req: Request<Body>| {
            let recorder = recorder.clone();
            async move {
                let line = format!("{} {}", req.method(), req.uri());
                recorder.lock().unwrap().push(line);
                (StatusCode::OK, Json(json!({ "status": "destroyed" })))
            }
        }),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });
    let state = state_with_agent(&format!("http://{addr}"));

    let spec = vm_spec("drill-vm");
    state.vms.create(spec).expect("seed record");

    let (status, _body) = call(
        state.clone(),
        "DELETE",
        "/api/virt/vms/drill-vm?confirm=drill-vm",
        None,
    )
    .await;
    assert_eq!(
        status,
        StatusCode::SERVICE_UNAVAILABLE,
        "no vmd in this harness: fail closed"
    );
    assert!(
        uris.lock().unwrap().is_empty(),
        "the dataset must not be destroyed without a live report"
    );
    assert!(state.vms.get("drill-vm").is_some(), "the record survives");
}

fn vm_spec(name: &str) -> naslos_vmd::model::VmSpec {
    naslos_vmd::model::VmSpec {
        name: name.into(),
        pool: "tank".into(),
        cpu: 1,
        mem_mib: 256,
        autostart: false,
        firmware: naslos_vmd::model::Firmware::default(),
        secure_boot: false,
        tpm: false,
        desired: naslos_vmd::model::DesiredState::default(),
        disk: naslos_vmd::model::DiskSpec {
            size_gb: 2,
            ..Default::default()
        },
        net: naslos_vmd::model::NetSpec::default(),
        cloud_init: None,
        iso: None,
    }
}

#[tokio::test]
async fn vm_delete_destroys_the_dataset_recursively() {
    // A VM dataset owns its snapshots, so the delete must pass
    // recursive=true: a non-recursive destroy fails with "filesystem has
    // children" the moment the VM ever had one. vmd reports the VM stopped,
    // so the fail-closed guard lets the destroy through.
    let uris: Arc<std::sync::Mutex<Vec<String>>> = Arc::new(std::sync::Mutex::new(Vec::new()));
    let recorder = uris.clone();
    let agent = Router::new().route(
        "/api/v1/datasets/{*rest}",
        axum::routing::delete(move |req: Request<Body>| {
            let recorder = recorder.clone();
            async move {
                let line = format!("{} {}", req.method(), req.uri());
                recorder.lock().unwrap().push(line);
                (StatusCode::OK, Json(json!({ "status": "destroyed" })))
            }
        }),
    );
    let agent_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let agent_addr = agent_listener.local_addr().unwrap();
    tokio::spawn(async move {
        axum::serve(agent_listener, agent).await.unwrap();
    });

    let vmd = Router::new()
        .route(
            "/api/v1/vms",
            get(|| async {
                Json(json!([{
                    "name": "drill-vm",
                    "state": "stopped",
                    "pid": null,
                    "vncPort": null,
                    "vncPassword": "",
                    "cpuPercent": 0.0,
                    "memUsedMiB": 0,
                    "unexpectedExit": false,
                    "lastError": ""
                }]))
            }),
        )
        .route(
            "/api/v1/vms/config",
            put(|| async { Json(json!({ "revision": "test" })) }),
        );
    let vmd_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let vmd_addr = vmd_listener.local_addr().unwrap();
    tokio::spawn(async move {
        axum::serve(vmd_listener, vmd).await.unwrap();
    });

    let state = state_with_agent_and_vmd(
        &format!("http://{agent_addr}"),
        &format!("http://{vmd_addr}"),
    );
    state.vms.create(vm_spec("drill-vm")).expect("seed record");

    let (status, _body) = call(
        state,
        "DELETE",
        "/api/virt/vms/drill-vm?confirm=drill-vm",
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let uris = uris.lock().unwrap();
    let destroy = uris
        .iter()
        .find(|u| u.starts_with("DELETE /api/v1/datasets/tank/vms/drill-vm"))
        .expect("the agent must receive the dataset destroy");
    assert!(
        destroy.contains("recursive=true"),
        "the VM dataset destroy must be recursive (snapshots belong to the VM), got: {destroy}"
    );
}

#[tokio::test]
async fn scrub_schedule_reads_pool_health_before_starting_the_scrub() {
    // The agent's `GET /api/v1/pools/{pool}` returns a PoolHealth object, not a
    // `{"status": ...}` map. Decoding it the wrong way fails every tick, so the
    // schedule never starts a scrub and never reports a result.
    let base = spawn_mock(MockAgent {
        default: (
            200,
            json!({
                "name": "tank",
                "state": "ONLINE",
                "scan": "none requested",
                "errors": "No known data errors",
                "config": [],
                "ioStats": {}
            }),
        ),
        pools: None,
    })
    .await;
    let state = state_with_agent(&base);
    let now = chrono::Utc::now();
    state
        .storage_schedules
        .put(StorageSchedule {
            id: "scrubtest".to_string(),
            kind: ScheduleKind::Scrub,
            target: "tank".to_string(),
            cadence: Cadence::Daily,
            run_at: "02:30".to_string(),
            enabled: true,
            next_run: Some(now - chrono::Duration::seconds(1)),
            ..Default::default()
        })
        .unwrap();

    run_due_schedules(&state, now).await;

    let saved = state.storage_schedules.get("scrubtest").unwrap();
    assert_eq!(
        saved.last_result, "started",
        "the schedule must read pool health and start the scrub"
    );
}

fn scrub_schedule(id: &str, now: chrono::DateTime<chrono::Utc>) -> StorageSchedule {
    StorageSchedule {
        id: id.to_string(),
        kind: ScheduleKind::Scrub,
        target: "tank".to_string(),
        cadence: Cadence::Daily,
        run_at: "02:30".to_string(),
        enabled: true,
        next_run: Some(now),
        ..Default::default()
    }
}

#[tokio::test]
async fn scrub_schedule_resolves_a_finished_scrub_from_the_scan_field() {
    // `PoolHealth.scan` is already the parsed `scan:` value (e.g. "scrub
    // repaired ..."). Running it through the raw-status parser a second time
    // yields "" and leaves the schedule stuck on `started` forever.
    let base = spawn_mock(MockAgent {
        default: (
            200,
            json!({
                "name": "tank",
                "state": "ONLINE",
                "scan": "scrub repaired 0B in 00:01:23 with 0 errors on Sun Jan  4 02:00:00 2026",
                "errors": "No known data errors",
                "config": [],
                "ioStats": {}
            }),
        ),
        pools: None,
    })
    .await;
    let state = state_with_agent(&base);
    let now = chrono::Utc::now();
    let mut entry = scrub_schedule("scrubdone", now + chrono::Duration::hours(1));
    entry.last_result = "started".to_string();
    state.storage_schedules.put(entry).unwrap();

    run_due_schedules(&state, now).await;

    let saved = state.storage_schedules.get("scrubdone").unwrap();
    assert_eq!(saved.last_result, "ok");
}

#[tokio::test]
async fn scrub_schedule_does_not_alert_job_failure_for_data_errors() {
    // A scheduled scrub that finishes with data errors is reported once by the
    // health watcher's `scrub_error` (FR-ALT-12). The schedule must record the
    // failed outcome for the pool page but must not also emit `job_failure`
    // (FR-ALT-13), so one dirty scrub produces one alert.
    let dirty = "scrub repaired 4K in 00:10:00 with 3 errors on Mon Jan  5 02:00:00 2026";
    let base = spawn_mock(MockAgent {
        default: (
            200,
            json!({
                "name": "tank",
                "state": "ONLINE",
                "scan": dirty,
                "errors": "3 errors",
                "config": [],
                "ioStats": {}
            }),
        ),
        pools: None,
    })
    .await;
    let state = state_with_agent(&base);
    let now = chrono::Utc::now();
    let mut entry = scrub_schedule("scrubdirty", now + chrono::Duration::hours(1));
    entry.last_result = "started".to_string();
    state.storage_schedules.put(entry).unwrap();

    run_due_schedules(&state, now).await;

    let saved = state.storage_schedules.get("scrubdirty").unwrap();
    assert_eq!(saved.last_result, "failed", "the pool page still shows it");
    assert_eq!(saved.last_error, dirty);
    // The health watcher owns the single alert for this same scan line.
    assert_eq!(
        naslos_api::health_watch::scrub_step(dirty, None)
            .alert
            .as_deref(),
        Some(dirty),
        "scrub_error must still fire exactly once"
    );
    // And the schedule's classification records only the failed result, never
    // a job failure: one dirty scrub produces exactly one alert (`scrub_error`).
    assert_eq!(
        naslos_api::server::storage_schedules::scrub_completion(dirty)
            .expect("finished")
            .result,
        "failed"
    );
}

#[tokio::test]
async fn scrub_schedule_does_not_restart_a_running_scrub() {
    let posts = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let counter = posts.clone();
    let app = Router::new()
        .route(
            "/api/v1/pools/{pool}",
            get(|| async {
                Json(json!({
                    "name": "tank",
                    "state": "ONLINE",
                    "scan": "scrub in progress since Sun Jan  4 01:00:00 2026",
                    "errors": "No known data errors",
                    "config": [],
                    "ioStats": {}
                }))
            }),
        )
        .route(
            "/api/v1/pools/{pool}/scrub",
            post(move || {
                let counter = counter.clone();
                async move {
                    counter.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                    (StatusCode::OK, Json(json!({ "status": "scrub started" })))
                }
            }),
        );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });
    let state = state_with_agent(&format!("http://{addr}"));
    let now = chrono::Utc::now();
    let mut entry = scrub_schedule("scrubrunning", now - chrono::Duration::seconds(1));
    entry.last_result = "started".to_string();
    state.storage_schedules.put(entry).unwrap();

    run_due_schedules(&state, now).await;

    assert_eq!(
        posts.load(std::sync::atomic::Ordering::SeqCst),
        0,
        "a running scrub must not be restarted"
    );
    let saved = state.storage_schedules.get("scrubrunning").unwrap();
    assert_eq!(saved.last_result, "started");
    assert!(saved.next_run.unwrap() > now);
}

// ---- scheduled snapshots -------------------------------------------------

#[tokio::test]
async fn snapshot_schedule_tags_atomically_and_records_a_create_failure() {
    let created_body = Arc::new(std::sync::Mutex::new(Value::Null));
    let deleted = Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
    let created_post = created_body.clone();
    let deleted_delete = deleted.clone();

    let app = Router::new()
        .route(
            "/api/v1/snapshots/{*dataset}",
            get(|| async { Json(json!([])) })
                .post(move |Json(body): Json<Value>| {
                    *created_post.lock().unwrap() = body;
                    async move {
                        (
                            StatusCode::INTERNAL_SERVER_ERROR,
                            Json(json!({ "error": "snapshot failed" })),
                        )
                    }
                })
                .delete(
                    move |Path(dataset): Path<String>,
                          Query(query): Query<HashMap<String, String>>| async move {
                        let name = query.get("name").cloned().unwrap_or_default();
                        deleted_delete
                            .lock()
                            .unwrap()
                            .push(format!("{dataset}@{name}"));
                        Json(json!({ "status": "snapshot destroyed" }))
                    },
                ),
        )
        .route(
            "/api/v1/snapshot-properties/{*dataset}",
            put(|| async { StatusCode::OK }),
        );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });

    let state = state_with_agent(&format!("http://{addr}"));
    let now = chrono::Utc::now();
    state
        .storage_schedules
        .put(StorageSchedule {
            id: "snaptest".to_string(),
            kind: ScheduleKind::Snapshot,
            target: "tank/data".to_string(),
            cadence: Cadence::Daily,
            run_at: "02:30".to_string(),
            recursive: true,
            enabled: true,
            next_run: Some(now - chrono::Duration::seconds(1)),
            ..Default::default()
        })
        .unwrap();

    run_due_schedules(&state, now).await;

    // The schedule property travels in the same create request; there is no
    // second untagged state and therefore nothing to clean up.
    let body = created_body.lock().unwrap().clone();
    assert_eq!(body["schedule"], "snaptest");
    assert_eq!(body["recursive"], true);
    assert!(!body["name"].as_str().unwrap_or_default().is_empty());

    let saved = state.storage_schedules.get("snaptest").unwrap();
    assert_eq!(saved.last_result, "failed");
    assert!(
        saved.last_error.contains("snapshot failed"),
        "{}",
        saved.last_error
    );
    assert!(
        deleted.lock().unwrap().is_empty(),
        "an atomic create failure creates nothing to delete"
    );
}

#[tokio::test]
async fn snapshot_schedule_falls_back_when_an_old_agent_ignores_the_field() {
    let created = Arc::new(std::sync::Mutex::new(Value::Null));
    let tagged = Arc::new(std::sync::Mutex::new(Value::Null));
    let seen = Arc::new(std::sync::Mutex::new(false));
    let created_post = created.clone();
    let tagged_put = tagged.clone();
    let observed_put = seen.clone();

    let observed_get = seen.clone();
    let created_get = created.clone();
    let app = Router::new()
        .route(
            "/api/v1/snapshots/{*dataset}",
            post(move |Json(body): Json<Value>| {
                *created_post.lock().unwrap() = body;
                async move { Json(json!({ "status": "snapshot created" })) }
            }),
        )
        .route(
            "/api/v1/snapshot-properties/{*dataset}",
            get(move || {
                let body = if *observed_get.lock().unwrap() {
                    let name = created_get
                        .lock()
                        .unwrap()
                        .get("name")
                        .and_then(Value::as_str)
                        .unwrap_or_default()
                        .to_string();
                    json!([{ "path": format!("tank/data@{name}"), "schedule": "snaptest" }])
                } else {
                    json!([])
                };
                async move { Json(body) }
            })
            .put(move |Json(body): Json<Value>| {
                *tagged_put.lock().unwrap() = body;
                *observed_put.lock().unwrap() = true;
                async move { StatusCode::OK }
            }),
        );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });

    let state = state_with_agent(&format!("http://{addr}"));
    let now = chrono::Utc::now();
    state
        .storage_schedules
        .put(StorageSchedule {
            id: "snaptest".to_string(),
            kind: ScheduleKind::Snapshot,
            target: "tank/data".to_string(),
            cadence: Cadence::Daily,
            run_at: "02:30".to_string(),
            recursive: false,
            enabled: true,
            next_run: Some(now - chrono::Duration::seconds(1)),
            ..Default::default()
        })
        .unwrap();

    run_due_schedules(&state, now).await;

    assert_eq!(created.lock().unwrap()["schedule"], "snaptest");
    let tagged = tagged.lock().unwrap().clone();
    assert_eq!(tagged["schedule"], "snaptest", "fallback property write");
    assert_eq!(tagged["recursive"], false);
    assert_eq!(
        state.storage_schedules.get("snaptest").unwrap().last_result,
        "ok"
    );
}

#[tokio::test]
async fn snapshot_schedule_removes_a_proven_untagged_snapshot() {
    let created = Arc::new(std::sync::Mutex::new(Value::Null));
    let deleted = Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
    let created_post = created.clone();
    let created_get = created.clone();
    let deleted_delete = deleted.clone();

    let app =
        Router::new()
            .route(
                "/api/v1/snapshots/{*dataset}",
                post(move |Json(body): Json<Value>| {
                    *created_post.lock().unwrap() = body;
                    async move { Json(json!({ "status": "snapshot created" })) }
                })
                .delete(
                    move |Path(dataset): Path<String>,
                          Query(query): Query<HashMap<String, String>>| async move {
                        let name = query.get("name").cloned().unwrap_or_default();
                        deleted_delete
                            .lock()
                            .unwrap()
                            .push(format!("{dataset}@{name}"));
                        Json(json!({ "status": "snapshot destroyed" }))
                    },
                ),
            )
            .route(
                "/api/v1/snapshot-properties/{*dataset}",
                get(move || {
                    let name = created_get
                        .lock()
                        .unwrap()
                        .get("name")
                        .and_then(Value::as_str)
                        .unwrap_or_default()
                        .to_string();
                    async move {
                        Json(json!([{ "path": format!("tank/data@{name}"), "schedule": "" }]))
                    }
                })
                .put(|| async {
                    (
                        StatusCode::INTERNAL_SERVER_ERROR,
                        Json(json!({ "error": "property write failed" })),
                    )
                }),
            );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });

    let state = state_with_agent(&format!("http://{addr}"));
    let now = chrono::Utc::now();
    state
        .storage_schedules
        .put(StorageSchedule {
            id: "snaptest".to_string(),
            kind: ScheduleKind::Snapshot,
            target: "tank/data".to_string(),
            cadence: Cadence::Daily,
            run_at: "02:30".to_string(),
            recursive: false,
            enabled: true,
            next_run: Some(now - chrono::Duration::seconds(1)),
            ..Default::default()
        })
        .unwrap();

    run_due_schedules(&state, now).await;

    let name = created
        .lock()
        .unwrap()
        .get("name")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_string();
    assert_eq!(
        deleted.lock().unwrap().clone(),
        vec![format!("tank/data@{name}")],
        "a snapshot proven untagged is removed once"
    );
    let saved = state.storage_schedules.get("snaptest").unwrap();
    assert_eq!(saved.last_result, "failed");
    assert!(saved.last_error.contains("removed untagged snapshot"));
}

#[tokio::test]
async fn snapshot_schedule_never_deletes_when_the_ownership_read_fails() {
    let posts = Arc::new(std::sync::Mutex::new(0usize));
    let deleted = Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
    let posts_post = posts.clone();
    let deleted_delete = deleted.clone();

    let app =
        Router::new()
            .route(
                "/api/v1/snapshots/{*dataset}",
                post(move || {
                    *posts_post.lock().unwrap() += 1;
                    async move { Json(json!({ "status": "snapshot created" })) }
                })
                .delete(
                    move |Path(dataset): Path<String>,
                          Query(query): Query<HashMap<String, String>>| async move {
                        let name = query.get("name").cloned().unwrap_or_default();
                        deleted_delete
                            .lock()
                            .unwrap()
                            .push(format!("{dataset}@{name}"));
                        Json(json!({ "status": "snapshot destroyed" }))
                    },
                ),
            )
            .route(
                "/api/v1/snapshot-properties/{*dataset}",
                get(|| async {
                    (
                        StatusCode::INTERNAL_SERVER_ERROR,
                        Json(json!({ "error": "metadata read failed" })),
                    )
                }),
            );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });

    let state = state_with_agent(&format!("http://{addr}"));
    let now = chrono::Utc::now();
    state
        .storage_schedules
        .put(StorageSchedule {
            id: "snaptest".to_string(),
            kind: ScheduleKind::Snapshot,
            target: "tank/data".to_string(),
            cadence: Cadence::Daily,
            run_at: "02:30".to_string(),
            recursive: false,
            enabled: true,
            next_run: Some(now - chrono::Duration::seconds(1)),
            ..Default::default()
        })
        .unwrap();

    run_due_schedules(&state, now).await;
    run_due_schedules(&state, now).await;

    assert!(
        deleted.lock().unwrap().is_empty(),
        "an unprovable read must not delete the recovery point"
    );
    assert_eq!(
        *posts.lock().unwrap(),
        1,
        "the ownership failure is non-retryable"
    );
    let saved = state.storage_schedules.get("snaptest").unwrap();
    assert_eq!(saved.last_result, "failed");
    assert!(saved.last_error.contains("left in place"));
}

#[tokio::test]
async fn recursive_schedule_removes_every_proven_untagged_descendant_once() {
    let posts = Arc::new(std::sync::Mutex::new(0usize));
    let recursive = Arc::new(std::sync::Mutex::new(false));
    let created_name = Arc::new(std::sync::Mutex::new(String::new()));
    let deleted = Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
    let posts_post = posts.clone();
    let recursive_post = recursive.clone();
    let created_post = created_name.clone();
    let deleted_delete = deleted.clone();
    let created_get = created_name.clone();

    let app =
        Router::new()
            .route(
                "/api/v1/snapshots/{*dataset}",
                post(move |Json(body): Json<Value>| {
                    *posts_post.lock().unwrap() += 1;
                    *recursive_post.lock().unwrap() = body
                        .get("recursive")
                        .and_then(Value::as_bool)
                        .unwrap_or(false);
                    *created_post.lock().unwrap() = body
                        .get("name")
                        .and_then(Value::as_str)
                        .unwrap_or_default()
                        .to_string();
                    async move { Json(json!({ "status": "snapshot created" })) }
                })
                .delete(
                    move |Path(dataset): Path<String>,
                          Query(query): Query<HashMap<String, String>>| async move {
                        let name = query.get("name").cloned().unwrap_or_default();
                        deleted_delete
                            .lock()
                            .unwrap()
                            .push(format!("{dataset}@{name}"));
                        Json(json!({ "status": "snapshot destroyed" }))
                    },
                ),
            )
            .route(
                "/api/v1/snapshot-properties/{*dataset}",
                get(move || {
                    let name = created_get.lock().unwrap().clone();
                    async move {
                        Json(json!([
                            { "path": format!("tank/data@{name}"), "schedule": "" },
                            { "path": format!("tank/data/child@{name}"), "schedule": "" }
                        ]))
                    }
                })
                .put(|| async {
                    (
                        StatusCode::INTERNAL_SERVER_ERROR,
                        Json(json!({ "error": "property write failed" })),
                    )
                }),
            );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });

    let state = state_with_agent(&format!("http://{addr}"));
    let now = chrono::Utc::now();
    state
        .storage_schedules
        .put(StorageSchedule {
            id: "snaptest".to_string(),
            kind: ScheduleKind::Snapshot,
            target: "tank/data".to_string(),
            cadence: Cadence::Daily,
            run_at: "02:30".to_string(),
            recursive: true,
            enabled: true,
            next_run: Some(now - chrono::Duration::seconds(1)),
            ..Default::default()
        })
        .unwrap();

    run_due_schedules(&state, now).await;
    run_due_schedules(&state, now).await;

    assert!(*recursive.lock().unwrap(), "the recursive flag is sent");
    assert_eq!(
        *posts.lock().unwrap(),
        1,
        "the recursive ownership failure is non-retryable"
    );
    assert_eq!(
        deleted.lock().unwrap().len(),
        2,
        "root and descendant untagged snapshots are removed"
    );
    let saved = state.storage_schedules.get("snaptest").unwrap();
    assert_eq!(saved.last_result, "failed");
}

#[tokio::test]
async fn non_recursive_parent_and_child_schedules_do_not_claim_each_others_snapshot() {
    let names = Arc::new(std::sync::Mutex::new(HashMap::<String, String>::new()));
    let deleted = Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
    let names_post = names.clone();
    let names_get = names.clone();
    let deleted_delete = deleted.clone();

    let app =
        Router::new()
            .route(
                "/api/v1/snapshots/{*dataset}",
                post(
                    move |Path(dataset): Path<String>, Json(body): Json<Value>| {
                        let name = body
                            .get("name")
                            .and_then(Value::as_str)
                            .unwrap_or_default()
                            .to_string();
                        names_post.lock().unwrap().insert(dataset, name);
                        async move { Json(json!({ "status": "snapshot created" })) }
                    },
                )
                .delete(
                    move |Path(dataset): Path<String>,
                          Query(query): Query<HashMap<String, String>>| async move {
                        let name = query.get("name").cloned().unwrap_or_default();
                        deleted_delete
                            .lock()
                            .unwrap()
                            .push(format!("{dataset}@{name}"));
                        Json(json!({ "status": "snapshot destroyed" }))
                    },
                ),
            )
            .route(
                "/api/v1/snapshot-properties/{*dataset}",
                get(move |Path(dataset): Path<String>| {
                    let names = names_get.lock().unwrap().clone();
                    async move {
                        if dataset == "tank/data" {
                            // Both schedules name their snapshot from the same
                            // second, so the child path looks like a descendant of
                            // this run. Only an exact non-recursive match may
                            // claim `tank/data@name`.
                            let name = names
                                .get("tank/data")
                                .cloned()
                                .unwrap_or_else(|| "naslos-collision".to_string());
                            Json(json!([
                                { "path": format!("tank/data@{name}"), "schedule": "parent" },
                                { "path": format!("tank/data/child@{name}"), "schedule": "child" }
                            ]))
                        } else {
                            let name = names
                                .get("tank/data/child")
                                .cloned()
                                .unwrap_or_else(|| "naslos-collision".to_string());
                            Json(json!([
                                { "path": format!("tank/data/child@{name}"), "schedule": "child" }
                            ]))
                        }
                    }
                })
                .put(|| async {
                    (
                        StatusCode::INTERNAL_SERVER_ERROR,
                        Json(json!({ "error": "unexpected property write" })),
                    )
                }),
            );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });

    let state = state_with_agent(&format!("http://{addr}"));
    let now = chrono::Utc::now();
    for (id, target) in [("parent", "tank/data"), ("child", "tank/data/child")] {
        state
            .storage_schedules
            .put(StorageSchedule {
                id: id.to_string(),
                kind: ScheduleKind::Snapshot,
                target: target.to_string(),
                cadence: Cadence::Daily,
                run_at: "02:30".to_string(),
                recursive: false,
                enabled: true,
                next_run: Some(now - chrono::Duration::seconds(1)),
                ..Default::default()
            })
            .unwrap();
    }

    run_due_schedules(&state, now).await;

    assert!(
        deleted.lock().unwrap().is_empty(),
        "a healthy sibling snapshot must never be removed"
    );
    assert_eq!(
        state.storage_schedules.get("parent").unwrap().last_result,
        "ok"
    );
    assert_eq!(
        state.storage_schedules.get("child").unwrap().last_result,
        "ok"
    );
}

// ---- zvols ---------------------------------------------------------------

async fn record_zvol_request(
    requests: Arc<std::sync::Mutex<Vec<String>>>,
    req: Request<Body>,
) -> (StatusCode, Json<Value>) {
    let (parts, body) = req.into_parts();
    let bytes = body.collect().await.unwrap().to_bytes();
    let mut line = format!("{} {}", parts.method, parts.uri);
    if !bytes.is_empty() {
        line.push_str(&format!(" | {}", String::from_utf8_lossy(&bytes)));
    }
    requests.lock().unwrap().push(line);
    let body = if parts.method == axum::http::Method::GET {
        json!([])
    } else {
        json!({ "status": "ok" })
    };
    (StatusCode::OK, Json(body))
}

/// A mock agent that records every zvol request and always answers 200.
async fn spawn_zvol_recorder() -> (String, Arc<std::sync::Mutex<Vec<String>>>) {
    let requests = Arc::new(std::sync::Mutex::new(Vec::new()));
    let app = Router::new()
        .route(
            "/api/v1/pools",
            get(|| async {
                Json(json!([{
                    "name": "tank", "size": "10G", "alloc": "1G", "free": "9G",
                    "health": "ONLINE", "topology": "", "disks": [], "mountpoint": ""
                }]))
            }),
        )
        .route(
            "/api/v1/zvols",
            axum::routing::any({
                let requests = requests.clone();
                move |req: Request<Body>| record_zvol_request(requests.clone(), req)
            }),
        );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });
    (format!("http://{addr}"), requests)
}

fn zvol_requests(requests: &Arc<std::sync::Mutex<Vec<String>>>) -> Vec<String> {
    requests.lock().unwrap().clone()
}

#[tokio::test]
async fn zvol_create_sends_the_validated_full_name_and_options() {
    let (base, requests) = spawn_zvol_recorder().await;
    let (status, body) = call(
        state_with_agent(&base),
        "POST",
        "/api/zvols",
        Some(json!({
            "pool": "tank",
            "name": "targets/vol1",
            "size": "10G",
            "options": { "volblocksize": "16K", "compression": "zstd" }
        })),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED);
    assert_eq!(body["name"], "tank/targets/vol1");
    let requests = zvol_requests(&requests);
    assert_eq!(requests.len(), 1, "{requests:?}");
    assert!(
        requests[0].starts_with("POST /api/v1/zvols | "),
        "{requests:?}"
    );
    assert!(
        requests[0].contains(r#""name":"tank/targets/vol1""#),
        "{requests:?}"
    );
    assert!(requests[0].contains(r#""size":"10G""#), "{requests:?}");
    assert!(
        requests[0].contains(r#""volblocksize":"16K""#),
        "{requests:?}"
    );
}

#[tokio::test]
async fn zvol_create_rejects_dataset_options_and_bad_sizes_before_the_agent() {
    let cases = [
        json!({ "pool": "tank", "name": "vol", "size": "10G", "options": { "recordsize": "128K" } }),
        json!({ "pool": "tank", "name": "vol", "size": "10G", "options": { "volsize": "10G" } }),
        json!({ "pool": "tank", "name": "vol", "size": "lots" }),
        json!({ "pool": "tank", "name": "../vol", "size": "10G" }),
        json!({ "pool": "-f", "name": "vol", "size": "10G" }),
        json!({ "pool": "tank", "name": "vol", "size": "10G", "options": { "volblocksize": "3M" } }),
    ];
    for body in cases {
        let (base, requests) = spawn_zvol_recorder().await;
        let (status, _b) = call(
            state_with_agent(&base),
            "POST",
            "/api/zvols",
            Some(body.clone()),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
        assert!(zvol_requests(&requests).is_empty(), "{body}");
    }
}

#[tokio::test]
async fn zvol_list_passes_the_pool_filter() {
    let (base, requests) = spawn_zvol_recorder().await;
    let state = state_with_agent(&base);

    let (status, _b) = call(state.clone(), "GET", "/api/zvols", None).await;
    assert_eq!(status, StatusCode::OK);
    let (status, _b) = call(state.clone(), "GET", "/api/zvols?pool=tank", None).await;
    assert_eq!(status, StatusCode::OK);
    let (status, _b) = call(state, "GET", "/api/zvols?pool=-f", None).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);

    let requests = zvol_requests(&requests);
    assert_eq!(requests.len(), 2, "{requests:?}");
    assert_eq!(requests[0], "GET /api/v1/zvols");
    assert_eq!(requests[1], "GET /api/v1/zvols?pool=tank");
}

#[tokio::test]
async fn zvol_resize_validates_and_forwards_the_name() {
    let (base, requests) = spawn_zvol_recorder().await;
    let state = state_with_agent(&base);

    let (status, body) = call(
        state.clone(),
        "PUT",
        "/api/zvols?name=tank/vol",
        Some(json!({ "size": "20G" })),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["name"], "tank/vol");

    let (status, _b) = call(
        state.clone(),
        "PUT",
        "/api/zvols?name=tank/vol",
        Some(json!({ "size": "lots" })),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    let (status, _b) = call(state, "PUT", "/api/zvols", Some(json!({ "size": "20G" }))).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);

    let requests = zvol_requests(&requests);
    assert_eq!(requests.len(), 1, "{requests:?}");
    assert_eq!(
        requests[0],
        "PUT /api/v1/zvols?name=tank%2Fvol | {\"size\":\"20G\"}"
    );
}

#[tokio::test]
async fn zvol_delete_requires_confirmation_matching_the_name() {
    let (base, requests) = spawn_zvol_recorder().await;
    let state = state_with_agent(&base);

    let (status, _b) = call(state.clone(), "DELETE", "/api/zvols?name=tank/vol", None).await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "no confirm");
    let (status, _b) = call(
        state.clone(),
        "DELETE",
        "/api/zvols?name=tank/vol&confirm=tank/other",
        None,
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "wrong confirm");
    assert!(zvol_requests(&requests).is_empty());

    let (status, body) = call(
        state,
        "DELETE",
        "/api/zvols?name=tank/vol&confirm=tank/vol",
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["name"], "tank/vol");
    let requests = zvol_requests(&requests);
    assert_eq!(requests.len(), 1, "{requests:?}");
    assert_eq!(
        requests[0],
        "DELETE /api/v1/zvols?name=tank%2Fvol&confirm=tank%2Fvol"
    );
}

#[tokio::test]
async fn zvol_refusals_from_the_agent_are_forwarded() {
    let app = Router::new().route(
        "/api/v1/zvols",
        axum::routing::any(|| async {
            (
                StatusCode::BAD_REQUEST,
                Json(json!({ "error": "zvol tank/vol is in use (held by dm-0)" })),
            )
        }),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });
    let state = state_with_agent(&format!("http://{addr}"));

    let (status, body) = call(
        state,
        "DELETE",
        "/api/zvols?name=tank/vol&confirm=tank/vol",
        None,
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert!(body["error"].as_str().unwrap().contains("in use"), "{body}");
}

#[tokio::test]
async fn zvols_without_an_agent_are_502() {
    let state = Arc::new(AppState {
        proxy_secret: SECRET.to_string(),
        trusted_cidrs: vec![Cidr::parse("0.0.0.0/0").unwrap()],
        audit: naslos_api::audit::AuditLog::for_test(),
        metrics: Manager::new(),
        talos: None,
        agent: None,
        vmd: None,
        files: None,
        files_config_error: None,
        vms: std::sync::Arc::new(naslos_api::virt::Store::new("")),
        shares: std::sync::Mutex::new(SharesManager::new("", "/var/mnt")),
        samba_users: std::sync::Mutex::new(SambaUserStore::new("")),
        charts: None,
        catalog: std::sync::Arc::new(naslos_api::state::CatalogHolder::new()),
        app_manager: None,
        app_jobs: std::sync::Arc::new(naslos_api::server::app_jobs::AppJobManager::new()),
        base_domain: String::new(),
        providers: std::sync::Arc::new(naslos_api::providers::Registry::load("")),
        domains: std::sync::Arc::new(naslos_api::certs::Store::new("")),
        certs: None,
        sso: None,
        kube: None,
        sso_domains: Vec::new(),
        apps_namespace: "naslos-apps".to_string(),
        ddns: None,
        notifications: std::sync::Arc::new(naslos_api::notifications::Manager::new("")),
        webhook: std::sync::Arc::new(naslos_api::webhook::Manager::new("")),
        smtp: std::sync::Arc::new(naslos_api::smtp::Manager::new("")),
        syslog: std::sync::Arc::new(naslos_api::syslog::Manager::new("")),
        alert_policy: std::sync::Arc::new(naslos_api::alert_policy::Store::new("")),
        spare_autoreplace: std::sync::Arc::new(naslos_api::spare_autoreplace::Store::new("")),
        network: naslos_api::network::Manager::new(
            "",
            std::sync::Arc::new(naslos_api::network::UnavailableNode),
        ),
        datasets_registry: std::sync::Arc::new(naslos_api::datasets::Registry::new("", "")),
        node_settings: std::sync::Arc::new(naslos_api::node_settings::Store::new("")),
        ai_net: naslos_api::ai::AiNetConfig::default(),
        rag: Arc::new(naslos_api::rag::RagManager::new()),
        remote_access: naslos_api::remote_access::Manager::unavailable(),
        account_preferences: std::sync::Arc::new(
            naslos_api::account_preferences::Preferences::new(""),
        ),
        ups: std::sync::Arc::new(naslos_api::ups::Runtime::new(
            naslos_api::node_settings::UpsSettings::default(),
        )),
        smart_selftests: std::sync::Arc::new(naslos_api::smart_selftest_schedule::Store::new("")),
        buddy: std::sync::Arc::new(naslos_api::server::buddy::BuddyManager::new(None)),
        buddy_jobs: std::sync::Arc::new(naslos_api::server::buddy_send::BuddyJobManager::new()),
        buddy_schedules: std::sync::Arc::new(
            naslos_api::server::buddy_schedules::ScheduleStore::new(""),
        ),
        cloud: Some(std::sync::Arc::new(naslos_api::cloud::Cloud::for_test())),
        identity: None,
        account_guard: Default::default(),
        external_directory: naslos_api::directory::Store::disabled(),
        storage_schedules: std::sync::Arc::new(
            naslos_api::server::storage_schedules::StorageScheduleStore::new(""),
        ),
        replication_jobs: std::sync::Arc::new(
            naslos_api::server::replication::ReplicationJobManager::new(),
        ),
        system: naslos_api::system::Config::default(),
        updates: None,
        mcp: naslos_api::mcp::McpState::for_test(),
        reporting: Arc::new(naslos_api::reporting::Reporter::disabled()),
        setup: Arc::new(naslos_api::server::setup::SetupState::for_test()),
        share_links: Arc::new(naslos_api::share_links::Store::for_test()),
        share_runtime: Arc::new(naslos_api::share_links::Runtime::for_test()),
        search_runtime: Arc::new(naslos_api::search::SearchRuntime::for_test()),
    });
    let (status, _b) = call(state, "GET", "/api/zvols", None).await;
    assert_eq!(status, StatusCode::BAD_GATEWAY);
}

// ---- dataset encryption (FR-ENC-05) -----------------------------------------

/// A mock agent that records every dataset/encryption request and answers as a
/// dataset listing, an encryption status or a create.
async fn record_encryption_request(
    requests: Arc<std::sync::Mutex<Vec<String>>>,
    req: Request<Body>,
) -> (StatusCode, Json<Value>) {
    let (parts, body) = req.into_parts();
    let bytes = body.collect().await.unwrap().to_bytes();
    let mut line = format!("{} {}", parts.method, parts.uri);
    if !bytes.is_empty() {
        line.push_str(&format!(" | {}", String::from_utf8_lossy(&bytes)));
    }
    requests.lock().unwrap().push(line);
    let path = parts.uri.path().to_string();
    let body = if path.contains("/encryption/change-key") {
        let target = if String::from_utf8_lossy(&bytes).contains("\"keyformat\":\"passphrase\"") {
            "passphrase"
        } else {
            "raw"
        };
        json!({
            "status": "key rotated", "name": "tank/media",
            "keyFormat": target, "keystatus": "available"
        })
    } else if path.contains("/encryption/status/") {
        // Fixtures: a "child" inherits tank/locked's key and reports no
        // keyformat of its own; a "locked" dataset is a passphrase root; the
        // rest are available passphrase roots.
        if path.contains("child") {
            json!({
                "name": "tank/child", "encryption": "aes-256-gcm",
                "keystatus": "unavailable", "encryptionRoot": "tank/locked",
                "keyFormat": "", "mounted": false
            })
        } else {
            let keystatus = if path.contains("locked") {
                "unavailable"
            } else {
                "available"
            };
            let name = if path.contains("locked") {
                "tank/locked"
            } else {
                "tank/media"
            };
            json!({
                "name": name, "encryption": "aes-256-gcm",
                "keystatus": keystatus, "encryptionRoot": name,
                "keyFormat": "passphrase", "mounted": false
            })
        }
    } else if path.ends_with("/api/v1/datasets") && parts.method == axum::http::Method::GET {
        json!([])
    } else {
        json!({ "status": "ok" })
    };
    (StatusCode::OK, Json(body))
}

async fn spawn_encryption_recorder() -> (String, Arc<std::sync::Mutex<Vec<String>>>) {
    let requests = Arc::new(std::sync::Mutex::new(Vec::new()));
    let app = Router::new()
        .route(
            "/api/v1/pools",
            get(|| async {
                Json(json!([{
                    "name": "tank", "size": "10G", "alloc": "1G", "free": "9G",
                    "health": "ONLINE", "topology": "", "disks": [], "mountpoint": ""
                }]))
            }),
        )
        .route(
            "/api/v1/datasets",
            axum::routing::any({
                let requests = requests.clone();
                move |req: Request<Body>| record_encryption_request(requests.clone(), req)
            }),
        )
        .route(
            "/api/v1/datasets/{*rest}",
            axum::routing::any({
                let requests = requests.clone();
                move |req: Request<Body>| record_encryption_request(requests.clone(), req)
            }),
        )
        .route(
            "/api/v1/encryption/status/{*rest}",
            get({
                let requests = requests.clone();
                move |req: Request<Body>| record_encryption_request(requests.clone(), req)
            }),
        )
        .route(
            "/api/v1/encryption/unlock",
            post({
                let requests = requests.clone();
                move |req: Request<Body>| record_encryption_request(requests.clone(), req)
            }),
        )
        .route(
            "/api/v1/encryption/change-key",
            post({
                let requests = requests.clone();
                move |req: Request<Body>| record_encryption_request(requests.clone(), req)
            }),
        );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });
    (format!("http://{addr}"), requests)
}

#[tokio::test]
async fn passphrase_create_forwards_the_passphrase_once_to_the_agent() {
    let (base, requests) = spawn_encryption_recorder().await;
    let mut state = state_with_agent(&base);
    // The passphrase path reads no Secret, so no kube client is required.
    Arc::get_mut(&mut state).expect("fresh state").kube = None;
    let (status, body) = call(
        state,
        "POST",
        "/api/datasets",
        Some(json!({
            "pool": "tank", "name": "media",
            "options": { "encryption": "on", "keyformat": "passphrase" },
            "passphrase": "correct horse battery staple"
        })),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    assert_eq!(body["keyformat"], "passphrase");
    assert_eq!(body["rebootRequiresPassphrase"], true);
    assert_eq!(body["passphraseRecoverable"], false);
    // The response never echoes the passphrase.
    assert!(!body.to_string().contains("correct horse"), "{body}");

    let recorded = requests.lock().unwrap().clone();
    let create = recorded
        .iter()
        .find(|line| line.starts_with("POST /api/v1/datasets/tank"))
        .expect("the create reached the agent");
    assert!(
        create.contains("\"passphrase\":\"correct horse battery staple\""),
        "{create}"
    );
    assert!(
        !create.contains("/tank/media?"),
        "the passphrase must not be in the URL: {create}"
    );
}

#[tokio::test]
async fn passphrase_unlock_forwards_the_passphrase_and_an_encrypted_dataset_needs_one() {
    let (base, requests) = spawn_encryption_recorder().await;
    let state = state_with_agent(&base);

    // A passphrase dataset unlocked with no passphrase is refused before the agent.
    let (status, body) = call(
        state.clone(),
        "POST",
        "/api/datasets/unlock",
        Some(json!({ "name": "tank/locked" })),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    assert!(
        body["error"]
            .as_str()
            .unwrap_or_default()
            .contains("passphrase"),
        "{body}"
    );

    let (status, _) = call(
        state,
        "POST",
        "/api/datasets/unlock",
        Some(json!({ "name": "tank/locked", "passphrase": "correct horse battery staple" })),
    )
    .await;
    assert_eq!(status, StatusCode::OK);

    let recorded = requests.lock().unwrap().clone();
    let unlock = recorded
        .iter()
        .find(|line| line.starts_with("POST /api/v1/encryption/unlock"))
        .expect("the unlock reached the agent");
    assert!(unlock.contains("correct horse battery staple"), "{unlock}");
}

#[tokio::test]
async fn a_passphrase_create_without_a_passphrase_is_refused_before_the_agent() {
    let (base, requests) = spawn_encryption_recorder().await;
    let state = state_with_agent(&base);
    let (status, body) = call(
        state,
        "POST",
        "/api/datasets",
        Some(json!({
            "pool": "tank", "name": "media",
            "options": { "encryption": "on", "keyformat": "passphrase" }
        })),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    assert!(
        requests.lock().unwrap().is_empty(),
        "no agent call must run"
    );
}

#[tokio::test]
async fn change_key_to_passphrase_forwards_exactly_once() {
    let (base, requests) = spawn_encryption_recorder().await;
    let state = state_with_agent(&base);

    let (status, body) = call(
        state,
        "POST",
        "/api/datasets/change-key",
        Some(json!({
            "name": "tank/media", "keyformat": "passphrase",
            "passphrase": "correct horse battery staple"
        })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["keyformat"], "passphrase");
    assert_eq!(body["rebootRequiresPassphrase"], true);
    assert_eq!(body["passphraseRecoverable"], false);
    assert!(!body.to_string().contains("correct horse"), "{body}");

    let recorded = requests.lock().unwrap().clone();
    let rotations: Vec<&String> = recorded
        .iter()
        .filter(|line| line.starts_with("POST /api/v1/encryption/change-key"))
        .collect();
    assert_eq!(
        rotations.len(),
        1,
        "exactly one rotation must be sent: {recorded:?}"
    );
    assert!(
        rotations[0].contains("\"keyformat\":\"passphrase\""),
        "{}",
        rotations[0]
    );
}

#[tokio::test]
async fn a_passphrase_sent_with_a_raw_rotation_is_refused_before_the_agent() {
    let (base, requests) = spawn_encryption_recorder().await;
    let state = state_with_agent(&base);
    let (status, body) = call(
        state,
        "POST",
        "/api/datasets/change-key",
        Some(json!({
            "name": "tank/media", "keyformat": "raw",
            "passphrase": "correct horse battery staple"
        })),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    assert!(
        body["error"]
            .as_str()
            .unwrap_or_default()
            .contains("keyformat=passphrase"),
        "{body}"
    );
    assert!(
        !requests
            .lock()
            .unwrap()
            .iter()
            .any(|line| line.contains("/encryption/change-key")),
        "no rotation must reach the agent"
    );
}

#[tokio::test]
async fn a_passphrase_rotation_without_a_passphrase_is_refused_before_the_agent() {
    let (base, requests) = spawn_encryption_recorder().await;
    let state = state_with_agent(&base);
    let (status, body) = call(
        state,
        "POST",
        "/api/datasets/change-key",
        Some(json!({ "name": "tank/media", "keyformat": "passphrase" })),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    assert!(
        body["error"]
            .as_str()
            .unwrap_or_default()
            .contains("passphrase"),
        "{body}"
    );
    // Only the status probe ran; no change-key reached the agent.
    let recorded = requests.lock().unwrap().clone();
    assert!(
        !recorded
            .iter()
            .any(|line| line.contains("/encryption/change-key")),
        "{recorded:?}"
    );
}

#[tokio::test]
async fn change_key_rejects_an_unknown_keyformat_before_the_agent() {
    let (base, requests) = spawn_encryption_recorder().await;
    let state = state_with_agent(&base);
    let (status, body) = call(
        state,
        "POST",
        "/api/datasets/change-key",
        Some(json!({ "name": "tank/media", "keyformat": "hex" })),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    assert!(
        !requests
            .lock()
            .unwrap()
            .iter()
            .any(|line| line.contains("/encryption/change-key")),
        "no rotation must reach the agent"
    );
}

#[tokio::test]
async fn a_passphrase_on_a_non_passphrase_create_is_refused_before_the_agent() {
    let (base, requests) = spawn_encryption_recorder().await;
    let state = state_with_agent(&base);

    // Raw-key plan with a stray passphrase.
    let (status, body) = call(
        state.clone(),
        "POST",
        "/api/datasets",
        Some(json!({
            "pool": "tank", "name": "media",
            "options": { "encryption": "on", "keyformat": "raw" },
            "passphrase": "correct horse battery staple"
        })),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    assert!(
        body["error"]
            .as_str()
            .unwrap_or_default()
            .contains("keyformat=passphrase"),
        "{body}"
    );

    // An unencrypted create with a stray passphrase.
    let (status, body) = call(
        state,
        "POST",
        "/api/datasets",
        Some(json!({
            "pool": "tank", "name": "media",
            "options": {},
            "passphrase": "correct horse battery staple"
        })),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    assert!(
        !requests
            .lock()
            .unwrap()
            .iter()
            .any(|line| line.starts_with("POST /api/v1/datasets/tank")),
        "no create must reach the agent"
    );
}

#[tokio::test]
async fn unlocking_a_child_of_a_passphrase_root_uses_the_root_format() {
    let (base, requests) = spawn_encryption_recorder().await;
    let state = state_with_agent(&base);

    // The child reports no keyformat of its own; the root is passphrase-keyed.
    // Classifying by the child would take the raw (Secret) path and fail.
    let (status, body) = call(
        state,
        "POST",
        "/api/datasets/unlock",
        Some(json!({ "name": "tank/child" })),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    assert!(
        body["error"]
            .as_str()
            .unwrap_or_default()
            .contains("passphrase"),
        "the child must be classified from its passphrase root: {body}"
    );

    let recorded = requests.lock().unwrap().clone();
    assert!(
        recorded
            .iter()
            .any(|line| line.contains("/encryption/status/tank/locked")),
        "the root's status must be read: {recorded:?}"
    );
    assert!(
        !recorded
            .iter()
            .any(|line| line.contains("/encryption/unlock")),
        "no unlock may run without a passphrase: {recorded:?}"
    );
}
