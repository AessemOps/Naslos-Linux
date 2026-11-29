//! API contract for per-user/per-group quotas (FR-QUO): dataset validation,
//! zvol refusal, the identity requirement and the size/kind gates all fail
//! before any quota reaches the agent.

use axum::body::Body;
use axum::extract::ConnectInfo;
use axum::http::{Request, StatusCode};
use axum::routing::get;
use axum::{Json, Router};
use http_body_util::BodyExt;
use naslos_api::agent::Client as AgentClient;
use naslos_api::server::build_router;
use naslos_api::state::{AppState, Cidr};
use serde_json::{json, Value};
use std::net::SocketAddr;
use std::sync::Arc;
use tower::ServiceExt;

const SECRET: &str = "test-proxy-secret";

/// A mock agent that reports one zvol (`tank/vol`) and any datasets call.
async fn spawn_agent() -> String {
    let app = Router::new()
        .route(
            "/api/v1/zvols",
            get(|| async {
                Json(json!([{
                    "name": "tank/vol", "volsize": "10G", "volsizeBytes": 10737418240i64,
                    "volblocksize": "16K", "compression": "zstd",
                    "used": "1G", "avail": "9G", "refer": "1G"
                }]))
            }),
        )
        .route(
            "/api/v1/datasets",
            get(|| async { Json(json!([{ "name": "tank/data" }])) }),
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
    let mut state = AppState::for_test(SECRET);
    state.agent = Some(Arc::new(agent));
    state.trusted_cidrs = vec![Cidr::parse("0.0.0.0/0").unwrap()];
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
async fn a_bad_dataset_name_is_refused_before_the_agent() {
    let base = spawn_agent().await;
    let state = state_with_agent(&base);
    for path in [
        "/api/datasets/quotas?dataset=tank",
        "/api/datasets/quotas?dataset=tank%2Fdata%40snap",
        "/api/datasets/quotas?dataset=tank%2F..%2Fetc",
    ] {
        let (status, body) = call(state.clone(), "GET", path, None).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{path}: {body}");
    }
}

#[tokio::test]
async fn a_zvol_cannot_take_a_per_user_quota() {
    let base = spawn_agent().await;
    let state = state_with_agent(&base);
    let (status, body) = call(
        state,
        "PUT",
        "/api/datasets/quotas",
        Some(json!({ "dataset": "tank/vol", "kind": "user", "name": "alice", "size": "10G" })),
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    assert!(
        body["error"].as_str().unwrap_or("").contains("zvol"),
        "{body}"
    );
}

#[tokio::test]
async fn kind_and_size_are_validated_before_the_directory_is_read() {
    let base = spawn_agent().await;
    let state = state_with_agent(&base);
    for body in [
        json!({ "dataset": "tank/data", "kind": "users", "name": "alice", "size": "10G" }),
        json!({ "dataset": "tank/data", "kind": "user", "name": "alice", "size": "0" }),
        json!({ "dataset": "tank/data", "kind": "user", "name": "alice", "size": "10X" }),
        json!({ "dataset": "tank/data", "kind": "user", "size": "10G" }),
    ] {
        let (status, b) = call(
            state.clone(),
            "PUT",
            "/api/datasets/quotas",
            Some(body.clone()),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{body}: {b}");
    }
}

#[tokio::test]
async fn without_identity_the_listing_is_unavailable() {
    let base = spawn_agent().await;
    let state = state_with_agent(&base);
    let (status, body) = call(
        state,
        "GET",
        "/api/datasets/quotas?dataset=tank%2Fdata",
        None,
    )
    .await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE, "{body}");
}

#[tokio::test]
async fn delete_requires_a_kind_and_an_identity() {
    let base = spawn_agent().await;
    let state = state_with_agent(&base);
    for uri in [
        "/api/datasets/quotas?dataset=tank%2Fdata&name=alice",
        "/api/datasets/quotas?dataset=tank%2Fdata&kind=user",
        "/api/datasets/quotas?dataset=tank%2Fdata&kind=user&id=abc",
    ] {
        let (status, body) = call(state.clone(), "DELETE", uri, None).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{uri}: {body}");
    }
}
