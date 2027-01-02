//! The naslos-agent HTTP API server (port of `internal/server`).

pub mod auth;
pub mod error;
mod handlers;
pub mod mtls;

use crate::shares::SharesClient;
use crate::zfs::{SmartClient, ZfsClient};
use axum::extract::Request;
use axum::http::{Method, StatusCode};
use axum::middleware::Next;
use axum::response::Response;
use axum::routing::{get, post, put};
use axum::{middleware, Router};
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

/// Authentication options. `tls_*` empty means plain HTTP (local development).
#[derive(Debug, Clone, Default)]
pub struct Options {
    pub auth_token: String,
    pub tls_cert_file: String,
    pub tls_key_file: String,
    pub tls_client_ca_file: String,
}

/// Shared state for every handler.
pub struct AppState {
    pub zfs: Option<Arc<ZfsClient>>,
    pub shares: Option<Arc<SharesClient>>,
    pub smart: Option<Arc<SmartClient>>,
    pub auth_token: String,
    pub mtls_required: bool,
    /// Caps concurrent `zfs send`/`receive` streams. Each pins host processes
    /// and file descriptors, and an authenticated caller could otherwise start
    /// unbounded ones.
    pub stream_slots: Arc<tokio::sync::Semaphore>,
}

/// Concurrent `zfs send`/`receive` limit (default 8). A local replication job
/// holds two slots (its send and its receive), so the default leaves room for
/// concurrent replication and Buddy streams.
fn max_streams() -> usize {
    std::env::var("AGENT_MAX_STREAMS")
        .ok()
        .and_then(|v| v.parse::<usize>().ok())
        .filter(|n| *n > 0)
        .unwrap_or(8)
}

/// Longest tolerated gap between restore body chunks.
fn stream_idle_timeout() -> std::time::Duration {
    let secs = std::env::var("AGENT_STREAM_IDLE_TIMEOUT_SECS")
        .ok()
        .and_then(|v| v.parse::<u64>().ok())
        .filter(|n| *n > 0)
        .unwrap_or(300);
    std::time::Duration::from_secs(secs)
}

/// The agent's HTTP server.
pub struct Server {
    addr: String,
    state: Arc<AppState>,
    tls_cert_file: String,
    tls_key_file: String,
    tls_client_ca_file: String,
}

impl Server {
    pub fn new(
        addr: impl Into<String>,
        zfs: Option<Arc<ZfsClient>>,
        shares: Option<Arc<SharesClient>>,
        smart: Option<Arc<SmartClient>>,
        opts: Options,
    ) -> Self {
        let mtls_required = !opts.tls_client_ca_file.trim().is_empty();
        Self {
            addr: addr.into(),
            state: Arc::new(AppState {
                zfs,
                shares,
                smart,
                auth_token: opts.auth_token,
                mtls_required,
                stream_slots: Arc::new(tokio::sync::Semaphore::new(max_streams())),
            }),
            tls_cert_file: opts.tls_cert_file,
            tls_key_file: opts.tls_key_file,
            tls_client_ca_file: opts.tls_client_ca_file,
        }
    }

    /// Build the router. `/health` is public; every `/api/` route is behind the
    /// token check, so a new route added to the API router is authenticated by
    /// default.
    pub fn router(&self) -> Router {
        let api = Router::new()
            .route(
                "/api/v1/pools",
                get(handlers::pools_get).post(handlers::pools_post),
            )
            .route(
                "/api/v1/pools/import",
                get(handlers::pool_import_get).post(handlers::pool_import_post),
            )
            .route(
                "/api/v1/pools/{pool}/devices",
                get(handlers::pool_devices_get).post(handlers::pool_devices_post),
            )
            .route(
                "/api/v1/pools/{pool}/scrub",
                post(handlers::pool_scrub_post),
            )
            .route(
                "/api/v1/pools/{pool}/raidz/expand",
                post(handlers::pool_raidz_expand_post),
            )
            .route(
                "/api/v1/pools/{pool}/spares",
                post(handlers::pool_spare_post).delete(handlers::pool_spare_delete),
            )
            .route(
                "/api/v1/pools/{pool}/cache",
                post(handlers::pool_cache_post).delete(handlers::pool_cache_delete),
            )
            .route(
                "/api/v1/zfs/arc",
                get(handlers::zfs_arc_get).put(handlers::zfs_arc_put),
            )
            .route(
                "/api/v1/pools/{pool}/spare-autoreplace",
                get(handlers::pool_spare_autoreplace_get).put(handlers::pool_spare_autoreplace_put),
            )
            .route(
                "/api/v1/pools/{pool}/special",
                post(handlers::pool_special_post),
            )
            .route(
                "/api/v1/pools/{pool}/log",
                post(handlers::pool_log_post).delete(handlers::pool_log_delete),
            )
            .route(
                "/api/v1/pools/{pool}/replace",
                post(handlers::pool_replace_post),
            )
            .route(
                "/api/v1/pools/{pool}/offline",
                post(handlers::pool_offline_post),
            )
            .route(
                "/api/v1/pools/{pool}/online",
                post(handlers::pool_online_post),
            )
            .route(
                "/api/v1/pools/{pool}/attach",
                post(handlers::pool_attach_post),
            )
            .route(
                "/api/v1/pools/{pool}/detach",
                post(handlers::pool_detach_post),
            )
            .route(
                "/api/v1/pools/{pool}",
                get(handlers::pool_detail_get).delete(handlers::pool_detail_delete),
            )
            .route("/api/v1/system/disk", get(handlers::disk_usage))
            // Flush the host filesystems before a UPS power-off (FR-UPS-04).
            // `sync` never exports a pool; Talos owns the pool lifecycle.
            .route("/api/v1/system/sync", post(handlers::system_sync))
            .route("/api/v1/disks/health", get(handlers::disks_health))
            // SMART self-tests (FR-DHK-07). The device is validated as a whole
            // disk and the kind is a closed enum; start is a host mutation whose
            // result is read back from the self-test log.
            .route(
                "/api/v1/disks/selftest",
                get(handlers::disks_selftest_get).post(handlers::disks_selftest_post),
            )
            // Buddy Backup: validate a receive dataset and hand its root to the
            // API user. Narrow and idempotent; it never creates or destroys.
            .route("/api/v1/buddy/store", post(handlers::buddy_store_post))
            .route("/api/v1/datasets", get(handlers::datasets_all_get))
            .route(
                "/api/v1/encryption/status/",
                get(handlers::encryption_status_get_empty),
            )
            .route(
                "/api/v1/encryption/status/{*dataset}",
                get(handlers::encryption_status_get),
            )
            .route(
                "/api/v1/encryption/unlock",
                post(handlers::encryption_unlock_post),
            )
            .route(
                "/api/v1/encryption/lock",
                post(handlers::encryption_lock_post),
            )
            .route(
                "/api/v1/encryption/change-key",
                post(handlers::encryption_change_key_post),
            )
            .route(
                "/api/v1/zvols",
                get(handlers::zvols_get)
                    .post(handlers::zvols_post)
                    .put(handlers::zvols_resize)
                    .delete(handlers::zvols_delete),
            )
            // The bare trailing-slash URL matched Go's prefix mux (rest == "")
            // and returned 400; matchit's {*rest} needs a non-empty segment, so
            // register it explicitly to preserve the contract.
            .route(
                "/api/v1/datasets/",
                get(handlers::datasets_get_empty).post(handlers::datasets_post_empty),
            )
            .route(
                "/api/v1/datasets/{*rest}",
                get(handlers::datasets_get)
                    .post(handlers::datasets_post)
                    .put(handlers::dataset_properties_put)
                    .delete(handlers::datasets_delete),
            )
            .route(
                "/api/v1/snapshots/",
                get(handlers::snapshots_get_empty).post(handlers::snapshots_post_empty),
            )
            .route(
                "/api/v1/snapshots/{*dataset}",
                get(handlers::snapshots_get)
                    .post(handlers::snapshots_post)
                    .delete(handlers::snapshots_delete),
            )
            .route(
                "/api/v1/snapshot-properties/",
                get(handlers::snapshot_properties_get_empty),
            )
            .route(
                "/api/v1/snapshot-properties/{*dataset}",
                get(handlers::snapshot_properties_get).put(handlers::snapshot_properties_put),
            )
            .route(
                "/api/v1/snapshot-details/{*dataset}",
                get(handlers::snapshot_details_get),
            )
            .route(
                "/api/v1/snapshot-holds",
                post(handlers::snapshot_hold_post).delete(handlers::snapshot_release_delete),
            )
            .route(
                "/api/v1/snapshot-clone",
                post(handlers::snapshot_clone_post),
            )
            .route(
                "/api/v1/dataset-promote",
                post(handlers::dataset_promote_post),
            )
            // Per-user / per-group quotas, addressed by numeric POSIX id
            // (FR-QUO). Names are resolved by the API; the agent has no NSS.
            // The bare trailing-slash URL gets the same explicit 400 as the
            // sibling dataset prefix routes (matchit's {*rest} needs a segment).
            .route(
                "/api/v1/quotas/",
                get(handlers::quotas_empty)
                    .put(handlers::quotas_empty)
                    .delete(handlers::quotas_empty),
            )
            .route(
                "/api/v1/quotas/{*dataset}",
                get(handlers::quotas_get)
                    .put(handlers::quotas_put)
                    .delete(handlers::quotas_delete),
            )
            .route("/api/v1/rollback/", post(handlers::rollback_post_empty))
            .route("/api/v1/rollback/{*dataset}", post(handlers::rollback_post))
            .route(
                "/api/v1/shares/config",
                put(handlers::shares_config).post(handlers::shares_config),
            )
            .route("/api/v1/shares/status", get(handlers::shares_status))
            .route(
                "/api/v1/shares/folders",
                get(handlers::shares_folders_get)
                    .post(handlers::shares_folders_post)
                    .delete(handlers::shares_folders_delete),
            )
            .route(
                "/api/v1/shares/dataset-owner",
                post(handlers::shares_dataset_owner_post),
            )
            .route(
                "/api/v1/shares/acl",
                get(handlers::shares_acl_get).put(handlers::shares_acl_put),
            )
            .route(
                "/api/v1/shares/acltype",
                get(handlers::shares_acltype_get).put(handlers::shares_acltype_put),
            )
            .route("/api/v1/zfs/snapshots/", get(handlers::zfs_snapshots_empty))
            .route(
                "/api/v1/zfs/snapshots/{*dataset}",
                get(handlers::zfs_snapshots),
            )
            // Ordinary calls are bounded below the API client's 180 s timeout.
            // Host mutations (pool create/destroy/import, dataset create/
            // destroy, zvol changes, rollback, snapshot destroy) and the
            // `zfs send`/`receive` streams keep no total deadline: killing an
            // irreversible wipe/destroy halfway through the HTTP layer would
            // leave an unknown partial state (R-045, SEC-2026-D9).
            .layer(middleware::from_fn(host_mutation_timeout))
            .merge(
                Router::new()
                    .route("/api/v1/zfs/send/", get(handlers::zfs_send_empty))
                    .route("/api/v1/zfs/send/{*dataset}", get(handlers::zfs_send))
                    .route("/api/v1/zfs/receive/", post(handlers::zfs_receive_empty))
                    .route(
                        "/api/v1/zfs/receive/{*dataset}",
                        post(handlers::zfs_receive),
                    ),
            )
            .layer(middleware::from_fn_with_state(
                self.state.clone(),
                auth::require_auth,
            ));

        Router::new()
            .route("/health", get(handlers::health))
            .merge(api)
            .with_state(self.state.clone())
    }

    /// Start the HTTP(S) server.
    pub async fn start(&self) -> anyhow::Result<()> {
        let addr = parse_addr(&self.addr)?;
        let tls = !self.tls_cert_file.is_empty() && !self.tls_key_file.is_empty();

        // The Go server bounded slow/silent clients with
        // ReadHeaderTimeout=10s / ReadTimeout=30s / IdleTimeout=120s (gosec
        // G112) while leaving WriteTimeout=0 so long `zfs send` streams and
        // receive bodies survive. axum-server does not configure a hyper timer,
        // so we install one and set a header-read timeout; the send/receive
        // handlers are long-lived streams and keep no body/write deadline.
        if tls {
            let config = mtls::build_rustls_config(
                &self.tls_cert_file,
                &self.tls_key_file,
                &self.tls_client_ca_file,
            )?;
            let mut server = axum_server::bind(addr).acceptor(mtls::MtlsAcceptor::new(config));
            configure_http(server.http_builder());
            server.serve(self.router().into_make_service()).await?;
        } else {
            let mut server = axum_server::bind(addr);
            configure_http(server.http_builder());
            server.serve(self.router().into_make_service()).await?;
        }
        Ok(())
    }
}

/// Ordinary request deadline. Host mutations are excluded: an HTTP timeout
/// must never cancel a wipe, destroy or receive midway.
const GENERIC_REQUEST_TIMEOUT: Duration = Duration::from_secs(170);

/// Whether a request mutates the host destructively (or irreversibly) and
/// therefore must not be killed by the generic HTTP deadline.
pub(crate) fn is_destructive_host_mutation(method: &Method, path: &str) -> bool {
    match *method {
        Method::POST => {
            path == "/api/v1/pools"
                || path == "/api/v1/pools/import"
                || path.starts_with("/api/v1/datasets/")
                || path.starts_with("/api/v1/rollback/")
                || path == "/api/v1/zvols"
                || path.starts_with("/api/v1/zvols?")
                || (path.starts_with("/api/v1/pools/") && path.ends_with("/devices"))
                || (path.starts_with("/api/v1/pools/") && path.ends_with("/raidz/expand"))
                || (path.starts_with("/api/v1/pools/") && path.ends_with("/special"))
                || (path.starts_with("/api/v1/pools/") && path.ends_with("/spares"))
                || (path.starts_with("/api/v1/pools/") && path.ends_with("/cache"))
                || (path.starts_with("/api/v1/pools/") && path.ends_with("/log"))
                || (path.starts_with("/api/v1/pools/") && path.ends_with("/replace"))
                || (path.starts_with("/api/v1/pools/") && path.ends_with("/offline"))
                || (path.starts_with("/api/v1/pools/") && path.ends_with("/online"))
                || (path.starts_with("/api/v1/pools/") && path.ends_with("/attach"))
                || (path.starts_with("/api/v1/pools/") && path.ends_with("/detach"))
        }
        Method::PUT => {
            path == "/api/v1/zvols"
                || path.starts_with("/api/v1/zvols?")
                // A recursive ACL apply on a large tree can outlast the
                // generic deadline; let it reach a deterministic result.
                || path == "/api/v1/shares/acl"
                // An explicit acltype migration creates a snapshot first and
                // can be recursive; never cut it off mid-operation.
                || path == "/api/v1/shares/acltype"
        }
        Method::DELETE => {
            path.starts_with("/api/v1/pools/")
                || path.starts_with("/api/v1/datasets/")
                || path.starts_with("/api/v1/snapshots/")
                || path == "/api/v1/zvols"
                || path.starts_with("/api/v1/zvols?")
        }
        _ => false,
    }
}

/// Apply the generic deadline only to ordinary calls; host mutations run until
/// the host command finishes.
async fn host_mutation_timeout(req: Request, next: Next) -> Response {
    if is_destructive_host_mutation(req.method(), req.uri().path()) {
        return next.run(req).await;
    }
    match tokio::time::timeout(GENERIC_REQUEST_TIMEOUT, next.run(req)).await {
        Ok(response) => response,
        Err(_) => crate::server::error::write_error(
            StatusCode::GATEWAY_TIMEOUT,
            "the agent call exceeded its deadline; check the node state before retrying",
        ),
    }
}

/// Install a timer (axum-server sets none, which disables hyper's default
/// header-read timeout) and restore the Go server's 10s `ReadHeaderTimeout`.
fn configure_http(
    builder: &mut hyper_util::server::conn::auto::Builder<hyper_util::rt::TokioExecutor>,
) {
    let mut http1 = builder.http1();
    http1.timer(hyper_util::rt::TokioTimer::new());
    http1.header_read_timeout(std::time::Duration::from_secs(10));
}

/// Parse `:9090` / `0.0.0.0:9090` / `127.0.0.1:9090`.
fn parse_addr(addr: &str) -> anyhow::Result<SocketAddr> {
    let normalized = match addr.strip_prefix(':') {
        Some(rest) => format!("0.0.0.0:{rest}"),
        None => addr.to_string(),
    };
    normalized
        .parse()
        .map_err(|e| anyhow::anyhow!("invalid listen address {addr:?}: {e}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn host_mutations_are_excluded_from_the_generic_deadline() {
        for (method, path) in [
            (Method::POST, "/api/v1/pools"),
            (Method::POST, "/api/v1/pools/import"),
            (Method::POST, "/api/v1/pools/tank/devices"),
            (Method::POST, "/api/v1/pools/tank/raidz/expand"),
            (Method::POST, "/api/v1/pools/tank/spares"),
            (Method::POST, "/api/v1/pools/tank/special"),
            (Method::POST, "/api/v1/pools/tank/log"),
            (Method::DELETE, "/api/v1/pools/tank/log"),
            (Method::POST, "/api/v1/pools/tank/replace"),
            (Method::POST, "/api/v1/pools/tank/offline"),
            (Method::POST, "/api/v1/pools/tank/online"),
            (Method::POST, "/api/v1/pools/tank/attach"),
            (Method::POST, "/api/v1/pools/tank/detach"),
            (Method::DELETE, "/api/v1/pools/tank/spares"),
            (Method::DELETE, "/api/v1/pools/tank"),
            (Method::POST, "/api/v1/datasets/tank"),
            (Method::DELETE, "/api/v1/datasets/tank/data"),
            (Method::POST, "/api/v1/zvols"),
            (Method::PUT, "/api/v1/zvols"),
            (Method::DELETE, "/api/v1/zvols"),
            (Method::POST, "/api/v1/rollback/tank/data"),
            (Method::DELETE, "/api/v1/snapshots/tank/data"),
        ] {
            assert!(
                is_destructive_host_mutation(&method, path),
                "{method} {path}"
            );
        }
        for (method, path) in [
            (Method::GET, "/api/v1/pools"),
            (Method::GET, "/api/v1/datasets/tank"),
            (Method::POST, "/api/v1/pools/tank/scrub"),
            (Method::GET, "/api/v1/zvols"),
            (Method::GET, "/api/v1/system/disk"),
        ] {
            assert!(
                !is_destructive_host_mutation(&method, path),
                "{method} {path}"
            );
        }
    }

    #[tokio::test]
    async fn mtls_allows_health_without_cert_and_rejects_api_without_verified_cert() {
        use axum::body::Body;
        use tower::ServiceExt;

        let server = Server::new(
            "127.0.0.1:0",
            None,
            None,
            None,
            Options {
                auth_token: "secret-token".into(),
                tls_cert_file: String::new(),
                tls_key_file: String::new(),
                tls_client_ca_file: "/etc/naslos/agent-tls/ca.crt".into(),
            },
        );
        let router = server.router();

        // /health must remain accessible to kubelet HTTPS probes without a client cert.
        let health = router
            .clone()
            .oneshot(
                axum::http::Request::builder()
                    .uri("/health")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(health.status(), StatusCode::OK);

        // /api/* must reject requests without a verified client cert even with the valid bearer token.
        let unverified = router
            .clone()
            .oneshot(
                axum::http::Request::builder()
                    .uri("/api/v1/pools")
                    .header("authorization", "Bearer secret-token")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(unverified.status(), StatusCode::UNAUTHORIZED);

        // With ClientCertVerified(true) + valid bearer token, auth succeeds (handler returns 503 because zfs=None).
        let mut req = axum::http::Request::builder()
            .uri("/api/v1/pools")
            .header("authorization", "Bearer secret-token")
            .body(Body::empty())
            .unwrap();
        req.extensions_mut().insert(mtls::ClientCertVerified(true));
        let verified = router.oneshot(req).await.unwrap();
        assert_ne!(verified.status(), StatusCode::UNAUTHORIZED);
    }
}
