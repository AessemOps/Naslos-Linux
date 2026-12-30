//! naslos-files A1 route handlers.

use super::error::{json_response, read_json, write_error, MAX_JSON_BODY_BYTES};
use super::AppState;
use crate::dataset::{filter_roots, visible_candidates, DatasetMeta, VisibilityRequest};
use crate::identity::IdentityError;
use crate::naslos::{ensure_naslos, parse_purpose};
use crate::path::validate_dataset_name;
use axum::body::Body;
use axum::extract::State;
use axum::http::StatusCode;
use axum::response::Response;
use serde::Deserialize;
use std::collections::HashMap;
use std::sync::Arc;

pub async fn health() -> Response {
    json_response(
        StatusCode::OK,
        &serde_json::json!({ "status": "ok", "service": "naslos-files" }),
    )
}

pub async fn ready(State(state): State<Arc<AppState>>) -> Response {
    if !state.datasets_root.is_dir() {
        return write_error(
            StatusCode::SERVICE_UNAVAILABLE,
            format!(
                "datasets root {} is not available",
                state.datasets_root.display()
            ),
        );
    }
    json_response(
        StatusCode::OK,
        &serde_json::json!({
            "status": "ok",
            "service": "naslos-files",
            "datasetsRoot": state.datasets_root,
            "identityCacheTtlSecs": state.identity.cache_ttl().as_secs(),
        }),
    )
}

#[derive(Default, Deserialize)]
struct ResolveBody {
    #[serde(default)]
    uid: String,
}

pub async fn identity_resolve(State(state): State<Arc<AppState>>, body: Body) -> Response {
    let req: ResolveBody = match read_json(body, MAX_JSON_BODY_BYTES).await {
        Ok(req) => req,
        Err(resp) => return resp,
    };
    if req.uid.trim().is_empty() {
        return write_error(StatusCode::BAD_REQUEST, "uid is required");
    }
    match state.identity.resolve(&req.uid).await {
        Ok(identity) => json_response(StatusCode::OK, &identity),
        Err(IdentityError::Refused(msg)) => write_error(StatusCode::FORBIDDEN, msg),
        Err(IdentityError::Unavailable(msg)) => write_error(
            StatusCode::SERVICE_UNAVAILABLE,
            format!("LDAP unavailable: {msg}"),
        ),
    }
}

#[derive(Default, Deserialize)]
#[serde(rename_all = "camelCase")]
struct VisibleBody {
    #[serde(default)]
    uid: String,
    #[serde(default)]
    datasets: Vec<DatasetMeta>,
    #[serde(default)]
    share_targets: Vec<String>,
    #[serde(default)]
    buddy_receive: Option<String>,
}

pub async fn datasets_visible(State(state): State<Arc<AppState>>, body: Body) -> Response {
    let req: VisibleBody = match read_json(body, MAX_JSON_BODY_BYTES).await {
        Ok(req) => req,
        Err(resp) => return resp,
    };
    if req.uid.trim().is_empty() {
        return write_error(StatusCode::BAD_REQUEST, "uid is required");
    }
    let identity = match state.identity.resolve(&req.uid).await {
        Ok(identity) => identity,
        Err(IdentityError::Refused(msg)) => return write_error(StatusCode::FORBIDDEN, msg),
        Err(IdentityError::Unavailable(msg)) => {
            return write_error(
                StatusCode::SERVICE_UNAVAILABLE,
                format!("LDAP unavailable: {msg}"),
            )
        }
    };

    let visibility = VisibilityRequest {
        uid: identity.uid.clone(),
        datasets: req.datasets,
        share_targets: req.share_targets,
        buddy_receive: req.buddy_receive,
    };
    let mut probed: HashMap<String, bool> = HashMap::new();
    for candidate in visible_candidates(&visibility) {
        if candidate.locked {
            continue;
        }
        let accessible = match state
            .root_probe
            .can_open(&identity, &candidate.dataset.name)
            .await
        {
            Ok(value) => value,
            Err(e) => {
                tracing::warn!(
                    "worker root probe failed for {}: {e}",
                    candidate.dataset.name
                );
                false
            }
        };
        probed.insert(candidate.dataset.name.clone(), accessible);
    }
    let roots = filter_roots(&visibility, identity.admin(), |name| {
        *probed.get(name).unwrap_or(&false)
    });
    json_response(StatusCode::OK, &serde_json::json!({ "roots": roots }))
}

#[derive(Default, Deserialize)]
struct LifecycleBody {
    #[serde(default)]
    dataset: String,
    #[serde(default)]
    operation: String,
}

pub async fn quiesce(State(state): State<Arc<AppState>>, body: Body) -> Response {
    let req: LifecycleBody = match read_json(body, MAX_JSON_BODY_BYTES).await {
        Ok(req) => req,
        Err(resp) => return resp,
    };
    if let Err(e) = validate_dataset_name(&req.dataset) {
        return write_error(StatusCode::BAD_REQUEST, e.to_string());
    }
    let operation = if req.operation.trim().is_empty() {
        "maintenance".to_string()
    } else {
        req.operation.clone()
    };
    let jobs_stopped = state.jobs.stop_dataset(&req.dataset).await;
    let workers_ended = match &state.workers {
        Some(workers) => workers.end_all().await,
        None => 0,
    };
    state
        .quiesced
        .lock()
        .await
        .insert(req.dataset.clone(), operation.clone());
    tracing::info!(
        "quiesced {} for {} (jobs={}, workers={})",
        req.dataset,
        operation,
        jobs_stopped,
        workers_ended
    );
    json_response(
        StatusCode::OK,
        &serde_json::json!({
            "status": "quiesced",
            "dataset": req.dataset,
            "operation": operation,
            "jobsStopped": jobs_stopped,
            "workersEnded": workers_ended,
            "filesClosed": workers_ended,
        }),
    )
}

pub async fn resume(State(state): State<Arc<AppState>>, body: Body) -> Response {
    let req: LifecycleBody = match read_json(body, MAX_JSON_BODY_BYTES).await {
        Ok(req) => req,
        Err(resp) => return resp,
    };
    if let Err(e) = validate_dataset_name(&req.dataset) {
        return write_error(StatusCode::BAD_REQUEST, e.to_string());
    }
    state.quiesced.lock().await.remove(&req.dataset);
    let operation = if req.operation.trim().is_empty() {
        "unlock".to_string()
    } else {
        req.operation.clone()
    };
    json_response(
        StatusCode::OK,
        &serde_json::json!({
            "status": "resumed",
            "dataset": req.dataset,
            "operation": operation,
            "deferredCleanup": 0,
            "rebuildQueued": false,
        }),
    )
}

#[derive(Default, Deserialize)]
struct NaslosEnsureBody {
    #[serde(default)]
    dataset: String,
    #[serde(default)]
    purpose: String,
    #[serde(default)]
    uid: Option<u32>,
    #[serde(default)]
    gid: Option<u32>,
}

pub async fn naslos_ensure(State(state): State<Arc<AppState>>, body: Body) -> Response {
    let req: NaslosEnsureBody = match read_json(body, MAX_JSON_BODY_BYTES).await {
        Ok(req) => req,
        Err(resp) => return resp,
    };
    if let Err(e) = validate_dataset_name(&req.dataset) {
        return write_error(StatusCode::BAD_REQUEST, e.to_string());
    }
    let purpose = match parse_purpose(&req.purpose, req.uid, req.gid) {
        Ok(purpose) => purpose,
        Err(e) => return write_error(StatusCode::BAD_REQUEST, e),
    };
    let root = state.datasets_root.join(&req.dataset);
    let report = match tokio::task::spawn_blocking(move || ensure_naslos(&root, purpose)).await {
        Ok(Ok(report)) => report,
        Ok(Err(e)) => return write_error(StatusCode::CONFLICT, e),
        Err(e) => return write_error(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()),
    };
    json_response(StatusCode::OK, &report)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::identity::{IdentityBackend, IdentityResolver, WorkerIdentity};
    use crate::server::{Options, Server};
    use crate::worker::RootProbe;
    use async_trait::async_trait;
    use axum::http::Request;
    use naslos_identity::Person;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Arc;
    use tower::ServiceExt;

    struct FakeIdentity {
        ids: (i32, i32),
        person: Person,
        calls: AtomicUsize,
    }

    #[async_trait]
    impl IdentityBackend for FakeIdentity {
        async fn posix_ids(&self, _uid: &str) -> Result<(i32, i32), String> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            Ok(self.ids)
        }
        async fn person(&self, _uid: &str) -> Result<Person, String> {
            Ok(self.person.clone())
        }
    }

    struct FakeProbe {
        allowed: Vec<String>,
    }

    #[async_trait]
    impl RootProbe for FakeProbe {
        async fn can_open(
            &self,
            _identity: &WorkerIdentity,
            dataset: &str,
        ) -> Result<bool, String> {
            Ok(self.allowed.iter().any(|a| a == dataset))
        }
    }

    fn test_server(root: std::path::PathBuf, allowed: Vec<&str>) -> Server {
        let backend = Arc::new(FakeIdentity {
            ids: (10001, 10000),
            person: Person {
                uid: "alice".into(),
                enabled: true,
                groups: vec!["naslos_users".into()],
                ..Default::default()
            },
            calls: AtomicUsize::new(0),
        });
        Server::new(
            "127.0.0.1:0",
            Options {
                auth_token: "token".into(),
                datasets_root: root,
                identity: Arc::new(IdentityResolver::new(
                    backend,
                    crate::identity::DEFAULT_CACHE_TTL,
                )),
                root_probe: Some(Arc::new(FakeProbe {
                    allowed: allowed.into_iter().map(str::to_string).collect(),
                })),
                ..Default::default()
            },
        )
    }

    fn req(uri: &str) -> Request<Body> {
        Request::builder()
            .uri(uri)
            .header("authorization", "Bearer token")
            .body(Body::empty())
            .unwrap()
    }

    #[tokio::test]
    async fn health_and_ready_are_public() {
        let dir = tempfile::tempdir().unwrap();
        let server = test_server(dir.path().to_path_buf(), vec![]);
        for uri in ["/health", "/ready"] {
            let response = server
                .router()
                .oneshot(Request::builder().uri(uri).body(Body::empty()).unwrap())
                .await
                .unwrap();
            assert_eq!(response.status(), StatusCode::OK, "{uri}");
        }
    }

    #[tokio::test]
    async fn every_api_route_requires_the_token() {
        let dir = tempfile::tempdir().unwrap();
        let server = test_server(dir.path().to_path_buf(), vec![]);
        for uri in [
            "/api/v1/identity/resolve",
            "/api/v1/datasets/visible",
            "/api/v1/quiesce",
            "/api/v1/resume",
            "/api/v1/naslos/ensure",
        ] {
            let response = server
                .router()
                .oneshot(
                    Request::builder()
                        .method("POST")
                        .uri(uri)
                        .body(Body::empty())
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(response.status(), StatusCode::UNAUTHORIZED, "{uri}");
        }
    }

    #[tokio::test]
    async fn token_authenticates_identity_and_visible_roots() {
        let dir = tempfile::tempdir().unwrap();
        let server = test_server(dir.path().to_path_buf(), vec!["tank/data"]);
        let identity = server
            .router()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/api/v1/identity/resolve")
                    .header("authorization", "Bearer token")
                    .header("content-type", "application/json")
                    .body(Body::from(r#"{"uid":"alice"}"#))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(identity.status(), StatusCode::OK);

        let visible = server
            .router()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/api/v1/datasets/visible")
                    .header("authorization", "Bearer token")
                    .header("content-type", "application/json")
                    .body(Body::from(
                        serde_json::json!({
                            "uid": "alice",
                            "datasets": [
                                {"name":"tank/data","guid":"g1","mountpoint":"/var/mnt/tank/data","kind":"filesystem","encryption":"off","keystatus":"none","mounted":true},
                                {"name":"tank/private","guid":"g2","mountpoint":"/var/mnt/tank/private","kind":"filesystem","encryption":"off","keystatus":"none","mounted":true}
                            ],
                            "shareTargets": [],
                            "buddyReceive": null
                        })
                        .to_string(),
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(visible.status(), StatusCode::OK);
        let body = axum::body::to_bytes(visible.into_body(), usize::MAX)
            .await
            .unwrap();
        let value: serde_json::Value = serde_json::from_slice(&body).unwrap();
        let roots = value["roots"].as_array().unwrap();
        assert_eq!(roots.len(), 1);
        assert_eq!(roots[0]["dataset"], "tank/data");
    }

    #[tokio::test]
    async fn quiesce_and_resume_track_state() {
        let dir = tempfile::tempdir().unwrap();
        let server = test_server(dir.path().to_path_buf(), vec![]);
        let response = server
            .router()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/api/v1/quiesce")
                    .header("authorization", "Bearer token")
                    .header("content-type", "application/json")
                    .body(Body::from(
                        r#"{"dataset":"tank/data","operation":"rollback"}"#,
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let response = server
            .router()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/api/v1/resume")
                    .header("authorization", "Bearer token")
                    .header("content-type", "application/json")
                    .body(Body::from(
                        r#"{"dataset":"tank/data","operation":"unlock"}"#,
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let _ = req("/api/v1/quiesce");
    }
}
