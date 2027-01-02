//! Application authorization (FR-RBAC): role derivation from the trusted
//! `Remote-Groups` header and the per-route minimum-role table.
//!
//! Phase 2 is deliberately behavior-preserving: every existing owner route is
//! classified `Admin`, so `naslos_admins` keeps its full surface and the
//! baseline (`naslos_users`) keeps answering `403`. Operator/read-only route
//! delegation is Phase 4 and changes only the `minimum` values in
//! [`ROUTES`](static@ROUTES); the middleware and the contract tests stay put.
//!
//! Roles are derived per request from `Remote-Groups`, which `require_auth`
//! only accepts through the SEC-3/SEC-10 proxy gate. Nothing else (email,
//! display name, path, query, body or a client-supplied header) grants a
//! role, and the result is never cached.

use axum::extract::{Request, State};
use axum::http::{Method, StatusCode};
use axum::middleware::Next;
use axum::response::Response;

/// The privileged role hierarchy. The authenticated baseline is below every
/// privileged role; it is not itself a privileged role.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, serde::Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum Role {
    Baseline,
    ReadOnly,
    Operator,
    Admin,
}

impl Role {
    pub fn as_str(self) -> &'static str {
        match self {
            Role::Baseline => "baseline",
            Role::ReadOnly => "read-only",
            Role::Operator => "operator",
            Role::Admin => "admin",
        }
    }

    /// Whether this role satisfies the required minimum. Roles are ordered, so
    /// a higher role is always a superset of the lower ones.
    pub fn allows(self, minimum: Role) -> bool {
        self >= minimum
    }
}

/// Derive the effective role from the trusted group list. Precedence is
/// admin, then operator, then read-only; every other group (including
/// `naslos_users`) is the authenticated baseline. Matching is
/// case-insensitive.
pub fn role_for_groups(groups: &[String]) -> Role {
    let has = |group: &str| groups.iter().any(|g| g.eq_ignore_ascii_case(group));
    if has("naslos_admins") {
        Role::Admin
    } else if has("naslos_operators") {
        Role::Operator
    } else if has("naslos_readonly") {
        Role::ReadOnly
    } else {
        Role::Baseline
    }
}

/// One `(method, path)` entry in the authoritative route table.
#[derive(Debug, Clone, Copy)]
pub struct RouteRule {
    pub method: &'static str,
    pub path: &'static str,
    pub minimum: Role,
}

const BASELINE: Role = Role::Baseline;
const READ_ONLY: Role = Role::ReadOnly;
const OPERATOR: Role = Role::Operator;
const ADMIN: Role = Role::Admin;

macro_rules! route {
    ($method:literal, $path:literal, $role:ident) => {
        RouteRule {
            method: $method,
            path: $path,
            minimum: $role,
        }
    };
}

/// The authoritative `(method, path) → minimum role` table for every route on
/// the authenticated router. Literal paths are listed before a parameterized
/// path that could also match them (the same order as the router).
///
/// **Phase 2:** every owner route is `Admin`; only the user routes are
/// `Baseline`. Phase 4 lowers individual entries to `ReadOnly`/`Operator` with
/// tests, never by an implicit default.
pub static ROUTES: &[RouteRule] = &[
    // Auth-but-not-admin.
    route!("GET", "/api/auth/me", BASELINE),
    route!("GET", "/api/dashboard", BASELINE),
    route!("GET", "/api/metrics", BASELINE),
    // Self-service account: the caller changes only their own password, so the
    // route is reachable by the authenticated baseline (FR-IDN-19).
    route!("PUT", "/api/account/password", BASELINE),
    // Per-user interface preference: the caller's own uid only (FR-EASY-03).
    route!("GET", "/api/account/preferences", BASELINE),
    route!("PUT", "/api/account/preferences", BASELINE),
    // First-run setup state: every signed-in user may read it so the shell can
    // redirect an admin and show non-admins the setup-in-progress page; the
    // writes are admin-only and audited (FR-EASY-02).
    route!("GET", "/api/setup/state", BASELINE),
    // File browser (FR-FILE-08): signed-in baseline; every file route is also
    // refused for MCP tokens in the handlers (they have no POSIX identity).
    route!("GET", "/api/files/roots", BASELINE),
    // User-facing search and cited Ask (FR-RAG-16/18): signed-in baseline.
    route!("POST", "/api/search", BASELINE),
    route!("POST", "/api/search/ask", BASELINE),
    route!("GET", "/api/files/list", BASELINE),
    route!("GET", "/api/files/stat", BASELINE),
    route!("GET", "/api/files/download", BASELINE),
    route!("GET", "/api/files/preview", BASELINE),
    route!("POST", "/api/files/mkdir", BASELINE),
    route!("POST", "/api/files/rename", BASELINE),
    route!("POST", "/api/files/move", BASELINE),
    route!("POST", "/api/files/copy", BASELINE),
    route!("POST", "/api/files/delete", BASELINE),
    route!("GET", "/api/files/trash", BASELINE),
    route!("POST", "/api/files/trash/restore", BASELINE),
    route!("POST", "/api/files/trash/empty", BASELINE),
    route!("POST", "/api/files/upload/begin", BASELINE),
    route!("PUT", "/api/files/upload/{sessionId}/chunk", BASELINE),
    route!("POST", "/api/files/upload/{sessionId}/commit", BASELINE),
    route!("DELETE", "/api/files/upload/{sessionId}", BASELINE),
    route!("GET", "/api/files/jobs", BASELINE),
    route!("GET", "/api/files/jobs/{id}", BASELINE),
    route!("DELETE", "/api/files/jobs/{id}", BASELINE),
    // Share links (FR-LINK-08): signed-in baseline; ownership is enforced in
    // the handlers (admins see/revoke all).
    route!("GET", "/api/share-links", BASELINE),
    route!("POST", "/api/share-links", BASELINE),
    route!("DELETE", "/api/share-links/{id}", BASELINE),
    route!("PUT", "/api/setup/steps/{step}", ADMIN),
    route!("POST", "/api/setup/complete", ADMIN),
    route!("POST", "/api/setup/rerun", ADMIN),
    route!("GET", "/api/reports", READ_ONLY),
    route!("GET", "/api/reports/series", READ_ONLY),
    route!("GET", "/api/metrics/prometheus", READ_ONLY),
    // App catalog and installed apps. Literal routes before `{name}`.
    route!("GET", "/api/catalog", READ_ONLY),
    route!("GET", "/api/catalog/{name}", READ_ONLY),
    route!("GET", "/api/apps", READ_ONLY),
    route!("POST", "/api/apps", OPERATOR),
    route!("GET", "/api/apps/jobs", READ_ONLY),
    route!("GET", "/api/apps/jobs/{id}", READ_ONLY),
    route!("GET", "/api/apps/updates", READ_ONLY),
    route!("GET", "/api/apps/usage", READ_ONLY),
    route!("GET", "/api/apps/namespaces", READ_ONLY),
    route!("PUT", "/api/apps/namespaces", ADMIN),
    route!("GET", "/api/apps/{name}", READ_ONLY),
    route!("PUT", "/api/apps/{name}", OPERATOR),
    route!("DELETE", "/api/apps/{name}", ADMIN),
    route!("GET", "/api/apps/{name}/exposure", READ_ONLY),
    route!("PUT", "/api/apps/{name}/exposure", ADMIN),
    route!("POST", "/api/apps/{name}/dns/reconcile", OPERATOR),
    route!("GET", "/api/apps/{name}/services", READ_ONLY),
    route!("GET", "/api/apps/{name}/pods", READ_ONLY),
    route!("GET", "/api/apps/{name}/quota", READ_ONLY),
    route!("POST", "/api/apps/{name}/start", OPERATOR),
    route!("POST", "/api/apps/{name}/stop", OPERATOR),
    // Chart sources.
    route!("GET", "/api/sources", READ_ONLY),
    route!("POST", "/api/sources", ADMIN),
    route!("POST", "/api/sources/refresh", OPERATOR),
    route!("GET", "/api/sources/{name}", READ_ONLY),
    route!("DELETE", "/api/sources/{name}", ADMIN),
    // Domains and certificates.
    route!("GET", "/api/domains", READ_ONLY),
    route!("POST", "/api/domains", ADMIN),
    route!("GET", "/api/domains/{name}/certificate", READ_ONLY),
    route!("POST", "/api/domains/{name}/sso", ADMIN),
    route!("GET", "/api/domains/{name}", READ_ONLY),
    route!("PUT", "/api/domains/{name}", ADMIN),
    route!("DELETE", "/api/domains/{name}", ADMIN),
    // DNS providers and dynamic DNS.
    route!("GET", "/api/providers", READ_ONLY),
    route!("GET", "/api/ddns", READ_ONLY),
    route!("POST", "/api/ddns", ADMIN),
    route!("POST", "/api/ddns/{id}/run", OPERATOR),
    route!("GET", "/api/ddns/{id}", READ_ONLY),
    route!("PUT", "/api/ddns/{id}", ADMIN),
    route!("DELETE", "/api/ddns/{id}", ADMIN),
    // System.
    route!("GET", "/api/system/version", READ_ONLY),
    // AI model connections (FR-RAG): admin-only; also refused for MCP tokens.
    route!("GET", "/api/ai/connections", ADMIN),
    route!("POST", "/api/ai/connections", ADMIN),
    route!("POST", "/api/ai/connections/test", ADMIN),
    route!("PUT", "/api/ai/connections/{id}", ADMIN),
    route!("DELETE", "/api/ai/connections/{id}", ADMIN),
    route!("POST", "/api/ai/connections/{id}/test", ADMIN),
    // Per-dataset indexing settings and index control (FR-RAG-05/06, C2).
    route!("GET", "/api/ai/datasets", ADMIN),
    route!("GET", "/api/ai/datasets/{id}", ADMIN),
    route!("PUT", "/api/ai/datasets/{id}", ADMIN),
    route!("POST", "/api/ai/datasets/{id}/dry-scan", ADMIN),
    route!("POST", "/api/ai/datasets/{id}/rescan", ADMIN),
    route!("DELETE", "/api/ai/datasets/{id}/index", ADMIN),
    route!("GET", "/api/system/settings", ADMIN),
    route!("PUT", "/api/system/settings", ADMIN),
    route!("POST", "/api/system/ups/test", ADMIN),
    route!("POST", "/api/system/ups/cancel", ADMIN),
    // The dashboard UPS card is shown to every signed-in user; the status is
    // secret-free (no host, port or credential) so it is baseline-readable.
    route!("GET", "/api/system/ups/status", BASELINE),
    route!("GET", "/api/system/config/export", ADMIN),
    route!("POST", "/api/system/config/import", ADMIN),
    route!("POST", "/api/system/dr/backup", ADMIN),
    route!("GET", "/api/system/dr/backups", ADMIN),
    route!("POST", "/api/system/dr/restore", ADMIN),
    route!("PUT", "/api/system/dr/ack", ADMIN),
    route!("GET", "/api/system/updates", READ_ONLY),
    route!("POST", "/api/system/updates/check", OPERATOR),
    route!("POST", "/api/system/reboot", ADMIN),
    route!("POST", "/api/system/shutdown", ADMIN),
    route!("POST", "/api/system/operations", ADMIN),
    route!("GET", "/api/system/operations/current", READ_ONLY),
    // Disks and pools.
    route!("GET", "/api/disks", READ_ONLY),
    route!("GET", "/api/disks/health", READ_ONLY),
    route!("POST", "/api/disks/selftest", OPERATOR),
    route!("POST", "/api/disks/recommend", READ_ONLY),
    // Guided storage setup (FR-SETUP): planner, consent-bound apply job and
    // job polling. Admin-only; D10 (Easy mode composes the UI only) keeps the
    // API and RBAC unchanged.
    route!("POST", "/api/setup/plan", ADMIN),
    route!("POST", "/api/setup/apply", ADMIN),
    route!("GET", "/api/setup/jobs", ADMIN),
    route!("GET", "/api/setup/jobs/{id}", ADMIN),
    route!("GET", "/api/volumes/zfs", READ_ONLY),
    route!("POST", "/api/volumes/zfs", ADMIN),
    route!("GET", "/api/volumes/zfs/arc", READ_ONLY),
    route!("PUT", "/api/volumes/zfs/arc", ADMIN),
    route!("GET", "/api/volumes/zfs/import", READ_ONLY),
    route!("POST", "/api/volumes/zfs/import", ADMIN),
    route!("GET", "/api/volumes/zfs/{pool}/health", READ_ONLY),
    route!("POST", "/api/volumes/zfs/{pool}/scrub", OPERATOR),
    route!("POST", "/api/volumes/zfs/{pool}/devices", ADMIN),
    route!("POST", "/api/volumes/zfs/{pool}/raidz/expand", ADMIN),
    route!("POST", "/api/volumes/zfs/{pool}/spares", ADMIN),
    route!("DELETE", "/api/volumes/zfs/{pool}/spares", ADMIN),
    route!("POST", "/api/volumes/zfs/{pool}/cache", ADMIN),
    route!("DELETE", "/api/volumes/zfs/{pool}/cache", ADMIN),
    route!("GET", "/api/volumes/zfs/{pool}/spare-autoreplace", ADMIN),
    route!("PUT", "/api/volumes/zfs/{pool}/spare-autoreplace", ADMIN),
    route!("POST", "/api/volumes/zfs/{pool}/special", ADMIN),
    route!("POST", "/api/volumes/zfs/{pool}/log", ADMIN),
    route!("DELETE", "/api/volumes/zfs/{pool}/log", ADMIN),
    route!("POST", "/api/volumes/zfs/{pool}/replace", ADMIN),
    route!("POST", "/api/volumes/zfs/{pool}/offline", ADMIN),
    route!("POST", "/api/volumes/zfs/{pool}/online", ADMIN),
    route!("POST", "/api/volumes/zfs/{pool}/attach", ADMIN),
    route!("POST", "/api/volumes/zfs/{pool}/detach", ADMIN),
    route!("GET", "/api/volumes/zfs/{pool}", READ_ONLY),
    route!("DELETE", "/api/volumes/zfs/{pool}", ADMIN),
    // Storage schedules, replication, datasets and zvols.
    route!("GET", "/api/storage/schedules", READ_ONLY),
    route!("POST", "/api/storage/schedules", OPERATOR),
    route!("DELETE", "/api/storage/schedules", OPERATOR),
    route!("POST", "/api/replication/send", OPERATOR),
    route!("GET", "/api/replication/jobs", READ_ONLY),
    route!("GET", "/api/replication/jobs/{id}", READ_ONLY),
    route!("DELETE", "/api/replication/jobs/{id}", OPERATOR),
    route!("GET", "/api/datasets", READ_ONLY),
    route!("POST", "/api/datasets", ADMIN),
    route!("DELETE", "/api/datasets", ADMIN),
    route!("GET", "/api/datasets/keystatus", READ_ONLY),
    route!("POST", "/api/datasets/unlock", ADMIN),
    route!("POST", "/api/datasets/lock", ADMIN),
    route!("POST", "/api/datasets/change-key", ADMIN),
    // Dataset lifecycle (FR-STO-17…20). Snapshot create/delete/hold/release
    // are delegated to Operator; destructive rollback/clone/promote/PUT stay
    // Admin-only.
    route!("GET", "/api/datasets/{name}/snapshots", READ_ONLY),
    route!("POST", "/api/datasets/{name}/snapshots", OPERATOR),
    route!(
        "DELETE",
        "/api/datasets/{name}/snapshots/{snapshot}",
        OPERATOR
    ),
    route!(
        "POST",
        "/api/datasets/{name}/snapshots/{snapshot}/hold",
        OPERATOR
    ),
    route!(
        "POST",
        "/api/datasets/{name}/snapshots/{snapshot}/release",
        OPERATOR
    ),
    route!("POST", "/api/datasets/{name}/rollback", ADMIN),
    route!("POST", "/api/datasets/{name}/clone", ADMIN),
    route!("POST", "/api/datasets/{name}/promote", ADMIN),
    // Per-user / per-group quotas (FR-QUO).
    route!("GET", "/api/datasets/quotas", READ_ONLY),
    route!("PUT", "/api/datasets/quotas", ADMIN),
    route!("DELETE", "/api/datasets/quotas", ADMIN),
    route!("PUT", "/api/datasets/{name}", ADMIN),
    route!("GET", "/api/zvols", READ_ONLY),
    route!("POST", "/api/zvols", ADMIN),
    route!("PUT", "/api/zvols", ADMIN),
    route!("DELETE", "/api/zvols", ADMIN),
    route!("GET", "/api/datasets/registry", READ_ONLY),
    route!("POST", "/api/datasets/registry", ADMIN),
    route!("DELETE", "/api/datasets/registry/{name}", ADMIN),
    // Virtual machines and the image library.
    route!("GET", "/api/virt/capabilities", READ_ONLY),
    route!("GET", "/api/virt/vms", READ_ONLY),
    route!("POST", "/api/virt/vms", ADMIN),
    route!("GET", "/api/virt/vms/{name}", READ_ONLY),
    route!("PUT", "/api/virt/vms/{name}", ADMIN),
    route!("DELETE", "/api/virt/vms/{name}", ADMIN),
    route!("POST", "/api/virt/vms/{name}/start", OPERATOR),
    route!("POST", "/api/virt/vms/{name}/stop", OPERATOR),
    route!("POST", "/api/virt/vms/{name}/force-stop", ADMIN),
    route!("POST", "/api/virt/vms/{name}/restart", OPERATOR),
    route!("POST", "/api/virt/vms/{name}/disk/import", ADMIN),
    route!("GET", "/api/virt/vms/{name}/disk/export", ADMIN),
    route!("GET", "/api/virt/vms/{name}/snapshots", READ_ONLY),
    route!("POST", "/api/virt/vms/{name}/snapshots", OPERATOR),
    route!(
        "POST",
        "/api/virt/vms/{name}/snapshots/{snap}/restore",
        ADMIN
    ),
    route!("GET", "/api/virt/images", READ_ONLY),
    route!("POST", "/api/virt/images/upload", ADMIN),
    route!("DELETE", "/api/virt/images/upload", ADMIN),
    route!("POST", "/api/virt/images/import", ADMIN),
    route!("DELETE", "/api/virt/images/{name}", ADMIN),
    // WebSockets and pods.
    route!("GET", "/api/ws/vm/{name}/vnc", ADMIN),
    route!("GET", "/api/ws/logs", ADMIN),
    route!("GET", "/api/ws/exec", ADMIN),
    route!("GET", "/api/pods", ADMIN),
    route!("GET", "/api/namespaces", ADMIN),
    // Shares. Literal routes before `{name}`.
    route!("GET", "/api/shares", READ_ONLY),
    route!("POST", "/api/shares", OPERATOR),
    // Easy-mode Folders compose dataset/share/ACL/schedule operations.
    route!("GET", "/api/folders", READ_ONLY),
    route!("POST", "/api/folders", OPERATOR),
    route!("DELETE", "/api/folders/{name}", ADMIN),
    route!("GET", "/api/shares/paths", READ_ONLY),
    route!("GET", "/api/shares/folders", READ_ONLY),
    route!("POST", "/api/shares/folders", OPERATOR),
    route!("DELETE", "/api/shares/folders", OPERATOR),
    route!("GET", "/api/shares/status", READ_ONLY),
    route!("GET", "/api/shares/acl", READ_ONLY),
    route!("PUT", "/api/shares/acl", ADMIN),
    route!("GET", "/api/shares/acl/presets", READ_ONLY),
    route!("GET", "/api/shares/acl/type", READ_ONLY),
    route!("POST", "/api/shares/acl/type", ADMIN),
    route!("POST", "/api/shares/apply", OPERATOR),
    route!("PUT", "/api/shares/apply", OPERATOR),
    route!("GET", "/api/shares/config/samba", READ_ONLY),
    route!("GET", "/api/shares/config/nfs", READ_ONLY),
    route!("GET", "/api/shares/{name}", READ_ONLY),
    route!("PUT", "/api/shares/{name}", OPERATOR),
    route!("DELETE", "/api/shares/{name}", OPERATOR),
    route!("GET", "/api/shares/{name}/acl", READ_ONLY),
    route!("PUT", "/api/shares/{name}/acl", ADMIN),
    route!("POST", "/api/shares/{name}/acl/preview", READ_ONLY),
    // Notifications and alerts.
    route!("GET", "/api/notifications", ADMIN),
    route!("PUT", "/api/notifications", ADMIN),
    route!("POST", "/api/notifications/test", ADMIN),
    route!("GET", "/api/notifications/webhook", ADMIN),
    route!("PUT", "/api/notifications/webhook", ADMIN),
    route!("DELETE", "/api/notifications/webhook", ADMIN),
    route!("POST", "/api/notifications/webhook/test", ADMIN),
    route!("GET", "/api/notifications/smtp", ADMIN),
    route!("PUT", "/api/notifications/smtp", ADMIN),
    route!("DELETE", "/api/notifications/smtp", ADMIN),
    route!("POST", "/api/notifications/smtp/test", ADMIN),
    route!("GET", "/api/notifications/syslog", ADMIN),
    route!("PUT", "/api/notifications/syslog", ADMIN),
    route!("DELETE", "/api/notifications/syslog", ADMIN),
    route!("POST", "/api/notifications/syslog/test", ADMIN),
    route!("GET", "/api/notifications/policy", ADMIN),
    route!("PUT", "/api/notifications/policy", ADMIN),
    // Host network.
    route!("GET", "/api/network", READ_ONLY),
    route!("POST", "/api/network/changes", ADMIN),
    route!("POST", "/api/network/changes/{id}/revert", ADMIN),
    route!("GET", "/api/network/changes/{id}", READ_ONLY),
    // Buddy owner surfaces.
    route!("GET", "/api/buddy/status", READ_ONLY),
    route!("GET", "/api/buddy/peers", READ_ONLY),
    route!("POST", "/api/buddy/peers", ADMIN),
    route!("DELETE", "/api/buddy/peers", ADMIN),
    route!("GET", "/api/buddy/identity", ADMIN),
    route!("POST", "/api/buddy/identity", ADMIN),
    route!("POST", "/api/buddy/send", OPERATOR),
    route!("POST", "/api/buddy/restore", ADMIN),
    route!("GET", "/api/buddy/jobs", READ_ONLY),
    route!("GET", "/api/buddy/jobs/{id}", READ_ONLY),
    route!("DELETE", "/api/buddy/jobs/{id}", OPERATOR),
    route!("GET", "/api/buddy/schedules", READ_ONLY),
    route!("POST", "/api/buddy/schedules", OPERATOR),
    route!("DELETE", "/api/buddy/schedules", OPERATOR),
    // Cloud backup (FR-REP-11/12/13): literal `/test` before `{id}`.
    route!("GET", "/api/cloud/destinations", READ_ONLY),
    route!("POST", "/api/cloud/destinations", ADMIN),
    route!("POST", "/api/cloud/destinations/{id}/test", OPERATOR),
    route!("GET", "/api/cloud/destinations/{id}", READ_ONLY),
    route!("PUT", "/api/cloud/destinations/{id}", ADMIN),
    route!("DELETE", "/api/cloud/destinations/{id}", ADMIN),
    route!("POST", "/api/cloud/send", OPERATOR),
    route!("POST", "/api/cloud/restore", ADMIN),
    route!("POST", "/api/cloud/verify", OPERATOR),
    route!("GET", "/api/cloud/jobs", READ_ONLY),
    route!("GET", "/api/cloud/jobs/{id}", READ_ONLY),
    route!("DELETE", "/api/cloud/jobs/{id}", OPERATOR),
    route!("GET", "/api/cloud/chains", READ_ONLY),
    route!("GET", "/api/cloud/schedules", READ_ONLY),
    route!("POST", "/api/cloud/schedules", OPERATOR),
    route!("DELETE", "/api/cloud/schedules", OPERATOR),
    // Identity. Listings stay admin in Phase 2; every mutation is owner-only.
    route!("GET", "/api/users", ADMIN),
    route!("POST", "/api/users", ADMIN),
    route!("GET", "/api/users/{uid}", ADMIN),
    route!("PUT", "/api/users/{uid}", ADMIN),
    route!("DELETE", "/api/users/{uid}", ADMIN),
    route!("POST", "/api/users/{uid}/password", ADMIN),
    route!("POST", "/api/users/{uid}/enable", ADMIN),
    route!("POST", "/api/users/{uid}/disable", ADMIN),
    route!("POST", "/api/users/{uid}/{action}", ADMIN),
    route!("GET", "/api/groups", ADMIN),
    route!("POST", "/api/groups", ADMIN),
    route!("GET", "/api/groups/{cn}", ADMIN),
    route!("PUT", "/api/groups/{cn}", ADMIN),
    route!("DELETE", "/api/groups/{cn}", ADMIN),
    // MCP settings and tokens.
    route!("GET", "/api/mcp", ADMIN),
    route!("PUT", "/api/mcp", ADMIN),
    route!("POST", "/api/mcp/tokens", ADMIN),
    route!("DELETE", "/api/mcp/tokens/{id}", ADMIN),
    // Audit trail (FR-AUD-09). Admin-only; every operation is audited.
    route!("GET", "/api/audit", ADMIN),
    route!("GET", "/api/audit/verify", ADMIN),
    route!("GET", "/api/audit/export", ADMIN),
    // NetBird remote access (FR-NB). Admin-only and audited; the PUT body
    // carries a setup key that the audit log never records.
    route!("GET", "/api/remote-access/netbird", ADMIN),
    route!("PUT", "/api/remote-access/netbird", ADMIN),
    route!("DELETE", "/api/remote-access/netbird", ADMIN),
];

/// Whether `template` matches the concrete `path`. Supports `{param}` segments
/// and a terminal `{*rest}` catch-all, mirroring the axum route syntax used in
/// `server/mod.rs`.
fn path_matches(template: &str, path: &str) -> bool {
    let template: Vec<&str> = trim_path(template);
    let actual: Vec<&str> = trim_path(path);
    for (index, segment) in template.iter().enumerate() {
        if let Some(rest) = segment.strip_prefix("{*") {
            // `{*rest}` matches one or more remaining segments.
            return rest.ends_with('}') && actual.len() > index;
        }
        if index >= actual.len() {
            return false;
        }
        if segment.starts_with('{') && segment.ends_with('}') {
            if actual[index].is_empty() {
                return false;
            }
            continue;
        }
        if *segment != actual[index] {
            return false;
        }
    }
    actual.len() == template.len()
}

fn trim_path(path: &str) -> Vec<&str> {
    let path = path.split_once('?').map(|(path, _)| path).unwrap_or(path);
    path.trim_matches('/')
        .split('/')
        .filter(|segment| !segment.is_empty())
        .collect()
}

/// Middleware enforcing the per-route minimum role. It runs after
/// `require_auth` (a missing identity stays `401`) and before the handler; an
/// authenticated user with an insufficient role gets the existing JSON
/// `"Forbidden"` body with `403`.
///
/// A denied **safe** method (GET/HEAD/OPTIONS) is recorded as a durable
/// `denied`/`role` audit end record; unsafe methods are already covered by the
/// audit middleware's begin/end pair (R-027-core).
pub async fn require_role(
    State(state): State<std::sync::Arc<crate::state::AppState>>,
    mut req: Request,
    next: Next,
) -> Response {
    let Some(user) = crate::auth::user_from_request(&req) else {
        return crate::auth::unauthorized();
    };
    let minimum = minimum_role(req.method(), req.uri().path());
    let role = role_for_groups(&user.groups);
    // Stash the effective role for handlers that only need it for audit or
    // presentation. Enforcement stays in this middleware.
    req.extensions_mut().insert(role);
    if !role.allows(minimum) {
        if !is_unsafe(req.method()) {
            crate::audit::record_role_denied(&state, &user, req.method(), req.uri().path()).await;
        }
        return crate::json(StatusCode::FORBIDDEN, serde_json::json!("Forbidden"));
    }
    next.run(req).await
}

/// Whether a request must produce a durable begin/end pair: everything unsafe
/// plus the security-relevant audit reads (FR-AUD-09).
pub fn is_unsafe(method: &Method) -> bool {
    !matches!(*method, Method::GET | Method::HEAD | Method::OPTIONS)
}

/// The explicit rule for `(method, path)`, if the table has one.
///
/// `HEAD`/`OPTIONS` follow the path's `GET` rule: they are safe methods and no
/// route declares a different role for them.
pub fn route_rule(method: &Method, path: &str) -> Option<&'static RouteRule> {
    let lookup = if matches!(method.as_str(), "HEAD" | "OPTIONS") {
        "GET"
    } else {
        method.as_str()
    };
    ROUTES
        .iter()
        .find(|rule| rule.method == lookup && path_matches(rule.path, path))
}

/// The minimum role for a request. Deny-by-default: an unknown path or an
/// unclassified method is `Admin`, never public or read-only.
pub fn minimum_role(method: &Method, path: &str) -> Role {
    route_rule(method, path)
        .map(|rule| rule.minimum)
        .unwrap_or(Role::Admin)
}

/// The canonical route template for a request, used for audit aggregation.
/// Unknown paths map onto the `/api/{*rest}` catch-all.
pub fn route_template(method: &Method, path: &str) -> &'static str {
    route_rule(method, path)
        .map(|rule| rule.path)
        .or_else(|| {
            trim_path(path)
                .first()
                .filter(|first| **first == "api")
                .map(|_| "/api/{*rest}")
        })
        .unwrap_or("/api/{*rest}")
}

/// Whether the table explicitly classifies this `(method, path)`. Contract
/// tests use this to fail when a route is added without a classification,
/// even though the runtime default is a safe `Admin`.
pub fn is_explicitly_classified(method: &Method, path: &str) -> bool {
    route_rule(method, path).is_some()
}

/// Stable dotted action name for the audit record (`share.create`,
/// `system.reboot`). Derived from the route template only, never from a body
/// or query string.
pub fn action_name(method: &Method, template: &str) -> String {
    let mut parts: Vec<&str> = trim_path(template)
        .into_iter()
        .filter(|segment| *segment != "api")
        .filter(|segment| !(segment.starts_with('{') && segment.ends_with('}')))
        .filter(|segment| !segment.starts_with("{*"))
        .collect();
    if parts.is_empty() {
        parts.push("api");
    }
    let base = parts.join(".");
    let last = parts.last().copied().unwrap_or_default();
    if is_action_verb(last) {
        return base;
    }
    let suffix = match method.as_str() {
        "GET" => "read",
        "POST" => "create",
        "PUT" | "PATCH" => "update",
        "DELETE" => "delete",
        _ => "request",
    };
    format!("{base}.{suffix}")
}

fn is_action_verb(segment: &str) -> bool {
    matches!(
        segment,
        "apply"
            | "attach"
            | "begin"
            | "commit"
            | "copy"
            | "delete"
            | "empty"
            | "mkdir"
            | "move"
            | "rename"
            | "check"
            | "complete"
            | "detach"
            | "disable"
            | "enable"
            | "expand"
            | "dry-scan"
            | "force-stop"
            | "import"
            | "rescan"
            | "offline"
            | "online"
            | "password"
            | "plan"
            | "prune"
            | "reboot"
            | "reconcile"
            | "refresh"
            | "replace"
            | "rerun"
            | "restore"
            | "revert"
            | "run"
            | "scrub"
            | "send"
            | "sso"
            | "start"
            | "stop"
            | "test"
            | "upload"
            | "verify"
    )
}

/// The first path parameter's concrete value: the resolved target
/// (share/app/VM/user/pool name). `None` for collection routes.
pub fn action_target(template: &str, path: &str) -> Option<String> {
    let template = trim_path(template);
    let actual = trim_path(path);
    for (index, segment) in template.iter().enumerate() {
        if segment.starts_with('{') && segment.ends_with('}') && !segment.starts_with("{*") {
            return actual.get(index).map(|value| (*value).to_string());
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    fn groups(raw: &[&str]) -> Vec<String> {
        raw.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn role_precedence_is_admin_operator_readonly() {
        assert_eq!(role_for_groups(&groups(&["naslos_admins"])), Role::Admin);
        assert_eq!(
            role_for_groups(&groups(&["naslos_users", "naslos_operators"])),
            Role::Operator
        );
        assert_eq!(
            role_for_groups(&groups(&["naslos_users", "naslos_readonly"])),
            Role::ReadOnly
        );
        assert_eq!(
            role_for_groups(&groups(&[
                "naslos_readonly",
                "naslos_operators",
                "naslos_admins"
            ])),
            Role::Admin
        );
        assert_eq!(
            role_for_groups(&groups(&["NASLOS_ADMINS"])),
            Role::Admin,
            "group matching is case-insensitive"
        );
    }

    #[test]
    fn naslos_users_stays_baseline() {
        assert_eq!(role_for_groups(&groups(&["naslos_users"])), Role::Baseline);
        assert_eq!(role_for_groups(&groups(&[])), Role::Baseline);
        assert_eq!(
            role_for_groups(&groups(&["naslos_readonly_extra"])),
            Role::Baseline,
            "a look-alike group must not grant a role"
        );
    }

    #[test]
    fn role_mapping_ignores_untrusted_identity_sources() {
        // Only group names count; an email or display name cannot carry a role.
        assert_eq!(
            role_for_groups(&groups(&["admin@example.com", "naslos_admins"])),
            Role::Admin
        );
        assert_eq!(
            role_for_groups(&groups(&["admin@example.com", "Administrator"])),
            Role::Baseline
        );
    }

    #[test]
    fn role_hierarchy_is_monotonic() {
        assert!(Role::Admin.allows(Role::Operator));
        assert!(Role::Admin.allows(Role::ReadOnly));
        assert!(Role::Admin.allows(Role::Admin));
        assert!(Role::Operator.allows(Role::ReadOnly));
        assert!(!Role::ReadOnly.allows(Role::Operator));
        assert!(!Role::Baseline.allows(Role::ReadOnly));
    }

    #[test]
    fn user_routes_are_baseline_and_delegated_roles_enforce_least_privilege() {
        assert_eq!(minimum_role(&Method::GET, "/api/auth/me"), Role::Baseline);
        assert_eq!(minimum_role(&Method::GET, "/api/dashboard"), Role::Baseline);
        assert_eq!(
            minimum_role(&Method::PUT, "/api/account/password"),
            Role::Baseline,
            "every naslos_users member must reach their own account password route"
        );
        // Inspection is ReadOnly, day-to-day share mutations are Operator, and
        // destructive/security routes remain strictly Admin.
        assert_eq!(
            minimum_role(&Method::GET, "/api/shares/team"),
            Role::ReadOnly
        );
        assert_eq!(minimum_role(&Method::POST, "/api/shares"), Role::Operator);
        assert_eq!(minimum_role(&Method::GET, "/api/audit"), Role::Admin);
        assert_eq!(minimum_role(&Method::GET, "/api/audit/verify"), Role::Admin);
        assert_eq!(minimum_role(&Method::GET, "/api/audit/export"), Role::Admin);
        assert_eq!(minimum_role(&Method::POST, "/api/users"), Role::Admin);
        assert_eq!(
            minimum_role(&Method::POST, "/api/system/reboot"),
            Role::Admin
        );
        assert_eq!(minimum_role(&Method::GET, "/api/ws/exec"), Role::Admin);
    }

    #[test]
    fn setup_and_preference_routes_have_the_documented_roles_and_actions() {
        assert_eq!(
            minimum_role(&Method::GET, "/api/account/preferences"),
            Role::Baseline
        );
        assert_eq!(
            minimum_role(&Method::PUT, "/api/account/preferences"),
            Role::Baseline
        );
        assert_eq!(
            minimum_role(&Method::GET, "/api/setup/state"),
            Role::Baseline
        );
        assert_eq!(
            minimum_role(&Method::PUT, "/api/setup/steps/storage"),
            Role::Admin
        );
        assert_eq!(
            minimum_role(&Method::POST, "/api/setup/complete"),
            Role::Admin
        );
        assert_eq!(minimum_role(&Method::POST, "/api/setup/rerun"), Role::Admin);
        assert_eq!(
            action_name(&Method::PUT, "/api/account/preferences"),
            "account.preferences.update"
        );
        assert_eq!(
            action_name(&Method::PUT, "/api/setup/steps/{step}"),
            "setup.steps.update"
        );
        assert_eq!(
            action_name(&Method::POST, "/api/setup/complete"),
            "setup.complete"
        );
        assert_eq!(
            action_name(&Method::POST, "/api/setup/rerun"),
            "setup.rerun"
        );
    }

    #[test]
    fn unclassified_route_falls_into_the_admin_bucket() {
        assert_eq!(
            minimum_role(&Method::GET, "/api/no-such-route"),
            Role::Admin
        );
        assert_eq!(
            minimum_role(&Method::POST, "/api/no-such-route"),
            Role::Admin
        );
        // A method the table does not list is also admin, never read-only.
        assert_eq!(minimum_role(&Method::PATCH, "/api/shares"), Role::Admin);
        assert!(!is_explicitly_classified(&Method::PATCH, "/api/shares"));
    }

    #[test]
    fn literal_routes_win_over_parameterized_patterns() {
        assert_eq!(
            route_template(&Method::GET, "/api/apps/updates"),
            "/api/apps/updates"
        );
        assert_eq!(
            route_template(&Method::GET, "/api/apps/calibre-web"),
            "/api/apps/{name}"
        );
        assert_eq!(
            route_template(&Method::GET, "/api/shares/config/samba"),
            "/api/shares/config/samba"
        );
        assert_eq!(
            route_template(&Method::GET, "/api/volumes/zfs/import"),
            "/api/volumes/zfs/import"
        );
        assert_eq!(
            route_template(&Method::GET, "/api/volumes/zfs/tank"),
            "/api/volumes/zfs/{pool}"
        );
    }

    #[test]
    fn action_names_are_stable_and_dotted() {
        assert_eq!(action_name(&Method::POST, "/api/shares"), "shares.create");
        assert_eq!(
            action_name(&Method::PUT, "/api/shares/{name}"),
            "shares.update"
        );
        assert_eq!(
            action_name(&Method::DELETE, "/api/shares/{name}"),
            "shares.delete"
        );
        assert_eq!(
            action_name(&Method::POST, "/api/system/reboot"),
            "system.reboot"
        );
        assert_eq!(
            action_name(&Method::POST, "/api/users/{uid}/password"),
            "users.password"
        );
        assert_eq!(
            action_name(&Method::POST, "/api/virt/vms/{name}/start"),
            "virt.vms.start"
        );
    }

    #[test]
    fn dataset_lifecycle_routes_have_expected_delegated_roles() {
        assert_eq!(
            minimum_role(&Method::GET, "/api/datasets/tank%2Fdata/snapshots"),
            Role::ReadOnly
        );
        for (method, path) in [
            (Method::POST, "/api/datasets/tank%2Fdata/snapshots"),
            (Method::DELETE, "/api/datasets/tank%2Fdata/snapshots/s1"),
            (Method::POST, "/api/datasets/tank%2Fdata/snapshots/s1/hold"),
            (
                Method::POST,
                "/api/datasets/tank%2Fdata/snapshots/s1/release",
            ),
        ] {
            assert_eq!(
                minimum_role(&method, path),
                Role::Operator,
                "{method} {path}"
            );
            assert!(is_explicitly_classified(&method, path), "{method} {path}");
        }
        for (method, path) in [
            (Method::PUT, "/api/datasets/tank%2Fdata"),
            (Method::POST, "/api/datasets/tank%2Fdata/rollback"),
            (Method::POST, "/api/datasets/tank%2Fdata/clone"),
            (Method::POST, "/api/datasets/tank%2Fdata/promote"),
        ] {
            assert_eq!(minimum_role(&method, path), Role::Admin, "{method} {path}");
            assert!(is_explicitly_classified(&method, path), "{method} {path}");
        }
        // The parameterized PUT must not shadow the static quota route.
        assert_eq!(
            route_template(&Method::PUT, "/api/datasets/quotas"),
            "/api/datasets/quotas"
        );
    }

    #[test]
    fn storage_planner_routes_are_admin_only() {
        for (method, path) in [
            (Method::POST, "/api/setup/plan"),
            (Method::POST, "/api/setup/apply"),
            (Method::GET, "/api/setup/jobs"),
            (Method::GET, "/api/setup/jobs/abc123"),
        ] {
            assert_eq!(minimum_role(&method, path), Role::Admin, "{method} {path}");
            assert!(is_explicitly_classified(&method, path), "{method} {path}");
            assert_ne!(minimum_role(&method, path), Role::Baseline);
        }
        assert_eq!(action_name(&Method::POST, "/api/setup/plan"), "setup.plan");
        assert_eq!(
            action_name(&Method::POST, "/api/setup/apply"),
            "setup.apply"
        );
    }

    #[test]
    fn action_target_is_the_first_path_parameter() {
        assert_eq!(
            action_target("/api/shares/{name}", "/api/shares/team"),
            Some("team".to_string())
        );
        assert_eq!(
            action_target("/api/users/{uid}/password", "/api/users/alice/password"),
            Some("alice".to_string())
        );
        assert_eq!(action_target("/api/shares", "/api/shares"), None);
    }

    #[test]
    fn head_and_options_follow_the_get_rule() {
        assert!(is_explicitly_classified(&Method::HEAD, "/api/auth/me"));
        assert_eq!(
            minimum_role(&Method::OPTIONS, "/api/auth/me"),
            Role::Baseline
        );
    }
    #[test]
    fn file_routes_are_baseline_and_actions_are_stable() {
        for (method, path) in [
            (Method::GET, "/api/files/roots"),
            (Method::GET, "/api/files/list"),
            (Method::GET, "/api/files/stat"),
            (Method::GET, "/api/files/download"),
            (Method::GET, "/api/files/preview"),
            (Method::POST, "/api/files/mkdir"),
            (Method::POST, "/api/files/rename"),
            (Method::POST, "/api/files/move"),
            (Method::POST, "/api/files/copy"),
            (Method::POST, "/api/files/delete"),
            (Method::GET, "/api/files/trash"),
            (Method::POST, "/api/files/trash/restore"),
            (Method::POST, "/api/files/trash/empty"),
            (Method::POST, "/api/files/upload/begin"),
            (Method::PUT, "/api/files/upload/abc123/chunk"),
            (Method::POST, "/api/files/upload/abc123/commit"),
            (Method::DELETE, "/api/files/upload/abc123"),
            (Method::GET, "/api/files/jobs"),
            (Method::GET, "/api/files/jobs/j-1"),
            (Method::DELETE, "/api/files/jobs/j-1"),
        ] {
            assert_eq!(
                minimum_role(&method, path),
                Role::Baseline,
                "{method} {path}"
            );
            assert!(is_explicitly_classified(&method, path), "{method} {path}");
        }
        assert_eq!(
            action_name(&Method::POST, "/api/files/upload/begin"),
            "files.upload.begin"
        );
        assert_eq!(
            action_name(&Method::POST, "/api/files/upload/{sessionId}/commit"),
            "files.upload.commit"
        );
        assert_eq!(
            action_name(&Method::DELETE, "/api/files/upload/{sessionId}"),
            "files.upload"
        );
        assert_eq!(
            action_name(&Method::POST, "/api/files/mkdir"),
            "files.mkdir"
        );
        assert_eq!(
            action_name(&Method::POST, "/api/files/trash/empty"),
            "files.trash.empty"
        );
        // Literal begin must not be captured as a session id.
        assert_eq!(
            route_template(&Method::POST, "/api/files/upload/begin"),
            "/api/files/upload/begin"
        );
    }
    #[test]
    fn share_link_routes_are_baseline_and_actions_are_stable() {
        for (method, path) in [
            (Method::GET, "/api/share-links"),
            (Method::POST, "/api/share-links"),
            (Method::DELETE, "/api/share-links/link-1"),
        ] {
            assert_eq!(
                minimum_role(&method, path),
                Role::Baseline,
                "{method} {path}"
            );
            assert!(is_explicitly_classified(&method, path), "{method} {path}");
        }
        assert_eq!(
            action_name(&Method::POST, "/api/share-links"),
            "share-links.create"
        );
        assert_eq!(
            action_name(&Method::DELETE, "/api/share-links/{id}"),
            "share-links.delete"
        );
        assert_eq!(
            action_target("/api/share-links/{id}", "/api/share-links/link-1"),
            Some("link-1".to_string())
        );
    }
}
