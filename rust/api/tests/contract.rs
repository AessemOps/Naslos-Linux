//! Contract tests: the route surface, auth gates and JSON shapes must match the
//! Go server (api/internal/server/routes_test.go and the metrics contract).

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

async fn send(req: Request<Body>) -> (StatusCode, Value, String) {
    send_state(state(), req).await
}

async fn send_state(state: Arc<AppState>, req: Request<Body>) -> (StatusCode, Value, String) {
    let resp = build_router(state).oneshot(req).await.unwrap();
    let status = resp.status();
    let bytes = resp.into_body().collect().await.unwrap().to_bytes();
    let raw = String::from_utf8_lossy(&bytes).to_string();
    let value = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
    (status, value, raw)
}

/// A git backend that must never be called by the config-export contract test.
struct NoopGit;

#[async_trait::async_trait]
impl naslos_api::chartsrepo::GitBackend for NoopGit {
    async fn sync(
        &self,
        _url: &str,
        _branch: &str,
        _commit: &str,
        _dir: &str,
        _auth: &naslos_api::chartsrepo::GitAuth,
    ) -> Result<(), String> {
        Err("git must not run in the config-export test".to_string())
    }
}

fn get(path: &str, secret: bool, user: Option<&str>, groups: Option<&str>) -> Request<Body> {
    let mut b = Request::builder().method("GET").uri(path);
    if secret {
        b = b.header("X-Naslos-Proxy-Secret", SECRET);
    }
    if let Some(u) = user {
        b = b.header("Remote-User", u);
    }
    if let Some(g) = groups {
        b = b.header("Remote-Groups", g);
    }
    let mut req = b.body(Body::empty()).unwrap();
    req.extensions_mut()
        .insert(ConnectInfo(SocketAddr::from(([127, 0, 0, 1], 40000))));
    req
}

#[tokio::test]
async fn health_and_ready_are_public() {
    for path in ["/api/health", "/api/ready"] {
        let (status, body, raw) = send(get(path, false, None, None)).await;
        assert_eq!(status, StatusCode::OK, "{path}");
        assert_eq!(body["status"], "ok");
        assert!(raw.ends_with('\n'), "Go Encode appends a newline");
    }
}

#[tokio::test]
async fn owner_routes_fail_closed_without_secret_or_identity() {
    // No secret at all.
    let (status, _b, _r) = send(get("/api/metrics", false, Some("someone"), None)).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    // Secret but no identity.
    let (status, _b, _r) = send(get("/api/metrics", true, None, None)).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
}

#[tokio::test]
async fn dashboard_and_metrics_are_any_authenticated_user() {
    for path in ["/api/dashboard", "/api/metrics"] {
        let (status, _b, _r) = send(get(path, true, Some("someone"), Some("naslos_users"))).await;
        assert_eq!(status, StatusCode::OK, "{path} as a plain user");
    }
}

#[tokio::test]
async fn admin_routes_reject_a_plain_user_and_reach_the_handler_for_an_admin() {
    // A plain authenticated user is forbidden on an admin route.
    let (status, _b, _r) = send(get(
        "/api/pods",
        true,
        Some("someone"),
        Some("naslos_users"),
    ))
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN);

    // An admin passes the gate and reaches the real handler. kubectl is not
    // configured in this test, so the handler reports unavailability; the
    // point is that it is no longer a 501 stub.
    let (status, body, _r) = send(get(
        "/api/pods",
        true,
        Some("admin"),
        Some("naslos_admins,naslos_users"),
    ))
    .await;
    assert_ne!(status, StatusCode::FORBIDDEN);
    assert_ne!(status, StatusCode::NOT_IMPLEMENTED);
    assert_ne!(body["error"], "not implemented in the Rust port yet");
}

#[tokio::test]
async fn unknown_api_route_is_authenticated_then_not_found() {
    // Guarded by the owner mux, so it 401s without the secret (default-deny)
    // rather than leaking route existence.
    let (status, _b, _r) = send(get("/api/not-a-route", false, None, None)).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
}

#[tokio::test]
async fn auth_me_returns_identity_when_ldap_is_configured() {
    // A plaintext (non-dialing) identity client is enough to make the handler
    // report the identity from the trusted headers.
    let client = naslos_api::identity::Client::new(&naslos_api::identity::Config {
        host: "localhost".into(),
        port: 389,
        base_dn: "dc=naslos,dc=local".into(),
        bind_dn: "cn=admin".into(),
        bind_pass: "x".into(),
        ca_cert_path: String::new(),
        use_tls: false,
    })
    .unwrap();
    let mut st = AppState::for_test(SECRET);
    st.identity = Some(Arc::new(client));
    let st = Arc::new(st);

    let (status, body, _r) = send_state(
        st,
        get(
            "/api/auth/me",
            true,
            Some("alice"),
            Some("naslos_admins, naslos_users"),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["username"], "alice");
    // Go joins groups into a comma-separated string.
    assert_eq!(body["groups"], "naslos_admins,naslos_users");
}

#[tokio::test]
async fn account_password_is_baseline_and_needs_identity() {
    // A plain `naslos_users` member passes the role gate (the route is
    // baseline, not admin-only) and reaches the handler, which reports that
    // identity is not configured instead of a 403.
    let req = with_peer(
        Request::builder()
            .method("PUT")
            .uri("/api/account/password")
            .header("X-Naslos-Proxy-Secret", SECRET)
            .header("Remote-User", "someone")
            .header("Remote-Groups", "naslos_users")
            .header("Content-Type", "application/json")
            .body(Body::from(
                r#"{"currentPassword":"old","newPassword":"NewPassw0rd"}"#,
            ))
            .unwrap(),
        [127, 0, 0, 1],
    );
    let (status, body, _raw) = send(req).await;
    assert_ne!(status, StatusCode::FORBIDDEN, "baseline users may reach it");
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
    assert!(body["error"].as_str().unwrap().contains("Identity/LDAP"));

    // An unauthenticated caller is refused before the handler.
    let req = with_peer(
        Request::builder()
            .method("PUT")
            .uri("/api/account/password")
            .body(Body::empty())
            .unwrap(),
        [127, 0, 0, 1],
    );
    let (status, _b, _r) = send(req).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
}

#[tokio::test]
async fn auth_me_is_503_without_ldap() {
    let (status, body, _r) = send(get(
        "/api/auth/me",
        true,
        Some("alice"),
        Some("naslos_admins"),
    ))
    .await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
    assert!(body["error"].as_str().unwrap().contains("Identity/LDAP"));
}

#[tokio::test]
async fn dashboard_shape_matches_go() {
    let (status, body, _r) = send(get("/api/dashboard", true, Some("someone"), None)).await;
    assert_eq!(status, StatusCode::OK);
    for key in [
        "cpu",
        "memory",
        "disk",
        "zfs",
        "system",
        "network",
        "updatedAt",
    ] {
        assert!(body.get(key).is_some(), "dashboard missing {key}");
    }
    assert!(body["network"]["interfaces"].is_null());
    assert!(body["zfs"]["pools"].is_null());
    // Un-collected metrics: Go's zero time.Time, not null.
    assert_eq!(body["updatedAt"], "0001-01-01T00:00:00Z");
}

#[tokio::test]
async fn metrics_shape_matches_go() {
    let (status, body, _r) = send(get("/api/metrics", true, Some("someone"), None)).await;
    assert_eq!(status, StatusCode::OK);
    assert!(body["cpu"]["usagePercent"].is_number());
    assert!(body["system"]["talosVersion"].is_string());
    assert_eq!(body["updatedAt"], "0001-01-01T00:00:00Z");
}

fn with_peer(req: Request<Body>, peer: [u8; 4]) -> Request<Body> {
    let mut req = req;
    req.extensions_mut()
        .insert(ConnectInfo(SocketAddr::from((peer, 40000))));
    req
}

#[tokio::test]
async fn auth_fails_closed_without_a_peer_address() {
    // Same trusted secret and identity, but no ConnectInfo: the CIDR cannot be
    // evaluated, so the request must not be trusted.
    let req = Request::builder()
        .method("GET")
        .uri("/api/metrics")
        .header("X-Naslos-Proxy-Secret", SECRET)
        .header("Remote-User", "admin")
        .header("Remote-Groups", "naslos_admins")
        .body(Body::empty())
        .unwrap();
    let (status, body, _r) = send(req).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    assert_eq!(body, Value::Null);
}

#[tokio::test]
async fn auth_rejects_an_untrusted_peer_even_with_the_secret() {
    let req = with_peer(
        get("/api/metrics", true, Some("admin"), None),
        [203, 0, 113, 5],
    );
    let (status, _b, _r) = send(req).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
}

#[tokio::test]
async fn cross_site_state_change_is_refused() {
    let req = Request::builder()
        .method("POST")
        .uri("/api/shares/apply")
        .header("X-Naslos-Proxy-Secret", SECRET)
        .header("Remote-User", "admin")
        .header("Remote-Groups", "naslos_admins")
        .header("Sec-Fetch-Site", "cross-site")
        .body(Body::empty())
        .unwrap();
    let (status, _b, _r) = send(with_peer(req, [127, 0, 0, 1])).await;
    assert_eq!(status, StatusCode::FORBIDDEN);
}

#[tokio::test]
async fn same_origin_state_change_is_allowed() {
    let req = Request::builder()
        .method("POST")
        .uri("/api/shares/apply")
        .header("X-Naslos-Proxy-Secret", SECRET)
        .header("Remote-User", "admin")
        .header("Remote-Groups", "naslos_admins")
        .header("Sec-Fetch-Site", "same-origin")
        .body(Body::empty())
        .unwrap();
    let (status, _b, _r) = send(with_peer(req, [127, 0, 0, 1])).await;
    // The CSRF gate let it through. The handler itself may still be unable to
    // apply the config in this test process (no agent), but it must not be an
    // auth refusal.
    assert_ne!(status, StatusCode::FORBIDDEN);
    assert_ne!(status, StatusCode::UNAUTHORIZED);
}

/// Every protected route fails closed for: no secret, a wrong secret, and a
/// forwarded identity without the secret. The owner routes must not leak route
/// existence before the gate.
#[tokio::test]
async fn protected_routes_fail_closed_for_all_unauthenticated_shapes() {
    let routes = [
        ("GET", "/api/metrics"),
        ("GET", "/api/disks/health"),
        ("GET", "/api/users"),
        ("POST", "/api/users"),
        ("GET", "/api/shares"),
        ("POST", "/api/shares/apply"),
        ("DELETE", "/api/volumes/zfs/tank?confirm=tank"),
        ("GET", "/api/zvols"),
        ("POST", "/api/apps"),
        ("GET", "/api/virt/capabilities"),
        ("GET", "/api/virt/vms"),
        ("POST", "/api/virt/vms"),
        ("GET", "/api/virt/images?pool=tank"),
        ("POST", "/api/virt/images/import"),
        ("GET", "/api/notifications/webhook"),
        ("PUT", "/api/notifications/webhook"),
        ("DELETE", "/api/notifications/webhook"),
        ("POST", "/api/notifications/webhook/test"),
        ("GET", "/api/notifications/smtp"),
        ("PUT", "/api/notifications/smtp"),
        ("DELETE", "/api/notifications/smtp"),
        ("POST", "/api/notifications/smtp/test"),
        ("GET", "/api/notifications/syslog"),
        ("PUT", "/api/notifications/syslog"),
        ("DELETE", "/api/notifications/syslog"),
        ("POST", "/api/notifications/syslog/test"),
    ];
    for (method, path) in routes {
        for (secret, user) in [
            (None, Some("admin")),                 // forwarded identity, no secret
            (Some("wrong-secret"), Some("admin")), // wrong secret
            (None, None),                          // nothing
        ] {
            let mut b = Request::builder().method(method).uri(path);
            if let Some(secret) = secret {
                b = b.header("X-Naslos-Proxy-Secret", secret);
            }
            if let Some(user) = user {
                b = b.header("Remote-User", user);
                b = b.header("Remote-Groups", "naslos_admins,naslos_users");
            }
            let req = with_peer(b.body(Body::empty()).unwrap(), [127, 0, 0, 1]);
            let (status, _b, _r) = send(req).await;
            assert_eq!(
                status,
                StatusCode::UNAUTHORIZED,
                "{method} {path} with secret={secret:?} user={user:?}"
            );
        }
    }
}

fn ws_request(path: &str, secret: Option<&str>, origin: Option<&str>) -> Request<Body> {
    let mut b = Request::builder()
        .method("GET")
        .uri(path)
        .header("Host", "naslos.local")
        .header("Upgrade", "websocket")
        .header("Connection", "Upgrade")
        .header("Sec-WebSocket-Version", "13")
        .header("Sec-WebSocket-Key", "AAAAAAAAAAAAAAAAAAAAAA==")
        .header("Remote-User", "admin")
        .header("Remote-Groups", "naslos_admins");
    if let Some(secret) = secret {
        b = b.header("X-Naslos-Proxy-Secret", secret);
    }
    if let Some(origin) = origin {
        b = b.header("Origin", origin);
    }
    with_peer(b.body(Body::empty()).unwrap(), [127, 0, 0, 1])
}

#[tokio::test]
async fn terminal_websocket_requires_the_proxy_secret() {
    let path = "/api/ws/exec?namespace=naslos-privileged&pod=naslos-terminal";
    let (status, _b, _r) = send(ws_request(path, None, Some("https://naslos.local"))).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    let (status, _b, _r) = send(ws_request(
        path,
        Some("wrong"),
        Some("https://naslos.local"),
    ))
    .await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
}

#[tokio::test]
async fn terminal_websocket_refuses_a_foreign_origin() {
    let path = "/api/ws/exec?namespace=naslos-privileged&pod=naslos-terminal";
    let (status, _b, _r) = send(ws_request(path, Some(SECRET), Some("https://evil.example"))).await;
    assert_eq!(status, StatusCode::FORBIDDEN);
}

#[tokio::test]
async fn foreign_origin_on_a_write_is_refused() {
    let req = Request::builder()
        .method("POST")
        .uri("/api/shares/apply")
        .header("X-Naslos-Proxy-Secret", SECRET)
        .header("Remote-User", "admin")
        .header("Remote-Groups", "naslos_admins")
        .header("Host", "naslos.local")
        .header("Origin", "https://evil.naslos.local")
        .body(Body::empty())
        .unwrap();
    let (status, _b, _r) = send(with_peer(req, [127, 0, 0, 1])).await;
    assert_eq!(status, StatusCode::FORBIDDEN);
}

#[tokio::test]
async fn text_plain_json_body_is_refused() {
    let req = Request::builder()
        .method("POST")
        .uri("/api/shares/apply")
        .header("X-Naslos-Proxy-Secret", SECRET)
        .header("Remote-User", "admin")
        .header("Remote-Groups", "naslos_admins")
        .header("Content-Type", "text/plain")
        .body(Body::from("{\"apply\":true}"))
        .unwrap();
    let (status, _b, _r) = send(with_peer(req, [127, 0, 0, 1])).await;
    assert_eq!(status, StatusCode::UNSUPPORTED_MEDIA_TYPE);
}

#[tokio::test]
async fn unknown_routes_return_json_404() {
    let (status, body, _r) = send(with_peer(
        get("/does-not-exist", false, None, None),
        [127, 0, 0, 1],
    ))
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert_eq!(body["error"], "not found");
}

// ---- Virtual machines (FR-VMT) -------------------------------------------

#[tokio::test]
async fn virt_routes_report_unavailable_without_a_supervisor() {
    // No vmd client in the test state: capabilities and the image library
    // answer 503 rather than pretending the feature works.
    for path in ["/api/virt/capabilities", "/api/virt/images?pool=tank"] {
        let (status, body, _r) = send(get(path, true, Some("admin"), Some("naslos_admins"))).await;
        assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE, "{path}");
        assert!(body["error"]
            .as_str()
            .unwrap_or("")
            .contains("virtual machines"));
    }
    // The VM list still answers: records are the source of truth and vmd
    // being unreachable is reported per-VM as state "unknown".
    let (status, body, _r) = send(get(
        "/api/virt/vms",
        true,
        Some("admin"),
        Some("naslos_admins"),
    ))
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body, serde_json::json!([]));
}

#[tokio::test]
async fn vm_routes_answer_404_for_an_unknown_vm() {
    for path in [
        "/api/virt/vms/ghost",
        "/api/virt/vms/ghost/snapshots",
        "/api/ws/vm/ghost/vnc",
    ] {
        let (status, body, _r) = send(get(path, true, Some("admin"), Some("naslos_admins"))).await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{path}");
        assert_eq!(body["error"], "VM \"ghost\" does not exist");
    }
}

#[tokio::test]
async fn vm_create_validates_before_touching_anything() {
    let req = Request::builder()
        .method("POST")
        .uri("/api/virt/vms")
        .header("X-Naslos-Proxy-Secret", SECRET)
        .header("Remote-User", "admin")
        .header("Remote-Groups", "naslos_admins")
        .header("Host", "naslos.local")
        .header("Content-Type", "application/json")
        .body(Body::from(
            r#"{"name":"UPPER","cpu":2,"memMiB":2048,"pool":"tank","disk":{"sizeGB":40}}"#,
        ))
        .unwrap();
    let (status, body, _r) = send(with_peer(req, [127, 0, 0, 1])).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert!(
        body["error"].as_str().unwrap_or("").contains("VM name"),
        "the error should name the invalid field: {}",
        body["error"]
    );
}

#[tokio::test]
async fn vm_create_rejects_secure_boot_without_uefi() {
    let req = Request::builder()
        .method("POST")
        .uri("/api/virt/vms")
        .header("X-Naslos-Proxy-Secret", SECRET)
        .header("Remote-User", "admin")
        .header("Remote-Groups", "naslos_admins")
        .header("Content-Type", "application/json")
        .body(Body::from(
            r#"{"name":"sb-bios","cpu":2,"memMiB":2048,"pool":"tank","firmware":"bios","secureBoot":true,"disk":{"sizeGB":40}}"#,
        ))
        .unwrap();
    let (status, body, _r) = send(with_peer(req, [127, 0, 0, 1])).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert!(
        body["error"]
            .as_str()
            .unwrap_or("")
            .contains("secureBoot requires UEFI"),
        "the error should explain the firmware requirement: {}",
        body["error"]
    );
}

#[tokio::test]
async fn image_upload_accepts_octet_stream_bodies() {
    // The chunked upload is the one non-JSON body the API accepts; the
    // content-type carve-out is scoped to /api/virt/images/upload only.
    let upload = Request::builder()
        .method("POST")
        .uri("/api/virt/images/upload?pool=tank&name=a.iso&offset=0&owner=test-owner")
        .header("X-Naslos-Proxy-Secret", SECRET)
        .header("Remote-User", "admin")
        .header("Remote-Groups", "naslos_admins")
        .header("Host", "naslos.local")
        .header("Content-Type", "application/octet-stream")
        .body(Body::from(vec![0u8; 4]))
        .unwrap();
    let (status, _b, _r) = send(with_peer(upload, [127, 0, 0, 1])).await;
    // No vmd client: 503 from the handler, NOT 415 from the middleware.
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);

    // Every chunk belongs to one upload session; the owner token is required.
    let unowned = Request::builder()
        .method("POST")
        .uri("/api/virt/images/upload?pool=tank&name=a.iso&offset=0")
        .header("X-Naslos-Proxy-Secret", SECRET)
        .header("Remote-User", "admin")
        .header("Remote-Groups", "naslos_admins")
        .header("Host", "naslos.local")
        .header("Content-Type", "application/octet-stream")
        .body(Body::from(vec![0u8; 4]))
        .unwrap();
    let (status, body, _r) = send(with_peer(unowned, [127, 0, 0, 1])).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert!(
        body["error"].as_str().unwrap_or("").contains("owner"),
        "the error should name the missing token: {}",
        body["error"]
    );

    // The API rejects the same token charset vmd does, with a clear error
    // instead of forwarding a token vmd would refuse.
    let invalid = Request::builder()
        .method("POST")
        .uri("/api/virt/images/upload?pool=tank&name=a.iso&offset=0&owner=bad%20token")
        .header("X-Naslos-Proxy-Secret", SECRET)
        .header("Remote-User", "admin")
        .header("Remote-Groups", "naslos_admins")
        .header("Host", "naslos.local")
        .header("Content-Type", "application/octet-stream")
        .body(Body::from(vec![0u8; 4]))
        .unwrap();
    let (status, body, _r) = send(with_peer(invalid, [127, 0, 0, 1])).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert!(
        body["error"]
            .as_str()
            .unwrap_or("")
            .contains("printable ASCII"),
        "the error should explain the token charset: {}",
        body["error"]
    );

    // The owner-authenticated cancel route exists and validates the token
    // before it needs a supervisor.
    let cancel = Request::builder()
        .method("DELETE")
        .uri("/api/virt/images/upload?pool=tank&name=a.iso&owner=bad%20token")
        .header("X-Naslos-Proxy-Secret", SECRET)
        .header("Remote-User", "admin")
        .header("Remote-Groups", "naslos_admins")
        .header("Host", "naslos.local")
        .body(Body::empty())
        .unwrap();
    let (status, _b, _r) = send(with_peer(cancel, [127, 0, 0, 1])).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);

    let cancel = Request::builder()
        .method("DELETE")
        .uri("/api/virt/images/upload?pool=tank&name=a.iso&owner=test-owner")
        .header("X-Naslos-Proxy-Secret", SECRET)
        .header("Remote-User", "admin")
        .header("Remote-Groups", "naslos_admins")
        .header("Host", "naslos.local")
        .body(Body::empty())
        .unwrap();
    let (status, _b, _r) = send(with_peer(cancel, [127, 0, 0, 1])).await;
    // No vmd client: reach the handler (503), not a 405/403.
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);

    // The carve-out must not leak onto other POST routes.
    let other = Request::builder()
        .method("POST")
        .uri("/api/shares/apply")
        .header("X-Naslos-Proxy-Secret", SECRET)
        .header("Remote-User", "admin")
        .header("Remote-Groups", "naslos_admins")
        .header("Content-Type", "application/octet-stream")
        .body(Body::from("{}"))
        .unwrap();
    let (status, _b, _r) = send(with_peer(other, [127, 0, 0, 1])).await;
    assert_eq!(status, StatusCode::UNSUPPORTED_MEDIA_TYPE);
}

#[tokio::test]
async fn console_websocket_refuses_foreign_origins_and_requires_auth() {
    let path = "/api/ws/vm/some-vm/vnc";
    let (status, _b, _r) = send(ws_request(path, None, Some("https://naslos.local"))).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    let (status, _b, _r) = send(ws_request(path, Some(SECRET), Some("https://evil.example"))).await;
    assert_eq!(status, StatusCode::FORBIDDEN);
}

#[tokio::test]
async fn a_wrong_method_returns_json_405() {
    let req = Request::builder()
        .method("POST")
        .uri("/api/health")
        .body(Body::empty())
        .unwrap();
    let (status, body, _r) = send(with_peer(req, [127, 0, 0, 1])).await;
    assert_eq!(status, StatusCode::METHOD_NOT_ALLOWED);
    assert_eq!(body["error"], "method not allowed");
}

#[tokio::test]
async fn readiness_reports_the_identity_state() {
    // for_test has no identity backend.
    let (status, body, _r) = send(with_peer(
        get("/api/ready", false, None, None),
        [127, 0, 0, 1],
    ))
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["ldap"], "down");
}

#[tokio::test]
async fn the_dataset_registry_requires_the_agent_for_registration() {
    let req = Request::builder()
        .method("POST")
        .uri("/api/datasets/registry")
        .header("X-Naslos-Proxy-Secret", SECRET)
        .header("Remote-User", "admin")
        .header("Remote-Groups", "naslos_admins")
        .header("Content-Type", "application/json")
        .body(Body::from(
            r#"{"name":"media","hostPath":"/var/mnt/tank/media","shared":false}"#,
        ))
        .unwrap();
    let (status, body, _r) = send(with_peer(req, [127, 0, 0, 1])).await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
    assert!(body["error"].as_str().unwrap_or_default().contains("agent"));
}

fn admin_request(method: &str, path: &str, body: Option<&str>) -> Request<Body> {
    let mut b = Request::builder()
        .method(method)
        .uri(path)
        .header("X-Naslos-Proxy-Secret", SECRET)
        .header("Remote-User", "admin")
        .header("Remote-Groups", "naslos_admins");
    if body.is_some() {
        b = b.header("Content-Type", "application/json");
    }
    with_peer(
        b.body(body.map_or_else(Body::empty, |b| Body::from(b.to_string())))
            .unwrap(),
        [127, 0, 0, 1],
    )
}

#[tokio::test]
async fn webhook_channel_crud_never_returns_the_token() {
    // One state across the sequence: the channel is persisted in the manager.
    let st = Arc::new(AppState::for_test(SECRET));
    let (status, body, _raw) = send_state(
        st.clone(),
        admin_request("GET", "/api/notifications/webhook", None),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["enabled"], false);
    assert_eq!(body["hasUrl"], false);
    assert_eq!(body["hasAuthToken"], false);
    assert_eq!(body["category"], "webhook");
    assert!(body.get("url").is_none());
    assert!(body.get("authToken").is_none());

    // Bad scheme and an SSRF-blocked address are both client errors.
    for url in ["ftp://1.1.1.1/hook", "http://127.0.0.1/hook"] {
        let payload = format!(
            r#"{{"enabled":true,"url":"{url}","enabledEvents":["disk_failure"],"minSeverity":"warning"}}"#
        );
        let (status, _b, _r) = send_state(
            st.clone(),
            admin_request("PUT", "/api/notifications/webhook", Some(&payload)),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{url}");
    }

    let payload = r#"{"enabled":true,"url":"https://1.1.1.1/hook","authToken":"contract-secret","enabledEvents":["disk_failure"],"minSeverity":"error"}"#;
    let (status, _b, _r) = send_state(
        st.clone(),
        admin_request("PUT", "/api/notifications/webhook", Some(payload)),
    )
    .await;
    assert_eq!(status, StatusCode::OK);

    let (status, body, raw) = send_state(
        st.clone(),
        admin_request("GET", "/api/notifications/webhook", None),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["enabled"], true);
    assert_eq!(body["hasUrl"], true);
    assert_eq!(body["hasAuthToken"], true);
    assert_eq!(body["minSeverity"], "error");
    assert_eq!(body["enabledEvents"][0], "disk_failure");
    assert!(body.get("authToken").is_none());
    assert!(body.get("url").is_none());
    assert!(!raw.contains("contract-secret"));
    assert!(!raw.contains("1.1.1.1"));

    // Omitting authToken keeps the stored one (the UI's default save shape).
    let payload = r#"{"enabled":true,"url":"https://1.1.1.1/hook","enabledEvents":["disk_failure"],"minSeverity":"error"}"#;
    let (status, _b, _r) = send_state(
        st.clone(),
        admin_request("PUT", "/api/notifications/webhook", Some(payload)),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let (status, body, _raw) = send_state(
        st.clone(),
        admin_request("GET", "/api/notifications/webhook", None),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["hasAuthToken"], true);

    // DELETE removes the channel and its token.
    let (status, _b, _r) = send_state(
        st.clone(),
        admin_request("DELETE", "/api/notifications/webhook", None),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let (status, body, _raw) =
        send_state(st, admin_request("GET", "/api/notifications/webhook", None)).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["enabled"], false);
    assert_eq!(body["hasAuthToken"], false);
}

#[tokio::test]
async fn domain_update_preserves_an_omitted_solver() {
    let st = Arc::new(AppState::for_test(SECRET));
    let created = r#"{"baseDomain":"passthrough.example.test","dnsProvider":"passthrough","solver":{"webhook":{"groupName":"example.test","solverName":"passthrough"}},"environment":"staging"}"#;
    let (status, _body, _raw) = send_state(
        st.clone(),
        admin_request("POST", "/api/domains", Some(created)),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED);
    let original = st
        .domains
        .get("passthrough.example.test")
        .unwrap()
        .solver
        .clone()
        .unwrap();

    // An update from the UI omits the write-only solver: preserve it.
    let update = r#"{"baseDomain":"passthrough.example.test","dnsProvider":"passthrough","acmeEmail":"ops@example.test","environment":"staging"}"#;
    let (status, body, _raw) = send_state(
        st.clone(),
        admin_request("PUT", "/api/domains/passthrough.example.test", Some(update)),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let stored = st.domains.get("passthrough.example.test").unwrap();
    assert_eq!(stored.solver.as_ref(), Some(&original));
    assert_eq!(stored.acme_email, "ops@example.test");

    // An explicit empty solver still cannot satisfy passthrough.
    let clear = r#"{"baseDomain":"passthrough.example.test","dnsProvider":"passthrough","solver":null,"environment":"staging"}"#;
    let (status, _body, _raw) = send_state(
        st.clone(),
        admin_request("PUT", "/api/domains/passthrough.example.test", Some(clear)),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(
        st.domains
            .get("passthrough.example.test")
            .unwrap()
            .solver
            .as_ref(),
        Some(&original)
    );

    // A submitted solver replaces the stored one.
    let changed = r#"{"baseDomain":"passthrough.example.test","dnsProvider":"passthrough","solver":{"webhook":{"groupName":"example.test","solverName":"changed"}},"environment":"staging"}"#;
    let (status, body, _raw) = send_state(
        st.clone(),
        admin_request(
            "PUT",
            "/api/domains/passthrough.example.test",
            Some(changed),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let stored = st.domains.get("passthrough.example.test").unwrap();
    assert_eq!(
        stored.solver.as_ref().unwrap()["webhook"]["solverName"],
        "changed"
    );

    // Creating a passthrough domain without a solver is still invalid.
    let invalid = r#"{"baseDomain":"invalid.example.test","dnsProvider":"passthrough","environment":"staging"}"#;
    let (status, _body, _raw) =
        send_state(st, admin_request("POST", "/api/domains", Some(invalid))).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn domain_put_pins_the_path_domain_and_rejects_a_body_rename() {
    let st = Arc::new(AppState::for_test(SECRET));
    let created = r#"{"baseDomain":"passthrough.example.test","dnsProvider":"passthrough","solver":{"webhook":{"groupName":"example.test","solverName":"passthrough"}},"environment":"staging"}"#;
    let (status, _body, _raw) = send_state(
        st.clone(),
        admin_request("POST", "/api/domains", Some(created)),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED);

    // A body that names a different domain must not create or overwrite it:
    // the URL and audit target name this record.
    let renamed = r#"{"baseDomain":"other.example.test","dnsProvider":"passthrough","solver":{"webhook":{"groupName":"example.test","solverName":"passthrough"}},"environment":"staging"}"#;
    let (status, body, _raw) = send_state(
        st.clone(),
        admin_request(
            "PUT",
            "/api/domains/passthrough.example.test",
            Some(renamed),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    assert!(body["error"].as_str().unwrap().contains("baseDomain"));
    assert!(st.domains.get("other.example.test").is_err());
    assert_eq!(
        st.domains
            .get("passthrough.example.test")
            .unwrap()
            .solver
            .as_ref()
            .unwrap()["webhook"]["solverName"],
        "passthrough"
    );

    // An empty body baseDomain is taken from the path.
    let update = r#"{"baseDomain":"","dnsProvider":"passthrough","acmeEmail":"ops@example.test","environment":"staging"}"#;
    let (status, body, _raw) = send_state(
        st.clone(),
        admin_request("PUT", "/api/domains/passthrough.example.test", Some(update)),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(
        st.domains
            .get("passthrough.example.test")
            .unwrap()
            .acme_email,
        "ops@example.test"
    );
}

#[tokio::test]
async fn domain_updates_always_run_effective_provider_validation() {
    let st = Arc::new(AppState::for_test(SECRET));
    // Seed a cert-manager domain as a successful create would leave it.
    st.domains
        .upsert(naslos_api::certs::Domain {
            base_domain: "example.test".into(),
            dns_provider: "cloudflare".into(),
            credentials_secret: "naslos-domain-example-test-creds".into(),
            provider_config: std::collections::HashMap::from([(
                "proxied".to_string(),
                "true".to_string(),
            )]),
            solver: Some(serde_json::json!({"stale": "dead-data"})),
            environment: "staging".into(),
            ..Default::default()
        })
        .unwrap();

    // A provider switch without fields is rejected instead of rendering the
    // new provider's solver from the old provider's config.
    let switch = r#"{"baseDomain":"example.test","dnsProvider":"ovh","environment":"staging"}"#;
    let (status, body, _raw) = send_state(
        st.clone(),
        admin_request("PUT", "/api/domains/example.test", Some(switch)),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    assert!(body["error"].as_str().unwrap().contains("dnsProvider"));
    assert_eq!(
        st.domains.get("example.test").unwrap().dns_provider,
        "cloudflare"
    );

    // An arbitrary Secret name is refused even when `fields` is omitted (the
    // resolver now runs on every write, not only when fields are submitted).
    let evil = r#"{"baseDomain":"example.test","dnsProvider":"cloudflare","credentialsSecret":"some-other-secret","environment":"staging"}"#;
    let (status, body, _raw) = send_state(
        st.clone(),
        admin_request("PUT", "/api/domains/example.test", Some(evil)),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    assert!(body["error"].as_str().unwrap().contains("naslos-"));
    assert_eq!(
        st.domains.get("example.test").unwrap().credentials_secret,
        "naslos-domain-example-test-creds"
    );

    // Omitted fields keeps the stored provider config; an explicit null clears
    // a provider-rendered solver (passthrough would still reject the clear).
    let keep = r#"{"baseDomain":"example.test","dnsProvider":"cloudflare","solver":null,"environment":"staging"}"#;
    let (status, body, _raw) = send_state(
        st.clone(),
        admin_request("PUT", "/api/domains/example.test", Some(keep)),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let stored = st.domains.get("example.test").unwrap();
    assert_eq!(
        stored.provider_config.get("proxied").map(String::as_str),
        Some("true")
    );
    assert_eq!(
        stored.credentials_secret,
        "naslos-domain-example-test-creds"
    );
    assert!(stored.solver.is_none());

    // Creating a cert-manager domain without fields now fails in the field
    // resolver (required secret field) instead of skipping validation.
    let fresh =
        r#"{"baseDomain":"fresh.example.test","dnsProvider":"cloudflare","environment":"staging"}"#;
    let (status, body, _raw) = send_state(
        st.clone(),
        admin_request("POST", "/api/domains", Some(fresh)),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    assert!(body["error"].as_str().unwrap().contains("apiToken"));
}

#[tokio::test]
async fn domain_provider_changes_allow_credentialless_and_passthrough_targets() {
    let st = Arc::new(AppState::for_test(SECRET));
    let seed = |name: &str, secret: &str| naslos_api::certs::Domain {
        base_domain: name.into(),
        dns_provider: "cloudflare".into(),
        credentials_secret: secret.into(),
        provider_config: std::collections::HashMap::from([(
            "proxied".to_string(),
            "true".to_string(),
        )]),
        environment: "staging".into(),
        ..Default::default()
    };
    st.domains
        .upsert(seed("rfc.example.test", "naslos-domain-rfc-creds"))
        .unwrap();
    st.domains
        .upsert(seed("raw.example.test", "naslos-domain-raw-creds"))
        .unwrap();
    st.domains
        .upsert(seed("raw2.example.test", "naslos-domain-raw2-creds"))
        .unwrap();

    // A provider with no secret credential fields (rfc2136) can be selected
    // without `fields`: the stored Secret name is rendered into the solver.
    let switch =
        r#"{"baseDomain":"rfc.example.test","dnsProvider":"rfc2136","environment":"staging"}"#;
    let (status, body, _raw) = send_state(
        st.clone(),
        admin_request("PUT", "/api/domains/rfc.example.test", Some(switch)),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let stored = st.domains.get("rfc.example.test").unwrap();
    assert_eq!(stored.dns_provider, "rfc2136");
    assert!(stored.provider_config.is_empty());

    // Switching to passthrough needs no fields when the raw solver is
    // submitted (the UI sends only `solver` for this provider).
    let switch = r#"{"baseDomain":"raw.example.test","dnsProvider":"passthrough","solver":{"webhook":{"groupName":"example.test","solverName":"passthrough"}},"environment":"staging"}"#;
    let (status, body, _raw) = send_state(
        st.clone(),
        admin_request("PUT", "/api/domains/raw.example.test", Some(switch)),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let stored = st.domains.get("raw.example.test").unwrap();
    assert_eq!(stored.dns_provider, "passthrough");
    assert!(stored.solver.is_some());
    assert!(stored.provider_config.is_empty());

    // A passthrough switch without a solver is still rejected.
    let switch =
        r#"{"baseDomain":"raw2.example.test","dnsProvider":"passthrough","environment":"staging"}"#;
    let (status, body, _raw) = send_state(
        st.clone(),
        admin_request("PUT", "/api/domains/raw2.example.test", Some(switch)),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    assert!(body["error"].as_str().unwrap().contains("solver"));
    assert_eq!(
        st.domains.get("raw2.example.test").unwrap().dns_provider,
        "cloudflare"
    );
}

#[tokio::test]
async fn domain_create_accepts_an_out_of_band_credentials_secret() {
    let st = Arc::new(AppState::for_test(SECRET));
    // The documented MCP domain_create shape: credentialsSecret + providerConfig,
    // no `fields`; the operator provisioned the Secret out of band.
    let payload = r#"{"baseDomain":"example.test","dnsProvider":"cloudflare","credentialsSecret":"naslos-domain-example-creds","providerConfig":{"proxied":"true"},"environment":"staging"}"#;
    let (status, body, _raw) = send_state(
        st.clone(),
        admin_request("POST", "/api/domains", Some(payload)),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    let stored = st.domains.get("example.test").unwrap();
    assert_eq!(stored.credentials_secret, "naslos-domain-example-creds");
    assert_eq!(
        stored.provider_config.get("proxied").map(String::as_str),
        Some("true")
    );

    // The effective solver is still validated against the submitted config.
    let invalid = r#"{"baseDomain":"bad.example.test","dnsProvider":"cloudflare","credentialsSecret":"naslos-domain-bad-creds","providerConfig":{"proxied":"yes"},"environment":"staging"}"#;
    let (status, body, _raw) = send_state(
        st.clone(),
        admin_request("POST", "/api/domains", Some(invalid)),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    assert!(
        body["error"].as_str().unwrap().contains("proxied"),
        "{body}"
    );

    // The Secret name convention still applies.
    let evil = r#"{"baseDomain":"evil.example.test","dnsProvider":"cloudflare","credentialsSecret":"some-other-secret","environment":"staging"}"#;
    let (status, body, _raw) = send_state(
        st.clone(),
        admin_request("POST", "/api/domains", Some(evil)),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    assert!(
        body["error"].as_str().unwrap().contains("naslos-"),
        "{body}"
    );
}

#[tokio::test]
async fn domain_provider_change_accepts_an_out_of_band_credentials_secret() {
    let st = Arc::new(AppState::for_test(SECRET));
    st.domains
        .upsert(naslos_api::certs::Domain {
            base_domain: "example.test".into(),
            dns_provider: "cloudflare".into(),
            credentials_secret: "naslos-domain-example-test-creds".into(),
            provider_config: std::collections::HashMap::from([(
                "proxied".to_string(),
                "true".to_string(),
            )]),
            environment: "staging".into(),
            ..Default::default()
        })
        .unwrap();

    // MCP domain_update shape: a provider change with only credentialsSecret
    // and providerConfig (no fields); the Secret is provisioned out of band.
    let switch = r#"{"baseDomain":"example.test","dnsProvider":"ovh","credentialsSecret":"naslos-domain-ovh-creds","providerConfig":{"endpoint":"ovh-ca"},"environment":"staging"}"#;
    let (status, body, _raw) = send_state(
        st.clone(),
        admin_request("PUT", "/api/domains/example.test", Some(switch)),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let stored = st.domains.get("example.test").unwrap();
    assert_eq!(stored.dns_provider, "ovh");
    assert_eq!(stored.credentials_secret, "naslos-domain-ovh-creds");
    // The submitted config is validated and kept; the old provider's keys are
    // not inherited.
    assert_eq!(
        stored.provider_config.get("endpoint").map(String::as_str),
        Some("ovh-ca")
    );
    assert!(!stored.provider_config.contains_key("proxied"));

    // The submitted Secret name is still format-validated.
    let bad_secret = r#"{"baseDomain":"example.test","dnsProvider":"cloudflare","credentialsSecret":"other-secret","providerConfig":{},"environment":"staging"}"#;
    let (status, body, _raw) = send_state(
        st.clone(),
        admin_request("PUT", "/api/domains/example.test", Some(bad_secret)),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    assert!(
        body["error"].as_str().unwrap().contains("naslos-"),
        "{body}"
    );
    assert_eq!(st.domains.get("example.test").unwrap().dns_provider, "ovh");

    // Without fields, a credentialsSecret or a passthrough solver a
    // credential-bearing provider change is still rejected.
    let bare =
        r#"{"baseDomain":"example.test","dnsProvider":"cloudflare","environment":"staging"}"#;
    let (status, body, _raw) = send_state(
        st.clone(),
        admin_request("PUT", "/api/domains/example.test", Some(bare)),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    assert!(body["error"].as_str().unwrap().contains("dnsProvider"));
    assert_eq!(st.domains.get("example.test").unwrap().dns_provider, "ovh");
}

#[tokio::test]
async fn domain_provider_change_preserves_omitted_record_fields() {
    let mut st = AppState::for_test(SECRET);
    let ddns = test_ddns_manager(&st);
    ddns.store()
        .put(naslos_api::ddns::Entry {
            id: "ddns-1".into(),
            provider: "ovh".into(),
            zone: "example.test".into(),
            record: "home".into(),
            record_type: "A".into(),
            ..Default::default()
        })
        .unwrap();
    st.ddns = Some(Arc::new(ddns));
    st.domains
        .upsert(naslos_api::certs::Domain {
            base_domain: "example.test".into(),
            dns_provider: "cloudflare".into(),
            credentials_secret: "naslos-domain-example-test-creds".into(),
            provider_config: std::collections::HashMap::from([(
                "proxied".to_string(),
                "true".to_string(),
            )]),
            environment: "production".into(),
            acme_email: "ops@example.test".into(),
            app_records_ddns_entry: Some("ddns-1".into()),
            primary: true,
            sso: true,
            ..Default::default()
        })
        .unwrap();
    let st = Arc::new(st);

    // The MCP domain_update shape sends no environment, acmeEmail or app-record
    // key: those fields keep their stored values instead of resetting the
    // domain to staging with no email and no app CNAMEs.
    let switch = r#"{"baseDomain":"example.test","dnsProvider":"ovh","credentialsSecret":"naslos-domain-ovh-creds","providerConfig":{"endpoint":"ovh-ca"}}"#;
    let (status, body, _raw) = send_state(
        st.clone(),
        admin_request("PUT", "/api/domains/example.test", Some(switch)),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let stored = st.domains.get("example.test").unwrap();
    assert_eq!(stored.dns_provider, "ovh");
    assert_eq!(stored.environment, "production");
    assert_eq!(stored.acme_email, "ops@example.test");
    assert_eq!(stored.app_records_ddns_entry.as_deref(), Some("ddns-1"));
    assert!(stored.primary);
    assert!(stored.sso);
}

#[tokio::test]
async fn domain_update_applies_explicit_record_fields_and_keeps_server_flags() {
    let mut st = AppState::for_test(SECRET);
    let ddns = test_ddns_manager(&st);
    for id in ["ddns-1", "ddns-2"] {
        ddns.store()
            .put(naslos_api::ddns::Entry {
                id: id.into(),
                provider: "ovh".into(),
                zone: "example.test".into(),
                record: "home".into(),
                record_type: "A".into(),
                ..Default::default()
            })
            .unwrap();
    }
    st.ddns = Some(Arc::new(ddns));
    st.domains
        .upsert(naslos_api::certs::Domain {
            base_domain: "example.test".into(),
            dns_provider: "cloudflare".into(),
            credentials_secret: "naslos-domain-example-test-creds".into(),
            environment: "production".into(),
            acme_email: "old@example.test".into(),
            app_records_ddns_entry: Some("ddns-1".into()),
            primary: true,
            sso: true,
            ..Default::default()
        })
        .unwrap();
    let st = Arc::new(st);

    // The UI PUT shape always sends environment/acmeEmail/appRecordsDdnsEntry
    // (and fields). Explicit values still apply; the server-owned primary/sso
    // flags it does not send survive.
    let payload = r#"{"baseDomain":"example.test","dnsProvider":"cloudflare","credentialsSecret":"naslos-domain-example-test-creds","acmeEmail":"new@example.test","environment":"staging","appRecordsDdnsEntry":"ddns-2","fields":{}}"#;
    let (status, body, _raw) = send_state(
        st.clone(),
        admin_request("PUT", "/api/domains/example.test", Some(payload)),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let stored = st.domains.get("example.test").unwrap();
    assert_eq!(stored.environment, "staging");
    assert_eq!(stored.acme_email, "new@example.test");
    assert_eq!(stored.app_records_ddns_entry.as_deref(), Some("ddns-2"));
    assert!(stored.primary);
    assert!(stored.sso);

    // An explicit null app-record target still clears the link.
    let payload = r#"{"baseDomain":"example.test","dnsProvider":"cloudflare","credentialsSecret":"naslos-domain-example-test-creds","acmeEmail":"new@example.test","environment":"staging","appRecordsDdnsEntry":null,"fields":{}}"#;
    let (status, body, _raw) = send_state(
        st.clone(),
        admin_request("PUT", "/api/domains/example.test", Some(payload)),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert!(st
        .domains
        .get("example.test")
        .unwrap()
        .app_records_ddns_entry
        .is_none());
}

#[tokio::test]
async fn notification_test_route_requires_enabled_and_bypasses_the_severity_floor() {
    // Disabled: an explicit client error, not a false "sent".
    let (status, body, _r) = send(admin_request("POST", "/api/notifications/test", None)).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(body["error"], "ntfy channel is disabled");

    // Enabled with the default warning floor: the info-severity test must still
    // reach the transport (and fail on this non-public target) instead of being
    // silently dropped by the severity filter.
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("notifications.json");
    std::fs::write(
        &path,
        r#"{"enabled":true,"serverUrl":"http://127.0.0.1","topic":"alerts","enabledEvents":["disk_failure"],"minSeverity":"warning"}"#,
    )
    .unwrap();
    let mut st = AppState::for_test(SECRET);
    st.notifications = Arc::new(naslos_api::notifications::Manager::new(
        path.to_str().unwrap(),
    ));
    let (status, body, raw) = send_state(
        Arc::new(st),
        admin_request("POST", "/api/notifications/test", None),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_GATEWAY, "{body}");
    assert!(
        body["error"].as_str().unwrap().contains("non-public"),
        "{body}"
    );
    assert!(!raw.contains("test notification sent"));
}

#[tokio::test]
async fn webhook_test_route_requires_enabled_and_guards_at_send_time() {
    // Disabled: an explicit client error rather than a false success.
    let (status, body, _r) = send(admin_request(
        "POST",
        "/api/notifications/webhook/test",
        None,
    ))
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(body["error"], "webhook channel is disabled");

    // Simulate a settings file that bypassed save-time validation: the send
    // path must still refuse the non-public target, and the token must not
    // appear in the error.
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("webhook.json");
    std::fs::write(
        &path,
        r#"{"enabled":true,"url":"http://127.0.0.1/hook","authToken":"send-secret","enabledEvents":["disk_failure"],"minSeverity":"warning"}"#,
    )
    .unwrap();
    let mut st = AppState::for_test(SECRET);
    st.webhook = Arc::new(naslos_api::webhook::Manager::new(path.to_str().unwrap()));
    let (status, body, raw) = send_state(
        Arc::new(st),
        admin_request("POST", "/api/notifications/webhook/test", None),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_GATEWAY);
    assert!(body["error"].as_str().unwrap().contains("non-public"));
    assert!(!raw.contains("send-secret"));
}

#[tokio::test]
async fn smtp_channel_crud_never_returns_the_password() {
    let st = Arc::new(AppState::for_test(SECRET));
    let (status, body, _raw) = send_state(
        st.clone(),
        admin_request("GET", "/api/notifications/smtp", None),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["enabled"], false);
    assert_eq!(body["host"], "");
    assert_eq!(body["port"], 587);
    assert_eq!(body["tls"], "starttls");
    assert_eq!(body["hasPassword"], false);
    assert!(body.get("password").is_none());

    // Loopback, an unknown TLS mode and credentials over plaintext are all
    // client errors and must leave the defaults intact.
    for payload in [
        r#"{"enabled":true,"host":"127.0.0.1","from":"naslos@example.com","to":["ops@example.com"]}"#,
        r#"{"enabled":true,"host":"1.1.1.1","tls":"plain","from":"naslos@example.com","to":["ops@example.com"]}"#,
        r#"{"enabled":true,"host":"1.1.1.1","tls":"none","username":"relay","password":"pass","from":"naslos@example.com","to":["ops@example.com"]}"#,
        r#"{"enabled":true,"host":"1.1.1.1","from":"not-a-mailbox","to":["ops@example.com"]}"#,
    ] {
        let (status, _b, _r) = send_state(
            st.clone(),
            admin_request("PUT", "/api/notifications/smtp", Some(payload)),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{payload}");
    }

    let payload = r#"{"enabled":true,"host":"1.1.1.1","port":587,"tls":"starttls","username":"relay","password":"contract-smtp-secret","from":"naslos@example.com","to":["ops@example.com"],"enabledEvents":["disk_failure"],"minSeverity":"error"}"#;
    let (status, _b, _r) = send_state(
        st.clone(),
        admin_request("PUT", "/api/notifications/smtp", Some(payload)),
    )
    .await;
    assert_eq!(status, StatusCode::OK);

    let (status, body, raw) = send_state(
        st.clone(),
        admin_request("GET", "/api/notifications/smtp", None),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["enabled"], true);
    assert_eq!(body["host"], "1.1.1.1");
    assert_eq!(body["username"], "relay");
    assert_eq!(body["hasPassword"], true);
    assert_eq!(body["from"], "naslos@example.com");
    assert_eq!(body["to"][0], "ops@example.com");
    assert_eq!(body["minSeverity"], "error");
    assert!(body.get("password").is_none());
    assert!(!raw.contains("contract-smtp-secret"));

    // Omitting the password keeps the stored one.
    let payload = r#"{"enabled":true,"host":"1.1.1.1","username":"relay","from":"naslos@example.com","to":["ops@example.com"],"enabledEvents":["disk_failure"],"minSeverity":"error"}"#;
    let (status, _b, _r) = send_state(
        st.clone(),
        admin_request("PUT", "/api/notifications/smtp", Some(payload)),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let (status, body, _raw) = send_state(
        st.clone(),
        admin_request("GET", "/api/notifications/smtp", None),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["hasPassword"], true);

    // An explicit empty string clears it.
    let payload = r#"{"enabled":true,"host":"1.1.1.1","username":"relay","password":"","from":"naslos@example.com","to":["ops@example.com"],"enabledEvents":["disk_failure"],"minSeverity":"error"}"#;
    let (status, _b, _r) = send_state(
        st.clone(),
        admin_request("PUT", "/api/notifications/smtp", Some(payload)),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let (status, body, _raw) = send_state(
        st.clone(),
        admin_request("GET", "/api/notifications/smtp", None),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["hasPassword"], false);

    let (status, _b, _r) = send_state(
        st.clone(),
        admin_request("DELETE", "/api/notifications/smtp", None),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let (status, body, _raw) =
        send_state(st, admin_request("GET", "/api/notifications/smtp", None)).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["enabled"], false);
    assert_eq!(body["hasPassword"], false);
}

#[tokio::test]
async fn smtp_test_route_requires_enabled_and_guards_at_send_time() {
    let (status, body, _r) =
        send(admin_request("POST", "/api/notifications/smtp/test", None)).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(body["error"], "smtp channel is disabled");

    // A settings file that bypassed save-time validation must still be
    // refused by the send path, without leaking the password or the host.
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("smtp.json");
    std::fs::write(
        &path,
        r#"{"enabled":true,"host":"127.0.0.1","port":587,"tls":"starttls","username":"relay","password":"send-secret","from":"naslos@example.com","to":["ops@example.com"],"enabledEvents":["disk_failure"],"minSeverity":"warning"}"#,
    )
    .unwrap();
    let mut st = AppState::for_test(SECRET);
    st.smtp = Arc::new(naslos_api::smtp::Manager::new(path.to_str().unwrap()));
    let (status, body, raw) = send_state(
        Arc::new(st),
        admin_request("POST", "/api/notifications/smtp/test", None),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_GATEWAY);
    assert!(body["error"].as_str().unwrap().contains("non-routable"));
    assert!(!raw.contains("send-secret"));
    assert!(!raw.contains("127.0.0.1"));
}

#[tokio::test]
async fn syslog_channel_crud_and_test_route() {
    let st = Arc::new(AppState::for_test(SECRET));
    let (status, body, _raw) = send_state(
        st.clone(),
        admin_request("GET", "/api/notifications/syslog", None),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["enabled"], false);
    assert_eq!(body["protocol"], "udp");
    assert_eq!(body["port"], 514);
    assert_eq!(body["facility"], "local0");

    for payload in [
        r#"{"enabled":true,"protocol":"carrier-pigeon","host":"192.168.1.10"}"#,
        r#"{"enabled":true,"protocol":"udp","host":"192.168.1.10","facility":"bogus"}"#,
        r#"{"enabled":true,"protocol":"udp","host":"127.0.0.1"}"#,
    ] {
        let (status, _b, _r) = send_state(
            st.clone(),
            admin_request("PUT", "/api/notifications/syslog", Some(payload)),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{payload}");
    }

    let payload = r#"{"enabled":true,"protocol":"tcp","host":"192.168.1.10","port":514,"facility":"local3","enabledEvents":["zfs_health"],"minSeverity":"warning"}"#;
    let (status, _b, _r) = send_state(
        st.clone(),
        admin_request("PUT", "/api/notifications/syslog", Some(payload)),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let (status, body, _raw) = send_state(
        st.clone(),
        admin_request("GET", "/api/notifications/syslog", None),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["enabled"], true);
    assert_eq!(body["protocol"], "tcp");
    assert_eq!(body["host"], "192.168.1.10");
    assert_eq!(body["facility"], "local3");
    assert_eq!(body["enabledEvents"][0], "zfs_health");

    let (status, _b, _r) = send_state(
        st.clone(),
        admin_request("DELETE", "/api/notifications/syslog", None),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let (status, body, _raw) = send_state(
        st.clone(),
        admin_request("GET", "/api/notifications/syslog", None),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["enabled"], false);

    let (status, body, _r) = send(admin_request(
        "POST",
        "/api/notifications/syslog/test",
        None,
    ))
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(body["error"], "syslog channel is disabled");

    // A bypassed settings file is refused at send time, without the host in
    // the error.
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("syslog.json");
    std::fs::write(
        &path,
        r#"{"enabled":true,"protocol":"udp","host":"127.0.0.1","port":514,"facility":"local0","enabledEvents":["disk_failure"],"minSeverity":"warning"}"#,
    )
    .unwrap();
    let mut st = AppState::for_test(SECRET);
    st.syslog = Arc::new(naslos_api::syslog::Manager::new(path.to_str().unwrap()));
    let (status, body, raw) = send_state(
        Arc::new(st),
        admin_request("POST", "/api/notifications/syslog/test", None),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_GATEWAY);
    assert!(body["error"].as_str().unwrap().contains("non-routable"));
    assert!(!raw.contains("127.0.0.1"));
}

fn admin_json(method: &str, uri: &str, body: &str) -> Request<Body> {
    Request::builder()
        .method(method)
        .uri(uri)
        .header("X-Naslos-Proxy-Secret", SECRET)
        .header("Remote-User", "admin")
        .header("Remote-Groups", "naslos_admins")
        .header("Sec-Fetch-Site", "same-origin")
        .header("Content-Type", "application/json")
        .body(Body::from(body.to_string()))
        .unwrap()
}

#[tokio::test]
async fn storage_schedules_validate_and_round_trip() {
    let st = state();

    // A schedule needs an explicit kind.
    let (status, body, _r) = send_state(
        st.clone(),
        with_peer(
            admin_json(
                "POST",
                "/api/storage/schedules",
                r#"{"target":"tank/data"}"#,
            ),
            [127, 0, 0, 1],
        ),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert!(body["error"].as_str().unwrap_or_default().contains("kind"));

    // A client may not invent a schedule id: ids are server-generated because
    // they become snapshot retention prefixes.
    let invented =
        r#"{"id":"a-b","kind":"snapshot","target":"tank/data","cadence":"daily","runAt":"02:30"}"#;
    let (status, body, _r) = send_state(
        st.clone(),
        with_peer(
            admin_json("POST", "/api/storage/schedules", invented),
            [127, 0, 0, 1],
        ),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert!(body["error"]
        .as_str()
        .unwrap_or_default()
        .contains("unknown schedule id"));

    // Snapshot targets are dataset paths; a bare pool or a traversal is refused.
    for target in ["data", "../tank/data", "tank/data@snap"] {
        let body_json = format!(
            r#"{{"kind":"snapshot","target":"{target}","cadence":"daily","runAt":"02:30"}}"#
        );
        let (status, body, _r) = send_state(
            st.clone(),
            with_peer(
                admin_json("POST", "/api/storage/schedules", &body_json),
                [127, 0, 0, 1],
            ),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{target}");
        assert!(!body["error"].as_str().unwrap_or_default().is_empty());
    }

    // A scrub schedule is daily/weekly and cannot retain snapshots.
    let hourly = r#"{"kind":"scrub","target":"tank","cadence":"hourly"}"#;
    let (status, body, _r) = send_state(
        st.clone(),
        with_peer(
            admin_json("POST", "/api/storage/schedules", hourly),
            [127, 0, 0, 1],
        ),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert!(body["error"]
        .as_str()
        .unwrap_or_default()
        .contains("daily or weekly"));

    let keep =
        r#"{"kind":"scrub","target":"tank","cadence":"weekly","runAt":"Sun 02:30","keep":3}"#;
    let (status, _body, _r) = send_state(
        st.clone(),
        with_peer(
            admin_json("POST", "/api/storage/schedules", keep),
            [127, 0, 0, 1],
        ),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);

    // A valid schedule is created, listed and deleted.
    let valid = r#"{"kind":"snapshot","target":"tank/data","cadence":"daily","runAt":"02:30","keep":7,"recursive":true}"#;
    let (status, body, _r) = send_state(
        st.clone(),
        with_peer(
            admin_json("POST", "/api/storage/schedules", valid),
            [127, 0, 0, 1],
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let id = body["schedule"]["id"]
        .as_str()
        .unwrap_or_default()
        .to_string();
    assert!(!id.is_empty());
    assert!(body["schedule"]["nextRun"].is_string());

    // A second schedule on the same dataset is refused: the shadow-copy name
    // carries no schedule id, so two schedules would collide and fight over
    // retention ownership.
    let duplicate = r#"{"kind":"snapshot","target":"tank/data","cadence":"weekly","runAt":"Sun 03:30","keep":3}"#;
    let (status, body, _r) = send_state(
        st.clone(),
        with_peer(
            admin_json("POST", "/api/storage/schedules", duplicate),
            [127, 0, 0, 1],
        ),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert!(body["error"]
        .as_str()
        .unwrap_or_default()
        .contains("already has snapshot schedule"));

    let (status, body, _r) = send_state(
        st.clone(),
        with_peer(
            get(
                "/api/storage/schedules",
                true,
                Some("admin"),
                Some("naslos_admins"),
            ),
            [127, 0, 0, 1],
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["schedules"].as_array().map(Vec::len), Some(1));

    let (status, _body, _r) = send_state(
        st.clone(),
        with_peer(
            admin_json("DELETE", &format!("/api/storage/schedules?id={id}"), ""),
            [127, 0, 0, 1],
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
}

#[tokio::test]
async fn snapshot_schedules_refuse_recursive_overlap_and_allow_siblings() {
    let st = state();
    let parent = r#"{"kind":"snapshot","target":"tank/data","cadence":"daily","runAt":"02:30","recursive":true}"#;
    let (status, body, _r) = send_state(
        st.clone(),
        with_peer(
            admin_json("POST", "/api/storage/schedules", parent),
            [127, 0, 0, 1],
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");

    // A recursive parent owns the child dataset's snapshot name too, so a
    // child schedule would collide every time both fire.
    let child = r#"{"kind":"snapshot","target":"tank/data/child","cadence":"hourly","runAt":""}"#;
    let (status, body, _r) = send_state(
        st.clone(),
        with_peer(
            admin_json("POST", "/api/storage/schedules", child),
            [127, 0, 0, 1],
        ),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    assert!(body["error"]
        .as_str()
        .unwrap_or_default()
        .contains("already has snapshot schedule"));

    // The reverse order is refused too: a recursive parent cannot be created
    // over an existing child schedule.
    let st2 = state();
    let child_first =
        r#"{"kind":"snapshot","target":"tank/data/child","cadence":"daily","runAt":"02:30"}"#;
    let (status, body, _r) = send_state(
        st2.clone(),
        with_peer(
            admin_json("POST", "/api/storage/schedules", child_first),
            [127, 0, 0, 1],
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let parent_second = r#"{"kind":"snapshot","target":"tank/data","cadence":"daily","runAt":"02:30","recursive":true}"#;
    let (status, body, _r) = send_state(
        st2,
        with_peer(
            admin_json("POST", "/api/storage/schedules", parent_second),
            [127, 0, 0, 1],
        ),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");

    // Siblings and non-recursive parent/child pairs do not share a snapshot
    // name and stay allowed.
    let sibling = r#"{"kind":"snapshot","target":"tank/other","cadence":"daily","runAt":"02:30"}"#;
    let (status, body, _r) = send_state(
        st.clone(),
        with_peer(
            admin_json("POST", "/api/storage/schedules", sibling),
            [127, 0, 0, 1],
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");

    let plain_parent =
        r#"{"kind":"snapshot","target":"tank/plain","cadence":"daily","runAt":"02:30"}"#;
    let (status, body, _r) = send_state(
        st.clone(),
        with_peer(
            admin_json("POST", "/api/storage/schedules", plain_parent),
            [127, 0, 0, 1],
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let plain_child =
        r#"{"kind":"snapshot","target":"tank/plain/child","cadence":"daily","runAt":"02:30"}"#;
    let (status, body, _r) = send_state(
        st,
        with_peer(
            admin_json("POST", "/api/storage/schedules", plain_child),
            [127, 0, 0, 1],
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
}

#[tokio::test]
async fn legacy_duplicate_schedules_can_be_updated_disabled_or_moved() {
    let st = state();
    for (id, target) in [("aaa", "tank/data"), ("bbb", "tank/data")] {
        st.storage_schedules
            .put(naslos_api::server::storage_schedules::StorageSchedule {
                id: id.into(),
                kind: naslos_api::server::storage_schedules::ScheduleKind::Snapshot,
                target: target.into(),
                cadence: naslos_api::schedule::Cadence::Daily,
                run_at: "02:30".into(),
                keep: 7,
                enabled: true,
                ..Default::default()
            })
            .unwrap();
    }

    // Editing one of the two legacy entries in place must not be blocked by the
    // duplicate (0.6.0 allowed it before the naming change).
    let update_aaa = r#"{"id":"aaa","kind":"snapshot","target":"tank/data","cadence":"daily","runAt":"02:30","keep":9,"enabled":true}"#;
    let (status, body, _r) = send_state(
        st.clone(),
        with_peer(
            admin_json("POST", "/api/storage/schedules", update_aaa),
            [127, 0, 0, 1],
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["schedule"]["keep"], 9);

    // It can also be disabled, which is the escape hatch for the colliding pair.
    let disable_bbb = r#"{"id":"bbb","kind":"snapshot","target":"tank/data","cadence":"daily","runAt":"02:30","keep":7,"enabled":false}"#;
    let (status, body, _r) = send_state(
        st.clone(),
        with_peer(
            admin_json("POST", "/api/storage/schedules", disable_bbb),
            [127, 0, 0, 1],
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["schedule"]["enabled"], false);

    // The UI omits `enabled` when it edits an existing schedule. That must
    // preserve the disabled state instead of silently re-enabling it.
    let edit_without_enabled = r#"{"id":"bbb","kind":"snapshot","target":"tank/data","cadence":"daily","runAt":"02:30","keep":8}"#;
    let (status, body, _r) = send_state(
        st.clone(),
        with_peer(
            admin_json("POST", "/api/storage/schedules", edit_without_enabled),
            [127, 0, 0, 1],
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["schedule"]["enabled"], false);
    assert_eq!(body["schedule"]["keep"], 8);

    // Re-enabling it while the first still covers the dataset is refused.
    let enable_bbb = r#"{"id":"bbb","kind":"snapshot","target":"tank/data","cadence":"daily","runAt":"02:30","keep":7,"enabled":true}"#;
    let (status, body, _r) = send_state(
        st.clone(),
        with_peer(
            admin_json("POST", "/api/storage/schedules", enable_bbb),
            [127, 0, 0, 1],
        ),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    assert!(body["error"]
        .as_str()
        .unwrap_or_default()
        .contains("already has snapshot schedule"));

    // Moving it to an uncovered dataset is allowed and keeps it enabled.
    let move_bbb = r#"{"id":"bbb","kind":"snapshot","target":"tank/other","cadence":"daily","runAt":"02:30","keep":7,"enabled":true}"#;
    let (status, body, _r) = send_state(
        st,
        with_peer(
            admin_json("POST", "/api/storage/schedules", move_bbb),
            [127, 0, 0, 1],
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["schedule"]["target"], "tank/other");
    assert_eq!(body["schedule"]["enabled"], true);
}

#[tokio::test]
async fn manual_scrub_validates_and_needs_the_agent() {
    let st = state();
    let (status, _body, _r) = send_state(
        st.clone(),
        with_peer(
            admin_json("POST", "/api/volumes/zfs/bad-name!/scrub", ""),
            [127, 0, 0, 1],
        ),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);

    // No agent client in the test process: the route fails closed rather than
    // pretending a scrub started.
    let (status, body, _r) = send_state(
        st,
        with_peer(
            admin_json("POST", "/api/volumes/zfs/tank/scrub", ""),
            [127, 0, 0, 1],
        ),
    )
    .await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
    assert!(body["error"].as_str().unwrap_or_default().contains("agent"));
}

#[tokio::test]
async fn config_export_requires_an_admin_and_emits_the_versioned_shape() {
    // No proxy secret and no identity: fail closed.
    let (status, _b, _r) = send(get("/api/system/config/export", false, None, None)).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);

    // A plain authenticated user is not an owner.
    let (status, _b, _r) = send(get(
        "/api/system/config/export",
        true,
        Some("viewer"),
        Some("naslos_users"),
    ))
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN);

    let mut st = AppState::for_test(SECRET);
    {
        let mut shares = st.shares.lock().unwrap();
        shares
            .create(&naslos_api::shares::CreateShareRequest {
                name: "media".into(),
                path: "/var/mnt/tank/media".into(),
                protocol: naslos_api::shares::Protocol::Smb,
                description: "Media".into(),
                browseable: Some(true),
                enabled: Some(true),
                ..Default::default()
            })
            .unwrap();
    }
    st.storage_schedules
        .put(naslos_api::server::storage_schedules::StorageSchedule {
            id: "snap-1".into(),
            kind: naslos_api::server::storage_schedules::ScheduleKind::Snapshot,
            target: "tank/media".into(),
            cadence: naslos_api::schedule::Cadence::Daily,
            run_at: "02:30".into(),
            keep: 3,
            last_error: "CANARY-SECRET-MUST-NOT-EXPORT".into(),
            ..Default::default()
        })
        .unwrap();
    st.buddy_schedules
        .put(naslos_api::server::buddy_schedules::ScheduleEntry {
            id: "buddy-1".into(),
            dataset: "tank/media".into(),
            source: "tank/media".into(),
            receiver: "peer-a".into(),
            receiver_results: std::collections::HashMap::from([(
                "peer-a".into(),
                "CANARY-SECRET-MUST-NOT-EXPORT".into(),
            )]),
            cadence: naslos_api::schedule::Cadence::Weekly,
            run_at: "Sun 03:00".into(),
            prune_keep: 5,
            enabled: true,
            ..Default::default()
        })
        .unwrap();
    st.domains
        .upsert(naslos_api::certs::Domain {
            base_domain: "example.test".into(),
            dns_provider: "cloudflare".into(),
            credentials_secret: "CANARY-SECRET-MUST-NOT-EXPORT".into(),
            provider_config: std::collections::HashMap::from([(
                "zone".into(),
                "example.test".into(),
            )]),
            acme_email: "ops@example.test".into(),
            ..Default::default()
        })
        .unwrap();
    st.datasets_registry
        .add(naslos_api::datasets::ManagedDataset {
            name: "media".into(),
            host_path: "/var/mnt/tank/media".into(),
            shared: false,
            warning_acknowledged: false,
            created_at: None,
            attached_to: Vec::new(),
        })
        .unwrap();

    // A catalog app with a secret-marked value, so the route exercises the
    // values redaction (not only the empty-apps case).
    let root = std::env::temp_dir().join(format!(
        "naslos-config-export-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    std::fs::create_dir_all(root.join("apps/demo")).unwrap();
    std::fs::write(
        root.join("apps/demo/naslos-app.yaml"),
        "name: demo\ndescription: Demo\nschema:\n  type: object\n  properties:\n    adminPassword:\n      type: string\n      format: password\n",
    )
    .unwrap();
    let catalog = Arc::new(naslos_api::catalog::Catalog::load(&[
        naslos_api::catalog::SourceRef {
            name: "test".into(),
            display_name: "Test".into(),
            channel: "stable".into(),
            dir: root.to_string_lossy().into_owned(),
            official: true,
        },
    ]));
    st.catalog.store(catalog.clone());

    let apps_path = root.join("apps.json");
    let record = naslos_api::apps::Record {
        name: "demo".into(),
        values: serde_json::json!({
            "adminPassword": "CANARY-SECRET-MUST-NOT-EXPORT",
            "replicas": 2
        })
        .as_object()
        .unwrap()
        .clone(),
        ..Default::default()
    };
    std::fs::write(&apps_path, serde_json::to_vec(&vec![record]).unwrap()).unwrap();
    let catalog_provider = catalog.clone();
    let app_manager = naslos_api::apps::Manager::new(naslos_api::apps::Config {
        store_path: apps_path.to_string_lossy().into_owned(),
        helm: Arc::new(naslos_api::helm::Client::new("naslos-apps")),
        helm_privileged: None,
        privileged_namespace: "naslos-apps-priv".into(),
        charts: Arc::new(naslos_api::chartsrepo::Manager::new(
            Arc::new(naslos_api::chartsrepo::Store::new("")),
            "",
            std::time::Duration::ZERO,
            None,
            Arc::new(NoopGit),
        )),
        catalog: Arc::new(move || Some(catalog_provider.clone())),
        router: None,
        discoverer: None,
        base_domain: String::new(),
        sso_domains: None,
        namespace_pool: Vec::new(),
        privileged_namespace_pool: Vec::new(),
        namespace_pool_limit: None,
        pool_settings_path: String::new(),
        kube: None,
        datasets: None,
        pool_provisioner_image: String::new(),
        app_dns: None,
        remote_exposure: None,
        agent: None,
    })
    .unwrap();
    st.app_manager = Some(Arc::new(app_manager));

    // A DDNS entry whose legacy config still holds an OVH key that the schema
    // now marks secret, plus a safe field that must survive.
    let ddns = naslos_api::ddns::Manager::new(naslos_api::ddns::Options {
        registry: st.providers.clone(),
        store_path: String::new(),
        keys_namespace: "naslos-keys".into(),
        apps_namespace: "naslos-apps".into(),
        kube: None,
        ip_sources: Vec::new(),
        ipv6_sources: Vec::new(),
        interval: std::time::Duration::ZERO,
        cooldown: std::time::Duration::ZERO,
    });
    ddns.store()
        .put(naslos_api::ddns::Entry {
            id: "ddns-1".into(),
            provider: "ovh".into(),
            zone: "example.test".into(),
            record: "home".into(),
            record_type: "A".into(),
            provider_config: std::collections::HashMap::from([
                ("endpoint".into(), "ovh-eu".into()),
                ("mode".into(), "api".into()),
                (
                    "applicationKey".into(),
                    "CANARY-SECRET-MUST-NOT-EXPORT".into(),
                ),
            ]),
            ..Default::default()
        })
        .unwrap();
    st.ddns = Some(Arc::new(ddns));
    let st = Arc::new(st);

    let req = with_peer(
        get(
            "/api/system/config/export",
            true,
            Some("admin"),
            Some("naslos_admins"),
        ),
        [127, 0, 0, 1],
    );
    let resp = build_router(st).oneshot(req).await.unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    assert_eq!(
        resp.headers()
            .get(axum::http::header::CONTENT_TYPE)
            .and_then(|v| v.to_str().ok()),
        Some("application/json")
    );
    assert_eq!(
        resp.headers()
            .get(axum::http::header::CACHE_CONTROL)
            .and_then(|v| v.to_str().ok()),
        Some("no-store")
    );
    let disposition = resp
        .headers()
        .get(axum::http::header::CONTENT_DISPOSITION)
        .and_then(|v| v.to_str().ok())
        .unwrap_or_default()
        .to_string();
    assert!(
        disposition.starts_with("attachment; filename=\"naslos-config-export-"),
        "{disposition}"
    );

    let bytes = resp.into_body().collect().await.unwrap().to_bytes();
    let body: Value = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(body["kind"], "naslos-config-export");
    assert_eq!(body["schemaVersion"], 1);
    assert!(body["generatedAt"]
        .as_str()
        .unwrap_or_default()
        .ends_with('Z'));

    assert_eq!(body["shares"][0]["name"], "media");
    assert_eq!(body["shares"][0]["protocol"], "smb");
    assert_eq!(body["storageSchedules"][0]["kind"], "snapshot");
    assert_eq!(body["storageSchedules"][0]["target"], "tank/media");
    assert_eq!(
        body["buddySchedules"][0]["receivers"],
        serde_json::json!(["peer-a"])
    );
    assert_eq!(body["domains"][0]["baseDomain"], "example.test");
    assert!(body["domains"][0].get("credentialsSecret").is_none());
    assert_eq!(
        body["ddnsEntries"][0]["providerConfig"],
        serde_json::json!({"endpoint": "ovh-eu", "mode": "api"})
    );
    assert_eq!(body["apps"][0]["name"], "demo");
    assert_eq!(body["apps"][0]["values"]["replicas"], 2);
    assert!(
        body["apps"][0]["values"].get("adminPassword").is_none(),
        "the catalog-marked secret must be redacted: {}",
        body["apps"][0]
    );
    assert_eq!(
        body["apps"][0]["redactedKeys"],
        serde_json::json!(["adminPassword"])
    );
    assert_eq!(body["datasetRegistry"][0]["name"], "media");
    // FR-ENC-10: the export MUST NOT claim it is a full restore.
    assert_eq!(body["fullRestore"], false, "{body}");
    assert!(
        body["backupGaps"]
            .as_array()
            .is_some_and(|gaps| gaps.iter().any(|g| g
                .as_str()
                .unwrap_or_default()
                .contains("encrypted dataset keys"))),
        "the export must name the dataset-key backup gap: {}",
        body["backupGaps"]
    );

    let raw = String::from_utf8_lossy(&bytes);
    assert!(!raw.contains("CANARY-SECRET-MUST-NOT-EXPORT"), "{raw}");
    assert!(!raw.contains("credentialsSecret"), "{raw}");
    assert!(!raw.contains("receiverResults"), "{raw}");
}

fn import_document() -> Value {
    serde_json::json!({
        "kind": "naslos-config-export",
        "schemaVersion": 1,
        "generatedAt": "2026-11-22T00:00:00Z",
        "naslosVersion": "0.6.0",
        "baseDomain": "",
        "shares": [],
        "storageSchedules": [],
        "buddySchedules": [],
        "domains": [],
        "ddnsEntries": [],
        "apps": [],
        "datasetRegistry": [],
        "fullRestore": false,
        "backupGaps": []
    })
}

fn import_share(name: &str, path: &str) -> Value {
    serde_json::json!({
        "name": name,
        "path": path,
        "protocol": "smb",
        "description": "",
        "readOnly": false,
        "browseable": true,
        "allowedHosts": [],
        "validUsers": [],
        "validGroups": [],
        "timeMachine": false,
        "noRootSquash": false,
        "enabled": true
    })
}

fn json_request(
    method: &str,
    uri: &str,
    body: &str,
    secret: bool,
    user: &str,
    groups: &str,
) -> Request<Body> {
    let mut builder = Request::builder()
        .method(method)
        .uri(uri)
        .header("Sec-Fetch-Site", "same-origin")
        .header("Content-Type", "application/json");
    if secret {
        builder = builder.header("X-Naslos-Proxy-Secret", SECRET);
    }
    if !user.is_empty() {
        builder = builder.header("Remote-User", user);
    }
    if !groups.is_empty() {
        builder = builder.header("Remote-Groups", groups);
    }
    builder.body(Body::from(body.to_string())).unwrap()
}

fn test_ddns_manager(state: &AppState) -> naslos_api::ddns::Manager {
    naslos_api::ddns::Manager::new(naslos_api::ddns::Options {
        registry: state.providers.clone(),
        store_path: String::new(),
        keys_namespace: "naslos-keys".into(),
        apps_namespace: "naslos-apps".into(),
        kube: None,
        ip_sources: Vec::new(),
        ipv6_sources: Vec::new(),
        interval: std::time::Duration::ZERO,
        cooldown: std::time::Duration::ZERO,
    })
}

#[tokio::test]
async fn config_import_requires_an_admin_and_defaults_to_dry_run() {
    let mut document = import_document();
    document["shares"] = serde_json::json!([import_share("media", "/var/mnt/tank/media")]);
    let body = serde_json::to_string(&document).unwrap();

    let (status, _b, _r) = send(with_peer(
        json_request("POST", "/api/system/config/import", &body, false, "", ""),
        [127, 0, 0, 1],
    ))
    .await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);

    let (status, _b, _r) = send(with_peer(
        json_request(
            "POST",
            "/api/system/config/import",
            &body,
            true,
            "viewer",
            "naslos_users",
        ),
        [127, 0, 0, 1],
    ))
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN);

    let target = state();
    let (status, report, _r) = send_state(
        target.clone(),
        with_peer(
            json_request(
                "POST",
                "/api/system/config/import",
                &body,
                true,
                "admin",
                "naslos_admins",
            ),
            [127, 0, 0, 1],
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(report["kind"], "naslos-config-import");
    assert_eq!(report["dryRun"], true);
    assert_eq!(report["applied"], false);
    assert_eq!(report["sections"]["shares"]["created"][0]["entry"], "media");
    assert!(target.shares.lock().unwrap().get("media").is_err());

    let (status, _b, _r) = send_state(
        target.clone(),
        with_peer(
            json_request(
                "POST",
                "/api/system/config/import?apply=true",
                &body,
                true,
                "admin",
                "naslos_admins",
            ),
            [127, 0, 0, 1],
        ),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);

    let (status, report, _r) = send_state(
        target.clone(),
        with_peer(
            json_request(
                "POST",
                "/api/system/config/import?apply=true&confirm=apply",
                &body,
                true,
                "admin",
                "naslos_admins",
            ),
            [127, 0, 0, 1],
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(report["dryRun"], false);
    assert_eq!(report["applied"], true);
    assert!(target.shares.lock().unwrap().get("media").is_ok());

    let (status, report, _r) = send_state(
        target,
        with_peer(
            json_request(
                "POST",
                "/api/system/config/import?apply=true&confirm=apply",
                &body,
                true,
                "admin",
                "naslos_admins",
            ),
            [127, 0, 0, 1],
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(report["sections"]["shares"]["unchanged"][0], "media");
    assert!(report["sections"]["shares"]["created"]
        .as_array()
        .unwrap()
        .is_empty());
}

#[tokio::test]
async fn config_import_round_trips_an_export_through_the_http_routes() {
    let mut source = AppState::for_test(SECRET);
    source.ddns = Some(Arc::new(test_ddns_manager(&source)));
    source
        .shares
        .lock()
        .unwrap()
        .create(&naslos_api::shares::CreateShareRequest {
            name: "media".into(),
            path: "/var/mnt/tank/media".into(),
            protocol: naslos_api::shares::Protocol::Smb,
            description: "Media".into(),
            enabled: Some(true),
            ..Default::default()
        })
        .unwrap();
    source
        .storage_schedules
        .put(naslos_api::server::storage_schedules::StorageSchedule {
            id: "snap-source".into(),
            kind: naslos_api::server::storage_schedules::ScheduleKind::Snapshot,
            target: "tank/media".into(),
            cadence: naslos_api::schedule::Cadence::Daily,
            run_at: "02:30".into(),
            keep: 3,
            recursive: true,
            enabled: true,
            ..Default::default()
        })
        .unwrap();
    source
        .domains
        .upsert(naslos_api::certs::Domain {
            base_domain: "example.test".into(),
            dns_provider: "cloudflare".into(),
            credentials_secret: "must-not-export".into(),
            provider_config: std::collections::HashMap::from([("proxied".into(), "false".into())]),
            acme_email: "ops@example.test".into(),
            ..Default::default()
        })
        .unwrap();
    source
        .ddns
        .as_ref()
        .unwrap()
        .store()
        .put(naslos_api::ddns::Entry {
            id: "ddns-source".into(),
            provider: "cloudflare".into(),
            zone: "example.test".into(),
            record: "home".into(),
            record_type: "A".into(),
            ttl: 300,
            enabled: true,
            provider_config: std::collections::HashMap::from([("proxied".into(), "false".into())]),
            ..Default::default()
        })
        .unwrap();
    source
        .datasets_registry
        .add(naslos_api::datasets::ManagedDataset {
            name: "media".into(),
            host_path: "/var/mnt/tank/media".into(),
            shared: false,
            warning_acknowledged: false,
            created_at: None,
            attached_to: Vec::new(),
        })
        .unwrap();

    let (status, exported, raw) = send_state(
        Arc::new(source),
        with_peer(
            get(
                "/api/system/config/export",
                true,
                Some("admin"),
                Some("naslos_admins"),
            ),
            [127, 0, 0, 1],
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{raw}");
    assert_eq!(exported["kind"], "naslos-config-export");

    let mut target = AppState::for_test(SECRET);
    target.ddns = Some(Arc::new(test_ddns_manager(&target)));
    let target = Arc::new(target);
    let body = serde_json::to_string(&exported).unwrap();
    let (status, report, raw) = send_state(
        target.clone(),
        with_peer(
            json_request(
                "POST",
                "/api/system/config/import?apply=true&confirm=apply",
                &body,
                true,
                "admin",
                "naslos_admins",
            ),
            [127, 0, 0, 1],
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{raw}");
    assert_eq!(report["totals"]["failed"], 0);

    let (status, reexported, raw) = send_state(
        target,
        with_peer(
            get(
                "/api/system/config/export",
                true,
                Some("admin"),
                Some("naslos_admins"),
            ),
            [127, 0, 0, 1],
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{raw}");
    assert_eq!(reexported["shares"][0]["name"], "media");
    assert_eq!(reexported["shares"][0]["path"], "/var/mnt/tank/media");
    assert_eq!(reexported["storageSchedules"][0]["target"], "tank/media");
    assert_eq!(reexported["datasetRegistry"][0]["name"], "media");
    assert_eq!(reexported["domains"][0]["baseDomain"], "example.test");
    assert!(reexported["domains"][0].get("credentialsSecret").is_none());
    assert_eq!(reexported["ddnsEntries"][0]["provider"], "cloudflare");
}

#[tokio::test]
async fn config_import_refuses_newer_schemas_unknown_fields_and_credentials() {
    let target = state();

    let mut newer = import_document();
    newer["schemaVersion"] = serde_json::json!(2);
    let body = serde_json::to_string(&newer).unwrap();
    let (status, response, _r) = send_state(
        target.clone(),
        with_peer(
            json_request(
                "POST",
                "/api/system/config/import",
                &body,
                true,
                "admin",
                "naslos_admins",
            ),
            [127, 0, 0, 1],
        ),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert!(response["error"]
        .as_str()
        .unwrap_or_default()
        .contains("newer"));

    let mut unknown = import_document();
    unknown["unexpected"] = serde_json::json!(true);
    let body = serde_json::to_string(&unknown).unwrap();
    let (status, _response, _r) = send_state(
        target.clone(),
        with_peer(
            json_request(
                "POST",
                "/api/system/config/import",
                &body,
                true,
                "admin",
                "naslos_admins",
            ),
            [127, 0, 0, 1],
        ),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);

    let mut credential = import_document();
    credential["apps"] = serde_json::json!([{
        "name": "demo",
        "source": "official",
        "channel": "stable",
        "chartVersion": "1.0.0",
        "baseDomain": "",
        "exposure": {
            "subdomain": "",
            "tls": false,
            "auth": false,
            "localOnly": false,
            "protectedPaths": [],
            "internet": true,
            "service": "",
            "port": 0,
            "scheme": ""
        },
        "datasets": [],
        "privileged": false,
        "env": [],
        "values": {"adminPassword": "must-not-pass"},
        "redactedKeys": [],
        "valuesOmitted": false
    }]);
    let body = serde_json::to_string(&credential).unwrap();
    let (status, response, raw) = send_state(
        target,
        with_peer(
            json_request(
                "POST",
                "/api/system/config/import",
                &body,
                true,
                "admin",
                "naslos_admins",
            ),
            [127, 0, 0, 1],
        ),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert!(response["details"].to_string().contains("adminPassword"));
    assert!(!raw.contains("must-not-pass"), "{raw}");
}

#[tokio::test]
async fn alert_policy_round_trips_and_rejects_bad_thresholds() {
    let st = state();
    let get_policy = |path: &str| get(path, true, Some("admin"), Some("naslos_admins"));

    // The defaults are the documented 80/90/95 ladder.
    let (status, body, _r) = send_state(st.clone(), get_policy("/api/notifications/policy")).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["category"], "alerts");
    assert_eq!(body["poolWarningPercent"], 80);
    assert_eq!(body["poolCriticalPercent"], 90);
    assert_eq!(body["poolEmergencyPercent"], 95);
    assert_eq!(body["quotaPercent"], 90);

    // A valid save is accepted and reflected.
    let mut req = Request::builder()
        .method("PUT")
        .uri("/api/notifications/policy")
        .header("X-Naslos-Proxy-Secret", SECRET)
        .header("Remote-User", "admin")
        .header("Remote-Groups", "naslos_admins")
        .header("Content-Type", "application/json")
        .body(Body::from(
            serde_json::json!({
                "poolWarningPercent": 70,
                "poolCriticalPercent": 85,
                "poolEmergencyPercent": 92,
                "quotaPercent": 88,
                "rearmMarginPercent": 4
            })
            .to_string(),
        ))
        .unwrap();
    req.extensions_mut()
        .insert(ConnectInfo(SocketAddr::from(([127, 0, 0, 1], 40000))));
    let (status, body, _r) = send_state(st.clone(), req).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let (_, body, _r) = send_state(st.clone(), get_policy("/api/notifications/policy")).await;
    assert_eq!(body["poolWarningPercent"], 70);
    assert_eq!(body["quotaPercent"], 88);

    // Non-ascending thresholds are a client error and do not persist.
    let mut req = Request::builder()
        .method("PUT")
        .uri("/api/notifications/policy")
        .header("X-Naslos-Proxy-Secret", SECRET)
        .header("Remote-User", "admin")
        .header("Remote-Groups", "naslos_admins")
        .header("Content-Type", "application/json")
        .body(Body::from(
            serde_json::json!({ "poolWarningPercent": 95, "poolEmergencyPercent": 90 }).to_string(),
        ))
        .unwrap();
    req.extensions_mut()
        .insert(ConnectInfo(SocketAddr::from(([127, 0, 0, 1], 40000))));
    let (status, body, _r) = send_state(st.clone(), req).await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    let (_, body, _r) = send_state(st, get_policy("/api/notifications/policy")).await;
    assert_eq!(
        body["poolWarningPercent"], 70,
        "the bad save must not persist"
    );
}

fn policy_put(body: &str) -> Request<Body> {
    let mut req = Request::builder()
        .method("PUT")
        .uri("/api/notifications/policy")
        .header("X-Naslos-Proxy-Secret", SECRET)
        .header("Remote-User", "admin")
        .header("Remote-Groups", "naslos_admins")
        .header("Content-Type", "application/json")
        .body(Body::from(body.to_string()))
        .unwrap();
    req.extensions_mut()
        .insert(ConnectInfo(SocketAddr::from(([127, 0, 0, 1], 40000))));
    req
}

#[tokio::test]
async fn alert_policy_rejects_null_and_maps_store_failures_to_500() {
    // An explicit `null` for a required threshold is a client error, not a
    // silent "keep the stored value".
    let st = state();
    let (status, body, _r) = send_state(st.clone(), policy_put(r#"{"quotaPercent":null}"#)).await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");

    // A margin at/above the lowest threshold/quota is refused (a latch could
    // never re-arm).
    let (status, body, _r) = send_state(
        st.clone(),
        policy_put(
            r#"{"poolWarningPercent":1,"poolCriticalPercent":2,"poolEmergencyPercent":3,"quotaPercent":90,"rearmMarginPercent":5}"#,
        ),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");

    // A store/IO failure after a valid payload is a server error, not a 400.
    let dir = tempfile::tempdir().unwrap();
    let blocked = dir.path().join("blocked");
    std::fs::write(&blocked, b"not a directory").unwrap();
    let path = blocked.join("alert-policy.json");
    let mut io_state = AppState::for_test(SECRET);
    io_state.alert_policy = Arc::new(naslos_api::alert_policy::Store::new(path.to_str().unwrap()));
    let (status, body, _r) = send_state(
        Arc::new(io_state),
        policy_put(
            r#"{"poolWarningPercent":70,"poolCriticalPercent":85,"poolEmergencyPercent":92,"quotaPercent":88,"rearmMarginPercent":4}"#,
        ),
    )
    .await;
    assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR, "{body}");
}
