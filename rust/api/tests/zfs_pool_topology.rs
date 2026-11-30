//! Pool topology routes (FR-STO-12/13/14): the API validates the disk paths,
//! the typed confirmation and the busy-pool guard before it calls the agent,
//! and the spare response never claims auto-activation (no ZED service).

use axum::body::Body;
use axum::extract::{ConnectInfo, Path};
use axum::http::{Request, StatusCode};
use axum::routing::{get, post};
use axum::{Json, Router};
use http_body_util::BodyExt;
use naslos_api::agent::Client as AgentClient;
use naslos_api::server::build_router;
use naslos_api::state::{AppState, Cidr};
use serde_json::{json, Value};
use std::net::SocketAddr;
use std::sync::{Arc, Mutex};
use tower::ServiceExt;

const SECRET: &str = "test-proxy-secret";

/// What the fake pool-health route returns. An `expand` block makes the pool
/// look busy; a scan line with "in progress" makes it look scrubbing.
#[derive(Clone)]
struct Health {
    expand_in_progress: bool,
    scrubbing: bool,
}

impl Health {
    fn idle() -> Self {
        Self {
            expand_in_progress: false,
            scrubbing: false,
        }
    }

    fn body(&self) -> Value {
        let scan = if self.scrubbing {
            "scrub in progress since Sun Jan  4 01:00:00 2026"
        } else {
            "scrub repaired 0B in 00:01:23 with 0 errors on Sun Nov 17 02:00:00 2024"
        };
        let mut body = json!({
            "name": "tank",
            "state": "ONLINE",
            "scan": scan,
            "errors": "No known data errors",
            "config": [],
            "ioStats": {}
        });
        if self.expand_in_progress {
            body["expand"] = json!({
                "vdev": "raidz2-0",
                "state": "in progress",
                "inProgress": true,
                "percent": "8.30"
            });
        }
        body
    }
}

struct Harness {
    base: String,
    requests: Arc<Mutex<Vec<String>>>,
}

async fn spawn(health: Health) -> Harness {
    let requests = Arc::new(Mutex::new(Vec::new()));
    async fn record(
        label: &'static str,
        requests: Arc<Mutex<Vec<String>>>,
        path: Option<Path<String>>,
        req: Request<Body>,
    ) -> (StatusCode, Json<Value>) {
        let (parts, body) = req.into_parts();
        let bytes = body.collect().await.unwrap().to_bytes();
        let pool = path.map(|Path(p)| p).unwrap_or_default();
        requests.lock().unwrap().push(format!(
            "{label} {pool} {} | {}",
            parts.uri,
            String::from_utf8_lossy(&bytes)
        ));
        (StatusCode::ACCEPTED, Json(json!({ "status": "accepted" })))
    }

    let app = Router::new()
        .route(
            "/api/v1/pools",
            get(|| async {
                Json(json!([{
                    "name": "tank", "size": "10T", "alloc": "1T", "free": "9T",
                    "health": "ONLINE", "disks": ["/dev/sdb", "/dev/sdc"]
                }]))
            }),
        )
        .route(
            "/api/v1/pools/{pool}",
            get({
                let body = Arc::new(health.body());
                move || {
                    let body = body.clone();
                    async move { Json((*body).clone()) }
                }
            }),
        )
        .route(
            "/api/v1/pools/{pool}/raidz/expand",
            post({
                let r = requests.clone();
                move |path: Path<String>, req: Request<Body>| {
                    record("expand", r.clone(), Some(path), req)
                }
            }),
        )
        .route(
            "/api/v1/pools/{pool}/spares",
            post({
                let r = requests.clone();
                move |path: Path<String>, req: Request<Body>| {
                    record("spare-add", r.clone(), Some(path), req)
                }
            })
            .delete({
                let r = requests.clone();
                move |path: Path<String>, req: Request<Body>| {
                    record("spare-remove", r.clone(), Some(path), req)
                }
            }),
        )
        .route(
            "/api/v1/pools/{pool}/special",
            post({
                let r = requests.clone();
                move |path: Path<String>, req: Request<Body>| {
                    record("special", r.clone(), Some(path), req)
                }
            }),
        )
        .route(
            "/api/v1/pools/{pool}/log",
            post({
                let r = requests.clone();
                move |path: Path<String>, req: Request<Body>| {
                    record("log-add", r.clone(), Some(path), req)
                }
            })
            .delete({
                let r = requests.clone();
                move |path: Path<String>, req: Request<Body>| {
                    record("log-remove", r.clone(), Some(path), req)
                }
            }),
        );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });
    Harness {
        base: format!("http://{addr}"),
        requests,
    }
}

fn state(base: &str) -> Arc<AppState> {
    let agent = AgentClient::new(base, "token", "").unwrap();
    let mut state = AppState::for_test(SECRET);
    state.trusted_cidrs = vec![Cidr::parse("0.0.0.0/0").unwrap()];
    state.agent = Some(Arc::new(agent));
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
async fn raidz_expand_requires_the_typed_confirmation() {
    let h = spawn(Health::idle()).await;
    let (status, body) = call(
        state(&h.base),
        "POST",
        "/api/volumes/zfs/tank/raidz/expand",
        Some(json!({ "vdev": "raidz2-0", "disk": "/dev/sdd", "confirm": "wrong" })),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    assert!(
        body["error"].as_str().unwrap().contains("confirm"),
        "{body}"
    );
    assert!(
        h.requests.lock().unwrap().is_empty(),
        "a refused confirm must not reach the agent"
    );
}

#[tokio::test]
async fn raidz_expand_refuses_a_disk_outside_dev() {
    let h = spawn(Health::idle()).await;
    let (status, body) = call(
        state(&h.base),
        "POST",
        "/api/volumes/zfs/tank/raidz/expand",
        Some(json!({ "vdev": "raidz2-0", "disk": "sdd", "confirm": "sdd" })),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    assert!(h.requests.lock().unwrap().is_empty());
}

#[tokio::test]
async fn raidz_expand_is_refused_while_an_expansion_runs() {
    let h = spawn(Health {
        expand_in_progress: true,
        scrubbing: false,
    })
    .await;
    let (status, body) = call(
        state(&h.base),
        "POST",
        "/api/volumes/zfs/tank/raidz/expand",
        Some(json!({ "vdev": "raidz2-0", "disk": "/dev/sdd", "confirm": "/dev/sdd" })),
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    assert!(
        body["error"].as_str().unwrap().contains("expansion"),
        "{body}"
    );
    assert!(h.requests.lock().unwrap().is_empty());
}

#[tokio::test]
async fn raidz_expand_is_refused_while_a_scrub_runs() {
    let h = spawn(Health {
        expand_in_progress: false,
        scrubbing: true,
    })
    .await;
    let (status, body) = call(
        state(&h.base),
        "POST",
        "/api/volumes/zfs/tank/raidz/expand",
        Some(json!({ "vdev": "raidz2-0", "disk": "/dev/sdd", "confirm": "/dev/sdd" })),
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    assert!(body["error"].as_str().unwrap().contains("scrub"), "{body}");
    assert!(h.requests.lock().unwrap().is_empty());
}

#[tokio::test]
async fn raidz_expand_forwards_to_the_agent_when_valid() {
    let h = spawn(Health::idle()).await;
    let (status, _body) = call(
        state(&h.base),
        "POST",
        "/api/volumes/zfs/tank/raidz/expand",
        Some(json!({ "vdev": "raidz2-0", "disk": "/dev/sdd", "confirm": "/dev/sdd" })),
    )
    .await;
    assert_eq!(status, StatusCode::ACCEPTED);
    let requests = h.requests.lock().unwrap().clone();
    assert_eq!(requests.len(), 1, "{requests:?}");
    assert!(requests[0].starts_with("expand tank"), "{requests:?}");
    assert!(requests[0].contains("/dev/sdd"), "{requests:?}");
}

#[tokio::test]
async fn raidz_expand_forwards_an_omitted_vdev_for_auto_selection() {
    // `vdev` is optional: an empty value lets the agent pick the pool's only
    // RAIDZ vdev, so the API must not reject the request before that.
    let h = spawn(Health::idle()).await;
    let (status, _body) = call(
        state(&h.base),
        "POST",
        "/api/volumes/zfs/tank/raidz/expand",
        Some(json!({ "disk": "/dev/sdd", "confirm": "/dev/sdd" })),
    )
    .await;
    assert_eq!(status, StatusCode::ACCEPTED);
    let requests = h.requests.lock().unwrap().clone();
    assert_eq!(requests.len(), 1, "{requests:?}");
    assert!(requests[0].starts_with("expand tank"), "{requests:?}");
}

#[tokio::test]
async fn a_spare_is_never_reported_as_auto_activated() {
    let h = spawn(Health::idle()).await;
    let (status, body) = call(
        state(&h.base),
        "POST",
        "/api/volumes/zfs/tank/spares",
        Some(json!({ "disk": "/dev/sdd" })),
    )
    .await;
    // The mock agent answers 202; the API's success shape is 201.
    assert_eq!(status, StatusCode::CREATED, "{body}");
    assert_eq!(body["autoActivated"], false, "{body}");
}

#[tokio::test]
async fn spare_add_refuses_a_path_outside_dev() {
    let h = spawn(Health::idle()).await;
    let (status, _body) = call(
        state(&h.base),
        "POST",
        "/api/volumes/zfs/tank/spares",
        Some(json!({ "disk": "../etc/passwd" })),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert!(h.requests.lock().unwrap().is_empty());
}

#[tokio::test]
async fn spare_remove_requires_a_dev_path() {
    let h = spawn(Health::idle()).await;
    let (status, _body) = call(
        state(&h.base),
        "DELETE",
        "/api/volumes/zfs/tank/spares?disk=not-a-disk",
        None,
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert!(h.requests.lock().unwrap().is_empty());

    let (status, _body) = call(
        state(&h.base),
        "DELETE",
        "/api/volumes/zfs/tank/spares?disk=%2Fdev%2Fsdd",
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let requests = h.requests.lock().unwrap().clone();
    assert!(requests[0].starts_with("spare-remove tank"), "{requests:?}");
}

#[tokio::test]
async fn special_vdev_requires_exactly_two_disks() {
    let h = spawn(Health::idle()).await;
    let (status, body) = call(
        state(&h.base),
        "POST",
        "/api/volumes/zfs/tank/special",
        Some(json!({ "disks": ["/dev/sdd"] })),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    assert!(body["error"].as_str().unwrap().contains("two"), "{body}");
    assert!(h.requests.lock().unwrap().is_empty());

    let (status, _body) = call(
        state(&h.base),
        "POST",
        "/api/volumes/zfs/tank/special",
        Some(json!({ "disks": ["/dev/sdd", "/dev/sde"] })),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED);
    let requests = h.requests.lock().unwrap().clone();
    assert!(requests[0].starts_with("special tank"), "{requests:?}");
}

#[tokio::test]
async fn every_topology_route_is_admin_only() {
    let h = spawn(Health::idle()).await;
    for groups in ["naslos_operators", "naslos_users"] {
        for (method, uri) in [
            ("POST", "/api/volumes/zfs/tank/raidz/expand"),
            ("POST", "/api/volumes/zfs/tank/spares"),
            ("DELETE", "/api/volumes/zfs/tank/spares?disk=%2Fdev%2Fsdd"),
            ("POST", "/api/volumes/zfs/tank/special"),
            ("POST", "/api/volumes/zfs/tank/log"),
            ("DELETE", "/api/volumes/zfs/tank/log?disk=%2Fdev%2Fsdd"),
        ] {
            let req = Request::builder()
                .method(method)
                .uri(uri)
                .header("X-Naslos-Proxy-Secret", SECRET)
                .header("Remote-User", "worker")
                .header("Remote-Groups", groups)
                .header("content-type", "application/json")
                .body(Body::from("{}"))
                .unwrap();
            let mut req = req;
            req.extensions_mut()
                .insert(ConnectInfo(SocketAddr::from(([127, 0, 0, 1], 40000))));
            let resp = build_router(state(&h.base)).oneshot(req).await.unwrap();
            assert_eq!(
                resp.status(),
                StatusCode::FORBIDDEN,
                "{groups} must not reach {method} {uri}"
            );
        }
    }
}

#[tokio::test]
async fn log_add_forwards_a_dev_path_to_the_agent() {
    let h = spawn(Health::idle()).await;
    let (status, body) = call(
        state(&h.base),
        "POST",
        "/api/volumes/zfs/tank/log",
        Some(json!({ "disk": "/dev/sdf" })),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    let requests = h.requests.lock().unwrap().clone();
    assert_eq!(requests.len(), 1, "{requests:?}");
    assert!(requests[0].starts_with("log-add tank"), "{requests:?}");
    assert!(requests[0].contains("/dev/sdf"), "{requests:?}");
}

#[tokio::test]
async fn log_add_refuses_a_path_outside_dev() {
    let h = spawn(Health::idle()).await;
    let (status, _body) = call(
        state(&h.base),
        "POST",
        "/api/volumes/zfs/tank/log",
        Some(json!({ "disk": "../etc/passwd" })),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert!(h.requests.lock().unwrap().is_empty());
}

#[tokio::test]
async fn log_add_is_refused_while_an_expansion_runs() {
    let h = spawn(Health {
        expand_in_progress: true,
        scrubbing: false,
    })
    .await;
    let (status, body) = call(
        state(&h.base),
        "POST",
        "/api/volumes/zfs/tank/log",
        Some(json!({ "disk": "/dev/sdf" })),
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    assert_eq!(h.requests.lock().unwrap().len(), 0);
}

#[tokio::test]
async fn log_remove_requires_a_dev_path_or_a_bare_node() {
    let h = spawn(Health::idle()).await;
    // A traversal/relative path is refused before the agent is called.
    let (status, _body) = call(
        state(&h.base),
        "DELETE",
        "/api/volumes/zfs/tank/log?disk=..%2Fetc%2Fpasswd",
        None,
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert!(h.requests.lock().unwrap().is_empty());

    let (status, _body) = call(
        state(&h.base),
        "DELETE",
        "/api/volumes/zfs/tank/log?disk=%2Fdev%2Fsdf",
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let requests = h.requests.lock().unwrap().clone();
    assert!(requests[0].starts_with("log-remove tank"), "{requests:?}");
}

#[tokio::test]
async fn log_remove_accepts_the_bare_node_the_health_endpoint_printed() {
    // The health response prints a created pool's log by bare node (`sdf`);
    // the page sends that name back and the API forwards it as `/dev/sdf`.
    let h = spawn(Health::idle()).await;
    let (status, _body) = call(
        state(&h.base),
        "DELETE",
        "/api/volumes/zfs/tank/log?disk=sdf",
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let requests = h.requests.lock().unwrap().clone();
    assert!(requests[0].starts_with("log-remove tank"), "{requests:?}");
    assert!(requests[0].contains("/dev/sdf"), "{requests:?}");
}
