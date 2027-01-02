//! The naslos-files HTTP API server. Same shape as vmd/agent: `/health` and
//! `/ready` are public; every `/api/` route is behind the bearer token.

pub mod auth;
pub mod error;
pub mod file_handlers;
mod handlers;
pub mod index_handlers;
pub mod mtls;

use crate::extract::ExtractorClient;
use crate::identity::IdentityResolver;
use crate::index::IndexManager;
use crate::jobs::FileJobManager;
use crate::worker::{JobTracker, RootProbe, WorkerManager};
use axum::middleware;
use axum::routing::{get, post};
use axum::Router;
use std::collections::HashMap;
use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::Arc;
use tokio::sync::Mutex;

/// The bundled datasets mount root in the production pod.
pub const DEFAULT_DATASETS_ROOT: &str = "/var/mnt";
/// Default listen port (agent :9090, vmd :9091, files :9092).
pub const DEFAULT_PORT: u16 = 9092;

struct DenyAllProbe;

#[async_trait::async_trait]
impl RootProbe for DenyAllProbe {
    async fn can_open(
        &self,
        _identity: &crate::identity::WorkerIdentity,
        _dataset: &str,
    ) -> Result<bool, String> {
        Ok(false)
    }
}

/// Shared state for every handler.
/// Test-only permission hook for deterministic group-membership tests.
#[cfg(test)]
pub(crate) type ReadableOverride =
    Arc<dyn Fn(&crate::identity::WorkerIdentity, &str, &str) -> bool + Send + Sync>;

pub struct AppState {
    pub auth_token: String,
    pub mtls_required: bool,
    pub datasets_root: PathBuf,
    pub identity: Arc<IdentityResolver>,
    pub root_probe: Arc<dyn RootProbe>,
    pub workers: Option<Arc<WorkerManager>>,
    pub jobs: Arc<JobTracker>,
    /// Datasets that were quiesced and await the post-unlock resume hook.
    pub quiesced: Mutex<HashMap<String, String>>,
    /// Serializes quiesce/resume with probes and `.naslos` creation so the
    /// maintenance window cannot be raced by new opens/workers.
    pub maintenance: Mutex<()>,
    /// Cancellable cross-dataset move/copy jobs (FR-FILE-12).
    pub file_jobs: Arc<FileJobManager>,
    /// Active resumable upload sessions (survive page reload; keyed by id).
    pub uploads: Mutex<HashMap<String, file_handlers::UploadSession>>,
    /// `.part`/staging cleanups deferred until after unlock (FR-FILE-07/17).
    pub deferred_cleanup: Mutex<HashMap<String, Vec<file_handlers::DeferredCleanup>>>,
    /// Upload session ids interrupted by a quiesce, mapped to their dataset so
    /// a late chunk/commit gets a clear 409 instead of a bare 404.
    pub interrupted_uploads: Mutex<HashMap<String, String>>,
    /// Test-only executor that runs operations in-process when no worker
    /// process can be spawned (unprivileged CI). Production always uses
    /// `workers: Some(..)`.
    pub in_process_ops: bool,
    /// Test-only permission override for deterministic group-membership tests
    /// (the in-process executor has one fixed OS identity). Never compiled in
    /// production builds.
    #[cfg(test)]
    pub readable_override: Option<ReadableOverride>,
    /// Per-dataset SQLite/FTS5/sqlite-vec index handles (FR-RAG-07/21).
    pub index: Arc<IndexManager>,
    /// Client for the unprivileged extractor sidecar (FR-RAG-08/10).
    pub extractor: ExtractorClient,
}

/// Internal VM/app subtrees are never reachable through the file browser.
pub(crate) fn is_reserved_dataset(dataset: &str) -> bool {
    let parts: Vec<&str> = dataset.split('/').collect();
    parts.len() >= 2 && matches!(parts[1], "vms" | "apps")
}

/// Whether `dataset` (or an ancestor/descendant of it) is quiesced.
pub(crate) fn dataset_quiesced(map: &HashMap<String, String>, dataset: &str) -> bool {
    map.keys().any(|q| {
        dataset == q
            || dataset
                .strip_prefix(q.as_str())
                .is_some_and(|r| r.starts_with('/'))
            || q.strip_prefix(dataset).is_some_and(|r| r.starts_with('/'))
    })
}

/// Service options. Empty TLS paths mean plain HTTP (local development only).
pub struct Options {
    pub auth_token: String,
    pub tls_cert_file: String,
    pub tls_key_file: String,
    pub tls_client_ca_file: String,
    pub datasets_root: PathBuf,
    pub identity: Arc<IdentityResolver>,
    pub workers: Option<Arc<WorkerManager>>,
    /// Test override for the per-root worker probe.
    pub root_probe: Option<Arc<dyn RootProbe>>,
    /// Test-only in-process file execution (never set in production).
    pub in_process_ops: bool,
    /// Test override for the index owner (production is root 0:0).
    pub index_owner: Option<(u32, u32)>,
    /// Test override for the extractor Unix socket path.
    pub extractor_socket: Option<PathBuf>,
}

impl Default for Options {
    fn default() -> Self {
        Self {
            auth_token: String::new(),
            tls_cert_file: String::new(),
            tls_key_file: String::new(),
            tls_client_ca_file: String::new(),
            datasets_root: PathBuf::new(),
            identity: Arc::new(test_resolver()),
            workers: None,
            root_probe: None,
            in_process_ops: false,
            index_owner: None,
            extractor_socket: None,
        }
    }
}

fn test_resolver() -> IdentityResolver {
    struct EmptyBackend;
    #[async_trait::async_trait]
    impl crate::identity::IdentityBackend for EmptyBackend {
        async fn posix_ids(&self, _uid: &str) -> Result<(i32, i32), String> {
            Err("LDAP is not configured".into())
        }
        async fn person(&self, _uid: &str) -> Result<naslos_identity::Person, String> {
            Err("LDAP is not configured".into())
        }
    }
    IdentityResolver::new(Arc::new(EmptyBackend), crate::identity::DEFAULT_CACHE_TTL)
}

pub struct Server {
    addr: String,
    state: Arc<AppState>,
    tls_cert_file: String,
    tls_key_file: String,
    tls_client_ca_file: String,
}

impl Server {
    pub fn new(addr: impl Into<String>, opts: Options) -> Self {
        let datasets_root = if opts.datasets_root.as_os_str().is_empty() {
            PathBuf::from(DEFAULT_DATASETS_ROOT)
        } else {
            opts.datasets_root
        };
        let opts_in_process = opts.in_process_ops;
        let root_probe: Arc<dyn RootProbe> = match opts.root_probe {
            Some(probe) => probe,
            None => match &opts.workers {
                Some(workers) => workers.clone(),
                None => Arc::new(DenyAllProbe),
            },
        };
        let (owner_uid, owner_gid) = opts.index_owner.unwrap_or((0, 0));
        let index = Arc::new(IndexManager::new(
            datasets_root.clone(),
            owner_uid,
            owner_gid,
        ));
        let extractor = match opts.extractor_socket {
            Some(socket) => ExtractorClient::new(socket, std::time::Duration::from_secs(90)),
            None => ExtractorClient::from_env(),
        };
        let mtls_required = !opts.tls_client_ca_file.trim().is_empty();
        Self {
            addr: addr.into(),
            state: Arc::new(AppState {
                auth_token: opts.auth_token,
                mtls_required,
                datasets_root,
                identity: opts.identity,
                root_probe,
                workers: opts.workers,
                jobs: Arc::new(JobTracker::new()),
                quiesced: Mutex::new(HashMap::new()),
                maintenance: Mutex::new(()),
                file_jobs: Arc::new(FileJobManager::new()),
                uploads: Mutex::new(HashMap::new()),
                deferred_cleanup: Mutex::new(HashMap::new()),
                interrupted_uploads: Mutex::new(HashMap::new()),
                in_process_ops: opts_in_process,
                #[cfg(test)]
                readable_override: None,
                index,
                extractor,
            }),
            tls_cert_file: opts.tls_cert_file,
            tls_key_file: opts.tls_key_file,
            tls_client_ca_file: opts.tls_client_ca_file,
        }
    }

    #[cfg(test)]
    pub(crate) fn index_manager(&self) -> Arc<IndexManager> {
        self.state.index.clone()
    }

    /// Router: health/ready public, every `/api/` route authenticated.
    pub fn router(&self) -> Router {
        let api = Router::new()
            .route("/api/v1/identity/resolve", post(handlers::identity_resolve))
            .route("/api/v1/datasets/visible", post(handlers::datasets_visible))
            .route("/api/v1/quiesce", post(handlers::quiesce))
            .route("/api/v1/resume", post(handlers::resume))
            .route("/api/v1/naslos/ensure", post(handlers::naslos_ensure))
            // File browser operations (FR-FILE-08 onward). The public
            // `/api/files/*` routes live in naslos-api; these are the
            // API-to-broker internal routes behind FILES_TOKEN.
            .route("/api/v1/files/list", post(file_handlers::list))
            .route("/api/v1/files/stat", post(file_handlers::stat))
            .route("/api/v1/files/download", get(file_handlers::download))
            .route("/api/v1/files/preview", get(file_handlers::preview))
            .route("/api/v1/files/mkdir", post(file_handlers::mkdir))
            .route("/api/v1/files/rename", post(file_handlers::rename))
            .route("/api/v1/files/move", post(file_handlers::move_entry))
            .route("/api/v1/files/copy", post(file_handlers::copy_entry))
            .route("/api/v1/files/delete", post(file_handlers::delete_entry))
            .route("/api/v1/files/trash/list", post(file_handlers::trash_list))
            .route(
                "/api/v1/files/trash/restore",
                post(file_handlers::trash_restore),
            )
            .route(
                "/api/v1/files/trash/empty",
                post(file_handlers::trash_empty),
            )
            .route(
                "/api/v1/files/trash/purge",
                post(file_handlers::trash_purge),
            )
            .route(
                "/api/v1/files/upload/begin",
                post(file_handlers::upload_begin),
            )
            .route(
                "/api/v1/files/upload/{session_id}/chunk",
                axum::routing::put(file_handlers::upload_chunk),
            )
            .route(
                "/api/v1/files/upload/{session_id}/commit",
                post(file_handlers::upload_commit),
            )
            .route(
                "/api/v1/files/upload/{session_id}",
                axum::routing::delete(file_handlers::upload_cancel),
            )
            .route("/api/v1/files/jobs", get(file_handlers::jobs_list))
            .route(
                "/api/v1/files/jobs/{id}",
                get(file_handlers::job_get).delete(file_handlers::job_cancel),
            )
            // Per-dataset extraction/index internal routes (FR-RAG, C2). The
            // public admin API and C3 search routes live in naslos-api.
            .route("/api/v1/index/dry-scan", post(index_handlers::dry_scan))
            .route("/api/v1/index/sync", post(index_handlers::sync))
            .route("/api/v1/index/pending", post(index_handlers::pending))
            .route("/api/v1/index/vectors", post(index_handlers::vectors))
            .route("/api/v1/index/status", post(index_handlers::status))
            .route("/api/v1/index/search", post(index_handlers::search))
            .route("/api/v1/index/delete", post(index_handlers::delete))
            .route(
                "/api/v1/index/build/start",
                post(index_handlers::build_start),
            )
            .route("/api/v1/index/build/swap", post(index_handlers::build_swap))
            .route(
                "/api/v1/index/build/discard",
                post(index_handlers::build_discard),
            )
            .layer(middleware::from_fn_with_state(
                self.state.clone(),
                auth::require_auth,
            ));

        Router::new()
            .route("/health", get(handlers::health))
            .route("/ready", get(handlers::ready))
            .merge(api)
            .with_state(self.state.clone())
    }

    pub async fn start(&self) -> anyhow::Result<()> {
        let addr = parse_addr(&self.addr)?;
        validate_tls_configuration(&self.tls_cert_file, &self.tls_key_file)?;
        let tls = !self.tls_cert_file.is_empty();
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

/// Install the process-level rustls crypto provider (ring), same as vmd.
pub fn ensure_crypto_provider() {
    #[allow(deprecated)] // ring has no post-quantum kx; see CREDITS/AI_Handoff
    let _ = rustls::crypto::ring::default_provider().install_default();
}

fn configure_http(
    builder: &mut hyper_util::server::conn::auto::Builder<hyper_util::rt::TokioExecutor>,
) {
    let mut http1 = builder.http1();
    http1.timer(hyper_util::rt::TokioTimer::new());
    http1.header_read_timeout(std::time::Duration::from_secs(10));
}

fn validate_tls_configuration(cert: &str, key: &str) -> anyhow::Result<()> {
    if cert.is_empty() != key.is_empty() {
        anyhow::bail!(
            "TLS is half-configured (cert={}, key={}); refusing to serve the bearer-token API in cleartext",
            if cert.is_empty() { "unset" } else { "set" },
            if key.is_empty() { "unset" } else { "set" }
        );
    }
    Ok(())
}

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
    fn half_configured_tls_is_refused() {
        assert!(validate_tls_configuration("/tmp/cert", "").is_err());
        assert!(validate_tls_configuration("", "/tmp/key").is_err());
        assert!(validate_tls_configuration("/tmp/cert", "/tmp/key").is_ok());
        assert!(validate_tls_configuration("", "").is_ok());
    }

    #[test]
    fn tls_path_installs_a_process_crypto_provider() {
        ensure_crypto_provider();
        let provider = rustls::crypto::CryptoProvider::get_default()
            .expect("ensure_crypto_provider must install a process crypto provider");
        let _ = rustls::ServerConfig::builder_with_provider(provider.clone())
            .with_safe_default_protocol_versions()
            .expect("the installed provider must support safe default versions");
    }
}
