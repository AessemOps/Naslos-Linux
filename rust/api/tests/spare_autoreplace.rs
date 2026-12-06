//! Hot-spare auto-activation end-to-end (FR-STO-13, D4): the health watcher
//! sees a FAULTED leaf and an AVAIL spare, and only after two consecutive
//! passes calls the agent's replace route once. A pool that has not opted in,
//! a pool with a scrub running, or a second tick after the latch is set never
//! replaces.

use axum::body::Body;
use axum::extract::Path;
use axum::http::StatusCode;
use axum::routing::{get, post};
use axum::{Json, Router};
use http_body_util::BodyExt;
use naslos_api::agent::Client as AgentClient;
use naslos_api::health_watch::check_once;
use naslos_api::state::{AppState, Cidr};
use serde_json::{json, Value};
use std::collections::HashSet;
use std::sync::{Arc, Mutex};
use std::time::Duration;

const SECRET: &str = "test-proxy-secret";

/// A mock agent whose pool health, opt-in flag and replace calls a test can
/// drive. `replace_calls` records `old|new` for every replace.
async fn spawn_agent(
    enabled: bool,
    scan: &'static str,
    replace_calls: Arc<Mutex<Vec<String>>>,
) -> String {
    let health = Arc::new(json!({
        "name": "tank",
        "state": "DEGRADED",
        "scan": scan,
        "errors": "No known data errors",
        "config": [{
            "name": "tank",
            "state": "DEGRADED",
            "read": "0", "write": "0", "cksum": "0",
            "devices": [{
                "name": "mirror-0",
                "state": "DEGRADED",
                "read": "0", "write": "0", "cksum": "0",
                "devices": [
                    { "name": "/dev/sdb", "state": "ONLINE", "read": "0", "write": "0", "cksum": "0" },
                    { "name": "/dev/sdc", "state": "FAULTED", "read": "0", "write": "0", "cksum": "0" }
                ]
            }]
        }],
        "spares": [
            { "name": "/dev/sdd", "state": "AVAIL", "read": "0", "write": "0", "cksum": "0" }
        ]
    }));
    let pools = Arc::new(json!([{
        "name": "tank", "size": "10T", "alloc": "1T", "free": "9T", "health": "DEGRADED"
    }]));

    let app = Router::new()
        .route(
            "/api/v1/pools",
            get({
                let pools = pools.clone();
                move || {
                    let pools = pools.clone();
                    async move { Json((*pools).clone()) }
                }
            }),
        )
        .route(
            "/api/v1/pools/{pool}",
            get({
                let health = health.clone();
                move || {
                    let health = health.clone();
                    async move { Json((*health).clone()) }
                }
            }),
        )
        .route(
            "/api/v1/pools/{pool}/spare-autoreplace",
            get(move || async move { Json(json!({ "enabled": enabled })) }),
        )
        .route(
            "/api/v1/pools/{pool}/replace",
            post({
                let calls = replace_calls.clone();
                move |Path(_pool): Path<String>, body: Body| {
                    let calls = calls.clone();
                    async move {
                        let bytes = body.collect().await.unwrap().to_bytes();
                        let value: Value = serde_json::from_slice(&bytes).unwrap();
                        calls.lock().unwrap().push(format!(
                            "{}|{}",
                            value["old"].as_str().unwrap_or_default(),
                            value["new"].as_str().unwrap_or_default()
                        ));
                        (StatusCode::ACCEPTED, Json(json!({ "status": "accepted" })))
                    }
                }
            }),
        )
        .route("/api/v1/datasets", get(|| async { Json(json!([])) }))
        .route(
            "/api/v1/disks/health",
            get(|| async { Json(json!({ "smartctlAvailable": false, "disks": [] })) }),
        );

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });
    format!("http://{addr}")
}

fn state(base: &str) -> Arc<AppState> {
    let agent = AgentClient::new(base, "token", "").unwrap();
    let mut state = AppState::for_test(SECRET);
    state.trusted_cidrs = vec![Cidr::parse("0.0.0.0/0").unwrap()];
    state.agent = Some(Arc::new(agent));
    Arc::new(state)
}

fn disable_disk_health() {
    std::env::set_var("DISK_HEALTH_ENABLED", "false");
}

#[tokio::test]
async fn two_passes_activate_once_then_stop() {
    disable_disk_health();
    let calls = Arc::new(Mutex::new(Vec::new()));
    let base = spawn_agent(true, "none requested", calls.clone()).await;
    let state = state(&base);
    let mut unhealthy = HashSet::new();

    // Pass 1: a soft fault, no action yet.
    check_once(&state, &mut unhealthy).await;
    assert!(
        calls.lock().unwrap().is_empty(),
        "the first faulted pass must not activate: {:?}",
        calls.lock().unwrap()
    );

    // Pass 2: confirmed, one replace with the deterministic spare.
    check_once(&state, &mut unhealthy).await;
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert_eq!(
        calls.lock().unwrap().clone(),
        vec!["/dev/sdc|/dev/sdd".to_string()]
    );

    // Pass 3: the latch prevents a second activation.
    check_once(&state, &mut unhealthy).await;
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert_eq!(calls.lock().unwrap().len(), 1, "no double activation");
}

#[tokio::test]
async fn an_opted_out_pool_never_activates() {
    disable_disk_health();
    let calls = Arc::new(Mutex::new(Vec::new()));
    let base = spawn_agent(false, "none requested", calls.clone()).await;
    let state = state(&base);
    let mut unhealthy = HashSet::new();
    for _ in 0..3 {
        check_once(&state, &mut unhealthy).await;
    }
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert!(calls.lock().unwrap().is_empty());
}

#[tokio::test]
async fn a_running_scrub_blocks_activation() {
    disable_disk_health();
    let calls = Arc::new(Mutex::new(Vec::new()));
    let base = spawn_agent(
        true,
        "scrub in progress since Sun Jan  4 01:00:00 2026",
        calls.clone(),
    )
    .await;
    let state = state(&base);
    let mut unhealthy = HashSet::new();
    for _ in 0..3 {
        check_once(&state, &mut unhealthy).await;
    }
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert!(calls.lock().unwrap().is_empty());
}

#[tokio::test]
async fn a_latched_vdev_is_not_replaced_again() {
    disable_disk_health();
    let calls = Arc::new(Mutex::new(Vec::new()));
    let base = spawn_agent(true, "none requested", calls.clone()).await;
    let state = state(&base);
    let mut unhealthy = HashSet::new();
    // Two passes activate; the mock succeeds, so the latch records `activated`.
    check_once(&state, &mut unhealthy).await;
    check_once(&state, &mut unhealthy).await;
    tokio::time::sleep(Duration::from_millis(50)).await;
    check_once(&state, &mut unhealthy).await;
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert_eq!(
        calls.lock().unwrap().len(),
        1,
        "a latched vdev is never acted on twice"
    );
}

#[tokio::test]
async fn a_failed_replace_is_latched_and_not_retried() {
    disable_disk_health();
    // A pool whose replace route always fails (503). The watcher records a
    // `failed` latch, so later ticks do not retry the destructive call.
    let replace_calls = Arc::new(Mutex::new(Vec::new()));
    let base = spawn_failing_replace(replace_calls.clone()).await;
    let state = state(&base);
    let mut unhealthy = HashSet::new();
    check_once(&state, &mut unhealthy).await;
    check_once(&state, &mut unhealthy).await;
    tokio::time::sleep(Duration::from_millis(50)).await;
    let after_first = replace_calls.lock().unwrap().len();
    check_once(&state, &mut unhealthy).await;
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert_eq!(
        replace_calls.lock().unwrap().len(),
        after_first,
        "a failed replace must not be retried every tick"
    );
    assert_eq!(after_first, 1, "exactly one replace attempt was made");
}

async fn spawn_failing_replace(replace_calls: Arc<Mutex<Vec<String>>>) -> String {
    let health = Arc::new(json!({
        "name": "tank",
        "state": "DEGRADED",
        "scan": "none requested",
        "errors": "No known data errors",
        "config": [{
            "name": "tank",
            "state": "DEGRADED",
            "read": "0", "write": "0", "cksum": "0",
            "devices": [{
                "name": "mirror-0",
                "state": "DEGRADED",
                "read": "0", "write": "0", "cksum": "0",
                "devices": [
                    { "name": "/dev/sdb", "state": "ONLINE", "read": "0", "write": "0", "cksum": "0" },
                    { "name": "/dev/sdc", "state": "FAULTED", "read": "0", "write": "0", "cksum": "0" }
                ]
            }]
        }],
        "spares": [
            { "name": "/dev/sdd", "state": "AVAIL", "read": "0", "write": "0", "cksum": "0" }
        ]
    }));
    let pools = Arc::new(json!([{
        "name": "tank", "size": "10T", "alloc": "1T", "free": "9T", "health": "DEGRADED"
    }]));
    let app = Router::new()
        .route(
            "/api/v1/pools",
            get({
                let pools = pools.clone();
                move || {
                    let pools = pools.clone();
                    async move { Json((*pools).clone()) }
                }
            }),
        )
        .route(
            "/api/v1/pools/{pool}",
            get({
                let health = health.clone();
                move || {
                    let health = health.clone();
                    async move { Json((*health).clone()) }
                }
            }),
        )
        .route(
            "/api/v1/pools/{pool}/spare-autoreplace",
            get(|| async { Json(json!({ "enabled": true })) }),
        )
        .route(
            "/api/v1/pools/{pool}/replace",
            post({
                let calls = replace_calls.clone();
                move |Path(_pool): Path<String>| {
                    let calls = calls.clone();
                    async move {
                        calls.lock().unwrap().push("attempt".to_string());
                        (
                            StatusCode::SERVICE_UNAVAILABLE,
                            Json(json!({ "error": "the disk is busy" })),
                        )
                    }
                }
            }),
        )
        .route("/api/v1/datasets", get(|| async { Json(json!([])) }))
        .route(
            "/api/v1/disks/health",
            get(|| async { Json(json!({ "smartctlAvailable": false, "disks": [] })) }),
        );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });
    format!("http://{addr}")
}
