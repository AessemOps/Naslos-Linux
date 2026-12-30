//! FR-ENC-10 crash-safety: a raw-key rotation stages the new key as
//! `data.keyNext` before `zfs change-key`. If the process dies between the ZFS
//! call and the Secret promotion, unlock must reconcile by trying `data.key`
//! then `data.keyNext` and promoting whichever key ZFS accepts.

use axum::body::Body;
use axum::extract::{ConnectInfo, Path};
use axum::http::{Request, StatusCode};
use axum::routing::{get, post};
use axum::{Json, Router};
use http_body_util::BodyExt;
use naslos_api::agent::Client as AgentClient;
use naslos_api::metrics::Manager;
use naslos_api::server::build_router;
use naslos_api::shares::{Manager as SharesManager, SambaUserStore};
use naslos_api::state::{AppState, Cidr};
use serde_json::{json, Value};
use std::net::SocketAddr;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use tower::ServiceExt;

const SECRET: &str = "test-proxy-secret";
const DATASET: &str = "tank/media";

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
        vms: Arc::new(naslos_api::virt::Store::new("")),
        shares: Mutex::new(SharesManager::new("", "/var/mnt")),
        samba_users: Mutex::new(SambaUserStore::new("")),
        charts: None,
        catalog: Arc::new(naslos_api::state::CatalogHolder::new()),
        app_manager: None,
        app_jobs: Arc::new(naslos_api::server::app_jobs::AppJobManager::new()),
        base_domain: String::new(),
        providers: Arc::new(naslos_api::providers::Registry::load("")),
        domains: Arc::new(naslos_api::certs::Store::new("")),
        certs: None,
        sso: None,
        kube: None,
        sso_domains: Vec::new(),
        apps_namespace: "naslos-apps".to_string(),
        ddns: None,
        ..AppState::for_test(SECRET)
    })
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
    let addr: SocketAddr = "127.0.0.1:9".parse().unwrap();
    let mut req = req;
    req.extensions_mut().insert(ConnectInfo(addr));
    let resp = build_router(state).oneshot(req).await.unwrap();
    let status = resp.status();
    let body = resp.into_body().collect().await.unwrap().to_bytes();
    (status, serde_json::from_slice(&body).unwrap_or(Value::Null))
}

/// The console output of the mock agent's `unlock` call is captured here so the
/// test can assert the API tried both keys.
#[derive(Default)]
struct UnlockLog {
    tried: Mutex<Vec<Vec<u8>>>,
    unlocked: AtomicBool,
}

async fn spawn_agent(log: Arc<UnlockLog>, old_key: Vec<u8>, new_key: Vec<u8>) -> String {
    let status = {
        let log = log.clone();
        move |Path(_): Path<String>| {
            let log = log.clone();
            async move {
                let available = log.unlocked.load(Ordering::SeqCst);
                Json(json!({
                    "name": DATASET,
                    "encryption": "aes-256-gcm",
                    "keystatus": if available { "available" } else { "unavailable" },
                    "encryptionRoot": DATASET,
                    "keyFormat": "raw",
                    "mounted": false
                }))
            }
        }
    };
    let old_key = Arc::new(old_key);
    let new_key = Arc::new(new_key);
    let unlock = {
        let log = log.clone();
        move |body: String| {
            let log = log.clone();
            let old_key = old_key.clone();
            let new_key = new_key.clone();
            async move {
                let parsed: Value = serde_json::from_str(&body).unwrap_or(Value::Null);
                let key: Vec<u8> = parsed["key"]
                    .as_array()
                    .map(|a| {
                        a.iter()
                            .filter_map(|v| v.as_u64().map(|n| n as u8))
                            .collect()
                    })
                    .unwrap_or_default();
                log.tried.lock().unwrap().push(key.clone());
                // The dataset was rewrapped to the NEW key before the crash, so
                // only the new key unlocks it.
                if key == *new_key {
                    log.unlocked.store(true, Ordering::SeqCst);
                    (
                        StatusCode::OK,
                        Json(json!({ "status": "unlocked", "keystatus": "available" })),
                    )
                } else {
                    let _ = old_key; // old key is deliberately rejected
                    (
                        StatusCode::BAD_REQUEST,
                        Json(json!({ "error": "incorrect key" })),
                    )
                }
            }
        }
    };
    let app = Router::new()
        .route("/api/v1/encryption/status/{*rest}", get(status))
        .route("/api/v1/encryption/unlock", post(unlock));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    format!("http://{addr}")
}

/// A `kubectl` stub: returns the given Secret for any `get`, appends each
/// `apply` stdin to `applies`, and treats `delete` as success.
fn kubectl_stub(dir: &std::path::Path, secret_name: &str, secret: &Value) -> std::path::PathBuf {
    let applies = dir.join("applies.jsonl");
    let script = format!(
        "#!/bin/sh\n\
         if [ \"$1\" = get ]; then\n\
           name='{name}'\n\
           case \"$3\" in\n\
             \"$name\") cat <<'JSON'\n{secret}\nJSON\n               exit 0 ;;\n\
             *) exit 1 ;;\n\
           esac\n\
         fi\n\
         if [ \"$1\" = apply ]; then\n\
           cat >> '{applies}'\n\
           echo >> '{applies}'\n\
           exit 0\n\
         fi\n\
         cat >/dev/null 2>&1\n\
         exit 0\n",
        name = secret_name,
        secret = secret,
        applies = applies.display(),
    );
    let path = dir.join("kubectl");
    std::fs::write(&path, script).unwrap();
    let mut perms = std::fs::metadata(&path).unwrap().permissions();
    std::os::unix::fs::PermissionsExt::set_mode(&mut perms, 0o755);
    std::fs::set_permissions(&path, perms).unwrap();
    path
}

static KUBECTL_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

#[tokio::test]
async fn unlock_reconciles_a_crashed_rotation_and_promotes_the_staged_key() {
    let _guard = KUBECTL_LOCK.lock().await;

    let old_key = vec![1u8; 32];
    let new_key = vec![2u8; 32];
    let namespace = naslos_api::dataset_encryption::keys_namespace();
    let secret_name = naslos_api::dataset_encryption::secret_name_for_dataset(DATASET).unwrap();
    let secret = json!({
        "apiVersion": "v1",
        "kind": "Secret",
        "metadata": {
            "name": secret_name,
            "namespace": namespace,
            "annotations": { "naslos.local/dataset": DATASET }
        },
        "type": "Opaque",
        "data": {
            "key": base64_encode(&old_key),
            "keyNext": base64_encode(&new_key)
        }
    });

    let dir = std::env::temp_dir().join(format!("naslos-enc-recover-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let stub = kubectl_stub(&dir, &secret_name, &secret);
    let applies_path = dir.join("applies.jsonl");

    let log = Arc::new(UnlockLog::default());
    let base = spawn_agent(log.clone(), old_key.clone(), new_key.clone()).await;

    let previous = std::env::var_os("KUBECTL_BIN");
    std::env::set_var("KUBECTL_BIN", &stub);

    let mut state = state_with_agent(&base);
    Arc::get_mut(&mut state).unwrap().kube =
        Some(Arc::new(naslos_api::kube::Client::new(&namespace)));

    let (status, body) = call(
        state,
        "POST",
        "/api/datasets/unlock",
        Some(json!({ "name": DATASET })),
    )
    .await;

    match previous {
        Some(value) => std::env::set_var("KUBECTL_BIN", value),
        None => std::env::remove_var("KUBECTL_BIN"),
    }

    assert_eq!(status, StatusCode::OK, "{body}");

    // The unlock tried the stale data.key first, then the staged data.keyNext.
    let tried = log.tried.lock().unwrap().clone();
    assert_eq!(
        tried.len(),
        2,
        "both candidate keys must be tried: {tried:?}"
    );
    assert_eq!(tried[0], old_key, "data.key is tried first");
    assert_eq!(tried[1], new_key, "then data.keyNext");

    // The staged key was promoted into data.key (and keyNext is gone).
    let applies = std::fs::read_to_string(&applies_path).unwrap_or_default();
    let promoted: Vec<Value> = applies
        .lines()
        .filter(|l| !l.trim().is_empty())
        .filter_map(|l| serde_json::from_str(l).ok())
        .collect();
    let last = promoted.last().expect("a promote apply");
    assert_eq!(last["data"]["key"], json!(base64_encode(&new_key)));
    assert!(
        last["data"].get("keyNext").is_none(),
        "the promoted Secret keeps only data.key: {last}"
    );
}

fn base64_encode(bytes: &[u8]) -> String {
    use base64::Engine;
    base64::engine::general_purpose::STANDARD.encode(bytes)
}

#[tokio::test]
async fn rotation_refuses_an_unreconciled_staged_key() {
    let _guard = KUBECTL_LOCK.lock().await;

    let old_key = vec![3u8; 32];
    let new_key = vec![4u8; 32];
    let namespace = naslos_api::dataset_encryption::keys_namespace();
    let secret_name = naslos_api::dataset_encryption::secret_name_for_dataset(DATASET).unwrap();
    // The Secret still holds a staged keyNext from an interrupted rotation.
    let secret = json!({
        "apiVersion": "v1",
        "kind": "Secret",
        "metadata": {
            "name": secret_name,
            "namespace": namespace,
            "annotations": { "naslos.local/dataset": DATASET }
        },
        "type": "Opaque",
        "data": {
            "key": base64_encode(&old_key),
            "keyNext": base64_encode(&new_key)
        }
    });

    let dir = std::env::temp_dir().join(format!("naslos-enc-retry-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let stub = kubectl_stub(&dir, &secret_name, &secret);

    // An agent whose dataset is available and raw-keyed.
    let log = Arc::new(UnlockLog::default());
    log.unlocked.store(true, Ordering::SeqCst);
    let base = spawn_agent(log, old_key, new_key).await;

    let previous = std::env::var_os("KUBECTL_BIN");
    std::env::set_var("KUBECTL_BIN", &stub);

    let mut state = state_with_agent(&base);
    Arc::get_mut(&mut state).unwrap().kube =
        Some(Arc::new(naslos_api::kube::Client::new(&namespace)));

    let (status, body) = call(
        state,
        "POST",
        "/api/datasets/change-key",
        Some(json!({ "name": DATASET, "keyformat": "raw" })),
    )
    .await;

    match previous {
        Some(value) => std::env::set_var("KUBECTL_BIN", value),
        None => std::env::remove_var("KUBECTL_BIN"),
    }

    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    assert!(
        body["error"]
            .as_str()
            .unwrap_or_default()
            .contains("unreconciled"),
        "the retry must refuse over an unreconciled keyNext: {body}"
    );
}

/// A stateful `kubectl` stub: the Secret at `secret_path` (JSON) is returned by
/// `get`, replaced by any `apply` stdin, and removed by `delete`; every
/// subcommand is appended to `log_path`.
fn kubectl_stateful(
    dir: &std::path::Path,
    secret_name: &str,
    secret_path: &std::path::Path,
    log_path: &std::path::Path,
) -> std::path::PathBuf {
    let lines = [
        "#!/bin/sh".to_string(),
        format!("echo \"$1\" >> '{}'", log_path.display()),
        format!("sp='{}'", secret_name),
        format!("sf='{}'", secret_path.display()),
        "case \"$1\" in".to_string(),
        "  get)".to_string(),
        "    if [ \"$3\" = \"$sp\" ] && [ -f \"$sf\" ]; then cat \"$sf\"; exit 0; fi".to_string(),
        "    echo 'Error from server (NotFound): secret not found' 1>&2; exit 1 ;;".to_string(),
        "  apply)".to_string(),
        "    cat > \"$sf\"; exit 0 ;;".to_string(),
        "  delete)".to_string(),
        "    rm -f \"$sf\"; exit 0 ;;".to_string(),
        "  *)".to_string(),
        "    cat >/dev/null 2>&1; exit 0 ;;".to_string(),
        "esac".to_string(),
    ];
    let script = lines.join("\n") + "\n";
    let path = dir.join("kubectl");
    std::fs::write(&path, script).unwrap();
    let mut perms = std::fs::metadata(&path).unwrap().permissions();
    std::os::unix::fs::PermissionsExt::set_mode(&mut perms, 0o755);
    std::fs::set_permissions(&path, perms).unwrap();
    path
}

/// An agent that reports an available raw-keyed dataset, unlocks only
/// `live_key`, accepts `lock`/`change-key`, and records every key it is offered.
/// `locked` flips to true on lock and false on unlock so the reconcile path
/// (which only runs when not already available) is exercised.
async fn spawn_agent_live(live_key: Vec<u8>, unlock_log: Arc<UnlockLog>) -> String {
    let locked = Arc::new(AtomicBool::new(false));
    let status = {
        let locked = locked.clone();
        move || {
            let locked = locked.clone();
            async move {
                Json(json!({
                    "name": DATASET, "encryption": "aes-256-gcm",
                    "keystatus": if locked.load(Ordering::SeqCst) { "unavailable" } else { "available" },
                    "encryptionRoot": DATASET, "keyFormat": "raw", "mounted": !locked.load(Ordering::SeqCst)
                }))
            }
        }
    };
    let live = Arc::new(live_key);
    let unlock = {
        let unlock_log = unlock_log.clone();
        let locked = locked.clone();
        move |body: String| {
            let unlock_log = unlock_log.clone();
            let live = live.clone();
            let locked = locked.clone();
            async move {
                let parsed: Value = serde_json::from_str(&body).unwrap_or(Value::Null);
                let key: Vec<u8> = parsed["key"]
                    .as_array()
                    .map(|a| {
                        a.iter()
                            .filter_map(|v| v.as_u64().map(|n| n as u8))
                            .collect()
                    })
                    .unwrap_or_default();
                unlock_log.tried.lock().unwrap().push(key.clone());
                if key == *live {
                    locked.store(false, Ordering::SeqCst);
                    (
                        StatusCode::OK,
                        Json(json!({ "status": "unlocked", "keystatus": "available" })),
                    )
                } else {
                    (
                        StatusCode::BAD_REQUEST,
                        Json(json!({ "error": "incorrect key" })),
                    )
                }
            }
        }
    };
    let lock = {
        let locked = locked.clone();
        move || {
            let locked = locked.clone();
            async move {
                locked.store(true, Ordering::SeqCst);
                Json(json!({ "status": "locked", "keystatus": "unavailable" }))
            }
        }
    };
    let app = Router::new()
        .route("/api/v1/encryption/status/{*rest}", get(status))
        .route("/api/v1/encryption/unlock", post(unlock))
        .route("/api/v1/encryption/lock", post(lock))
        .route(
            "/api/v1/encryption/change-key",
            post(|| async {
                Json(json!({ "status": "key rotated", "name": DATASET, "keystatus": "available", "keyFormat": "raw" }))
            }),
        );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    format!("http://{addr}")
}

#[tokio::test]
async fn a_failed_rotation_is_reconciled_by_lock_then_unlock_and_retried() {
    let _guard = KUBECTL_LOCK.lock().await;

    // The rotation never applied: the CURRENT (old) key is still live and the
    // staged keyNext is dead.
    let old_key = vec![5u8; 32];
    let new_key = vec![6u8; 32];
    let namespace = naslos_api::dataset_encryption::keys_namespace();
    let secret_name = naslos_api::dataset_encryption::secret_name_for_dataset(DATASET).unwrap();
    let dir = std::env::temp_dir().join(format!("naslos-enc-retry-ok-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let secret_path = dir.join("secret.json");
    let log_path = dir.join("kubectl.log");
    std::fs::write(
        &secret_path,
        serde_json::to_string(&json!({
            "apiVersion": "v1", "kind": "Secret",
            "metadata": {
                "name": secret_name, "namespace": namespace,
                "annotations": { "naslos.local/dataset": DATASET }
            },
            "type": "Opaque",
            "data": { "key": base64_encode(&old_key), "keyNext": base64_encode(&new_key) }
        }))
        .unwrap(),
    )
    .unwrap();
    let stub = kubectl_stateful(&dir, &secret_name, &secret_path, &log_path);

    let unlock_log = Arc::new(UnlockLog::default());
    let base = spawn_agent_live(old_key.clone(), unlock_log.clone()).await;

    let previous = std::env::var_os("KUBECTL_BIN");
    std::env::set_var("KUBECTL_BIN", &stub);

    let mut state = state_with_agent(&base);
    Arc::get_mut(&mut state).unwrap().kube =
        Some(Arc::new(naslos_api::kube::Client::new(&namespace)));

    // 1) A retry now is refused (unreconciled keyNext).
    let (status, body) = call(
        state.clone(),
        "POST",
        "/api/datasets/change-key",
        Some(json!({ "name": DATASET, "keyformat": "raw" })),
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");

    // 2) lock then unlock reconciles: the current key wins and keyNext is
    //    cleared from the Secret.
    let (status, body) = call(
        state.clone(),
        "POST",
        "/api/datasets/lock",
        Some(json!({ "name": DATASET })),
    )
    .await;
    // lock may succeed or be refused while mounted; the reconciliation happens
    // on unlock regardless.
    let _ = (status, body);
    let (status, body) = call(
        state.clone(),
        "POST",
        "/api/datasets/unlock",
        Some(json!({ "name": DATASET })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let promoted: Value =
        serde_json::from_str(&std::fs::read_to_string(&secret_path).unwrap()).unwrap();
    assert!(
        promoted["data"].get("keyNext").is_none(),
        "unlock must clear the stale keyNext: {promoted}"
    );
    assert_eq!(promoted["data"]["key"], json!(base64_encode(&old_key)));

    // 3) The retry now succeeds.
    let (status, body) = call(
        state,
        "POST",
        "/api/datasets/change-key",
        Some(json!({ "name": DATASET, "keyformat": "raw" })),
    )
    .await;
    assert_eq!(
        status,
        StatusCode::OK,
        "the retry must succeed after reconcile: {body}"
    );

    match previous {
        Some(value) => std::env::set_var("KUBECTL_BIN", value),
        None => std::env::remove_var("KUBECTL_BIN"),
    }
}

/// An agent whose dataset is passphrase-keyed: unlock accepts any passphrase,
/// lock flips to unavailable, change-key reports the requested format. Used to
/// prove the "lock then unlock" reconcile works for a passphrase root that
/// still holds a stale raw-key Secret from an interrupted rotation.
async fn spawn_agent_passphrase() -> String {
    let locked = Arc::new(AtomicBool::new(false));
    let status = {
        let locked = locked.clone();
        move || {
            let locked = locked.clone();
            async move {
                Json(json!({
                    "name": DATASET, "encryption": "aes-256-gcm",
                    "keystatus": if locked.load(Ordering::SeqCst) { "unavailable" } else { "available" },
                    "encryptionRoot": DATASET, "keyFormat": "passphrase",
                    "mounted": !locked.load(Ordering::SeqCst)
                }))
            }
        }
    };
    let unlock = {
        let locked = locked.clone();
        move || {
            let locked = locked.clone();
            async move {
                locked.store(false, Ordering::SeqCst);
                Json(json!({ "status": "unlocked", "keystatus": "available" }))
            }
        }
    };
    let lock = {
        let locked = locked.clone();
        move || {
            let locked = locked.clone();
            async move {
                locked.store(true, Ordering::SeqCst);
                Json(json!({ "status": "locked", "keystatus": "unavailable" }))
            }
        }
    };
    let app = Router::new()
        .route("/api/v1/encryption/status/{*rest}", get(status))
        .route("/api/v1/encryption/unlock", post(unlock))
        .route("/api/v1/encryption/lock", post(lock))
        .route(
            "/api/v1/encryption/change-key",
            post(|| async {
                Json(json!({ "status": "key rotated", "name": DATASET, "keystatus": "available", "keyFormat": "raw" }))
            }),
        );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    format!("http://{addr}")
}

#[tokio::test]
async fn passphrase_lock_then_unlock_clears_a_stale_staged_key_and_unblocks_a_raw_rotation() {
    let _guard = KUBECTL_LOCK.lock().await;

    let namespace = naslos_api::dataset_encryption::keys_namespace();
    let secret_name = naslos_api::dataset_encryption::secret_name_for_dataset(DATASET).unwrap();
    let dir = std::env::temp_dir().join(format!("naslos-enc-pass-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let secret_path = dir.join("secret.json");
    let log_path = dir.join("kubectl.log");
    // A passphrase-keyed root that still holds a stale raw-key Secret (only
    // data.keyNext) from an interrupted raw rotation.
    std::fs::write(
        &secret_path,
        serde_json::to_string(&json!({
            "apiVersion": "v1", "kind": "Secret",
            "metadata": {
                "name": secret_name, "namespace": namespace,
                "annotations": { "naslos.local/dataset": DATASET }
            },
            "type": "Opaque",
            "data": { "keyNext": base64_encode(&[9u8; 32]) }
        }))
        .unwrap(),
    )
    .unwrap();
    let stub = kubectl_stateful(&dir, &secret_name, &secret_path, &log_path);

    let base = spawn_agent_passphrase().await;
    let previous = std::env::var_os("KUBECTL_BIN");
    std::env::set_var("KUBECTL_BIN", &stub);

    let mut state = state_with_agent(&base);
    Arc::get_mut(&mut state).unwrap().kube =
        Some(Arc::new(naslos_api::kube::Client::new(&namespace)));

    // A raw rotation is blocked while the stale keyNext is present.
    let (status, body) = call(
        state.clone(),
        "POST",
        "/api/datasets/change-key",
        Some(json!({ "name": DATASET, "keyformat": "raw" })),
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    assert!(
        body["error"]
            .as_str()
            .unwrap_or_default()
            .contains("unreconciled"),
        "{body}"
    );

    // lock then unlock (passphrase) clears the stale Secret.
    let _ = call(
        state.clone(),
        "POST",
        "/api/datasets/lock",
        Some(json!({ "name": DATASET })),
    )
    .await;
    let (status, body) = call(
        state.clone(),
        "POST",
        "/api/datasets/unlock",
        Some(json!({ "name": DATASET, "passphrase": "correct horse battery staple" })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert!(
        !secret_path.exists(),
        "the stale raw-key Secret must be deleted on passphrase unlock"
    );

    // The raw rotation now succeeds.
    let (status, body) = call(
        state,
        "POST",
        "/api/datasets/change-key",
        Some(json!({ "name": DATASET, "keyformat": "raw" })),
    )
    .await;
    assert_eq!(
        status,
        StatusCode::OK,
        "the raw rotation must succeed after reconcile: {body}"
    );

    match previous {
        Some(value) => std::env::set_var("KUBECTL_BIN", value),
        None => std::env::remove_var("KUBECTL_BIN"),
    }
}

#[tokio::test]
async fn a_failed_stale_secret_delete_after_passphrase_rotation_is_a_502() {
    let _guard = KUBECTL_LOCK.lock().await;

    let namespace = naslos_api::dataset_encryption::keys_namespace();
    let secret_name = naslos_api::dataset_encryption::secret_name_for_dataset(DATASET).unwrap();
    let dir = std::env::temp_dir().join(format!("naslos-enc-del-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let secret_path = dir.join("secret.json");
    std::fs::write(
        &secret_path,
        serde_json::to_string(&json!({
            "apiVersion": "v1", "kind": "Secret",
            "metadata": { "name": secret_name, "namespace": namespace,
                "annotations": { "naslos.local/dataset": DATASET } },
            "type": "Opaque",
            "data": { "key": base64_encode(&[1u8; 32]) }
        }))
        .unwrap(),
    )
    .unwrap();
    // A stub whose `delete` FAILS.
    let del_log = dir.join("delete.log");
    let script = format!(
        "#!/bin/sh\nif [ \"$1\" = get ]; then cat '{}'; exit 0; fi\nif [ \"$1\" = delete ]; then echo \"$3\" >> '{}'; exit 1; fi\ncat >/dev/null 2>&1; exit 0\n",
        secret_path.display(),
        del_log.display()
    );
    let stub = dir.join("kubectl");
    std::fs::write(&stub, script).unwrap();
    let mut perms = std::fs::metadata(&stub).unwrap().permissions();
    std::os::unix::fs::PermissionsExt::set_mode(&mut perms, 0o755);
    std::fs::set_permissions(&stub, perms).unwrap();

    let base = spawn_agent_passphrase().await;
    let previous = std::env::var_os("KUBECTL_BIN");
    std::env::set_var("KUBECTL_BIN", &stub);

    let mut state = state_with_agent(&base);
    Arc::get_mut(&mut state).unwrap().kube =
        Some(Arc::new(naslos_api::kube::Client::new(&namespace)));

    let (status, body) = call(
        state,
        "POST",
        "/api/datasets/change-key",
        Some(json!({ "name": DATASET, "keyformat": "passphrase", "passphrase": "correct horse battery staple" })),
    )
    .await;

    match previous {
        Some(value) => std::env::set_var("KUBECTL_BIN", value),
        None => std::env::remove_var("KUBECTL_BIN"),
    }

    assert_eq!(status, StatusCode::BAD_GATEWAY, "{body}");
    assert_eq!(body["staleSecretRemoved"], false, "{body}");
    assert!(
        body["error"]
            .as_str()
            .unwrap_or_default()
            .contains(&secret_name),
        "the error must name the Secret: {body}"
    );
    // Exactly one delete attempt was made.
    let attempts = std::fs::read_to_string(&del_log).unwrap_or_default();
    assert_eq!(
        attempts.lines().count(),
        1,
        "exactly one delete attempt: {attempts}"
    );
}
