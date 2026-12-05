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
/// The pushed Samba config and share count are captured for assertions.
struct ToggleAgent {
    base: String,
    datasets_ok: Arc<std::sync::atomic::AtomicBool>,
    apply_calls: Arc<AtomicUsize>,
    last_samba: Arc<std::sync::Mutex<String>>,
    last_share_count: Arc<std::sync::Mutex<i64>>,
}

async fn toggle_agent() -> ToggleAgent {
    toggle_agent_with(serde_json::json!([
        { "name": "tank", "mountpoint": "/var/mnt/tank", "encryption": "off", "keystatus": "none" }
    ]))
    .await
}

async fn toggle_agent_with(datasets: Value) -> ToggleAgent {
    let datasets_ok = Arc::new(std::sync::atomic::AtomicBool::new(true));
    let datasets = Arc::new(std::sync::Mutex::new(
        datasets.as_array().cloned().unwrap_or_default(),
    ));
    let apply_calls = Arc::new(AtomicUsize::new(0));
    let last_samba = Arc::new(std::sync::Mutex::new(String::new()));
    let last_share_count = Arc::new(std::sync::Mutex::new(-1i64));

    let datasets_flag = datasets_ok.clone();
    let datasets_list = datasets.clone();
    let apply_counter = apply_calls.clone();
    let samba_sink = last_samba.clone();
    let count_sink = last_share_count.clone();
    let app = Router::new()
        .route(
            "/api/v1/datasets",
            get(move || {
                let ok = datasets_flag.clone();
                let list = datasets_list.clone();
                async move {
                    if ok.load(Ordering::SeqCst) {
                        let list = list.lock().unwrap().clone();
                        Json(Value::Array(list)).into_response()
                    } else {
                        (StatusCode::INTERNAL_SERVER_ERROR, "datasets down").into_response()
                    }
                }
            }),
        )
        .route(
            "/api/v1/shares/config",
            put(move |body: axum::Json<Value>| {
                let calls = apply_counter.clone();
                let samba_sink = samba_sink.clone();
                let count_sink = count_sink.clone();
                async move {
                    calls.fetch_add(1, Ordering::SeqCst);
                    *samba_sink.lock().unwrap() = body
                        .0
                        .get("sambaConf")
                        .and_then(Value::as_str)
                        .unwrap_or_default()
                        .to_string();
                    *count_sink.lock().unwrap() = body
                        .0
                        .get("shareCount")
                        .and_then(Value::as_i64)
                        .unwrap_or(-1);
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
        last_samba,
        last_share_count,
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
async fn a_first_apply_withdraws_every_share_when_the_dataset_read_fails() {
    // The share store already contains a share (as after a restart), but this
    // process has never computed its lock state. The datasets endpoint fails
    // while the config apply succeeds, so applying blindly would export a share
    // that may sit on a locked dataset from an empty mountpoint. The apply must
    // fail closed by pushing a config that omits the share.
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

    // The fail-closed config is pushed, so the apply succeeds; the withdrawn
    // share is not served.
    let (status, body) = call(state.clone(), "POST", "/api/shares/apply", None).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let (status, body) = call(state, "GET", "/api/shares", None).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let shares = body.as_array().unwrap();
    assert_eq!(shares.len(), 1);
    assert_eq!(shares[0]["locked"], Value::Bool(true), "{body}");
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
async fn a_later_dataset_read_failure_withdraws_shares_under_encrypted_datasets() {
    // An earlier read saw `tank/enc` encrypted-but-unlocked and `tank/plain`
    // unencrypted, and the config applied. The datasets endpoint then goes
    // down while the node keeps the last applied config. Leaving that config in
    // place is not safe: if `tank/enc` has since been locked, its share would
    // still be exported over the empty mountpoint. So the apply must push a
    // reduced config that omits the share under the encrypted dataset and
    // keeps the plain one, and it must succeed rather than refuse.
    let (_dir, store) = share_store_with(&["enc", "plain"]);
    let agent = toggle_agent_with(serde_json::json!([
        { "name": "tank/enc", "mountpoint": "/var/mnt/tank/enc", "encryption": "aes-256-gcm", "keystatus": "available", "encryptionRoot": "tank/enc" },
        { "name": "tank/plain", "mountpoint": "/var/mnt/tank/plain", "encryption": "off", "keystatus": "none" }
    ]))
    .await;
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
    assert!(
        agent.last_samba.lock().unwrap().contains("[enc]"),
        "the healthy read serves the encrypted-but-unlocked share"
    );

    // The dataset read now fails; the push must withdraw the encrypted-dataset
    // share and keep the plain share serving.
    agent.datasets_ok.store(false, Ordering::SeqCst);
    let (status, body) = call(state, "POST", "/api/shares/apply", None).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(
        agent.apply_calls.load(Ordering::SeqCst),
        2,
        "a failed read must push a fail-closed config, not refuse"
    );
    let samba = agent.last_samba.lock().unwrap().clone();
    assert!(
        !samba.contains("[enc]"),
        "the share under the encrypted dataset must be withdrawn: {samba}"
    );
    assert!(
        samba.contains("[plain]"),
        "a known-plain share keeps serving: {samba}"
    );
    assert_eq!(*agent.last_share_count.lock().unwrap(), 1);
}

#[tokio::test]
async fn a_cold_start_read_failure_withdraws_every_share() {
    // No successful read has ever happened, so every share's lock state is
    // unknown; the push omits them all rather than serving an unverified path.
    let (_dir, store) = share_store_with(&["media"]);
    let agent = toggle_agent().await;
    agent.datasets_ok.store(false, Ordering::SeqCst);
    let mut state = AppState::for_test(SECRET);
    state.shares = std::sync::Mutex::new(naslos_api::shares::Manager::new(&store, "/var/mnt"));
    state.samba_users = std::sync::Mutex::new(naslos_api::shares::SambaUserStore::new(""));
    state.agent = Some(Arc::new(
        naslos_api::agent::Client::new(&agent.base, "token", "").unwrap(),
    ));
    let state = Arc::new(state);

    let (status, body) = call(state, "POST", "/api/shares/apply", None).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(agent.apply_calls.load(Ordering::SeqCst), 1);
    let samba = agent.last_samba.lock().unwrap().clone();
    assert!(
        !samba.contains("[media]"),
        "a cold-start unknown state must withdraw every share: {samba}"
    );
    assert_eq!(*agent.last_share_count.lock().unwrap(), 0);
}
