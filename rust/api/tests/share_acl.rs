//! Contract tests for the share ACL routes (FR-ACL-03): the API must surface
//! the agent's report for an OpenZFS 2.4 dataset, where `acltype` is `posix`
//! (the `posixacl` spelling is only a `zfs set` input alias).

use axum::body::Body;
use axum::extract::ConnectInfo;
use axum::http::{Request, StatusCode};
use axum::routing::get;
use axum::{Json, Router};
use http_body_util::BodyExt;
use naslos_api::server::build_router;
use naslos_api::state::AppState;
use serde_json::Value;
use std::net::SocketAddr;
use std::sync::Arc;
use tower::ServiceExt;

const SECRET: &str = "test-proxy-secret";

/// A fake agent whose ACL read reports a real OpenZFS 2.4 dataset.
async fn fake_agent(acltype: &str, acl_supported: bool, error: &str) -> String {
    let acltype = acltype.to_string();
    let error = error.to_string();
    let app = Router::new().route(
        "/api/v1/shares/acl",
        get(move || {
            let acltype = acltype.clone();
            let error = error.clone();
            async move {
                Json(serde_json::json!({
                    "path": "/var/mnt/tank/media",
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
                    "acltype": acltype,
                    "xattr": "sa",
                    "aclSupported": acl_supported,
                    "aclSupportError": error
                }))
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

fn state_with_agent(base: &str) -> Arc<AppState> {
    let mut state = AppState::for_test(SECRET);
    state.agent = Some(Arc::new(
        naslos_api::agent::Client::new(base, "token", "").unwrap(),
    ));
    state.shares = std::sync::Mutex::new(naslos_api::shares::Manager::new("", "/var/mnt"));
    Arc::new(state)
}

async fn get_acl(state: Arc<AppState>) -> (StatusCode, Value) {
    let mut req = Request::builder()
        .method("GET")
        .uri("/api/shares/acl?path=/var/mnt/tank/media")
        .header("X-Naslos-Proxy-Secret", SECRET)
        .header("Remote-User", "admin")
        .header("Remote-Groups", "naslos_admins")
        .body(Body::empty())
        .unwrap();
    req.extensions_mut()
        .insert(ConnectInfo(SocketAddr::from(([127, 0, 0, 1], 40000))));
    let resp = build_router(state).oneshot(req).await.unwrap();
    let status = resp.status();
    let bytes = resp.into_body().collect().await.unwrap().to_bytes();
    let value = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
    (status, value)
}

#[tokio::test]
async fn acl_supported_is_true_for_the_reported_posix_type() {
    let base = fake_agent("posix", true, "").await;
    let (status, body) = get_acl(state_with_agent(&base)).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["aclSupported"], true, "{body}");
    assert_eq!(body["acltype"], "posix", "{body}");
    assert_eq!(body["xattr"], "sa", "{body}");
    assert_eq!(body["aclSupportError"], "", "{body}");
    assert_eq!(body["preset"], "group-write", "{body}");
}

#[tokio::test]
async fn an_unsupported_dataset_keeps_its_error_visible() {
    let base = fake_agent(
        "nfsv4",
        false,
        "the dataset does not support POSIX ACLs: acltype is \"nfsv4\" (must be \"posix\")",
    )
    .await;
    let (status, body) = get_acl(state_with_agent(&base)).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["aclSupported"], false, "{body}");
    assert_eq!(body["acltype"], "nfsv4", "{body}");
    assert!(
        body["aclSupportError"]
            .as_str()
            .unwrap_or("")
            .contains("acltype is \"nfsv4\""),
        "{body}"
    );
}

// ---- FR-ACL-08: per-dataset ACL type + explicit migration -----------------

/// A fake agent that records the requests it receives and answers both the
/// ACL-type read (`GET /api/v1/shares/acltype`) and the migration
/// (`PUT /api/v1/shares/acltype`).
struct AclTypeAgent {
    read: Value,
    requests: Arc<std::sync::Mutex<Vec<String>>>,
}

async fn spawn_acltype_agent(agent: AclTypeAgent) -> String {
    let read = Arc::new(agent.read);
    let requests = agent.requests.clone();
    let app = Router::new()
        .route(
            "/api/v1/datasets",
            get(|| async { Json(serde_json::json!([{"name": "tank/media", "mountpoint": "/var/mnt/tank/media", "acltype": "posix"}])) }),
        )
        .route(
            "/api/v1/shares/acltype",
            get({
                let read = read.clone();
                move || {
                    let read = read.clone();
                    async move { Json((*read).clone()) }
                }
            })
            .put({
                let requests = requests.clone();
                move |req: Request<Body>| {
                    let requests = requests.clone();
                    async move {
                        let (parts, body) = req.into_parts();
                        let bytes = body.collect().await.unwrap().to_bytes();
                        requests.lock().unwrap().push(format!(
                            "{} {} | {}",
                            parts.method,
                            parts.uri,
                            String::from_utf8_lossy(&bytes)
                        ));
                        Json(serde_json::json!({
                            "dataset": "tank/media",
                            "path": "/var/mnt/tank/media",
                            "previousAcltype": "posix",
                            "acltype": "off",
                            "recursive": false,
                            "snapshot": "tank/media@naslos-acltype-pre-1",
                            "rollback": "To restore the previous ACLs: …"
                        }))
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

fn acltype_state(base: &str) -> Arc<AppState> {
    let mut state = AppState::for_test(SECRET);
    state.agent = Some(Arc::new(
        naslos_api::agent::Client::new(base, "token", "").unwrap(),
    ));
    Arc::new(state)
}

async fn call_acltype(
    state: Arc<AppState>,
    method: &str,
    uri: &str,
    body: Option<Value>,
) -> (StatusCode, Value) {
    let mut builder = Request::builder()
        .method(method)
        .uri(uri)
        .header("X-Naslos-Proxy-Secret", SECRET)
        .header("Remote-User", "admin")
        .header("Remote-Groups", "naslos_admins");
    let req = match body {
        Some(v) => {
            builder = builder.header("content-type", "application/json");
            builder.body(Body::from(v.to_string())).unwrap()
        }
        None => builder.body(Body::empty()).unwrap(),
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
async fn acl_type_is_exposed_per_dataset() {
    let requests = Arc::new(std::sync::Mutex::new(Vec::new()));
    let base = spawn_acltype_agent(AclTypeAgent {
        read: serde_json::json!({
            "dataset": "tank/media",
            "path": "/var/mnt/tank/media",
            "acltype": "posix",
            "xattr": "sa",
            "descendants": ["tank/media/photos"],
            "supportedTargets": ["posix", "off"]
        }),
        requests,
    })
    .await;
    let (status, body) = call_acltype(
        acltype_state(&base),
        "GET",
        "/api/shares/acl/type?path=/var/mnt/tank/media",
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["dataset"], "tank/media");
    assert_eq!(body["acltype"], "posix");
    assert_eq!(
        body["descendants"],
        serde_json::json!(["tank/media/photos"])
    );
    assert_eq!(
        body["supportedTargets"],
        serde_json::json!(["posix", "off"]),
        "nfsv4 must not be offered while FR-ACL-07 is open"
    );
}

#[tokio::test]
async fn acl_type_migration_requires_the_dataset_confirmation() {
    let requests = Arc::new(std::sync::Mutex::new(Vec::new()));
    let base = spawn_acltype_agent(AclTypeAgent {
        read: serde_json::json!({
            "dataset": "tank/media",
            "path": "/var/mnt/tank/media",
            "acltype": "posix",
            "xattr": "sa",
            "descendants": [],
            "supportedTargets": ["posix", "off"]
        }),
        requests: requests.clone(),
    })
    .await;
    // Without the exact dataset name in `confirm`, the migration is refused and
    // no PUT reaches the agent: no silent flip.
    let (status, body) = call_acltype(
        acltype_state(&base),
        "POST",
        "/api/shares/acl/type",
        Some(serde_json::json!({
            "path": "/var/mnt/tank/media",
            "target": "off",
            "confirm": "yes"
        })),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    assert!(
        body["error"].as_str().unwrap().contains("confirm"),
        "{body}"
    );
    assert!(
        requests.lock().unwrap().is_empty(),
        "a refused migration must not reach the agent"
    );
}

#[tokio::test]
async fn acl_type_migration_refuses_nfsv4() {
    let requests = Arc::new(std::sync::Mutex::new(Vec::new()));
    let base = spawn_acltype_agent(AclTypeAgent {
        read: serde_json::json!({
            "dataset": "tank/media",
            "path": "/var/mnt/tank/media",
            "acltype": "posix",
            "xattr": "sa",
            "descendants": [],
            "supportedTargets": ["posix", "off"]
        }),
        requests: requests.clone(),
    })
    .await;
    let (status, body) = call_acltype(
        acltype_state(&base),
        "POST",
        "/api/shares/acl/type",
        Some(serde_json::json!({
            "path": "/var/mnt/tank/media",
            "target": "nfsv4",
            "confirm": "tank/media"
        })),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    assert!(
        body["error"].as_str().unwrap().contains("not offered"),
        "{body}"
    );
    assert!(requests.lock().unwrap().is_empty());
}

#[tokio::test]
async fn acl_type_migration_sends_the_snapshot_and_records_an_audit_entry() {
    let requests = Arc::new(std::sync::Mutex::new(Vec::new()));
    let base = spawn_acltype_agent(AclTypeAgent {
        read: serde_json::json!({
            "dataset": "tank/media",
            "path": "/var/mnt/tank/media",
            "acltype": "posix",
            "xattr": "sa",
            "descendants": [],
            "supportedTargets": ["posix", "off"]
        }),
        requests: requests.clone(),
    })
    .await;
    let state = acltype_state(&base);
    let (status, body) = call_acltype(
        state.clone(),
        "POST",
        "/api/shares/acl/type",
        Some(serde_json::json!({
            "path": "/var/mnt/tank/media",
            "target": "off",
            "recursive": false,
            "confirm": "tank/media"
        })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["acltype"], "off");

    let sent = requests.lock().unwrap().clone();
    assert_eq!(sent.len(), 1, "{sent:?}");
    assert!(
        sent[0].starts_with("PUT /api/v1/shares/acltype"),
        "{sent:?}"
    );
    assert!(
        sent[0].contains("naslos-acltype-pre-"),
        "the migration must request a rollback snapshot: {sent:?}"
    );

    // FR-ACL-09: the explicit migration records an audit entry.
    let records = state
        .audit
        .query(&naslos_api::audit::AuditQuery::default())
        .expect("audit query")
        .records;
    assert!(
        records
            .iter()
            .any(|record| record["action"]["name"] == "shares.acltype.migrate"),
        "the ACL-type migration must be audited: {records:?}"
    );
}

#[tokio::test]
async fn acl_type_migration_refuses_a_path_outside_the_share_root() {
    let requests = Arc::new(std::sync::Mutex::new(Vec::new()));
    let base = spawn_acltype_agent(AclTypeAgent {
        read: serde_json::json!({}),
        requests: requests.clone(),
    })
    .await;
    let (status, body) = call_acltype(
        acltype_state(&base),
        "POST",
        "/api/shares/acl/type",
        Some(serde_json::json!({
            "path": "/etc/passwd",
            "target": "off",
            "confirm": "tank/media"
        })),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    // Prove the guard is path confinement, not a confirm mismatch that would
    // also fail: `tank/media` does not equal `/etc/passwd`, so isolate the
    // confinement error text and require no agent read to have happened.
    assert!(
        body["error"]
            .as_str()
            .unwrap()
            .contains("path must be inside"),
        "{body}"
    );
    assert!(requests.lock().unwrap().is_empty());
}

// ---- FR-ACL-09: dry-run preview records no write -------------------------

/// A fake agent that answers the live ACL read and records any write attempt.
/// `mode` is the live path's mode (so a test can cover setgid/sticky bits) and
/// `supported` controls the dataset ACL support the read reports.
async fn spawn_dryrun_agent(
    mode: &str,
    supported: bool,
) -> (String, Arc<std::sync::Mutex<Vec<String>>>) {
    let requests = Arc::new(std::sync::Mutex::new(Vec::new()));
    let writes = requests.clone();
    let mode = mode.to_string();
    let support_error = if supported {
        String::new()
    } else {
        "the dataset does not support POSIX ACLs: acltype is \"nfsv4\"".to_string()
    };
    let app = Router::new().route(
        "/api/v1/shares/acl",
        get(move || {
            let mode = mode.clone();
            let support_error = support_error.clone();
            async move {
                Json(serde_json::json!({
                    "path": "/var/mnt/tank/media",
                    "owner": "10001",
                    "group": "10000",
                    "mode": mode,
                    "isDirectory": true,
                    "access": [
                        {"tag": "user", "read": true, "write": true, "execute": true},
                        {"tag": "group", "read": true, "write": true, "execute": true},
                        {"tag": "mask", "read": true, "write": true, "execute": true},
                        {"tag": "other", "read": false, "write": false, "execute": false}
                    ],
                    "acltype": if supported { "posix" } else { "nfsv4" },
                    "xattr": "sa",
                    "aclSupported": supported,
                    "aclSupportError": support_error
                }))
            }
        })
        .put({
            let writes = writes.clone();
            move |req: Request<Body>| {
                let writes = writes.clone();
                async move {
                    let (parts, body) = req.into_parts();
                    let bytes = body.collect().await.unwrap().to_bytes();
                    writes.lock().unwrap().push(format!(
                        "{} {} | {}",
                        parts.method,
                        parts.uri,
                        String::from_utf8_lossy(&bytes)
                    ));
                    Json(serde_json::json!({}))
                }
            }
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
async fn a_dry_run_previews_the_mode_and_entries_without_a_write() {
    let (base, writes) = spawn_dryrun_agent("0770", true).await;
    let state = state_with_agent(&base);
    let (status, body) = call_acltype(
        state,
        "PUT",
        "/api/shares/acl",
        Some(serde_json::json!({
            "path": "/var/mnt/tank/media",
            "preset": "private",
            "dryRun": true
        })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["dryRun"], true, "{body}");
    assert_eq!(body["preset"], "private", "{body}");
    assert_eq!(body["mode"], "0700", "{body}");
    assert!(
        writes.lock().unwrap().is_empty(),
        "a dry-run must not write: {:?}",
        writes.lock().unwrap()
    );
}

#[tokio::test]
async fn a_dry_run_keeps_the_live_setuid_setgid_and_sticky_bits() {
    let (base, _writes) = spawn_dryrun_agent("7770", true).await;
    let state = state_with_agent(&base);
    let (status, body) = call_acltype(
        state,
        "PUT",
        "/api/shares/acl",
        Some(serde_json::json!({
            "path": "/var/mnt/tank/media",
            "preset": "group-write",
            "dryRun": true
        })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(
        body["mode"], "7770",
        "the preview must keep the live setuid/setgid/sticky bits: {body}"
    );
}

#[tokio::test]
async fn a_dry_run_refuses_what_the_write_would_refuse() {
    // A dataset without POSIX ACL support: the write refuses it, so the dry-run
    // must refuse it identically rather than preview a bogus result.
    let (base, writes) = spawn_dryrun_agent("0770", false).await;
    let state = state_with_agent(&base);
    let (status, body) = call_acltype(
        state,
        "PUT",
        "/api/shares/acl",
        Some(serde_json::json!({
            "path": "/var/mnt/tank/media",
            "preset": "group-write",
            "dryRun": true
        })),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    assert!(
        body["error"]
            .as_str()
            .unwrap()
            .contains("does not support POSIX ACLs"),
        "{body}"
    );
    assert!(
        writes.lock().unwrap().is_empty(),
        "a refused dry-run must not write"
    );
}

#[tokio::test]
async fn acl_type_migration_refuses_a_dataset_a_share_is_serving() {
    let requests = Arc::new(std::sync::Mutex::new(Vec::new()));
    let base = spawn_acltype_agent(AclTypeAgent {
        read: serde_json::json!({
            "dataset": "tank/media",
            "path": "/var/mnt/tank/media",
            "acltype": "posix",
            "xattr": "sa",
            "descendants": [],
            "supportedTargets": ["posix", "off"]
        }),
        requests: requests.clone(),
    })
    .await;
    let mut state = AppState::for_test(SECRET);
    state.agent = Some(Arc::new(
        naslos_api::agent::Client::new(&base, "token", "").unwrap(),
    ));
    state.shares = std::sync::Mutex::new(naslos_api::shares::Manager::new("", "/var/mnt"));
    state
        .shares
        .lock()
        .unwrap()
        .create(&naslos_api::shares::CreateShareRequest {
            name: "media".into(),
            path: "/var/mnt/tank/media".into(),
            protocol: naslos_api::shares::Protocol::Smb,
            browseable: Some(true),
            enabled: Some(true),
            ..Default::default()
        })
        .expect("share");
    let state = Arc::new(state);

    let (status, body) = call_acltype(
        state,
        "POST",
        "/api/shares/acl/type",
        Some(serde_json::json!({
            "path": "/var/mnt/tank/media",
            "target": "off",
            "confirm": "tank/media"
        })),
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    assert!(body["error"].as_str().unwrap().contains("share"), "{body}");
    assert!(
        requests.lock().unwrap().is_empty(),
        "a blocked migration must not reach the agent's write path"
    );
}

#[tokio::test]
async fn a_recursive_migration_refuses_a_vm_tree_descendant() {
    // The BASE dataset is clean, but a descendant is a VM disk tree; the base
    // check cannot see it (VM ownership is name-based, not mountpoint-based), so
    // the descendant loop must refuse it.
    let requests = Arc::new(std::sync::Mutex::new(Vec::new()));
    let base = spawn_acltype_agent(AclTypeAgent {
        read: serde_json::json!({
            "dataset": "tank",
            "path": "/var/mnt/tank",
            "acltype": "posix",
            "xattr": "sa",
            "descendants": ["tank/vms/disk0"],
            "supportedTargets": ["posix", "off"]
        }),
        requests: requests.clone(),
    })
    .await;
    let state = acltype_state(&base);

    let (status, body) = call_acltype(
        state,
        "POST",
        "/api/shares/acl/type",
        Some(serde_json::json!({
            "path": "/var/mnt/tank",
            "target": "off",
            "recursive": true,
            "confirm": "tank"
        })),
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    let error = body["error"].as_str().unwrap();
    // Assert on the descendant-specific text, not a base message that merely
    // happens to name the path: removing the loop must fail this test.
    assert!(
        error.contains("refusing a recursive ACL-type migration")
            && error.contains("descendant dataset tank/vms/disk0"),
        "{body}"
    );
    assert!(requests.lock().unwrap().is_empty());
}

#[tokio::test]
async fn acl_type_migration_forwards_the_normalized_target() {
    // `POSIX` is accepted as an input spelling but must reach the agent as the
    // canonical `posix` (never a raw value the agent would reject).
    let requests = Arc::new(std::sync::Mutex::new(Vec::new()));
    let base = spawn_acltype_agent(AclTypeAgent {
        read: serde_json::json!({
            "dataset": "tank/media",
            "path": "/var/mnt/tank/media",
            "acltype": "off",
            "xattr": "sa",
            "descendants": [],
            "supportedTargets": ["posix", "off"]
        }),
        requests: requests.clone(),
    })
    .await;
    let (status, body) = call_acltype(
        acltype_state(&base),
        "POST",
        "/api/shares/acl/type",
        Some(serde_json::json!({
            "path": "/var/mnt/tank/media",
            "target": "POSIX",
            "confirm": "tank/media"
        })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let sent = requests.lock().unwrap().clone();
    assert_eq!(sent.len(), 1, "{sent:?}");
    assert!(
        sent[0].contains("\"target\":\"posix\""),
        "the agent must receive the normalized target: {sent:?}"
    );
}

#[tokio::test]
async fn a_recursive_migration_refuses_a_share_served_descendant() {
    // A share on a descendant path must still refuse the recursive migration.
    // (The base subtree scan catches it because a share mountpoint under a
    // descendant overlaps the base; the VM-named descendant below is the case
    // only the per-descendant loop can see.)
    let requests = Arc::new(std::sync::Mutex::new(Vec::new()));
    let base = spawn_acltype_agent(AclTypeAgent {
        read: serde_json::json!({
            "dataset": "tank",
            "path": "/var/mnt/tank",
            "acltype": "posix",
            "xattr": "sa",
            "descendants": ["tank/projects"],
            "supportedTargets": ["posix", "off"]
        }),
        requests: requests.clone(),
    })
    .await;
    let mut state = AppState::for_test(SECRET);
    state.agent = Some(Arc::new(
        naslos_api::agent::Client::new(&base, "token", "").unwrap(),
    ));
    state.shares = std::sync::Mutex::new(naslos_api::shares::Manager::new("", "/var/mnt"));
    state
        .shares
        .lock()
        .unwrap()
        .create(&naslos_api::shares::CreateShareRequest {
            name: "projects".into(),
            path: "/var/mnt/tank/projects".into(),
            protocol: naslos_api::shares::Protocol::Smb,
            browseable: Some(true),
            enabled: Some(true),
            ..Default::default()
        })
        .expect("share");
    let state = Arc::new(state);

    let (status, body) = call_acltype(
        state,
        "POST",
        "/api/shares/acl/type",
        Some(serde_json::json!({
            "path": "/var/mnt/tank",
            "target": "off",
            "recursive": true,
            "confirm": "tank"
        })),
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    assert!(body["error"].as_str().unwrap().contains("share"), "{body}");
    assert!(requests.lock().unwrap().is_empty());
}
