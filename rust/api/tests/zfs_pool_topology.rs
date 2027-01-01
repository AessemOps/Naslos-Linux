//! Pool topology routes (FR-STO-12/13/14): the API validates the disk paths,
//! the typed confirmation and the busy-pool guard before it calls the agent,
//! and the spare response never claims auto-activation (no ZED service).

use axum::body::Body;
use axum::extract::{ConnectInfo, Path, Query};
use axum::http::{Request, StatusCode};
use axum::routing::{get, post};
use axum::{Json, Router};
use http_body_util::BodyExt;
use naslos_api::agent::Client as AgentClient;
use naslos_api::server::build_router;
use naslos_api::state::{AppState, Cidr};
use serde_json::{json, Value};
use std::collections::HashMap;
use std::net::SocketAddr;
use std::sync::{Arc, Mutex};
use tower::ServiceExt;

const SECRET: &str = "test-proxy-secret";

/// What the fake pool-health route returns. An `expand` block makes the pool
/// look busy; a scan line with "in progress" makes it look scrubbing; `spares`
/// are the `spares` group members the pool reports.
#[derive(Clone)]
struct Health {
    expand_in_progress: bool,
    scrubbing: bool,
    spares: Vec<(&'static str, &'static str)>,
}

impl Health {
    fn idle() -> Self {
        Self {
            expand_in_progress: false,
            scrubbing: false,
            spares: Vec::new(),
        }
    }

    fn body(&self) -> Value {
        let scan = if self.scrubbing {
            "scrub in progress since Sun Jan  4 01:00:00 2026"
        } else {
            "scrub repaired 0B in 00:01:23 with 0 errors on Sun Nov 17 02:00:00 2024"
        };
        let spares: Vec<Value> = self
            .spares
            .iter()
            .map(|(name, state)| {
                json!({
                    "name": name, "state": state,
                    "read": "0", "write": "0", "cksum": "0"
                })
            })
            .collect();
        let mut body = json!({
            "name": "tank",
            "state": "ONLINE",
            "scan": scan,
            "errors": "No known data errors",
            "config": [],
            "ioStats": {}
        });
        if !spares.is_empty() {
            body["spares"] = Value::Array(spares);
        }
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
    spawn_with(
        health,
        json!([{
            "name": "tank", "size": "10T", "alloc": "1T", "free": "9T",
            "health": "ONLINE", "disks": ["/dev/sdb", "/dev/sdc"]
        }]),
        None,
    )
    .await
}

async fn spawn_with(
    health: Health,
    pools: Value,
    strict_failure: Option<(StatusCode, String)>,
) -> Harness {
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

    let pools = Arc::new(pools);
    let strict_failure = Arc::new(strict_failure);
    let app = Router::new()
        .route(
            "/api/v1/pools",
            get({
                let pools = pools.clone();
                let strict_failure = strict_failure.clone();
                move |Query(query): Query<HashMap<String, String>>| {
                    let pools = pools.clone();
                    let strict_failure = strict_failure.clone();
                    async move {
                        if query.get("strict").map(String::as_str) == Some("true") {
                            if let Some((status, message)) = strict_failure.as_ref() {
                                return (*status, Json(json!({ "error": message })));
                            }
                        }
                        (StatusCode::OK, Json((*pools).clone()))
                    }
                }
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
            "/api/v1/pools/{pool}/spare-autoreplace",
            get(|| async { Json(json!({ "enabled": true })) }).put({
                let r = requests.clone();
                move |path: Path<String>, req: Request<Body>| {
                    record("spare-autoreplace-set", r.clone(), Some(path), req)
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
        )
        .route(
            "/api/v1/pools/{pool}/replace",
            post({
                let r = requests.clone();
                move |path: Path<String>, req: Request<Body>| {
                    record("replace", r.clone(), Some(path), req)
                }
            }),
        )
        .route(
            "/api/v1/pools/{pool}/offline",
            post({
                let r = requests.clone();
                move |path: Path<String>, req: Request<Body>| {
                    record("offline", r.clone(), Some(path), req)
                }
            }),
        )
        .route(
            "/api/v1/pools/{pool}/online",
            post({
                let r = requests.clone();
                move |path: Path<String>, req: Request<Body>| {
                    record("online", r.clone(), Some(path), req)
                }
            }),
        )
        .route(
            "/api/v1/pools/{pool}/attach",
            post({
                let r = requests.clone();
                move |path: Path<String>, req: Request<Body>| {
                    record("attach", r.clone(), Some(path), req)
                }
            }),
        )
        .route(
            "/api/v1/pools/{pool}/detach",
            post({
                let r = requests.clone();
                move |path: Path<String>, req: Request<Body>| {
                    record("detach", r.clone(), Some(path), req)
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
    state.talos = Some(Arc::new(
        naslos_api::talos::TalosClient::for_test_discovery(disk_fixture(), signature_fixture()),
    ));
    Arc::new(state)
}

/// The disks the node "reported": /dev/sdd, /dev/sde and /dev/sdf are free and
/// usable, /dev/sdy is the system disk (must be refused), /dev/sdb is already a
/// pool member (must be refused even with force). A test names a disk outside
/// this set to prove the "not a disk this node can use" refusal.
fn disk_fixture() -> Vec<naslos_api::talos::Disk> {
    let mut out = Vec::new();
    for (name, system) in [
        ("/dev/sdd", false),
        ("/dev/sde", false),
        ("/dev/sdf", false),
        ("/dev/sdy", true),
        ("/dev/sdb", false),
    ] {
        out.push(naslos_api::talos::Disk {
            device_name: name.to_string(),
            size: 1_000_000_000_000,
            system_disk: system,
            ..Default::default()
        });
    }
    out
}

/// A free disk with no signature, plus one carrying an ext4 filesystem that
/// must need `wipeConfirmed`.
fn signature_fixture() -> std::collections::HashMap<String, Vec<String>> {
    let mut map = std::collections::HashMap::new();
    map.insert("/dev/sde".to_string(), vec!["ext4".to_string()]);
    map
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
        spares: Vec::new(),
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
        spares: Vec::new(),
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
async fn spare_autoreplace_get_reports_the_agent_flag() {
    let h = spawn(Health::idle()).await;
    let (status, body) = call(
        state(&h.base),
        "GET",
        "/api/volumes/zfs/tank/spare-autoreplace",
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["enabled"], true, "{body}");
    assert_eq!(body["pool"], "tank", "{body}");
}

#[tokio::test]
async fn spare_autoreplace_put_requires_a_boolean() {
    let h = spawn(Health::idle()).await;
    let (status, body) = call(
        state(&h.base),
        "PUT",
        "/api/volumes/zfs/tank/spare-autoreplace",
        Some(json!({})),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    assert!(h.requests.lock().unwrap().is_empty());
}

#[tokio::test]
async fn spare_autoreplace_put_forwards_to_the_agent() {
    let h = spawn(Health::idle()).await;
    let (status, body) = call(
        state(&h.base),
        "PUT",
        "/api/volumes/zfs/tank/spare-autoreplace",
        Some(json!({ "enabled": true })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["enabled"], true, "{body}");
    let requests = h.requests.lock().unwrap().clone();
    assert_eq!(requests.len(), 1, "{requests:?}");
    assert!(
        requests[0].starts_with("spare-autoreplace-set tank"),
        "{requests:?}"
    );
    assert!(requests[0].contains("\"enabled\":true"), "{requests:?}");
}

#[tokio::test]
async fn spare_autoreplace_put_accepts_false() {
    let h = spawn(Health::idle()).await;
    let (status, body) = call(
        state(&h.base),
        "PUT",
        "/api/volumes/zfs/tank/spare-autoreplace",
        Some(json!({ "enabled": false })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let requests = h.requests.lock().unwrap().clone();
    assert!(requests[0].contains("\"enabled\":false"), "{requests:?}");
}

#[tokio::test]
async fn spare_autoreplace_unknown_pool_is_404_not_400() {
    // A pool the agent does not report must be a 404 (like the sibling GETs),
    // not a 400 that implies the request was malformed.
    let h = spawn(Health::idle()).await;
    let (status, _body) = call(
        state(&h.base),
        "GET",
        "/api/volumes/zfs/ghost/spare-autoreplace",
        None,
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert!(h.requests.lock().unwrap().is_empty());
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
        Some(json!({
            "disks": ["/dev/sdd", "/dev/sde"],
            "wipeConfirmed": ["/dev/sde"]
        })),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED);
    let requests = h.requests.lock().unwrap().clone();
    assert!(requests[0].starts_with("special tank"), "{requests:?}");
}

#[tokio::test]
async fn topology_disk_guards_refuse_signature_system_and_unknown_disks() {
    // /dev/sde carries an ext4 signature; /dev/sdy is the Talos system disk;
    // /dev/sdz was not reported by the node. None of the four disk-adding
    // topology routes may reach the agent with them (unless the signature is
    // explicitly acknowledged with wipeConfirmed).
    let cases: [(&str, Value, Value, Value); 4] = [
        (
            "/api/volumes/zfs/tank/raidz/expand",
            json!({ "disk": "/dev/sdy", "confirm": "/dev/sdy" }),
            json!({ "disk": "/dev/sdz", "confirm": "/dev/sdz" }),
            json!({ "disk": "/dev/sde", "confirm": "/dev/sde" }),
        ),
        (
            "/api/volumes/zfs/tank/spares",
            json!({ "disk": "/dev/sdy" }),
            json!({ "disk": "/dev/sdz" }),
            json!({ "disk": "/dev/sde" }),
        ),
        (
            "/api/volumes/zfs/tank/special",
            json!({ "disks": ["/dev/sdd", "/dev/sdy"] }),
            json!({ "disks": ["/dev/sdd", "/dev/sdz"] }),
            json!({ "disks": ["/dev/sdd", "/dev/sde"] }),
        ),
        (
            "/api/volumes/zfs/tank/log",
            json!({ "disk": "/dev/sdy" }),
            json!({ "disk": "/dev/sdz" }),
            json!({ "disk": "/dev/sde" }),
        ),
    ];
    for (uri, system_body, unknown_body, signature_body) in cases {
        let h = spawn(Health::idle()).await;
        for (label, body) in [
            ("system", system_body),
            ("unknown", unknown_body),
            ("unconfirmed signature", signature_body),
        ] {
            let (status, response) = call(state(&h.base), "POST", uri, Some(body)).await;
            assert_eq!(
                status,
                StatusCode::BAD_REQUEST,
                "{uri} {label} must be refused: {response}"
            );
            assert!(
                h.requests.lock().unwrap().is_empty(),
                "{uri} {label}: no operation may reach the agent"
            );
        }
    }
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
            ("POST", "/api/volumes/zfs/tank/replace"),
            ("POST", "/api/volumes/zfs/tank/offline"),
            ("POST", "/api/volumes/zfs/tank/online"),
            ("POST", "/api/volumes/zfs/tank/attach"),
            ("POST", "/api/volumes/zfs/tank/detach"),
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
        spares: Vec::new(),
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

// ---- Disk replacement and per-vdev lifecycle (FR-STO-16) ------------------

#[tokio::test]
async fn replace_requires_the_typed_pool_name() {
    let h = spawn(Health::idle()).await;
    let (status, body) = call(
        state(&h.base),
        "POST",
        "/api/volumes/zfs/tank/replace",
        Some(json!({ "old": "/dev/sdc", "new": "/dev/sdd", "confirm": "wrong" })),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    assert!(
        body["error"].as_str().unwrap().contains("confirm"),
        "{body}"
    );
    assert!(h.requests.lock().unwrap().is_empty());
}

#[tokio::test]
async fn replace_refuses_a_new_disk_outside_dev() {
    let h = spawn(Health::idle()).await;
    let (status, _body) = call(
        state(&h.base),
        "POST",
        "/api/volumes/zfs/tank/replace",
        Some(json!({ "old": "/dev/sdc", "new": "sdd", "confirm": "tank" })),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert!(h.requests.lock().unwrap().is_empty());
}

#[tokio::test]
async fn replace_forwards_member_and_disk_when_valid() {
    let h = spawn(Health::idle()).await;
    let (status, body) = call(
        state(&h.base),
        "POST",
        "/api/volumes/zfs/tank/replace",
        Some(json!({ "old": "sdc", "new": "/dev/sdd", "confirm": "tank" })),
    )
    .await;
    assert_eq!(status, StatusCode::ACCEPTED, "{body}");
    let requests = h.requests.lock().unwrap().clone();
    assert_eq!(requests.len(), 1, "{requests:?}");
    assert!(requests[0].starts_with("replace tank"), "{requests:?}");
    assert!(requests[0].contains("\"old\":\"/dev/sdc\""), "{requests:?}");
    assert!(requests[0].contains("/dev/sdd"), "{requests:?}");
}

#[tokio::test]
async fn replace_is_refused_while_a_raidz_expansion_runs() {
    // A replace starts its own resilver, so a scrub does not block it, but a
    // RAIDZ expansion reflows the layout and must finish first.
    let h = spawn(Health {
        expand_in_progress: true,
        scrubbing: false,
        spares: Vec::new(),
    })
    .await;
    let (status, body) = call(
        state(&h.base),
        "POST",
        "/api/volumes/zfs/tank/replace",
        Some(json!({ "old": "/dev/sdc", "new": "/dev/sdd", "confirm": "tank" })),
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    assert!(h.requests.lock().unwrap().is_empty());
}

#[tokio::test]
async fn replace_is_allowed_while_a_scrub_runs() {
    // A scrub does not prevent a replace: ZFS queues the replace's resilver.
    let h = spawn(Health {
        expand_in_progress: false,
        scrubbing: true,
        spares: Vec::new(),
    })
    .await;
    let (status, _body) = call(
        state(&h.base),
        "POST",
        "/api/volumes/zfs/tank/replace",
        Some(json!({ "old": "/dev/sdc", "new": "/dev/sdd", "confirm": "tank" })),
    )
    .await;
    assert_eq!(status, StatusCode::ACCEPTED);
    let requests = h.requests.lock().unwrap().clone();
    assert_eq!(requests.len(), 1, "{requests:?}");
    assert!(requests[0].starts_with("replace tank"), "{requests:?}");
}

#[tokio::test]
async fn offline_and_online_forward_the_member() {
    let h = spawn(Health::idle()).await;
    let (status, _body) = call(
        state(&h.base),
        "POST",
        "/api/volumes/zfs/tank/offline",
        Some(json!({ "disk": "/dev/sdc" })),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let (status, _body) = call(
        state(&h.base),
        "POST",
        "/api/volumes/zfs/tank/online",
        Some(json!({ "disk": "sdc" })),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let requests = h.requests.lock().unwrap().clone();
    assert_eq!(requests.len(), 2, "{requests:?}");
    assert!(requests[0].starts_with("offline tank"), "{requests:?}");
    assert!(requests[1].starts_with("online tank"), "{requests:?}");
    // A bare node from the health response becomes an absolute /dev path.
    assert!(requests[1].contains("/dev/sdc"), "{requests:?}");
}

#[tokio::test]
async fn offline_requires_a_disk_name() {
    let h = spawn(Health::idle()).await;
    let (status, _body) = call(
        state(&h.base),
        "POST",
        "/api/volumes/zfs/tank/offline",
        Some(json!({ "disk": "../etc/passwd" })),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert!(h.requests.lock().unwrap().is_empty());
}

#[tokio::test]
async fn attach_requires_the_typed_pool_name_and_a_dev_disk() {
    let h = spawn(Health::idle()).await;
    let (status, _body) = call(
        state(&h.base),
        "POST",
        "/api/volumes/zfs/tank/attach",
        Some(json!({ "vdev": "mirror-0", "disk": "/dev/sdd", "confirm": "wrong" })),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert!(h.requests.lock().unwrap().is_empty());

    let (status, _body) = call(
        state(&h.base),
        "POST",
        "/api/volumes/zfs/tank/attach",
        Some(json!({ "vdev": "mirror-0", "disk": "sdd", "confirm": "tank" })),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert!(h.requests.lock().unwrap().is_empty());
}

#[tokio::test]
async fn attach_forwards_a_valid_mirror_target() {
    let h = spawn(Health::idle()).await;
    let (status, body) = call(
        state(&h.base),
        "POST",
        "/api/volumes/zfs/tank/attach",
        Some(json!({ "vdev": "mirror-0", "disk": "/dev/sdd", "confirm": "tank" })),
    )
    .await;
    assert_eq!(status, StatusCode::ACCEPTED, "{body}");
    let requests = h.requests.lock().unwrap().clone();
    assert!(requests[0].starts_with("attach tank"), "{requests:?}");
    assert!(requests[0].contains("mirror-0"), "{requests:?}");
}

#[tokio::test]
async fn detach_requires_the_typed_pool_name() {
    let h = spawn(Health::idle()).await;
    let (status, body) = call(
        state(&h.base),
        "POST",
        "/api/volumes/zfs/tank/detach",
        Some(json!({ "disk": "/dev/sdc", "confirm": "wrong" })),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    assert!(h.requests.lock().unwrap().is_empty());

    let (status, _body) = call(
        state(&h.base),
        "POST",
        "/api/volumes/zfs/tank/detach",
        Some(json!({ "disk": "sdc", "confirm": "tank" })),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let requests = h.requests.lock().unwrap().clone();
    assert!(requests[0].starts_with("detach tank"), "{requests:?}");
    assert!(requests[0].contains("/dev/sdc"), "{requests:?}");
}

// ---- FR-STO-08 disk-selection guard on replace/attach (A) ------------------

#[tokio::test]
async fn replace_refuses_a_disk_the_node_did_not_report() {
    let h = spawn(Health::idle()).await;
    let (status, body) = call(
        state(&h.base),
        "POST",
        "/api/volumes/zfs/tank/replace",
        Some(json!({ "old": "/dev/sdc", "new": "/dev/sdz", "confirm": "tank" })),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    assert!(
        body["error"].as_str().unwrap().contains("can use"),
        "{body}"
    );
    assert!(h.requests.lock().unwrap().is_empty());
}

#[tokio::test]
async fn replace_refuses_the_system_disk() {
    let h = spawn(Health::idle()).await;
    let (status, _body) = call(
        state(&h.base),
        "POST",
        "/api/volumes/zfs/tank/replace",
        Some(json!({ "old": "/dev/sdc", "new": "/dev/sdy", "confirm": "tank" })),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert!(h.requests.lock().unwrap().is_empty());
}

#[tokio::test]
async fn replace_refuses_a_disk_already_in_a_pool() {
    let h = spawn(Health::idle()).await;
    // /dev/sdb is a member of the fake pool "tank".
    let (status, body) = call(
        state(&h.base),
        "POST",
        "/api/volumes/zfs/tank/replace",
        Some(json!({ "old": "/dev/sdc", "new": "/dev/sdb", "confirm": "tank" })),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    assert!(
        body["error"].as_str().unwrap().contains("already belongs"),
        "{body}"
    );
    assert!(h.requests.lock().unwrap().is_empty());
}

#[tokio::test]
async fn replace_accepts_a_same_pool_avail_spare() {
    // A spare of THIS pool is a legitimate replace target even though it is a
    // pool member (`list_pools().disks`) and carries a ZFS label: the health
    // response reports it under `spares`, so the add-disk guard is skipped.
    let h = spawn(Health {
        expand_in_progress: false,
        scrubbing: false,
        spares: vec![("/dev/sdf", "AVAIL")],
    })
    .await;
    let (status, body) = call(
        state(&h.base),
        "POST",
        "/api/volumes/zfs/tank/replace",
        Some(json!({ "old": "/dev/sdc", "new": "/dev/sdf", "confirm": "tank" })),
    )
    .await;
    assert_eq!(status, StatusCode::ACCEPTED, "{body}");
    let requests = h.requests.lock().unwrap().clone();
    assert_eq!(requests.len(), 1, "{requests:?}");
    assert!(requests[0].starts_with("replace tank"), "{requests:?}");
    assert!(requests[0].contains("/dev/sdf"), "{requests:?}");
}

#[tokio::test]
async fn replace_forwards_a_dev_path_for_a_bare_node_spare() {
    // `zpool status` prints the spare by the name its label stores: a pool
    // created from bare nodes reports `sdf`, not `/dev/sdf`. The agent's
    // replace path only accepts an absolute `/dev` path, so the API must
    // canonicalize it rather than forward the bare node.
    let h = spawn(Health {
        expand_in_progress: false,
        scrubbing: false,
        spares: vec![("sdf", "AVAIL")],
    })
    .await;
    let (status, body) = call(
        state(&h.base),
        "POST",
        "/api/volumes/zfs/tank/replace",
        Some(json!({ "old": "/dev/sdc", "new": "/dev/sdf", "confirm": "tank" })),
    )
    .await;
    assert_eq!(status, StatusCode::ACCEPTED, "{body}");
    assert_eq!(body["new"], "/dev/sdf", "{body}");
    let requests = h.requests.lock().unwrap().clone();
    assert_eq!(requests.len(), 1, "{requests:?}");
    assert!(requests[0].starts_with("replace tank"), "{requests:?}");
    assert!(requests[0].contains("/dev/sdf"), "{requests:?}");
    assert!(!requests[0].contains(" sdf"), "{requests:?}");
}

#[tokio::test]
async fn replace_forwards_a_by_id_spare_path_unchanged() {
    // An imported pool records a `/dev/disk/by-id/...` spare; the exact stored
    // path is a valid `/dev` path and reaches the agent unmodified.
    let by_id = "/dev/disk/by-id/ata-WDC_XYZ";
    let h = spawn(Health {
        expand_in_progress: false,
        scrubbing: false,
        spares: vec![(by_id, "AVAIL")],
    })
    .await;
    let (status, body) = call(
        state(&h.base),
        "POST",
        "/api/volumes/zfs/tank/replace",
        Some(json!({ "old": "/dev/sdc", "new": by_id, "confirm": "tank" })),
    )
    .await;
    assert_eq!(status, StatusCode::ACCEPTED, "{body}");
    assert_eq!(body["new"], by_id, "{body}");
    let requests = h.requests.lock().unwrap().clone();
    assert_eq!(requests.len(), 1, "{requests:?}");
    assert!(requests[0].contains(by_id), "{requests:?}");
}

#[tokio::test]
async fn replace_refuses_an_in_use_spare() {
    // An `INUSE` spare is already serving a failed disk and is not a target.
    let h = spawn(Health {
        expand_in_progress: false,
        scrubbing: false,
        spares: vec![("/dev/sdf", "INUSE")],
    })
    .await;
    let (status, body) = call(
        state(&h.base),
        "POST",
        "/api/volumes/zfs/tank/replace",
        Some(json!({ "old": "/dev/sdc", "new": "/dev/sdf", "confirm": "tank" })),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    assert!(
        body["error"].as_str().unwrap().contains("not available"),
        "{body}"
    );
    assert!(h.requests.lock().unwrap().is_empty());
}

#[tokio::test]
async fn replace_refuses_a_labelled_disk_that_is_not_this_pools_spare() {
    // A disk carrying a ZFS label is still refused unless the agent's own
    // health reports it as an AVAIL spare of this pool.
    let h = spawn(Health {
        expand_in_progress: false,
        scrubbing: false,
        spares: vec![("/dev/sdf", "AVAIL")],
    })
    .await;
    let (status, body) = call(
        state(&h.base),
        "POST",
        "/api/volumes/zfs/tank/replace",
        // /dev/sdb is a member of the pool, not its spare.
        Some(json!({ "old": "/dev/sdc", "new": "/dev/sdb", "confirm": "tank" })),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    assert!(
        body["error"].as_str().unwrap().contains("already belongs"),
        "{body}"
    );
    assert!(h.requests.lock().unwrap().is_empty());
}

#[tokio::test]
async fn replace_requires_wipe_confirmation_for_a_disk_with_a_signature() {
    let h = spawn(Health::idle()).await;
    // /dev/sde carries an ext4 signature.
    let (status, body) = call(
        state(&h.base),
        "POST",
        "/api/volumes/zfs/tank/replace",
        Some(json!({ "old": "/dev/sdc", "new": "/dev/sde", "confirm": "tank" })),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    assert!(
        body["error"].as_str().unwrap().contains("confirm the wipe"),
        "{body}"
    );
    assert!(h.requests.lock().unwrap().is_empty());

    // With the explicit confirmation it proceeds.
    let (status, _body) = call(
        state(&h.base),
        "POST",
        "/api/volumes/zfs/tank/replace",
        Some(json!({
            "old": "/dev/sdc", "new": "/dev/sde", "confirm": "tank",
            "wipeConfirmed": ["/dev/sde"]
        })),
    )
    .await;
    assert_eq!(status, StatusCode::ACCEPTED);
    assert_eq!(h.requests.lock().unwrap().len(), 1);
}

#[tokio::test]
async fn replace_in_place_needs_no_disk_guard() {
    let h = spawn(Health::idle()).await;
    let (status, body) = call(
        state(&h.base),
        "POST",
        "/api/volumes/zfs/tank/replace",
        Some(json!({ "old": "/dev/sdc", "new": "", "confirm": "tank" })),
    )
    .await;
    assert_eq!(status, StatusCode::ACCEPTED, "{body}");
    assert_eq!(h.requests.lock().unwrap().len(), 1);
}

#[tokio::test]
async fn attach_applies_the_disk_selection_guard() {
    let h = spawn(Health::idle()).await;
    for disk in ["/dev/sdz", "/dev/sdy", "/dev/sdb"] {
        let (status, _body) = call(
            state(&h.base),
            "POST",
            "/api/volumes/zfs/tank/attach",
            Some(json!({ "vdev": "mirror-0", "disk": disk, "confirm": "tank" })),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{disk}");
    }
    assert!(h.requests.lock().unwrap().is_empty());

    // A signature needs the wipe confirmation.
    let (status, _body) = call(
        state(&h.base),
        "POST",
        "/api/volumes/zfs/tank/attach",
        Some(json!({ "vdev": "mirror-0", "disk": "/dev/sde", "confirm": "tank" })),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert!(h.requests.lock().unwrap().is_empty());
}

#[tokio::test]
async fn disk_guard_rejects_a_strict_pool_with_no_readable_members() {
    let h = spawn_with(
        Health::idle(),
        json!([{
            "name": "tank", "size": "10T", "alloc": "1T", "free": "9T",
            "health": "ONLINE", "topology": "mirror", "disks": []
        }]),
        None,
    )
    .await;
    let (status, body) = call(
        state(&h.base),
        "POST",
        "/api/volumes/zfs/tank/attach",
        Some(json!({ "vdev": "mirror-0", "disk": "/dev/sdd", "confirm": "tank" })),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_GATEWAY, "{body}");
    assert!(
        body["error"]
            .as_str()
            .unwrap()
            .contains("no readable member disks"),
        "{body}"
    );
    assert!(
        h.requests.lock().unwrap().is_empty(),
        "a pool with no parsed members must fail closed before any mutation"
    );
}

#[tokio::test]
async fn disk_guard_preserves_an_agent_strict_listing_status() {
    let h = spawn_with(
        Health::idle(),
        json!([{
            "name": "tank", "size": "10T", "alloc": "1T", "free": "9T",
            "health": "ONLINE", "topology": "mirror", "disks": ["/dev/sdb", "/dev/sdc"]
        }]),
        Some((
            StatusCode::SERVICE_UNAVAILABLE,
            "zfs tools are not available on this node".to_string(),
        )),
    )
    .await;
    let (status, body) = call(
        state(&h.base),
        "POST",
        "/api/volumes/zfs/tank/attach",
        Some(json!({ "vdev": "mirror-0", "disk": "/dev/sdd", "confirm": "tank" })),
    )
    .await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE, "{body}");
    assert!(
        body["error"]
            .as_str()
            .unwrap()
            .contains("zfs tools are not available"),
        "{body}"
    );
    assert!(h.requests.lock().unwrap().is_empty());
}
