//! Share-link management (`/api/share-links/*`), the isolated `/s/*` listener
//! (FR-LINK-01/05/06/07) and the runtime public-reach reconcile (FR-LINK-02).
//!
//! The share listener is a separate router mounted on the second listener; it
//! does not include authentication middleware, any `/api` route or the SPA.
//! Every link-access failure is answered with the same generic 404.

use crate::auth::UserInfo;
use crate::json;
use crate::share_links::{
    clean_link_path, constant_time_eq, cookie_mac, dns_error, hash_password, hash_token,
    is_valid_token, password_backoff_key, resolve_expiry_days, verify_password, DownloadStart,
    LinkRecord, NewLink,
};
use crate::state::AppState;
use axum::body::Body;
use axum::extract::{ConnectInfo, Extension, Path as AxumPath, Request, State};
use axum::http::header::{self, HeaderMap, HeaderName, HeaderValue};
use axum::http::StatusCode;
use axum::middleware::{self, Next};
use axum::response::Response;
use axum::routing::get;
use axum::Router;
use futures::StreamExt;
use serde::Deserialize;
use serde_json::{json as j, Value};
use std::net::{IpAddr, SocketAddr};
use std::sync::Arc;

const SHARE_READ_JSON_MAX: usize = 4 << 20;
const SHARE_PASSWORD_BODY_MAX: usize = 4096;
const UNLOCK_COOKIE: &str = "naslos_share_unlock";
const SESSION_COOKIE: &str = "naslos_share_session";

// ---------------------------------------------------------------------------
// /api/share-links management
// ---------------------------------------------------------------------------

fn err(status: StatusCode, msg: impl Into<String>) -> Response {
    json(status, j!({ "error": msg.into() }))
}

fn too_many_requests_json(retry_after: u64, message: impl Into<String>) -> Response {
    let mut resp = json(
        StatusCode::TOO_MANY_REQUESTS,
        j!({ "error": message.into() }),
    );
    if let Ok(value) = HeaderValue::from_str(&retry_after.max(1).to_string()) {
        resp.headers_mut().insert(header::RETRY_AFTER, value);
    }
    resp
}

async fn read_json<T: serde::de::DeserializeOwned>(body: Body) -> Result<T, Response> {
    let bytes = axum::body::to_bytes(body, SHARE_READ_JSON_MAX)
        .await
        .map_err(|e| err(StatusCode::BAD_REQUEST, e.to_string()))?;
    serde_json::from_slice(&bytes).map_err(|e| {
        err(
            StatusCode::BAD_REQUEST,
            format!("invalid request body: {e}"),
        )
    })
}

fn is_admin(user: &UserInfo) -> bool {
    user.is_admin()
}

fn link_not_found() -> Response {
    err(StatusCode::NOT_FOUND, "share link not found")
}

/// `GET /api/share-links`
pub async fn share_links_get(
    State(state): State<Arc<AppState>>,
    Extension(user): Extension<Arc<UserInfo>>,
) -> Response {
    if let Err(resp) = crate::server::file_api::check_user(&user) {
        return resp;
    }
    // FR-FILE-17: links are unavailable when the files service is down.
    if let Err(resp) = crate::server::file_api::files_client(&state) {
        return resp;
    }
    let links = state
        .share_links
        .list_views(&user.username, is_admin(&user));
    json(
        StatusCode::OK,
        serde_json::to_value(links).unwrap_or_else(|_| Value::Array(Vec::new())),
    )
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct CreateLinkRequest {
    #[serde(default)]
    dataset: String,
    #[serde(default)]
    path: String,
    #[serde(default)]
    expires_in_days: Option<u32>,
    #[serde(default)]
    password: Option<String>,
    #[serde(default, rename = "maxDownloads")]
    max_downloads: Option<u64>,
}

fn broker_stat_fields(value: &Value) -> Option<(&str, u64, u64, String)> {
    let kind = value.get("kind").and_then(Value::as_str)?;
    let inode = value.get("inode").and_then(Value::as_u64)?;
    let device = value.get("device").and_then(Value::as_u64).unwrap_or(0);
    let name = value
        .get("name")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    Some((kind, inode, device, name))
}

fn display_name(path: &str, broker_name: &str, dataset_name: &str) -> String {
    let trimmed = path.trim_matches('/');
    if !broker_name.trim().is_empty() {
        return broker_name.trim().to_string();
    }
    if trimmed.is_empty() {
        return dataset_name
            .rsplit('/')
            .next()
            .filter(|s| !s.is_empty())
            .unwrap_or("dataset root")
            .to_string();
    }
    trimmed.rsplit('/').next().unwrap_or(trimmed).to_string()
}

fn share_url_host(headers: &HeaderMap) -> Option<String> {
    let host = headers.get(header::HOST)?.to_str().ok()?.trim();
    if host.is_empty()
        || host.len() > 253
        || !host
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | ':' | '[' | ']'))
    {
        return None;
    }
    Some(host.to_string())
}

fn build_link_url(
    state: &AppState,
    headers: &HeaderMap,
    settings: &crate::node_settings::ShareLinksSettings,
    token: &str,
) -> String {
    if settings.enabled && settings.public_reach {
        if let Some(domain) = select_public_share_domain(&state.domains.list()) {
            let base = domain.base_domain.trim().to_ascii_lowercase();
            if !base.is_empty() {
                return format!("https://share.{base}/s/{token}");
            }
        }
    }
    let host = share_url_host(headers)
        .or_else(|| {
            std::env::var("NASLOS_DOMAIN")
                .ok()
                .map(|v| v.trim().to_string())
                .filter(|v| !v.is_empty())
        })
        .or_else(|| {
            let base = state.base_domain.trim();
            (!base.is_empty()).then(|| format!("nas.{}", base.to_ascii_lowercase()))
        })
        .unwrap_or_else(|| "localhost".to_string());
    format!("https://{host}/s/{token}")
}

/// `POST /api/share-links`
pub async fn share_links_post(
    State(state): State<Arc<AppState>>,
    Extension(user): Extension<Arc<UserInfo>>,
    headers: HeaderMap,
    body: Body,
) -> Response {
    if let Err(resp) = crate::server::file_api::check_user(&user) {
        return resp;
    }
    let settings = state.node_settings.share_links();
    if !settings.enabled {
        return err(
            StatusCode::SERVICE_UNAVAILABLE,
            "share links are disabled; enable them in Settings → Share links",
        );
    }
    let req: CreateLinkRequest = match read_json(body).await {
        Ok(r) => r,
        Err(resp) => return resp,
    };
    if req.dataset.trim().is_empty() {
        return err(StatusCode::BAD_REQUEST, "dataset is required");
    }
    let path = match clean_link_path(&req.path) {
        Ok(p) => p,
        Err(e) => return err(StatusCode::BAD_REQUEST, e),
    };
    let expires_in_days = match resolve_expiry_days(req.expires_in_days, settings.max_expiry_days) {
        Ok(days) => days,
        Err(e) => return err(StatusCode::BAD_REQUEST, e),
    };
    if let Some(limit) = req.max_downloads {
        if limit == 0 {
            return err(StatusCode::BAD_REQUEST, "maxDownloads must be at least 1");
        }
    }
    let password = match req.password.as_deref() {
        None => None,
        Some("") => None,
        Some(raw) => {
            if raw.chars().count() < crate::share_links::MIN_PASSWORD_LEN {
                return err(
                    StatusCode::BAD_REQUEST,
                    format!(
                        "password must be at least {} characters",
                        crate::share_links::MIN_PASSWORD_LEN
                    ),
                );
            }
            if raw.chars().count() > crate::share_links::MAX_PASSWORD_LEN {
                return err(
                    StatusCode::BAD_REQUEST,
                    format!(
                        "password must be at most {} characters",
                        crate::share_links::MAX_PASSWORD_LEN
                    ),
                );
            }
            if raw.chars().any(char::is_control) {
                return err(
                    StatusCode::BAD_REQUEST,
                    "password must not contain control characters",
                );
            }
            Some(raw.to_string())
        }
    };
    if let Err(e) = state.share_links.require_loaded() {
        return err(StatusCode::SERVICE_UNAVAILABLE, e);
    }
    let dataset = match crate::server::file_api::resolve_dataset(&state, &req.dataset).await {
        Ok(d) => d,
        Err(resp) => return resp,
    };
    let client = match crate::server::file_api::files_client(&state) {
        Ok(c) => c,
        Err(resp) => return resp,
    };
    let stat_body = j!({
        "uid": user.username,
        "dataset": dataset.name,
        "path": path,
    });
    let stat = match client
        .post_json_value("/api/v1/files/stat", &stat_body)
        .await
    {
        Ok(value) => value,
        Err(e) => return crate::server::file_api::broker_error(e),
    };
    let Some((broker_kind, inode, device, broker_name)) = broker_stat_fields(&stat) else {
        return err(
            StatusCode::BAD_GATEWAY,
            "the files broker returned an invalid stat response",
        );
    };
    let kind = match broker_kind {
        "file" => "file",
        "dir" => "folder",
        _ => {
            return err(
                StatusCode::BAD_REQUEST,
                "only files and folders can be shared",
            )
        }
    };
    let password_hash = match password {
        None => None,
        Some(password) => {
            if !state
                .share_runtime
                .create_password_limiter
                .allow(&user.username)
            {
                return too_many_requests_json(
                    60,
                    "Too many password-protected share links; try again later.",
                );
            }
            let permit = match state.share_runtime.argon2.clone().try_acquire_owned() {
                Ok(permit) => permit,
                Err(_) => {
                    return too_many_requests_json(
                        1,
                        "Password hashing is busy. Try again shortly.",
                    )
                }
            };
            match tokio::task::spawn_blocking(move || {
                let _permit = permit;
                hash_password(&password)
            })
            .await
            {
                Ok(Ok(hash)) => Some(hash),
                Ok(Err(e)) => {
                    return err(
                        StatusCode::INTERNAL_SERVER_ERROR,
                        format!("hashing the link password failed: {e}"),
                    )
                }
                Err(_) => {
                    return err(
                        StatusCode::INTERNAL_SERVER_ERROR,
                        "hashing the link password failed",
                    )
                }
            }
        }
    };
    let name = display_name(&path, &broker_name, &dataset.name);
    let dataset_guid = if dataset.guid.trim().is_empty() {
        dataset.name.clone()
    } else {
        dataset.guid.clone()
    };
    let new_link = NewLink {
        name,
        creator: user.username.clone(),
        dataset: dataset_guid,
        dataset_name: dataset.name.clone(),
        path,
        kind: kind.to_string(),
        device,
        inode,
        password_hash,
        expires_in_days,
        max_downloads: req.max_downloads,
    };
    let (record, token) = match state.share_links.create(new_link) {
        Ok(v) => v,
        Err(e) => return err(StatusCode::INTERNAL_SERVER_ERROR, e),
    };
    let url = build_link_url(&state, &headers, &settings, &token);
    let view = record.view(false);
    json(StatusCode::OK, j!({ "link": view, "url": url }))
}

/// `DELETE /api/share-links/{id}`
pub async fn share_link_delete(
    State(state): State<Arc<AppState>>,
    Extension(user): Extension<Arc<UserInfo>>,
    AxumPath(id): AxumPath<String>,
) -> Response {
    if let Err(resp) = crate::server::file_api::check_user(&user) {
        return resp;
    }
    if let Err(resp) = crate::server::file_api::files_client(&state) {
        return resp;
    }
    match state
        .share_links
        .revoke(&id, &user.username, is_admin(&user))
    {
        Ok(Some(_)) => json(StatusCode::OK, j!({ "ok": true })),
        Ok(None) => link_not_found(),
        Err(e) => err(StatusCode::SERVICE_UNAVAILABLE, e),
    }
}

// ---------------------------------------------------------------------------
// Public reach reconcile (FR-LINK-02)
// ---------------------------------------------------------------------------

/// Select the managed domain whose public app records the `share.<domain>`
/// host follows: a supported provider with an `appRecordsDdnsEntry`.
pub fn select_public_share_domain(
    domains: &[crate::certs::Domain],
) -> Option<crate::certs::Domain> {
    let mut best: Option<(&crate::certs::Domain, u8)> = None;
    for domain in domains {
        let base = domain.base_domain.trim();
        if base.is_empty() || !crate::dnsrecords::provider_supported(&domain.dns_provider) {
            continue;
        }
        let entry = domain
            .app_records_ddns_entry
            .as_deref()
            .map(str::trim)
            .unwrap_or("");
        if entry.is_empty() {
            continue;
        }
        let rank = if domain.primary {
            0
        } else if domain.sso {
            1
        } else {
            2
        };
        if best.is_none_or(|(_, best_rank)| rank < best_rank) {
            best = Some((domain, rank));
        }
    }
    best.map(|(domain, _)| domain.clone())
}

/// Name of the selected public share host (`share.<domain>`), if any.
pub fn public_share_host(domain: &crate::certs::Domain) -> String {
    let base = domain.base_domain.trim().to_ascii_lowercase();
    if base.is_empty() {
        String::new()
    } else {
        format!("share.{base}")
    }
}

fn share_route_namespace(state: &AppState) -> String {
    state.apps_namespace.clone()
}

fn share_platform_namespace() -> String {
    std::env::var("NASLOS_NAMESPACE").unwrap_or_else(|_| "naslos".to_string())
}

fn share_public_spec(
    state: &AppState,
    domain: &crate::certs::Domain,
) -> crate::routing::SharePublicSpec {
    let host = public_share_host(domain);
    let api_service = std::env::var("SHARE_LINKS_API_SERVICE")
        .ok()
        .filter(|v| !v.trim().is_empty())
        .unwrap_or_else(|| "naslos-api".to_string());
    let api_port = std::env::var("SHARE_LINKS_PORT")
        .ok()
        .and_then(|v| v.trim().parse::<i64>().ok())
        .filter(|p| *p > 0)
        .unwrap_or(8081);
    crate::routing::SharePublicSpec {
        host,
        route_namespace: share_route_namespace(state),
        platform_namespace: share_platform_namespace(),
        tls_secret: domain.secret_name(),
        api_service,
        api_port,
    }
}

async fn delete_public_share_route(state: &AppState) -> Result<(), String> {
    let Some(kube) = state.kube.as_ref() else {
        return Ok(());
    };
    let namespace = share_route_namespace(state);
    let mut errs = Vec::new();
    for name in crate::routing::share_public_route_names() {
        if let Err(e) = kube.delete("ingressroute", &name, &namespace).await {
            errs.push(format!("deleting ingressroute/{name}: {e}"));
        }
    }
    for name in crate::routing::share_public_middleware_names() {
        if let Err(e) = kube.delete("middleware", &name, &namespace).await {
            errs.push(format!("deleting middleware/{name}: {e}"));
        }
    }
    if errs.is_empty() {
        Ok(())
    } else {
        Err(errs.join("; "))
    }
}

async fn apply_public_share_route(
    state: &AppState,
    domain: &crate::certs::Domain,
) -> Result<(), String> {
    let spec = share_public_spec(state, domain);
    let objects = crate::routing::render_share_public(&spec)?;
    let Some(kube) = state.kube.as_ref() else {
        return Ok(());
    };
    let mut errs = Vec::new();
    for object in &objects {
        let kind = object
            .get("kind")
            .and_then(Value::as_str)
            .unwrap_or("object");
        let name = object
            .get("metadata")
            .and_then(|m| m.get("name"))
            .and_then(Value::as_str)
            .unwrap_or("");
        if let Err(e) = kube.apply(object).await {
            errs.push(format!("applying {kind}/{name}: {e}"));
        }
    }
    if errs.is_empty() {
        Ok(())
    } else {
        Err(errs.join("; "))
    }
}

/// Reconcile the public `share.<domain>` route and CNAME from node settings.
/// Disabling share links or public reach removes the owned route and CNAME.
/// Runs under the remote-access reconcile lock so settings PUTs, the periodic
/// reconciler and domain cleanup cannot race the owned state read/write.
pub async fn reconcile_public_reach(state: &Arc<AppState>) -> Result<(), String> {
    let _reconcile = state.remote_access.lock_reconcile().await;
    let settings = state.node_settings.share_links();
    let domain = if settings.enabled && settings.public_reach {
        select_public_share_domain(&state.domains.list())
    } else {
        None
    };
    let previous = state.share_links.public_dns();
    let mut errors = Vec::new();
    match &domain {
        Some(domain) => {
            let route_ok = match apply_public_share_route(state, domain).await {
                Ok(()) => true,
                Err(e) => {
                    errors.push(e);
                    false
                }
            };
            if let Err(e) = state.share_links.set_public_route_pending(!route_ok) {
                errors.push(e);
            }
            let base = domain.base_domain.trim().to_ascii_lowercase();
            let host = public_share_host(domain);
            let next = state
                .remote_access
                .reconcile_share_public_dns_locked(&base, &host, previous.as_ref())
                .await;
            if let Err(e) = state.share_links.set_public_dns(next) {
                errors.push(e);
            }
        }
        None => {
            let route_deleted = match delete_public_share_route(state).await {
                Ok(()) => true,
                Err(e) => {
                    errors.push(e);
                    false
                }
            };
            if let Err(e) = state.share_links.set_public_route_pending(!route_deleted) {
                errors.push(e);
            }
            // Do not clear the DNS state when route deletion failed: the
            // pending flag keeps the reconciler retrying, and the old DNS
            // state must remain available for its cleanup too.
            if route_deleted {
                if let Some(mut prev) = previous {
                    let needs_cleanup =
                        prev.owned || prev.pending_cleanup.is_some() || prev.refresh_pending;
                    if needs_cleanup {
                        match state
                            .remote_access
                            .delete_share_public_dns_locked(&mut prev)
                            .await
                        {
                            Ok(()) => {
                                if let Err(e) = state.share_links.set_public_dns(None) {
                                    errors.push(e);
                                }
                            }
                            Err(e) => {
                                prev.status = "error".to_string();
                                prev.error = e;
                                prev.updated_at = Some(chrono::Utc::now());
                                if let Err(se) = state.share_links.set_public_dns(Some(prev)) {
                                    errors.push(se);
                                }
                            }
                        }
                    } else if let Err(e) = state.share_links.set_public_dns(None) {
                        errors.push(e);
                    }
                }
            }
        }
    }
    if errors.is_empty() {
        Ok(())
    } else {
        Err(errors.join("; "))
    }
}

/// Remove the owned public share CNAME for a domain before its credentials are
/// rewritten or the domain is deleted. The caller must hold the remote-access
/// reconcile lock.
pub(crate) async fn remove_share_public_dns_for_domain_locked(
    state: &AppState,
    base_domain: &str,
) -> Result<(), String> {
    let wanted = base_domain.trim().to_ascii_lowercase();
    let host = format!("share.{wanted}");
    let Some(mut previous) = state.share_links.public_dns() else {
        return Ok(());
    };
    if !previous.base_domain.eq_ignore_ascii_case(&wanted)
        && !previous.fqdn.eq_ignore_ascii_case(&host)
    {
        return Ok(());
    }
    let needs_cleanup =
        previous.owned || previous.pending_cleanup.is_some() || previous.refresh_pending;
    if needs_cleanup {
        match state
            .remote_access
            .delete_share_public_dns_locked(&mut previous)
            .await
        {
            Ok(()) => {
                state.share_links.set_public_dns(None)?;
            }
            Err(e) => {
                previous.status = "error".to_string();
                previous.error = e.clone();
                previous.updated_at = Some(chrono::Utc::now());
                let _ = state.share_links.set_public_dns(Some(previous));
                return Err(e);
            }
        }
    } else {
        state.share_links.set_public_dns(None)?;
    }
    Ok(())
}

/// Reconcile public reach after a domain add/update/delete when it is (or was)
/// active. Domain handlers call this after releasing the reconcile lock.
pub async fn reconcile_public_reach_after_domain_change(state: &Arc<AppState>) {
    let settings = state.node_settings.share_links();
    let active = (settings.enabled && settings.public_reach)
        || state.share_links.public_dns().is_some()
        || state.share_links.public_route_pending();
    if active {
        if let Err(e) = reconcile_public_reach(state).await {
            tracing::warn!(
                "share public reach reconcile after domain change failed: {}",
                crate::logsafe::field(&e)
            );
        }
    }
}

/// Startup + periodic reconcile for the public reach route/CNAME. Runs
/// immediately, then every 5 minutes while public reach is on or a public DNS
/// state is still queued for cleanup/retry.
pub async fn run_public_reach_reconciler(state: Arc<AppState>) {
    loop {
        let settings = state.node_settings.share_links();
        let active = (settings.enabled && settings.public_reach)
            || state.share_links.public_dns().is_some()
            || state.share_links.public_route_pending();
        if active {
            if let Err(e) = reconcile_public_reach(&state).await {
                tracing::warn!(
                    "share public reach reconcile failed: {}",
                    crate::logsafe::field(&e)
                );
            }
        }
        tokio::time::sleep(std::time::Duration::from_secs(300)).await;
    }
}

/// The `shareLinks` settings document (including public reach status).
pub fn settings_view(state: &AppState) -> Value {
    let settings = state.node_settings.share_links();
    let domain = select_public_share_domain(&state.domains.list());
    let public_url = domain.as_ref().and_then(|d| {
        let host = public_share_host(d);
        if settings.enabled && settings.public_reach && !host.is_empty() {
            Some(format!("https://{host}/s/"))
        } else {
            None
        }
    });
    let dns = state.share_links.public_dns();
    j!({
        "enabled": settings.enabled,
        "publicReach": settings.public_reach,
        "maxExpiryDays": settings.max_expiry_days,
        "publicDomain": domain.as_ref().map(|d| d.base_domain.trim().to_ascii_lowercase()),
        "publicUrl": public_url,
        "publicDns": dns,
        "publicDnsError": dns_error(dns.as_ref()),
    })
}

/// Whether an installed app already uses the reserved `share` host label.
pub fn share_label_app(state: &AppState) -> Option<String> {
    let manager = state.app_manager.as_ref()?;
    crate::apps::share_label_owner(&manager.records())
}

// ---------------------------------------------------------------------------
// Isolated `/s/*` listener (FR-LINK-01)
// ---------------------------------------------------------------------------

const GENERIC_NOT_FOUND_HTML: &str = "<!doctype html><html lang=\"en\"><head><meta charset=\"utf-8\"><meta name=\"robots\" content=\"noindex, nofollow\"><title>Not found</title></head><body><h1>Not found</h1><p>This link is not available.</p></body></html>";

fn html_escape(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    for c in value.chars() {
        match c {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&#39;"),
            _ => out.push(c),
        }
    }
    out
}

fn html_response(status: StatusCode, body: String) -> Response {
    let mut resp = Response::new(Body::from(body));
    *resp.status_mut() = status;
    resp.headers_mut().insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("text/html; charset=utf-8"),
    );
    resp
}

fn generic_not_found() -> Response {
    html_response(StatusCode::NOT_FOUND, GENERIC_NOT_FOUND_HTML.to_string())
}

fn too_many_requests(retry_after: u64, message: &str) -> Response {
    let html = format!(
        "<!doctype html><html lang=\"en\"><head><meta charset=\"utf-8\"><meta name=\"robots\" content=\"noindex, nofollow\"><title>Try again</title></head><body><h1>Please try again later</h1><p>{}</p></body></html>",
        html_escape(message)
    );
    let mut resp = html_response(StatusCode::TOO_MANY_REQUESTS, html);
    if let Ok(v) = HeaderValue::from_str(&retry_after.max(1).to_string()) {
        resp.headers_mut().insert(header::RETRY_AFTER, v);
    }
    resp
}

fn page_body(title: &str, inner: &str) -> String {
    format!(
        "<!doctype html><html lang=\"en\"><head><meta charset=\"utf-8\"><meta name=\"robots\" content=\"noindex, nofollow\"><meta name=\"viewport\" content=\"width=device-width, initial-scale=1\"><title>{title}</title><style>body{{font-family:system-ui,sans-serif;background:#111827;color:#e5e7eb;display:flex;min-height:100vh;margin:0;align-items:center;justify-content:center}}main{{max-width:32rem;padding:2rem;background:#1f2937;border:1px solid #374151;border-radius:.75rem}}a,button{{display:inline-block;margin-top:1rem;padding:.7rem 1.1rem;border-radius:.5rem;background:#2563eb;color:#fff;text-decoration:none;border:0;font-size:1rem;cursor:pointer}}input{{width:100%;box-sizing:border-box;margin-top:.5rem;padding:.6rem;border-radius:.5rem;border:1px solid #4b5563;background:#111827;color:#e5e7eb}}p.note{{color:#9ca3af;font-size:.9rem}}p.err{{color:#fca5a5}}</style></head><body><main><h1>{title}</h1>{inner}</main></body></html>",
        title = html_escape(title),
        inner = inner
    )
}

fn landing_html(token: &str, link: &LinkRecord) -> String {
    let kind_label = if link.kind == "folder" {
        "folder (downloads as a ZIP archive)"
    } else {
        "file"
    };
    let inner = format!(
        "<p><strong>{}</strong></p><p class=\"note\">{} · expires {}</p><p class=\"note\">Downloads: {}</p><a href=\"/s/{}/download\" rel=\"noreferrer\">Download</a>",
        html_escape(&link.name),
        kind_label,
        html_escape(&link.expires_at),
        if let Some(max) = link.max_downloads {
            format!("{} / {max}", link.downloads)
        } else {
            link.downloads.to_string()
        },
        html_escape(token),
    );
    page_body("Shared link", &inner)
}

fn password_html(token: &str, link: &LinkRecord, error: Option<&str>) -> String {
    let error_html = error
        .map(|e| format!("<p class=\"err\" role=\"alert\">{}</p>", html_escape(e)))
        .unwrap_or_default();
    let inner = format!(
        "<p><strong>{}</strong></p><p class=\"note\">This link is password protected.</p>{}<form method=\"post\" action=\"/s/{}\"><label for=\"share-password\">Password</label><input id=\"share-password\" name=\"password\" type=\"password\" autocomplete=\"off\" required><button type=\"submit\">Unlock</button></form>",
        html_escape(&link.name),
        error_html,
        html_escape(token),
    );
    page_body("Password required", &inner)
}

fn apply_common_headers(resp: &mut Response) {
    let headers = resp.headers_mut();
    headers.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    headers.insert(header::PRAGMA, HeaderValue::from_static("no-cache"));
    headers.insert(
        header::REFERRER_POLICY,
        HeaderValue::from_static("no-referrer"),
    );
    headers.insert(
        header::X_CONTENT_TYPE_OPTIONS,
        HeaderValue::from_static("nosniff"),
    );
    headers.insert(
        HeaderName::from_static("x-robots-tag"),
        HeaderValue::from_static("noindex, nofollow"),
    );
    headers.insert(header::X_FRAME_OPTIONS, HeaderValue::from_static("DENY"));
    if !headers.contains_key(header::CONTENT_SECURITY_POLICY) {
        headers.insert(
            header::CONTENT_SECURITY_POLICY,
            HeaderValue::from_static(
                "default-src 'none'; style-src 'unsafe-inline'; form-action 'self'; base-uri 'none'; frame-ancestors 'none'",
            ),
        );
    }
}

async fn share_headers(req: Request, next: Next) -> Response {
    let mut resp = next.run(req).await;
    apply_common_headers(&mut resp);
    resp
}

fn client_ip(state: &AppState, req: &Request) -> String {
    let peer = req
        .extensions()
        .get::<ConnectInfo<SocketAddr>>()
        .map(|info| info.0.ip());
    let trusted = match peer {
        Some(ip) => state.trusted_cidrs.iter().any(|cidr| cidr.contains(&ip)),
        // Direct test calls without ConnectInfo behave like a trusted local peer.
        None => true,
    };
    if trusted {
        if let Some(xff) = req
            .headers()
            .get("x-forwarded-for")
            .and_then(|v| v.to_str().ok())
        {
            if let Some(ip) = xff
                .split(',')
                .rev()
                .find_map(|part| part.trim().parse::<IpAddr>().ok())
            {
                return ip.to_string();
            }
        }
    }
    peer.map(|ip| ip.to_string())
        .unwrap_or_else(|| "127.0.0.1".to_string())
}

fn rate_limit_check(state: &AppState, ip: &str, token_hash: &str) -> Option<Response> {
    if !state.share_runtime.ip_limiter.allow(ip) {
        return Some(too_many_requests(
            60,
            "Too many requests from this address.",
        ));
    }
    if !state.share_runtime.link_limiter.allow(token_hash) {
        return Some(too_many_requests(60, "Too many requests for this link."));
    }
    None
}

struct Access {
    link: LinkRecord,
    dataset_name: String,
}

fn cookie_from_headers<'a>(headers: &'a HeaderMap, name: &str) -> Option<&'a str> {
    for value in headers.get_all(header::COOKIE) {
        let Ok(raw) = value.to_str() else {
            continue;
        };
        for pair in raw.split(';') {
            let pair = pair.trim();
            let Some((key, val)) = pair.split_once('=') else {
                continue;
            };
            if key.trim() == name {
                return Some(val.trim());
            }
        }
    }
    None
}

fn cookie_secret(state: &AppState) -> &str {
    &state.proxy_secret
}

fn unlock_cookie_value(state: &AppState, link: &LinkRecord) -> String {
    cookie_mac(
        cookie_secret(state),
        &format!("unlock:{}:{}:{}", link.id, link.expires_at, link.token_hash),
    )
}

fn session_cookie_value(state: &AppState, link: &LinkRecord, nonce: &str) -> String {
    cookie_mac(
        cookie_secret(state),
        &format!(
            "session:{}:{}:{}:{}",
            link.id, link.expires_at, link.token_hash, nonce
        ),
    )
}

/// Start a new counted download session for `link`, replacing any previous
/// session so an old session cookie cannot be reused after a new count.
fn new_download_session(
    state: &AppState,
    link: &LinkRecord,
    next_start: Option<u64>,
) -> Option<String> {
    let nonce = crate::share_links::generate_token().ok()?;
    let cookie = session_cookie_value(state, link, &nonce);
    let max_age = cookie_max_age(link);
    let mut sessions = state.share_runtime.download_sessions.lock().unwrap();
    if sessions.len() > 4096 {
        let now = std::time::Instant::now();
        sessions.retain(|_, session| session.expires_at > now);
    }
    sessions.insert(
        link.id.clone(),
        crate::share_links::DownloadSession {
            cookie: cookie.clone(),
            expires_at: std::time::Instant::now() + std::time::Duration::from_secs(max_age),
            next_start,
        },
    );
    Some(cookie)
}

fn unlock_valid(state: &AppState, headers: &HeaderMap, link: &LinkRecord) -> bool {
    if !link.has_password() {
        return true;
    }
    let Some(provided) = cookie_from_headers(headers, UNLOCK_COOKIE) else {
        return false;
    };
    constant_time_eq(provided, &unlock_cookie_value(state, link))
}

/// A Range continuation claimed atomically under the sessions lock. The
/// expected offset is cleared while the request is in flight so a concurrent
/// request with the same Range cannot also skip counting/limits.
struct ClaimedContinuation {
    cookie: String,
    previous: u64,
}

fn claim_continuation(
    state: &AppState,
    headers: &HeaderMap,
    link: &LinkRecord,
) -> Option<ClaimedContinuation> {
    let provided = cookie_from_headers(headers, SESSION_COOKIE)?;
    let start = range_start(headers)?;
    let mut sessions = state.share_runtime.download_sessions.lock().unwrap();
    let session = sessions.get_mut(&link.id)?;
    if session.expires_at <= std::time::Instant::now()
        || !constant_time_eq(provided, &session.cookie)
        || session.next_start != Some(start)
    {
        return None;
    }
    session.next_start = None;
    Some(ClaimedContinuation {
        cookie: provided.to_string(),
        previous: start,
    })
}

/// Finish a claimed continuation and set the next expected offset (derived
/// from the broker's Content-Range). Only touches the same session cookie.
fn finish_continuation(
    state: &AppState,
    link: &LinkRecord,
    claim: &ClaimedContinuation,
    next_start: Option<u64>,
) {
    let mut sessions = state.share_runtime.download_sessions.lock().unwrap();
    if let Some(session) = sessions.get_mut(&link.id) {
        if constant_time_eq(&claim.cookie, &session.cookie) {
            session.next_start = next_start;
        }
    }
}

/// Roll back a claimed continuation when the upstream request fails, so the
/// client can retry the same expected range.
fn rollback_continuation(state: &AppState, link: &LinkRecord, claim: &ClaimedContinuation) {
    let mut sessions = state.share_runtime.download_sessions.lock().unwrap();
    if let Some(session) = sessions.get_mut(&link.id) {
        if constant_time_eq(&claim.cookie, &session.cookie) && session.next_start.is_none() {
            session.next_start = Some(claim.previous);
        }
    }
}

/// Next expected continuation offset from a partial broker response.
fn next_offset_from_response(status: StatusCode, headers: &HeaderMap) -> Option<u64> {
    if status != StatusCode::PARTIAL_CONTENT {
        return None;
    }
    let raw = headers.get(header::CONTENT_RANGE)?.to_str().ok()?.trim();
    let rest = raw.strip_prefix("bytes ")?.trim();
    let (range, total) = rest.split_once('/')?;
    let (_start, end) = range.split_once('-')?;
    let end: u64 = end.trim().parse().ok()?;
    let next = end.checked_add(1)?;
    match total.trim().parse::<u64>() {
        Ok(total) if next >= total => None,
        _ => Some(next),
    }
}

fn cookie_max_age(link: &LinkRecord) -> u64 {
    chrono::DateTime::parse_from_rfc3339(&link.expires_at)
        .ok()
        .and_then(|expires| {
            expires
                .with_timezone(&chrono::Utc)
                .signed_duration_since(chrono::Utc::now())
                .num_seconds()
                .try_into()
                .ok()
        })
        .unwrap_or(60)
        .max(1)
}

fn set_cookie_header(name: &str, value: &str, token: &str, max_age: u64) -> Option<HeaderValue> {
    let cookie = format!(
        "{name}={value}; Path=/s/{token}; Max-Age={max_age}; HttpOnly; Secure; SameSite=Lax"
    );
    HeaderValue::from_str(&cookie).ok()
}

fn parse_form_password(body: &[u8]) -> Option<String> {
    let raw = std::str::from_utf8(body).ok()?;
    for pair in raw.split('&') {
        let (key, value) = pair.split_once('=').unwrap_or((pair, ""));
        if key == "password" {
            return Some(percent_decode(value));
        }
    }
    None
}

fn parse_json_password(body: &[u8]) -> Option<String> {
    let value: Value = serde_json::from_slice(body).ok()?;
    value
        .get("password")
        .and_then(Value::as_str)
        .map(str::to_string)
}

fn percent_decode(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            b'+' => {
                out.push(b' ');
                i += 1;
            }
            b'%' if i + 2 < bytes.len() => {
                let hex = std::str::from_utf8(&bytes[i + 1..i + 3]).ok();
                if let Some(byte) = hex.and_then(|h| u8::from_str_radix(h, 16).ok()) {
                    out.push(byte);
                    i += 3;
                } else {
                    out.push(bytes[i]);
                    i += 1;
                }
            }
            other => {
                out.push(other);
                i += 1;
            }
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// Parse the start offset of a single-range `Range: bytes=start-end` header.
/// Only a non-zero start counts as a continuation of an already-counted
/// download; `bytes=0-` is treated as a fresh download that counts/limits.
fn range_start(headers: &HeaderMap) -> Option<u64> {
    let raw = headers.get(header::RANGE)?.to_str().ok()?.trim();
    let spec = raw.strip_prefix("bytes=")?;
    let first = spec.split(',').next()?.trim();
    let start = first.split_once('-')?.0.trim();
    if start.is_empty() {
        return None;
    }
    start.parse::<u64>().ok()
}

/// Every access re-resolves the dataset GUID, re-resolves the creator through
/// the broker (as that uid), and checks the bound kind/inode/device. Any
/// failure returns `None`, which the caller renders as the generic 404.
async fn resolve_access(state: &AppState, token: &str) -> Option<Access> {
    if !state.node_settings.share_links().enabled {
        return None;
    }
    if state.share_links.require_loaded().is_err() {
        return None;
    }
    let link = state.share_links.find_by_token(token)?;
    if link.is_expired(chrono::Utc::now()) {
        return None;
    }
    let dataset = crate::server::file_api::resolve_dataset(state, &link.dataset)
        .await
        .ok()?;
    let client = state.files.as_ref()?;
    let body = j!({
        "uid": link.creator,
        "dataset": dataset.name,
        "path": link.path,
    });
    let stat = client
        .post_json_value("/api/v1/files/stat", &body)
        .await
        .ok()?;
    let (kind, inode, device, _) = broker_stat_fields(&stat)?;
    let kind_matches =
        (link.kind == "file" && kind == "file") || (link.kind == "folder" && kind == "dir");
    if !kind_matches || inode != link.inode || device != link.device {
        return None;
    }
    Some(Access {
        link,
        dataset_name: dataset.name,
    })
}

/// `GET /s/{token}` — landing page or password form.
pub async fn share_page(
    State(state): State<Arc<AppState>>,
    AxumPath(token): AxumPath<String>,
    req: Request,
) -> Response {
    let ip = client_ip(&state, &req);
    let token_hash = hash_token(&token);
    if let Some(resp) = rate_limit_check(&state, &ip, &token_hash) {
        return resp;
    }
    if !is_valid_token(&token) {
        return generic_not_found();
    }
    let Some(access) = resolve_access(&state, &token).await else {
        return generic_not_found();
    };
    if access.link.download_limit_reached() {
        return generic_not_found();
    }
    if access.link.has_password() && !unlock_valid(&state, req.headers(), &access.link) {
        return html_response(StatusCode::OK, password_html(&token, &access.link, None));
    }
    html_response(StatusCode::OK, landing_html(&token, &access.link))
}

/// `POST /s/{token}` — verify the optional password and set the per-link cookie.
pub async fn share_password_post(
    State(state): State<Arc<AppState>>,
    AxumPath(token): AxumPath<String>,
    req: Request,
) -> Response {
    let ip = client_ip(&state, &req);
    let token_hash = hash_token(&token);
    if let Some(resp) = rate_limit_check(&state, &ip, &token_hash) {
        return resp;
    }
    if !is_valid_token(&token) {
        return generic_not_found();
    }
    let backoff_key = password_backoff_key(&token_hash, &ip);
    if let Some(wait) = backoff_wait(&state, &backoff_key) {
        return too_many_requests(wait, "Too many incorrect attempts. Try again later.");
    }
    let body = match axum::body::to_bytes(req.into_body(), SHARE_PASSWORD_BODY_MAX).await {
        Ok(bytes) => bytes,
        Err(_) => return generic_not_found(),
    };
    let Some(access) = resolve_access(&state, &token).await else {
        return generic_not_found();
    };
    if access.link.download_limit_reached() {
        return generic_not_found();
    }
    if !access.link.has_password() {
        return generic_not_found();
    }
    let password = parse_form_password(&body).or_else(|| parse_json_password(&body));
    // Serialize attempts per (token_hash, ip) so concurrent guesses cannot all
    // pass the backoff check before any failure is recorded.
    let _attempt_guard = state
        .share_runtime
        .lock_password_attempt(&backoff_key)
        .await;
    if let Some(wait) = backoff_wait(&state, &backoff_key) {
        return too_many_requests(wait, "Too many incorrect attempts. Try again later.");
    }
    let Some(password) = password else {
        record_backoff_failure(&state, &backoff_key);
        return html_response(
            StatusCode::UNAUTHORIZED,
            password_html(&token, &access.link, Some("Incorrect password.")),
        );
    };
    let Some(encoded) = access.link.password_hash.clone() else {
        return generic_not_found();
    };
    let permit = match state.share_runtime.argon2.clone().try_acquire_owned() {
        Ok(permit) => permit,
        Err(_) => return too_many_requests(1, "Password verification is busy. Try again shortly."),
    };
    let candidate = password.clone();
    let valid = tokio::task::spawn_blocking(move || {
        let _permit = permit;
        verify_password(&candidate, &encoded)
    })
    .await
    .unwrap_or_default();
    if !valid {
        let delay = record_backoff_failure(&state, &backoff_key);
        if delay > 0 {
            return too_many_requests(delay, "Too many incorrect attempts. Try again later.");
        }
        return html_response(
            StatusCode::UNAUTHORIZED,
            password_html(&token, &access.link, Some("Incorrect password.")),
        );
    }
    state.share_runtime.password_backoff.reset(&backoff_key);
    let mut resp = html_response(StatusCode::OK, landing_html(&token, &access.link));
    if let Some(cookie) = set_cookie_header(
        UNLOCK_COOKIE,
        &unlock_cookie_value(&state, &access.link),
        &token,
        cookie_max_age(&access.link),
    ) {
        resp.headers_mut().append(header::SET_COOKIE, cookie);
    }
    resp
}

fn backoff_wait(state: &AppState, key: &str) -> Option<u64> {
    let wait = state.share_runtime.password_backoff.retry_after(key);
    (wait > 0).then_some(wait)
}

fn record_backoff_failure(state: &AppState, key: &str) -> u64 {
    state.share_runtime.password_backoff.record_failure(key)
}

/// `GET /s/{token}/download` — stream the bound file or folder ZIP.
pub async fn share_download(
    State(state): State<Arc<AppState>>,
    AxumPath(token): AxumPath<String>,
    req: Request,
) -> Response {
    let ip = client_ip(&state, &req);
    let is_head = req.method() == axum::http::Method::HEAD;
    let token_hash = hash_token(&token);
    if let Some(resp) = rate_limit_check(&state, &ip, &token_hash) {
        return resp;
    }
    if !is_valid_token(&token) {
        return generic_not_found();
    }
    let headers = req.headers().clone();
    let Some(access) = resolve_access(&state, &token).await else {
        return generic_not_found();
    };
    if !unlock_valid(&state, &headers, &access.link) {
        return generic_not_found();
    }
    let claimed = claim_continuation(&state, &headers, &access.link);
    if access.link.download_limit_reached() && claimed.is_none() {
        return generic_not_found();
    }
    let permit = match state.share_runtime.downloads.clone().try_acquire_owned() {
        Ok(permit) => permit,
        Err(_) => {
            if let Some(claim) = &claimed {
                rollback_continuation(&state, &access.link, claim);
            }
            return too_many_requests(5, "Too many downloads are running. Try again shortly.");
        }
    };
    let Some(client) = state.files.as_ref().cloned() else {
        if let Some(claim) = &claimed {
            rollback_continuation(&state, &access.link, claim);
        }
        return generic_not_found();
    };
    let url_path = format!(
        "/api/v1/files/download?uid={}&dataset={}&path={}&expectedInode={}&expectedDevice={}",
        crate::server::file_api::percent_encode_component(&access.link.creator),
        crate::server::file_api::percent_encode_component(&access.dataset_name),
        crate::server::file_api::percent_encode_component(&access.link.path),
        access.link.inode,
        access.link.device,
    );
    let mut forward: Vec<(&str, &str)> = Vec::new();
    let mut values = Vec::new();
    for (name, header_name) in [
        ("range", header::RANGE),
        ("if-none-match", header::IF_NONE_MATCH),
        ("if-range", header::IF_RANGE),
    ] {
        if let Some(v) = headers.get(&header_name).and_then(|v| v.to_str().ok()) {
            values.push((name, v.to_string()));
        }
    }
    for (name, value) in &values {
        forward.push((name, value.as_str()));
    }
    let upstream = match client.stream_get(&url_path, &forward).await {
        Ok(resp) => resp,
        Err(_) => {
            if let Some(claim) = &claimed {
                rollback_continuation(&state, &access.link, claim);
            }
            return generic_not_found();
        }
    };
    let status =
        StatusCode::from_u16(upstream.status().as_u16()).unwrap_or(StatusCode::BAD_GATEWAY);
    if !matches!(
        status,
        StatusCode::OK
            | StatusCode::PARTIAL_CONTENT
            | StatusCode::NOT_MODIFIED
            | StatusCode::RANGE_NOT_SATISFIABLE
    ) {
        // Only the stream statuses the files client accepts are served; every
        // other broker response is the same generic 404, and no failed
        // response consumes a download.
        if let Some(claim) = &claimed {
            rollback_continuation(&state, &access.link, claim);
        }
        return generic_not_found();
    }
    let mut out = Response::new(Body::empty());
    *out.status_mut() = status;
    let empty_body_status = matches!(
        status,
        StatusCode::NOT_MODIFIED | StatusCode::RANGE_NOT_SATISFIABLE
    );
    for name in [
        header::CONTENT_TYPE,
        header::CONTENT_LENGTH,
        header::CONTENT_RANGE,
        header::CONTENT_DISPOSITION,
        header::ACCEPT_RANGES,
        header::ETAG,
    ] {
        // 304/416 carry no body here, so an upstream Content-Length would
        // describe bytes this response never sends.
        if empty_body_status && name == header::CONTENT_LENGTH {
            continue;
        }
        if let Some(value) = upstream.headers().get(&name) {
            out.headers_mut().insert(name, value.clone());
        }
    }
    out.headers_mut().insert(
        header::X_CONTENT_TYPE_OPTIONS,
        HeaderValue::from_static("nosniff"),
    );
    out.headers_mut().insert(
        header::CONTENT_SECURITY_POLICY,
        HeaderValue::from_static("default-src 'none'; sandbox"),
    );
    if is_head || status == StatusCode::NOT_MODIFIED || status == StatusCode::RANGE_NOT_SATISFIABLE
    {
        // Neither a HEAD nor 304/416 serves a body first byte, so none counts
        // as a download.
        if let Some(claim) = &claimed {
            rollback_continuation(&state, &access.link, claim);
        }
        drop(permit);
        return out;
    }
    let next_start = next_offset_from_response(status, upstream.headers());
    let mut counted = false;
    if let Some(claim) = &claimed {
        finish_continuation(&state, &access.link, claim, next_start);
    } else {
        match state.share_links.count_download(&access.link.id) {
            Ok(DownloadStart::Counted(_)) => counted = true,
            Ok(DownloadStart::LimitReached) | Ok(DownloadStart::NotFound) => {
                return generic_not_found()
            }
            Err(_) => return generic_not_found(),
        }
    }
    if counted {
        if let Some(value) = new_download_session(&state, &access.link, next_start) {
            if let Some(cookie) =
                set_cookie_header(SESSION_COOKIE, &value, &token, cookie_max_age(&access.link))
            {
                out.headers_mut().append(header::SET_COOKIE, cookie);
            }
        }
    }
    if status != StatusCode::NOT_MODIFIED && status != StatusCode::RANGE_NOT_SATISFIABLE {
        let stream = upstream.bytes_stream().map(move |chunk| {
            // Keep the global download permit until the body finishes.
            let _keep = &permit;
            chunk.map_err(std::io::Error::other)
        });
        *out.body_mut() = Body::from_stream(stream);
    } else {
        drop(permit);
    }
    out
}

/// The fallback for every route/method on the share listener: generic 404.
pub async fn share_not_found() -> Response {
    generic_not_found()
}

/// The isolated `/s/*` router. It deliberately mounts only the share pages and
/// downloads: no `/api` routes, no SPA and no auth middlewares.
pub fn build_share_router(state: Arc<AppState>) -> Router {
    Router::new()
        .route("/s/{token}", get(share_page).post(share_password_post))
        .route("/s/{token}/download", get(share_download))
        .with_state(state)
        .fallback(share_not_found)
        .method_not_allowed_fallback(share_not_found)
        .layer(middleware::from_fn(share_headers))
}

// Re-exported for the main listener wiring and tests.
pub fn share_listen_addr() -> String {
    std::env::var("SHARE_LINKS_LISTEN").unwrap_or_else(|_| ":8081".to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::extract::ConnectInfo;
    use axum::http::Request;
    use std::net::SocketAddr;
    use tower::ServiceExt;

    fn signed(method: &str, uri: &str) -> axum::http::Request<Body> {
        Request::builder()
            .method(method)
            .uri(uri)
            .extension(ConnectInfo(SocketAddr::from(([127, 0, 0, 1], 5555u16))))
            .header(crate::auth::PROXY_SECRET_HEADER, "test-secret")
            .header("Remote-User", "alice")
            .header("Remote-Groups", "naslos_users")
            .header("content-type", "application/json")
            .body(Body::from("{}"))
            .unwrap()
    }

    #[tokio::test]
    async fn audit_unavailable_refuses_link_creation_fail_closed() {
        let state = AppState::for_test("test-secret");
        state
            .node_settings
            .update_share_links(crate::node_settings::ShareLinksSettings {
                enabled: true,
                public_reach: false,
                max_expiry_days: 90,
            })
            .unwrap();
        state.audit.fail_next_append();
        let state = Arc::new(state);
        let resp = crate::server::build_router(state.clone())
            .oneshot(signed("POST", "/api/share-links"))
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::SERVICE_UNAVAILABLE);
        let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
            .await
            .unwrap();
        let body: Value = serde_json::from_slice(&bytes).unwrap();
        assert!(body["error"]
            .as_str()
            .unwrap()
            .contains("audit unavailable"));
        assert_eq!(state.share_links.count_all(), 0);
    }

    #[tokio::test]
    async fn enabling_public_reach_is_refused_when_an_installed_app_uses_share() {
        let mut record = crate::apps::Record {
            name: "legacy-share".into(),
            base_domain: "example.test".into(),
            ..Default::default()
        };
        record.exposure.subdomain = "share".to_string();
        let manager = crate::apps::test_manager_with_dns("", vec![record], None, None, None);
        let mut state = AppState::for_test("test-secret");
        state.app_manager = Some(Arc::new(manager));
        let state = Arc::new(state);
        let body = r#"{"shareLinks":{"enabled":true,"publicReach":true}}"#;
        let req = Request::builder()
            .method("PUT")
            .uri("/api/system/settings")
            .extension(ConnectInfo(SocketAddr::from(([127, 0, 0, 1], 5555u16))))
            .header(crate::auth::PROXY_SECRET_HEADER, "test-secret")
            .header("Remote-User", "admin")
            .header("Remote-Groups", "naslos_admins")
            .header("content-type", "application/json")
            .body(Body::from(body))
            .unwrap();
        let resp = crate::server::build_router(state.clone())
            .oneshot(req)
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::CONFLICT);
        assert!(!state.node_settings.share_links().enabled);
        assert!(!state.node_settings.share_links().public_reach);
    }

    #[test]
    fn public_share_domain_selection_requires_public_app_records() {
        let mut domain = crate::certs::Domain {
            base_domain: "example.test".into(),
            dns_provider: "ovh".into(),
            primary: true,
            ..Default::default()
        };
        assert!(select_public_share_domain(&[domain.clone()]).is_none());
        domain.app_records_ddns_entry = Some("ddns-1".into());
        let selected = select_public_share_domain(&[domain.clone()]).unwrap();
        assert_eq!(selected.base_domain, "example.test");
        assert_eq!(public_share_host(&selected), "share.example.test");
        let mut unsupported = domain.clone();
        unsupported.base_domain = "other.test".into();
        unsupported.dns_provider = "rfc2136".into();
        assert!(select_public_share_domain(&[unsupported]).is_none());
    }
    #[tokio::test]
    async fn share_public_dns_cleanup_is_scoped_to_the_changed_domain() {
        let state = AppState::for_test("test-secret");
        let dns = crate::apps::DnsState {
            base_domain: "example.test".into(),
            fqdn: "share.example.test".into(),
            status: "ok".into(),
            ..Default::default()
        };
        state.share_links.set_public_dns(Some(dns)).unwrap();
        {
            let _guard = state.remote_access.lock_reconcile().await;
            remove_share_public_dns_for_domain_locked(&state, "other.test")
                .await
                .unwrap();
        }
        assert!(state.share_links.public_dns().is_some());
        {
            let _guard = state.remote_access.lock_reconcile().await;
            remove_share_public_dns_for_domain_locked(&state, "example.test")
                .await
                .unwrap();
        }
        assert!(state.share_links.public_dns().is_none());
    }
}
