//! Contract tests for the S3c shares/users handlers.

use axum::body::Body;
use axum::extract::ConnectInfo;
use axum::http::{Request, StatusCode};
use http_body_util::BodyExt;
use naslos_api::server::build_router;
use naslos_api::state::AppState;
use serde_json::Value;
use std::net::SocketAddr;
use std::sync::Arc;
use tower::ServiceExt;

const SECRET: &str = "test-proxy-secret";

fn state() -> Arc<AppState> {
    Arc::new(AppState::for_test(SECRET))
}

async fn call(method: &str, uri: &str, body: Option<Value>) -> (StatusCode, Value, String) {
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
    let resp = build_router(state()).oneshot(req).await.unwrap();
    let status = resp.status();
    let bytes = resp.into_body().collect().await.unwrap().to_bytes();
    let raw = String::from_utf8_lossy(&bytes).to_string();
    let value = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
    (status, value, raw)
}

#[tokio::test]
async fn shares_list_is_empty_initially() {
    let (status, body, _r) = call("GET", "/api/shares", None).await;
    assert_eq!(status, StatusCode::OK);
    assert!(body.as_array().unwrap().is_empty());
}

#[tokio::test]
async fn share_create_rejects_a_bad_name() {
    // The dataset check runs first (and fails without an agent), so this asserts
    // the 400 path; the specific name rule is unit-tested in the shares module.
    let (status, _body, _r) = call(
        "POST",
        "/api/shares",
        Some(serde_json::json!({ "name": "bad/name", "path": "/var/mnt/tank/x" })),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn share_create_requires_a_dataset_path() {
    // No agent configured, so the dataset check fails closed with 400.
    let (status, body, _r) = call(
        "POST",
        "/api/shares",
        Some(serde_json::json!({ "name": "media", "path": "/var/mnt/tank/media" })),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert!(body["error"].as_str().unwrap().contains("ZFS dataset"));
}

#[tokio::test]
async fn samba_config_is_text() {
    let (status, _body, raw) = call("GET", "/api/shares/config/samba", None).await;
    assert_eq!(status, StatusCode::OK);
    assert!(raw.contains("[global]"));
}

#[tokio::test]
async fn shares_status_reports_a_revision() {
    let (status, body, _r) = call("GET", "/api/shares/status", None).await;
    assert_eq!(status, StatusCode::OK);
    assert!(body["revision"].is_string());
    assert_eq!(body["shareCount"], 0);
}

#[tokio::test]
async fn users_are_503_without_ldap() {
    let (status, body, _r) = call("GET", "/api/users", None).await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
    assert!(body["error"].as_str().unwrap().contains("Identity/LDAP"));

    let (status, _b, _r) = call("GET", "/api/groups", None).await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
}

// ---- S4d: catalog + sources ---------------------------------------------

#[tokio::test]
async fn catalog_is_empty_without_sources() {
    let (status, body, _r) = call("GET", "/api/catalog", None).await;
    assert_eq!(status, StatusCode::OK);
    assert!(body.as_array().unwrap().is_empty());
}

#[tokio::test]
async fn sources_are_503_without_the_chart_manager() {
    let (status, body, _r) = call("GET", "/api/sources", None).await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
    assert!(body["error"]
        .as_str()
        .unwrap()
        .contains("chart repositories"));

    let (status, _b, _r) = call("POST", "/api/sources/refresh", None).await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
}

// ---- S4e: apps ----------------------------------------------------------

#[tokio::test]
async fn apps_are_503_without_the_manager() {
    let (status, body, _r) = call("GET", "/api/apps", None).await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
    assert!(body["error"].as_str().unwrap().contains("app management"));
}

#[tokio::test]
async fn install_is_503_without_the_manager() {
    // The manager check precedes the confirmation check (matching Go).
    let (status, body, _r) = call(
        "POST",
        "/api/apps",
        Some(serde_json::json!({ "name": "nginx", "confirmed": true })),
    )
    .await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
    assert!(body["error"].as_str().unwrap().contains("app management"));
}

#[tokio::test]
async fn app_jobs_list_is_empty() {
    let (status, body, _r) = call("GET", "/api/apps/jobs", None).await;
    assert_eq!(status, StatusCode::OK);
    assert!(body["jobs"].as_array().unwrap().is_empty());
}

#[tokio::test]
async fn unknown_job_is_404() {
    let (status, _b, _r) = call("GET", "/api/apps/jobs/deadbeef", None).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
}

// ---- S5a: providers -----------------------------------------------------

#[tokio::test]
async fn providers_lists_builtins() {
    let (status, body, _r) = call("GET", "/api/providers", None).await;
    assert_eq!(status, StatusCode::OK);
    let providers = body["providers"].as_array().unwrap();
    assert_eq!(providers.len(), 17, "built-in providers");
    assert!(body["errors"].as_array().unwrap().is_empty());
    // ovh supports certificates; cloudflare has a ddns driver.
    let ovh = providers.iter().find(|p| p["name"] == "ovh").unwrap();
    assert_eq!(ovh["certManager"], true);
    let cf = providers
        .iter()
        .find(|p| p["name"] == "cloudflare")
        .unwrap();
    assert_eq!(cf["ddns"], true);
}

// ---- S5d: domains -------------------------------------------------------

#[tokio::test]
async fn domains_list_is_empty_initially() {
    let (status, body, _r) = call("GET", "/api/domains", None).await;
    assert_eq!(status, StatusCode::OK);
    assert!(body["domains"].as_array().unwrap().is_empty());
    assert_eq!(body["certManager"], false);
}

#[tokio::test]
async fn domain_create_rejects_an_invalid_domain() {
    let (status, body, _r) = call(
        "POST",
        "/api/domains",
        Some(serde_json::json!({ "baseDomain": "not a domain", "dnsProvider": "cloudflare" })),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert!(body["error"].as_str().unwrap().contains("valid DNS name"));
}

#[tokio::test]
async fn unknown_domain_is_404() {
    let (status, _b, _r) = call("GET", "/api/domains/nope.example.com", None).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
}

// ---- S5f: ddns ----------------------------------------------------------

#[tokio::test]
async fn ddns_is_disabled_without_a_manager() {
    let (status, body, _r) = call("GET", "/api/ddns", None).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["enabled"], false);
    assert!(body["entries"].as_array().unwrap().is_empty());
}

#[tokio::test]
async fn ddns_run_is_503_without_a_manager() {
    let (status, body, _r) = call("POST", "/api/ddns/abc/run", None).await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
    assert!(body["error"].as_str().unwrap().contains("dynamic DNS"));
}

// ---- S6a: notifications -------------------------------------------------

#[tokio::test]
async fn notification_settings_shape() {
    let (status, body, _r) = call("GET", "/api/notifications", None).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["enabled"], false);
    assert_eq!(body["category"], "ntfy");
    assert_eq!(body["hasServerUrl"], true);
    assert_eq!(body["hasTopic"], true);
    assert_eq!(body["hasAuthToken"], false);
    assert!(body.get("serverUrl").is_none());
    assert!(body.get("topic").is_none());
    // The default routing includes the health events and the capacity/job
    // events this package added (FR-ALT-10..13).
    let events: Vec<&str> = body["enabledEvents"]
        .as_array()
        .unwrap()
        .iter()
        .map(|v| v.as_str().unwrap())
        .collect();
    for event in [
        "zfs_health",
        "disk_failure",
        "capacity",
        "quota",
        "scrub_error",
        "job_failure",
    ] {
        assert!(
            events.contains(&event),
            "default routing is missing {event}: {events:?}"
        );
    }
}

// ---- S6f: buddy (owner) ------------------------------------------------

#[tokio::test]
async fn buddy_status_is_503_without_a_receiver() {
    let (status, body, _r) = call("GET", "/api/buddy/status", None).await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
    assert!(body["error"].as_str().unwrap().contains("Buddy Backup"));
}

// ---- S6h: buddy restore validation -------------------------------------

#[tokio::test]
async fn restore_validates_input() {
    let (status, body, _r) = call(
        "POST",
        "/api/buddy/restore",
        Some(serde_json::json!({ "source": "", "receiver": "https://buddy" })),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert!(body["error"].as_str().unwrap().contains("source"));

    let (status, body, _r) = call(
        "POST",
        "/api/buddy/restore",
        Some(serde_json::json!({ "source": "naslos-a/data", "receiver": "ftp://buddy", "dataset": "tank/x" })),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert!(body["error"].as_str().unwrap().contains("http"));
}

// ---- S6i: buddy send jobs ----------------------------------------------

#[tokio::test]
async fn buddy_send_is_503_without_an_agent() {
    let (status, body, _r) = call(
        "POST",
        "/api/buddy/send",
        Some(serde_json::json!({ "dataset": "tank/x", "source": "naslos-a/x", "receiver": "https://b" })),
    )
    .await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
    assert!(body["error"].as_str().unwrap().contains("agent"));
}

#[tokio::test]
async fn buddy_jobs_list_is_empty_and_unknown_is_404() {
    let (status, body, _r) = call("GET", "/api/buddy/jobs", None).await;
    assert_eq!(status, StatusCode::OK);
    assert!(body["jobs"].as_array().unwrap().is_empty());

    let (status, _b, _r) = call("GET", "/api/buddy/jobs/nope", None).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
}

// ---- S6j: buddy schedules ----------------------------------------------

#[tokio::test]
async fn buddy_schedules_list_is_empty() {
    let (status, body, _r) = call("GET", "/api/buddy/schedules", None).await;
    assert_eq!(status, StatusCode::OK);
    assert!(body["schedules"].as_array().unwrap().is_empty());
}

#[tokio::test]
async fn buddy_schedule_requires_a_dataset_and_cadence() {
    let (status, body, _r) = call(
        "POST",
        "/api/buddy/schedules",
        Some(serde_json::json!({ "dataset": "", "source": "naslos-a/x", "receiver": "https://b", "cadence": "daily" })),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert!(body["error"].as_str().unwrap().contains("dataset"));
}
