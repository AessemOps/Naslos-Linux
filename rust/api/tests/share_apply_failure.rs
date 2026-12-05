//! A node-side apply failure must be reported and the share rolled back
//! (AUD-2611-T10-2).

use axum::body::Body;
use axum::extract::ConnectInfo;
use axum::http::{Request, StatusCode};
use axum::response::IntoResponse;
use axum::routing::{get, put};
use axum::{Json, Router};
use http_body_util::BodyExt;
use naslos_api::server::build_router;
use naslos_api::state::AppState;
use serde_json::Value;
use std::net::SocketAddr;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use tower::ServiceExt;

const SECRET: &str = "test-proxy-secret";

/// A fake agent that always fails the first config push when `fail_first` is
/// set, and succeeds later pushes unless `fail_always` is set.
async fn fake_agent(fail_first: bool, fail_always: bool) -> String {
    let calls = Arc::new(AtomicUsize::new(0));
    let apply_calls = calls.clone();
    let app = Router::new()
        .route(
            "/api/v1/datasets",
            get(|| async {
                Json(serde_json::json!([
                    { "name": "tank", "mountpoint": "/var/mnt/tank" }
                ]))
            }),
        )
        .route(
            "/api/v1/shares/config",
            put(move || {
                let calls = apply_calls.clone();
                async move {
                    let n = calls.fetch_add(1, Ordering::SeqCst);
                    let fail = fail_always || (fail_first && n == 0) || (!fail_first && n > 0);
                    if fail {
                        (StatusCode::INTERNAL_SERVER_ERROR, "boom").into_response()
                    } else {
                        Json(serde_json::json!({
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
        );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });
    format!("http://{addr}")
}

/// A fake agent whose dataset listing fails while its config apply succeeds.
async fn fake_agent_with_broken_datasets() -> String {
    let app = Router::new()
        .route(
            "/api/v1/datasets",
            get(|| async { (StatusCode::INTERNAL_SERVER_ERROR, "datasets down").into_response() }),
        )
        .route(
            "/api/v1/shares/config",
            put(|| async {
                Json(serde_json::json!({
                    "applied": true,
                    "revision": "r1",
                    "sambaConfPath": "/var/lib/naslos/smb.conf",
                    "ganeshaConfPath": "/var/lib/naslos/ganesha.conf",
                    "smbShareCount": 1,
                    "nfsExportCount": 0
                }))
                .into_response()
            }),
        );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });
    format!("http://{addr}")
}

/// A fake agent whose dataset listing can be flipped between working and
/// failing at runtime, while its config apply always succeeds and is counted.
struct ToggleAgent {
    base: String,
    datasets_ok: Arc<std::sync::atomic::AtomicBool>,
    apply_calls: Arc<AtomicUsize>,
}

async fn toggle_agent() -> ToggleAgent {
    let datasets_ok = Arc::new(std::sync::atomic::AtomicBool::new(true));
    let apply_calls = Arc::new(AtomicUsize::new(0));
    let datasets_flag = datasets_ok.clone();
    let apply_counter = apply_calls.clone();
    let app = Router::new()
        .route(
            "/api/v1/datasets",
            get(move || {
                let ok = datasets_flag.clone();
                async move {
                    if ok.load(Ordering::SeqCst) {
                        Json(serde_json::json!([
                            { "name": "tank", "mountpoint": "/var/mnt/tank" }
                        ]))
                        .into_response()
                    } else {
                        (StatusCode::INTERNAL_SERVER_ERROR, "datasets down").into_response()
                    }
                }
            }),
        )
        .route(
            "/api/v1/shares/config",
            put(move || {
                let calls = apply_counter.clone();
                async move {
                    calls.fetch_add(1, Ordering::SeqCst);
                    Json(serde_json::json!({
                        "applied": true,
                        "revision": "r1",
                        "sambaConfPath": "/var/lib/naslos/smb.conf",
                        "ganeshaConfPath": "/var/lib/naslos/ganesha.conf",
                        "smbShareCount": 1,
                        "nfsExportCount": 0
                    }))
                    .into_response()
                }
            }),
        );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });
    ToggleAgent {
        base: format!("http://{addr}"),
        datasets_ok,
        apply_calls,
    }
}

fn state_with_agent(base: &str) -> Arc<AppState> {
    let mut state = AppState::for_test(SECRET);
    state.agent = Some(Arc::new(
        naslos_api::agent::Client::new(base, "token", "").unwrap(),
    ));
    Arc::new(state)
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

async fn create_media(state: Arc<AppState>) -> (StatusCode, Value) {
    call(
        state,
        "POST",
        "/api/shares",
        Some(serde_json::json!({ "name": "media", "path": "/var/mnt/tank/media" })),
    )
    .await
}

#[tokio::test]
async fn share_create_reports_an_apply_failure_and_rolls_back() {
    let base = fake_agent(true, true).await;
    let state = state_with_agent(&base);

    let (status, body) = create_media(state.clone()).await;
    assert_eq!(status, StatusCode::BAD_GATEWAY, "{body}");
    assert!(body["error"].as_str().unwrap_or("").contains("not applied"));

    let (status, body) = call(state, "GET", "/api/shares", None).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body.as_array().map(Vec::len), Some(0), "{body}");
}

#[tokio::test]
async fn share_delete_reports_an_apply_failure_and_keeps_the_share() {
    let base = fake_agent(false, false).await;
    let state = state_with_agent(&base);

    let (status, body) = create_media(state.clone()).await;
    assert_eq!(status, StatusCode::CREATED, "{body}");

    // The second push (delete) fails; the share must come back.
    let (status, body) = call(state.clone(), "DELETE", "/api/shares/media", None).await;
    assert_eq!(status, StatusCode::BAD_GATEWAY, "{body}");

    let (status, body) = call(state, "GET", "/api/shares", None).await;
    assert_eq!(status, StatusCode::OK);
    let names: Vec<_> = body
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|s| s["name"].as_str())
        .collect();
    assert_eq!(names, vec!["media"], "{body}");
}

#[tokio::test]
async fn mutations_and_applies_return_503_when_the_share_store_is_corrupt() {
    let dir = tempfile::tempdir().unwrap();
    let store = dir.path().join("shares.json");
    std::fs::write(&store, "{not json").unwrap();

    let mut state = AppState::for_test(SECRET);
    state.shares = std::sync::Mutex::new(naslos_api::shares::Manager::new(
        store.to_str().unwrap(),
        "/var/mnt",
    ));
    state.samba_users = std::sync::Mutex::new(naslos_api::shares::SambaUserStore::new(""));
    let state = Arc::new(state);

    let (status, body) = create_media(state.clone()).await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE, "{body}");
    assert!(
        body["error"].as_str().unwrap_or("").contains("corrupt"),
        "{body}"
    );

    let (status, body) = call(state, "POST", "/api/shares/apply", None).await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE, "{body}");
    assert!(
        body["error"].as_str().unwrap_or("").contains("corrupt"),
        "{body}"
    );

    // The unparsed file is never replaced by a mutation.
    assert_eq!(std::fs::read_to_string(&store).unwrap(), "{not json");
}

#[tokio::test]
async fn a_first_apply_refuses_when_the_dataset_read_fails() {
    // The share store already contains a share (as after a restart), but this
    // process has never computed its lock state. The datasets endpoint fails
    // while the config apply would succeed, so applying blindly would export
    // a share that may sit on a locked dataset from an empty mountpoint.
    let dir = tempfile::tempdir().unwrap();
    let store = dir.path().join("shares.json");
    std::fs::write(
        &store,
        serde_json::to_vec(&serde_json::json!([
            { "name": "media", "path": "/var/mnt/tank/media", "protocol": "smb", "enabled": true }
        ]))
        .unwrap(),
    )
    .unwrap();

    let base = fake_agent_with_broken_datasets().await;
    let mut state = AppState::for_test(SECRET);
    state.shares = std::sync::Mutex::new(naslos_api::shares::Manager::new(
        store.to_str().unwrap(),
        "/var/mnt",
    ));
    state.samba_users = std::sync::Mutex::new(naslos_api::shares::SambaUserStore::new(""));
    state.agent = Some(Arc::new(
        naslos_api::agent::Client::new(&base, "token", "").unwrap(),
    ));
    let state = Arc::new(state);

    let (status, body) = call(state, "POST", "/api/shares/apply", None).await;
    assert_eq!(status, StatusCode::BAD_GATEWAY, "{body}");
    assert!(
        body["error"]
            .as_str()
            .unwrap_or("")
            .contains("refusing to push"),
        "{body}"
    );
}

fn share_store_with(names: &[&str]) -> (tempfile::TempDir, String) {
    let dir = tempfile::tempdir().unwrap();
    let store = dir.path().join("shares.json");
    let shares: Vec<serde_json::Value> = names
        .iter()
        .map(|name| {
            serde_json::json!({
                "name": name,
                "path": format!("/var/mnt/tank/{name}"),
                "protocol": "smb",
                "enabled": true
            })
        })
        .collect();
    std::fs::write(&store, serde_json::to_vec(&shares).unwrap()).unwrap();
    (dir, store.to_str().unwrap().to_string())
}

#[tokio::test]
async fn a_later_dataset_read_failure_does_not_repush_stale_unlocked_flags() {
    // A successful read saw the dataset unlocked and the config applied. The
    // dataset is then locked and, while the datasets endpoint is down, the share
    // is edited. The stale flags say "unlocked", so re-pushing them would
    // export the share over the empty mountpoint. The apply must be refused and
    // the running config left alone. An edit that does not change the path
    // skips the create-time dataset check, so it reaches the apply read.
    let (_dir, store) = share_store_with(&["media"]);
    let agent = toggle_agent().await;
    let mut state = AppState::for_test(SECRET);
    state.shares = std::sync::Mutex::new(naslos_api::shares::Manager::new(&store, "/var/mnt"));
    state.samba_users = std::sync::Mutex::new(naslos_api::shares::SambaUserStore::new(""));
    state.agent = Some(Arc::new(
        naslos_api::agent::Client::new(&agent.base, "token", "").unwrap(),
    ));
    let state = Arc::new(state);

    let (status, body) = call(state.clone(), "POST", "/api/shares/apply", None).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(agent.apply_calls.load(Ordering::SeqCst), 1);

    // Dataset read now fails; an edit must not push a new config.
    agent.datasets_ok.store(false, Ordering::SeqCst);
    let (status, body) = call(
        state,
        "PUT",
        "/api/shares/media",
        Some(serde_json::json!({ "description": "changed" })),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_GATEWAY, "{body}");
    assert!(
        body["error"]
            .as_str()
            .unwrap_or("")
            .contains("refusing to push"),
        "{body}"
    );
    assert_eq!(
        agent.apply_calls.load(Ordering::SeqCst),
        1,
        "a failed read must not push a new config"
    );
}

#[tokio::test]
async fn a_later_dataset_read_failure_still_pushes_a_pure_removal() {
    // Removing a share while the datasets endpoint is down is safe: the running
    // config already exported the removed share, so pushing only drops it and
    // cannot resurrect a now-locked dataset.
    let (_dir, store) = share_store_with(&["media", "docs"]);
    let agent = toggle_agent().await;
    let mut state = AppState::for_test(SECRET);
    state.shares = std::sync::Mutex::new(naslos_api::shares::Manager::new(&store, "/var/mnt"));
    state.samba_users = std::sync::Mutex::new(naslos_api::shares::SambaUserStore::new(""));
    state.agent = Some(Arc::new(
        naslos_api::agent::Client::new(&agent.base, "token", "").unwrap(),
    ));
    let state = Arc::new(state);

    let (status, body) = call(state.clone(), "POST", "/api/shares/apply", None).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(agent.apply_calls.load(Ordering::SeqCst), 1);

    agent.datasets_ok.store(false, Ordering::SeqCst);
    let (status, body) = call(state, "DELETE", "/api/shares/docs", None).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(
        agent.apply_calls.load(Ordering::SeqCst),
        2,
        "a pure removal is safe to push despite the failed read"
    );
}
