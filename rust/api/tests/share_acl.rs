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
