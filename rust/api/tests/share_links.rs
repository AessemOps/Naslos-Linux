//! Share-link end-to-end API/listener tests (FR-LINK).

use axum::body::Body;
use axum::extract::{ConnectInfo, Query, State};
use axum::http::{header, HeaderMap, HeaderValue, Request, StatusCode};
use axum::response::Response;
use axum::routing::{get, post};
use axum::{Json, Router};
use naslos_api::auth::PROXY_SECRET_HEADER;
use naslos_api::node_settings::ShareLinksSettings;
use naslos_api::server::build_router;
use naslos_api::server::share_links::build_share_router;
use naslos_api::state::AppState;
use serde_json::{json, Value};
use std::collections::{HashMap, HashSet};
use std::net::SocketAddr;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use tower::ServiceExt;

#[derive(Clone, Default)]
struct AgentState {
    locked: Arc<AtomicBool>,
}

#[derive(Clone, Default)]
struct BrokerState {
    replaced: Arc<AtomicBool>,
    disabled_users: Arc<Mutex<HashSet<String>>>,
    denied_paths: Arc<Mutex<HashSet<String>>>,
    stat_calls: Arc<Mutex<Vec<Value>>>,
    download_calls: Arc<Mutex<Vec<Value>>>,
    delay_ms: Arc<AtomicU64>,
}

async fn spawn_router(router: Router) -> String {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        let _ = axum::serve(listener, router).await;
    });
    format!("http://{addr}")
}

async fn mock_agent(state: AgentState) -> String {
    let router = Router::new()
        .route(
            "/api/v1/datasets",
            get(|State(state): State<AgentState>| async move {
                let locked = state.locked.load(Ordering::SeqCst);
                Json(json!([
                    {
                        "name": "tank/data",
                        "guid": "g-1",
                        "mountpoint": "/var/mnt/tank/data",
                        "mounted": true,
                        "encryption": "off",
                        "keystatus": if locked { "unavailable" } else { "none" }
                    },
                    {
                        "name": "tank/other",
                        "guid": "g-2",
                        "mountpoint": "/var/mnt/tank/other",
                        "mounted": true,
                        "encryption": "off",
                        "keystatus": "none"
                    }
                ]))
            }),
        )
        .with_state(state);
    spawn_router(router).await
}

async fn mock_broker(state: BrokerState) -> String {
    let router = Router::new()
        .route(
            "/api/v1/files/stat",
            post(
                |State(state): State<BrokerState>, Json(body): Json<Value>| async move {
                    state.stat_calls.lock().unwrap().push(body.clone());
                    let uid = body["uid"].as_str().unwrap_or("");
                    let path = body["path"].as_str().unwrap_or("");
                    if state.disabled_users.lock().unwrap().contains(uid) {
                        return (
                            StatusCode::FORBIDDEN,
                            Json(json!({"error":"account is disabled"})),
                        );
                    }
                    if state.denied_paths.lock().unwrap().contains(path) {
                        return (
                            StatusCode::FORBIDDEN,
                            Json(json!({"error":"permission denied"})),
                        );
                    }
                    let (name, kind, inode) = match path {
                        "folder" => ("folder", "dir", 43u64),
                        "replaced.txt" => (
                            "replaced.txt",
                            "file",
                            if state.replaced.load(Ordering::SeqCst) {
                                51
                            } else {
                                50
                            },
                        ),
                        "" => ("data", "dir", 40),
                        other => (other.rsplit('/').next().unwrap_or(other), "file", 42),
                    };
                    (
                        StatusCode::OK,
                        Json(json!({
                            "name": name,
                            "path": path,
                            "kind": kind,
                            "size": 5,
                            "mtime": "2026-01-01T00:00:00Z",
                            "device": 7,
                            "inode": inode
                        })),
                    )
                },
            ),
        )
        .route(
            "/api/v1/files/download",
            get(
                |State(state): State<BrokerState>,
                 Query(query): Query<HashMap<String, String>>,
                 headers: HeaderMap| async move {
                    let range = headers
                        .get(header::RANGE)
                        .and_then(|v| v.to_str().ok())
                        .map(str::to_string);
                    state.download_calls.lock().unwrap().push(json!({
                        "query": query,
                        "range": range,
                    }));
                    if headers
                        .get(header::IF_NONE_MATCH)
                        .and_then(|v| v.to_str().ok())
                        == Some("\"304\"")
                    {
                        let mut resp = Response::new(Body::empty());
                        *resp.status_mut() = StatusCode::NOT_MODIFIED;
                        resp.headers_mut()
                            .insert(header::CONTENT_LENGTH, HeaderValue::from_static("123"));
                        resp.headers_mut()
                            .insert(header::ETAG, HeaderValue::from_static("\"e1\""));
                        return resp.into_response();
                    }
                    let delay = state.delay_ms.load(Ordering::SeqCst);
                    if delay > 0 {
                        tokio::time::sleep(std::time::Duration::from_millis(delay)).await;
                    }
                    if query.get("path").map(String::as_str) == Some("replaced.txt")
                        && state.replaced.load(Ordering::SeqCst)
                        && query
                            .get("expectedInode")
                            .and_then(|v| v.parse::<u64>().ok())
                            != Some(51)
                    {
                        return (
                            StatusCode::NOT_FOUND,
                            Json(json!({"error":"entry no longer matches the shared link"})),
                        )
                            .into_response();
                    }
                    let (status, body, content_range) = if let Some(raw) = range.as_deref() {
                        let spec = raw.strip_prefix("bytes=").unwrap_or("");
                        let (start_s, end_s) = spec.split_once('-').unwrap_or((spec, ""));
                        let start = start_s.trim().parse::<usize>().unwrap_or(0).min(5);
                        let end = end_s
                            .trim()
                            .parse::<usize>()
                            .ok()
                            .map(|v| v.min(4))
                            .unwrap_or(4);
                        if start > end || start >= 5 {
                            (StatusCode::RANGE_NOT_SATISFIABLE, String::new(), None)
                        } else {
                            (
                                StatusCode::PARTIAL_CONTENT,
                                "hello"[start..=end].to_string(),
                                Some(format!("bytes {start}-{end}/5")),
                            )
                        }
                    } else {
                        (StatusCode::OK, "hello".to_string(), None)
                    };
                    let content_length = if status == StatusCode::RANGE_NOT_SATISFIABLE {
                        "123".to_string()
                    } else {
                        body.len().to_string()
                    };
                    let mut resp = Response::new(Body::from(body));
                    *resp.status_mut() = status;
                    resp.headers_mut().insert(
                        header::CONTENT_TYPE,
                        HeaderValue::from_static("application/octet-stream"),
                    );
                    resp.headers_mut().insert(
                        header::CONTENT_LENGTH,
                        HeaderValue::from_str(&content_length).unwrap(),
                    );
                    resp.headers_mut()
                        .insert(header::ETAG, HeaderValue::from_static("\"e1\""));
                    resp.headers_mut()
                        .insert(header::ACCEPT_RANGES, HeaderValue::from_static("bytes"));
                    resp.headers_mut().insert(
                        header::CONTENT_DISPOSITION,
                        HeaderValue::from_static("attachment; filename=\"file.txt\""),
                    );
                    if let Some(cr) = content_range {
                        resp.headers_mut()
                            .insert(header::CONTENT_RANGE, HeaderValue::from_str(&cr).unwrap());
                    }
                    resp
                },
            ),
        )
        .with_state(state);
    spawn_router(router).await
}

use axum::response::IntoResponse;

fn signed_as(
    method: &str,
    uri: &str,
    user: &str,
    groups: &str,
    content_type: Option<&str>,
    body: &str,
) -> Request<Body> {
    let mut builder = Request::builder()
        .method(method)
        .uri(uri)
        .extension(ConnectInfo(SocketAddr::from(([127, 0, 0, 1], 5555u16))))
        .header(PROXY_SECRET_HEADER, "test-secret")
        .header("Remote-User", user)
        .header("Remote-Groups", groups)
        .header("host", "nas.test");
    if let Some(ct) = content_type {
        builder = builder.header("content-type", ct);
    }
    builder.body(Body::from(body.to_string())).unwrap()
}

fn share_request(method: &str, uri: &str, headers: &[(&str, &str)], body: &str) -> Request<Body> {
    let mut builder = Request::builder()
        .method(method)
        .uri(uri)
        .extension(ConnectInfo(SocketAddr::from(([127, 0, 0, 1], 6666u16))));
    if !headers
        .iter()
        .any(|(name, _)| name.eq_ignore_ascii_case("x-forwarded-for"))
    {
        builder = builder.header("x-forwarded-for", "203.0.113.10");
    }
    for (name, value) in headers {
        builder = builder.header(*name, *value);
    }
    builder.body(Body::from(body.to_string())).unwrap()
}

async fn body_bytes(resp: Response) -> Vec<u8> {
    axum::body::to_bytes(resp.into_body(), usize::MAX)
        .await
        .unwrap()
        .to_vec()
}

async fn body_json(resp: Response) -> Value {
    serde_json::from_slice(&body_bytes(resp).await).unwrap_or(Value::Null)
}

async fn state_with(
    agent_url: &str,
    broker_url: &str,
    share_path: Option<&str>,
    enabled: bool,
) -> Arc<AppState> {
    let mut state = AppState::for_test("test-secret");
    state.agent = Some(Arc::new(
        naslos_api::agent::Client::new(agent_url, "token", "").unwrap(),
    ));
    state.files = Some(Arc::new(
        naslos_api::files::Client::new(broker_url, "token", "").unwrap(),
    ));
    if let Some(path) = share_path {
        state.share_links = Arc::new(naslos_api::share_links::Store::new(path));
    }
    state
        .node_settings
        .update_share_links(ShareLinksSettings {
            enabled,
            public_reach: false,
            max_expiry_days: 90,
        })
        .unwrap();
    Arc::new(state)
}

async fn create_link(
    state: &Arc<AppState>,
    path: &str,
    extra: Value,
) -> (StatusCode, Value, String) {
    let app = build_router(state.clone());
    let mut body = json!({"dataset": "g-1", "path": path});
    if let Value::Object(map) = extra {
        for (k, v) in map {
            body[k] = v;
        }
    }
    let resp = app
        .oneshot(signed_as(
            "POST",
            "/api/share-links",
            "alice",
            "naslos_users",
            Some("application/json"),
            &body.to_string(),
        ))
        .await
        .unwrap();
    let status = resp.status();
    let value = body_json(resp).await;
    let token = value["url"]
        .as_str()
        .and_then(|url| url.rsplit('/').next())
        .unwrap_or("")
        .to_string();
    (status, value, token)
}

async fn share_get(state: &Arc<AppState>, uri: &str, headers: &[(&str, &str)]) -> Response {
    build_share_router(state.clone())
        .oneshot(share_request("GET", uri, headers, ""))
        .await
        .unwrap()
}

async fn share_post(
    state: &Arc<AppState>,
    uri: &str,
    headers: &[(&str, &str)],
    body: &str,
) -> Response {
    build_share_router(state.clone())
        .oneshot(share_request("POST", uri, headers, body))
        .await
        .unwrap()
}

fn cookie_pair(resp: &Response) -> String {
    resp.headers()
        .get_all(header::SET_COOKIE)
        .iter()
        .filter_map(|v| v.to_str().ok())
        .find_map(|cookie| cookie.split(';').next().map(str::to_string))
        .unwrap_or_default()
}

fn cookie_attrs(resp: &Response) -> String {
    resp.headers()
        .get_all(header::SET_COOKIE)
        .iter()
        .filter_map(|v| v.to_str().ok())
        .collect::<Vec<_>>()
        .join(" | ")
}

#[tokio::test]
async fn management_create_list_revoke_audits_and_never_reveals_tokens() {
    let agent = mock_agent(AgentState::default()).await;
    let broker = mock_broker(BrokerState::default()).await;
    let state = state_with(&agent, &broker, None, false).await;

    // Feature-off default refuses creation.
    let (status, body, _) = create_link(&state, "notes.txt", json!({})).await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE, "{body}");
    assert!(body["error"].as_str().unwrap().contains("disabled"));

    state
        .node_settings
        .update_share_links(ShareLinksSettings {
            enabled: true,
            public_reach: false,
            max_expiry_days: 90,
        })
        .unwrap();

    // Passwords shorter than MIN_PASSWORD_LEN are refused before hashing.
    let (status, body, _) = create_link(&state, "notes.txt", json!({"password": "abc"})).await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    assert_eq!(state.share_links.count_all(), 0);

    let (status, body, token) = create_link(
        &state,
        "notes.txt",
        json!({"password": "secret", "maxDownloads": 2}),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["link"]["dataset"], "g-1");
    assert_eq!(body["link"]["path"], "notes.txt");
    assert_eq!(body["link"]["kind"], "file");
    assert_eq!(body["link"]["name"], "notes.txt");
    assert_eq!(body["link"]["hasPassword"], true);
    assert_eq!(body["link"]["maxDownloads"], 2);
    assert!(body["link"].get("owner").is_none());
    assert!(body["link"].get("url").is_none());
    let url = body["url"].as_str().unwrap();
    assert!(url.starts_with("https://nas.test/s/"), "{url}");
    assert_eq!(token.len(), 64);
    assert!(token
        .chars()
        .all(|c| c.is_ascii_hexdigit() && !c.is_ascii_uppercase()));
    let id = body["link"]["id"].as_str().unwrap().to_string();

    // List never includes the token/url or hashes.
    let app = build_router(state.clone());
    let resp = app
        .clone()
        .oneshot(signed_as(
            "GET",
            "/api/share-links",
            "alice",
            "naslos_users",
            None,
            "",
        ))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let text = String::from_utf8(body_bytes(resp).await).unwrap();
    assert!(!text.contains(&token));
    assert!(!text.contains("tokenHash"));
    assert!(!text.contains("passwordHash"));
    let list: Value = serde_json::from_str(&text).unwrap();
    assert_eq!(list.as_array().unwrap().len(), 1);
    assert!(list[0].get("owner").is_none());

    // Another user cannot see or revoke it; an admin sees all and sees owner.
    let resp = build_router(state.clone())
        .oneshot(signed_as(
            "GET",
            "/api/share-links",
            "bob",
            "naslos_users",
            None,
            "",
        ))
        .await
        .unwrap();
    assert_eq!(body_json(resp).await.as_array().unwrap().len(), 0);
    let resp = build_router(state.clone())
        .oneshot(signed_as(
            "GET",
            "/api/share-links",
            "root",
            "naslos_admins",
            None,
            "",
        ))
        .await
        .unwrap();
    let admin_list = body_json(resp).await;
    assert_eq!(admin_list.as_array().unwrap().len(), 1);
    assert_eq!(admin_list[0]["owner"], "alice");

    let resp = build_router(state.clone())
        .oneshot(signed_as(
            "DELETE",
            &format!("/api/share-links/{id}"),
            "bob",
            "naslos_users",
            None,
            "",
        ))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::NOT_FOUND);

    let resp = build_router(state.clone())
        .oneshot(signed_as(
            "DELETE",
            &format!("/api/share-links/{id}"),
            "alice",
            "naslos_users",
            None,
            "",
        ))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);

    // Audit records creation and revocation, without the plaintext token.
    let records = state
        .audit
        .query(&naslos_api::audit::AuditQuery::default())
        .unwrap()
        .records;
    assert!(records
        .iter()
        .any(|r| r["action"]["name"] == "share-links.create"));
    assert!(records
        .iter()
        .any(|r| r["action"]["name"] == "share-links.delete"));
    for record in &records {
        assert!(
            !record.to_string().contains(&token),
            "token must not reach audit records: {record}"
        );
    }
}

#[tokio::test]
async fn generic_404_for_every_access_failure() {
    let agent_state = AgentState::default();
    let broker_state = BrokerState::default();
    let agent = mock_agent(agent_state.clone()).await;
    let broker = mock_broker(broker_state.clone()).await;
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("share-links.json");
    let state = state_with(&agent, &broker, Some(path.to_str().unwrap()), true).await;

    let (status, body, token) = create_link(&state, "notes.txt", json!({})).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let page = share_get(&state, &format!("/s/{token}"), &[]).await;
    assert_eq!(page.status(), StatusCode::OK);
    assert_eq!(page.headers()[header::CACHE_CONTROL], "no-store");
    assert_eq!(page.headers()[header::REFERRER_POLICY], "no-referrer");
    assert_eq!(page.headers()["x-robots-tag"], "noindex, nofollow");
    assert_eq!(page.headers()[header::X_CONTENT_TYPE_OPTIONS], "nosniff");
    let html = String::from_utf8(body_bytes(page).await).unwrap();
    assert!(html.contains(&format!("/s/{token}/download")));
    assert!(html.contains("noindex"));
    assert!(!html.contains("<script"));

    let missing = share_get(&state, &format!("/s/{}", "0".repeat(64)), &[]).await;
    let missing_status = missing.status();
    let missing_body = body_bytes(missing).await;
    assert_eq!(missing_status, StatusCode::NOT_FOUND);
    assert!(!missing_body.is_empty());

    let assert_same_404 = |resp: Response, label: &str| {
        let status = resp.status();
        assert_eq!(status, StatusCode::NOT_FOUND, "{label}");
        assert_eq!(resp.headers()[header::CACHE_CONTROL], "no-store", "{label}");
        assert_eq!(
            resp.headers()[header::REFERRER_POLICY],
            "no-referrer",
            "{label}"
        );
        assert_eq!(
            resp.headers()["x-robots-tag"],
            "noindex, nofollow",
            "{label}"
        );
        resp
    };

    // Revoked link.
    let (_, body, revoke_token) = create_link(&state, "notes.txt", json!({})).await;
    let revoke_id = body["link"]["id"].as_str().unwrap().to_string();
    let resp = build_router(state.clone())
        .oneshot(signed_as(
            "DELETE",
            &format!("/api/share-links/{revoke_id}"),
            "alice",
            "naslos_users",
            None,
            "",
        ))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let revoked = assert_same_404(
        share_get(&state, &format!("/s/{revoke_token}"), &[]).await,
        "revoked",
    );
    assert_eq!(body_bytes(revoked).await, missing_body);

    // Disabled creator.
    broker_state
        .disabled_users
        .lock()
        .unwrap()
        .insert("alice".to_string());
    let disabled = assert_same_404(
        share_get(&state, &format!("/s/{token}"), &[]).await,
        "creator disabled",
    );
    assert_eq!(body_bytes(disabled).await, missing_body);
    broker_state.disabled_users.lock().unwrap().clear();

    // Lost permission.
    broker_state
        .denied_paths
        .lock()
        .unwrap()
        .insert("notes.txt".to_string());
    let denied = assert_same_404(
        share_get(&state, &format!("/s/{token}"), &[]).await,
        "lost permission",
    );
    assert_eq!(body_bytes(denied).await, missing_body);
    broker_state.denied_paths.lock().unwrap().clear();

    // Locked dataset (the GUID still resolves but the agent reports it locked).
    agent_state.locked.store(true, Ordering::SeqCst);
    let locked = assert_same_404(
        share_get(&state, &format!("/s/{token}"), &[]).await,
        "locked dataset",
    );
    assert_eq!(body_bytes(locked).await, missing_body);
    agent_state.locked.store(false, Ordering::SeqCst);

    // Replaced file (inode changed).
    let (status, body, replaced_token) = create_link(&state, "replaced.txt", json!({})).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    broker_state.replaced.store(true, Ordering::SeqCst);
    let replaced = assert_same_404(
        share_get(&state, &format!("/s/{replaced_token}"), &[]).await,
        "replaced file",
    );
    assert_eq!(body_bytes(replaced).await, missing_body);
    broker_state.replaced.store(false, Ordering::SeqCst);

    // Expired link: rewrite the persisted expiresAt into the past and reload.
    let (_, body, expired_token) = create_link(&state, "notes.txt", json!({})).await;
    let expired_id = body["link"]["id"].as_str().unwrap().to_string();
    let mut persisted: Value = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
    for link in persisted["links"].as_array_mut().unwrap() {
        if link["id"] == expired_id {
            link["expiresAt"] = json!("2020-01-01T00:00:00Z");
        }
    }
    std::fs::write(&path, serde_json::to_vec(&persisted).unwrap()).unwrap();
    let expired_state = state_with(&agent, &broker, Some(path.to_str().unwrap()), true).await;
    let expired = assert_same_404(
        share_get(&expired_state, &format!("/s/{expired_token}"), &[]).await,
        "expired",
    );
    assert_eq!(body_bytes(expired).await, missing_body);

    // Store corrupted: every access is the same generic 404.
    std::fs::write(&path, b"{not json").unwrap();
    let corrupt_state = state_with(&agent, &broker, Some(path.to_str().unwrap()), true).await;
    let corrupt = assert_same_404(
        share_get(&corrupt_state, &format!("/s/{token}"), &[]).await,
        "corrupt store",
    );
    assert_eq!(body_bytes(corrupt).await, missing_body);
}

#[tokio::test]
async fn turning_the_feature_off_disables_every_link_at_once() {
    let agent = mock_agent(AgentState::default()).await;
    let broker = mock_broker(BrokerState::default()).await;
    let state = state_with(&agent, &broker, None, true).await;
    let (status, _, token) = create_link(&state, "notes.txt", json!({})).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        share_get(&state, &format!("/s/{token}"), &[])
            .await
            .status(),
        StatusCode::OK
    );
    state
        .node_settings
        .update_share_links(ShareLinksSettings {
            enabled: false,
            public_reach: false,
            max_expiry_days: 90,
        })
        .unwrap();
    assert_eq!(
        share_get(&state, &format!("/s/{token}"), &[])
            .await
            .status(),
        StatusCode::NOT_FOUND
    );
    assert_eq!(
        share_get(&state, &format!("/s/{token}/download"), &[])
            .await
            .status(),
        StatusCode::NOT_FOUND
    );
    state
        .node_settings
        .update_share_links(ShareLinksSettings {
            enabled: true,
            public_reach: false,
            max_expiry_days: 90,
        })
        .unwrap();
    assert_eq!(
        share_get(&state, &format!("/s/{token}"), &[])
            .await
            .status(),
        StatusCode::OK
    );
}

#[tokio::test]
async fn password_post_sets_scoped_cookie_and_wrong_passwords_back_off() {
    let agent = mock_agent(AgentState::default()).await;
    let broker = mock_broker(BrokerState::default()).await;
    let state = state_with(&agent, &broker, None, true).await;
    let (status, body, token) =
        create_link(&state, "notes.txt", json!({"password": "secret"})).await;
    assert_eq!(status, StatusCode::OK, "{body}");

    // Landing page asks for a password; download without the cookie is 404.
    let page = share_get(&state, &format!("/s/{token}"), &[]).await;
    assert_eq!(page.status(), StatusCode::OK);
    let html = String::from_utf8(body_bytes(page).await).unwrap();
    assert!(html.contains("type=\"password\""));
    assert!(html.contains("method=\"post\""));
    assert_eq!(
        share_get(&state, &format!("/s/{token}/download"), &[])
            .await
            .status(),
        StatusCode::NOT_FOUND
    );

    // Wrong password: 401, then after the threshold the same IP is backed off.
    for attempt in 1..=5 {
        let resp = share_post(
            &state,
            &format!("/s/{token}"),
            &[("content-type", "application/x-www-form-urlencoded")],
            "password=wrong",
        )
        .await;
        let status = resp.status();
        if attempt < 5 {
            assert_eq!(status, StatusCode::UNAUTHORIZED, "attempt {attempt}");
        } else {
            assert_eq!(status, StatusCode::TOO_MANY_REQUESTS, "attempt {attempt}");
            assert!(resp.headers().contains_key(header::RETRY_AFTER));
        }
    }
    let blocked = share_post(
        &state,
        &format!("/s/{token}"),
        &[
            ("content-type", "application/x-www-form-urlencoded"),
            ("x-forwarded-for", "203.0.113.10"),
        ],
        "password=secret",
    )
    .await;
    assert_eq!(blocked.status(), StatusCode::TOO_MANY_REQUESTS);

    // A different client IP is not affected by the first IP's backoff.
    let ok = share_post(
        &state,
        &format!("/s/{token}"),
        &[
            ("content-type", "application/x-www-form-urlencoded"),
            ("x-forwarded-for", "203.0.113.11"),
        ],
        "password=secret",
    )
    .await;
    assert_eq!(ok.status(), StatusCode::OK);
    let attrs = cookie_attrs(&ok);
    assert!(attrs.contains("HttpOnly"), "{attrs}");
    assert!(attrs.contains("Secure"), "{attrs}");
    assert!(attrs.contains("SameSite=Lax"), "{attrs}");
    assert!(attrs.contains(&format!("Path=/s/{token}")), "{attrs}");
    let cookie = cookie_pair(&ok);
    assert!(cookie.starts_with("naslos_share_unlock="), "{cookie}");

    // The cookie unlocks the page and the download for this link.
    let unlocked = share_get(&state, &format!("/s/{token}"), &[("cookie", &cookie)]).await;
    assert_eq!(unlocked.status(), StatusCode::OK);
    let html = String::from_utf8(body_bytes(unlocked).await).unwrap();
    assert!(html.contains("Download"));
    let dl = share_get(
        &state,
        &format!("/s/{token}/download"),
        &[("cookie", &cookie)],
    )
    .await;
    assert_eq!(dl.status(), StatusCode::OK);
    assert_eq!(&body_bytes(dl).await[..], b"hello");

    // A cookie for a different link must not unlock this one.
    let (_, _, other_token) = create_link(&state, "notes.txt", json!({"password": "secret"})).await;
    let forged = share_get(&state, &format!("/s/{other_token}"), &[("cookie", &cookie)]).await;
    let html = String::from_utf8(body_bytes(forged).await).unwrap();
    assert!(html.contains("type=\"password\""));
}

#[tokio::test]
async fn download_counts_on_first_byte_and_range_continuations_do_not_recount() {
    let agent = mock_agent(AgentState::default()).await;
    let broker_state = BrokerState::default();
    let broker = mock_broker(broker_state.clone()).await;
    let state = state_with(&agent, &broker, None, true).await;
    let (status, body, token) = create_link(&state, "notes.txt", json!({"maxDownloads": 2})).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let id = body["link"]["id"].as_str().unwrap().to_string();

    // Landing page alone does not count.
    let page = share_get(&state, &format!("/s/{token}"), &[]).await;
    assert_eq!(page.status(), StatusCode::OK);
    let _ = body_bytes(page).await;
    assert_eq!(state.share_links.find_by_id(&id).unwrap().downloads, 0);

    // First byte served via a partial Range counts once and opens a session
    // whose expected next offset is 2.
    let first = share_get(
        &state,
        &format!("/s/{token}/download"),
        &[("range", "bytes=0-1")],
    )
    .await;
    assert_eq!(first.status(), StatusCode::PARTIAL_CONTENT);
    let session_attrs = cookie_attrs(&first);
    assert!(
        session_attrs.contains(&format!("Path=/s/{token}")),
        "{session_attrs}"
    );
    let session_cookie = cookie_pair(&first);
    assert!(
        session_cookie.starts_with("naslos_share_session="),
        "{session_cookie}"
    );
    assert_eq!(&body_bytes(first).await[..], b"he");
    assert_eq!(state.share_links.find_by_id(&id).unwrap().downloads, 1);

    // The broker got the bound inode/device.
    let call = broker_state
        .download_calls
        .lock()
        .unwrap()
        .last()
        .cloned()
        .unwrap();
    assert_eq!(call["query"]["expectedInode"], "42");
    assert_eq!(call["query"]["expectedDevice"], "7");
    assert_eq!(call["query"]["uid"], "alice");
    assert_eq!(call["query"]["dataset"], "tank/data");
    assert_eq!(call["query"]["path"], "notes.txt");

    // A continuation at the expected offset returns bytes without counting and
    // advances the expected offset to the end of the file.
    let cont = share_get(
        &state,
        &format!("/s/{token}/download"),
        &[("cookie", &session_cookie), ("range", "bytes=2-")],
    )
    .await;
    assert_eq!(cont.status(), StatusCode::PARTIAL_CONTENT);
    assert_eq!(&body_bytes(cont).await[..], b"llo");
    assert_eq!(state.share_links.find_by_id(&id).unwrap().downloads, 1);

    // A new partial download (not the expected offset) is counted and opens a
    // fresh session expecting offset 2.
    let replay = share_get(
        &state,
        &format!("/s/{token}/download"),
        &[("cookie", &session_cookie), ("range", "bytes=0-1")],
    )
    .await;
    assert_eq!(replay.status(), StatusCode::PARTIAL_CONTENT);
    let session_cookie = cookie_pair(&replay);
    let _ = body_bytes(replay).await;
    assert_eq!(state.share_links.find_by_id(&id).unwrap().downloads, 2);

    // Limit reached: a new download is the generic 404.
    let over = share_get(&state, &format!("/s/{token}/download"), &[]).await;
    assert_eq!(over.status(), StatusCode::NOT_FOUND);
    let _ = body_bytes(over).await;

    // The second counted download opened a fresh session; its expected offset
    // continuation still works while at the limit.
    let cont_after = share_get(
        &state,
        &format!("/s/{token}/download"),
        &[("cookie", &session_cookie), ("range", "bytes=2-")],
    )
    .await;
    assert_eq!(cont_after.status(), StatusCode::PARTIAL_CONTENT);
    let _ = body_bytes(cont_after).await;
    assert_eq!(state.share_links.find_by_id(&id).unwrap().downloads, 2);

    // Repeating Range: bytes=0- with the session cookie is not the expected
    // continuation and is refused once the limit is reached.
    let restart = share_get(
        &state,
        &format!("/s/{token}/download"),
        &[("cookie", &session_cookie), ("range", "bytes=0-")],
    )
    .await;
    assert_eq!(restart.status(), StatusCode::NOT_FOUND);
    let _ = body_bytes(restart).await;
    assert_eq!(state.share_links.find_by_id(&id).unwrap().downloads, 2);
}

#[tokio::test]
async fn arbitrary_non_zero_range_cannot_bypass_the_download_limit() {
    let agent = mock_agent(AgentState::default()).await;
    let broker = mock_broker(BrokerState::default()).await;
    let state = state_with(&agent, &broker, None, true).await;
    let (status, body, token) = create_link(&state, "notes.txt", json!({"maxDownloads": 1})).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let id = body["link"]["id"].as_str().unwrap().to_string();

    let first = share_get(
        &state,
        &format!("/s/{token}/download"),
        &[("range", "bytes=0-0")],
    )
    .await;
    assert_eq!(first.status(), StatusCode::PARTIAL_CONTENT);
    let cookie = cookie_pair(&first);
    assert_eq!(&body_bytes(first).await[..], b"h");
    assert_eq!(state.share_links.find_by_id(&id).unwrap().downloads, 1);

    // Continuing at the expected offset (1) is allowed without recounting.
    let cont = share_get(
        &state,
        &format!("/s/{token}/download"),
        &[("cookie", &cookie), ("range", "bytes=1-")],
    )
    .await;
    assert_eq!(cont.status(), StatusCode::PARTIAL_CONTENT);
    assert_eq!(&body_bytes(cont).await[..], b"ello");
    assert_eq!(state.share_links.find_by_id(&id).unwrap().downloads, 1);

    // Replaying Range: bytes=1- afterwards is not the expected offset (the
    // response reaches EOF), so the limit is enforced instead of serving the
    // file indefinitely.
    let replay = share_get(
        &state,
        &format!("/s/{token}/download"),
        &[("cookie", &cookie), ("range", "bytes=1-")],
    )
    .await;
    assert_eq!(replay.status(), StatusCode::NOT_FOUND);
    let _ = body_bytes(replay).await;
    assert_eq!(state.share_links.find_by_id(&id).unwrap().downloads, 1);
}

#[tokio::test]
async fn rate_limits_per_ip_and_global_concurrent_download_cap() {
    let agent = mock_agent(AgentState::default()).await;
    let broker = mock_broker(BrokerState::default()).await;
    let state = state_with(&agent, &broker, None, true).await;
    let (status, _, token) = create_link(&state, "notes.txt", json!({})).await;
    assert_eq!(status, StatusCode::OK);

    // Drain the global concurrent-download permits: a new download is punished
    // with 429 + Retry-After.
    let mut permits = Vec::new();
    for _ in 0..naslos_api::share_links::MAX_CONCURRENT_DOWNLOADS {
        permits.push(
            state
                .share_runtime
                .downloads
                .clone()
                .try_acquire_owned()
                .unwrap(),
        );
    }
    let busy = share_get(&state, &format!("/s/{token}/download"), &[]).await;
    assert_eq!(busy.status(), StatusCode::TOO_MANY_REQUESTS);
    assert!(busy.headers().contains_key(header::RETRY_AFTER));
    drop(permits);
    let ok = share_get(&state, &format!("/s/{token}/download"), &[]).await;
    assert_eq!(ok.status(), StatusCode::OK);
    let _ = body_bytes(ok).await;

    // Per-IP rate limit: after the per-minute budget the same IP is throttled
    // while another client IP still reaches the page.
    let mut throttled = false;
    for _ in 0..(naslos_api::share_links::PER_IP_PER_MINUTE + 5) {
        let resp = share_get(&state, &format!("/s/{token}"), &[]).await;
        let status = resp.status();
        let _ = body_bytes(resp).await;
        if status == StatusCode::TOO_MANY_REQUESTS {
            throttled = true;
            break;
        }
    }
    assert!(throttled, "per-IP limit must bite");
    let other_ip = share_get(
        &state,
        &format!("/s/{token}"),
        &[("x-forwarded-for", "198.51.100.77")],
    )
    .await;
    assert_eq!(other_ip.status(), StatusCode::OK);
    let _ = body_bytes(other_ip).await;
}

#[tokio::test]
async fn share_router_mounts_only_s_routes_without_api_or_auth() {
    let state = Arc::new(AppState::for_test("test-secret"));
    let share = build_share_router(state.clone());
    for uri in [
        "/api/health",
        "/api/share-links",
        "/api/files/roots",
        "/",
        "/settings",
        "/s",
        "/s/",
    ] {
        let resp = share
            .clone()
            .oneshot(
                Request::builder()
                    .method("GET")
                    .uri(uri)
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::NOT_FOUND, "{uri}");
        assert_eq!(resp.headers()[header::CACHE_CONTROL], "no-store", "{uri}");
        assert_eq!(
            resp.headers()[header::REFERRER_POLICY],
            "no-referrer",
            "{uri}"
        );
        assert_eq!(resp.headers()["x-robots-tag"], "noindex, nofollow", "{uri}");
        let bytes = body_bytes(resp).await;
        let text = String::from_utf8_lossy(&bytes);
        assert!(text.contains("Not found"), "{uri}: {text}");
    }
    let wrong_method = share
        .clone()
        .oneshot(
            Request::builder()
                .method("PUT")
                .uri("/s/abc")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(wrong_method.status(), StatusCode::NOT_FOUND);
    assert_eq!(wrong_method.headers()[header::CACHE_CONTROL], "no-store");
    assert_eq!(
        wrong_method.headers()[header::REFERRER_POLICY],
        "no-referrer"
    );
    // The main router still has its normal public health probe and auth gate.
    let main = build_router(state.clone());
    let resp = main
        .clone()
        .oneshot(
            Request::builder()
                .method("GET")
                .uri("/api/health")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
}

#[tokio::test]
async fn share_settings_validation_limits_expiry_and_public_reach() {
    let agent = mock_agent(AgentState::default()).await;
    let broker = mock_broker(BrokerState::default()).await;
    let state = state_with(&agent, &broker, None, false).await;
    let app = build_router(state.clone());

    let resp = app
        .clone()
        .oneshot(signed_as(
            "GET",
            "/api/system/settings",
            "admin",
            "naslos_admins",
            None,
            "",
        ))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let doc = body_json(resp).await;
    assert_eq!(doc["shareLinks"]["enabled"], false);
    assert_eq!(doc["shareLinks"]["publicReach"], false);
    assert_eq!(doc["shareLinks"]["maxExpiryDays"], 90);

    let put = |body: Value| {
        let app = app.clone();
        async move {
            app.oneshot(signed_as(
                "PUT",
                "/api/system/settings",
                "admin",
                "naslos_admins",
                Some("application/json"),
                &body.to_string(),
            ))
            .await
            .unwrap()
        }
    };

    // Invalid maximum and public reach without enable are rejected.
    let resp = put(json!({"shareLinks": {"enabled": true, "maxExpiryDays": 0}})).await;
    assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
    let resp = put(json!({"shareLinks": {"enabled": false, "publicReach": true}})).await;
    assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
    // Public reach requires a managed domain with public app records.
    let resp = put(json!({"shareLinks": {"enabled": true, "publicReach": true}})).await;
    assert_eq!(resp.status(), StatusCode::BAD_REQUEST);

    let resp = put(json!({"shareLinks": {"enabled": true, "maxExpiryDays": 30}})).await;
    assert_eq!(resp.status(), StatusCode::OK);
    let doc = body_json(resp).await;
    assert_eq!(doc["shareLinks"]["enabled"], true);
    assert_eq!(doc["shareLinks"]["maxExpiryDays"], 30);

    // Requested lifetime above the admin maximum is refused; the default is 7.
    let (status, body, _) = create_link(&state, "notes.txt", json!({"expiresInDays": 31})).await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    let (status, body, _) = create_link(&state, "notes.txt", json!({})).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let default_expires =
        chrono::DateTime::parse_from_rfc3339(body["link"]["expiresAt"].as_str().unwrap())
            .unwrap()
            .with_timezone(&chrono::Utc);
    let delta = default_expires.signed_duration_since(chrono::Utc::now());
    assert!(delta.num_days() >= 6 && delta.num_days() <= 7, "{delta}");

    // Add a managed domain with public app records: public reach becomes
    // enable-able and the settings document reports its URL.
    state
        .domains
        .upsert(naslos_api::certs::Domain {
            base_domain: "example.test".into(),
            dns_provider: "ovh".into(),
            credentials_secret: "naslos-ovh".into(),
            primary: true,
            app_records_ddns_entry: Some("ddns-1".into()),
            ..Default::default()
        })
        .unwrap();
    let resp =
        put(json!({"shareLinks": {"enabled": true, "publicReach": true, "maxExpiryDays": 30}}))
            .await;
    assert_eq!(resp.status(), StatusCode::OK);
    let doc = body_json(resp).await;
    assert_eq!(doc["shareLinks"]["publicReach"], true);
    assert_eq!(doc["shareLinks"]["publicDomain"], "example.test");
    assert_eq!(
        doc["shareLinks"]["publicUrl"],
        "https://share.example.test/s/"
    );

    // Turning share links off withdraws public reach too.
    let resp = put(json!({"shareLinks": {"enabled": false}})).await;
    assert_eq!(resp.status(), StatusCode::OK);
    let doc = body_json(resp).await;
    assert_eq!(doc["shareLinks"]["enabled"], false);
    assert_eq!(doc["shareLinks"]["publicReach"], false);
    assert!(doc["shareLinks"]["publicUrl"].is_null());
}

#[tokio::test]
async fn folder_links_serve_a_zip_via_the_broker() {
    let agent = mock_agent(AgentState::default()).await;
    let broker_state = BrokerState::default();
    let broker = mock_broker(broker_state.clone()).await;
    let state = state_with(&agent, &broker, None, true).await;
    let (status, body, token) = create_link(&state, "folder", json!({})).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["link"]["kind"], "folder");
    assert_eq!(body["link"]["name"], "folder");
    let resp = share_get(&state, &format!("/s/{token}/download"), &[]).await;
    assert_eq!(resp.status(), StatusCode::OK);
    let _ = body_bytes(resp).await;
    let call = broker_state
        .download_calls
        .lock()
        .unwrap()
        .last()
        .cloned()
        .unwrap();
    assert_eq!(call["query"]["path"], "folder");
    assert_eq!(call["query"]["expectedInode"], "43");
}

#[tokio::test]
async fn link_management_is_unavailable_when_the_files_service_is_down() {
    let state = Arc::new(AppState::for_test("test-secret"));
    state
        .node_settings
        .update_share_links(ShareLinksSettings {
            enabled: true,
            public_reach: false,
            max_expiry_days: 90,
        })
        .unwrap();
    let app = build_router(state.clone());
    let resp = app
        .oneshot(signed_as(
            "GET",
            "/api/share-links",
            "alice",
            "naslos_users",
            None,
            "",
        ))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::SERVICE_UNAVAILABLE);
    let body = body_json(resp).await;
    assert!(body["error"]
        .as_str()
        .unwrap()
        .contains("files service is unavailable"));
}

#[tokio::test]
async fn concurrent_password_guesses_cannot_bypass_backoff() {
    let agent = mock_agent(AgentState::default()).await;
    let broker = mock_broker(BrokerState::default()).await;
    let state = state_with(&agent, &broker, None, true).await;
    let (status, body, token) =
        create_link(&state, "notes.txt", json!({"password": "secret"})).await;
    assert_eq!(status, StatusCode::OK, "{body}");

    let uri = format!("/s/{token}");
    let attempts = 10;
    let futures = (0..attempts).map(|_| {
        let state = state.clone();
        let uri = uri.clone();
        async move {
            share_post(
                &state,
                &uri,
                &[("content-type", "application/x-www-form-urlencoded")],
                "password=wrong",
            )
            .await
            .status()
        }
    });
    let statuses = futures::future::join_all(futures).await;
    let unauthorized = statuses
        .iter()
        .filter(|status| **status == StatusCode::UNAUTHORIZED)
        .count();
    let throttled = statuses
        .iter()
        .filter(|status| **status == StatusCode::TOO_MANY_REQUESTS)
        .count();
    assert!(
        unauthorized <= (naslos_api::share_links::PASSWORD_MAX_FAILURES - 1) as usize,
        "concurrent guesses bypassed the failure window: {statuses:?}"
    );
    assert_eq!(unauthorized + throttled, attempts, "{statuses:?}");

    // The correct password is also blocked once the window is closed.
    let blocked = share_post(
        &state,
        &uri,
        &[("content-type", "application/x-www-form-urlencoded")],
        "password=secret",
    )
    .await;
    assert_eq!(blocked.status(), StatusCode::TOO_MANY_REQUESTS);
}

#[tokio::test]
async fn argon2_saturation_returns_429_without_hashing() {
    let agent = mock_agent(AgentState::default()).await;
    let broker_state = BrokerState::default();
    let broker = mock_broker(broker_state.clone()).await;
    let state = state_with(&agent, &broker, None, true).await;
    let (status, body, token) =
        create_link(&state, "notes.txt", json!({"password": "secret"})).await;
    assert_eq!(status, StatusCode::OK, "{body}");

    let mut permits = Vec::new();
    for _ in 0..naslos_api::share_links::MAX_CONCURRENT_ARGON2 {
        permits.push(
            state
                .share_runtime
                .argon2
                .clone()
                .try_acquire_owned()
                .unwrap(),
        );
    }

    // Password verification is refused before hashing.
    let verify = share_post(
        &state,
        &format!("/s/{token}"),
        &[("content-type", "application/x-www-form-urlencoded")],
        "password=secret",
    )
    .await;
    assert_eq!(verify.status(), StatusCode::TOO_MANY_REQUESTS);
    assert!(verify.headers().contains_key(header::RETRY_AFTER));
    let _ = body_bytes(verify).await;

    // Dataset/permission validation happens before hashing: a denied path is
    // still a permission error, not a saturation response.
    broker_state
        .denied_paths
        .lock()
        .unwrap()
        .insert("notes.txt".to_string());
    let (denied_status, denied_body, _) =
        create_link(&state, "notes.txt", json!({"password": "another"})).await;
    assert_ne!(
        denied_status,
        StatusCode::TOO_MANY_REQUESTS,
        "{denied_body}"
    );
    assert_eq!(state.share_links.count_all(), 1);
    broker_state.denied_paths.lock().unwrap().clear();

    let (create_status, create_body, _) =
        create_link(&state, "notes.txt", json!({"password": "another"})).await;
    assert_eq!(
        create_status,
        StatusCode::TOO_MANY_REQUESTS,
        "{create_body}"
    );
    assert_eq!(state.share_links.count_all(), 1);

    drop(permits);
    let (status, body, _) = create_link(&state, "notes.txt", json!({"password": "another"})).await;
    assert_eq!(status, StatusCode::OK, "{body}");
}

#[tokio::test]
async fn password_protected_link_creation_is_rate_limited_per_user() {
    let agent = mock_agent(AgentState::default()).await;
    let broker = mock_broker(BrokerState::default()).await;
    let state = state_with(&agent, &broker, None, true).await;
    for _ in 0..naslos_api::share_links::PASSWORD_LINK_CREATE_PER_MINUTE {
        assert!(state.share_runtime.create_password_limiter.allow("alice"));
    }
    let (status, body, _) = create_link(&state, "notes.txt", json!({"password": "secret"})).await;
    assert_eq!(status, StatusCode::TOO_MANY_REQUESTS, "{body}");
    assert_eq!(state.share_links.count_all(), 0);

    // Unprotected links are not subject to the password-hash budget.
    let (status, body, _) = create_link(&state, "notes.txt", json!({})).await;
    assert_eq!(status, StatusCode::OK, "{body}");
}

#[tokio::test]
async fn range_not_satisfiable_and_not_modified_drop_upstream_content_length() {
    let agent = mock_agent(AgentState::default()).await;
    let broker = mock_broker(BrokerState::default()).await;
    let state = state_with(&agent, &broker, None, true).await;
    let (status, body, token) = create_link(&state, "notes.txt", json!({})).await;
    assert_eq!(status, StatusCode::OK, "{body}");

    let unsatisfied = share_get(
        &state,
        &format!("/s/{token}/download"),
        &[("range", "bytes=99-")],
    )
    .await;
    assert_eq!(unsatisfied.status(), StatusCode::RANGE_NOT_SATISFIABLE);
    // Axum may add `content-length: 0` for the empty body; the upstream 123
    // must never be copied.
    assert_ne!(
        unsatisfied
            .headers()
            .get(header::CONTENT_LENGTH)
            .and_then(|value| value.to_str().ok()),
        Some("123")
    );
    let _ = body_bytes(unsatisfied).await;

    let not_modified = share_get(
        &state,
        &format!("/s/{token}/download"),
        &[("if-none-match", "\"304\"")],
    )
    .await;
    assert_eq!(not_modified.status(), StatusCode::NOT_MODIFIED);
    assert_ne!(
        not_modified
            .headers()
            .get(header::CONTENT_LENGTH)
            .and_then(|value| value.to_str().ok()),
        Some("123")
    );
    let _ = body_bytes(not_modified).await;
}

#[tokio::test]
async fn concurrent_range_continuations_cannot_both_skip_the_limit() {
    let agent = mock_agent(AgentState::default()).await;
    let broker_state = BrokerState::default();
    let broker = mock_broker(broker_state.clone()).await;
    let state = state_with(&agent, &broker, None, true).await;
    let (status, body, token) = create_link(&state, "notes.txt", json!({"maxDownloads": 1})).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let id = body["link"]["id"].as_str().unwrap().to_string();

    let first = share_get(
        &state,
        &format!("/s/{token}/download"),
        &[("range", "bytes=0-0")],
    )
    .await;
    assert_eq!(first.status(), StatusCode::PARTIAL_CONTENT);
    let cookie = cookie_pair(&first);
    let _ = body_bytes(first).await;
    assert_eq!(state.share_links.find_by_id(&id).unwrap().downloads, 1);

    // Slow the broker so the two continuation requests overlap in flight. Only
    // one may claim the expected offset; the other is treated as a fresh
    // download and refused by maxDownloads=1.
    broker_state.delay_ms.store(150, Ordering::SeqCst);
    let range_headers = [("cookie", cookie.as_str()), ("range", "bytes=1-")];
    let uri = format!("/s/{token}/download");
    let (a, b) = tokio::join!(
        share_get(&state, &uri, &range_headers),
        share_get(&state, &uri, &range_headers),
    );
    let statuses = [a.status(), b.status()];
    assert!(
        statuses.contains(&StatusCode::PARTIAL_CONTENT),
        "{statuses:?}"
    );
    assert!(statuses.contains(&StatusCode::NOT_FOUND), "{statuses:?}");
    let _ = body_bytes(a).await;
    let _ = body_bytes(b).await;
    assert_eq!(state.share_links.find_by_id(&id).unwrap().downloads, 1);
}
